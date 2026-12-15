import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { setTimeout as delay } from "node:timers/promises";
import { pathToFileURL } from "node:url";

const modulePath = process.env.PASS_WEB_BROWSER_MODULE;
assert.ok(modulePath, "缺少 Playwright 浏览器模块");
const { chromium } = await import(pathToFileURL(modulePath).href);
const ports = (process.env.PASS_WEB_SYNC_PORTS || "").split(",");
assert.equal(ports.length, 2);
const syncUrl = process.env.PASS_WEB_SYNC_TEST_URL;
const token = process.env.PASS_WEB_SYNC_TEST_TOKEN;
assert.ok(syncUrl && token, "缺少隔离同步服务地址或令牌");
const site = "dual-sync.invalid";
const key = randomBytes(32).toString("base64url");
const browserErrors = [];

async function waitHealthy(url) {
  for (let attempt = 0; attempt < 40; attempt += 1) {
    try {
      if ((await fetch(url + "/healthz", { signal: AbortSignal.timeout(1000) })).ok) return;
    } catch {}
    await delay(250);
  }
  throw new Error("测试网页端没有就绪");
}

async function invoke(page, command) {
  const response = await page.request.post("/api/invoke/" + command, { data: {} });
  assert.ok(response.ok(), command + " 请求失败");
  return (await response.json()).result;
}

async function syncRequest(path, method = "GET") {
  const response = await fetch(syncUrl + path, {
    method,
    headers: { Authorization: "Bearer " + token },
    signal: AbortSignal.timeout(5000),
  });
  assert.ok(response.ok, "同步服务测试控制请求失败");
  return response.json();
}

function commandResponse(page, command) {
  return page.waitForResponse((response) =>
    response.url().endsWith("/api/invoke/" + command) && response.request().method() === "POST"
  );
}

async function clickCommand(page, selector, command) {
  const pending = commandResponse(page, command);
  await page.locator(selector).click();
  const response = await pending;
  assert.ok(response.ok(), command + " 执行失败");
  return (await response.json()).result;
}

async function openSettings(page, tab = "sync") {
  if (await page.locator("#settingsModal").isHidden()) {
    // 打开设置还会继续读取补偿队列并回填设备名，等最后的锁状态读取完成。
    const pending = commandResponse(page, "get_lock_state");
    await page.locator("#btn-open-settings").click();
    await (await pending).finished();
  }
  // 每次切换页签也会重新读取设置，填写之前等待对应读取结束。
  if (!(await page.locator('[data-pane="' + tab + '"]').getAttribute("class")).includes("active")) {
    const pending = commandResponse(page, "get_lock_state");
    await page.locator('[data-settings-tab="' + tab + '"]').click();
    await (await pending).finished();
  }
}

async function closeSettings(page) {
  await page.locator("#settingsModal [data-close-settings]").last().click();
  await page.locator("#settingsModal").waitFor({ state: "hidden" });
}

async function configure(page, name) {
  await openSettings(page, "general");
  const savedDevice = page.waitForResponse((response) =>
    response.url().endsWith("/api/invoke/set_device_name") &&
    response.request().postDataJSON()?.deviceName === name
  );
  await page.locator("#deviceName").fill(name);
  await page.locator("#deviceName").press("Tab");
  assert.ok((await savedDevice).ok());
  assert.equal((await invoke(page, "get_app_state")).deviceName, name);
  await openSettings(page);
  await page.locator("#autoSyncInterval").selectOption("0");
  await page.locator("#syncBaseUrl").fill(syncUrl);
  await page.locator("#syncToken").fill(token);
  await page.locator("#syncEncKey").fill(key);
  const savedSettings = page.waitForResponse((response) => {
    if (!response.url().endsWith("/api/invoke/set_sync_settings")) return false;
    const settings = response.request().postDataJSON()?.settings;
    return settings?.enabled && settings.baseUrl === syncUrl && settings.encryptionKey === key;
  });
  await page.locator("#syncEnabled").check();
  assert.ok((await savedSettings).ok());
  await closeSettings(page);
  assert.equal((await invoke(page, "get_app_state")).deviceName, name);
}

