import assert from "node:assert/strict";
import test from "node:test";
import { safeSyncEvent, safeQueue, eventLabel } from "../../codex-tauri/src/sync_center.js";
import { accountPage } from "../../codex-tauri/src/vault_filters.js";

test("诊断只输出已知枚举和数值，忽略原始字段与目标地址", () => {
  const raw = { source: "private.invalid", code: "private", message: "private", reasons: ["private"],
    operationId: "private", sourceKey: "server|https://private.invalid", lastError: "private", payloadBytes: "private" };
  const event = safeSyncEvent(raw, 10);
  assert.equal(event.code, "UNKNOWN");
  assert.equal(event.bytes, 0);
  assert.doesNotMatch(JSON.stringify([event, safeQueue([raw])]), /private/);
  assert.equal(safeSyncEvent({code: "LOCAL_CHANGED"}).conflict, true);
  assert.match(eventLabel(safeSyncEvent({payloadBytes: 1025, maxBodyBytes: 1024, dryRun: true})), /超过容量/);
});

test("十万账号分页覆盖尾页，筛选变窄时回退到有效页", () => {
  const list = Array.from({ length: 100000 }, (_, i) => i);
  const last = accountPage(list, 99999);
  assert.equal(last.rows.at(-1), 99999);
  assert.equal(last.rows.length, 100);
  assert.equal(accountPage(list.slice(0, 6), last.page).page, 0);
  assert.equal(accountPage([], 9).page, 0);
});
