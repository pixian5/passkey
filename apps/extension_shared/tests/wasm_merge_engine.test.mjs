import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { initializeMergeEngine, callMergeEngine } from "../../../core/pass_core/js/wasm_merge_engine.js";

const bytes = readFileSync(new URL("../../extension_chrome_web/dist/wasm/pass_merge_wasm.wasm", import.meta.url));
await initializeMergeEngine(bytes);

test("共享 WebAssembly 合并处理 Unicode 并拒绝非法请求", () => {
  const local = { accounts: [{ recordId: "00000000-0000-0000-0000-000000000011", accountId: "账号", sites: ["test.invalid"], username: "用户", note: "备注", createdAtMs: 100, updatedAtMs: 100 }] };
  const result = callMergeEngine({ op: "merge", local, remote: {} });
  assert.equal(result.accounts.length, 1);
  assert.equal(result.accounts[0].note, "备注");
  assert.throws(() => callMergeEngine({ op: "unknown" }), /未知合并操作/);
  assert.throws(() => callMergeEngine({ op: "merge", local: null, remote: {} }), /格式无效/);
});

test("WebAssembly 无效句柄、重复释放和缓冲区上限可安全失败", async () => {
  const { instance } = await WebAssembly.instantiate(bytes, {});
  const engine = instance.exports;
  assert.equal(engine.pass_alloc(33 * 1024 * 1024), 0);
  const handles = Array.from({ length: 16 }, () => engine.pass_alloc(8));
  assert.ok(handles.every(Boolean));
  assert.equal(engine.pass_alloc(8), 0);
  for (const handle of handles) { engine.pass_free(handle); engine.pass_free(handle); }
  const output = engine.pass_call(0xffffffff);
  assert.ok(output);
  const result = JSON.parse(new TextDecoder().decode(new Uint8Array(
    engine.memory.buffer, engine.pass_ptr(output), engine.pass_len(output)
  )));
  assert.equal(result.ok, false);
  engine.pass_free(output);
  assert.equal(engine.pass_len(output), 0);
});
