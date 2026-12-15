#!/usr/bin/env node
// 真实进程验证网页 32 MiB 边界，记录大库历史磁盘成本并验证重启与超限后仍可用。
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import net from "node:net";
import { initializeMergeEngine, mergeSyncPayloads } from "../core/pass_core/js/wasm_merge_engine.js";

const binary = path.resolve(process.argv[2]);
const root = await fs.mkdtemp(path.join(os.tmpdir(), "pass-limits-"));
let proc;
try {
  const reservation = net.createServer().listen(0, "127.0.0.1");
  await once(reservation, "listening");
  const port = reservation.address().port;
  await new Promise((resolve) => reservation.close(resolve));
  proc = spawn(binary, [], { windowsHide: true, stdio: "ignore", env: { ...process.env,
    PASS_WEB_HOST: "127.0.0.1", PASS_WEB_PORT: String(port), PASS_WEB_DATA_DIR: root,
    PASS_WEB_STATIC_DIR: root, PASS_WEB_USERS_FILE: "", PASS_WEB_AUTH_TOKEN: "", PASS_WEB_REQUIRE_AUTH: "0",
    PASS_WEB_HISTORY_MAX_BYTES: "", PASS_WEB_MAX_BODY_BYTES: String(32 * 1024 * 1024) } });
  const base = `http://127.0.0.1:${port}`;
  for (let i = 0; i < 100; i++) {
    try { if ((await fetch(`${base}/healthz`)).ok) break; } catch {}
    assert.equal(proc.exitCode, null);
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  const rpc = async (command, args) => {
    const response = await fetch(`${base}/api/invoke/${command}`, { method: "POST",
      headers: { "content-type": "application/json" }, body: JSON.stringify(args),
      signal: AbortSignal.timeout(90_000) });
    return { status: response.status, ...await response.json() };
  };
  const before = performance.now();
  const count = 10_000;
  const accounts = Array.from({ length: count }, (_, index) => ({
    recordId: `synthetic-${index}`, accountId: `synthetic-${index}`, sites: [`site-${index}.invalid`],
    username: `user-${index}`, password: "synthetic-password", note: "x".repeat(400),
    updatedAtMs: 100, createdAtMs: 100,
  }));
  const bundle = JSON.stringify({ schema: "pass.sync.bundle.v2", exportedAtMs: 100,
    payload: { accounts, folders: [], passkeys: [] } });
  const imported = await rpc("import_sync_bundle_text", { content: bundle, apply: true });
  assert.equal(imported.status, 200, JSON.stringify(imported));
  const mainBefore = (await fs.stat(path.join(root, "pass-web-vault-v1.enc"))).size;
  const importedState = (await rpc("get_app_state", {})).result;
  const actualId = importedState.activeAccounts.find((account) => account.username === "user-0").recordId;
  for (let i = 0; i < 20; i++) {
    assert.equal((await rpc("update_account", { id: actualId,
      input: { sites: ["site-0.invalid"], username: "user-0", password: "synthetic-password", note: `edit-${i}` } })).status, 200);
  }
  const mainAfter = (await fs.stat(path.join(root, "pass-web-vault-v1.enc"))).size;
  const histories = await fs.readdir(path.join(root, "history"));
  let historyBytes = 0;
  for (const item of histories) historyBytes += (await fs.stat(path.join(root, "history", item))).size;
  assert.ok(historyBytes <= 256 * 1024 * 1024, "历史载荷总占用应受到默认预算约束");
  assert.equal(histories.length, 21, "导入前快照及二十条编辑记录均应保留");
  assert.ok(historyBytes < mainBefore * 1.1, "连续小编辑应复用一个完整大库恢复点");
  assert.ok(mainAfter < mainBefore * 1.1, "主库不应内嵌每条全量历史");
  const overLimit = await rpc("set_device_name", { deviceName: "x".repeat(32 * 1024 * 1024) });
  assert.equal(overLimit.status, 413);
  assert.match(overLimit.error, /大小限制/);
  const live = await rpc("get_app_state", {});
  assert.equal(live.result.activeAccounts.length, count);
  assert.equal(live.result.activeAccounts.find((account) => account.recordId === actualId).note, "edit-19");
  await initializeMergeEngine(await fs.readFile("apps/extension_chrome_web/dist/wasm/pass_merge_wasm.wasm"));
  const wasm = mergeSyncPayloads({ accounts, folders: [], passkeys: [] }, { accounts: [], folders: [], passkeys: [] });
  assert.equal(wasm.accounts.length, count);
  assert.throws(() => mergeSyncPayloads({ accounts: [{ ...accounts[0], note: "x".repeat(33 * 1024 * 1024) }] }, {}), /内存限制/);
  const small = mergeSyncPayloads({ accounts: [], folders: [], passkeys: [] }, { accounts: [], folders: [], passkeys: [] });
  assert.equal(small.accounts.length, 0, "超限后模块必须继续可用");
  console.log("PASS_WEB_LIMITS_OK", JSON.stringify({ accounts: count, bundleBytes: Buffer.byteLength(bundle),
    mainBefore, mainAfter, historyBytes, historyFiles: histories.length, elapsedMs: Math.round(performance.now() - before) }));
} finally {
  if (proc?.exitCode === null && proc.signalCode === null) { const done = once(proc, "exit"); proc.kill(); await done; }
  await fs.rm(root, { recursive: true, force: true });
}