async function saveAccount(page, fields, create = false) {
  if (create) {
    // 在同一轮事件内切到用户名，覆盖旧版延迟聚焦把输入带回站点的竞态。
    const focused = await page.locator("#btn-new").evaluate(async (button) => {
      button.click();
      document.querySelector("#username").focus();
      await new Promise((resolve) => setTimeout(resolve, 100));
      return document.activeElement.id;
    });
    assert.equal(focused, "username", "新建账号时焦点被抢回站点栏");
    console.log("PASS_WEB_EDITOR_FOCUS_OK");
  } else {
    const row = page.locator("#accountRows .account-row").filter({
      has: page.locator(".row-sites").filter({ hasText: site }),
    });
    await row.locator(".row-title").click();
  }
  const editor = page.locator("#editModal");
  for (const [field, value] of Object.entries(fields)) {
    await editor.locator("#" + field).fill(value);
  }
  for (const [field, value] of Object.entries(fields)) {
    assert.ok(await editor.locator("#" + field).inputValue() === value, field + " 保存前回读不一致");
  }
  await clickCommand(page, "#btn-save-account", create ? "create_account" : "update_account");
  await editor.waitFor({ state: "hidden" });
}

async function runSync(page) {
  const result = await clickCommand(page, "#btn-sync-now", "sync_now_mode");
  assert.equal(result.report.ok, true, "同步报告没有成功");
  assert.equal(result.report.pushed, true, "同步结果未确认远端提交");
  assert.equal(result.report.pendingRetry, false, "同步仍有补偿任务");
  assert.equal(result.report.stage, "completed");
  await page.waitForFunction(() => !document.querySelector("#btn-sync-now").disabled);
  return result.report;
}

async function readAccount(page) {
  const state = await invoke(page, "get_app_state");
  assert.equal(state.activeAccounts.length, 1, "双端记录数量应均为一条");
  const account = state.activeAccounts[0];
  assert.ok(account.sites.includes(site));
  return account;
}

async function checkUi(page, expected) {
  await page.reload();
  const row = page.locator("#accountRows .account-row").filter({
    has: page.locator(".row-sites").filter({ hasText: site }),
  });
  await row.locator(".row-title").click();
  const editor = page.locator("#editModal");
  for (const [field, value] of Object.entries(expected)) {
    assert.equal(await editor.locator("#" + field).inputValue(), value, field + " 回读不一致");
  }
  await page.locator("#btn-close-account").click();
}

