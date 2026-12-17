import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { pathToFileURL } from "node:url";

const [, , port, containerId] = process.argv;
assert.match(port ?? "", /^[0-9]+$/);
assert.match(containerId ?? "", /^[a-f0-9]{12,64}$/i, "缺少隔离测试容器 ID");
const modulePath = process.env.PASS_WEB_BROWSER_MODULE;
assert.ok(modulePath, "缺少 Playwright 浏览器模块路径");
const { chromium } = await import(pathToFileURL(modulePath).href);
const browser = await chromium.launch({ channel: "chrome", headless: true });
const baseUrl = "http://127.0.0.1:" + port;
const site = "history-restore.synthetic.invalid";
const originalNote = "synthetic-before-history-edit";
const changedNote = "synthetic-after-history-edit";
let releaseRestore = () => {};

async function invoke(page, command, args = {}) {
  const response = await page.evaluate(async ({ command, args }) => {
    const result = await fetch("/api/invoke/" + command, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(args),
    });
    return { status: result.status, body: await result.json() };
  }, { command, args });
  assert.equal(response.status, 200, command + " 请求失败：" + JSON.stringify(response.body));
  return response.body.result;
}

async function saveFromEditor(page, note) {
  const editor = page.locator("#editModal");
  await editor.locator("#note").fill(note);
  await page.locator("#btn-save-account").click();
  await editor.waitFor({ state: "hidden" });
}

