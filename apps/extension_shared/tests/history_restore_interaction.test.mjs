import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";
import { ActionConfirmDialog, setButtonBusy } from "../../codex-tauri/src/dialog.js";
import { commandMessage } from "../../codex-tauri/src/ui_utils.js";

const sourceUrl = new URL("../../codex-tauri/src/main.js", import.meta.url);
const source = readFileSync(sourceUrl, "utf8");

// 沿用同步后台测试的源码加载约定，直接执行生产处理器，避免在测试里重写恢复流程。
function productionSection(start, end) {
  const first = source.indexOf(start);
  const last = source.indexOf(end, first + start.length);
  assert.ok(first >= 0 && last > first, `无法定位生产处理器：${start}`);
  assert.equal(source.indexOf(start, first + start.length), -1, `生产处理器重复：${start}`);
  return new vm.Script(source.slice(first, last), {
    filename: sourceUrl.pathname,
    lineOffset: source.slice(0, first).split("\n").length - 1,
  });
}

const restoreRegistration = productionSection(
  'els.historyList?.addEventListener("click", async (event) => {',
  "const applyLockUi = () => {",
);
const confirmationRegistration = productionSection(
  "let actionConfirmDialog = null;",
  "const collectProvisionCredential = () =>",
);

// 只替换元素和后端边界；确认框、按钮忙碌状态和消息提取仍使用真实实现。
function element() {
  const classes = new Set();
  const listeners = new Map();
  return {
    hidden: true,
    disabled: false,
    textContent: "",
    dataset: {},
    classList: {
      add: (name) => classes.add(name),
      remove: (name) => classes.delete(name),
      contains: (name) => classes.has(name),
      toggle(name, force) {
        if (force ?? !classes.has(name)) classes.add(name);
        else classes.delete(name);
      },
    },
    addEventListener(type, listener) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(listener);
    },
    click(target = this) {
      return Promise.all((listeners.get("click") || []).map((listener) => listener({ target })));
    },
    focus() {},
  };
}

function harness({
  invoke = async () => ({ message: "已恢复操作历史记录：账号 1，文件夹 1，通行密钥 0" }),
  refreshState = async () => {},
  refreshOperationHistory = async () => {},
} = {}) {
  const events = [];
  let notifyInvokeStarted;
  const invokeStarted = new Promise((resolve) => { notifyInvokeStarted = resolve; });
  const button = element();
  button.textContent = "从此记录恢复";
  button.dataset.restoreHistoryId = "synthetic-history-id";
  button.closest = (selector) => selector === ".history-row" ? {
    querySelector: (child) => child === ".history-row-title" ? { textContent: "编辑测试备注前自动备份" } : null,
  } : null;
  // 模拟点在按钮内子节点上，验证真实 closest 事件委托，而非直接调用复制的流程。
  const target = { closest: (selector) => selector === "[data-restore-history-id]" ? button : null };
  const dismiss = element();
  const els = Object.fromEntries([
    "historyList", "actionConfirmModal", "actionConfirmTitle",
    "actionConfirmMessage", "btnActionConfirm", "btnActionCancel",
  ].map((name) => [name, element()]));
  const state = { businessRevision: 17 };
  const context = vm.createContext({
    els, state, ActionConfirmDialog, setButtonBusy, commandMessage,
    document: {
      querySelectorAll(selector) {
        assert.equal(selector, "[data-close-action-confirm]");
        return [dismiss];
      },
    },
    async invoke(command, args) {
      // 将虚拟机参数转回当前上下文，后续严格比较不受跨上下文原型影响。
      events.push({ type: "invoke", command, args: structuredClone(args) });
      notifyInvokeStarted();
      return invoke(command, args);
    },
    async refreshState() { events.push("refreshState"); await refreshState(); },
    async refreshOperationHistory() { events.push("refreshOperationHistory"); await refreshOperationHistory(); },
    toastSuccess(message) { events.push({ type: "success", message }); },
    toastError(message) { events.push({ type: "error", message }); },
  });
  restoreRegistration.runInContext(context);
  confirmationRegistration.runInContext(context);
  return {
    button, els, events, state, dismiss, invokeStarted,
    click: (clickedTarget = target) => els.historyList.click(clickedTarget),
  };
}

