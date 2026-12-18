#!/usr/bin/env bash
set -Eeuo pipefail

repo_root="$(cd "$(dirname "$0")/.." && pwd)"
test_root="$(mktemp -d "${TMPDIR:-/tmp}/pass-web-deploy-test.XXXXXX")"
trap 'rm -rf -- "$test_root"' EXIT
on_test_exit() {
  local exit_status=$?
  trap - EXIT
  if (( exit_status != 0 )); then
    printf '部署隔离回归失败：line=%s command=%s\n' "\${BASH_LINENO[0]:-unknown}" "\${BASH_COMMAND:-unknown}" >&2
    find "$test_root" -maxdepth 1 -type f -name '*.log' -print -exec cat {} \; >&2
  fi
  rm -rf -- "$test_root"
  exit "$exit_status"
}
trap 'on_test_exit' EXIT
on_test_error() {
  local line=$1
  local command=$2
  printf '部署隔离回归断言失败：line=%s command=%s\n' "$line" "$command" >&2
  find "$test_root" -maxdepth 1 -type f -name '*.log' -print -exec cat {} \; >&2
}
trap 'on_test_error "$LINENO" "$BASH_COMMAND"' ERR

mock_bin="$test_root/mock-bin"
home_root="$test_root/home"
root="$home_root/passkey-web"
old_release="$root/releases/2.3.5-initial"
mkdir -p "$mock_bin" "$root/incoming" "$root/releases" "$root/backups" "$root/data/history" "$root/data/tenants/test-tenant-a/history" "$root/data/tenants/test-tenant-a/nested/cache" "$root/data/tenants/test-tenant-b/history" "$old_release/dist"
export HOME="$home_root"
export PASS_WEB_TEST_STATE="$test_root/service-state"
export PASS_WEB_TEST_MUTATE_HISTORY=0
export PATH="$mock_bin:$PATH"
printf 'active\n' > "$PASS_WEB_TEST_STATE"
printf 'original encrypted vault bytes\n' > "$root/data/pass-web-vault-v1.enc"
printf 'synthetic encrypted root history index\n' > "$root/data/pass-web-history-index-v1.enc"
printf 'synthetic encrypted root history entry\n' > "$root/data/history/root-entry.enc"
printf 'synthetic encrypted tenant A vault\n' > "$root/data/tenants/test-tenant-a/pass-web-vault-v1.enc"
printf 'synthetic encrypted tenant A history index\n' > "$root/data/tenants/test-tenant-a/pass-web-history-index-v1.enc"
printf 'synthetic encrypted tenant A history entry\n' > "$root/data/tenants/test-tenant-a/history/tenant-a-entry.enc"
printf 'synthetic encrypted tenant B vault\n' > "$root/data/tenants/test-tenant-b/pass-web-vault-v1.enc"
printf 'synthetic encrypted tenant B history index\n' > "$root/data/tenants/test-tenant-b/pass-web-history-index-v1.enc"
printf 'synthetic encrypted tenant B history entry\n' > "$root/data/tenants/test-tenant-b/history/tenant-b-entry.enc"
# 根库、租户库和更深目录都放入锁文件，备份必须按文件名递归排除。
printf 'root lock fixture\n' > "$root/data/pass-web-instance.lock"
printf 'tenant lock fixture\n' > "$root/data/tenants/test-tenant-a/pass-web-instance.lock"
printf 'nested lock fixture\n' > "$root/data/tenants/test-tenant-a/nested/cache/pass-web-instance.lock"
printf '{"users":["test-admin"]}\n' > "$root/users.json"
printf 'PASS_WEB_REQUIRE_AUTH=1\n' > "$root/web.env"
# 模拟旧版目录缺少 VERSION：回滚版本必须从运行中的健康接口读取。
printf 'fixture\n' > "$old_release/dist/index.html"
printf '#!/bin/sh\nexit 0\n' > "$old_release/pass-web"
chmod 0700 "$old_release/pass-web"
ln -s "$old_release" "$root/current"

cat > "$mock_bin/systemctl" <<'MOCK_SYSTEMCTL'
#!/usr/bin/env bash
set -Eeuo pipefail
# 去掉 systemctl --user 的模式参数，再按服务动作模拟状态。
if [[ "${1:-}" == --user ]]; then
  shift
