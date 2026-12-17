#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "$0")/.." && pwd)"
compose_file="$repo_root/apps/pass-web/docker-compose.yml"
project_name="pass-web-lifecycle-${GITHUB_RUN_ID:-local}-$$"
test_port="${PASS_WEB_LIFECYCLE_PORT:-53336}"
[[ "$test_port" =~ ^[1-9][0-9]{3,4}$ ]] && (( test_port >= 1024 && test_port < 65535 )) || {
  echo '验收端口应在 1024 到 65534 之间' >&2
  exit 2
}
crash_port="$((test_port + 1))"
crash_container="${project_name}-crash-probe"
compose=(docker compose -p "$project_name" -f "$compose_file")
sync_work=""

# 固定回环地址并使用独立镜像，避免影响同一主机上的其他实例。
export PASS_WEB_IMAGE="$project_name:local"
export PASS_WEB_PORT="$test_port" PASS_WEB_BIND_ADDRESS=127.0.0.1
export PASS_WEB_TRUSTED_LOOPBACK_PROXY=1 PASS_WEB_AUTH_TOKEN=

cleanup() {
  local status=$?
  if (( status != 0 )); then
    "${compose[@]}" ps -a || true
    "${compose[@]}" logs --tail=100 pass-web || true
    docker logs --tail=100 "$crash_container" 2>/dev/null || true
  fi
  docker rm -fv "$crash_container" >/dev/null 2>&1 || true
  "${compose[@]}" down -v --remove-orphans >/dev/null 2>&1 || true
  docker image rm "$PASS_WEB_IMAGE" >/dev/null 2>&1 || true
  if [[ -n "$sync_work" ]]; then rm -rf -- "$sync_work"; fi
}
trap cleanup EXIT

wait_healthy_at() {
  local port="$1"
  for _attempt in $(seq 1 60); do
    if curl --fail --silent --max-time 3 "http://127.0.0.1:${port}/healthz" >/dev/null; then
      return 0
    fi
    sleep 1
  done
  return 1
}

check_browser() {
  if [[ -n "${PASS_WEB_BROWSER_MODULE:-}" ]]; then
    node "$repo_root/scripts/test_pass_web_browser.mjs" "$test_port" "$1"
  fi
}

"${compose[@]}" build pass-web
"${compose[@]}" up -d pass-web
wait_healthy_at "$test_port"
check_browser create

"${compose[@]}" restart pass-web
wait_healthy_at "$test_port"
check_browser restart

docker run -d \
  --name "$crash_container" \
  --restart unless-stopped \
  -p "127.0.0.1:${crash_port}:53335" \
  -e PASS_WEB_TRUSTED_LOOPBACK_PROXY=1 \
  --entrypoint /bin/sh \
  "$PASS_WEB_IMAGE" \
  -c '/usr/local/bin/pass-web & child=$!; echo "$child" >/tmp/pass-web-child.pid; wait "$child"' >/dev/null
wait_healthy_at "$crash_port"
restart_count_before="$(docker inspect "$crash_container" --format '{{.RestartCount}}')"
docker exec "$crash_container" sh -c 'kill -9 "$(cat /tmp/pass-web-child.pid)"' || true
for _attempt in $(seq 1 60); do
  restart_count_after="$(docker inspect "$crash_container" --format '{{.RestartCount}}')"
  if (( restart_count_after > restart_count_before )) && curl --fail --silent --max-time 3 "http://127.0.0.1:${crash_port}/healthz" >/dev/null; then
    break
  fi
  sleep 1
done
restart_count_after="$(docker inspect "$crash_container" --format '{{.RestartCount}}')"
if (( restart_count_after <= restart_count_before )); then
  echo "pass-web 进程异常终止后容器未发生真实重启（重启次数 ${restart_count_before} -> ${restart_count_after}）" >&2
  exit 1
fi
wait_healthy_at "$crash_port"
docker rm -fv "$crash_container" >/dev/null

container_before="$("${compose[@]}" ps -q pass-web)"
"${compose[@]}" up -d --force-recreate pass-web
container_after="$("${compose[@]}" ps -q pass-web)"
[[ -n "$container_before" && -n "$container_after" && "$container_before" != "$container_after" ]]
wait_healthy_at "$test_port"
check_browser recreate
if [[ -n "${PASS_WEB_BROWSER_MODULE:-}" ]]; then
  # 仅在本次临时容器运行浏览器恢复与损坏场景，结束后由 trap 删除数据卷。
  container_id="$(${compose[@]} ps -q pass-web)"
  node "$repo_root/scripts/test_pass_web_history_restore_browser.mjs" "$test_port" "$container_id"
fi

if [[ -n "${PASS_WEB_BROWSER_MODULE:-}" ]]; then
  # 虚拟环境位于项目目录，两个网页端和同步服务仅使用本轮合成数据。
  python_bin="$repo_root/.venv-pass-web-sync/bin/python"
  if [[ ! -x "$python_bin" ]]; then
    python3 -m venv --without-pip "$repo_root/.venv-pass-web-sync"
  fi
  sync_work="$(mktemp -d "${TMPDIR:-/tmp}/pass-web-sync.XXXXXX")"
  "$python_bin" "$repo_root/scripts/test_pass_web_sync_server.py" "$PASS_WEB_IMAGE" "$sync_work"
fi

echo "PASS_WEB_CONTAINER_LIFECYCLE_OK"
