// 在真实共享页面注入合成读取结果，容量测试不改变同步库。
import { pathToFileURL } from "node:url";
import assert from "node:assert/strict";
const { chromium } = await import(pathToFileURL(process.env.PASS_WEB_BROWSER_MODULE).href);
const browser = await chromium.launch({ channel: "chrome", headless: true });
try {
  for (const count of [10000, 50000, 100000]) {
    const page = await browser.newPage();
    const errors = [];
    page.on("pageerror", (error) => errors.push(error.message));
    const accounts = Array.from({length: count}, (_, i) => ({ recordId: "id-" + i, accountId: "account-" + i,
      username: "synthetic-" + i, sites: ["benchmark.invalid"], updatedAtMs: count - i, note: "", password: "" }));
    await page.route("**/api/invoke/get_app_state", async (route) => {
      const original = await route.fetch();
      const body = await original.json();
      body.result.activeAccounts = accounts;
      body.result.allRegularAccountIds = accounts.map((a) => a.recordId);
      await route.fulfill({ response: original, json: body });
    });
    const start = performance.now();
    await page.goto("http://127.0.0.1:" + process.argv[2]);
    const rows = page.locator("#accountRows .account-row");
    await rows.first().waitFor({ state: "visible" });
    const firstMs = Math.round(performance.now() - start);
    assert.equal(await rows.count(), 100);
    await page.locator("#pageNext").click();
    assert.equal(await rows.first().getAttribute("data-id"), "id-100");
    const search = performance.now();
    await page.locator("#searchInput").fill("synthetic-" + (count - 1));
    await page.locator('[data-id="id-' + (count - 1) + '"]').waitFor({ state: "visible" });
    assert.equal(await rows.count(), 1);
    console.log("PASS_PAGE_PERF", { count, firstMs, searchMs: Math.round(performance.now() - search) });
    assert.deepEqual(errors, []);
    await page.close();
  }
} finally { await browser.close(); }
