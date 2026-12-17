#!/usr/bin/env bash
set -Eeuo pipefail
umask 077

if [[ $# -ne 3 ]]; then
  echo "用法：deploy_pass_web_release.sh <版本> <提交号> <压缩包文件名>" >&2
  exit 2
fi

release_version=$1
release_sha=$2
archive_name=$3

[[ "$release_version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || {
  echo "拒绝无效版本号" >&2
  exit 2
}
[[ "$release_sha" =~ ^[a-f0-9]{40}$ ]] || {
  echo "拒绝无效提交号" >&2
  exit 2
}
[[ "$archive_name" == "pass-web-$release_sha.tar.gz" ]] || {
  echo "拒绝意外的发布包文件名" >&2
  exit 2
}

root="$HOME/passkey-web"
archive_path="$root/incoming/$archive_name"
release_id="$release_version-$release_sha"
release_path="$root/releases/$release_id"
stage_path=""
backup_path=""
restore_path=""
previous_release="$(readlink -f "$root/current" 2>/dev/null || true)"
previous_version=""
service_stopped=0
backup_verified=0
deployment_verified=0

wait_for_health() {
  local expected_version=$1
  local response
  for _attempt in $(seq 1 30); do
    response="$(curl --fail --silent --show-error --max-time 3 http://127.0.0.1:53335/healthz 2>/dev/null || true)"
    if [[ -n "$response" ]] && printf '%s' "$response" | python3 -c \
      'import json,sys; body=json.load(sys.stdin); sys.exit(0 if body.get("ok") is True and body.get("version") == sys.argv[1] else 1)' \
      "$expected_version"; then
      return 0
    fi
    sleep 2
  done
  return 1
}

read_running_service_version() {
  local response
  response="$(curl --fail --silent --show-error --max-time 3 http://127.0.0.1:53335/healthz 2>/dev/null || true)"
  [[ -n "$response" ]] || return 1
  printf '%s' "$response" | python3 -c '
import json, re, sys
try:
    body = json.load(sys.stdin)
except (json.JSONDecodeError, UnicodeDecodeError):
    sys.exit(1)
version = body.get("version")
if body.get("ok") is True and isinstance(version, str) and re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
    print(version)
    sys.exit(0)
sys.exit(1)
'
}

finish() {
  local exit_status=$?
  trap - EXIT

  if (( exit_status != 0 && service_stopped == 1 && deployment_verified == 0 )); then
    echo "部署失败，正在恢复部署前数据与程序" >&2
    systemctl --user stop passkey-web.service >/dev/null 2>&1 || true

    if (( backup_verified == 1 )); then
      restore_path="$(mktemp -d "$root/.restore-$release_sha.XXXXXX")"
      if tar -xzf "$backup_path/data-config.tar.gz" -C "$restore_path"; then
        if [[ -d "$root/data" && ! -e "$backup_path/failed-data" ]]; then
          mv "$root/data" "$backup_path/failed-data"
        fi
        if [[ -d "$restore_path/data" ]]; then
          mv "$restore_path/data" "$root/data"
        fi
        if [[ -f "$restore_path/users.json" ]]; then
          install -m 0600 "$restore_path/users.json" "$root/users.json"
        fi
        if [[ -f "$restore_path/web.env" ]]; then
          install -m 0600 "$restore_path/web.env" "$root/web.env"
        fi
      else
        echo "无法从已验证备份恢复数据；备份目录：$backup_path" >&2
      fi
    fi

    if [[ -n "$previous_release" && -x "$previous_release/pass-web" && -n "$previous_version" ]]; then
      local rollback_link="$root/.current-rollback-$release_sha"
      rm -f "$rollback_link"
      ln -s "$previous_release" "$rollback_link"
      mv -Tf "$rollback_link" "$root/current"
      if systemctl --user start passkey-web.service && wait_for_health "$previous_version"; then
        echo "已恢复版本 $previous_version；本次数据备份保存在 $backup_path" >&2
      else
        echo "旧版本未通过健康检查；人工检查 systemctl --user status passkey-web.service" >&2
      fi
    else
      echo "没有可用的上一版程序；数据备份保存在 $backup_path" >&2
    fi
  fi

  if [[ -n "$stage_path" && -d "$stage_path" ]]; then
    rm -rf -- "$stage_path"
  fi
  if [[ -n "$restore_path" && -d "$restore_path" ]]; then
    rm -rf -- "$restore_path"
  fi
  exit "$exit_status"
}
trap finish EXIT

[[ -f "$archive_path" ]] || {
  echo "服务器上找不到发布包：$archive_path" >&2
  exit 1
}
systemctl --user is-active --quiet passkey-web.service || {
  echo "Pass Web 服务未处于 active 状态，拒绝发布" >&2
  exit 1
}
[[ -n "$previous_release" && -x "$previous_release/pass-web" ]] || {
  echo "当前发布目录或旧版程序不可用，拒绝停止服务" >&2
  exit 1
}
if ! previous_version="$(read_running_service_version)"; then
  echo "无法从当前健康接口确认回滚版本，拒绝停止服务" >&2
  exit 1
fi
echo "已确认当前运行版本 $previous_version，可用于故障回滚"

if [[ "$(readlink -f "$root/current" 2>/dev/null || true)" == "$release_path" ]]; then
  if wait_for_health "$release_version"; then
    echo "版本 $release_version 已运行，无需重复部署"
    exit 0
  fi
fi
[[ ! -e "$release_path" ]] || {
  echo "目标发布目录已存在但不是当前版本；停止部署以保留现场：$release_path" >&2
  exit 1
}

stage_path="$(mktemp -d "$root/.stage-$release_sha.XXXXXX")"
mkdir -m 0700 "$stage_path/payload"
tar -tzf "$archive_path" > "$stage_path/archive-files.txt"
if grep -Eq '(^/|(^|/)\.\.(/|$))' "$stage_path/archive-files.txt"; then
  echo "发布包包含不安全路径" >&2
  exit 1
fi
tar --no-same-owner --no-same-permissions -xzf "$archive_path" -C "$stage_path/payload"
[[ -x "$stage_path/payload/pass-web" && -f "$stage_path/payload/dist/index.html" ]] || {
  echo "发布包缺少服务程序或网页入口" >&2
  exit 1
}
[[ "$(tr -d '[:space:]' < "$stage_path/payload/VERSION")" == "$release_version" ]] || {
  echo "发布包版本与工作流版本不一致" >&2
  exit 1
}
[[ "$(tr -d '[:space:]' < "$stage_path/payload/SOURCE_REVISION")" == "$release_sha" ]] || {
  echo "发布包提交号与工作流提交号不一致" >&2
  exit 1
}

systemctl --user stop passkey-web.service
service_stopped=1
if systemctl --user is-active --quiet passkey-web.service; then
  echo "Pass Web 停止失败，拒绝复制在线数据" >&2
  exit 1
fi

backup_path="$(mktemp -d "$root/backups/$(date -u +%Y%m%dT%H%M%SZ)-pre-$release_version.XXXXXX")"
# 按文件名排除任意层级的实例锁，避免把租户目录锁文件放入备份。
tar -C "$root" \
  --exclude='pass-web-instance.lock' \
  -czf "$backup_path/data-config.tar.gz" data users.json web.env
gzip -t "$backup_path/data-config.tar.gz"
(
  cd "$backup_path"
  sha256sum data-config.tar.gz > SHA256SUMS
  sha256sum --check SHA256SUMS
)
chmod 0600 "$backup_path/data-config.tar.gz" "$backup_path/SHA256SUMS"
printf '{"releaseVersion":"%s","sourceRevision":"%s","previousVersion":"%s"}\n' \
  "$release_version" "$release_sha" "$previous_version" > "$backup_path/manifest.json"
chmod 0600 "$backup_path/manifest.json"
backup_verified=1
echo "部署前数据备份已校验：$backup_path"

chmod -R u=rwX,go= "$stage_path/payload"
chmod 0700 "$stage_path/payload/pass-web"
mv "$stage_path/payload" "$release_path"
local_link="$root/.current-$release_sha"
rm -f "$local_link"
ln -s "$release_path" "$local_link"
mv -Tf "$local_link" "$root/current"

systemctl --user start passkey-web.service
if ! wait_for_health "$release_version"; then
  echo "新版本健康检查失败" >&2
  exit 1
fi

deployment_verified=1
service_stopped=0
rm -f "$archive_path"
echo "部署成功：Pass Web $release_version，提交 $release_sha"
echo "数据备份：$backup_path"