function assertButtonRestored(button) {
  assert.equal(button.disabled, false);
  assert.equal(button.textContent, "从此记录恢复");
  assert.equal(button.classList.contains("is-busy"), false);
}

for (const closeMethod of ["cancel", "dismiss"]) {
  test(`历史恢复${closeMethod === "cancel" ? "取消确认" : "关闭确认框"}后不发送命令或刷新`, async () => {
    const h = harness();
    const pending = h.click();
    assert.equal(h.els.actionConfirmModal.hidden, false);
    assert.equal(h.els.actionConfirmTitle.textContent, "从操作历史恢复");
    assert.match(h.els.actionConfirmMessage.textContent, /编辑测试备注前自动备份/);
    assert.match(h.els.actionConfirmMessage.textContent, /当前数据会先自动备份/);
    assert.equal(h.els.btnActionConfirm.classList.contains("danger"), true);
    assert.deepEqual(h.events, []);
    assertButtonRestored(h.button);

    await (closeMethod === "cancel" ? h.els.btnActionCancel : h.dismiss).click();
    await pending;
    assert.equal(h.els.actionConfirmModal.hidden, true);
    assert.deepEqual(h.events, []);
    assertButtonRestored(h.button);
  });
}

test("历史列表非恢复区域和已禁用按钮不打开确认框", async () => {
  const h = harness();
  await h.click({ closest: () => null });
  h.button.disabled = true;
  await h.click();
  assert.equal(h.els.actionConfirmModal.hidden, true);
  assert.deepEqual(h.events, []);
});

test("确认历史恢复发送记录和业务版本，成功后依次刷新并还原按钮", async () => {
  let finishRestore;
  const response = new Promise((resolve) => { finishRestore = resolve; });
  const h = harness({ invoke: () => response });
  const pending = h.click();
  assert.deepEqual(h.events, []);
  await h.els.btnActionConfirm.click();
  // 等待真实处理器进入后端边界，避免依赖不同虚拟机上下文的微任务调度顺序。
  await h.invokeStarted;
  assert.equal(h.els.actionConfirmModal.hidden, true);
  assert.deepEqual(h.events, [{
    type: "invoke", command: "restore_local_snapshot",
    args: { historyId: "synthetic-history-id", expectedRevision: 17 },
  }]);
  assert.equal(h.button.disabled, true);
  assert.equal(h.button.textContent, "正在恢复…");
  assert.equal(h.button.classList.contains("is-busy"), true);
  await h.click();
  assert.equal(h.events.length, 1);
  assert.equal(h.els.actionConfirmModal.hidden, true);

  finishRestore({ message: "已恢复操作历史记录：账号 1，文件夹 1，通行密钥 0" });
  await pending;
  assert.deepEqual(h.events.slice(1), [
    "refreshState", "refreshOperationHistory",
    { type: "success", message: "已恢复操作历史记录：账号 1，文件夹 1，通行密钥 0" },
  ]);
  assertButtonRestored(h.button);
});

test("历史恢复空返回值使用成功提示默认文案", async () => {
  const h = harness({ invoke: async () => null });
  const pending = h.click();
  await h.els.btnActionConfirm.click();
  await pending;
  assert.deepEqual(h.events.at(-1), { type: "success", message: "已从操作历史恢复" });
  assertButtonRestored(h.button);
});

for (const stage of ["invoke", "refreshState", "refreshOperationHistory"]) {
  test(`历史恢复 ${stage} 失败显示错误并还原按钮`, async () => {
    const h = harness({ [stage]: async () => { throw new Error(`合成${stage}故障`); } });
    const pending = h.click();
    await h.els.btnActionConfirm.click();
    await assert.doesNotReject(pending);
    const stages = [h.events[0].type, ...h.events.slice(1, -1)];
    assert.deepEqual(stages, ["invoke", "refreshState", "refreshOperationHistory"].slice(0,
      ["invoke", "refreshState", "refreshOperationHistory"].indexOf(stage) + 1));
    assert.deepEqual(h.events.at(-1), {
      type: "error", message: `恢复操作历史失败：Error: 合成${stage}故障`,
    });
    assert.equal(h.events.some((event) => event?.type === "success"), false);
    assertButtonRestored(h.button);
  });
}
