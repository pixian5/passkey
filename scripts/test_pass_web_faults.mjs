#!/usr/bin/env node
// 使用独立合成保险库验证真实进程的保存故障、重启、解锁竞争及 HTTP 安全边界。
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import fs from "node:fs/promises";
import net from "node:net";
import os from "node:os";
import path from "node:path";

const binary = path.resolve(process.argv[2] || `apps/pass-web/target/debug/pass-web${process.platform === "win32" ? ".exe" : ""}`);
const root = await fs.mkdtemp(path.join(os.tmpdir(), "pass-web-faults-"));
const delay = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
let child;
let diagnostic = "";
try {
  const server = net.createServer();
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const port = server.address().port;
  await new Promise((resolve) => server.close(resolve));
  const data = path.join(root, "data");
  const base = `http://127.0.0.1:${port}`;
  const rpc = async (command, args = {}, headers = {}) => {
    const response = await fetch(`${base}/api/invoke/${command}`, {
      method: "POST", headers: { "content-type": "application/json", ...headers },
      body: JSON.stringify(args), signal: AbortSignal.timeout(60_000),
    });
    return { status: response.status, ...await response.json() };
  };
  const stop = async () => {
    if (child?.exitCode === null && child.signalCode === null) {
      const exited = once(child, "exit");
      child.kill();
      await exited;
    }
  };
  const boot = async () => {
    child = spawn(binary, [], {
      windowsHide: true, stdio: ["ignore", "pipe", "pipe"],
      env: { ...process.env, PASS_WEB_HOST: "127.0.0.1", PASS_WEB_PORT: String(port),
        PASS_WEB_DATA_DIR: data, PASS_WEB_STATIC_DIR: root, PASS_WEB_AUTH_TOKEN: "",
        PASS_WEB_REQUIRE_AUTH: "0", PASS_WEB_ALLOWED_HOSTS: "", PASS_WEB_ALLOWED_ORIGINS: "" },
    });
    child.stdout.on("data", (value) => { diagnostic += value; });
    child.stderr.on("data", (value) => { diagnostic += value; });
    for (let attempt = 0; attempt < 100; attempt += 1) {
      try { if ((await fetch(`${base}/healthz`)).ok) return; } catch { /* 等待进程监听 */ }
      assert.equal(child.exitCode, null, diagnostic);
      await delay(50);
    }
    assert.fail("测试进程未就绪");
  };
  await boot();
  const created = await rpc("create_account", { input: { sites: ["synthetic.invalid"], note: "before" } });
  assert.equal(created.status, 200);
  const id = created.result.recordId;
  const update = (note) => rpc("update_account", { id, input: { sites: ["synthetic.invalid"], note } });
  const readNote = async () => (await rpc("get_app_state")).result.activeAccounts[0].note;
  assert.equal((await update("after")).status, 200);
  assert.equal((await rpc("undo_last_operation")).status, 200);
  const marker = path.join(data, "pass-web-lock-transaction-v1.json");
  await fs.writeFile(marker, "{}");
  assert.equal((await rpc("create_folder", { name: "must-not-commit" })).status, 400);
  await fs.unlink(marker);
  await stop();
  await boot();
  assert.ok((await rpc("get_redo_status")).result);
  assert.equal((await rpc("redo_last_operation")).status, 200);
  assert.equal(await readNote(), "after");
  console.log("PASS_WEB_FAILED_SAVE_REDO_OK");

  for (const command of ["undo_last_operation", "redo_last_operation"]) {
    const previousNote = await readNote();
    const vault = path.join(data, "pass-web-vault-v1.enc");
    const saved = path.join(data, "saved-vault.enc");
    await fs.rename(vault, saved);
    await fs.mkdir(vault);
    assert.equal((await rpc(command)).status, 400);
    assert.equal(await readNote(), previousNote);
    await stop();
    await fs.rmdir(vault);
    await fs.rename(saved, vault);
    await boot();
    assert.equal(await readNote(), previousNote);
    assert.equal((await rpc(command)).status, 200);
  }
  console.log("PASS_WEB_FAILED_UNDO_REDO_RESTART_OK");

  const oldPassword = "synthetic-old-master";
  const newPassword = "synthetic-new-master";
  const finalPassword = "synthetic-final-master";
  assert.equal((await rpc("lock_enable", { password: oldPassword, confirm: oldPassword })).status, 200);
  const unlocking = rpc("lock_unlock", { password: oldPassword });
  await delay(30);
  assert.equal((await rpc("lock_change_password", {
    oldPassword, newPassword, confirm: newPassword,
  })).status, 200);
  const lateUnlock = await unlocking;
  assert.ok(lateUnlock.status === 200 || lateUnlock.error?.includes("LOCAL_CHANGED"));
  assert.equal((await rpc("lock_change_password", {
    oldPassword: newPassword, newPassword: finalPassword, confirm: finalPassword,
  })).status, 200);
  await stop();
  await boot();
  assert.equal((await rpc("lock_unlock", { password: oldPassword })).status, 400);
  assert.equal((await rpc("lock_unlock", { password: finalPassword })).status, 200);
  assert.equal(await readNote(), "after");
  console.log("PASS_WEB_UNLOCK_PASSWORD_RACE_OK");

  const blocked = await rpc("get_app_state", {}, { origin: "https://attacker.invalid" });
  assert.equal(blocked.status, 403);
  const response = await fetch(`${base}/api/invoke/get_app_state`, {
    method: "POST", headers: { "content-type": "application/json" }, body: "{}",
  });
  assert.equal(response.headers.get("cache-control"), "no-store");
  assert.equal(response.headers.get("x-frame-options"), "DENY");
  console.log("PASS_WEB_HTTP_BOUNDARY_OK");
  await stop();
} catch (error) {
  console.error(diagnostic);
  throw error;
} finally {
  if (child?.exitCode === null && child.signalCode === null) {
    const exited = once(child, "exit");
    child.kill();
    await exited;
  }
  // root 由 mkdtemp 创建且从未重算，只清除本次合成数据目录。
  await fs.rm(root, { recursive: true, force: true });
}