fi
case "${1:-}" in
  is-active)
    [[ "$(cat "$PASS_WEB_TEST_STATE")" == active ]]
    ;;
  stop)
    printf 'inactive\n' > "$PASS_WEB_TEST_STATE"
    ;;
  start)
    printf 'active\n' > "$PASS_WEB_TEST_STATE"
    current_release="$(readlink -f "$HOME/passkey-web/current")"
    if [[ -f "$current_release/VERSION" ]]; then
      current_version="$(cat "$current_release/VERSION")"
    else
      current_version="$(basename "$current_release" | cut -d- -f1)"
    fi
    if [[ "${PASS_WEB_TEST_FAIL_VERSION:-}" == "$current_version" ]]; then
      printf 'mutated by failed release\n' > "$HOME/passkey-web/data/pass-web-vault-v1.enc"
      if [[ "$PASS_WEB_TEST_MUTATE_HISTORY" == 1 ]]; then
        printf 'mutated history by failed release\n' > "$HOME/passkey-web/data/tenants/test-tenant-a/history/tenant-a-entry.enc"
        printf 'new history written by failed release\n' > "$HOME/passkey-web/data/tenants/test-tenant-a/history/failed-release-entry.enc"
      fi
    fi
    ;;
  *)
    echo "unexpected systemctl command" >&2
    exit 2
    ;;
esac
MOCK_SYSTEMCTL
cat > "$mock_bin/curl" <<'MOCK_CURL'
#!/usr/bin/env bash
set -Eeuo pipefail
current_release="$(readlink -f "$HOME/passkey-web/current")"
if [[ -f "$current_release/VERSION" ]]; then
  current_version="$(cat "$current_release/VERSION")"
else
  current_version="$(basename "$current_release" | cut -d- -f1)"
fi
if [[ "${PASS_WEB_TEST_FAIL_VERSION:-}" == "$current_version" ]]; then
  printf '{"ok":false,"service":"pass-web","version":"%s"}\n' "$current_version"
else
  printf '{"ok":true,"service":"pass-web","version":"%s"}\n' "$current_version"
fi
MOCK_CURL
cat > "$mock_bin/sleep" <<'MOCK_SLEEP'
#!/usr/bin/env bash
exit 0
MOCK_SLEEP
chmod 0700 "$mock_bin/systemctl" "$mock_bin/curl" "$mock_bin/sleep"

make_release() {
  local version=$1
  local revision=$2
  local payload="$test_root/payload-$revision"
  mkdir -p "$payload/dist"
  printf 'synthetic static test page\n' > "$payload/dist/index.html"
  printf '#!/bin/sh\nexit 0\n' > "$payload/pass-web"
  chmod 0700 "$payload/pass-web"
  printf '%s\n' "$version" > "$payload/VERSION"
  printf '%s\n' "$revision" > "$payload/SOURCE_REVISION"
  tar -C "$payload" -czf "$root/incoming/pass-web-$revision.tar.gz" \
    pass-web dist VERSION SOURCE_REVISION
}

sha_one="1111111111111111111111111111111111111111"
make_release 2.3.6 "$sha_one"
# 显式用 Bash 执行，避免 Windows 工作区上传后丢失可执行权限位。
export PASS_WEB_TEST_FAIL_VERSION=2.3.6
if bash "$repo_root/scripts/deploy_pass_web_release.sh" 2.3.6 "$sha_one" "pass-web-$sha_one.tar.gz" \
  > "$test_root/legacy-rollback.log" 2>&1; then
  echo "缺少 VERSION 的旧版回滚故障注入意外成功" >&2
  exit 1
fi
unset PASS_WEB_TEST_FAIL_VERSION
[[ "$(readlink -f "$root/current")" == "$old_release" ]]
[[ ! -e "$old_release/VERSION" ]]
[[ "$(cat "$PASS_WEB_TEST_STATE")" == active ]]
grep -q '已恢复版本 2.3.5' "$test_root/legacy-rollback.log"
grep -q 'original encrypted vault bytes' "$root/data/pass-web-vault-v1.enc"
legacy_failed_data="$(find "$root/backups" -mindepth 3 -maxdepth 3 -type f -path '*/failed-data/pass-web-vault-v1.enc' -print -quit)"
[[ -n "$legacy_failed_data" ]]
grep -q 'mutated by failed release' "$legacy_failed_data"

sha_two="2222222222222222222222222222222222222222"
make_release 2.3.6 "$sha_two"
bash "$repo_root/scripts/deploy_pass_web_release.sh" 2.3.6 "$sha_two" "pass-web-$sha_two.tar.gz" \
  > "$test_root/success.log" 2>&1

