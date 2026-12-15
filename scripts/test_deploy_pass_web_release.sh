#!/usr/bin/env bash
set -Eeuo pipefail

repo_root="$(cd "$(dirname "$0")/.." && pwd)"
test_root="$(mktemp -d "${TMPDIR:-/tmp}/pass-web-deploy-test.XXXXXX")"
trap 'rm -rf -- "$test_root"' EXIT

mock_bin="$test_root/mock-bin"
home_root="$test_root/home"
root="$home_root/passkey-web"
old_release="$root/releases/2.3.5-initial"
mkdir -p "$mock_bin" "$root/incoming" "$root/releases" "$root/backups" "$root/data" "$old_release/dist"
export HOME="$home_root"
export PASS_WEB_TEST_STATE="$test_root/service-state"
export PATH="$mock_bin:$PATH"
printf 'active\n' > "$PASS_WEB_TEST_STATE"
printf 'original encrypted vault bytes\n' > "$root/data/pass-web-vault-v1.enc"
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

sha_three="3333333333333333333333333333333333333333"
make_release 2.3.7 "$sha_three"
export PASS_WEB_TEST_FAIL_VERSION=2.3.7
if bash "$repo_root/scripts/deploy_pass_web_release.sh" 2.3.7 "$sha_three" "pass-web-$sha_three.tar.gz" \
  > "$test_root/failure.log" 2>&1; then
  echo "故障注入的版本意外部署成功" >&2
  exit 1
fi
unset PASS_WEB_TEST_FAIL_VERSION

[[ "$(readlink -f "$root/current")" == "$successful_release" ]]
[[ "$(cat "$root/current/VERSION")" == 2.3.6 ]]
[[ "$(cat "$PASS_WEB_TEST_STATE")" == active ]]
grep -q 'original encrypted vault bytes' "$root/data/pass-web-vault-v1.enc"
cmp "$root/users.json" <(printf '{"users":["test-admin"]}\n')
cmp "$root/web.env" <(printf 'PASS_WEB_REQUIRE_AUTH=1\n')
# 备份目录下的 failed-data 文件位于相对深度 3。
failed_data="$(find "$root/backups" -mindepth 3 -maxdepth 3 -type f -path '*/failed-data/pass-web-vault-v1.enc' -print -quit)"
[[ -n "$failed_data" ]]
grep -q 'mutated by failed release' "$failed_data"
grep -q '已恢复版本 2.3.6' "$test_root/failure.log"

echo PASS_PASS_WEB_DEPLOY_BACKUP_AND_ROLLBACK
