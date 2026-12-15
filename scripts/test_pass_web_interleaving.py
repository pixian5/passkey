#!/usr/bin/env python3
"""真实网页进程对慢网络、并发编辑/撤销/删除及崩溃的交错回归。只使用合成库。"""
from __future__ import annotations

import contextlib
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "apps/sync_server_ubuntu"))
from test_pass_web_sync_server import AppConfig, PassSyncHTTPServer, IdleAwareHandler


class SlowHandler(IdleAwareHandler):
    def do_GET(self):
        if self.path == "/v2/sync/state" and self.server.armed:
            self.server.arrived.set()
            self.server.release.wait(12)
        super().do_GET()

    def log_message(self, *_args):
        pass


def main():
    binary = str(Path(sys.argv[1]).resolve())
    with tempfile.TemporaryDirectory(prefix="pass-interleave-") as temporary:
        work = Path(temporary)
        config = AppConfig("127.0.0.1", 0, work / "sync.sqlite3", {"synthetic-token": "test"},
                           rate_limit_per_minute=10000)
        server = PassSyncHTTPServer(("127.0.0.1", 0), SlowHandler, config)
        server.armed = False
        server.arrived = threading.Event()
        server.release = threading.Event()
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        with socket.socket() as reserved:
            reserved.bind(("127.0.0.1", 0))
            port = reserved.getsockname()[1]
        base = f"http://127.0.0.1:{port}"
        process = None

        def rpc(command, args=None):
            request = urllib.request.Request(f"{base}/api/invoke/{command}",
                json.dumps(args or {}).encode(), {"Content-Type": "application/json"})
            try:
                with urllib.request.urlopen(request, timeout=25) as response:
                    return response.status, json.load(response)
            except urllib.error.HTTPError as error:
                with error:
                    return error.code, json.load(error)

        def start():
            nonlocal process
            process = subprocess.Popen([binary], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                env={**os.environ, "PASS_WEB_HOST": "127.0.0.1", "PASS_WEB_PORT": str(port),
                     "PASS_WEB_DATA_DIR": str(work / "vault"), "PASS_WEB_STATIC_DIR": str(work),
                     "PASS_WEB_AUTH_TOKEN": "", "PASS_WEB_USERS_FILE": "", "PASS_WEB_REQUIRE_AUTH": "0"})
            for _ in range(100):
                try:
                    with urllib.request.urlopen(base + "/healthz", timeout=1):
                        return
                except OSError:
                    time.sleep(.05)
            raise AssertionError("网页进程未启动")

        try:
            start()
            status, created = rpc("create_account", {"input": {"sites": ["synthetic.invalid"], "note": "initial"}})
            assert status == 200, created
            record_id = created["result"]["recordId"]
            status, value = rpc("set_sync_settings", {"settings": {"enabled": True,
                "baseUrl": f"http://127.0.0.1:{server.server_port}", "authToken": "synthetic-token", "encryptionKey": ""}})
            assert status == 200, value
            assert rpc("sync_now")[0] == 200
            for command, args in [
                ("update_account", {"id": record_id, "input": {"sites": ["synthetic.invalid"], "note": "local-new"}}),
                ("soft_delete_account", {"id": record_id}),
                ("restore_account", {"id": record_id}),
                ("undo_last_operation", {}),
                ("redo_last_operation", {}),
            ]:
                server.arrived.clear()
                server.release.clear()
                server.armed = True
                result = []
                sync = threading.Thread(target=lambda: result.append(rpc("sync_now")))
                sync.start()
                assert server.arrived.wait(5), "未在网络边界停住"
                before = time.monotonic()
                assert rpc(command, args)[0] == 200, command
                assert time.monotonic() - before < 3, "慢网络不得持有本地保险库锁"
                expected = rpc("get_app_state")[1]["result"]
                server.armed = False
                server.release.set()
                sync.join(15)
                assert not sync.is_alive()
                assert result and result[0][0] == 400 and "本地数据已变化" in result[0][1]["error"], result
                assert rpc("get_app_state")[1]["result"] == expected
            # 同步停在网络时强制终止，重启后本地已提交状态仍完整。
            server.arrived.clear()
            server.release.clear()
            server.armed = True
            def crash_request():
                with contextlib.suppress(OSError):
                    rpc("sync_now")
            sync = threading.Thread(target=crash_request)
            sync.start()
            assert server.arrived.wait(5)
            process.kill()
            process.wait(5)
            server.armed = False
            server.release.set()
            sync.join(15)
            start()
            assert rpc("get_app_state")[1]["result"] == expected
            # 真实同步服务的默认 8 MiB 限制：超限不修改远端，保留本地且暂停自动重试。
            assert rpc("restore_all_deleted_accounts")[0] == 200
            remote_before = server.repository.get("test")
            assert rpc("update_account", {"id": record_id, "input": {
                "sites": ["synthetic.invalid"], "note": "x" * (9 * 1024 * 1024)}})[0] == 200
            oversized = rpc("sync_now")
            assert oversized[0] == 200, oversized
            assert oversized[1]["result"]["report"]["retryable"] is False, oversized
            assert oversized[1]["result"]["report"]["code"] == "PAYLOAD_TOO_LARGE", oversized
            report = oversized[1]["result"]["report"]
            assert report["payloadBytes"] > report["maxBodyBytes"] == 8 * 1024 * 1024
            assert server.repository.get("test") == remote_before
            # 暂停状态必须经得起进程重启，后台补偿不能覆盖后续编辑。
            process.kill()
            process.wait(5)
            start()
            queue = rpc("get_sync_outbox_status")[1]["result"]
            assert queue[0]["status"] == "paused", queue
            assert len(rpc("get_app_state")[1]["result"]["activeAccounts"][0]["note"]) == 9 * 1024 * 1024
            slept = rpc("sync_now_mode", {"mode": "merge", "resumeOutbox": True, "forceOutboxRetry": False})
            assert slept[1]["result"]["report"]["retryable"] is False, slept[0]
            assert server.repository.get("test") == remote_before
            assert rpc("update_account", {"id": record_id, "input": {
                "sites": ["synthetic.invalid"], "note": "reconnected"}})[0] == 200
            retry = rpc("sync_now_mode", {"mode": "merge", "forceOutboxRetry": True})
            assert retry[1]["result"]["report"]["ok"], retry[0]
            assert not rpc("get_sync_outbox_status")[1]["result"]
            assert rpc("get_app_state")[1]["result"]["activeAccounts"][0]["note"] == "reconnected"
            print("PASS_WEB_SLOW_SYNC_LOCAL_MUTATIONS_CRASH_OK")
            print("PASS_SYNC_8MIB_LIMIT_LOCAL_PRESERVED_OK")
        finally:
            server.release.set()
            if process and process.poll() is None:
                process.kill()
                process.wait(5)
            server.shutdown()
            server.server_close()
            thread.join(5)


if __name__ == "__main__":
    main()