[[ "$(cat "$(readlink -f "$root/current")/VERSION")" == 2.3.6 ]]
[[ "$(cat "$PASS_WEB_TEST_STATE")" == active ]]
successful_release="$(readlink -f "$root/current")"
grep -q 'original encrypted vault bytes' "$root/data/pass-web-vault-v1.enc"
first_backup="$(find "$root/backups" -mindepth 1 -maxdepth 1 -type d -name '*pre-2.3.6*' -print -quit)"
[[ -n "$first_backup" ]]
[[ "$(stat -c '%a' "$first_backup")" == 700 ]]
[[ "$(stat -c '%a' "$first_backup/data-config.tar.gz")" == 600 ]]
(
  cd "$first_backup"
  sha256sum --check SHA256SUMS
)
tar -xOzf "$first_backup/data-config.tar.gz" data/pass-web-vault-v1.enc \
  > "$test_root/backup-vault.enc"
cmp "$root/data/pass-web-vault-v1.enc" "$test_root/backup-vault.enc"
cmp "$root/users.json" <(tar -xOzf "$first_backup/data-config.tar.gz" users.json)
cmp "$root/web.env" <(tar -xOzf "$first_backup/data-config.tar.gz" web.env)
if tar -tzf "$first_backup/data-config.tar.gz" | grep -qE '(^|/)pass-web-instance.lock$'; then
  echo "备份中意外包含某层级的实例锁文件" >&2
  exit 1
fi
# 将备份解到全新的隔离目录，逐项比对所有业务文件和历史载荷。
restore_probe="$test_root/fresh-restore"
mkdir -p "$restore_probe"
tar -xzf "$first_backup/data-config.tar.gz" -C "$restore_probe"
expected_paths="$(cd "$root" && find data -type f ! -name pass-web-instance.lock | sort)"
restored_paths="$(cd "$restore_probe" && find data -type f | sort)"
[[ "$expected_paths" == "$restored_paths" ]]
while IFS= read -r -d '' source_file; do
  relative_path="$(realpath --relative-to="$root" "$source_file")"
  cmp "$source_file" "$restore_probe/$relative_path"
done < <(find "$root/data" -type f ! -name pass-web-instance.lock -print0)
cmp "$root/users.json" "$restore_probe/users.json"
cmp "$root/web.env" "$restore_probe/web.env"

sha_three="3333333333333333333333333333333333333333"
make_release 2.3.7 "$sha_three"
export PASS_WEB_TEST_FAIL_VERSION=2.3.7
export PASS_WEB_TEST_MUTATE_HISTORY=1
if bash "$repo_root/scripts/deploy_pass_web_release.sh" 2.3.7 "$sha_three" "pass-web-$sha_three.tar.gz" \
  > "$test_root/failure.log" 2>&1; then
  echo "故障注入的版本意外部署成功" >&2
  exit 1
fi
unset PASS_WEB_TEST_FAIL_VERSION
export PASS_WEB_TEST_MUTATE_HISTORY=0

[[ "$(readlink -f "$root/current")" == "$successful_release" ]]
[[ "$(cat "$root/current/VERSION")" == 2.3.6 ]]
[[ "$(cat "$PASS_WEB_TEST_STATE")" == active ]]
grep -q 'original encrypted vault bytes' "$root/data/pass-web-vault-v1.enc"
cmp "$root/users.json" <(printf '{"users":["test-admin"]}\n')
cmp "$root/web.env" <(printf 'PASS_WEB_REQUIRE_AUTH=1\n')
# 以本次失败发布新增的历史文件定位备份，避免误选先前故障注入留下的 failed-data。
failed_history="$(find "$root/backups" -mindepth 6 -maxdepth 6 -type f \
  -path '*/failed-data/tenants/test-tenant-a/history/failed-release-entry.enc' -print -quit)"
[[ -n "$failed_history" ]]
failed_data_root="$(dirname "$(dirname "$(dirname "$(dirname "$failed_history")")")")"
failed_data="$failed_data_root/pass-web-vault-v1.enc"
[[ -f "$failed_data" ]]
grep -q 'mutated by failed release' "$failed_data"
grep -q 'mutated history by failed release' "$failed_data_root/tenants/test-tenant-a/history/tenant-a-entry.enc"
grep -q 'new history written by failed release' "$failed_data_root/tenants/test-tenant-a/history/failed-release-entry.enc"
cmp "$root/data/tenants/test-tenant-a/history/tenant-a-entry.enc" <(printf 'synthetic encrypted tenant A history entry\n')
grep -q '已恢复版本 2.3.6' "$test_root/failure.log"

echo PASS_PASS_WEB_DEPLOY_BACKUP_AND_ROLLBACK
