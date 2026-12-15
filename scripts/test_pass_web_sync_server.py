#!/usr/bin/env python3
"""使用真实同步服务，在独立容器间制造一次可重复的并发写入。"""

from __future__ import annotations

import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import sys
import threading
from http import HTTPStatus

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "apps" / "sync_server_ubuntu"))

from pass_sync_server import AppConfig, PassSyncHTTPServer, SyncRequestHandler


class IdleAwareHandler(SyncRequestHandler):
    def handle_one_request(self) -> None:
        # 测试客户端可能在前次响应完成后直接关闭长连接。只标记等待下一条请求时的断开。
        previous_completed = getattr(self, "_completed", False)
        self.raw_requestline = None
        try:
            super().handle_one_request()
        except (ConnectionResetError, ConnectionAbortedError) as exc:
            if not previous_completed or self.raw_requestline is not None:
                raise
            self.close_connection = True
            print(f"PASS_TEST_CONNECTION_RESET phase=idle_after_response type={type(exc).__name__}", flush=True)
        else:
            self._completed = True


class ConcurrentHandler(IdleAwareHandler):
    def do_GET(self) -> None:
        if self.path == "/v2/sync/state" and self.server.test_fault == "offline":
            self.close_connection = True
            self._send_json(HTTPStatus.SERVICE_UNAVAILABLE, {"error": "TEST_OFFLINE"})
            return
        if self.path == "/__test/status":
            self.server.resolve_scope(self.headers.get("Authorization"))
            with self.server.race_lock:
                result = {
                    "arrivals": len(self.server.race_headers),
                    "ifMatch": list(self.server.race_headers),
                    "writes": list(self.server.race_writes),
                    "timedOut": self.server.race_timed_out,
                    "lostReceipts": self.server.lost_receipts,
                }
            self._send_json(HTTPStatus.OK, result)
            return
        super().do_GET()

    def do_POST(self) -> None:
        if self.path.startswith("/__test/fault/"):
            self.server.resolve_scope(self.headers.get("Authorization"))
            fault = self.path.removeprefix("/__test/fault/")
            if fault not in {"clear", "offline", "drop-write"}:
                self._send_json(HTTPStatus.BAD_REQUEST, {"error": "INVALID_TEST_FAULT"})
                return
            with self.server.race_lock:
                self.server.test_fault = fault
            self._send_json(HTTPStatus.OK, {"ok": True})
            return
        if self.path == "/__test/arm":
            self.server.resolve_scope(self.headers.get("Authorization"))
            with self.server.race_lock:
                self.server.race_barrier = threading.Barrier(2, timeout=12)
                self.server.race_headers = []
                self.server.race_writes = []
                self.server.race_timed_out = False
            self._send_json(HTTPStatus.OK, {"ok": True})
            return
        super().do_POST()

    def do_PUT(self) -> None:
        self.race_ticket = None
        barrier = None
        if self.path == "/v2/sync/state":
            if self.server.test_fault == "offline":
                self.close_connection = True
                self._send_json(HTTPStatus.SERVICE_UNAVAILABLE, {"error": "TEST_OFFLINE"})
                return
            with self.server.race_lock:
                if self.server.race_barrier is not None:
                    self.race_ticket = len(self.server.race_headers) + 1
                    self.server.race_headers.append(self.headers.get("If-Match"))
                    if self.race_ticket <= 2:
                        barrier = self.server.race_barrier
            if barrier is not None:
                # 两端均完成拉取后，才同时进入真实服务器的条件写入逻辑。
                try:
                    barrier.wait()
                except threading.BrokenBarrierError:
                    with self.server.race_lock:
                        self.server.race_timed_out = True
                    self._send_json(HTTPStatus.SERVICE_UNAVAILABLE, {"error": "TEST_CONCURRENT_WRITE_TIMEOUT"})
                    return
        super().do_PUT()

    def _send_json(self, status: HTTPStatus, payload: dict, **kwargs) -> None:
        if self.command == "PUT" and status == HTTPStatus.OK and payload.get("committed"):
            with self.server.race_lock:
                drop_receipt = self.server.test_fault == "drop-write"
                if drop_receipt:
                    self.server.test_fault = "clear"
                    self.server.lost_receipts += 1
            if drop_receipt:
                # 数据库已提交，主动断开连接模拟响应丢失，随后回读仍能看到提交。
                self.close_connection = True
                self.connection.shutdown(socket.SHUT_RDWR)
                return
        super()._send_json(status, payload, **kwargs)

    def send_response(self, code: int, message: str | None = None) -> None:
        if self.command == "PUT" and getattr(self, "race_ticket", None) is not None:
            with self.server.race_lock:
                self.server.race_writes.append({"ticket": self.race_ticket, "status": int(code)})
        super().send_response(code, message)

    def log_message(self, _format: str, *_args) -> None:
        # 测试日志只记录状态和阶段，合成密码及访问令牌也不输出。
        pass


