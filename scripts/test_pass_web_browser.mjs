import assert from "node:assert/strict";
import { pathToFileURL } from "node:url";

const [, , port, phase] = process.argv;
assert.match(port ?? "", /^[0-9]+$/);
assert.ok(["create", "restart", "recreate"].includes(phase), "未知的验收阶段");
const modulePath = process.env.PASS_WEB_BROWSER_MODULE;
assert.ok(modulePath, "缺少 Playwright 模块路径");
const { chromium } = await import(pathToFileURL(modulePath).href);
const browser = await chromium.launch({ channel: "chrome", headless: true });

const site = "container-lifecycle.invalid";
const username = "lifecycle-test-user";
const note = "Synthetic account for the container restart check";
try {
  const page = await browser.newPage();
  page.setDefaultTimeout(15_000);
  const pageErrors = [];
  page.on("pageerror", (error) => pageErrors.push(error.message));
  const response = await page.goto("http://127.0.0.1:" + port + "/");
  assert.ok(response?.ok(), "管理页加载失败");
  const row = page.locator("#accountRows .account-row").filter({
    has: page.locator(".row-sites").filter({ hasText: site }),
  });
  const editor = page.locator("#editModal");

  if (phase === "create") {
    await page.locator("#listEmpty").waitFor({ state: "visible" });
    await page.getByRole("button", { name: "新建账号", exact: true }).click();
    await editor.locator("#sites").fill(site);
    await editor.locator("#username").fill(username);
    await editor.locator("#note").fill(note);
    await editor.locator("#btn-save-account").click();
    await editor.waitFor({ state: "hidden" });
  }

  // 各阶段使用新的浏览器进程，从服务端重新读取这条记录。
  await row.locator(".row-title").click();
  assert.equal(await editor.locator("#sites").inputValue(), site);
  assert.equal(await editor.locator("#username").inputValue(), username);
  assert.equal(await editor.locator("#note").inputValue(), note);
  assert.deepEqual(pageErrors, [], "管理页有未处理的脚本错误");
  console.log("PASS_WEB_BROWSER_OK " + phase);
} finally {
  await browser.close();
}
