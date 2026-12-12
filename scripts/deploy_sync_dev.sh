#!/usr/bin/env bash
# 腾讯云开发实例：固定目录、按已验证提交发布，失败恢复程序和数据库。
set -euo pipefail
umask 077

commit="${1:?需要明确的提交 SHA}"
[[ "$commit" =~ ^[0-9a-f]{40}$ ]] || { echo "提交标识无效" >&2; exit 2; }
root="$HOME/passkey-dev"
mkdir -p "$root/releases" "$root/backups"
exec 9>"$root/deploy.lock"
flock -w 120 9
if [[ ! -d "$root/source/.git" ]]; then
  git clone --no-checkout https://github.com/pixian5/passkey.git "$root/source"
fi
if ! git -C "$root/source" cat-file -e "$commit^{commit}" 2>/dev/null ||
   ! git -C "$root/source" merge-base --is-ancestor "$commit" origin/master; then
  fetched=0
  for _attempt in 1 2 3; do
    if timeout 45 git -C "$root/source" -c http.version=HTTP/1.1 -c http.lowSpeedLimit=1024 -c http.lowSpeedTime=15 fetch origin master; then
      fetched=1
      break
    fi
  done
  [[ "$fetched" == 1 ]]
fi
git -C "$root/source" merge-base --is-ancestor "$commit" origin/master
release="$root/releases/$commit"
if [[ ! -d "$release" ]]; then
  temporary="$(mktemp -d "$root/releases/.new.XXXXXX")"
  git -C "$root/source" archive "$commit" | tar -x -C "$temporary"
  mv "$temporary" "$release"
fi
if [[ ! -x "$root/.venv/bin/python" ]]; then
  python3 -m venv --without-pip "$root/.venv"
fi
"$root/.venv/bin/python" -m py_compile "$release/apps/sync_server_ubuntu/pass_sync_server.py"
previous="$(readlink "$root/current" || true)"
backup="$root/backups/$(date -u +%Y%m%dT%H%M%SZ)-${commit:0:12}"
mkdir -p "$backup"
rollback() {
  status=$?
  trap - ERR
  set +e
  systemctl --user stop passkey-dev-sync.service
  if [[ -n "$previous" ]]; then
    ln -s "$previous" "$root/.rollback-$$"
    mv -Tf "$root/.rollback-$$" "$root/current"
  fi
  if [[ -f "$backup/backup-ready" ]]; then
    rm -f "$root/data/pass_sync.sqlite3-wal" "$root/data/pass_sync.sqlite3-shm"
    cp "$backup/pass_sync.sqlite3" "$root/data/pass_sync.sqlite3"
    chmod 600 "$root/data/pass_sync.sqlite3"
  fi
  if [[ -n "$previous" ]]; then systemctl --user start passkey-dev-sync.service; fi
  printf '开发部署失败，已恢复上一程序与数据：%s\n' "$previous" >&2
  exit "$status"
}
trap rollback ERR
systemctl --user stop passkey-dev-sync.service || true
if [[ -f "$root/data/pass_sync.sqlite3" ]]; then
  "$root/.venv/bin/python" - "$root/data/pass_sync.sqlite3" "$backup/pass_sync.sqlite3" <<'PY'
import contextlib
import sqlite3
import sys

# 先做一致性备份，再在新文件恢复并逐表比对，健康接口不能替代数据验收。
source_path, backup_path = sys.argv[1:]
with contextlib.closing(sqlite3.connect(source_path)) as source:
    with contextlib.closing(sqlite3.connect(backup_path)) as backup:
        source.backup(backup)
        assert backup.execute("PRAGMA integrity_check").fetchone()[0] == "ok"
        with contextlib.closing(sqlite3.connect(backup_path + ".restore-probe")) as restored:
            backup.backup(restored)
            tables = backup.execute("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name").fetchall()
            for (table,) in tables:
                quoted = '"' + table.replace('"', '""') + '"'
                assert backup.execute("SELECT * FROM " + quoted).fetchall() == restored.execute("SELECT * FROM " + quoted).fetchall()
print("PASS_DEV_BACKUP_RESTORE_OK")
PY
  touch "$backup/backup-ready"
fi
ln -s "$release" "$root/.current-$$"
mv -Tf "$root/.current-$$" "$root/current"
systemctl --user start passkey-dev-sync.service
healthy=0
for _attempt in $(seq 1 30); do
  if curl --fail --silent --max-time 2 http://127.0.0.1:55443/healthz >"$backup/health.json"; then
    healthy=1
    break
  fi
  sleep 1
done
[[ "$healthy" == 1 ]]
# 读取认证接口及已有密文，确认数据库可读、来源提交与当前发布一致。
"$root/.venv/bin/python" - "$root" "$commit" <<'PY'
import json
from pathlib import Path
import sys
import urllib.request

root, commit = Path(sys.argv[1]), sys.argv[2]
token = (root / "tokens.conf").read_text().strip().split("=", 1)[-1]
for endpoint in ("/v2/sync/versions", "/metrics"):
    request = urllib.request.Request("http://127.0.0.1:55443" + endpoint, headers={"Authorization": "Bearer " + token})
    with urllib.request.urlopen(request, timeout=5) as response:
        assert response.status == 200
        json.load(response)
assert (root / "current").resolve().name == commit
print("PASS_DEV_AUTHENTICATED_READ_OK")
PY
printf '%s\n' "$commit" >"$root/deployed-revision"
trap - ERR
printf 'PASS_DEV_DEPLOY_OK %s\n' "$commit"
