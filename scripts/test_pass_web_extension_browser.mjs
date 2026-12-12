import assert from "node:assert/strict";
import { createHash, randomBytes } from "node:crypto";
import { setTimeout as delay } from "node:timers/promises";
import { mkdtemp, rm } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";

const { chromium } = await import(pathToFileURL(process.env.PASS_WEB_BROWSER_MODULE).href);
const profile = await mkdtemp(path.join(os.tmpdir(), "pass-extension-sync-"));
const extension = path.resolve("apps/extension_chrome_web");
const syncUrl = process.env.PASS_WEB_SYNC_TEST_URL;
const token = process.env.PASS_WEB_SYNC_TEST_TOKEN;
const webUrl = "http://127.0.0.1:" + process.env.PASS_WEB_EXTENSION_PORT;
const key = randomBytes(32).toString("base64url");
const context = await chromium.launchPersistentContext(profile, {
  channel: "chromium",
  headless: true,
  args: ["--disable-extensions-except=" + extension, "--load-extension=" + extension],
});
const errors = [];

async function ext(page, command, args = {}) {
  return page.evaluate(async ({ command, args }) => {
    return window.__PASS_EXTENSION_INVOKE__(command, args);
  }, { command, args });
}
async function web(command, args = {}) {
  const response = await fetch(webUrl + "/api/invoke/" + command, {
    method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(args),
  });
  const body = await response.json();
  assert.ok(response.ok, command + " 失败");
  return body.result;
}
async function merge(page) {
  const result = await ext(page, "sync_now_mode", { mode: "merge", forceOutboxRetry: true });
  assert.equal(result.report.ok, true, result.report.code || "扩展同步失败");
  assert.equal(result.report.pendingRetry, false);
}
async function syncWeb(mode = "merge") {
  const result = await web("sync_now_mode", { mode, forceOutboxRetry: true });
  assert.equal(result.report.ok, true);
}
async function syncRequest(route, method = "GET") {
  const response = await fetch(syncUrl + route, {
    method, headers: { Authorization: "Bearer " + token }, signal: AbortSignal.timeout(5000),
  });
  assert.ok(response.ok, "同步测试控制请求失败");
  return response.json();
}
async function only(page) {
  const state = await ext(page, "get_app_state");
  assert.equal(state.activeAccounts.length, 1);
  return state.activeAccounts[0];
}