const browser = await chromium.launch({ channel: "chrome", headless: true });
try {
  const pages = [];
  for (const port of ports) {
    const baseURL = "http://127.0.0.1:" + port;
    await waitHealthy(baseURL);
    const context = await browser.newContext({ baseURL });
    const page = await context.newPage();
    page.setDefaultTimeout(20_000);
    page.on("pageerror", (error) => browserErrors.push(error.message));
    const initialized = commandResponse(page, "get_sync_settings");
    await page.goto(baseURL);
    await initialized;
    pages.push(page);
  }
  const [a, b] = pages;
  await configure(a, "Sync-Device-A");
  await configure(b, "Sync-Device-B");
  await saveAccount(a, {
    sites: site, username: "baseline-user", password: "synthetic-baseline", note: "baseline-note",
  }, true);
  await runSync(a);
  await runSync(b);
  const baseline = await readAccount(b);
  const versions = await syncRequest("/v2/sync/versions");
  const baselineVersion = versions.versions[0].versionId;
  const remoteBefore = await syncRequest("/v2/sync/state");
  assert.equal(remoteBefore.schema, "pass.sync.encrypted.v1", "测试同步应使用加密信封");

  // 两端从相同记录分支编辑。较晚的 B 只改用户名，不能擦除 A 的密码和备注。
  await saveAccount(a, { password: "synthetic-password-A", note: "synthetic-note-A" });
  await saveAccount(b, { username: "synthetic-user-B" });
  await syncRequest("/__test/arm", "POST");
  await Promise.all([runSync(a), runSync(b)]);

  const race = await syncRequest("/__test/status");
  assert.equal(race.timedOut, false, "两端并发写入没有同时到达");
  assert.ok(race.arrivals >= 3, "没有发生冲突后的重试");
  assert.ok(race.ifMatch[0] && race.ifMatch[0] === race.ifMatch[1], "两端未基于相同远端版本写入");
  const firstWrites = race.writes.filter((item) => item.ticket <= 2);
  assert.deepEqual(firstWrites.map((item) => item.status).sort(), [200, 412]);
  assert.ok(race.writes.some((item) => item.ticket > 2 && item.status === 200));
  console.log("PASS_WEB_DUAL_SYNC_CONFLICT_OK status=200,412 retry=200");

  await runSync(a);
  await runSync(b);
  const accountA = await readAccount(a);
  const accountB = await readAccount(b);
  assert.deepEqual(accountA, accountB, "两端合并后的字段或元数据不一致");
  assert.equal(accountA.recordId, baseline.recordId);
  assert.equal(accountA.password, "synthetic-password-A");
  assert.equal(accountA.note, "synthetic-note-A");
  assert.equal(accountA.username, "synthetic-user-B");
  assert.equal(accountA.passwordUpdatedDeviceName, "Sync-Device-A");
  assert.equal(accountA.noteUpdatedDeviceName, "Sync-Device-A");
  assert.equal(accountA.usernameUpdatedDeviceName, "Sync-Device-B");
  const expected = { password: accountA.password, note: accountA.note, username: accountA.username };
  await checkUi(a, expected);
  await checkUi(b, expected);
  console.log("PASS_WEB_DUAL_SYNC_CONVERGENCE_OK");

  // 同一字段的两次修改用于验证预览和冲突后的确定性取值。
  await saveAccount(a, { password: "synthetic-final-A" });
  await runSync(a);
  const beforePreview = await readAccount(b);
  await openSettings(b);
  const preview = await clickCommand(b, "#btn-sync-preview", "sync_preview");
  assert.equal(preview.report.ok, true);
  assert.equal(preview.report.dryRun, true);
  assert.ok(preview.report.payloadBytes > 0);
  assert.equal(preview.report.maxBodyBytes, 8 * 1024 * 1024);
  await b.locator("#syncCenter progress").waitFor({ state: "visible" });
  const [diagnostic] = await Promise.all([b.waitForEvent("download"), b.locator("#syncCenter [data-export]").click()]);
  const data = await (await import("node:fs/promises")).readFile(await diagnostic.path(), "utf8");
  assert.ok(JSON.parse(data).history.some((e) => e.preview && e.bytes > 0));
  for (const privateValue of [token, key, site, syncUrl]) assert.ok(!data.includes(privateValue));
  assert.deepEqual(await readAccount(b), beforePreview, "预览意外改变本地");
  await b.locator("#syncPreviewDiff").waitFor({ state: "visible" });
  const previewText = await b.locator("#syncPreviewDiff").innerText();
  assert.ok(previewText.includes("密码"), "预览没有提示密码字段发生变化");
  assert.ok(!previewText.includes("synthetic-final-"));
  await closeSettings(b);
  await saveAccount(b, { password: "synthetic-final-B" });
  assert.ok((await readAccount(b)).passwordUpdatedAtMs > (await readAccount(a)).passwordUpdatedAtMs);
  await syncRequest("/__test/arm", "POST");
  await Promise.all([runSync(a), runSync(b)]);
  await runSync(a);
  await runSync(b);
  assert.equal((await readAccount(a)).password, "synthetic-final-B");
  assert.deepEqual(await readAccount(a), await readAccount(b));
  console.log("PASS_WEB_DUAL_SYNC_SAME_FIELD_OK");

  // 网页读取真实服务器快照，再执行带条件写入和回执核验的恢复。
  await openSettings(a);
  await clickCommand(a, "#btn-load-versions", "list_server_versions");
  const versionRow = a.locator("#syncVersionsList .version-row").filter({
    hasText: "版本 " + baselineVersion + " ·",
  });
  await versionRow.getByRole("button", { name: "恢复", exact: true }).click();
  await a.locator("#actionConfirmModal").waitFor({ state: "visible" });
  await clickCommand(a, "#btn-action-confirm", "restore_server_version");
  await a.locator("#actionConfirmModal").waitFor({ state: "hidden" });
  const restored = await readAccount(a);
  assert.equal(restored.password, "synthetic-baseline");
  assert.equal(restored.username, "baseline-user");
  assert.equal(restored.note, "baseline-note");
  await closeSettings(a);
  await openSettings(b);
  const pull = commandResponse(b, "sync_now_mode");
  await b.locator("#btn-sync-remote-overwrite").click();
  await b.locator("#actionConfirmModal").waitFor({ state: "visible" });
  await b.locator("#btn-action-confirm").click();
  const pulled = await pull;
  assert.ok(pulled.ok(), "恢复后云端覆盖失败");
  const pulledResult = (await pulled.json()).result;
  assert.equal(pulledResult.report.ok, true);
  await b.waitForFunction(() => !document.querySelector("#btn-sync-remote-overwrite").disabled);
  await closeSettings(b);
  assert.deepEqual(await readAccount(a), await readAccount(b));
  await checkUi(a, { password: restored.password, username: restored.username, note: restored.note });
  await checkUi(b, { password: restored.password, username: restored.username, note: restored.note });
  const audit = await syncRequest("/v2/sync/audit");
  assert.ok(audit.operations.some((item) => item.operation === "restore" && item.status === "success"));
  assert.ok(audit.operations.some((item) => item.operation === "put" && item.status === "conflict"));
  assert.deepEqual(browserErrors, [], "浏览器出现未处理的脚本错误");
  console.log("PASS_WEB_DUAL_SYNC_RESTORE_OK");
} finally {
  await browser.close();
}