def main() -> int:
    if len(sys.argv) != 3:
        raise SystemExit("用法：test_pass_web_sync_server.py 镜像名 工作目录")
    image = sys.argv[1]
    working_dir = Path(sys.argv[2]).resolve()
    token = secrets.token_urlsafe(24)
    extension_token = secrets.token_urlsafe(24)
    containers = []
    server = None
    server_thread = None
    try:
        config = AppConfig(
            host="127.0.0.1",
            port=0,
            db_path=working_dir / "sync" / "state.sqlite3",
            token_scopes={token: "default", extension_token: "extension"},
            rate_limit_per_minute=1000,
        )
        server = PassSyncHTTPServer((config.host, config.port), ConcurrentHandler, config)
        server.race_lock = threading.Lock()
        server.race_barrier = None
        server.race_headers = []
        server.race_writes = []
        server.race_timed_out = False
        server.test_fault = "clear"
        server.lost_receipts = 0
        server_thread = threading.Thread(target=server.serve_forever, daemon=True)
        server_thread.start()
        sync_port = server.server_address[1]
        web_ports = [int(value) for value in os.environ.get("PASS_WEB_SYNC_PORTS", "53338,53339").split(",")]
        if len(web_ports) != 2 or len(set(web_ports + [sync_port])) != 3:
            raise ValueError("需要两个独立的网页端端口")
        volumes = []
        for index, port in enumerate(web_ports):
            if not 1024 <= port <= 65535:
                raise ValueError("网页端端口必须在 1024 到 65535 之间")
            name = f"pass-web-sync-{os.getpid()}-{index}"
            containers.append(name)
            # 宿主机网络用于共享回环同步地址。两个容器分别使用匿名数据卷。
            subprocess.run(
                [
                    "docker", "run", "-d", "--name", name, "--network", "host",
                    "-e", "PASS_WEB_HOST=127.0.0.1",
                    "-e", f"PASS_WEB_PORT={port}",
                    image,
                ],
                check=True,
                stdout=subprocess.DEVNULL,
            )
            mounted = json.loads(subprocess.check_output(["docker", "inspect", name], text=True))
            volumes.extend(mount["Name"] for mount in mounted[0]["Mounts"] if mount["Destination"] == "/data")
        if len(volumes) != 2 or len(set(volumes)) != 2:
            raise RuntimeError("两个网页端没有各自独立的数据卷")
        print("PASS_WEB_DUAL_SYNC_ISOLATION_OK volumes=2", flush=True)
        environment = {
            **os.environ,
            "PASS_WEB_SYNC_TEST_TOKEN": token,
            "PASS_WEB_SYNC_TEST_URL": f"http://127.0.0.1:{sync_port}",
            "PASS_WEB_SYNC_PORTS": ",".join(map(str, web_ports)),
        }
        subprocess.run(
            ["node", str(ROOT / "scripts/test_pass_web_sync_browser.mjs")],
            env=environment,
            check=True,
            timeout=180,
        )
        extension_port = web_ports[1] + 1
        name = f"pass-extension-web-{os.getpid()}"
        containers.append(name)
        subprocess.run([
            "docker", "run", "-d", "--name", name, "--network", "host",
            "-e", "PASS_WEB_HOST=127.0.0.1", "-e", f"PASS_WEB_PORT={extension_port}", image,
        ], check=True, stdout=subprocess.DEVNULL)
        subprocess.run(
            ["node", str(ROOT / "scripts/test_pass_web_extension_browser.mjs")],
            env={**environment, "PASS_WEB_SYNC_TEST_TOKEN": extension_token,
                 "PASS_WEB_EXTENSION_PORT": str(extension_port)},
            check=True, timeout=180,
        )
        print("PASS_WEB_DUAL_SYNC_OK", flush=True)
        return 0
    except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as error:
        for name in containers:
            subprocess.run(["docker", "logs", "--tail", "50", name], check=False)
        return getattr(error, "returncode", 1) or 1
    finally:
        for name in containers:
            subprocess.run(
                ["docker", "rm", "-fv", name],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=False,
            )
        if server is not None:
            server.shutdown()
            server.server_close()
        if server_thread is not None:
            server_thread.join(timeout=5)


if __name__ == "__main__":
    raise SystemExit(main())