try {
  for (let attempt = 0; attempt < 30; attempt += 1) {
    try {
      if ((await fetch(webUrl + "/healthz")).ok) break;
    } catch {}
    await delay(250);
  }
  let worker = context.serviceWorkers()[0];
  if (!worker) worker = await context.waitForEvent("serviceworker");
  const id = new URL(worker.url()).host;
  const page = await context.newPage();
  page.on("pageerror", (error) => errors.push(error.message));
  await page.goto("chrome-extension://" + id + "/web-options.html");
  await page.waitForFunction(() => typeof window.__PASS_EXTENSION_INVOKE__ === "function");
  await ext(page, "set_device_name", { deviceName: "Actual-Extension" });
  const settings = { enabled: true, baseUrl: syncUrl, authToken: token, encryptionKey: key, mode: "merge" };
  await ext(page, "set_sync_settings", { settings });
  await web("set_sync_settings", { settings });
  await web("set_device_name", { deviceName: "Actual-Web" });
  const created = await ext(page, "create_account", {
    input: { sites: ["extension-sync.invalid"], username: "before", password: "synthetic-initial", note: "before" },
  });
  await merge(page);
  await syncWeb();
  assert.equal((await web("get_app_state")).activeAccounts[0].recordId, created.recordId);

  // 两套实现分别编辑独立字段，再交换同步，真实 IndexedDB 和消息广播都参与。
  await ext(page, "update_account", {
    id: created.recordId,
    input: { ...created, password: "synthetic-extension", note: "extension-note" },
  });
  const webAccount = (await web("get_app_state")).activeAccounts[0];
  await web("update_account", {
    id: webAccount.recordId, input: { ...webAccount, username: "web-user" },
  });
  await merge(page);
  await syncWeb();
  await merge(page);
  const combined = await only(page);
  const remote = (await web("get_app_state")).activeAccounts[0];
  assert.equal(combined.password, "synthetic-extension");
  assert.equal(combined.username, "web-user");
  assert.equal(combined.note, "extension-note");
  for (const field of ["recordId", "username", "password", "note"]) assert.deepEqual(combined[field], remote[field]);
  console.log("PASS_EXTENSION_WEB_MERGE_OK");

  // 两个真实管理页共享加密工作区，但旧版本表单不能覆盖先提交的修改。
  const second = await context.newPage();
  await second.goto("chrome-extension://" + id + "/web-options.html");
  await second.waitForFunction(() => typeof window.__PASS_EXTENSION_INVOKE__ === "function");
  const revision = (await ext(second, "get_app_state")).businessRevision;
  await ext(page, "update_account", { id: combined.recordId, input: { ...combined, note: "fresh" }, expectedRevision: revision });
  await assert.rejects(() => ext(second, "update_account", {
    id: combined.recordId, input: { ...combined, note: "stale" }, expectedRevision: revision,
  }), /LOCAL_CHANGED/);
  await second.close();
  console.log("PASS_EXTENSION_STALE_PAGE_OK");

  // 关闭管理页并终止实际后台，然后新页面唤醒后台继续同步。
  const session = await context.newCDPSession(page);
  const targets = await session.send("Target.getTargets");
  const target = targets.targetInfos.find((target) => target.type === "service_worker" && target.url.startsWith("chrome-extension://" + id));
  assert.ok(target, "没有找到扩展后台进程");
  await session.send("Target.closeTarget", { targetId: target.targetId });
  await page.close();
  const reopened = await context.newPage();
  reopened.on("pageerror", (error) => errors.push(error.message));
  await reopened.goto("chrome-extension://" + id + "/web-options.html");
  await reopened.waitForFunction(() => typeof window.__PASS_EXTENSION_INVOKE__ === "function");
  await merge(reopened);
  await syncWeb();
  assert.equal((await web("get_app_state")).activeAccounts[0].note, "fresh");
  assert.equal((await only(reopened)).password, "synthetic-extension");
  assert.deepEqual(errors, []);
  console.log("PASS_EXTENSION_WORKER_RESTART_OK");

  // 服务暂时不可用时保留本地编辑，恢复后完成真正的网络交换。
  await syncRequest("/__test/fault/offline", "POST");
  const beforeOffline = await only(reopened);
  await ext(reopened, "update_account", {
    id: beforeOffline.recordId, input: { ...beforeOffline, note: "offline-edit" },
  });
  const offline = await ext(reopened, "sync_now_mode", { mode: "merge", forceOutboxRetry: true });
  assert.equal(offline.report.ok, false);
  assert.equal((await only(reopened)).note, "offline-edit");
  await syncRequest("/__test/fault/clear", "POST");
  await merge(reopened);
  await syncWeb();
  assert.equal((await web("get_app_state")).activeAccounts[0].note, "offline-edit");
  console.log("PASS_EXTENSION_OFFLINE_RECOVERY_OK");

  // 成功写入后的回执丢失应由回读确认，重复同步不产生重复服务器版本。
  const versionsBefore = (await syncRequest("/v2/sync/versions")).versions.length;
  const beforeLost = await only(reopened);
  await ext(reopened, "update_account", {
    id: beforeLost.recordId, input: { ...beforeLost, note: "lost-receipt-edit" },
  });
  await syncRequest("/__test/fault/drop-write", "POST");
  await merge(reopened);
  assert.equal((await syncRequest("/__test/status")).lostReceipts, 1);
  await merge(reopened);
  assert.equal((await syncRequest("/v2/sync/versions")).versions.length, versionsBefore + 1);
  await syncWeb();
  assert.equal((await web("get_app_state")).activeAccounts[0].note, "lost-receipt-edit");
  console.log("PASS_EXTENSION_LOST_RECEIPT_OK");

  // 有明确字段时间的空值必须覆盖旧值，不能在合并时被非空启发式复活。
  const beforeClear = await only(reopened);
  await ext(reopened, "update_account", {
    id: beforeClear.recordId, input: { ...beforeClear, password: "", note: "" },
  });
  await merge(reopened);
  await syncWeb();
  await merge(reopened);
  for (const account of [await only(reopened), (await web("get_app_state")).activeAccounts[0]]) {
    assert.equal(account.password, "");
    assert.equal(account.note, "");
  }
  console.log("PASS_EXTENSION_CLEAR_FIELDS_OK");

  const folderA = await ext(reopened, "create_folder", { name: "合成文件夹甲" });
  const folderB = await ext(reopened, "create_folder", { name: "合成文件夹乙" });
  await ext(reopened, "set_account_folders", { id: created.recordId, folderIds: [folderA.id, folderB.id] });
  await merge(reopened);
  await syncWeb();
  await web("set_account_folders", { id: created.recordId, folderIds: [folderB.id] });
  await syncWeb();
  await merge(reopened);
  await syncWeb();
  for (const account of [await only(reopened), (await web("get_app_state")).activeAccounts[0]]) {
    assert.deepEqual(account.folderIds, [folderB.id]);
    assert.ok(account.folderMemberships.some((item) => item.folderId === folderA.id && item.isDeleted));
  }
  const another = await ext(reopened, "create_account", {
    input: { sites: ["order-sync.invalid"], username: "order-user", password: "synthetic-order" },
  });
  await ext(reopened, "reorder_accounts", { scopeId: "all", orderedIds: [created.recordId, another.recordId] });
  await ext(reopened, "reorder_folders", { orderedIds: [folderB.id, folderA.id] });
  await merge(reopened);
  await syncWeb();
  await merge(reopened);
  for (const state of [await ext(reopened, "get_app_state"), await web("get_app_state")]) {
    assert.deepEqual(state.allRegularAccountIds, [created.recordId, another.recordId]);
  }
  const folderOrder = (await ext(reopened, "get_app_state")).folders
    .filter((item) => item.id === folderA.id || item.id === folderB.id).map((item) => item.id);
  assert.deepEqual(folderOrder, [folderB.id, folderA.id]);
  console.log("PASS_EXTENSION_MEMBERSHIP_ORDER_OK");

  // 先提供旧密钥，再切换当前密钥；另一端通过旧密钥读入后也改用新密钥。
  const newKey = randomBytes(32).toString("base64url");
  await ext(reopened, "set_ui_prefs", { prefs: { previousEncryptionKey: key } });
  await ext(reopened, "set_sync_settings", { settings: { ...settings, encryptionKey: newKey } });
  await merge(reopened);
  const newKeyId = "k1-" + createHash("sha256").update(Buffer.from(newKey, "base64url")).digest("hex").slice(0, 16);
  assert.equal((await syncRequest("/v2/sync/state")).keyId, newKeyId);
  await web("set_ui_prefs", { prefs: { previousEncryptionKey: key } });
  await web("set_sync_settings", { settings: { ...settings, encryptionKey: newKey } });
  await syncWeb();
  await merge(reopened);
  const rotated = (await web("get_app_state")).activeAccounts.find((item) => item.recordId === another.recordId);
  assert.equal(rotated.password, "synthetic-order");
  assert.equal((await syncRequest("/v2/sync/state")).keyId, newKeyId);
  assert.deepEqual(errors, []);
  console.log("PASS_EXTENSION_KEY_ROTATION_OK");
} finally {
  await context.close();
  await rm(profile, { recursive: true, force: true });
}
