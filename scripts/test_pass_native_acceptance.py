#!/usr/bin/env python3
"""本机三端验收。所有服务绑定回环地址，使用全新的临时库与合成账号。"""
import os
from pathlib import Path
import secrets
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

from test_pass_web_sync_server import ROOT, AppConfig, ConcurrentHandler, PassSyncHTTPServer


def main():
    binary, desktop = (Path(p).resolve(strict=True) for p in sys.argv[1:3])
    os.chdir(ROOT)
    with tempfile.TemporaryDirectory(prefix="pass-native-") as tmp:
        base = Path(tmp)
        tokens = [secrets.token_urlsafe(24) for _ in range(2)]
        config = AppConfig("127.0.0.1", 0, base / "sync.db", dict(zip(tokens, ["default", "extension"])),
                           rate_limit_per_minute=1000)
        server = PassSyncHTTPServer((config.host, 0), ConcurrentHandler, config)
        server.race_lock = threading.Lock()
        server.race_barrier = None
        server.race_headers, server.race_writes = [], []
        server.race_timed_out = False
        server.test_fault = "clear"
        server.lost_receipts = 0
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        ports, children = [], []
        try:
            for index in range(3):
                with socket.socket() as reserved:
                    reserved.bind(("127.0.0.1", 0))
                    port = reserved.getsockname()[1]
                ports.append(str(port))
                child = subprocess.Popen([str(binary)], env={**os.environ, "PASS_WEB_HOST": "127.0.0.1",
                    "PASS_WEB_PORT": str(port), "PASS_WEB_DATA_DIR": str(base / str(index)),
                    "PASS_WEB_STATIC_DIR": str(ROOT / "apps/codex-tauri/dist"), "PASS_WEB_AUTH_TOKEN": "",
                    "PASS_WEB_USERS_FILE": "", "PASS_WEB_REQUIRE_AUTH": "0"}, cwd=tmp, stdout=subprocess.DEVNULL)
                children.append(child)
                for _ in range(100):
                    if child.poll() is not None:
                        raise RuntimeError("隔离网页进程提前退出")
                    try:
                        with urllib.request.urlopen(f"http://127.0.0.1:{port}/healthz", timeout=1):
                            break
                    except OSError:
                        time.sleep(.1)
                else:
                    raise RuntimeError("网页启动超时")
            env = {**os.environ, "PASS_WEB_SYNC_PORTS": ",".join(ports[:2]), "PASS_WEB_EXTENSION_PORT": ports[2],
                   "PASS_WEB_SYNC_TEST_URL": f"http://127.0.0.1:{server.server_port}"}
            failures = []
            # 分开运行，单项失败也要得到其他端的结果。
            for name, args, token in [("desktop_protection_cli", [str(desktop)], ""),
                                      ("pass_web_performance", [ports[2]], ""),
                                      ("pass_web_sync_browser", [], tokens[0]),
                                      ("pass_web_extension_browser", [], tokens[1])]:
                try:
                    subprocess.run(["node", f"scripts/test_{name}.mjs", *args],
                                   env={**env, "PASS_WEB_SYNC_TEST_TOKEN": token}, timeout=240, check=True)
                except (subprocess.CalledProcessError, subprocess.TimeoutExpired):
                    failures.append(name)
            if failures:
                raise RuntimeError("验收失败 " + ", ".join(failures))
            print("PASS_NATIVE_ACCEPTANCE_OK")
        finally:
            for child in children:
                if child.poll() is None:
                    child.terminate()
                child.wait(timeout=10)
            server.shutdown()
            server.server_close()
            thread.join(5)


if __name__ == "__main__":
    main()
