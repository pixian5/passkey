// 供桌面、网页与扩展共用。只保存有限的数值和枚举，绝不保留原始报告或请求。
const allowedCodes = new Set(["PAYLOAD_TOO_LARGE", "ETAG_CONFLICT", "LOCAL_CHANGED", "SAFETY_BLOCKED",
  "RETRY_PAUSED", "RETRY_BACKOFF", "REMOTE_UNAVAILABLE", "SERVER_BUSY", "RATE_LIMITED", "AUTH_REQUIRED",
  "AUTH_FORBIDDEN", "INVALID_SCHEMA", "DECRYPT_FAILED", "NO_ETAG"]);
const number = (n) => Number.isSafeInteger(n) && n >= 0 ? n : 0;
const sourceName = (s) => ["webdav", "WebDAV"].includes(s) ? "WebDAV" : ["server", "selfHosted", "自建服务器"].includes(s) ? "自建服务器" : "同步目标";

export function safeSyncEvent(report, time = Date.now()) {
  const code = allowedCodes.has(report.code) ? report.code : report.ok ? "OK" : "UNKNOWN";
  return { time: number(time), source: sourceName(report.source), code, ok: report.ok === true,
    preview: report.dryRun === true, pending: report.pendingRetry === true,
    conflict: ["LOCAL_CHANGED", "ETAG_CONFLICT", "SAFETY_BLOCKED"].includes(code),
    bytes: number(report.payloadBytes), limit: number(report.maxBodyBytes) };
}

export function safeQueue(items) {
  return items.map((item) => ({ source: sourceName(String(item.sourceKey || "").split("|")[0]),
    paused: item.status === "paused", attempts: number(item.attempts) }));
}

export function eventLabel(event) {
  if (event.code === "PAYLOAD_TOO_LARGE" || (event.limit && event.bytes > event.limit)) return "超过容量，请调整后手动重试";
  if (event.code === "RETRY_PAUSED") return "已暂停";
  if (event.conflict) return "存在冲突，请重新预览";
  if (event.pending) return "待补偿";
  if (!event.ok) return "未完成";
  return event.preview ? "预览完成" : "已同步";
}

export function createSyncCenter(root, version) {
  let history = [];
  let queue = [];
  const render = () => {
    const out = root.querySelector("[data-targets]");
    const log = root.querySelector("[data-history]");
    const conflicts = history.filter((e) => e.conflict).length;
    root.querySelector("[data-counts]").textContent = "本次会话记录 " + history.length + " 条 · 冲突 " + conflicts +
      " 条 · 待补偿 " + queue.length + " 个 · 暂停 " + queue.filter((e) => e.paused).length + " 个";
    out.replaceChildren();
    log.replaceChildren();
    const targets = new Set();
    for (const event of history) {
      const label = eventLabel(event);
      const line = document.createElement("li");
      line.textContent = new Date(event.time).toLocaleTimeString() + " · " + event.source + " · " + label;
      log.append(line);
      if (targets.has(event.source)) continue;
      targets.add(event.source);
      const card = document.createElement("div");
      const title = document.createElement("strong");
      title.textContent = event.source + " · " + label;
      card.append(title);
      const capacity = event.limit ? event.limit.toLocaleString() + " 字节" : "未提供";
      const used = event.bytes ? event.bytes.toLocaleString() + " 字节" : "未测量";
      const summary = document.createElement("div");
      summary.textContent = (event.preview ? "预计大小 " : "同步包 ") + used + " · 上限 " + capacity;
      card.append(summary);
      if (event.limit && event.bytes) {
        const bar = document.createElement("progress");
        bar.setAttribute("aria-label", event.source + "容量使用比例");
        bar.max = event.limit;
        bar.value = Math.min(event.bytes, event.limit);
        if (event.bytes > event.limit) bar.className = "over-limit";
        card.append(bar);
      }
      out.append(card);
    }
    if (!targets.size) out.textContent = "预览合并可查看当前目标的容量和预计同步包大小。";
  };
  root.querySelector("[data-export]").addEventListener("click", () => {
    const data = JSON.stringify({ version, history, queue }, null, 2);
    const link = document.createElement("a");
    link.download = "pass-sync-" + Date.now() + ".json";
    link.href = URL.createObjectURL(new Blob([data], { type: "application/json" }));
    link.click();
    setTimeout(() => URL.revokeObjectURL(link.href), 30000);
  });
  render();
  return {
    record(reports) {
      history = [...reports.map((r) => safeSyncEvent(r)), ...history].slice(0, 30);
      render();
    },
    updateQueue(items) { queue = safeQueue(items); render(); },
    clear() { history = []; queue = []; render(); },
  };
}