try {
  const page = await browser.newPage();
  page.setDefaultTimeout(15_000);
  const pageErrors = [];
  page.on("pageerror", (error) => pageErrors.push(error.message));
  const response = await page.goto(baseUrl + "/");
  assert.ok(response?.ok(), "管理页加载失败");

  // 通过真实表单建立两种状态，历史内容只使用虚构账号。
  await page.getByRole("button", { name: "新建账号", exact: true }).click();
  const editor = page.locator("#editModal");
  await editor.locator("#sites").fill(site);
  await editor.locator("#username").fill("history-restore-test-user");
  await editor.locator("#note").fill(originalNote);
  await page.locator("#btn-save-account").click();
  await editor.waitFor({ state: "hidden" });

  const row = page.locator("#accountRows .account-row").filter({
    has: page.locator(".row-sites").filter({ hasText: site }),
  });
  await row.locator(".row-title").click();
  assert.equal(await editor.locator("#note").inputValue(), originalNote);
  await saveFromEditor(page, changedNote);

  let restoreRequests = 0;
  page.on("request", (request) => {
    if (request.url().endsWith("/api/invoke/restore_local_snapshot")) restoreRequests += 1;
  });
  await page.locator("#btn-history").click();
  const history = page.locator("#historyList");
  // 列表按旧到新显示；本测试刚保存的编辑位于同名历史条目的末尾。
  const editRow = history.locator(".history-row").filter({ hasText: "编辑账号" }).last();
  const restoreButton = editRow.locator("[data-restore-history-id]");
  await restoreButton.waitFor({ state: "visible" });
  const historyId = await restoreButton.getAttribute("data-restore-history-id");
  assert.ok(historyId, "缺少可恢复历史 ID");

  // 取消确认必须没有恢复请求，也不能改变业务版本或当前合成数据。
  const beforeCancel = await invoke(page, "get_app_state");
  await restoreButton.click();
  const confirm = page.locator("#actionConfirmModal");
  await confirm.waitFor({ state: "visible" });
  assert.equal(await page.locator("#actionConfirmTitle").textContent(), "从操作历史恢复");
  await page.locator("#btn-action-cancel").click();
  await confirm.waitFor({ state: "hidden" });
  assert.equal(restoreRequests, 0, "取消后不应请求恢复");
  const afterCancel = await invoke(page, "get_app_state");
  assert.equal(afterCancel.businessRevision, beforeCancel.businessRevision, "取消后业务版本不应变化");
  assert.equal(afterCancel.activeAccounts.find((account) => account.sites.includes(site))?.note, changedNote);

  // 确认框打开后如果其他页面先写入，恢复请求必须携带旧版本并被拒绝。
  const conflictState = await invoke(page, "get_app_state");
  await restoreButton.click();
  await confirm.waitFor({ state: "visible" });
  await invoke(page, "update_account", {
    id: conflictState.activeAccounts.find((account) => account.sites.includes(site)).accountId,
    input: {
      sites: [site],
      username: "history-restore-test-user",
      note: changedNote + "-concurrent",
    },
    expectedRevision: conflictState.businessRevision,
  });
  const conflictResponsePromise = page.waitForResponse((item) =>
    item.url().endsWith("/api/invoke/restore_local_snapshot")
      && item.request().method() === "POST",
  );
  await page.locator("#btn-action-confirm").click();
  const conflictResponse = await conflictResponsePromise;
  assert.equal(conflictResponse.status(), 400, "过期恢复请求应被拒绝");
  const conflictBody = await conflictResponse.json();
  assert.match(conflictBody.error ?? "", /LOCAL_CHANGED/);
  await page.reload();
  await page.locator("#btn-history").click();
  restoreRequests = 0;

  const refreshedHistory = page.locator("#historyList");
  const refreshedRestoreButton = refreshedHistory.locator(
    `[data-restore-history-id="${historyId}"]`,
  );
  await refreshedRestoreButton.waitFor({ state: "visible" });

  // 挂起真实恢复请求，在按钮忙碌期间重复派发点击，验证只有一次后端调用。
  let interceptedRestore;
  const restoreGate = new Promise((resolve) => { releaseRestore = resolve; });
  const restoreIntercepted = new Promise((resolve) => { interceptedRestore = resolve; });
  await page.route("**/api/invoke/restore_local_snapshot", async (route) => {
    interceptedRestore();
    await restoreGate;
    await route.continue();
  });
  const restoredResponsePromise = page.waitForResponse((item) =>
    item.url().endsWith("/api/invoke/restore_local_snapshot")
      && item.request().method() === "POST",
  );
  await refreshedRestoreButton.click();
  await confirm.waitFor({ state: "visible" });
  await page.locator("#btn-action-confirm").click();
  await restoreIntercepted;
  assert.equal(await refreshedRestoreButton.isDisabled(), true, "恢复期间按钮应禁用");
  await refreshedRestoreButton.evaluate((button) => {
    button.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true }));
  });
  await new Promise((resolve) => setTimeout(resolve, 100));
  assert.equal(restoreRequests, 1, "重复点击不能产生第二个恢复请求");
  releaseRestore();
  const restoredResponse = await restoredResponsePromise;
  assert.equal(restoredResponse.status(), 200, "确认恢复请求应成功");
  await history.getByText("恢复操作历史前自动备份", { exact: true }).waitFor();
  assert.equal(restoreRequests, 1, "确认恢复应只调用一次后端");

  // 后端先备份恢复前的状态，页面状态也应随恢复结果刷新。
  const afterRestore = await invoke(page, "get_app_state");
  const restoredAccount = afterRestore.activeAccounts.find((account) => account.sites.includes(site));
  assert.equal(restoredAccount?.note, originalNote, "确认恢复后应回到编辑前状态");
  const historyAfterRestore = await invoke(page, "get_operation_history");
  assert.ok(historyAfterRestore.some((entry) => entry.title === "恢复操作历史前自动备份"));
  await page.locator("#historyModal [data-close-history]").last().click();
  await row.locator(".row-title").click();
  assert.equal(await editor.locator("#note").inputValue(), originalNote, "恢复后页面应立即刷新到目标状态");
  await page.reload();
  await page.locator("#accountRows .account-row").filter({
    has: page.locator(".row-sites").filter({ hasText: site }),
  }).locator(".row-title").click();
  assert.equal(await page.locator("#editModal #note").inputValue(), originalNote, "刷新页面后应保留恢复结果");
  await page.reload();

  // 超过 100 条保留上限，旧 UI 历史 ID 必须被后端拒绝。
  const historyBeforeExpiry = await invoke(page, "get_operation_history");
  const expiredId = historyBeforeExpiry.filter((entry) => entry.stack === "undo").at(-1)?.id;
  assert.ok(expiredId, "缺少用于过期测试的旧历史记录");
  for (let index = 0; index < 101; index += 1) {
    const state = await invoke(page, "get_app_state");
    const account = state.activeAccounts.find((item) => item.sites.includes(site));
    assert.ok(account, "过期测试合成账号丢失");
    await invoke(page, "update_account", {
      id: account.accountId,
      input: {
        sites: account.sites,
        username: account.username,
        password: account.password,
        totpSecret: account.totpSecret,
        recoveryCodes: account.recoveryCodes,
        note: "synthetic-expiry-" + index,
      },
      expectedRevision: state.businessRevision,
    });
  }
  const expiredResponse = await page.evaluate(async (oldHistoryId) => {
    const result = await fetch("/api/invoke/restore_local_snapshot", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ historyId: oldHistoryId }),
    });
    return { status: result.status, body: await result.json() };
  }, expiredId);
  assert.equal(expiredResponse.status, 400, "过期历史 ID 应被拒绝");
  assert.match(expiredResponse.body.error ?? "", /操作历史已变化/);

  // 仅破坏这个临时测试容器的数据卷中的历史密文，UI 应说明原因并隐藏恢复入口。
  const corruptedCountText = execFileSync("docker", [
    "exec", containerId, "sh", "-c",
    "set -- /data/history/*.enc; [ -e \"$1\" ] || exit 3; for file do : > \"$file\"; done; printf '%s\\n' \"$#\"",
  ], { encoding: "utf8" }).trim();
  assert.ok(Number(corruptedCountText) > 0, "没有找到隔离容器中的历史密文");
  await page.reload();
  await page.locator("#btn-history").click();
  await page.locator("#historyList .history-row").first().waitFor();
  await page.locator("#historyList .history-row").filter({ hasText: "不可用 ·" }).first().waitFor();
  assert.equal(await page.locator("#historyList [data-restore-history-id]").count(), 0, "损坏历史不应显示恢复按钮");
  assert.deepEqual(pageErrors, [], "历史恢复验收页面出现未处理脚本错误");
  console.log("PASS_WEB_HISTORY_RESTORE_BROWSER_OK expired=1 corrupted_files=" + corruptedCountText);
} finally {
  // 断言提前失败时也放行挂起请求，让 Chromium 能正常退出。
  releaseRestore();
  await browser.close();
}
