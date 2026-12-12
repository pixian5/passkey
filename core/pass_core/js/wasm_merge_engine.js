// WebAssembly 句柄接口。释放时清理线性内存中的明文输入和输出。
let engine;
let loading;

export function initializeMergeEngine(bytes) {
  if (engine) return Promise.resolve(engine);
  if (!loading) {
    loading = (async () => {
      const source = bytes || await (async () => {
        const url = globalThis.chrome?.runtime?.getURL("dist/wasm/pass_merge_wasm.wasm");
        if (!url) throw new Error("合并模块地址不可用");
        const response = await fetch(url);
        if (!response.ok) throw new Error("合并模块加载失败");
        return response.arrayBuffer();
      })();
      const result = await WebAssembly.instantiate(source, {});
      engine = result.instance.exports;
      return engine;
    })().catch((error) => { loading = null; throw error; });
  }
  return loading;
}

export function callMergeEngine(request) {
  if (!engine) throw new Error("共享合并引擎尚未初始化");
  const input = new TextEncoder().encode(JSON.stringify(request));
  const handle = engine.pass_alloc(input.byteLength);
  if (!handle) throw new Error("合并输入超过内存限制");
  let output = 0;
  try {
    new Uint8Array(engine.memory.buffer, engine.pass_ptr(handle), input.byteLength).set(input);
    output = engine.pass_call(handle);
    if (!output) throw new Error("合并输出超过内存限制");
    const bytes = new Uint8Array(engine.memory.buffer, engine.pass_ptr(output), engine.pass_len(output));
    const response = JSON.parse(new TextDecoder().decode(bytes));
    if (!response.ok) throw new Error(response.error || "合并失败");
    return response.result;
  } finally {
    engine.pass_free(handle);
    if (output) engine.pass_free(output);
    input.fill(0);
  }
}

export const mergeSyncPayloads = (local, remote) => callMergeEngine({ op: "merge", local, remote });
export const mergeAccountCollections = (local, remote) => callMergeEngine({ op: "accounts", local, remote });
export const mergeFolderCollections = (local, remote) => callMergeEngine({ op: "folders", local, remote });
export const mergePasskeyCollections = (local, remote) => callMergeEngine({ op: "passkeys", local, remote });
export const evaluateSyncSafety = (request) => callMergeEngine({ ...request, op: "safety" });
export const reconcileAccountFolders = (accounts, folders) => callMergeEngine({ op: "reconcile", accounts, folders });
