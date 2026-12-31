// Codex Mixin web control panel. Vanilla JS, no build step.
// Every business operation goes through /api/actions, which runs the CLI.
"use strict";

const TOKEN_KEY = "codex-mixin-panel-token";
const POLL_MS = 5000;
const TOAST_MS = 4200;
const reduceMotion = window.matchMedia("(prefers-reduced-motion: reduce)");

// Same order as the desktop console. Pages with a parent are tabs of that page.
const PAGES = [
  { id: "home", title: t("概览") },
  { id: "providers", title: t("服务商") },
  { id: "apps", title: "Agent" },
  { id: "usage", title: t("用量") },
  { id: "plugins", title: t("插件"), section: true },
  { id: "routing", title: t("路由") },
  { id: "context", title: t("上下文") },
  { id: "system", title: t("设置"), tab: t("通用"), section: true },
  { id: "keys", title: t("访问密钥"), parent: "system" },
  { id: "advanced", title: t("高级"), parent: "system" },
  { id: "speed", title: t("测速"), parent: "system" },
  { id: "logs", title: t("日志"), parent: "system" },
];
const SETTINGS_TABS = PAGES.filter((page) => page.tab || page.parent).map((page) => [page.id, page.tab || page.title]);

const state = {
  token: "",
  page: "home",
  usage: "7d",
  snapshot: null,
  loadError: null,
  quota: null,
  quotaLoading: false,
  quotaError: null,
  quotaFresh: false,
  doctor: null,
  logs: null,
  logError: null,
  context: null,
  contextError: null,
  contextLoading: false,
  logLines: 200,
  busy: false,
  timer: 0,
  refreshSequence: 0,
};

const $ = (selector, root = document) => root.querySelector(selector);

// ---------- DOM builder (text only; never parses HTML) ----------

function h(tag, props, ...children) {
  const element = document.createElement(tag);
  for (const [key, value] of Object.entries(props || {})) {
    if (value === undefined || value === null || value === false) continue;
    if (key === "class") element.className = value;
    else if (key === "text") element.textContent = value;
    else if (key === "style") Object.assign(element.style, value);
    else if (key === "vars") for (const [name, v] of Object.entries(value)) element.style.setProperty(name, v);
    else if (key.startsWith("on")) element.addEventListener(key.slice(2), value);
    else if (key === "checked" || key === "value" || key === "disabled" || key === "selected") element[key] = value;
    else element.setAttribute(key, value === true ? "" : String(value));
  }
  append(element, children);
  return element;
}

function append(parent, children) {
  for (const child of children.flat(Infinity)) {
    if (child === null || child === undefined || child === false) continue;
    parent.append(child instanceof Node ? child : document.createTextNode(String(child)));
  }
  return parent;
}

// ---------- Formatting ----------

const numberFormat = new Intl.NumberFormat("zh-CN");

function compact(value) {
  if (typeof value !== "number" || !Number.isFinite(value)) return "\u2014";
  for (const [scale, suffix] of [[1e18, "E"], [1e15, "P"], [1e12, "T"], [1e9, "B"], [1e6, "M"], [1e3, "K"]]) {
    if (Math.abs(value) >= (scale === 1e3 ? scale : scale * 0.99995)) return `${(value / scale).toFixed(1)}${suffix}`;
  }
  return numberFormat.format(value);
}

function fixed(value, digits = 1, suffix = "") {
  return typeof value === "number" && Number.isFinite(value) ? `${value.toFixed(digits)}${suffix}` : "\u2014";
}

// List-price USD from the CLI. Below a cent keeps four decimals, so one cheap
// reply does not read as free.
function usd(value, partial = false) {
  if (typeof value !== "number" || !Number.isFinite(value) || value < 0) return "\u2014";
  if (partial) return value < 0.01 ? `\u2265$${value.toFixed(6)}` : `\u2265${usd(value)}`;
  if (value > 0 && value < 0.0001) return "<$0.0001";
  if (value > 0 && value < 0.01) return `$${value.toFixed(4)}`;
  return `$${value.toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 2 })}`;
}

function timeAgo(ms) {
  if (!ms) return "\u2014";
  const seconds = Math.max(0, Math.round((Date.now() - ms) / 1000));
  if (seconds < 60) return t("{0} 秒前", seconds);
  if (seconds < 3600) return t("{0} 分钟前", Math.round(seconds / 60));
  if (seconds < 86400) return t("{0} 小时前", Math.round(seconds / 3600));
  return new Date(ms).toLocaleDateString("zh-CN");
}

function str(value, fallback = "\u2014") {
  return value === null || value === undefined || value === "" ? fallback : String(value);
}

// ---------- API ----------

let panelSession = 0;

class ApiError extends Error {
  constructor(status, body) {
    const error = (body && body.error) || {};
    const raw = error.message || t("请求失败（HTTP {0}）", status);
    const text = errorText(error.reason);
    super((text || errorText("unknown")).summary);
    this.status = status;
    this.text = text;
    // Only compare the original message to distinguish consecutive failures.
    // Display, clipboard and sandboxed plugin replies use diagnostic.
    this.originalMessage = raw;
    this.code = error.code || "http_error";
    this.diagnostic = error.diagnostic || this.code;
    this.stage = error.stage ?? null;
    this.committed = error.committed ?? null;
  }
}

// Browsers word failed requests themselves, such as "Failed to fetch".
function unreachable(error) {
  if (error.name === "AbortError") throw error;
  throw new Error(error.name === "TimeoutError"
    ? t("控制面板没有及时响应，请稍后重试。")
    : t("连不上控制面板。请确认它仍在运行，然后刷新页面。"), { cause: error });
}

async function api(path, options = {}) {
  const session = panelSession;
  const response = await fetch(path, {
    method: options.method || "GET",
    headers: {
      Authorization: `Bearer ${state.token}`,
      ...(options.body ? { "Content-Type": "application/json" } : {}),
    },
    body: options.body ? JSON.stringify(options.body) : undefined,
    cache: "no-store",
    signal: options.signal || (options.method === "POST" ? undefined : AbortSignal.timeout(15000)),
  }).catch(unreachable);
  if (options.stream && response.ok) return response;
  const text = await response.text();
  let body = null;
  try {
    body = text ? JSON.parse(text) : null;
  } catch {
    body = { error: { message: text.trim() || `HTTP ${response.status}` } };
  }
  if (response.status === 401) {
    if (session === panelSession) showGate(t("令牌无效或已过期，请重新粘贴终端中的访问令牌。"));
    throw new ApiError(401, body);
  }
  if (!response.ok) throw new ApiError(response.status, body);
  return body;
}

// ---------- Toasts ----------

function toast(kind, title, detail, error) {
  const tone = kind === "ok" ? "is-ok" : kind === "bad" ? "is-bad" : kind === "warning" ? "is-warn" : "";
  const node = h(
    "div",
    { class: "toast", role: kind === "bad" ? "alert" : null },
    h("span", { class: `dot ${tone}`, "aria-hidden": "true" }),
    h("div", { class: "toast-text" }, h("span", { class: "toast-title", text: title }), detail ? h("span", { class: "toast-detail", text: detail }) : null, technicalDetails(error)),
  );
  $("#toasts").append(node);
  const leave = () => {
    // Keep the toast while its technical details are being read.
    if (node.querySelector("details[open]")) { setTimeout(leave, TOAST_MS); return; }
    node.classList.add("is-leaving");
    node.addEventListener("animationend", () => node.remove(), { once: true });
    setTimeout(() => node.remove(), 400);
  };
  setTimeout(leave, kind === "bad" ? TOAST_MS * 2 : TOAST_MS);
}

// `failed` names the action when the failure has no known reason.
function describeError(error, failed = t("操作失败")) {
  if (error.code === "busy") return [t("有操作正在执行"), t("请等待当前操作完成后再试。")];
  if (error.code === "cancelled") return [t("操作已取消"), t("请刷新，确认哪些步骤已经完成。")];
  if (!(error instanceof ApiError)) return [failed, error.message];
  const text = error.text || errorText("unknown");
  if (error.committed === true) return [t("已保存，但后续步骤失败"), error.text ? text.summary : text.hint];
  return [error.text ? text.title : failed, text.hint];
}

// Only the shareable diagnostic belongs in the UI and on the clipboard.
function technicalDetails(error) {
  if (!(error instanceof ApiError) || ["busy", "cancelled"].includes(error.code)) return null;
  const detail = error.diagnostic;
  return h("details", { class: "error-details" }, h("summary", { text: errorLabel("details") }),
    h("p", { class: "mono", text: detail }),
    h("button", { class: "btn btn-sm btn-ghost", type: "button", text: errorLabel("copy_details"), onclick: () => copyText(detail) }));
}

// ---------- Dialogs ----------

const pendingDialogCloses = new WeakMap();
const COMMUNITY_LINK_SCHEME = "mixin+e2e://";
const communityRelayWarning = () => t("公益加密中转线路可能不稳定，每日可传递的会话消息数量有限。");

function closeDialog(dialog) {
  if (!dialog.open || pendingDialogCloses.has(dialog)) return;
  if (reduceMotion.matches) {
    dialog.close();
    return;
  }
  dialog.inert = true;
  dialog.classList.add("is-closing");
  const cleanup = () => {
    clearTimeout(timer);
    dialog.removeEventListener("animationend", done);
    pendingDialogCloses.delete(dialog);
    dialog.classList.remove("is-closing");
    dialog.inert = false;
  };
  const done = (event) => {
    if (event && (event.target !== dialog || event.animationName !== "dialog-out")) return;
    cleanup();
    dialog.close();
  };
  const timer = setTimeout(done, 260);
  pendingDialogCloses.set(dialog, cleanup);
  dialog.addEventListener("animationend", done);
}

function confirmAction(title, text, okLabel = t("确认"), danger = true) {
  const dialog = $("#confirm");
  if (dialog.open) return Promise.resolve(false);
  $("#confirm-title").textContent = title;
  $("#confirm-text").textContent = text;
  const ok = $("#confirm-ok");
  ok.textContent = okLabel;
  ok.classList.toggle("btn-danger", danger);
  ok.classList.toggle("btn-primary", !danger);
  return new Promise((resolve) => {
    const onClose = () => resolve(dialog.returnValue === "ok");
    dialog.addEventListener("close", onClose, { once: true });
    dialog.returnValue = "cancel";
    dialog.showModal();
  });
}

function openSheet(title, content) {
  const dialog = $("#sheet");
  pendingDialogCloses.get(dialog)?.();
  $("#sheet-title").textContent = title;
  $("#sheet-content").replaceChildren(content);
  dialog.showModal();
  const first = content.querySelector("input:not([type=hidden]), select, textarea");
  if (first) first.focus();
}

function closeSheet() {
  closeDialog($("#sheet"));
}

// ---------- Actions ----------

async function streamAction(action, params, onEvent) {
  const response = await api("/api/actions/stream", {
    method: "POST", body: params ? { action, params } : { action }, stream: true,
    signal: AbortSignal.timeout(610000),
  });
  const reader = response.body.getReader();
  const decoder = new TextDecoder();
  let pending = "";
  try {
    while (true) {
      const { value, done } = await reader.read().catch(unreachable);
      pending += decoder.decode(value, { stream: !done });
      let end;
      while ((end = pending.indexOf("\n")) !== -1) {
        const line = pending.slice(0, end);
        pending = pending.slice(end + 1);
        if (!line.trim()) continue;
        const event = JSON.parse(line);
        if (event.type === "error") throw new ApiError(502, event);
        if (event.type === "result") return event;
        onEvent(event);
      }
      if (pending.length > 2 * 1024 * 1024) throw new Error(t("操作输出超出限制，请刷新确认配置状态。"));
      if (done) throw new Error(t("连接已断开，未收到完成结果。部分配置可能已保存，请刷新确认后再试。"));
    }
  } finally {
    await reader.cancel().catch(() => {});
    reader.releaseLock();
  }
}

// Runs one allowlisted action. `button` shows the busy state; the panel
// refreshes afterwards so the view reflects committed state.
async function runAction(button, action, params, messages = {}) {
  const session = panelSession;
  if (state.busy) {
    toast("bad", t("有操作正在执行"), t("请等待当前操作完成后再试。"));
    return null;
  }
  if (messages.confirm) {
    const [title, text, okLabel] = typeof messages.confirm === "function" ? messages.confirm(params) : messages.confirm;
    if (!(await confirmAction(title, text, okLabel))) return null;
  }
  if (session !== panelSession || state.busy) return null;
  const settleConnection = action === "provider_update" && goConnectionReceipt(button, params);
  state.busy = true;
  const controls = [...document.querySelectorAll("[data-action]")].map((node) => [node, node.disabled]);
  controls.forEach(([node]) => (node.disabled = true));
  if (button) {
    if (!messages.inline) button.classList.add("is-busy");
    button.setAttribute("aria-busy", "true");
  }
  $("#view").setAttribute("aria-busy", "true");
  const finish = () => {
    state.busy = false;
    controls.forEach(([node, disabled]) => { node.disabled = disabled; });
    for (const node of document.querySelectorAll("[data-action-waiting]")) {
      node.disabled = false;
      node.removeAttribute("data-action-waiting");
    }
    if (button) {
      button.classList.remove("is-busy");
      button.removeAttribute("aria-busy");
    }
    $("#view").setAttribute("aria-busy", "false");
  };
  if (messages.inline) {
    const label = button.textContent;
    button.textContent = t("进行中…");
    messages.inline.replaceChildren();
    try {
      const result = action === "remote_invite" || action === "key_create"
        ? await api("/api/actions", { method: "POST", body: { action, params } })
        : await streamAction(action, params, () => {});
      if (session !== panelSession) return null;
      if (result.json?.ok === false) throw new Error(result.json.message || t("操作失败"));
      toast("ok", messages.ok || t("已完成"), result.json?.message);
      return result;
    } catch (error) {
      if (session === panelSession && error.status !== 401) {
        const [title, detail] = describeError(error);
        messages.inline.replaceChildren(pluginError(title, error, () => button.click(), detail));
        messages.onFailure?.(title, detail, error);
        toast("bad", title, detail, error);
      }
      return null;
    } finally {
      if (session === panelSession) {
        button.textContent = label;
        finish();
        if (pluginView.pagePending) updateNativePluginPage();
      }
    }
  }
  const dialog = $("#operation");
  const output = $("#operation-output");
  const status = $("#operation-status");
  const dismiss = $("#operation-dismiss");
  const badge = $("#operation-state");
  const steps = $("#operation-steps");
  const connection = $("#operation-connection");
  const resultSummary = $("#operation-result");
  const details = $("#operation-details");
  const started = performance.now();
  let stepIndex = 0;
  let result = null;
  let running = true;
  dialog.dataset.state = "running";
  $("#operation-title").textContent = t("正在执行");
  badge.className = "badge";
  badge.textContent = t("进行中");
  steps.replaceChildren();
  $("#operation-history").hidden = true;
  resultSummary.hidden = true;
  resultSummary.textContent = "";
  details.open = true;
  output.textContent = "";
  output.classList.remove("is-qr");
  status.textContent = t("正在启动，请稍候…");
  connection.textContent = t("正在连接…");
  dismiss.textContent = t("取消操作");
  dismiss.disabled = false;
  const dismissOperation = async () => {
    if (session !== panelSession) return;
    if (!running) { dialog.close(); return; }
    dismiss.disabled = true;
    status.textContent = t("正在取消；已保存的配置会保留…");
    try {
      await api("/api/actions/cancel", { method: "POST", signal: AbortSignal.timeout(10000) });
    } catch (error) {
      if (session !== panelSession) return;
      status.textContent = t("取消请求失败：{0}。可以重试。", error.message);
      const technical = technicalDetails(error);
      if (technical) status.append(technical);
      dismiss.disabled = false;
    }
  };
  dismiss.onclick = dismissOperation;
  dialog.oncancel = (event) => { event.preventDefault(); dismissOperation(); };
  const closed = new Promise((resolve) => dialog.addEventListener("close", resolve, { once: true }));
  dialog.showModal();
  try {
    result = await streamAction(action, params, (event) => {
      if (session !== panelSession) return;
      connection.textContent = t("连接正常 · 已用时 {0} 秒", Math.round((performance.now() - started) / 1000));
      if (event.type === "step") {
        // A new CLI invocation starts only after the previous one succeeded.
        for (const row of steps.children) {
          if (row.dataset.state === "running" || row.dataset.state === "pending") {
            row.dataset.state = "success";
            row.firstElementChild.textContent = t("✓ 已完成");
          }
        }
        stepIndex = event.index;
        status.textContent = t("正在执行流程 {0} / {1}", event.index, event.total);
        steps.append(h("li", { class: "operation-step operation-command", "data-state": "running", "data-kind": "command", "data-step": stepIndex },
          h("span", { class: "operation-step-state", text: t("● 进行中") }),
          h("span", { class: "operation-step-label", text: t("流程 {0} / {1}", event.index, event.total) })));
      }
      if (event.type !== "output") return;
      // Render terminal text, never HTML. DUCX emits a plain block QR; remove
      // other CLIs' terminal controls while preserving QR spaces and newlines.
      const plain = String(event.text).replace(/\x1b\][^\x07]*(?:\x07|\x1b\\)/g, "").replace(/\x1b\[[0-?]*[ -/]*[@-~]/g, "").replace(/\r/g, "");
      const stickToBottom = output.scrollHeight - output.scrollTop - output.clientHeight < 40;
      output.textContent = (output.textContent + plain).slice(-65536);
      output.classList.toggle("is-qr", /[█▀▄]/.test(output.textContent));
      if (stickToBottom) output.scrollTop = output.scrollHeight;
      for (const line of plain.split("\n")) {
        const progress = line.startsWith("MIXIN_PROGRESS ");
        const stage = event.channel === "stdout" && /^(ok|failed): (.+?)(?: \(\d+(?:\.\d+)?s\))?$/.exec(line);
        const stageStart = event.channel === "stdout" && !stage && line.endsWith(" ...");
        if (!progress && !stage && !stageStart) continue;
        const label = progress ? line.slice(15).trim() : stage ? stage[2] : line.slice(0, -4);
        const kind = progress ? "progress" : "stage";
        // A progress message starts work; it does not prove earlier work succeeded.
        for (const row of steps.children) {
          if (row.dataset.kind === "progress" && row.dataset.state === "running") {
            row.dataset.state = "pending";
            row.firstElementChild.textContent = t("○ 待确认");
          }
        }
        let row = stage && [...steps.children].reverse().find((item) => item.dataset.kind === "stage" && item.dataset.step === String(stepIndex) && item.dataset.label === label);
        if (!row) {
          row = h("li", { class: "operation-step", "data-kind": kind, "data-step": stepIndex, "data-label": label },
            h("span", { class: "operation-step-state" }), h("span", { class: "operation-step-label", text: label }));
          steps.append(row);
        }
        row.dataset.state = stage ? (stage[1] === "ok" ? "success" : "error") : "running";
        row.firstElementChild.textContent = stage ? (stage[1] === "ok" ? t("✓ 已完成") : t("✕ 失败")) : t("● 进行中");
        status.textContent = stage ? `${stage[1] === "ok" ? t("已完成") : t("失败")}：${label}` : label;
      }
      while (steps.children.length > 128) {
        steps.firstElementChild.remove();
        $("#operation-history").hidden = false;
      }
      if (plain.startsWith("provider added:") || plain.startsWith("provider updated:")) {
        status.textContent = t("配置已保存，正在完成模型刷新等后续步骤…");
      }
    });
    if (session !== panelSession) return null;
    dialog.dataset.state = "success";
    $("#operation-title").textContent = t("操作完成");
    badge.className = "badge badge-ok";
    badge.textContent = t("✓ 已完成");
    status.textContent = messages.ok || t("全部流程已完成");
    for (const row of steps.children) {
      if (row.dataset.state === "running" || row.dataset.state === "pending") {
        row.dataset.state = "success";
        row.firstElementChild.textContent = t("✓ 已完成");
      }
    }
    resultSummary.textContent = messages.summary || t("执行已结束，无需继续等待。可以关闭此窗口继续操作。");
    resultSummary.hidden = false;
    details.open = Boolean(messages.showOutput);
    toast("ok", messages.ok || t("已完成"), lastLine(result.stdout));
  } catch (error) {
    if (session !== panelSession) return null;
    const [title, detail] = describeError(error);
    dialog.dataset.state = error.code === "cancelled" ? "cancelled" : "error";
    $("#operation-title").textContent = error.code === "cancelled" ? t("操作已取消") : title;
    badge.className = error.code === "cancelled" ? "badge" : "badge badge-bad";
    badge.textContent = error.code === "cancelled" ? t("已取消") : t("✕ 未完成");
    status.replaceChildren(detail);
    details.open = false;
    const technical = technicalDetails(error);
    if (technical) status.append(technical);
    for (const row of steps.children) {
      if (row.dataset.state === "running" || row.dataset.state === "pending") {
        const failed = row.dataset.kind === "command" && error instanceof ApiError && error.status === 502
          && !["cancelled", "timeout", "disconnected", "output_failed", "output_limit", "panel_internal"].includes(error.code);
        row.dataset.state = failed ? "error" : "pending";
        row.firstElementChild.textContent = failed ? t("✕ 失败") : t("○ 未确认");
      }
    }
    resultSummary.textContent = error.committed === true
      ? t("配置已保存，后续流程未能全部完成。请根据错误详情处理，关闭窗口不会撤销保存。")
      : t("执行已结束。已确认完成的步骤保留成功标记，其余步骤的完成状态未确认；请刷新检查配置后再试。");
    resultSummary.hidden = false;
    if (error.code === "cancelled") {
      toast("ok", t("已取消等待"), detail);
    } else if (error.status !== 401) {
      toast("bad", title, detail, error);
    }
    if (error.status === 401) dialog.close();
  } finally {
    if (session === panelSession) {
      running = false;
      dismiss.disabled = false;
      dismiss.textContent = t("关闭");
      connection.textContent = t("执行已结束 · 用时 {0} 秒", Math.round((performance.now() - started) / 1000));
      if (dialog.open) dismiss.focus({ preventScroll: true });
      finish();
      if (result?.ok && settleConnection) settleConnection();
      // A successful mutation must not wait for unrelated snapshot/network I/O.
      void refresh(true);
      // Agent state comes from a separate CLI query; re-read it after changes.
      if (state.page === "apps") {
        if (action === "agent_connect" && params?.id === "codex") {
          // Closing the result dialog can precede the post-write inventory.
          // Leave other actions usable while Codex's selected mode is uncertain.
          agentView.confirmingCodexMode = true;
          renderAgentInventory();
        }
        void loadAgents({ afterChange: true });
      }
      if (state.page === "plugins") reloadPlugins();
      if (state.page === "providers" && svc.tab === "plugin") void loadNativePluginStatus();
    }
  }
  // Result sheets and follow-up navigation wait until this result is acknowledged.
  await closed;
  return session === panelSession ? result : null;
}

function lastLine(text) {
  const lines = String(text || "").trim().split("\n").filter(Boolean);
  return lines.length ? lines[lines.length - 1].slice(0, 240) : "";
}

function actionButton(label, action, params, messages = {}, variant = "") {
  const button = h("button", { class: `btn ${variant}`.trim(), type: "button", "data-action": "", disabled: state.busy,
    "data-action-waiting": messages.inline && state.busy ? "" : null, text: label });
  button.addEventListener("click", async () => {
    const result = await runAction(button, action, typeof params === "function" ? params() : params, messages);
    if (result) messages.onSuccess?.(result.json);
  });
  return button;
}

// ---------- Token gate ----------

function readHash() {
  const raw = window.location.hash.replace(/^#/, "");
  const parts = raw.split("&");
  const page = parts[0] && !parts[0].includes("=") ? parts[0] : null;
  const params = new URLSearchParams(parts.filter((part) => part.includes("=")).join("&"));
  return { page, token: params.get("token"), pluginPage: params.get("plugin-page") };
}

function setPanelToken(token) {
  if (token === state.token) return;
  state.token = token;
  ++panelSession;
  ++state.refreshSequence;
  state.snapshot = null;
  state.loadError = null;
  state.agents = null;
  state.agentsError = null;
  agentView = newAgentView();
  resetRouteCatalog();
  routing.selected = null;
  routing.draft = null;
  // The previous operation can still finish on its own panel. Its dialog
  // and callbacks must no longer own the controls of this session.
  state.busy = false;
  if ($("#operation").open) $("#operation").close();
  if ($("#confirm").open) $("#confirm").close("cancel");
  if (["apps", "usage", "routing", "keys"].includes(document.body.dataset.page) && $("#sheet").open) $("#sheet").close();
  ++keysPage.request;
  Object.assign(keysPage, { data: null, created: null, loading: false, error: null, shareMethod: null, shareUrl: "" });
  resetUsageSession();
}

function showGate(message) {
  sessionStorage.removeItem(TOKEN_KEY);
  setPanelToken("");
  clearFaviconCache();
  clearTimeout(state.timer);
  if (pluginView.detail) $("#sheet").close();
  if (pluginPageView.dialog?.open) pluginPageView.dialog.close();
  for (const view of livePluginPanels) view.close();
  $("#shell").hidden = true;
  $("#gate").hidden = false;
  const error = $("#gate-error");
  error.hidden = !message;
  error.textContent = message || "";
  $("#gate-token").focus();
}

function enterPanel(token, pluginPage, page = state.page) {
  setPanelToken(token);
  sessionStorage.setItem(TOKEN_KEY, token);
  $("#gate").hidden = true;
  $("#shell").hidden = false;
  navigate(page, { replace: true, focus: false });
  // Start the registry read before refresh checks its age.
  void loadPluginWindowParts(Boolean(pluginPage));
  refresh(true);
  if (typeof pluginPage === "string" && /^[a-z0-9_-]{1,64}$/.test(pluginPage)) {
    void openPluginPage(pluginPage);
  }
}

// A same-tab panel link can fire popstate before hashchange. Consume its
// token before navigating, then let the second event see only the clean URL.
function followPanelLocation(event) {
  const next = readHash();
  if (next.token) {
    const page = PAGES.some((candidate) => candidate.id === next.page) ? next.page : state.page;
    history.replaceState(null, "", `#${page}`);
    enterPanel(next.token, next.pluginPage, page);
  } else if (event.type === "popstate" && (next.page || "home") !== state.page) {
    navigate(next.page || "home", { replace: true });
  }
}

// ---------- Navigation ----------

function buildNav() {
  const list = $("#nav-list");
  list.replaceChildren(
    ...PAGES.filter((page) => !page.parent).map((page) =>
      h(
        "li",
        { class: page.section ? "nav-section" : null },
        h(
          "button",
          { class: "nav-item", type: "button", "data-page": page.id, onclick: () => navigate(page.id) },
          h("span", { class: "nav-icon", "aria-hidden": "true" }),
          h("span", { text: page.title }),
        ),
      ),
    ),
  );
  drawPluginPageNav();
}

function navigate(pageId, options = {}) {
  if (pageId === "models") pageId = "providers"; // merged into 服务商
  if (pageId === "fusion") pageId = "routing"; // fusion became one kind of model route
  const page = PAGES.find((candidate) => candidate.id === pageId) || PAGES[0];
  const changed = state.page !== page.id;
  if (changed && state.page === "context") {
    contextArchive.controller?.abort();
    contextArchive.request += 1;
    contextArchive.data = null;
    contextArchive.loading = false;
  }
  if (changed && state.page === "plugins" && pluginView.detail) closeSheet();
  if (changed && state.page === "keys") {
    ++keysPage.request;
    Object.assign(keysPage, { data: null, created: null, loading: false, error: null, shareUrl: "" });
    if ($("#sheet").open) closeSheet();
  }
  if (changed && state.page === "routing" && $("#sheet").open) closeSheet();
  // A trip to Providers can change the picker even while editing a route.
  if (changed && page.id === "routing") {
    resetRouteCatalog();
    if (!routing.draft?.dirty) routing.draft = null;
  }
  state.page = page.id;
  const url = `#${page.id}`;
  if (options.replace) history.replaceState(null, "", url);
  else if (changed) history.pushState(null, "", url);
  document.querySelectorAll(".nav-item").forEach((item) => {
    if (item.dataset.page === (page.parent || page.id)) {
      item.setAttribute("aria-current", "page");
      // The narrow layout scrolls the navigation sideways.
      item.scrollIntoView({ block: "nearest", inline: "nearest" });
    }
    else item.removeAttribute("aria-current");
  });
  document.body.dataset.page = page.id;
  $("#topbar").dataset.page = page.parent || page.id;
  $("#page-title").textContent = page.parent ? t("设置") : page.title;
  document.title = `${page.title} · Codex Mixin`;
  render({ animate: true });
  if (!options.skipReplacement) {
    const replacement = pluginWindowParts.pages.find((entry) => entry.replaces === page.id);
    if (replacement && pluginPageView.id !== replacement.id) void openPluginPage(replacement.id);
  }
  if (changed && options.focus !== false) $("#main").focus({ preventScroll: true });
  if (page.id === "logs" && !state.logs) loadLogs();
  if (page.id === "plugins") reloadPlugins();
  if (page.id === "context" && !state.context && !state.contextLoading) loadContext();
  else if (changed && page.id === "context" && contextArchive.session) loadContextArchive(contextArchive.session);
}

// ---------- Data refresh ----------

function userIsEditing() {
  const active = document.activeElement;
  if ($("#sheet").open || $("#confirm").open || $("#operation").open) return true;
  if (state.page === "keys" && $("#view .access-limits[open]")) return true;
  return Boolean(active && $("#view").contains(active) && active.matches("input, select, textarea"));
}

function sameSnapshot(left, right, root = true) {
  if (Object.is(left, right)) return true;
  if (!left || !right || typeof left !== "object" || typeof right !== "object") return false;
  if (Array.isArray(left) !== Array.isArray(right)) return false;
  if (Array.isArray(left) && left.length !== right.length) return false;
  for (const key in left) {
    if (root && key === "refreshed_at_ms") continue;
    if (!Object.hasOwn(right, key) || !sameSnapshot(left[key], right[key], false)) return false;
  }
  for (const key in right) {
    if (root && key === "refreshed_at_ms") continue;
    if (!Object.hasOwn(left, key)) return false;
  }
  return true;
}

async function refresh(force = false) {
  clearTimeout(state.timer);
  if (!state.token) return;
  if (performance.now() - pluginWindowParts.loadedAt > 30000) void loadPluginWindowParts();
  const sequence = ++state.refreshSequence;
  try {
    const snapshot = await api(`/api/snapshot?usage=${state.usage}`);
    if (sequence !== state.refreshSequence) return;
    const changed = !sameSnapshot(state.snapshot, snapshot) || state.loadError;
    state.snapshot = snapshot;
    state.loadError = null;
    updateChrome();
    // An unrelated usage snapshot must not collapse the archive being read.
    if (state.page !== "plugins" && changed && !hasGoConnectionDraft(snapshot) && (force || (!userIsEditing() && !(state.page === "context" && contextArchive.session)))) {
      if (state.page === "apps") renderAgentInventory();
      else render({ animate: false });
    }
  } catch (error) {
    if (sequence !== state.refreshSequence) return;
    if (error.status === 401) return;
    // Preserve the open details and keyboard focus across identical polls.
    // Error.message is non-enumerable, so compare it separately.
    if (state.loadError?.message === error.message && sameSnapshot(state.loadError, error)) return;
    state.loadError = error;
    updateChrome();
    if (!state.snapshot && state.page !== "plugins") render({ animate: false });
  } finally {
    if (sequence === state.refreshSequence && state.token && document.visibilityState === "visible") {
      state.timer = setTimeout(() => refresh(false), POLL_MS);
    }
  }
}

function gatewayRunning() {
  return state.snapshot?.status?.gateway === "running";
}

function configured() {
  return state.snapshot?.status?.configured !== false;
}

function updateChrome() {
  const dot = $("#foot-dot");
  const text = $("#foot-text");
  dot.className = "dot";
  if (state.loadError) {
    dot.classList.add("is-bad");
    text.textContent = t("无法读取状态");
  } else if (gatewayRunning()) {
    dot.classList.add("is-ok");
    text.textContent = t("网关运行中 · v{0}", str(state.snapshot.status.gateway_version, "?"));
  } else {
    text.textContent = configured() ? t("网关未运行") : t("尚未配置");
  }
  const refreshed = state.snapshot?.refreshed_at_ms;
  $("#refresh").title = refreshed ? t("更新于 {0}", new Date(refreshed).toLocaleTimeString("zh-CN", { hour12: false })) : "";
  $("#foot-endpoint").textContent = gatewayRunning() ? String(state.snapshot.status.endpoint || "").replace(/^https?:\/\//, "").replace(/\/v1$/, "") : "";
}

const RENDERERS = {};

function render({ animate }) {
  const view = $("#view");
  const scroll = window.scrollY;
  let content;
  if (state.page === "plugins") {
    content = [RENDERERS.plugins()];
  } else if (!state.snapshot && !state.loadError) {
    content = [h("div", { class: "skeleton" }), h("div", { class: "grid grid-3" }, h("div", { class: "skeleton" }), h("div", { class: "skeleton" }), h("div", { class: "skeleton" }))];
  } else if (!state.snapshot) {
    content = [errorCard(state.loadError)];
  } else {
    content = [state.loadError ? errorCard(state.loadError) : null, RENDERERS[state.page]()];
  }
  const panelSlot = { apps: "agents", usage: "usage", advanced: "settings" }[state.page];
  if (panelSlot) {
    content = [content, pluginPanelSlot(panelSlot)].flat();
  }
  if (SETTINGS_TABS.some(([id]) => id === state.page)) {
    content.unshift(h("div", null, segmented(SETTINGS_TABS, state.page, (id) => navigate(id), t("设置"))));
  }
  view.replaceChildren(...content.flat().filter(Boolean));
  view.setAttribute("aria-busy", String(state.busy));
  if (!animate) window.scrollTo(0, scroll);
}

function errorCard(error) {
  return h(
    "div",
    { class: "notice", role: "alert" },
    h("span", { class: "dot is-bad notice-mark", "aria-hidden": "true" }),
    h("div", null, h("strong", { text: t("无法读取网关状态") }), h("div", { class: "card-note", text: error.message }), technicalDetails(error)),
  );
}

function segmented(options, current, onSelect, label, { deferSelection = false, disabled = false } = {}) {
  const group = h("div", { class: "segmented", role: "group", "aria-label": label });
  for (const [value, text] of options) {
    group.append(
      h("button", {
        type: "button",
        "aria-pressed": String(value === current),
        "data-action": deferSelection ? "" : null,
        "data-action-waiting": deferSelection && !disabled && state.busy ? "" : null,
        disabled: disabled || (deferSelection && state.busy),
        text,
        onclick: (event) => {
          if (disabled || (deferSelection && value === current)) return;
          if (!deferSelection) markPressed(group, event.currentTarget);
          onSelect(value);
        },
      }),
    );
  }
  return group;
}

function markPressed(group, button) {
  group.querySelectorAll("button").forEach((node) => node.setAttribute("aria-pressed", String(node === button)));
}

// A quiet heading above an outlined group. A node passed as the note (a help
// tip) sits beside the title instead of on its own line.
function card(title, note, body, actions, extraClass = "") {
  const inline = note instanceof Node;
  return h(
    "section",
    { class: "section", "aria-label": title },
    title || actions ? h("header", { class: "card-head" },
      h("div", null,
        h("h2", { class: "card-title", text: title }), inline ? note : null,
        note && !inline ? h("p", { class: "card-note", text: note }) : null),
      actions ? h("div", { class: "card-actions" }, actions) : null) : null,
    h("div", { class: `card ${extraClass}`.trim() }, body),
  );
}

function emptyState(title, text, action) {
  return h("div", { class: "empty" }, h("p", { class: "empty-title", text: title }), text ? h("p", { text }) : null, action || null);
}

function field(label, control, hint) {
  // Groups of chips already contain their own <label>s; wrap them in a
  // labelled group instead so clicking the caption toggles nothing.
  const group = control.classList.contains("chips") || control.classList.contains("chip");
  return h(
    group ? "div" : "label",
    { class: "field", role: group ? "group" : null, "aria-label": group ? label : null },
    h("span", { class: "field-label", text: label, "aria-hidden": group ? "true" : null }),
    control,
    hint ? h("span", { class: "field-hint", text: hint }) : null,
  );
}

function selectControl(name, options, value) {
  return h(
    "div",
    { class: "select-wrap" },
    h("select", { class: "select", name }, ...options.map(([optionValue, text]) => h("option", { value: optionValue, text, selected: optionValue === value }))),
  );
}

function textInput(name, value = "", props = {}) {
  return h("input", { class: "input", name, value, spellcheck: "false", autocomplete: "off", ...props });
}

function formValues(form) {
  const values = {};
  for (const element of form.elements) {
    if (!element.name) continue;
    if (element.type === "checkbox") {
      if (element.dataset.list) {
        values[element.name] = values[element.name] || [];
        if (element.checked) values[element.name].push(element.value);
      } else values[element.name] = element.checked;
    } else if (element.type === "radio") {
      if (element.checked) values[element.name] = element.value;
    } else values[element.name] = element.value.trim();
  }
  return values;
}

function submitButton(label) {
  return h("button", { class: "btn btn-primary", type: "submit", "data-action": "", text: label, disabled: state.busy });
}

// ---------- Home ----------

RENDERERS.home = () => {
  const status = state.snapshot.status || {};
  if (!configured()) {
    return card(null, null, emptyState(t("还没有可用的 Provider"), t("添加第一个 Provider 后，网关即可为已接入的客户端提供模型。"), h("button", { class: "btn btn-primary", type: "button", text: t("添加 Provider"), onclick: () => { navigate("providers"); openAddProvider(); } })));
  }
  const running = gatewayRunning();
  const counts = status.provider_counts || {};
  return [
    exposureNotice(),
    h(
      "section",
      { class: "card hero", "aria-label": t("网关状态") },
      h(
        "div",
        null,
        h("div", { class: "hero-state" }, h("span", { class: `dot dot-lg ${running ? "is-ok" : ""}`, "aria-hidden": "true" }), h("span", { class: "hero-label", text: running ? t("网关运行中") : t("网关已停止") })),
        h(
          "div",
          { class: "hero-meta" },
          h("span", null, t("接口 "), h("b", { class: "mono", text: str(status.endpoint) })),
          h("span", null, t("监听 "), h("b", { class: "mono", text: str(status.bind) })),
          status.pid ? h("span", null, "PID ", h("b", { class: "mono", text: String(status.pid) })) : null,
          status.gateway_version ? h("span", null, t("版本 "), h("b", { class: "mono", text: status.gateway_version })) : null,
        ),
      ),
      h(
        "div",
        { class: "card-actions" },
        running && status.endpoint ? h("button", { class: "btn btn-ghost", type: "button", text: t("复制接口"), onclick: () => copyText(status.endpoint) }) : null,
        running
          ? [actionButton(t("重启"), "service_restart", null, { ok: t("网关已重启") }), actionButton(t("停止"), "service_stop", null, { ok: t("网关已停止") }, "btn-danger")]
          : actionButton(t("启动网关"), "service_start", null, { ok: t("网关已启动") }, "btn-primary"),
      ),
    ),
    h(
      "div",
      { class: "grid grid-3" },
      metricCard("Providers", counts.total, t("{0} 健康 · {1} 降级 · {2} 停用", str(counts.healthy, 0), str(counts.degraded, 0), str(counts.disabled, 0))),
      metricCard(t("可用模型"), (state.snapshot.models || []).length),
      metricCard(t("网关访问"), state.snapshot.gateway_auth_configured ? t("已启用密钥") : t("本机开放"), status.bind || state.snapshot.gateway_bind || ""),
    ),
    usageCard(),
    quotaCard(),
    nativeSlot("dashboard_card"),
  ];
};

function exposureNotice() {
  const bind = String(state.snapshot.status?.bind || state.snapshot.gateway_bind || "");
  const open = bind.startsWith("0.0.0.0") || bind.startsWith("[::]");
  const enforced = state.snapshot.panel?.client_auth_build && state.snapshot.gateway_auth_configured;
  if (!open || enforced) return null;
  const notice = state.snapshot.gateway_auth_configured
    ? { dot: "is-warn", strong: t("网关对局域网开放"), note: t("本机与局域网设备可直接使用你的 Provider 额度；公网来源须携带访问密钥。只监听本机可用 --bind 127.0.0.1:PORT。") }
    : { dot: "is-bad", strong: t("网关对外监听，但尚未生成访问密钥"), note: t("公网来源的请求会被拒绝。重启网关会自动生成 sk- 开头的访问密钥。") };
  return h(
    "div",
    { class: "notice", role: "note" },
    h("span", { class: `dot ${notice.dot} notice-mark`, "aria-hidden": "true" }),
    h("div", null, h("strong", { text: notice.strong }), h("div", { class: "card-note", text: notice.note })),
  );
}

function metricCard(label, value, sub) {
  return h("div", { class: "card card-tight metric" }, h("span", { class: "metric-label", text: label }), h("span", { class: "metric-value", text: typeof value === "number" ? compact(value) : str(value) }), sub ? h("span", { class: "metric-sub", text: sub }) : null);
}

async function copyText(text) {
  try {
    await navigator.clipboard.writeText(text);
    toast("ok", t("已复制"), text);
  } catch {
    toast("bad", t("无法访问剪贴板"), t("浏览器只允许在安全上下文中写入剪贴板，请手动复制。"));
  }
}

// The overview keeps a short summary; the usage page has the full table.
const HOME_USAGE_ROWS = 5;

function usageCard() {
  const rows = (state.snapshot.usage || []).toSorted((a, b) => (b.request_count || 0) - (a.request_count || 0));
  const range = segmented(
    [["1d", t("1 天")], ["7d", t("7 天")], ["30d", t("30 天")], ["all", t("全部")]],
    state.usage,
    (value) => {
      state.usage = value;
      refresh(true);
    },
    t("用量时间范围"),
  );
  let body;
  if (!gatewayRunning()) body = emptyState(t("网关未运行"), t("启动网关后即可查看请求与 Token 用量。"));
  else if (!rows.length) body = emptyState(t("暂无用量"), t("所选时间范围内还没有经过网关的请求。"));
  else {
    const total = (key) => rows.reduce((sum, row) => sum + (row[key] || 0), 0);
    const priced = rows.some((row) => typeof row.estimated_cost_usd === "number");
    body = h(
      "div",
      { class: "table-wrap" },
      h(
        "table",
        { class: "table" },
        h("thead", null, h("tr", null, ...[t("Provider / 模型"), t("请求"), t("输入"), t("缓存命中"), t("输出"), t("预估费用"), t("首字延迟"), t("输出速度")].map((text, index) => h("th", { class: index ? "r" : null, scope: "col", text })))),
        h(
          "tbody",
          null,
          ...rows.slice(0, HOME_USAGE_ROWS).map((row) =>
            h(
              "tr",
              null,
              h("td", null, h("div", { text: row.model_id }), h("div", { class: "row-sub", text: providerName(row.provider_id) })),
              h("td", { class: "r", text: compact(row.request_count) }),
              h("td", { class: "r", text: compact(row.input_tokens) }),
              h("td", { class: "r", text: fixed(row.cache_hit_percent, 1, "%") }),
              h("td", { class: "r", text: compact(row.output_tokens) }),
              h("td", { class: "r", text: usd(row.estimated_cost_usd, row.unpriced_request_count) }),
              h("td", { class: "r", text: fixed(row.average_ttft_ms, 0, " ms") }),
              h("td", { class: "r", text: fixed(row.output_tps, 1, " t/s") }),
            ),
          ),
        ),
        h("tfoot", null, h("tr", null, h("td", { text: t("合计") }), h("td", { class: "r", text: compact(total("request_count")) }), h("td", { class: "r", text: compact(total("input_tokens")) }), h("td", { class: "r muted", text: "" }), h("td", { class: "r", text: compact(total("output_tokens")) }), h("td", { class: "r", text: priced ? usd(total("estimated_cost_usd"), total("unpriced_request_count")) : "\u2014" }), h("td", { class: "r muted", text: "" }), h("td", { class: "r muted", text: "" }))),
      ),
    );
  }
  const details = h("button", { class: "btn btn-ghost btn-sm", type: "button", text: t("查看明细"), onclick: () => navigate("usage") });
  return card(t("用量"), rows.length > HOME_USAGE_ROWS ? t("用量最高的 {0} 个模型", HOME_USAGE_ROWS) : null, body, [range, details], "card-flush");
}

// ---------- Usage ----------
// A list-price cost card and four comparable cards (counted per request attempt), a stacked chart
// whose columns filter the reply table, and the per-reply ledger the CLI
// records. The page only aggregates CLI rows for display.

const usagePage = {
  remote: "",
  days: "7", provider: "", chart: "tokens", split: false,
  status: "all", model: "", client: "", substitutions: false, grouped: false, expanded: new Set(),
  session: "", slot: null, slotTurns: null, slotLoading: false, slotError: null, shown: 100,
  data: null, loading: false, error: null,
};
const USAGE_DAYS = [["1", t("1 天")], ["7", t("7 天")], ["30", t("30 天")]];
const DAY_MS = 86_400_000;
const HOUR_MS = 3_600_000;
// Prompts smaller than this are too short for provider caches to act on, so
// a miss there is not worth flagging (matches the gateway's own threshold).
const CACHE_VERDICT_MIN_PROMPT = 8_192;
const CACHE_LOW_PERCENT = 50;
const SERIES_COLORS = 4;
// Rows rendered per step; the rest wait behind "show more" so a 500-row
// ledger never builds thousands of cells at once.
const TURN_PAGE = 100;
const TOKEN_PARTS = [["cached", t("缓存输入"), "ring-1"], ["uncached", t("未缓存输入"), "ring-2"], ["output", t("输出"), "ring-3"]];
const REQUEST_PARTS = [["requests", t("成功"), "ring-1"], ["errors", t("失败"), "is-alert"]];
const COST_PARTS = [["cost", t("预估费用"), "ring-1"]];

// Each load gets a sequence number; a response for a superseded range is
// dropped, so a fast range switch never renders old data on the new axis.
let usageRequest = 0;
let slotRequest = 0;

function resetUsageSession() {
  // A new panel process can be opened in this tab with just a hash change.
  // Invalidate both reads before a late result can populate the new session.
  ++usageRequest;
  resetUsageSlot();
  Object.assign(usagePage, {
    data: null, loading: false, error: null, session: "", provider: "", model: "", client: "", remote: "",
    status: "all", substitutions: false,
  });
  usagePage.expanded.clear();
}

async function loadUsageDetails() {
  const request = ++usageRequest;
  const days = usagePage.days;
  usagePage.loading = true;
  usagePage.error = null;
  try {
    const query = new URLSearchParams({ days });
    const remote = usagePage.remote;
    if (remote) query.set("remote", remote);
    const data = await api(`/api/usage?${query}`);
    if (!Array.isArray(data?.daily) || (remote
      ? data.remote !== remote || (days === "1" && !Array.isArray(data.hourly))
      : !Array.isArray(data.turns))) throw new Error(t("用量数据不完整，请重试。"));
    if (request === usageRequest) usagePage.data = data;
  } catch (error) {
    if (request === usageRequest) usagePage.error = error;
  } finally {
    if (request === usageRequest) {
      usagePage.loading = false;
      if (state.page === "usage") render({ animate: false });
    }
  }
}

function resetUsageSlot(slot = null) {
  ++slotRequest;
  Object.assign(usagePage, { slot, slotTurns: null, slotLoading: Boolean(slot) && !usagePage.remote, slotError: null, shown: TURN_PAGE });
}

// A chart column narrows the table to the replies of that period.
async function selectUsageSlot(slot) {
  resetUsageSlot(slot);
  const request = slotRequest;
  render({ animate: false });
  if (!slot || usagePage.remote) return;
  try {
    const data = await api(`/api/usage?days=${usagePage.days}&since_ms=${slot.start}&until_ms=${slot.end}`);
    if (!Array.isArray(data?.turns)) throw new Error(t("用量数据不完整，请重试。"));
    if (request === slotRequest) usagePage.slotTurns = data.turns;
  } catch (error) {
    if (request === slotRequest) usagePage.slotError = error;
  } finally {
    if (request === slotRequest) {
      usagePage.slotLoading = false;
      if (state.page === "usage") render({ animate: false });
    }
  }
}

function tokenTotal(row) {
  return (row.input_tokens || 0) + (row.cache_read_tokens || 0) + (row.cache_creation_tokens || 0) + (row.output_tokens || 0);
}

function emptyStats() {
  return { requests: 0, errors: 0, cached: 0, uncached: 0, output: 0, cache: null, cost: 0, costed: 0, unpriced: 0 };
}

const validCacheCount = (value) => Number.isInteger(value) && value >= 0;
const validCacheRate = (value) => Number.isFinite(value) && value >= 0 && value <= 100;

// One turn is a single prompt. The gateway can withhold its rate even when
// it returns token counts, so only a reported rate admits the prompt.
function turnCacheSample(row) {
  const hits = row.cache_read_tokens;
  const input = row.input_tokens;
  const writes = row.cache_creation_tokens ?? 0;
  if (!validCacheRate(row.cache_hit_percent) || !validCacheCount(hits)
      || !validCacheCount(input) || !validCacheCount(writes)) return null;
  return { hits, misses: input + writes };
}

// Daily input can include replies without cache observations. The CLI's
// observed misses already include cache writes. A legacy rate stands alone.
function dailyCacheSample(row) {
  const hits = row.observed_cache_read_tokens;
  const misses = row.observed_uncached_input_tokens;
  if (validCacheCount(hits) && validCacheCount(misses)) return { hits, misses };
  const rate = row.cache_hit_percent;
  return { rate: hits == null && misses == null && validCacheRate(rate) ? rate : null };
}

function combineCache(a, b) {
  if (!a || !b) return a || b;
  if (a.hits == null || b.hits == null) return { rate: null };
  return { hits: a.hits + b.hits, misses: a.misses + b.misses };
}

function addStats(total, part) {
  for (const key of Object.keys(total)) {
    if (key === "cache") total.cache = combineCache(total.cache, part.cache);
    else total[key] += part[key];
  }
  return total;
}

// `requests` are replies that reported usage, `errors` failed attempts.
// `costed` replies have a list price; a CLI without estimates prices none.
function rowStats(row, failed = false, single = false) {
  const cached = row.cache_read_tokens || 0;
  const uncached = (row.input_tokens || 0) + (row.cache_creation_tokens || 0);
  const requests = single ? (failed ? 0 : 1) : row.request_count || 0;
  const priced = typeof row.estimated_cost_usd === "number" && !(single && failed);
  const counted = ["input_tokens", "cache_read_tokens", "cache_creation_tokens", "output_tokens"].some((key) => typeof row[key] === "number");
  const unpriced = !("estimated_cost_usd" in row) ? 0
    : single ? (!failed && !priced && counted ? 1 : 0) : row.unpriced_request_count || 0;
  return {
    requests,
    errors: single ? (failed ? 1 : 0) : row.error_count || 0,
    cached, uncached, output: row.output_tokens || 0,
    cache: single ? turnCacheSample(row) : dailyCacheSample(row),
    cost: priced ? row.estimated_cost_usd : 0,
    costed: priced ? (single ? 1 : Math.max(1, requests - unpriced)) : 0,
    unpriced,
  };
}

const turnFailed = (turn) => turn.status === "failed";
// Vendor aliases already compare equal in the CLI, so this is a real swap.
const turnSubstituted = (turn) => turn.model_matches === false && Boolean(turn.returned_model);
const attempts = (stats) => stats.requests + stats.errors;
const tokensOf = (stats) => stats.cached + stats.uncached + stats.output;
function hitPercent({ cache }) {
  if (!cache) return null;
  if (cache.hits == null) return cache.rate;
  const observed = cache.hits + cache.misses;
  return observed > 0 ? (cache.hits / observed) * 100 : null;
}
const errorPercent = (stats) => (attempts(stats) ? (stats.errors / attempts(stats)) * 100 : null);
const costOf = (stats) => (stats.costed ? stats.cost : null);
// Trend point: a quiet period costs nothing; one with only unpriced replies is unknown.
const costPoint = (stats) => (stats.costed ? stats.cost : stats.unpriced ? null : 0);

function dayLabel(day) {
  const date = new Date(day * DAY_MS);
  return `${date.getMonth() + 1}/${date.getDate()}`;
}

// Match the CLI's UTC day boundary even for fractional local time offsets.
// Keep quiet periods on the axis and display hourly labels in local time.
function usageSlots(daily, turns, days, hourlyRows = []) {
  const hourly = days === 1;
  const now = Date.now();
  const firstDay = Math.floor(now / DAY_MS) - days + 1;
  const current = emptyStats();
  const previous = emptyStats();
  const slots = [];
  const add = (slot, stats, provider) => {
    if (!slot) return;
    addStats(slot.total, stats);
    slot.byProvider.set(provider, addStats(slot.byProvider.get(provider) || emptyStats(), stats));
  };
  if (hourly) {
    const firstHour = firstDay * DAY_MS;
    for (let at = firstHour; at <= now; at += HOUR_MS) {
      const local = new Date(at);
      const label = `${local.getHours()}:${String(local.getMinutes()).padStart(2, "0")}`;
      slots.push({ start: at, end: at + HOUR_MS, label, total: emptyStats(), byProvider: new Map() });
    }
    for (const turn of turns) {
      const slot = slots[Math.floor((turn.at_ms - firstHour) / HOUR_MS)];
      if (slot) add(slot, rowStats(turn, turnFailed(turn), true), turn.provider_id);
    }
    // Paired gateways return counters for each provider, never the turns.
    for (const bucket of hourlyRows) {
      const slot = slots[Math.floor((bucket.bucket_start_ms - firstHour) / HOUR_MS)];
      if (!slot) continue;
      const stats = rowStats({ ...bucket, request_count: bucket.requests, error_count: bucket.errors,
        estimated_cost_usd: bucket.requests > bucket.unpriced_request_count ? bucket.estimated_cost_usd : null });
      add(slot, stats, bucket.provider_id);
    }
  } else {
    for (let day = firstDay; day < firstDay + days; day += 1) {
      slots.push({ start: day * DAY_MS, end: (day + 1) * DAY_MS, label: dayLabel(day), total: emptyStats(), byProvider: new Map() });
    }
  }
  for (const row of daily) {
    const stats = rowStats(row);
    if (row.day >= firstDay) {
      addStats(current, stats);
      if (!hourly) add(slots[row.day - firstDay], stats, row.provider_id);
    } else {
      addStats(previous, stats);
    }
  }
  return { slots, current, previous };
}

function seriesClass(keys, key) {
  const index = keys.indexOf(key);
  return index >= 0 && index < SERIES_COLORS ? `ring-${index + 1}` : "is-extra";
}

// Unknown points (null) leave a gap instead of dropping to the baseline.
function sparkline(values, { percentage = false } = {}) {
  const known = values.filter((value) => typeof value === "number" && Number.isFinite(value));
  if (!known.length || (!percentage && (values.length < 2 || known.every((value) => value === 0)))) return null;
  const max = percentage ? 100 : Math.max(...known) || 1;
  const step = 100 / Math.max(1, values.length - 1);
  const svg = svgNode("svg", { class: "spark", viewBox: "0 0 100 24", preserveAspectRatio: "none", "aria-hidden": "true" });
  let run = [];
  const flush = () => {
    if (run.length > 1) svg.append(svgNode("polyline", { points: run.join(" ") }));
    // A provider filter can leave one measured hour between two gaps.
    if (percentage && run.length === 1) {
      const [cx, cy] = run[0].split(",");
      svg.append(svgNode("circle", { cx, cy, r: 2 }));
    }
    run = [];
  };
  values.forEach((value, index) => {
    if (typeof value !== "number" || !Number.isFinite(value)) { flush(); return; }
    run.push(`${(index * step).toFixed(2)},${(22 - (value / max) * 20).toFixed(2)}`);
  });
  flush();
  return svg;
}

// Ratio cards compare in percentage points; count cards in relative change.
function deltaText(current, previous, points) {
  if (typeof current !== "number" || typeof previous !== "number") return null;
  if (points) {
    const change = current - previous;
    return t("环比 {0}{1} pt", change >= 0 ? "+" : "", change.toFixed(1));
  }
  if (!previous) return current ? t("上一周期无数据") : null;
  const change = ((current - previous) / previous) * 100;
  return t("环比 {0}{1}%", change >= 0 ? "+" : "", change.toFixed(0));
}

function kpiCard(label, value, sub, delta, spark, extra) {
  return h("div", { class: "card card-tight metric kpi" },
    h("span", { class: "metric-label" }, label),
    h("span", { class: "metric-value", text: value }),
    extra,
    h("div", { class: "kpi-foot" }, h("span", { class: "metric-sub", text: [sub, delta].filter(Boolean).join(" · ") }), spark));
}

function tokenShare(stats) {
  const total = tokensOf(stats);
  if (!total) return null;
  return h("div", { class: "share", role: "img", "aria-label": TOKEN_PARTS.map(([key, text]) => `${text} ${Math.round((stats[key] / total) * 100)}%`).join("，") },
    TOKEN_PARTS.map(([key, text, color]) => h("span", { class: `share-seg ${color}`, title: `${text} ${compact(stats[key])}`, style: { flexGrow: String(stats[key]) } })));
}

function cacheCard(current, previous, slots) {
  const sample = current.cache;
  const rate = hitPercent(current);
  let sub = t("缺少缓存观测数据");
  let detail = t("本期没有可统计的缓存样本。如果有样本且全部未命中，会显示 0%。");
  if (sample && sample.hits == null) {
    sub = rate == null ? t("缺少样本数") : t("网关上报");
    detail = rate == null
      ? t("网关未提供计算合计命中率所需的样本数。总输入量可能包含未上报缓存数据的请求。")
      : t("此比例来自网关上报的单条记录，缺少样本数。历史命中率为估算值。");
  } else if (rate != null) {
    const total = sample.hits + sample.misses;
    sub = t("命中 {0} / {1}", compact(sample.hits), compact(total));
    detail = t("上报缓存数据的 {0} 个输入 Token 中，{1} 个命中。写入计作未命中。旧版网关可能把未上报的请求计作未命中，核对时请选取网关升级后开始的 UTC 日期。",
      numberFormat.format(total), numberFormat.format(sample.hits));
  }
  return kpiCard([t("缓存命中率"), helpTip(detail)], rate == null ? "\u2014" : `\u2248${fixed(rate, 1, "%")}`, sub,
    deltaText(rate, hitPercent(previous), true), sparkline(slots.map((slot) => hitPercent(slot.total)), { percentage: true }));
}

function usageCards(current, previous, slots) {
  const total = tokensOf(current);
  // Totals that leave unpriced replies out are compared only when neither does.
  const costDelta = current.unpriced || previous.unpriced ? null
    : costOf(previous) === 0 ? (costOf(current) ? t("上一周期 {0}", usd(0)) : null)
    : deltaText(costOf(current), costOf(previous));
  const cost = kpiCard(t("预估费用"), usd(costOf(current), current.unpriced), current.unpriced
    ? t("{0} 次回复没有标价", current.unpriced) : t("按 API 标价估算"),
    costDelta, sparkline(slots.map((slot) => costPoint(slot.total))));
  cost.title = t("按 models.dev 公布的 API 标价估算；订阅账号不按此扣费。");
  return h("div", { class: "grid grid-5" },
    cost,
    kpiCard(t("请求次数"), compact(attempts(current)), current.errors ? t("失败 {0}", compact(current.errors)) : t("含失败请求"),
      deltaText(attempts(current), attempts(previous)), sparkline(slots.map((slot) => attempts(slot.total)))),
    kpiCard("Tokens", compact(total), t("输出 {0}", compact(current.output)),
      deltaText(total, tokensOf(previous)), sparkline(slots.map((slot) => tokensOf(slot.total))), tokenShare(current)),
    cacheCard(current, previous, slots),
    kpiCard(t("错误率"), fixed(errorPercent(current), 1, "%"), t("{0} / {1} 次", compact(current.errors), compact(attempts(current))),
      deltaText(errorPercent(current), errorPercent(previous), true), sparkline(slots.map((slot) => errorPercent(slot.total)))));
}

// Stacked columns. Each column is a button: hover shows the period detail,
// click narrows the reply table to it.
function usageChart(slots, keys) {
  const requests = usagePage.chart === "requests";
  const cost = usagePage.chart === "cost";
  const parts = usagePage.split
    ? keys.map((key) => [key, providerName(key), seriesClass(keys, key)])
    : cost ? COST_PARTS : requests ? REQUEST_PARTS : TOKEN_PARTS;
  const valueOf = (stats) => (cost ? stats.cost : requests ? attempts(stats) : tokensOf(stats));
  const partValue = (slot, key) => (usagePage.split ? valueOf(slot.byProvider.get(key) || emptyStats()) : slot.total[key]);
  // Cost labels read the CLI estimate, so an unpriced period shows a dash.
  const totalText = (stats) => (cost ? usd(costOf(stats), stats.unpriced) : compact(valueOf(stats)));
  const partText = (slot, key) => (cost ? totalText(usagePage.split ? slot.byProvider.get(key) || emptyStats() : slot.total) : compact(partValue(slot, key)));
  const max = Math.max(1, ...slots.map((slot) => valueOf(slot.total)));
  const labelEvery = Math.ceil(slots.length / 8);
  const columns = slots.map((slot, index) => {
    const detail = parts.map(([key, text]) => `${text} ${partText(slot, key)}`).join("\n");
    const selected = usagePage.slot?.start === slot.start;
    return h("button", {
      class: `uchart-col ${selected ? "is-selected" : ""}`.trim(), type: "button",
      title: t("{0} · 合计 {1}\n{2}", slot.label, totalText(slot.total), detail),
      "aria-label": t("{0}，合计 {1}", slot.label, totalText(slot.total)), "aria-pressed": String(selected),
      onclick: () => selectUsageSlot(selected ? null : slot),
    },
    h("span", { class: "uchart-stack" }, parts.map(([key, , color]) => {
      const value = partValue(slot, key);
      return value ? h("span", { class: `uchart-seg ${color}`, style: { height: `${(value / max) * 100}%` } }) : null;
    })),
    h("span", { class: "uchart-x", text: index % labelEvery === 0 || index === slots.length - 1 ? slot.label : "" }));
  });
  const legend = h("ul", { class: "uchart-legend" }, parts.map(([, text, color]) =>
    h("li", null, h("span", { class: `quota-swatch ${color}`, "aria-hidden": "true" }), h("span", { text }))));
  return h("div", { class: "uchart" }, h("div", { class: "uchart-plot" }, columns), legend);
}

function cacheIsLow(turn) {
  const prompt = (turn.input_tokens || 0) + (turn.cache_read_tokens || 0) + (turn.cache_creation_tokens || 0);
  return typeof turn.cache_hit_percent === "number" && prompt >= CACHE_VERDICT_MIN_PROMPT && turn.cache_hit_percent < CACHE_LOW_PERCENT;
}

function turnTime(ms) {
  return new Date(ms).toLocaleString("zh-CN", { month: "numeric", day: "numeric", hour: "2-digit", minute: "2-digit", second: "2-digit", hour12: false });
}

// Show the recorded estimate. Today's catalog prices cannot reconstruct a
// historical reply's rate or context tier.
function turnCostButton(turn) {
  const cost = turn.estimated_cost_usd;
  const priced = !turnFailed(turn) && Number.isFinite(cost) && cost >= 0;
  const label = priced ? usd(cost) : t("未估算");
  return h("button", {
    class: "chip-btn mono", type: "button", text: label, title: t("查看费用与用量"),
    "aria-haspopup": "dialog", "aria-label": t("查看 {0} 的费用与用量，{1}", turn.upstream_model_id, label),
    onclick: () => {
      const counters = [
        [t("未缓存输入"), turn.input_tokens],
        [t("缓存读取"), turn.cache_read_tokens],
        [t("缓存写入"), turn.cache_creation_tokens],
        [t("输出"), turn.output_tokens],
      ];
      const knownUsage = counters.some(([, value]) => Number.isFinite(value));
      const note = turnFailed(turn) ? t("请求失败，未计入预估费用。")
        : priced ? t("按上游模型的 API 标价估算，实际扣费以服务商账单为准。")
        : !knownUsage ? t("这条回复没有可用于估算的 Token 计数。")
        : cost === null ? t("已记录用量，缺少可用的模型标价。")
        : t("这条记录未提供费用估算。");
      const amount = !priced ? label : cost > 0 && cost < 0.000001 ? "<$0.000001"
        : `$${cost.toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 6 })}`;
      const rows = [
        [t("服务商 ID"), str(turn.provider_id)],
        [t("目录模型"), str(turn.catalog_slug)],
        [t("上游请求模型"), str(turn.upstream_model_id)],
        [t("上游返回模型"), str(turn.returned_model)],
      ];
      const facts = (items) => h("dl", { class: "kv" }, items.flatMap(([key, value]) => [
        h("dt", { text: key }), h("dd", { class: "mono", text: value }),
      ]));
      openSheet(t("费用与用量"), h("div", { class: "form" },
        h("div", { class: "metric" },
          h("span", { class: "metric-label", text: `${t("预估费用")} · ${turnTime(turn.at_ms)}` }),
          h("strong", { class: "metric-value", text: amount }),
          h("span", { class: "metric-sub", text: note })),
        facts(rows),
        h("strong", { text: t("Token 明细") }),
        facts([...counters, [t("思考 Token"), turn.reasoning_tokens]].map(([key, value]) =>
          [key, Number.isFinite(value) ? numberFormat.format(value) : "\u2014"])),
        h("p", { class: "card-note", text: t("未单列缓存价格时采用输入价。思考 Token 不单独累加。破折号表示未报告。") })));
    },
  });
}

function turnRow(turn) {
  const failed = turnFailed(turn);
  const substituted = turnSubstituted(turn);
  // Reasoning stays in tokens like every other column; some upstreams only
  // stream thinking text, whose length is kept as a hover hint.
  const reasoning = typeof turn.reasoning_tokens === "number" ? compact(turn.reasoning_tokens) : "\u2014";
  return h("tr", { class: failed ? "is-failed" : null },
    h("td", { class: "mono nowrap", text: turnTime(turn.at_ms) }),
    h("td", null, failed
      ? h("span", { class: "badge badge-bad", title: turn.error || t("请求失败"), text: t("失败") })
      : h("span", { class: "status-ok", text: t("成功") })),
    h("td", null, h("button", {
      class: "chip-btn mono", type: "button", text: turn.session_display || turn.session,
      title: usagePage.session ? t("显示全部会话") : t("只看这个会话"),
      onclick: () => { usagePage.session = usagePage.session ? "" : turn.session; render({ animate: false }); },
    })),
    h("td", { class: "nowrap", text: turn.client || "\u2014" }),
    h("td", { class: "turn-model" },
      turn.provider_id?.includes("/") ? h("div", { class: "row-sub mono", text: t("请求 {0}", turn.catalog_slug) }) : null,
      h("span", { text: turn.upstream_model_id }),
      h("span", { class: "row-sub", text: ` · ${providerName(turn.provider_id)}` }),
      substituted ? h("span", { class: "substituted", title: t("上游实际返回的模型与请求不同"), text: ` → ${turn.returned_model}` }) : null),
    h("td", { class: "r", text: compact(turn.input_tokens) }),
    h("td", { class: `r ${cacheIsLow(turn) ? "is-low" : ""}`.trim(), title: cacheIsLow(turn) ? t("长提示的缓存命中低于 50%") : null },
      compact(turn.cache_read_tokens), h("span", { class: "row-sub", text: ` ${fixed(turn.cache_hit_percent, 0, "%")}` })),
    h("td", { class: "r", text: compact(turn.output_tokens) }),
    h("td", { class: "r" }, turnCostButton(turn)),
    h("td", { class: "r", text: reasoning, title: turn.reasoning_chars ? t("思考文本 {0} 字", compact(turn.reasoning_chars)) : null }),
    h("td", { class: "r", text: fixed(turn.ttft_ms, 0, " ms") }),
    h("td", { class: "r", text: fixed(turn.output_tps, 1, " t/s") }));
}

const TURN_COLUMNS = [t("时间"), t("状态"), t("会话"), t("客户端"), t("模型"), t("未缓存输入"), t("命中缓存"), t("输出"), t("费用"), t("思考 Token"), t("首字"), t("速度")];

function turnsTable(turns) {
  if (!turns.length) return emptyState(t("没有匹配的回复"), t("调整上方筛选，或选择其他时间范围。"));
  const body = h("tbody");
  if (usagePage.grouped) {
    const groups = new Map();
    for (const turn of turns) {
      if (!groups.has(turn.session)) groups.set(turn.session, []);
      groups.get(turn.session).push(turn);
    }
    for (const [session, rows] of groups) {
      const open = usagePage.expanded.has(session);
      const stats = rows.reduce((total, turn) => addStats(total, rowStats(turn, turnFailed(turn), true)), emptyStats());
      body.append(h("tr", { class: "group-row" }, h("td", { colspan: String(TURN_COLUMNS.length) },
        h("button", {
          class: "group-toggle", type: "button", "aria-expanded": String(open),
          onclick: () => { open ? usagePage.expanded.delete(session) : usagePage.expanded.add(session); render({ animate: false }); },
        },
        h("span", { class: "group-caret", "aria-hidden": "true", text: open ? "\u25be" : "\u25b8" }),
        h("span", { class: "mono", text: rows[0].session_display || session }),
        h("span", { class: "row-sub", text: t("{0} 次 · {1} tokens{2}", rows.length, compact(tokensOf(stats)), stats.errors ? t(" · 失败 {0}", stats.errors) : "") + (stats.costed ? ` · ${usd(stats.cost, stats.unpriced)}` : "") })))));
      if (open) for (const turn of rows) body.append(turnRow(turn));
    }
  } else {
    for (const turn of turns.slice(0, usagePage.shown)) body.append(turnRow(turn));
  }
  const rest = usagePage.grouped ? 0 : turns.length - usagePage.shown;
  return h("div", null,
    h("div", { class: "table-wrap" }, h("table", { class: "table turns" },
      h("thead", null, h("tr", null, ...TURN_COLUMNS.map((text, index) => h("th", { class: index > 4 ? "r" : null, scope: "col", text })))),
      body)),
    rest > 0 ? h("div", { class: "turns-more" }, h("button", {
      class: "btn btn-ghost btn-sm", type: "button", text: t("显示更多（还有 {0} 条）", rest),
      onclick: () => { usagePage.shown += TURN_PAGE; render({ animate: false }); },
    })) : null);
}

function usageFilters(turns, substitutions) {
  // Keep an active filter visible and clearable even when a window has no matches.
  const models = [...new Set([usagePage.model, ...turns.map((turn) => turn.upstream_model_id)].filter(Boolean))].sort();
  const clients = [...new Set([usagePage.client, ...turns.map((turn) => turn.client)].filter(Boolean))].sort();
  const rerender = (patch) => { Object.assign(usagePage, patch, { shown: TURN_PAGE }); render({ animate: false }); };
  const toggle = (label, key) => h("label", { class: "chip" },
    h("input", { type: "checkbox", checked: usagePage[key], onchange: (event) => rerender({ [key]: event.target.checked }) }), label);
  const chip = (text, clear) => h("button", { class: "chip-btn", type: "button", "aria-label": t("清除筛选：{0}", text), text: `${text} \u00d7`, onclick: clear });
  return h("div", { class: "usage-toolbar usage-filters" },
    segmented([["all", t("全部")], ["ok", t("成功")], ["failed", t("失败")]], usagePage.status, (status) => rerender({ status }), t("状态")),
    h("select", { class: "select select-sm", "aria-label": t("模型"), onchange: (event) => rerender({ model: event.target.value }) },
      h("option", { value: "", text: t("全部模型"), selected: !usagePage.model }),
      models.map((id) => h("option", { value: id, text: id, selected: usagePage.model === id }))),
    clients.length > 1 || usagePage.client ? h("select", { class: "select select-sm", "aria-label": t("客户端"), onchange: (event) => rerender({ client: event.target.value }) },
      h("option", { value: "", text: t("全部客户端"), selected: !usagePage.client }),
      clients.map((name) => h("option", { value: name, text: name, selected: usagePage.client === name }))) : null,
    substitutions || usagePage.substitutions ? toggle(t("仅看模型替换（{0}）", substitutions), "substitutions") : null,
    toggle(t("按会话分组"), "grouped"),
    usagePage.slot ? chip(usagePage.slot.label, () => selectUsageSlot(null)) : null,
    usagePage.session ? chip(t("会话 {0}", turns.find((turn) => turn.session === usagePage.session)?.session_display || usagePage.session), () => rerender({ session: "" })) : null);
}

RENDERERS.usage = () => {
  const gateways = (state.snapshot?.providers || []).filter((p) => p.enabled && p.preset_id === "remote-mixin");
  if (usagePage.remote && !gateways.some((p) => p.id === usagePage.remote)) {
    resetUsageSession();
  }
  const online = usagePage.remote || gatewayRunning();
  if (online && !usagePage.data && !usagePage.loading && !usagePage.error) void loadUsageDetails();
  const reload = (patch) => {
    resetUsageSlot();
    if ((patch.days && patch.days !== usagePage.days) || (patch.remote !== undefined && patch.remote !== usagePage.remote)) usagePage.data = null;
    Object.assign(usagePage, patch);
    void loadUsageDetails();
    render({ animate: false });
  };
  const daily = usagePage.data?.daily || [];
  const allTurns = usagePage.data?.turns || [];
  const providers = [...new Set([...daily.map((row) => row.provider_id), ...allTurns.map((turn) => turn.provider_id)])].sort();
  if (usagePage.data && usagePage.provider && !providers.includes(usagePage.provider)) Object.assign(usagePage, { provider: "", session: "" });
  const byProvider = (row) => !usagePage.provider || row.provider_id === usagePage.provider;

  const toolbar = h("div", { class: "usage-toolbar" },
    gateways.length ? h("select", { class: "select select-sm", "aria-label": t("用量来源"),
      onchange: (event) => reload({ remote: event.target.value, provider: "", session: "", model: "", client: "" }) },
      h("option", { value: "", text: t("本机用量"), selected: !usagePage.remote }),
      gateways.map((p) => h("option", { value: p.id, text: p.remote_limited ? t("本授权用量 · {0}", providerName(p)) : t("云端总量 · {0}", providerName(p)), selected: p.id === usagePage.remote }))) : null,
    segmented(USAGE_DAYS, usagePage.days, (days) => reload({ days, session: "" }), t("统计范围")),
    h("select", { class: "select select-sm", "aria-label": "Provider", onchange: (event) => { Object.assign(usagePage, { provider: event.target.value, session: "" }); render({ animate: false }); } },
      h("option", { value: "", text: t("全部 Provider"), selected: !usagePage.provider }),
      providers.map((id) => h("option", { value: id, text: providerName(id), selected: usagePage.provider === id }))),
    h("button", { class: `btn btn-ghost btn-sm ${usagePage.loading ? "is-busy" : ""}`.trim(), type: "button", text: t("刷新"), disabled: usagePage.loading, onclick: () => reload({}) }));

  if (!online) return [toolbar, card(null, null, emptyState(t("网关未运行"), t("启动网关后即可查看用量明细。")))];
  const warning = usagePage.error ? h("div", { class: "notice", role: "alert" },
    h("span", { class: "dot is-bad notice-mark", "aria-hidden": "true" }),
    h("div", null, h("strong", { text: usagePage.data ? t("刷新失败，显示上次读取的用量") : t("无法读取用量") }),
      h("div", { class: "card-note", text: usagePage.error.message }), technicalDetails(usagePage.error))) : null;
  if (!usagePage.data) return [toolbar, warning || h("div", { class: "skeleton" })];

  const days = Number(usagePage.days);
  const rows = usagePage.provider ? daily.filter(byProvider) : daily;
  const providerTurns = usagePage.provider ? allTurns.filter(byProvider) : allTurns;
  const hours = (usagePage.data.hourly || []).filter(byProvider);
  const { slots, current, previous } = usageSlots(rows, providerTurns, days, hours);
  const providerTotals = new Map();
  for (const slot of slots) for (const [key, stats] of slot.byProvider) providerTotals.set(key, (providerTotals.get(key) || 0) + tokensOf(stats));
  const keys = [...providerTotals.entries()].sort((a, b) => b[1] - a[1]).map(([key]) => key);

  const source = usagePage.slot ? (usagePage.slotTurns || []).filter(byProvider) : providerTurns;
  let substitutions = 0;
  const turns = [];
  for (const turn of source) {
    const substituted = turnSubstituted(turn);
    if (substituted) substitutions += 1;
    if (usagePage.session && turn.session !== usagePage.session) continue;
    if (usagePage.status !== "all" && (usagePage.status === "failed") !== turnFailed(turn)) continue;
    if (usagePage.model && turn.upstream_model_id !== usagePage.model) continue;
    if (usagePage.client && turn.client !== usagePage.client) continue;
    if (usagePage.substitutions && !substituted) continue;
    turns.push(turn);
  }
  const chartControls = h("div", { class: "usage-toolbar" },
    segmented([["tokens", "Tokens"], ["requests", t("请求")], ["cost", t("费用")]], usagePage.chart, (chart) => { usagePage.chart = chart; render({ animate: false }); }, t("图表指标")),
    segmented([["merge", t("构成")], ["split", t("按 Provider")]], usagePage.split ? "split" : "merge", (value) => { usagePage.split = value === "split"; render({ animate: false }); }, t("图表分组")));
  if (usagePage.remote) {
    const totals = new Map();
    const selectedHour = days === 1 && usagePage.slot
      ? slots.find((slot) => slot.start === usagePage.slot.start) : null;
    if (selectedHour) {
      for (const [provider, stats] of selectedHour.byProvider) {
        totals.set(provider, { provider, stats });
      }
    } else for (const row of rows) {
      const day = row.day * DAY_MS;
      if (usagePage.slot ? day !== usagePage.slot.start : day < slots[0].start) continue;
      const key = JSON.stringify([row.provider_id, row.model_id]);
      const entry = totals.get(key) || { provider: row.provider_id, model: row.model_id, stats: emptyStats() };
      addStats(entry.stats, rowStats(row));
      totals.set(key, entry);
    }
    const labels = selectedHour ? [t("服务商")] : [t("服务商"), t("模型")];
    const table = h("div", { class: "table-wrap" }, h("table", { class: "table" },
      h("thead", null, h("tr", null, ...[...labels, t("请求次数"), "Tokens", t("预估费用")].map((text, i) =>
        h("th", { scope: "col", class: i >= labels.length ? "r" : null, text })))),
      h("tbody", null, ...[...totals.values()].sort((a, b) => tokensOf(b.stats) - tokensOf(a.stats)).map(({provider, model, stats}) =>
        h("tr", null, h("td", { text: providerName(provider) }), selectedHour ? null : h("td", { class: "mono", text: model }),
          h("td", { class: "r", text: compact(attempts(stats)) }), h("td", { class: "r", text: compact(tokensOf(stats)) }),
          h("td", { class: "r", text: usd(costOf(stats), stats.unpriced),
            title: stats.unpriced ? t("{0} 次回复没有标价", stats.unpriced) : null }))))));
    const limited = gateways.find(p => p.id === usagePage.remote)?.remote_limited;
    return [toolbar, warning, usageCards(current, previous, slots),
      card(days === 1 ? t("每小时用量") : t("每日用量"), days === 1
        ? t("点击小时可查看该时段各服务商的用量。") : limited ? t("仅统计本授权的用量，点击日期可筛选模型明细。") : t("包含网关上所有设备的用量，点击日期可筛选模型明细。"), usageChart(slots, keys), chartControls),
      card(selectedHour ? t("各服务商用量") : t("云端模型用量"), usagePage.slot?.label,
        totals.size ? table : h("p", { class: "muted", text: t("暂无用量记录") }), null, "card-flush")];
  }
  const tableNote = usagePage.slotLoading || usagePage.slotError ? usagePage.slot.label
    : t("{0} 条{1}；点击柱子只看该时段", turns.length, usagePage.slot ? `（${usagePage.slot.label}）` : t("，最近 {0} 条以内", allTurns.length));
  const ledger = usagePage.slotLoading ? h("div", { role: "status" }, emptyState(t("正在读取所选时段…")))
    : usagePage.slotError ? h("div", { role: "alert" }, emptyState(t("读取所选时段失败"), usagePage.slotError.message,
      [technicalDetails(usagePage.slotError), h("button", { class: "btn btn-sm", type: "button", text: t("重试"), onclick: () => selectUsageSlot(usagePage.slot) })]))
    : turnsTable(turns);
  return [
    toolbar,
    warning,
    usageCards(current, previous, slots),
    card(days === 1 ? t("每小时用量") : t("每日用量"), helpTip(t("悬停查看明细，点击柱子筛选下方回复")), usageChart(slots, keys), chartControls),
    card(t("回复明细"), tableNote, h("div", null, usageFilters(source, substitutions), ledger), null, "card-flush"),
  ];
};

// ---------- Quota ----------
// Rings mirror Apple Activity: one concentric ring per quota window of a
// provider. Bars keep the classic linear view. Both read the same CLI rows.

const QUOTA_VIEW_KEY = "codex-mixin-quota-view";
const QUOTA_VIEWS = [["ring", t("圆环")], ["bar", t("条形")]];
const QUOTA_WARN_RATIO = 0.9;
// Ring geometry in SVG user units; more than four rings stop being legible.
const RING_SIZE = 120;
// Rings share a fixed band so the hole keeps room for the percentage label;
// more rings means thinner strokes rather than a smaller center.
const RING_STROKE_MAX = 11;
const RING_BAND = 30;
const RING_GAP = 3;
const RING_MAX = 4;
const QUOTA_LABELS = { five_hour: t("5 小时"), weekly: t("每周"), monthly: t("每月"), monthly_usage: t("本月支出"), balance: t("余额"), quota: t("额度") };
const SVG_NS = "http://www.w3.org/2000/svg";
const amountFormat = new Intl.NumberFormat(document.documentElement.lang || undefined, { maximumFractionDigits: 2 });

function quotaView() {
  try {
    return localStorage.getItem(QUOTA_VIEW_KEY) === "bar" ? "bar" : "ring";
  } catch {
    return "ring";
  }
}

function finiteAmount(value) {
  return typeof value === "number" && Number.isFinite(value) && value >= 0 ? value : null;
}

// Keep rounded readings distinct from zero, full and over-limit quotas.
function quotaPercent(value, step) {
  if (value > 0 && value < step) return `<${step}`;
  if (value > 100 - step && value < 100) return `>${100 - step}`;
  if (value > 100 && value < 100 + step) return ">100";
  return amountFormat.format(step === 1 ? Math.round(value) : value);
}

function quotaAmount(value) {
  return value > 0 && value < 0.01 ? "<0.01" : amountFormat.format(value);
}

// Wallet balances and monthly spending caps are independent CLI amounts.
function quotaEntry(row) {
  const percent = row.unit === "percent";
  const monthly = Object.hasOwn(row, "monthly_usage");
  const wallet = monthly || row.kind === "balance" || row.quota_id === "balance";
  const used = finiteAmount(row.monthly_usage ?? row.used ?? row.value);
  const limit = finiteAmount(row.limit ?? (percent ? 100 : null));
  const reportedRemaining = finiteAmount(row.remaining);
  const balance = finiteAmount(row.balance) ?? (wallet ? reportedRemaining : null);
  // The CLI also copies a plugin balance into a missing remaining field.
  const remaining = reportedRemaining === balance ? null : reportedRemaining;
  const percentLeft = remaining ?? (used !== null && limit ? Math.max(limit - used, 0) : null);
  let ratio = null;
  if (limit && !row.error) {
    if (used !== null) ratio = used / limit;
    else if (remaining !== null) ratio = (limit - remaining) / limit;
  }
  const id = monthly && (used !== null || limit !== null) ? "monthly_usage" : row.quota_id || "quota";
  const label = id.endsWith("/access_budget") ? t("分配额度") : QUOTA_LABELS[id] || row.remote_window_label || row.label || row.display_name || id;
  const currency = percent ? "" : str(row.currency ?? row.unit, "");
  let value = t("额度未知");
  if (row.error) value = t("查询失败");
  else if (percent && percentLeft !== null) value = t("剩余 {0}%", quotaPercent(percentLeft, 0.01));
  else if (balance !== null) value = t("余额 {0} {1}", quotaAmount(balance), currency).trim();
  else if (used !== null && limit) value = `${quotaAmount(used)} / ${quotaAmount(limit)} ${currency}`.trim();
  else if (remaining !== null) value = t("余额 {0} {1}", quotaAmount(remaining), currency).trim();
  else if (used !== null) value = t("已用 {0} {1}", quotaAmount(used), currency).trim();
  const detail = [];
  if (row.remote_gateway_id && row.fetched_at) {
    const date = new Date(row.fetched_at);
    if (Number.isFinite(date.getTime())) detail.push(t("网关更新于 {0}", date.toLocaleTimeString()));
  }
  if (monthly && balance !== null) {
    if (used !== null) detail.push(t("本月已用 {0} {1}", quotaAmount(used), currency).trim());
    if (limit !== null) detail.push(t("月上限 {0} {1}", quotaAmount(limit), currency).trim());
  } else if (balance !== null && used !== null && !percent) {
    const amount = limit ? `${quotaAmount(used)} / ${quotaAmount(limit)}` : quotaAmount(used);
    detail.push(t("已用 {0} {1}", amount, currency).trim());
  }
  if (!percent && remaining !== null && (balance !== null || (limit && used !== null))) {
    detail.push(t("剩余 {0} {1}", quotaAmount(remaining), currency).trim());
  }
  if (row.credits === true) detail.push(t("额度用完后继续使用积分"));
  if (row.free === true) detail.push(t("免费额度"));
  if (finiteAmount(row.outlasts) !== null && row.outlasts > 0) detail.push(t("重置后保留 {0} {1}", quotaAmount(row.outlasts), currency).trim());
  if (row.sessions && finiteAmount(row.sessions.used) !== null && finiteAmount(row.sessions.limit) !== null) {
    detail.push(t("会话 {0} / {1}", quotaAmount(row.sessions.used), quotaAmount(row.sessions.limit)));
  }
  const reset = row.reset_at ? new Date(row.reset_at) : null;
  const expires = row.runs_out_at ? new Date(row.runs_out_at) : null;
  if (expires && !Number.isNaN(expires.getTime()) && finiteAmount(row.runs_out) !== null) {
    detail.push(t("{0} {1} 于 {2} 到期", quotaAmount(row.runs_out), currency,
      expires.toLocaleString(document.documentElement.lang || undefined)));
  }
  return {
    label,
    value,
    detail: detail.join(" · "),
    marker: finiteAmount(row.marker),
    error: row.error ? String(row.error) : "",
    ratio: ratio === null || !Number.isFinite(ratio) ? null : Math.max(ratio, 0),
    reset: reset && !Number.isNaN(reset.getTime()) ? t("{0} 重置", reset.toLocaleString(document.documentElement.lang || undefined, { month: "numeric", day: "numeric", hour: "2-digit", minute: "2-digit" })) : "",
  };
}

function quotaGroups(rows) {
  const groups = new Map();
  for (const row of rows) {
    const id = row.provider_id || "unknown";
    if (!groups.has(id)) groups.set(id, { id, name: row.provider_display_name || row.display_name || id, entries: [] });
    groups.get(id).entries.push(quotaEntry(row));
  }
  return [...groups.values()];
}

function svgNode(tag, attrs) {
  const node = document.createElementNS(SVG_NS, tag);
  for (const [key, value] of Object.entries(attrs)) node.setAttribute(key, String(value));
  return node;
}

function percentText(ratio) {
  return `${quotaPercent(ratio * 100, 1)}%`;
}

function quotaRings(shown, animate) {
  const center = RING_SIZE / 2;
  const svg = svgNode("svg", { viewBox: `0 0 ${RING_SIZE} ${RING_SIZE}`, class: "quota-rings", "aria-hidden": "true" });
  const turn = svgNode("g", { transform: `rotate(-90 ${center} ${center})` });
  svg.append(turn);
  const stroke = Math.min(RING_STROKE_MAX, (RING_BAND - RING_GAP * (shown.length - 1)) / shown.length);
  shown.forEach((entry, index) => {
    const radius = center - stroke / 2 - index * (stroke + RING_GAP);
    const circumference = 2 * Math.PI * radius;
    const ring = svgNode("g", { class: `quota-ring ring-${index + 1}` });
    ring.style.setProperty("--ring-stroke", String(stroke));
    ring.append(svgNode("circle", { class: "quota-ring-track", cx: center, cy: center, r: radius }));
    const fill = Math.min(entry.ratio, 1);
    if (fill > 0) {
      const target = circumference * (1 - fill);
      const arc = svgNode("circle", { class: "quota-ring-fill", cx: center, cy: center, r: radius, "stroke-dasharray": circumference.toFixed(2), "stroke-dashoffset": (animate ? circumference : target).toFixed(2) });
      if (animate) requestAnimationFrame(() => requestAnimationFrame(() => arc.setAttribute("stroke-dashoffset", target.toFixed(2))));
      ring.append(arc);
    }
    turn.append(ring);
  });
  return svg;
}

function quotaLegend(entries, view, shown = []) {
  return h("ul", { class: "quota-legend" }, entries.map((entry) => {
    const tone = entry.error ? "is-bad" : entry.ratio !== null && entry.ratio >= QUOTA_WARN_RATIO ? "is-warn" : "";
    const index = shown.indexOf(entry);
    const swatch = index >= 0 ? h("span", { class: `quota-swatch ring-${index + 1}`, "aria-hidden": "true" }) : null;
    const bar = view === "bar" && entry.ratio !== null && !entry.error
      ? h("div", { class: "progress quota-bar", role: "progressbar", "aria-label": t("{0}已用", entry.label), "aria-valuemin": "0", "aria-valuemax": "100", "aria-valuenow": String(Math.min(entry.ratio, 1) * 100), "aria-valuetext": t("已用 {0}", percentText(entry.ratio)) },
        h("div", { class: `progress-bar ${tone}`.trim(), style: { transform: `scaleX(${Math.min(entry.ratio, 1)})` } }),
        entry.marker === null ? null : h("span", { class: "quota-marker", "aria-hidden": "true", style: { left: `${Math.min(entry.marker, 100)}%` } }))
      : null;
    return h("li", { class: `quota-entry ${tone}`.trim(), title: entry.error || null },
      h("div", { class: "quota-entry-head" },
        swatch,
        h("span", { class: "quota-entry-label", text: entry.label }),
        entry.ratio === null ? null : h("span", { class: "quota-entry-pct num", text: t("已用 {0}", percentText(entry.ratio)) })),
      h("div", { class: "quota-entry-value num", text: entry.value }),
      bar,
      entry.error ? h("p", { class: "quota-entry-note", text: entry.error }) : null,
      !entry.error && (entry.detail || entry.reset) ? h("p", { class: "quota-entry-note", text: [entry.detail, entry.reset].filter(Boolean).join(" · ") }) : null);
  }));
}

function quotaTile(group, view, animate) {
  // Keep the highest reported usage in the chart even with more than four windows.
  const ringed = view === "ring" ? group.entries.filter((entry) => entry.ratio !== null) : [];
  const primary = ringed.reduce((top, entry) => (!top || entry.ratio > top.ratio ? entry : top), null);
  const shown = ringed.slice(0, RING_MAX);
  if (primary && !shown.includes(primary)) shown[RING_MAX - 1] = primary;
  const label = group.entries.map((entry) => `${entry.label} ${entry.error ? t("查询失败") : `${entry.value}${entry.ratio === null ? "" : t("，已用 {0}", percentText(entry.ratio))}`}`).join("；");
  const visual = primary
    ? h("div", { class: "quota-visual", "aria-hidden": "true", title: primary.label }, quotaRings(shown, animate),
      h("div", { class: "quota-center" },
        h("strong", { class: `num ${primary.ratio >= QUOTA_WARN_RATIO ? "is-warn" : ""}`.trim(), text: percentText(primary.ratio) }),
        h("span", { text: t("已用") })))
    : null;
  return h("article", { class: `quota-tile quota-tile-${view}`, "aria-label": `${group.name}：${label}` },
    visual,
    h("div", { class: "quota-body" }, h("h3", { class: "quota-name", text: group.name }), quotaLegend(group.entries, view, shown)));
}

async function loadQuota() {
  if (state.quotaLoading) return;
  state.quotaLoading = true;
  state.quotaError = null;
  if (state.page === "home") render({ animate: false });
  try {
    state.quota = await api("/api/quota");
    state.quotaFresh = true;
  } catch (error) {
    state.quotaError = error;
    if (error.status !== 401) toast("bad", t("额度查询失败"), error.message, error);
  } finally {
    state.quotaLoading = false;
    if (state.page === "home") render({ animate: false });
  }
}

function quotaCard() {
  // First visit queries once; later refreshes are explicit to spare remote quota APIs.
  if (state.quota === null && !state.quotaLoading && state.quotaError === null) queueMicrotask(loadQuota);
  const view = quotaView();
  const toggle = segmented(QUOTA_VIEWS, view, (value) => {
    try { localStorage.setItem(QUOTA_VIEW_KEY, value); } catch { /* private mode keeps the default */ }
    state.quotaFresh = true;
    render({ animate: false });
  }, t("额度展示方式"));
  const reload = h("button", { class: `btn btn-ghost btn-sm ${state.quotaLoading ? "is-busy" : ""}`.trim(), type: "button", text: state.quota ? t("重新查询") : t("查询额度"), disabled: state.quotaLoading, onclick: loadQuota });
  let body;
  if (state.quotaLoading && !state.quota) body = h("p", { class: "card-note", text: t("正在向 Provider 查询额度…") });
  else if (!state.quota) body = h("div", { class: state.quotaError ? "issue" : "card-note", text: state.quotaError?.message || t("向支持额度接口的 Provider 查询额度用量。") }, technicalDetails(state.quotaError));
  else if (!state.quota.length) body = h("p", { class: "card-note", text: t("没有已启用的 Provider 提供额度接口。") });
  else {
    const animate = state.quotaFresh && !reduceMotion.matches;
    state.quotaFresh = false;
    body = h("div", { class: `quota-grid quota-grid-${view}` }, quotaGroups(state.quota).map((group) => quotaTile(group, view, animate)));
  }
  return card(t("额度"), null, body, [toggle, reload], state.quota?.length ? "card-bare" : "");
}

// Generic, read-only rendering of CLI JSON whose shape varies by provider.
function valueView(value, depth = 0) {
  if (Array.isArray(value)) {
    if (!value.length) return h("span", { class: "card-note", text: t("无") });
    return h("div", { class: "grid", style: { gap: "12px" } }, ...value.map((item) => valueView(item, depth + 1)));
  }
  if (value && typeof value === "object") {
    const list = h("dl", { class: "kv" });
    for (const [key, item] of Object.entries(value)) {
      list.append(h("dt", { text: key.replaceAll("_", " ") }), h("dd", null, item && typeof item === "object" && depth < 3 ? valueView(item, depth + 1) : h("span", { class: typeof item === "number" ? "num" : null, text: item && typeof item === "object" ? JSON.stringify(item) : str(item) })));
    }
    return list;
  }
  return h("span", { text: str(value) });
}

// ---------- Providers ----------
// Mirrors the desktop "服务商" page: provider list on the left, a
// models table and connection settings for the selected provider.

function providerCatalog() {
  const catalog = state.snapshot?.provider_catalog;
  if (!catalog || !Array.isArray(catalog.presets) || !Array.isArray(catalog.protocols)
      || !catalog.presets.some((preset) => preset.id === catalog.default_preset)
      || !catalog.protocols.some((protocol) => protocol.id === catalog.default_protocol)) {
    throw new Error("CLI provider catalog is missing or invalid; update the complete app bundle.");
  }
  return catalog;
}
function providerProtocols() {
  return providerCatalog().protocols.map((protocol) => [protocol.id, protocol.display_name, protocol.api_path]);
}
function providerDefinition(id) {
  const definition = providerCatalog().presets.find((preset) => preset.id === id);
  if (!definition) throw new Error(`CLI provider catalog does not describe ${id}`);
  if (!["api_key", "local_oauth", "aws_sigv4", "local_session"].includes(definition.auth_mode)
      || ["api_key_required", "custom_endpoint", "quota_username_required", "quota_credentials_required"]
        .some((flag) => typeof definition[flag] !== "boolean")) {
    throw new Error(`CLI provider catalog contains an invalid definition for ${id}`);
  }
  return definition;
}
const ISSUE_LABELS = {
  credentials_missing: t("缺少凭据"),
  no_routable_models: t("没有可路由模型"),
  selected_models_unavailable: t("所选模型不可用"),
  model_refresh_failed: t("模型刷新失败"),
};
const CONTEXT_UNIT = 1000;

const svc = {
  selected: null,
  tab: "models",
  filter: "all",
  query: "",
  sort: { key: "selected", reversed: false },
  benchMode: 1,
  benchTimeout: 60,
  manualOpen: false,
  drafts: {}, // provider id -> { models:Set, order, contexts:{id:tokens|null}, manual:Set }
};

function configuredProviders() {
  return (state.snapshot.providers || []).filter((provider) => provider.kind === "configured");
}

function providerName(provider) {
  if (typeof provider === "string") {
    const id = provider;
    if (id.includes("/")) {
      const [host, child] = id.split("/");
      const gateway = state.snapshot?.providers?.find((p) => p.id === host && p.preset_id === "remote-mixin");
      const origin = gateway?.cached_models?.find((m) => m.origin?.provider_id === child)?.origin;
      if (origin) return `${origin.provider_display_name} · ${providerName(gateway)}`;
    }
    provider = (state.snapshot?.providers || []).find((row) => row.id === id);
    if (!provider) return id;
  }
  const name = provider.display_name || provider.id;
  return (state.snapshot?.providers || []).filter((row) => (row.display_name || row.id) === name).length > 1
    ? `${name} (${provider.id})` : name;
}

const faviconBlobCache = new Map();
const FAVICON_READY_TTL_MS = 10 * 60 * 1000;
const FAVICON_MISSING_TTL_MS = 60 * 1000;

function revokeFaviconEntry(entry) {
  if (entry && entry.url) URL.revokeObjectURL(entry.url);
}

function clearFaviconCache() {
  for (const entry of faviconBlobCache.values()) revokeFaviconEntry(entry);
  faviconBlobCache.clear();
}

function pruneProviderFavicons(providerId, keepKey) {
  const prefix = `${providerId}|`;
  for (const [key, entry] of faviconBlobCache.entries()) {
    if (key.startsWith(prefix) && key !== keepKey) {
      revokeFaviconEntry(entry);
      faviconBlobCache.delete(key);
    }
  }
}

function ensureProviderFavicon(providerId, websiteUrl, key) {
  if (!state.token) return;
  const existing = faviconBlobCache.get(key);
  const now = Date.now();
  if (existing && (existing.status === "pending" || existing.expiresAt > now)) return;
  if (existing) {
    revokeFaviconEntry(existing);
    faviconBlobCache.delete(key);
  }
  pruneProviderFavicons(providerId, key);
  const pending = { status: "pending", url: null, expiresAt: now + FAVICON_MISSING_TTL_MS };
  faviconBlobCache.set(key, pending);
  const requestUrl = `/api/provider-favicons/${encodeURIComponent(providerId)}?v=${encodeURIComponent(websiteUrl)}`;
  fetch(requestUrl, {
    headers: { Authorization: `Bearer ${state.token}` },
    cache: "no-store",
  })
    .then((response) => (faviconBlobCache.get(key) === pending && response.ok ? response.blob() : null))
    .then((blob) => {
      if (faviconBlobCache.get(key) !== pending) return;
      if (!blob || blob.size === 0) {
        faviconBlobCache.set(key, { status: "missing", url: null, expiresAt: Date.now() + FAVICON_MISSING_TTL_MS });
        return;
      }
      const url = URL.createObjectURL(blob);
      faviconBlobCache.set(key, { status: "ready", url, expiresAt: Date.now() + FAVICON_READY_TTL_MS });
      for (const img of document.querySelectorAll("img[data-favicon-key]")) {
        if (img.dataset.faviconKey === key) img.src = url;
      }
    })
    .catch(() => {
      if (faviconBlobCache.get(key) !== pending) return;
      faviconBlobCache.set(key, { status: "missing", url: null, expiresAt: Date.now() + FAVICON_MISSING_TTL_MS });
    });
}

function providerIcon(provider, size = 28) {
  const iconName = provider.icon || "custom";
  const fallbackSrc = `/provider-icons/${encodeURIComponent(iconName)}`;
  const useFavicon = iconName === "custom" && Boolean(provider.website_url && provider.id && state.token);
  const faviconKey = useFavicon ? `${provider.id}|${provider.website_url}` : "";
  const cached = useFavicon ? faviconBlobCache.get(faviconKey) : null;
  const fresh = cached && cached.expiresAt > Date.now();
  const initialSrc = fresh && cached.status === "ready" && cached.url ? cached.url : fallbackSrc;
  const attrs = { class: "svc-icon", src: initialSrc, alt: "", width: String(size), height: String(size) };
  if (useFavicon) attrs["data-favicon-key"] = faviconKey;
  const icon = h("img", attrs);
  icon.addEventListener("error", () => {
    if (icon.dataset.fallbackTried !== "1" && icon.getAttribute("src") !== fallbackSrc) {
      icon.dataset.fallbackTried = "1";
      icon.src = fallbackSrc;
      return;
    }
    icon.replaceWith(h("span", { class: "svc-icon svc-icon-fallback", "aria-hidden": "true", text: providerName(provider).slice(0, 1) }));
  });
  if (useFavicon && (!cached || (cached.status !== "pending" && !fresh))) {
    ensureProviderFavicon(provider.id, provider.website_url, faviconKey);
  }
  if (!provider.native_plugin_id) return icon;
  const puzzle = svgNode("svg", { viewBox: "0 0 16 16", fill: "none", stroke: "currentColor", "stroke-width": "1.5", "stroke-linecap": "round", "stroke-linejoin": "round", "aria-hidden": "true" });
  puzzle.append(svgNode("path", { d: "M13.5 9V5.5a1.5 1.5 0 0 0-1.5-1.5H9.8a1.5 1.5 0 1 1-3 0H4.5A1.5 1.5 0 0 0 3 5.5v2.2a1.5 1.5 0 1 1 0 3v1.8A1.5 1.5 0 0 0 4.5 14h2.3a1.5 1.5 0 1 1 3 0H12a1.5 1.5 0 0 0 1.5-1.5V10.7a1.5 1.5 0 1 1 0-1.7z" }));
  const badge = h("span", { class: "svc-plugin-badge", title: t("由插件管理"), "aria-label": t("由插件管理") }, puzzle);
  return h("span", { class: "svc-icon-wrap" }, icon, badge);
}

// Providers advertise the actions the backend supports for them. Payloads from
// an older CLI carry no list, so the previous split stays in effect there: the
// official row was read-only and every configured row could be managed.
function providerCan(provider, action) {
  if (Array.isArray(provider.available_actions)) return provider.available_actions.includes(action);
  return provider.kind !== "official" || action === "refresh_catalog";
}

function providerHealth(provider) {
  if (!provider.enabled) return { tone: "", text: t("停用") };
  if (provider.readiness === "degraded") return { tone: "is-bad", text: t("需要处理") };
  return { tone: "is-ok", text: t("正常") };
}

function draftFor(provider) {
  if (!svc.drafts[provider.id]) {
    svc.drafts[provider.id] = { models: new Set(provider.selected_models || []), order: provider.model_order || "family", contexts: {}, manual: new Set() };
  }
  return svc.drafts[provider.id];
}

// Pending model changes compared with the saved provider document.
function modelChanges(provider) {
  const draft = svc.drafts[provider.id];
  if (!draft) return 0;
  const saved = new Set(provider.selected_models || []);
  let count = Object.keys(draft.contexts).length;
  for (const id of draft.models) if (!saved.has(id)) count += 1;
  for (const id of saved) if (!draft.models.has(id)) count += 1;
  const savedOrder = provider.selected_models || [];
  if (draft.order !== (provider.model_order || "family") ||
      (draft.order === "manual" && count === 0 && [...draft.models].some((id, index) => id !== savedOrder[index]))) count += 1;
  return count;
}

function selectedModelIds(provider) {
  const draft = draftFor(provider);
  if (draft.order === "manual") return [...draft.models];
  const known = (provider.cached_models || []).map((model) => typeof model === "string" ? model : model.id);
  const seen = new Set(known);
  return [...known.filter((id) => draft.models.has(id)), ...[...draft.models].filter((id) => !seen.has(id))];
}

function moveModel(provider, id, target) {
  const models = selectedModelIds(provider);
  const from = models.indexOf(id);
  if (from < 0 || target < 0 || target >= models.length || from === target) return;
  models.splice(from, 1);
  models.splice(target, 0, id);
  const draft = draftFor(provider);
  draft.models = new Set(models);
  draft.order = "manual";
  svc.sort = { key: "selected", reversed: false };
  render({ animate: false });
  const row = [...($(".svc-table tbody")?.children || [])].find((row) => row.dataset.model === id);
  row?.querySelector("input[type=checkbox]")?.focus();
}

// Native popovers escape scroll clipping and handle light dismiss and Escape.
function popoverMenu(label, items, buttonClass = "btn btn-ghost btn-icon") {
  const button = h("button", { class: buttonClass, type: "button", "aria-haspopup": "menu", "aria-expanded": "false", "aria-label": label, text: "\u22ef" });
  const menu = h("div", { class: "menu", role: "menu", popover: "auto" });
  button.popoverTargetElement = menu;
  const close = () => menu.hidePopover();
  for (const item of items) {
    if (item === "-") {
      menu.append(h("div", { class: "menu-sep", role: "separator" }));
      continue;
    }
    if (item.heading) {
      menu.append(h("div", { class: "menu-heading", text: item.heading }));
      continue;
    }
    menu.append(
      h("button", {
        class: `menu-item ${item.checked ? "is-checked" : ""}`.trim(),
        type: "button",
        role: item.checked === undefined ? "menuitem" : "menuitemradio",
        "aria-checked": item.checked === undefined ? null : String(item.checked),
        disabled: item.disabled,
        text: item.label,
        onclick: () => {
          close();
          item.run();
        },
      }),
    );
  }
  menu.addEventListener("keydown", (event) => {
    if (event.key === "Escape") {
      close();
      button.focus();
    }
  });
  menu.addEventListener("toggle", (event) => {
    const open = event.newState === "open";
    button.setAttribute("aria-expanded", String(open));
    if (open && menu.isConnected) menu.querySelector(".menu-item:not(:disabled)")?.focus();
  });
  return h("div", { class: "menu-anchor" }, button, menu);
}

// Clickable `?` icon that opens an explanatory native popover for technical terms.
function helpTip(text) {
  const button = h("button", {
    class: "help-tip-btn",
    type: "button",
    "aria-label": t("查看说明"),
    "aria-expanded": "false",
    title: text,
    text: "?",
  });
  const pop = h("div", { class: "help-tip-pop", role: "note", popover: "auto", text });
  button.popoverTargetElement = pop;
  button.addEventListener("click", (event) => event.stopPropagation());
  pop.addEventListener("toggle", (event) => {
    button.setAttribute("aria-expanded", String(event.newState === "open"));
  });
  return h("span", { class: "help-tip" }, button, pop);
}

function serviceList(providers, selected) {
  const order = configuredProviders().map((provider) => provider.id);
  const list = h("div", { class: "svc-list-rows", role: "listbox", "aria-label": t("服务商") });
  let dragged = null;
  const reorder = (id, target) => {
    const next = order.filter((item) => item !== id);
    next.splice(Math.max(0, Math.min(next.length, target)), 0, id);
    if (next.join() !== order.join()) runAction(null, "provider_reorder", { ids: next }, { ok: t("顺序已更新") });
  };
  for (const provider of providers) {
    const health = providerHealth(provider);
    const configured = provider.kind === "configured";
    const row = h(
      "div",
      {
        class: `svc-row ${provider.id === selected.id ? "is-selected" : ""}`.trim(),
        role: "option",
        tabindex: "0",
        "aria-selected": String(provider.id === selected.id),
        draggable: configured ? "true" : null,
        title: configured ? t("拖动排序；Alt + ↑/↓ 也可调整顺序") : null,
      },
      providerIcon(provider),
      h(
        "div",
        { class: "svc-row-main" },
        h("div", { class: "svc-row-name", text: providerName(provider) }),
        h("div", { class: "svc-row-sub" }, h("span", { class: `dot ${health.tone}`, "aria-hidden": "true" }), t("{0} · {1}/{2} 个模型", health.text, (provider.selected_models || []).length, (provider.cached_models || []).length)),
      ),
      configured ? h("span", { class: "svc-grip", "aria-hidden": "true" }) : null,
    );
    const choose = () => {
      svc.selected = provider.id;
      render({ animate: false });
      $(".svc-row.is-selected")?.focus();
    };
    row.addEventListener("click", choose);
    row.addEventListener("keydown", (event) => {
      if (event.key === "Enter" || event.key === " ") {
        event.preventDefault();
        choose();
      } else if (configured && event.altKey && (event.key === "ArrowUp" || event.key === "ArrowDown")) {
        event.preventDefault();
        reorder(provider.id, order.indexOf(provider.id) + (event.key === "ArrowUp" ? -1 : 1));
      }
    });
    if (configured) {
      row.addEventListener("dragstart", (event) => {
        dragged = provider.id;
        row.classList.add("is-dragging");
        event.dataTransfer.effectAllowed = "move";
      });
      row.addEventListener("dragend", () => row.classList.remove("is-dragging"));
      row.addEventListener("dragover", (event) => {
        if (!dragged) return;
        event.preventDefault();
        row.classList.add("is-drop-target");
      });
      row.addEventListener("dragleave", () => row.classList.remove("is-drop-target"));
      row.addEventListener("drop", (event) => {
        event.preventDefault();
        row.classList.remove("is-drop-target");
        if (dragged && dragged !== provider.id) reorder(dragged, order.indexOf(provider.id));
        dragged = null;
      });
    }
    list.append(row);
  }
  const remove = h("button", { class: "btn btn-ghost btn-icon btn-sm", type: "button", "aria-label": t("删除服务商"), text: "\u2212", disabled: !providerCan(selected, "remove") || state.busy, "data-action": "" });
  remove.addEventListener("click", () => runAction(remove, "provider_remove", { id: selected.id }, { ok: t("服务商已删除"), confirm: [t("删除 {0}？", providerName(selected)), t("这会移除该服务商的配置与模型选择，操作无法撤销。"), t("删除")] }));
  return h(
    "aside",
    { class: "svc-list" },
    h("header", { class: "svc-list-head" }, h("span", { text: t("服务商") }), h("div", { class: "card-actions" }, h("button", { class: "btn btn-ghost btn-icon btn-sm", type: "button", "aria-label": t("新增服务商"), text: "+", onclick: openAddProvider }), remove)),
    list,
  );
}
function serviceHeader(provider) {
  const official = provider.kind === "official";
  const health = providerHealth(provider);
  const binding = official ? provider.binding_state || null : null;
  // The official row is the default ChatGPT account. It is an ordinary instance
  // now, so it reports its own state instead of a fixed read-only badge.
  const badge = official
    ? !provider.enabled
      ? h("span", { class: "badge", text: t("停用") })
      : binding && binding !== "ready"
        ? h("span", { class: "badge badge-bad", text: t("需要重新授权") })
        : h("span", { class: "badge badge-ok", text: t("官方") })
    : provider.enabled ? h("span", { class: `badge ${health.tone === "is-bad" ? "badge-bad" : "badge-ok"}`, text: health.tone === "is-bad" ? t("需要处理") : t("配置就绪") }) : h("span", { class: "badge", text: t("停用") });
  const refreshed = provider.models_refreshed_at_ms ? t("上次刷新 {0}", new Date(provider.models_refreshed_at_ms).toLocaleString("zh-CN", { hour12: false })) : t("尚未刷新");
  const sub = [official ? t("官方服务商 · {0}", provider.instance_id || provider.id) : provider.id, t("已加入 {0} / 可选 {1}", (provider.selected_models || []).length, (provider.cached_models || []).length), refreshed].join(" · ");
  const tabList = provider.native_plugin_id
    ? [["models", t("模型")], ["plugin", t("插件与额度")], ["connection", t("连接设置")]]
    : [["models", t("模型")], ["connection", t("连接设置")]];
  const activeTab = provider.native_plugin_id || svc.tab !== "plugin" ? svc.tab : "models";
  const tabs = segmented(tabList, activeTab, (value) => {
    svc.tab = value;
    render({ animate: false });
  }, t("详情页面"));
  const items = [];
  if (providerCan(provider, "test")) items.push({ label: t("检查模型接口"), run: () => testProvider(provider) });
  if (providerCan(provider, "refresh_catalog")) {
    items.push({ label: t("刷新模型列表"), run: official
      ? () => runAction(null, "refresh_codex_catalog", null, { ok: t("官方模型目录已刷新") })
      : () => runAction(null, "provider_discover", { id: provider.id }, { ok: t("模型列表已刷新") }) });
  }
  const toggle = provider.enabled ? "disable" : "enable";
  if (providerCan(provider, toggle)) {
    items.push("-");
    items.push({ label: provider.enabled ? t("停用服务商") : t("启用服务商"), run: () => runAction(null, provider.enabled ? "provider_disable" : "provider_enable", { id: provider.id }, { ok: provider.enabled ? t("已停用") : t("已启用") }) });
  }
  const primaryBadge = provider.codex_primary_account
    ? h("span", { class: "badge badge-ok", text: t("Codex 主账户") })
    : null;
  return h(
    "header",
    { class: "svc-head" },
    providerIcon(provider, 36),
    h("div", { class: "svc-head-main", title: sub }, h("div", { class: "svc-head-title" }, h("span", { text: providerName(provider) }), badge, primaryBadge),
      nativeSlot("provider_badge", provider.id)),
    tabs,
    h("div", { class: "svc-head-actions" }, popoverMenu(t("更多服务商操作"), items)),
  );
}

async function testProvider(provider) {
  const result = await runAction(null, "provider_test", { id: provider.id }, { ok: t("模型接口检查完成") });
  if (result?.json) openSheet(t("{0} · 接口检查", providerName(provider)), h("div", { class: "form" }, valueView(result.json)));
}

function benchmarkFor(provider) {
  const results = state.snapshot.benchmark?.results || [];
  const map = new Map();
  for (const result of results) if (result.provider_id === provider.id) map.set(result.upstream_model || result.model, result);
  return map;
}

const CAPABILITIES = [
  ["supports_image", t("图片输入"), "M3 5h14v10H3z M3 12l4-4 4 4 2-2 4 4 M13 8.5a1 1 0 1 0 0.01 0"],
  ["supports_thinking", "Thinking", "M10 3a5 5 0 0 0-3 9v3h6v-3a5 5 0 0 0-3-9z M8 17h4"],
  ["supports_function_tools", "Function Tools", "M12.5 4.5a3 3 0 0 0-4 4L4 13l3 3 4.5-4.5a3 3 0 0 0 4-4l-2 2-2-1-1-2z"],
  ["supports_tool_search", "Tool Search", "M9 4a5 5 0 1 0 0 10A5 5 0 0 0 9 4z M13 13l4 4"],
  ["supports_web_search", "Web Search", "M10 3a7 7 0 1 0 0 14A7 7 0 0 0 10 3z M3 10h14 M10 3c-2.5 2.5-2.5 11.5 0 14 M10 3c2.5 2.5 2.5 11.5 0 14"],
];

function capabilityIcons(model) {
  const wrap = h("span", { class: "caps" });
  for (const [key, title, path] of CAPABILITIES) {
    const supported = model[key];
    const label = `${title}：${supported === true ? t("支持") : supported === false ? t("不支持") : t("未知")}${model.capability_probe_error ? t("。能力探测：{0}", model.capability_probe_error) : ""}`;
    const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    svg.setAttribute("viewBox", "0 0 20 20");
    svg.setAttribute("class", `cap ${supported === true ? "is-on" : supported === false ? "is-off" : "is-unknown"}`);
    svg.setAttribute("role", "img");
    svg.setAttribute("aria-label", label);
    const titleNode = document.createElementNS("http://www.w3.org/2000/svg", "title");
    titleNode.textContent = label;
    const shape = document.createElementNS("http://www.w3.org/2000/svg", "path");
    shape.setAttribute("d", path);
    svg.append(titleNode, shape);
    wrap.append(svg);
  }
  return wrap;
}

function modelRows(provider) {
  const draft = draftFor(provider);
  const selectedPositions = new Map(selectedModelIds(provider).map((id, index) => [id, index]));
  const saved = new Set(provider.selected_models || []);
  const fresh = new Set(provider.new_models || []);
  const unavailable = new Set(provider.unavailable_selected_models || []);
  const bench = benchmarkFor(provider);
  const seen = new Set();
  const rows = [];
  const push = (model, flags) => {
    if (seen.has(model.id)) return;
    seen.add(model.id);
    const override = provider.model_context_overrides?.[model.id];
    const draftContext = draft.contexts[model.id];
    rows.push({
      model,
      familyPosition: rows.length,
      selectedPosition: selectedPositions.get(model.id),
      selected: draft.models.has(model.id),
      savedSelected: saved.has(model.id),
      isNew: fresh.has(model.id),
      unavailable: flags.unavailable,
      manual: flags.manual,
      context: draftContext === undefined ? override ?? model.context_window : draftContext ?? model.source_context_window ?? model.context_window,
      overridden: draftContext === undefined ? override !== undefined : draftContext !== null,
      bench: bench.get(model.id),
    });
  };
  for (const model of provider.cached_models || []) push(typeof model === "string" ? { id: model } : model, {});
  for (const id of unavailable) push({ id, description: t("该已选模型不在当前模型列表中") }, { unavailable: true });
  for (const id of draft.manual) push({ id, manually_added: true, description: t("用户手动指定；未声明的能力需手动探测，可能计费") }, { manual: true });
  return rows;
}

function rowMatches(row) {
  const query = svc.query.trim().toLowerCase();
  if (query && !`${row.model.id} ${row.model.display_name || ""}`.toLowerCase().includes(query)) return false;
  if (svc.filter === "selected") return row.selected;
  if (svc.filter === "new") return row.isNew;
  if (svc.filter === "attention") return row.unavailable || Boolean(row.model.capability_probe_error);
  return true;
}

const SORTERS = {
  selected: (row) => (row.selected ? 0 : 1),
  model: (row) => row.familyPosition,
  ttft: (row) => row.bench?.ttft_ms ?? Infinity,
  tps: (row) => -(row.bench?.tps ?? -Infinity),
  context: (row) => -(row.context ?? 0),
  ratio: (row) => Number.parseFloat(String(row.model.ratio || "").replace(/x/i, "")) || Infinity,
};

function sortRows(rows) {
  const key = SORTERS[svc.sort.key] || SORTERS.selected;
  const direction = svc.sort.reversed ? -1 : 1;
  return rows.sort((a, b) => {
    const left = key(a);
    const right = key(b);
    if (left === right) return svc.sort.key === "selected" && a.selected && b.selected
      ? a.selectedPosition - b.selectedPosition
      : a.familyPosition - b.familyPosition;
    return (left < right ? -1 : 1) * direction;
  });
}
function contextCell(provider, row) {
  const draft = draftFor(provider);
  const input = h("input", {
    class: "ctx-input mono",
    type: "text",
    inputmode: "numeric",
    value: row.context ? String(Math.round(row.context / CONTEXT_UNIT)) : "",
    placeholder: "—",
    "aria-label": t("{0} 上下文（K）", row.model.id),
    title: t("模型上下文，单位 K；修改后保存"),
  });
  input.addEventListener("change", () => {
    const value = Number(input.value.trim());
    if (!input.value.trim()) draft.contexts[row.model.id] = null;
    else if (Number.isFinite(value) && value > 0) draft.contexts[row.model.id] = Math.round(value * CONTEXT_UNIT);
    else {
      toast("bad", t("上下文无效"), t("请输入以 K 为单位的正数。"));
      return;
    }
    render({ animate: false });
  });
  const revert = row.overridden
    ? h("button", {
        class: "ctx-revert",
        type: "button",
        title: t("还原为自动发现的上下文；保存后生效"),
        "aria-label": t("还原 {0} 的上下文", row.model.id),
        text: "\u21ba",
        onclick: () => {
          draft.contexts[row.model.id] = null;
          render({ animate: false });
        },
      })
    : null;
  return h("span", { class: "ctx" }, input, h("span", { class: "ctx-unit", text: "K" }), revert);
}

function modelsTab(provider) {
  const draft = draftFor(provider);
  const showRatio = provider.preset_id === "baidu-oneapi";
  const all = modelRows(provider);
  const rows = sortRows(all.filter(rowMatches));
  const changes = modelChanges(provider);
  const appliedCount = (provider.selected_models || []).length;

  const search = textInput("svc-query", svc.query, { type: "search", placeholder: t("搜索当前服务商的模型"), "aria-label": t("搜索当前服务商的模型") });
  search.addEventListener("input", () => {
    svc.query = search.value;
    const body = $(".svc-table tbody");
    if (!body) return;
    const keep = new Set(all.filter(rowMatches).map((row) => row.model.id));
    for (const tr of body.children) tr.hidden = !keep.has(tr.dataset.model);
  });
  const filterLabels = { all: t("全部"), selected: t("已加入"), new: t("新增"), attention: t("需处理") };
  const filter = popoverMenu(t("筛选"), [
    ["all", t("全部模型")],
    ["selected", t("已加入")],
    ["new", t("新增")],
    ["attention", t("需要处理")],
  ].map(([value, label]) => ({ label, checked: svc.filter === value, run: () => { svc.filter = value; render({ animate: false }); } })), "btn btn-ghost btn-sm");
  filter.querySelector("button").textContent = `${filterLabels[svc.filter]} \u25be`;
  const visibleIds = rows.map((row) => row.model.id);
  const more = popoverMenu(t("更多模型操作"), [
    { heading: t("测速内容") },
    { label: t("仅测试延迟（TTFT）"), checked: svc.benchMode === 1, run: () => { svc.benchMode = 1; render({ animate: false }); } },
    { label: t("测试延迟与吞吐"), checked: svc.benchMode === 100, run: () => { svc.benchMode = 100; render({ animate: false }); } },
    { heading: t("请求超时") },
    ...[15, 30, 60, 120].map((seconds) => ({ label: t("{0} 秒", seconds), checked: svc.benchTimeout === seconds, run: () => { svc.benchTimeout = seconds; render({ animate: false }); } })),
    "-",
    ...(provider.kind === "official" ? [] : [{ label: t("重新探测已加入模型的能力"), disabled: state.busy || changes > 0 || appliedCount === 0, run: () => runAction(null, "provider_probe", { id: provider.id }, { ok: t("能力探测完成，请查看能力列") }) }, "-"]),
    { label: t("全选当前结果"), run: () => { visibleIds.forEach((id) => draft.models.add(id)); render({ animate: false }); } },
    { label: t("取消选择当前结果"), run: () => { visibleIds.forEach((id) => draft.models.delete(id)); render({ animate: false }); } },
    ...(provider.preset_id === "remote-mixin" ? [] : [{ label: t("手动添加模型…"), run: () => { svc.manualOpen = true; render({ animate: false }); $("#svc-manual")?.focus(); } }]),
    "-",
  ], "btn btn-ghost btn-sm");
  more.querySelector("button").textContent = "\u22ef \u25be";

  const order = popoverMenu(t("模型排序"), [
    ...[["family", t("家族与版本")], ["manual", t("手动排序")]].map(([value, label]) => ({
      label, checked: draft.order === value, disabled: state.busy,
      run: () => { const ids = selectedModelIds(provider); draft.order = value; draft.models = new Set(ids); svc.sort = { key: "selected", reversed: false }; render({ animate: false }); },
    })),
  ], "btn btn-ghost btn-sm");
  // U+FE0E keeps the arrow a text glyph; Chrome on macOS otherwise draws the emoji.
  order.querySelector("button").textContent = "\u2195\uFE0E";
  const bench = actionButton(t("测试已加入的 {0} 个模型", appliedCount), "benchmark_start", () => ({ timeout_seconds: svc.benchTimeout, target_output_tokens: svc.benchMode, providers: [provider.id] }), { ok: t("测速已开始，结果会实时更新") }, "btn-sm");
  bench.disabled = state.busy || changes > 0 || appliedCount === 0 || !gatewayRunning() || provider.kind === "official";
  bench.title = changes > 0 ? t("先应用更改，再测试。测速不会自动保存选择。") : !gatewayRunning() ? t("网关未运行") : "";
  const save = h("button", { class: "btn btn-primary btn-sm", type: "button", "data-action": "", disabled: state.busy || changes === 0, text: changes ? t("保存模型选择（{0}）", changes) : t("保存模型选择") });
  save.addEventListener("click", () => saveModels(provider, save));

  const manual = svc.manualOpen && provider.preset_id !== "remote-mixin"
    ? (() => {
        const input = h("input", { class: "input mono", id: "svc-manual", placeholder: t("手动输入模型 ID（可不在 /v1/models 中）"), spellcheck: "false", autocomplete: "off" });
        const add = () => {
          const id = input.value.trim();
          if (!id || id.startsWith("-")) return;
          draft.manual.add(id);
          draft.models.add(id);
          render({ animate: false });
        };
        input.addEventListener("keydown", (event) => event.key === "Enter" && add());
        return h("div", { class: "svc-manual" }, input, h("button", { class: "btn btn-sm", type: "button", text: t("添加并选中"), onclick: add }), h("span", { class: "card-note", text: t("未声明的能力需手动探测，可能计费") }), h("button", { class: "btn btn-ghost btn-icon btn-sm", type: "button", "aria-label": t("收起手动添加"), text: "\u00d7", onclick: () => { svc.manualOpen = false; render({ animate: false }); } }));
      })()
    : null;

  const columns = [
    ["selected", t("是否加入"), t("勾选后的模型会通过本地网关提供给所有已接入的客户端。")],
    ["order", t("顺序")],
    ["model", t("模型")],
    ["ttft", t("首 Token"), t("首字延迟（TTFT）：从发起请求到收到首个流式 Token 的耗时。")],
    ["tps", t("生成速度"), t("持续输出生成速率，单位为每秒 Token 数（tok/s）。")],
    ["context", t("上下文"), t("该模型单次对话支持的最大上下文窗口（输入与输出 Token 总量）。")],
    ...(showRatio ? [["ratio", t("倍率")]] : []),
    ["caps", t("能力")],
  ];
  const head = h("tr", null, ...columns.map(([key, label, help]) => {
    if (key === "caps" || key === "order") return h("th", { scope: "col", text: label });
    const active = svc.sort.key === key;
    const sortButton = h("button", { class: `th-sort ${active ? "is-active" : ""}`.trim(), type: "button", text: `${label}${active ? (svc.sort.reversed ? " \u2191" : " \u2193") : ""}`, onclick: () => { svc.sort = { key, reversed: active ? !svc.sort.reversed : false }; render({ animate: false }); } });
    return h("th", { scope: "col", class: key === "model" ? null : "r", "aria-sort": active ? (svc.sort.reversed ? "descending" : "ascending") : "none" },
      help ? h("span", { class: "th-wrap" }, sortButton, helpTip(help)) : sortButton);
  }));
  const ordered = selectedModelIds(provider);
  let dragged = null;
  const body = h("tbody", null, ...rows.map((row) => {
    const check = h("input", { class: "check", type: "checkbox", checked: row.selected, "aria-label": t("将 {0} 加入网关目录", row.model.id) });
    check.addEventListener("change", () => {
      if (check.checked) draft.models.add(row.model.id);
      else draft.models.delete(row.model.id);
      render({ animate: false });
    });
    const tags = [];
    if (row.isNew) tags.push(h("span", { class: "badge badge-ok", text: t("新增") }));
    if (row.unavailable) tags.push(h("span", { class: "badge badge-bad", text: t("不可用") }));
    if (row.selected !== row.savedSelected) tags.push(h("span", { class: "badge", text: row.selected ? t("待加入") : t("待移除") }));
    const origin = row.model.origin;
    const price = origin?.price_usd_per_million;
    const rate = price?.base;
    const priceText = rate ? t("每百万 Token 输入 ${0} · 输出 ${1}", rate.input, rate.output)
      : origin?.route_kind ? t("按实际路由模型计价") : null;
    const details = [];
    if (rate && (rate.cache_read != null || rate.cache_write != null)) {
      details.push(t("缓存读取 ${0} · 写入 ${1}", rate.cache_read ?? rate.input, rate.cache_write ?? rate.input));
    }
    for (const [above, tier] of price?.tiers || []) {
      details.push(t("超过 {0} Token 后，输入 ${1} · 输出 ${2}", above, tier.input, tier.output));
    }
    const position = ordered.indexOf(row.model.id);
    const moves = row.selected ? popoverMenu(t("调整 {0} 的顺序", row.model.id), [
      { label: t("上移"), disabled: state.busy || position <= 0, run: () => moveModel(provider, row.model.id, position - 1) },
      { label: t("下移"), disabled: state.busy || position >= ordered.length - 1, run: () => moveModel(provider, row.model.id, position + 1) },
    ], "btn btn-ghost btn-icon btn-sm") : null;
    if (moves) moves.querySelector("button").textContent = "⋯";
    const controls = row.selected ? h("span", { class: "model-order-controls" },
      h("span", { class: "model-rank", text: position + 1 }),
      h("span", { class: "svc-grip", "aria-hidden": "true", draggable: !state.busy ? "true" : null,
        title: t("拖动排序；Alt + ↑/↓ 也可调整顺序") }), moves) : null;
    const tr = h("tr", { "data-model": row.model.id, class: row.selected ? "is-selected" : null, title: row.model.description || null },
      h("td", { class: "c-check" }, check),
      h("td", { class: "c-order" }, controls),
      h("td", { class: "c-model" },
        h("span", { text: row.model.display_name || row.model.id }), ...tags,
        row.savedSelected ? nativeSlot("model_row", provider.id, row.model.id) : null,
        row.model.display_name && row.model.display_name !== row.model.id ? h("span", { class: "model-id mono", text: row.model.id }) : null,
        priceText ? h("span", { class: "model-id", text: priceText, title: details.join("\n") || null }) : null),
      h("td", { class: "r mono", text: fixed(row.bench?.ttft_ms, 0, " ms").replace("\u2014", "-") }),
      h("td", { class: "r mono", text: fixed(row.bench?.tps, 1, " t/s").replace("\u2014", "-") }),
      h("td", { class: "r" }, contextCell(provider, row)),
      showRatio ? h("td", { class: "r mono", title: row.model.price_type || null, text: row.model.ratio || "-" }) : null,
      h("td", null, capabilityIcons(row.model)),
    );
    if (row.selected) {
      tr.addEventListener("keydown", (event) => {
        if (event.altKey && (event.key === "ArrowUp" || event.key === "ArrowDown")) {
          event.preventDefault();
          moveModel(provider, row.model.id, position + (event.key === "ArrowUp" ? -1 : 1));
        }
      });
      tr.addEventListener("dragstart", (event) => {
        if (event.target.closest("input, button")) { event.preventDefault(); return; }
        dragged = row.model.id;
        event.dataTransfer.effectAllowed = "move";
        event.dataTransfer.setData("text/plain", row.model.id);
        tr.classList.add("is-dragging");
      });
      tr.addEventListener("dragend", () => { dragged = null; tr.classList.remove("is-dragging"); });
      tr.addEventListener("dragover", (event) => {
        if (!dragged) return;
        event.preventDefault();
        tr.classList.add("is-drop-target");
      });
      tr.addEventListener("dragleave", () => tr.classList.remove("is-drop-target"));
      tr.addEventListener("drop", (event) => {
        event.preventDefault();
        tr.classList.remove("is-drop-target");
        if (dragged) moveModel(provider, dragged, position);
        dragged = null;
      });
    }
    return tr;
  }));
  return [
    h("div", { class: "svc-toolbar" }, h("div", { class: "toolbar-search" }, search), filter, order, more, h("div", { class: "card-actions svc-toolbar-end" }, bench, save)),
    manual,
    rows.length
      ? h("div", { class: "table-wrap svc-table-wrap" }, h("table", { class: "table svc-table" }, h("thead", null, head), body))
      : emptyState(all.length ? t("没有匹配的模型") : t("当前服务商没有模型"), all.length ? t("调整搜索或筛选条件。") : t("从更多操作中刷新模型列表，或手动添加模型。")),
  ];
}

async function saveModels(provider, button) {
  const draft = draftFor(provider);
  const params = { id: provider.id, models: selectedModelIds(provider), model_order: draft.order, model_contexts: {}, clear_model_contexts: [] };
  for (const [model, tokens] of Object.entries(draft.contexts)) {
    if (tokens === null) {
      if (provider.model_context_overrides?.[model] !== undefined) params.clear_model_contexts.push(model);
    } else params.model_contexts[model] = tokens;
  }
  if (!params.models.length) {
    toast("bad", t("至少选择一个模型"), t("客户端需要至少一个可路由模型。"));
    return;
  }
  const result = await runAction(button, "provider_select", params, { ok: t("模型选择已保存，模型目录已更新") });
  if (!result) return;
  delete svc.drafts[provider.id];
  render({ animate: false });
}
// Grouped form row: label on the left, control on the right.
function formRow(label, control, hint, help) {
  return h("div", { class: "frow" }, h("div", { class: "frow-label" }, h("span", { class: "frow-title" }, h("span", { text: label }), help ? helpTip(help) : null), hint ? h("span", { class: "frow-hint", text: hint }) : null), h("div", { class: "frow-control" }, control));
}

function formGroup(title, ...rows) {
  return h("section", { class: "fgroup" }, title ? h("h3", { class: "fgroup-title", text: title }) : null, h("div", { class: "fgroup-body" }, ...rows));
}

function inlineInput(name, value, props = {}) {
  return h("input", { class: "input input-inline", name, value: value || "", spellcheck: "false", autocomplete: "off", ...props });
}

function inlineSecret(name, configured) {
  return h("input", { class: "input input-inline mono", name, type: "password", autocomplete: "new-password", spellcheck: "false", placeholder: configured ? t("已配置；留空保留") : t("未配置") });
}

function clearButton(label, provider, options, okText) {
  return actionButton(label, "provider_update", { id: provider.id, options }, { ok: okText, confirm: [`${label}？`, t("保存的凭据会被删除，之后需要重新填写。"), label] }, "btn-sm");
}

function showBillingFields(definition) {
  return definition.quota_credentials_required || definition.id === "opencode-go";
}

// The CLI result confirms the write before its follow-up snapshot arrives.
function goConnectionReceipt(button, { id, options }) {
  const form = button?.closest("form[data-go-connection]");
  if (!form || form.dataset.goConnection !== id) return null;
  const revision = Number(form.dataset.revision || 0);
  const submitted = button.type === "submit";
  return () => {
    const row = state.snapshot?.providers?.find((p) => p.id === id && p.preset_id === "opencode-go");
    if (!row) return;
    // Only public snapshot fields are projected; typed secrets stay in their inputs.
    if (Object.hasOwn(options, "display_name")) row.display_name = options.display_name;
    if (Object.hasOwn(options, "quota_workspace_id")) row.quota_workspace_id = options.quota_workspace_id;
    if (options.clear_quota_workspace_id) row.quota_workspace_id = null;
    if (options.quota_auth_cookie || options.clear_quota_auth_cookie) row.quota_auth_cookie_configured = !options.clear_quota_auth_cookie;
    if (options.key || options.clear_key) row.api_key_configured = !options.clear_key;
    if (!form.isConnected) return;
    for (const field of form.elements) {
      if (!field.name || Number(field.dataset.edited || 0) > revision) continue;
      const cleared = options[`clear_${field.name}`];
      if (!submitted && !cleared) continue;
      if (cleared || field.type === "password") field.value = "";
      delete field.dataset.edited;
    }
    if (!form.querySelector("[data-edited]")) render({ animate: false });
  };
}

function hasGoConnectionDraft(snapshot) {
  if (state.page !== "providers") return false;
  const form = $("#view form[data-go-connection]");
  return Boolean(form?.querySelector("[data-edited]") &&
    snapshot.providers?.some((p) => p.id === form.dataset.goConnection && p.preset_id === "opencode-go"));
}

function connectionTab(provider) {
  if (provider.kind === "official") {
    const form = h("form", { class: "svc-form", autocomplete: "off" }, formGroup(t("连接配置"),
      formRow(t("服务商名称"), inlineInput("display_name", provider.display_name, { required: true })),
      formRow(t("重新授权"), actionButton(t("重新授权"), "provider_reauthorize", { id: provider.id }, { ok: t("授权已更新") }, "btn-sm")),
    ), h("div", { class: "form-actions svc-form-actions" }, submitButton(t("应用更改"))));
    form.addEventListener("submit", (event) => {
      event.preventDefault();
      const { display_name } = formValues(form);
      if (display_name === provider.display_name) return;
      runAction(event.submitter, "provider_update", { id: provider.id, options: { display_name } }, { ok: t("连接设置已应用") });
    });
    return form;
  }
  const preset = provider.preset_id || "custom";
  const definition = providerDefinition(preset);
  const aws = definition.auth_mode === "aws_sigv4";
  const form = h("form", { class: "svc-form", autocomplete: "off" });
  if (preset === "opencode-go") {
    form.dataset.goConnection = provider.id;
    form.addEventListener("input", ({ target }) => {
      if (target.name) target.dataset.edited = form.dataset.revision = String(Number(form.dataset.revision || 0) + 1);
    });
  }
  const connection = [
    formRow(t("服务商名称"), inlineInput("display_name", provider.display_name, { required: true })),
    formRow(t("服务商 ID"), h("span", { class: "mono muted", text: provider.id })),
  ];
  if (provider.kind === "configured" && definition.browser_oauth && (preset === "openai" || !provider.api_key_configured)) {
    connection.push(formRow(t("重新授权"), actionButton(t("重新授权"), "provider_reauthorize", { id: provider.id }, { ok: t("授权已更新") }, "btn-sm")));
  }
  if (definition.custom_endpoint) {
    connection.push(
      formRow(t("API 地址"), inlineInput("base_url", provider.base_url, { placeholder: "https://api.example.com/v1", inputmode: "url" }), t("填写到版本前缀，例如 /v1")),
      formRow(t("API 端点"), selectControl("protocol", providerProtocols().map(([id, label]) => [id, label]), provider.protocol || providerCatalog().default_protocol), null, t("与上游服务商通信的接口协议格式（OpenAI Responses、Chat Completions 或 Anthropic Messages）。")),
      formRow(t("官网地址"), inlineInput("website_url", provider.website_url, { inputmode: "url" })),
    );
  }
  if (aws) {
    connection.push(
      formRow("AWS Region", inlineInput("aws_region", provider.aws_region, { placeholder: providerCatalog().default_aws_region })),
      formRow("Access Key ID", inlineSecret("aws_access_key_id", provider.aws_sigv4_configured)),
      formRow("Secret Access Key", inlineSecret("aws_secret_access_key", provider.aws_sigv4_configured)),
      formRow("Session Token", h("div", { class: "card-actions" }, inlineSecret("aws_session_token", provider.aws_session_token_configured), provider.aws_session_token_configured ? clearButton(t("清除 Session Token"), provider, { clear_aws_session_token: true }, t("Session Token 已清除")) : null)),
    );
    if (provider.aws_sigv4_configured) connection.push(formRow(t("已保存的 AWS 凭据"), clearButton(t("清除 AWS 凭据"), provider, { clear_aws_credentials: true }, t("AWS 凭据已清除"))));
  } else if (preset === "remote-mixin") {
    connection.push(formRow(t("远程网关"), h("span", { class: "mono muted", text: provider.base_url })));
  } else if (definition.auth_mode !== "local_oauth" || preset === "agy") {
    const keyLabel = preset === "claude-code" ? t("Claude Code 设置令牌（可选）") : t("API 密钥");
    connection.push(formRow(keyLabel, h("div", { class: "card-actions" }, inlineSecret("key", provider.api_key_configured), provider.api_key_configured ? clearButton(t("清除密钥"), provider, { clear_key: true }, t("密钥已清除")) : null)));
  }
  const groups = [formGroup(t("连接配置"), ...connection)];
  if (definition.quota_username_required) groups.push(formGroup(t("百度额度"), formRow(t("额度用户名"), inlineInput("quota_username", provider.quota_username, { placeholder: t("Baidu OneAPI 额度接口必填") }))));
  if (showBillingFields(definition)) {
    groups.push(formGroup("OpenCode Go",
      formRow(t("工作区 ID"), inlineInput("quota_workspace_id", provider.quota_workspace_id, { placeholder: t("例如：wrk_abc123") }), provider.quota_workspace_id ? t("清空工作区 ID 会同时移除 Cookie。") : t("如需网页账单，请同时填写工作区 ID 和 Cookie。")),
      formRow("Auth Cookie", h("div", { class: "card-actions" }, inlineSecret("quota_auth_cookie", provider.quota_auth_cookie_configured), provider.quota_auth_cookie_configured ? clearButton(t("清除额度凭据"), provider, { clear_quota_workspace_id: true, clear_quota_auth_cookie: true }, t("额度凭据已清除")) : null)),
    ));
  }
  const advanced = [];
  if (definition.quota_username_required) {
    advanced.push(
      formRow(t("认证桥接"), selectControl("baidu_auth_bridge", [["disabled", t("关闭（默认）")], ["ducx_loopback", t("DUCX 核心（loopback）")]], provider.baidu_auth_bridge || "disabled"), null, t("面向内网企业级端点的可选本地回环认证桥接。")),
      formRow(t("上报 AI 代码使用数据"), h("input", { class: "switch", type: "checkbox", role: "switch", name: "baidu_code_report", checked: Boolean(provider.baidu_code_report), "aria-label": t("上报 AI 代码使用数据") })),
    );
  }
  if (advanced.length) groups.push(formGroup(t("高级选项"), ...advanced));

  const apply = submitButton(t("应用更改"));
  const reset = h("button", { class: "btn btn-ghost", type: "button", text: t("放弃更改"), onclick: () => render({ animate: false }) });
  append(form, [groups, h("div", { class: "form-actions svc-form-actions" }, reset, apply)]);
  form.addEventListener("submit", (event) => {
    event.preventDefault();
    const current = preset === "opencode-go"
      ? state.snapshot?.providers?.find((p) => p.id === provider.id && p.preset_id === preset)
      : provider;
    if (!current) return;
    const values = formValues(form);
    if (preset === "opencode-go") {
      // A background read can change untouched fields underneath a retained draft.
      for (const name of ["display_name", "quota_workspace_id"]) {
        if (!form.elements[name].dataset.edited) values[name] = current[name] || "";
      }
    }
    const options = connectionChanges(current, values);
    if (options === null) return;
    if (!Object.keys(options).length) {
      toast("ok", t("没有需要应用的更改"));
      return;
    }
    runAction(event.submitter, "provider_update", { id: provider.id, options }, { ok: t("连接设置已应用") });
  });
  return form;
}

// Only changed fields are sent; secrets are sent when typed.
function connectionChanges(provider, values) {
  const options = {};
  const text = (name, original) => {
    if (values[name] === undefined || values[name] === (original || "")) return;
    options[name] = values[name];
  };
  text("display_name", provider.display_name);
  if ((provider.preset_id || "custom") === "custom") {
    if (!values.display_name || !values.base_url) {
      toast("bad", t("缺少站点信息"), t("服务商名称和 API 地址不能为空。"));
      return null;
    }
    text("base_url", provider.base_url);
    text("website_url", provider.website_url);
    if (values.protocol && values.protocol !== provider.protocol) {
      options.protocol = values.protocol;
      options.api_path = providerProtocols().find(([id]) => id === values.protocol)?.[2];
    }
  }
  for (const name of ["key", "aws_access_key_id", "aws_secret_access_key", "aws_session_token", "quota_auth_cookie"]) if (values[name]) options[name] = values[name];
  text("aws_region", provider.aws_region);
  if (provider.preset_id === "baidu-oneapi") {
    if (!values.quota_username) {
      toast("bad", t("缺少额度用户名"), t("Baidu OneAPI 查询额度必须填写用户名。"));
      return null;
    }
    text("quota_username", provider.quota_username);
    if (values.baidu_auth_bridge !== (provider.baidu_auth_bridge || "disabled")) options.baidu_auth_bridge = values.baidu_auth_bridge;
    if (values.baidu_code_report !== Boolean(provider.baidu_code_report)) options.baidu_code_report = values.baidu_code_report;
  }
  if (provider.quota_workspace_id && values.quota_workspace_id === "") {
    delete options.quota_auth_cookie;
    options.clear_quota_workspace_id = true;
    options.clear_quota_auth_cookie = true;
  } else {
    text("quota_workspace_id", provider.quota_workspace_id);
  }
  return options;
}

function openAddProvider() {
  const catalog = providerCatalog();
  const preset = selectControl("preset", catalog.presets.filter(entry => !entry.existing_only).map((entry) => [entry.id, entry.display_name]), catalog.default_preset);
  const deviceCodeSwitch = h("input", { class: "switch", type: "checkbox", role: "switch", name: "device_code", "aria-label": t("使用 Device Code 登录") });
  const rows = {
    display: formRow(t("服务商名称"), inlineInput("display_name", "", { pattern: ".*\\S.*" })),
    key: formRow(t("API 密钥"), inlineSecret("key", false)),
    remote: formRow(t("Mixin 配对短链"), inlineSecret("remote_link", false)),
    base: formRow(t("API 地址"), inlineInput("base_url", "", { placeholder: "https://api.example.com/v1", inputmode: "url" })),
    protocol: formRow(t("API 端点"), selectControl("protocol", providerProtocols().map(([id, label]) => [id, label]), catalog.default_protocol), null, t("与上游服务商通信的接口协议格式（OpenAI Responses、Chat Completions 或 Anthropic Messages）。")),
    website: formRow(t("官网地址"), inlineInput("website_url", "", { inputmode: "url" })),
    quota: formRow(t("额度用户名"), inlineInput("quota_username", "", { placeholder: t("Baidu OneAPI 额度接口必填") })),
    workspace: formRow(t("工作区 ID"), inlineInput("quota_workspace_id", "", { placeholder: t("例如：wrk_abc123") }), t("如需网页账单，请同时填写工作区 ID 和 Cookie。")),
    cookie: formRow("Auth Cookie", inlineSecret("quota_auth_cookie", false)),
    region: formRow("AWS Region", inlineInput("aws_region", catalog.default_aws_region)),
    awsId: formRow("Access Key ID", inlineSecret("aws_access_key_id", false)),
    awsSecret: formRow("Secret Access Key", inlineSecret("aws_secret_access_key", false)),
    awsToken: formRow("Session Token", inlineSecret("aws_session_token", false)),
    deviceCode: formRow(t("使用 Device Code 登录"), deviceCodeSwitch, null, t("使用一次性验证码完成授权，无需本地回调端口，适合无头服务器或 SSH 远端环境。")),
    timeout: formRow(t("OAuth 授权超时（秒）"), inlineInput("oauth_timeout_seconds", catalog.oauth_timeout_seconds ?? "", { inputmode: "numeric" })),
  };
  let pending = false;
  let confirming = false;
  const hint = h("p", { class: "muted", hidden: true, text: t("点击新增后将在浏览器授权。关闭网页不会回传取消，可在此取消等待；超过时限会自动结束。") });
  const sync = () => {
    const definition = providerDefinition(preset.querySelector("select").value);
    const show = new Set(["display"]);
    if (definition.id === "remote-mixin") show.add("remote");
    else if (definition.auth_mode === "aws_sigv4") {
      for (const name of ["region", "awsId", "awsSecret", "awsToken"]) show.add(name);
    } else if (definition.auth_mode === "local_oauth") show.add("timeout");
    else show.add("key");
    if (definition.browser_oauth) show.add("timeout");
    if (definition.id === "openai") show.add("deviceCode");
    if (definition.custom_endpoint) for (const name of ["base", "protocol", "website"]) show.add(name);
    if (definition.quota_username_required) show.add("quota");
    if (showBillingFields(definition)) for (const name of ["workspace", "cookie"]) show.add(name);
    const keyTitle = rows.key.querySelector(".frow-title > span");
    if (keyTitle) keyTitle.textContent = definition.id === "claude-code" ? t("Claude Code 设置令牌（可选）") : t("API 密钥");
    const go = definition.id === "opencode-go";
    rows.display.querySelector("input").placeholder = go ? definition.display_name : "";
    const remote = definition.id === "remote-mixin";
    const required = new Set(go ? [] : [remote ? "remote" : "display"]);
    if (definition.api_key_required && !remote) required.add("key");
    if (definition.custom_endpoint) required.add("base");
    if (definition.auth_mode === "aws_sigv4") for (const name of ["awsId", "awsSecret", "region"]) required.add(name);
    if (definition.quota_username_required) required.add("quota");
    if (definition.quota_credentials_required) for (const name of ["workspace", "cookie"]) required.add(name);
    for (const [name, row] of Object.entries(rows)) {
      row.hidden = !show.has(name);
      row.querySelector("input, select").required = required.has(name);
    }
    const interactiveOauth = definition.auth_mode === "local_oauth" || definition.browser_oauth;
    hint.hidden = !interactiveOauth && !remote;
    if (remote) {
      hint.textContent = t("粘贴个人网关生成的配对短链，名称留空时使用主机名。连接后自动同步模型和额度。");
    } else if (definition.id === "copilot" || (definition.id === "openai" && deviceCodeSwitch.checked)) {
      hint.textContent = t("验证链接与一次性授权码会显示在执行输出中，在任意浏览器完成确认即可。");
    } else if (definition.id === "claude-code") {
      hint.textContent = t("留空设置令牌将自动通过浏览器运行 claude auth login --claudeai 登录，也可直接粘贴 sk-ant-oat... 令牌。");
    } else {
      hint.textContent = t("点击新增后将在浏览器授权。关闭网页不会回传取消，可在此取消等待；超过时限会自动结束。");
    }
  };
  preset.querySelector("select").addEventListener("change", sync);
  deviceCodeSwitch.addEventListener("change", sync);
  sync();
  const form = h("form", { class: "svc-form", autocomplete: "off" }, formGroup(null, formRow(t("预设"), preset), hint, ...Object.values(rows)), h("div", { class: "form-actions" }, h("button", { class: "btn btn-ghost", type: "button", text: t("取消"), onclick: closeSheet }), submitButton(t("新增服务商"))));
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    if (pending || confirming) return;
    const values = formValues(form);
    const options = {};
    for (const [name, value] of Object.entries(values)) {
      if (name === "preset" || !value || form.elements[name].closest(".frow")?.hidden) continue;
      options[name] = value;
    }
    if (values.preset === "claude-code" && options.key) delete options.oauth_timeout_seconds;
    if (values.preset === "remote-mixin") {
      options.key = options.remote_link;
      delete options.remote_link;
      if (options.key?.startsWith(COMMUNITY_LINK_SCHEME)) {
        const session = panelSession;
        confirming = true;
        const proceed = await confirmAction(
          t("公益加密中转"),
          communityRelayWarning(),
          t("继续配对"),
          false,
        );
        confirming = false;
        if (!proceed || session !== panelSession || !form.closest("#sheet[open]")) return;
      }
    }
    if (options.protocol) options.api_path = providerProtocols().find(([id]) => id === options.protocol)?.[2];
    pending = true;
    const result = await runAction(event.submitter, "provider_add", { preset: values.preset, options }, { ok: t("服务商已添加，模型列表已刷新") });
    pending = false;
    if (!result) return;
    closeSheet();
    const addedId = /^provider added: ([a-z0-9._-]+)$/m.exec(result.stdout || "")?.[1];
    if (addedId) {
      svc.selected = addedId;
      if (state.snapshot.providers?.some((provider) => provider.id === addedId)) {
        render({ animate: false });
      }
    }
  });
  openSheet(t("新增服务商"), form);
  $("#sheet").addEventListener("close", () => {
    rows.remote.querySelector("input").value = "";
    if (pending) api("/api/actions/cancel", { method: "POST" }).catch(error => toast("bad", t("取消失败"), error.message, error));
  }, { once: true });
}

RENDERERS.providers = () => {
  const providers = state.snapshot.providers || [];
  if (!providers.length) return card(null, null, emptyState(t("还没有服务商"), t("通过新增服务商选择 OAuth 登录或兼容 API 预设。"), h("button", { class: "btn btn-primary", type: "button", text: t("新增服务商"), onclick: openAddProvider })));
  const selected = providers.find((provider) => provider.id === svc.selected) || providers[0];
  svc.selected = selected.id;
  if (!selected.native_plugin_id && svc.tab === "plugin") svc.tab = "models";
  const issue = (selected.readiness_issues || []).map((id) => ISSUE_LABELS[id] || id);
  const body = svc.tab === "connection"
    ? connectionTab(selected)
    : svc.tab === "plugin" && selected.native_plugin_id
      ? pluginProviderTab(selected)
      : modelsTab(selected);
  return h(
    "div",
    { class: "svc" },
    serviceList(providers, selected),
    h(
      "section",
      { class: "svc-detail", "aria-label": providerName(selected) },
      serviceHeader(selected),
      issue.length || selected.last_model_refresh_error
        ? h("div", { class: "svc-issues" }, ...issue.map((text) => h("span", { class: "badge badge-bad", text })), selected.last_model_refresh_error ? h("span", { class: "issue issue-clamp", title: selected.last_model_refresh_error, text: selected.last_model_refresh_error }) : null)
        : null,
      h("div", { class: "svc-body" }, body,
        ...pluginRowActionButtons("provider", selected.id, providerName(selected)),
        pluginPanelSlot("provider", selected)),
    ),
  );
};

// ---------- Speed ----------

RENDERERS.speed = () => {
  if (!gatewayRunning()) return card(null, null, emptyState(t("网关未运行"), t("测速通过运行中的网关发起请求。"), actionButton(t("启动网关"), "service_start", null, { ok: t("网关已启动") }, "btn-primary")));
  const snapshot = state.snapshot.benchmark;
  const providers = configuredProviders().filter((provider) => provider.enabled);
  const form = h(
    "form",
    { class: "form" },
    field("Provider", h("div", { class: "chips" }, ...providers.map((provider) => h("label", { class: "chip" }, h("input", { type: "checkbox", name: "providers", value: provider.id, "data-list": "1" }), providerName(provider)))), t("不选则测试全部已启用 Provider")),
    h("div", { class: "form-row" }, field(t("单模型超时（秒）"), textInput("timeout_seconds", "60", { type: "number", min: "1", max: "3600", inputmode: "numeric" }))),
    h("div", { class: "form-actions" }, submitButton(snapshot?.status === "running" ? t("测速进行中") : t("开始测速"))),
  );
  form.addEventListener("submit", (event) => {
    event.preventDefault();
    const values = formValues(form);
    const timeout = Number(values.timeout_seconds);
    if (!Number.isInteger(timeout) || timeout < 1 || timeout > 3600) {
      toast("bad", t("超时无效"), t("请输入 1 到 3600 之间的整数秒数。"));
      return;
    }
    runAction(event.submitter, "benchmark_start", { timeout_seconds: timeout, providers: values.providers || [] }, { ok: t("测速已开始") });
  });
  return [card(t("发起测速"), null, form), benchmarkResults(snapshot)];
};

function benchmarkResults(snapshot) {
  if (!snapshot) return card(t("结果"), null, emptyState(t("尚无测速记录"), t("开始一次测速后，结果会在这里实时更新。")));
  const results = (snapshot.results || []).toSorted((a, b) => (b.tps || 0) - (a.tps || 0));
  const best = Math.max(1, ...results.map((result) => result.tps || 0));
  const done = results.length;
  const total = snapshot.total_models || done || 1;
  const progress = h("div", { class: "progress", role: "progressbar", "aria-valuemin": "0", "aria-valuemax": String(total), "aria-valuenow": String(done) }, h("div", { class: "progress-bar", style: { transform: `scaleX(${Math.min(1, done / total)})` } }));
  const note = snapshot.status === "running" ? t("进行中 · {0}/{1}{2}", done, total, snapshot.current_model ? ` · ${snapshot.current_model}` : "") : `${str(snapshot.status)} · ${done}/${total}${snapshot.estimated_cost ? t(" · 预估花费 {0} {1}", snapshot.estimated_cost.toFixed(4), snapshot.cost_currency || "") : ""}`;
  const table = h(
    "div",
    { class: "table-wrap" },
    h(
      "table",
      { class: "table" },
      h("thead", null, h("tr", null, ...[t("模型"), t("首字延迟"), t("输出速度"), "", t("状态")].map((text, index) => h("th", { class: index && index < 3 ? "r" : null, scope: "col", text })))),
      h(
        "tbody",
        null,
        ...results.map((result, index) =>
          h(
            "tr",
            null,
            h("td", null, h("div", { text: result.model }), h("div", { class: "row-sub", text: result.provider_name || result.provider_id })),
            h("td", { class: "r", text: fixed(result.ttft_ms, 0, " ms") }),
            h("td", { class: "r", text: fixed(result.tps, 1, " t/s") }),
            h("td", { style: { width: "28%" } }, result.tps ? h("div", { class: `bar ${index === 0 ? "is-best" : ""}`, style: { width: `${Math.max(2, (result.tps / best) * 100)}%` } }) : null),
            h("td", null, result.error ? h("span", { class: "badge badge-bad", title: result.error, text: t("失败") }) : h("span", { class: "badge badge-ok", text: t("完成") })),
          ),
        ),
      ),
    ),
  );
  return card(t("结果"), note, h("div", null, h("div", { style: { padding: "12px 16px" } }, progress), results.length ? table : null, snapshot.error ? h("p", { class: "issue", style: { padding: "12px 16px" }, text: snapshot.error }) : null), null, "card-flush");
}

// ---------- Model routing ----------
// Fusion, schedule and failover routes, each edited inside its own diagram.
// The page keeps one draft; saving runs `route set` then `config apply`.

const ROUTE_PREFIX = "auto/";
const MAX_CRITICS = 8;
const MAX_FALLBACKS = 4;
const MAX_SLOTS = 24;
const ROUTE_KINDS = {
  fusion: { title: t("融合"), description: t("按每轮任务难度与报错信号自适应调度（仅 Flash 模型 / 串联回答 / 专家复审），支持 Flash / Plus / Max 三档与健康感知降级。") },
  schedule: { title: t("定时"), description: t("按本机当前时间选择模型。开始时间包含、结束时间不包含；结束早于开始表示跨午夜，时段不能重叠。") },
  failover: { title: t("故障转移"), description: t("原模型在输出内容前报任何错误，或 30 秒内没有输出时，按顺序改用备用模型；最后一个模型不设超时，它的错误会直接返回。") },
};
const FUSION_EFFORTS = [
  { id: "standard", label: t("Flash"), maxCritics: 0, tags: [t("单模型"), t("免复审")], hint: t("每轮只用一个模型。日常任务优先用 Flash，难题可直接选主力模型。") },
  { id: "high", label: t("Plus"), recommended: true, cascadeScore: 3, maxCritics: 2, tags: [t("串联 ≥3/5"), t("专家复审 ≤2 位")], hint: t("常规开发与调试：日常仅 Flash 模型，可验证任务走串联回答，复杂攻坚开启专家复审。") },
  { id: "max", label: t("Max"), cascadeScore: 3, maxCritics: 3, tags: [t("串联 ≥3/5"), t("专家复审 ≤3 · 深度推理")], hint: t("长链路重构与高难任务：开放至多 3 位跨厂商专家复审与深度推理，简单轮次仍走 Flash 模型。") },
];
const FUSION_PREVIEWS = [
  { id: "single", label: t("单模型") },
  { id: "cascade", label: t("串联回答") },
  { id: "critique", label: t("专家复审") },
];
const fusionEffortMeta = (effort) => FUSION_EFFORTS.find((item) => item.id === effort) || FUSION_EFFORTS[1];
const fusionPreviewForEffort = (effortId) => (effortId === "standard" ? "single" : effortId === "max" ? "critique" : "cascade");
const routing = { data: null, loading: false, error: null, selected: null, draft: null, fusionPreview: "single", failoverSim: false };
let routingRequest = 0;

function resetRouteCatalog() {
  ++routingRequest;
  routing.data = null;
  routing.loading = false;
  routing.error = null;
}

function savedRouteDraft(route) {
  return { kind: route.kind, route: structuredClone(route), oldModel: route.model, dirty: false };
}

async function loadRoutes() {
  const request = ++routingRequest;
  const draft = routing.draft;
  routing.loading = true;
  routing.error = null;
  try {
    const data = await api("/api/routes");
    if (request !== routingRequest) return;
    routing.data = data;
    // A read can refresh the catalog for everyone, but only replace the
    // untouched editor that was open when it started.
    if (draft && routing.draft === draft && !draft.dirty) {
      const saved = (data.routes || []).find((row) => row.model === draft.oldModel);
      const picker = state.page === "routing" && $("#sheet[open] .picker");
      if (picker && !saved) closeSheet();
      // A picker is an edit in progress, even before its Done button is used.
      if (!picker || !saved) routing.draft = saved ? savedRouteDraft(saved) : null;
    }
  } catch (error) {
    if (request === routingRequest) routing.error = error;
  } finally {
    if (request === routingRequest) {
      routing.loading = false;
      if (state.page === "routing") render({ animate: false });
    }
  }
}

function routeModelOptions() {
  const seen = new Set();
  return (routing.data?.models || []).filter((model) => !model.id.startsWith(ROUTE_PREFIX) && !seen.has(model.id) && seen.add(model.id));
}

const routeModel = (id) => routeModelOptions().find((model) => model.id === id);
const routeModelName = (id) => routeModel(id)?.display_name || id;
const routeModelProvider = (id) => routeModel(id)?.provider_id || "";
const minuteNow = () => new Date().getHours() * 60 + new Date().getMinutes();
const covers = (start, end, minute) => (start < end ? minute >= start && minute < end : minute >= start || minute < end);

function activeScheduleModel(route) {
  const minute = minuteNow();
  return (route.time_routes || []).find((slot) => covers(slot.start_minute, slot.end_minute, minute))?.model || route.final_model;
}

const routeCritics = (route) => route.critic_models || route.panel_models || [];
const routeCriticTools = (route) => route.critic_tools || route.panel_tools;

function routeSummary(route) {
  if (route.kind === "fusion") {
    const effort = fusionEffortMeta(route.effort).label;
    const fast = route.fast_model ? routeModelName(route.fast_model) : t("自动");
    return t("{0} · Flash {1} / 主力 {2} · 裁判 {3} · {4} 位复审", effort, fast, routeModelName(route.final_model), routeModelName(route.judge_model), routeCritics(route).length);
  }
  if (route.kind === "schedule") return t("当前 {0} · {1} 个时段", routeModelName(activeScheduleModel(route)), (route.time_routes || []).length);
  return [route.source, ...(route.fallbacks || [])].map(routeModelName).join(" → ");
}

const routeTitle = (route) => (route.kind === "failover" && !route.id ? routeModelName(route.source) : route.model);

function routeCaption(route) {
  const kind = ROUTE_KINDS[route.kind].title;
  if (route.enabled === false) return t("{0} · 已停用", kind);
  if (route.kind === "fusion") {
    const models = new Set([...routeCritics(route), route.fast_model, route.judge_model, route.final_model].filter(Boolean));
    return t("{0} · {1} · {2} 个模型", kind, fusionEffortMeta(route.effort).label, models.size);
  }
  if (route.kind === "schedule") return t("{0} · 现在 {1}", kind, routeModelName(activeScheduleModel(route)));
  return t("{0} · {1} 个备用", kind, (route.fallbacks || []).length);
}

function providerById(id) {
  return (state.snapshot?.providers || []).find((provider) => provider.id === id);
}

function providerLogo(id, size) {
  const provider = providerById(id);
  return provider ? providerIcon(provider, size) : h("span", { class: "svc-icon svc-icon-fallback", "aria-hidden": "true", text: "?" });
}

// One line glyph per route kind; the models live in the diagram.
const routeGlyph = (kind, large = false) => h("span", { class: `route-glyph route-glyph-${kind}${large ? " is-large" : ""}`, "aria-hidden": "true" });

// Built-in route groups: an adaptive fusion route, a never-stuck chain across
// providers, and one failover per model served by several providers.
function routeSuggestions(ids, routes) {
  if (ids.length < 2) return [];
  const critics = ids.slice(0, 3);
  const drafts = [{ kind: "fusion", id: "fusion", effort: "high", fast_model: critics[0], critic_models: critics, judge_model: critics[0], final_model: critics[1] || critics[0] }];
  const firsts = [];
  const seenProviders = new Set();
  for (const id of ids) if (!seenProviders.has(routeModelProvider(id))) { seenProviders.add(routeModelProvider(id)); firsts.push(id); }
  if (firsts.length > 1) drafts.push({ kind: "failover", id: "never-stuck", source: firsts[0], fallbacks: firsts.slice(1, 1 + MAX_FALLBACKS) });
  const byName = new Map();
  for (const id of ids) {
    const key = routeModelName(id).toLowerCase();
    if (!byName.has(key)) byName.set(key, []);
    byName.get(key).push(id);
  }
  for (const [key, same] of [...byName.entries()].sort(([a], [b]) => (a < b ? -1 : 1))) {
    if (new Set(same.map(routeModelProvider)).size < 2) continue;
    drafts.push({ kind: "failover", id: key.replace(/[/ ]/g, "-"), source: same[0], fallbacks: same.slice(1, 1 + MAX_FALLBACKS) });
  }
  const taken = new Set(routes.map((route) => route.model));
  return drafts.filter((draft) => !taken.has(ROUTE_PREFIX + draft.id));
}

function uniqueRouteName(stem, models) {
  for (let index = 1; ; index += 1) {
    const name = index === 1 ? stem : `${stem}-${index}`;
    if (!models.includes(ROUTE_PREFIX + name)) return name;
  }
}

// A draft is a working copy of the route plus the entry model it replaces.
function newDraft(kind, template, ids, models) {
  const route = template ? structuredClone(template) : { kind };
  if (kind === "fusion") {
    route.effort ||= "high";
    route.critic_models ||= route.panel_models || ids.slice(0, 3);
    delete route.panel_models;
    route.judge_model ||= ids[0];
    route.final_model ||= ids[1] || ids[0];
    if (route.fast_model === undefined && ids[0] && ids[0] !== route.final_model) route.fast_model = ids[0];
    route.id = models.includes(ROUTE_PREFIX + (route.id || "fusion")) ? uniqueRouteName(route.id || "fusion", models) : route.id || "fusion";
  } else if (kind === "schedule") {
    route.final_model ||= ids[0];
    route.time_routes ||= [{ start_minute: 540, end_minute: 1080, model: ids[1] || ids[0] }];
    route.id = uniqueRouteName(route.id || "schedule", models);
  } else {
    route.source ||= ids.find((id) => !models.includes(id));
    if (!route.source) throw new Error(t("所有模型都已配置故障转移。"));
    route.fallbacks ||= [ids.find((id) => id !== route.source) || ids[0]];
    if (route.id && models.includes(ROUTE_PREFIX + route.id)) route.id = uniqueRouteName(route.id, models);
  }
  return { kind, route, oldModel: null, dirty: true };
}

async function confirmDiscard() {
  return !routing.draft?.dirty || confirmAction(t("放弃未保存的修改？"), t("当前路由的修改尚未保存。"), t("放弃"));
}

async function openRoute(model) {
  if (routing.selected === model && routing.draft && !routing.draft.dirty) return;
  if (!(await confirmDiscard())) return;
  const route = (routing.data?.routes || []).find((row) => row.model === model);
  if (!route) return;
  routing.selected = model;
  routing.draft = savedRouteDraft(route);
  routing.fusionPreview = "single";
  render({ animate: false });
}

async function startDraft(kind, template) {
  if (!(await confirmDiscard())) return;
  const ids = routeModelOptions().map((model) => model.id);
  const models = (routing.data?.routes || []).map((route) => route.model);
  try {
    routing.draft = newDraft(kind, template, ids, models);
    routing.selected = null;
    routing.fusionPreview = "single";
    render({ animate: false });
  } catch (error) {
    toast("bad", t("新建路由失败"), error.message, error);
  }
}

function changeDraft(mutate) {
  mutate(routing.draft.route);
  routing.draft.dirty = true;
  render({ animate: false });
}

// One model picker for every node: grouped by provider, searchable;
// `multiple` keeps the sheet open and uses checkboxes.
function pickModels(title, current, multiple, onDone) {
  const draft = routing.draft;
  const accept = (ids) => {
    if (!draft || routing.draft !== draft) return;
    closeSheet();
    onDone(ids);
  };
  const options = routeModelOptions();
  const picked = new Set(current);
  const search = h("input", { class: "input", type: "search", placeholder: t("搜索模型"), "aria-label": t("搜索模型"), spellcheck: "false", autocomplete: "off" });
  const list = h("div", { class: "picker-list", role: multiple ? "group" : "listbox", "aria-label": title });
  const count = h("span", { class: "field-hint" });
  const done = h("button", { class: "btn btn-primary", type: "button", text: t("完成"), onclick: () => accept([...picked]) });
  const draw = () => {
    const query = search.value.trim().toLowerCase();
    const groups = new Map();
    for (const model of options) {
      if (query && !`${model.display_name || ""} ${model.id} ${providerName(model.provider_id)}`.toLowerCase().includes(query)) continue;
      if (!groups.has(model.provider_id)) groups.set(model.provider_id, []);
      groups.get(model.provider_id).push(model);
    }
    list.replaceChildren(...[...groups].map(([provider, models]) => h("div", { class: "picker-group" },
      h("div", { class: "picker-head" }, providerLogo(provider, 16), h("span", { text: providerName(provider) || t("其他") })),
      models.map((model) => multiple
        ? h("label", { class: "picker-item" },
          h("input", {
            class: "check", type: "checkbox", checked: picked.has(model.id), disabled: !picked.has(model.id) && picked.size >= MAX_CRITICS,
            onchange: (event) => { event.target.checked ? picked.add(model.id) : picked.delete(model.id); draw(); },
          }),
          h("span", { class: "picker-name", text: model.display_name || model.id }), h("span", { class: "row-sub", text: model.id }))
        : h("button", {
          class: `picker-item ${picked.has(model.id) ? "is-current" : ""}`.trim(), type: "button", role: "option", "aria-selected": String(picked.has(model.id)),
          onclick: () => accept([model.id]),
        }, h("span", { class: "picker-name", text: model.display_name || model.id }), h("span", { class: "row-sub", text: model.id }))))));
    if (!groups.size) list.append(emptyState(t("没有匹配的模型"), null));
    count.textContent = multiple ? t("已选 {0} / {1}", picked.size, MAX_CRITICS) : "";
    done.disabled = multiple && picked.size === 0;
  };
  search.addEventListener("input", draw);
  draw();
  openSheet(title, h("div", { class: "picker" }, search, list, multiple ? h("div", { class: "form-actions" }, count, done) : null));
}

function modelNode(id, title, onPick, label, primary = false) {
  const available = Boolean(routeModel(id));
  return h("button", {
    class: `route-node${available ? "" : " is-missing"}${primary ? " is-primary" : ""}`, type: "button", title: t("{0}\n点击更换模型", id),
    "aria-label": t("{0}：{1}，点击更换", label || title, routeModelName(id)), onclick: () => pickModels(title, [id], false, ([next]) => onPick(next)),
  },
  providerLogo(routeModelProvider(id), 28),
  h("span", { class: "route-node-text" },
    h("span", { class: "route-node-name", text: routeModelName(id) }),
    h("span", { class: "row-sub", text: available ? providerName(routeModelProvider(id)) : t("模型不可用") })),
  h("span", { class: "route-node-chevron", "aria-hidden": "true" }));
}

const addNode = (label, onclick, disabled = false) => h("button", { class: "route-add", type: "button", onclick, disabled },
  h("span", { class: "icon icon-plus", "aria-hidden": "true" }), h("span", { text: label }));
const stageHead = (text, action = null, help = null) => h("div", { class: "route-stage" },
  h("span", { class: "frow-title" }, h("span", { text }), help ? helpTip(help) : null),
  action);
// A connector pointing toward the model that answers.
const flowLink = (active = true, vertical = false) => h("span", { class: `route-link${vertical ? " is-vertical" : ""}${active ? " is-active" : ""}`, "aria-hidden": "true" },
  h("span", { class: "route-link-line" }));
const iconButton = (glyph, label, onclick, disabled = false) => h("button", { class: "btn btn-ghost btn-icon btn-sm", type: "button", "aria-label": label, title: label, onclick, disabled },
  h("span", { class: `icon icon-${glyph}`, "aria-hidden": "true" }));

function fusionFlow(route) {
  const critics = routeCritics(route);
  const effort = fusionEffortMeta(route.effort);
  const critiqueEnabled = effort.maxCritics > 0;
  const preview = FUSION_PREVIEWS.some((item) => item.id === routing.fusionPreview) ? routing.fusionPreview : "single";
  const editCritics = () => pickModels(t("复审专家模型"), critics, true, (next) => changeDraft((draft) => {
    draft.critic_models = next;
    delete draft.panel_models;
  }));
  const pickFast = () => pickModels(t("Flash 模型"), route.fast_model ? [route.fast_model] : [], false, ([next]) => changeDraft((draft) => { draft.fast_model = next; }));

  const effortCards = h("div", { class: "fusion-effort-grid", role: "radiogroup", "aria-label": t("推理与调度档位") },
    FUSION_EFFORTS.map((item) => h("button", {
      class: `fusion-effort-card${effort.id === item.id ? " is-active" : ""}`,
      type: "button",
      role: "radio",
      "aria-checked": String(effort.id === item.id),
      onclick: () => {
        routing.fusionPreview = fusionPreviewForEffort(item.id);
        if (effort.id !== item.id) changeDraft((draft) => { draft.effort = item.id; });
        else render({ animate: false });
      },
    },
    h("div", { class: "fusion-effort-head" },
      h("span", { class: "fusion-effort-name", text: item.label }),
      item.recommended ? h("span", { class: "fusion-chip is-accent", text: t("推荐") }) : null),
    h("div", { class: "fusion-effort-tags" }, item.tags.map((tag) => h("span", { class: "fusion-chip", text: tag }))),
    h("span", { class: "fusion-effort-desc", text: item.hint }))));

  const previewHeader = h("div", { class: "fusion-topo-header" },
    h("div", { class: "fusion-topo-title" },
      h("span", { text: t("自适应调度拓扑") }),
      h("span", { class: "fusion-chip is-accent", text: t("零模型开销路由") })),
    h("div", { class: "fusion-effort-pills", role: "tablist" },
      FUSION_PREVIEWS.map((item) => h("button", {
        class: `fusion-effort-pill${preview === item.id ? " is-active" : ""}`,
        type: "button",
        role: "tab",
        "aria-selected": String(preview === item.id),
        text: item.label,
        onclick: () => { routing.fusionPreview = item.id; render({ animate: false }); },
      }))));

  const fastActive = preview === "single" || preview === "cascade";
  const rootActive = preview === "cascade" || preview === "critique";
  const judgeActive = preview === "cascade";
  const criticsActive = preview === "critique" && critiqueEnabled;

  const routerCard = h("div", { class: "fusion-router-hub" },
    h("span", { class: "fusion-chip is-accent", text: t("中央调度") }),
    h("strong", { class: "fusion-router-title", text: t("自适应路由器") }),
    h("span", { class: "row-sub", text: t("复杂度 · 报错 · 上下文") }),
    h("span", { class: "fusion-chip", text: critiqueEnabled ? `${effort.label} · ≥${effort.cascadeScore}/5 · ≤${effort.maxCritics}` : t("单模型") }));

  const fastHelp = t("负责「仅 Flash 模型」直答与「串联回答」初稿（含工具调用），过关后直接返回。建议选响应快、工具调用稳的轻量模型（如 Flash / Mini / Haiku 档）；太弱会频繁返工，留空则自动从复审池按低价择优。");
  const rootHelp = t("负责复杂任务起草、「串联回答」低分兜底与「专家复审」最终修订，长会话缓存温热时也会持续由它作答。建议选最强的旗舰模型（如 Opus / 旗舰编码档），省钱交给 Flash 模型负责。");
  const judgeHelp = t("仅用于「串联回答」（不参与专家复审），无工具调用，只看初稿输出 1–5 分 JSON。建议选速度快、JSON 输出稳定的轻量或中档模型（如 Flash / Mini / Sonnet 档），能力不弱于 Flash 模型即可；避免用慢速重推理旗舰拖慢首字等待。");
  const criticsHelp = t("Plus 最多选 2 位评审，Max 最多选 3 位。选择与主力模型不同家族的模型，评审只读并行执行。");

  const fastSlot = h("div", { class: `fusion-role-card${fastActive ? " is-active is-accent" : " is-dim"}` },
    stageHead(t("Flash 模型"), route.fast_model
      ? h("button", { class: "route-stage-action", type: "button", text: t("自动"), "aria-label": t("恢复自动选择 Flash 模型"), onclick: () => changeDraft((draft) => { delete draft.fast_model; }) })
      : null, fastHelp),
    route.fast_model
      ? modelNode(route.fast_model, t("Flash 模型"), (next) => changeDraft((draft) => { draft.fast_model = next; }))
      : addNode(t("自动从复审池择优（点击指定）"), pickFast));

  const judgeSlot = h("div", { class: `fusion-role-card${judgeActive ? " is-active is-accent" : " is-dim"}` },
    stageHead(effort.cascadeScore ? t("裁判模型（≥{0}/5）", effort.cascadeScore) : t("裁判模型"), null, judgeHelp),
    modelNode(route.judge_model, t("裁判模型"), (next) => changeDraft((draft) => { draft.judge_model = next; })),
    h("div", { class: `fusion-edge-badge${judgeActive ? " is-active" : ""}`, text: `↙ ${t("低分升级主力")}` }));

  const rootSlot = h("div", { class: `fusion-role-card${rootActive ? " is-active is-accent" : " is-dim"}` },
    stageHead(t("主力模型"), null, rootHelp),
    modelNode(route.final_model, t("主力模型"), (next) => changeDraft((draft) => { draft.final_model = next; }), null, true));

  const criticsSlot = h("div", { class: `fusion-role-card${criticsActive ? " is-active is-accent" : " is-dim"}` },
    stageHead(t("复审专家（{0}）", critics.length), critics.length ? h("button", { class: "route-stage-action", type: "button", text: t("编辑"), "aria-label": t("编辑复审专家模型"), onclick: editCritics }) : null, criticsHelp),
    critics.length ? h("div", { class: "fusion-critics-list" }, critics.map((id, index) => modelNode(id, t("复审专家 {0}", index + 1), (next) => changeDraft((draft) => {
      draft.critic_models = routeCritics(draft).map((model, position) => (position === index ? next : model)).filter((model, position, all) => all.indexOf(model) === position);
      delete draft.panel_models;
    })))) : addNode(t("选择复审专家模型"), editCritics),
    h("div", { class: `fusion-edge-badge${criticsActive ? " is-active" : ""}`, text: critiqueEnabled ? t("送审 ⇄ 修订") : t("Flash 档位不自动触发") }));

  const flow = h("div", { class: `fusion-topo-grid preview-${preview}${critiqueEnabled ? "" : " is-standard"}` },
    h("div", { class: "fusion-topo-router" }, routerCard),
    h("div", { class: "fusion-topo-lanes" },
      h("div", { class: "fusion-lane" }, fastSlot, flowLink(judgeActive), judgeSlot),
      h("div", { class: "fusion-lane" }, rootSlot, flowLink(criticsActive), criticsSlot)));

  const captionText = preview === "single"
    ? t("日常问答与轻改动仅由 Flash 模型直接流式作答，零额外校验延迟，成本最低。")
    : !critiqueEnabled
      ? t("Flash 档每轮只用一个模型。切换到 Plus 或 Max 可启用串联回答和专家复审。")
      : preview === "cascade"
        ? t("中等可验证任务由 Flash 模型先起草，裁判模型旁路打 1–5 分：≥{0} 分直接返回，不达标或截断自动交由主力模型修复。", effort.cascadeScore)
        : t("主力模型起草，最多 {0} 位不同家族的模型并行只读复审，再由原模型综合意见定稿。", effort.maxCritics);

  const warnings = [];
  if (route.fast_model && route.fast_model === route.final_model) {
    warnings.push(h("div", { class: "fusion-warn", text: t("Flash 模型与主力模型当前为同一模型：串联回答升级不会切换到更强模型，建议为主力指定更强的旗舰模型。") }));
  }
  if (critiqueEnabled && critics.length > 0 && route.final_model && critics.every((id) => id === route.final_model)) {
    warnings.push(h("div", { class: "fusion-warn", text: t("已选复审专家与当前主力相同；建议再勾选至少 1 个不同厂商的强模型以实现跨厂商复审。") }));
  }

  return h("div", { class: "fusion-stage" },
    effortCards,
    h("div", { class: "fusion-topo-card" },
      previewHeader,
      flow,
      h("div", { class: "fusion-topo-caption" }, h("span", { class: `fusion-dot${preview === "critique" && !critiqueEnabled ? " is-warn" : ""}` }), h("span", { text: captionText }))),
    ...warnings);
}

const timeText = (minute) => `${String(Math.floor(minute / 60)).padStart(2, "0")}:${String(minute % 60).padStart(2, "0")}`;
const parseTime = (value) => { const [hours, mins] = value.split(":").map(Number); return hours * 60 + mins; };

const SLOT_TONES = ["var(--ink-24)", "var(--ink-16)", "var(--ink-54)"];

function scheduleHasOverlap(slots) {
  const covered = new Uint8Array(1440);
  for (const slot of slots) {
    if (slot.start_minute === slot.end_minute) continue;
    const pieces = slot.start_minute < slot.end_minute
      ? [[slot.start_minute, slot.end_minute]]
      : [[slot.start_minute, 1440], [0, slot.end_minute]];
    for (const [from, to] of pieces) {
      for (let m = from; m < to; m += 1) {
        if (covered[m]) return true;
        covered[m] = 1;
      }
    }
  }
  return false;
}

// The 24-hour day with each slot as a color-coded segment and a live marker for now.
function scheduleTimeline(slots, minute) {
  const at = (value) => `${((value / 1440) * 100).toFixed(3)}%`;
  const bar = h("div", { class: "route-timeline-bar" });
  slots.forEach((slot, index) => {
    if (slot.start_minute === slot.end_minute) return;
    const active = covers(slot.start_minute, slot.end_minute, minute);
    const color = active ? "var(--c-accent)" : SLOT_TONES[index % SLOT_TONES.length];
    const pieces = slot.start_minute < slot.end_minute ? [[slot.start_minute, slot.end_minute]] : [[slot.start_minute, 1440], [0, slot.end_minute]];
    for (const [from, to] of pieces) {
      bar.append(h("span", {
        class: `route-timeline-slot${active ? " is-active" : ""}`, title: `${timeText(slot.start_minute)}–${timeText(slot.end_minute)} · ${routeModelName(slot.model)}`,
        vars: { "--from": at(from), "--to": at(to), "--slot-color": color },
      }));
    }
  });
  bar.append(h("span", { class: "route-timeline-now", title: t("现在 {0}", timeText(minute)), vars: { "--at": at(minute) } }));
  return h("div", { class: "route-timeline" }, bar,
    h("div", { class: "route-timeline-scale", "aria-hidden": "true" }, ["00:00", "03:00", "06:00", "09:00", "12:00", "15:00", "18:00", "21:00", "24:00"].map((text) => h("span", { text }))));
}

function scheduleFlow(route) {
  const slots = route.time_routes || [];
  const minute = minuteNow();
  const activeIndex = slots.findIndex((slot) => slot.start_minute !== slot.end_minute && covers(slot.start_minute, slot.end_minute, minute));
  const anyActive = activeIndex >= 0;
  const activeModel = anyActive ? slots[activeIndex].model : route.final_model;
  const overlap = scheduleHasOverlap(slots);
  const timeInput = (slot, key, label) => h("input", {
    class: "input route-time", type: "time", value: timeText(slot[key]), "aria-label": label,
    onchange: (event) => { if (event.target.value) changeDraft(() => { slot[key] = parseTime(event.target.value); }); },
  });
  const timelineCard = h("div", { class: "fusion-topo-card" },
    h("div", { class: "fusion-topo-header" },
      h("div", { class: "fusion-topo-title" },
        h("span", { text: t("24 小时本地时间轴") }),
        h("span", { class: "fusion-chip", text: t("现在 {0}", timeText(minute)) })),
      h("span", { class: "route-active-pill" },
        h("span", { class: "fusion-dot is-live" }),
        h("span", { text: t("当前生效：{0}", routeModelName(activeModel)) }))),
    h("div", { class: "route-timeline-wrap" }, scheduleTimeline(slots, minute)),
    overlap ? h("div", { class: "fusion-warn", text: t("检测到重叠时间段：运行时将按列表顺序优先命中靠前的时段。") }) : null);
  return h("div", { class: "route-flow route-flow-schedule" },
    timelineCard,
    h("div", { class: "route-slots" },
      stageHead(t("时段（本机时间）")), h("span"), stageHead(t("模型")), h("span"),
      slots.map((slot, index) => {
        const active = index === activeIndex;
        const color = active ? "var(--c-accent)" : SLOT_TONES[index % SLOT_TONES.length];
        return h("div", { class: `route-slot${active ? " is-active" : ""}` },
          h("div", { class: "route-times" },
            h("span", { class: "route-slot-swatch", vars: { "--slot-color": color } }),
            timeInput(slot, "start_minute", t("时段 {0} 开始", index + 1)),
            h("span", { text: "–" }),
            timeInput(slot, "end_minute", t("时段 {0} 结束", index + 1)),
            slot.start_minute > slot.end_minute ? h("span", { class: "fusion-chip", text: t("跨午夜") }) : null),
          flowLink(active),
          modelNode(slot.model, t("时段 {0} 模型", index + 1), (next) => changeDraft(() => { slot.model = next; }), null, active),
          iconButton("close", t("移除此时段"), () => changeDraft((draft) => { draft.time_routes.splice(index, 1); })));
      }),
      h("div", { class: `route-slot${anyActive ? "" : " is-active"}` },
        h("div", { class: "route-times" },
          h("span", { class: "route-slot-swatch" }),
          h("span", { class: "route-other", text: t("其余时间") })),
        flowLink(!anyActive),
        modelNode(route.final_model, t("默认模型"), (next) => changeDraft((draft) => { draft.final_model = next; }), null, !anyActive),
        h("span"))),
    addNode(t("添加时段"), () => changeDraft((draft) => {
      const start = slots.length ? slots[slots.length - 1].end_minute : 540;
      draft.time_routes = [...slots, { start_minute: start, end_minute: (start + 240) % 1440, model: routeModelOptions()[0].id }];
    }), slots.length >= MAX_SLOTS));
}

function failoverFlow(route) {
  const fallbacks = route.fallbacks || [];
  const sim = Boolean(routing.failoverSim) && fallbacks.length > 0;
  const move = (index, delta) => changeDraft((draft) => {
    [draft.fallbacks[index], draft.fallbacks[index + delta]] = [draft.fallbacks[index + delta], draft.fallbacks[index]];
  });
  const header = h("div", { class: "fusion-topo-header" },
    h("div", { class: "fusion-topo-title" },
      h("span", { text: t("故障转移拓扑") }),
      h("span", { class: "fusion-chip", text: t("{0} 个备用", fallbacks.length) })),
    h("div", { class: "fusion-effort-pills", role: "tablist" },
      [
        { value: false, label: t("正常运行"), disabled: false },
        { value: true, label: t("模拟故障"), disabled: fallbacks.length === 0 },
      ].map((item) => h("button", {
        class: `fusion-effort-pill${sim === item.value ? " is-active" : ""}`,
        type: "button",
        role: "tab",
        disabled: item.disabled,
        "aria-selected": String(sim === item.value),
        text: item.label,
        onclick: () => { routing.failoverSim = item.value; render({ animate: false }); },
      }))));
  const caption = sim && fallbacks.length
    ? t("模拟故障：入口模型首字前报错或 30 秒超时，立即切换至「{0}」继续响应。", routeModelName(fallbacks[0]))
    : t("入口模型正常时直接流式返回，零额外开销；首字前报错或 30 秒无响应自动切至备用 1。");
  const rules = h("div", { class: "failover-rules" },
    [
      [t("触发条件"), t("首字输出前报错、流内 error 事件，或 30 秒无首字输出。")],
      [t("按序尝试"), t("按序尝试至多 4 个备用且不级联；最后一个模型不设首字超时。")],
      [t("过程可见"), t("缓冲首字前事件按序回放，并在首条状态中注明切换来源。")],
    ].map(([title, desc]) => h("div", { class: "failover-rule" }, h("strong", { text: title }), h("span", { text: desc }))));
  return h("div", { class: "fusion-stage" },
    h("div", { class: "fusion-topo-card" },
      header,
      h("div", { class: "failover-body route-flow route-flow-failover" },
        stageHead(t("原模型"), h("span", { class: `fusion-chip${sim ? "" : " is-accent"}`, text: sim ? t("首字失败") : t("当前响应") })),
        h("div", { class: `route-fallback${sim ? " is-failed" : ""}` },
          h("span", { class: "route-index is-source", "aria-hidden": "true" }),
          modelNode(route.source, t("原模型"), (next) => changeDraft((draft) => { draft.source = next; }), null, !sim),
          h("span", { class: "route-tools" })),
        h("div", { class: "route-condition" }, flowLink(sim, true), h("span", { class: "route-condition-text", text: t("任何错误，或 30 秒内没有输出") })),
        stageHead(t("备用模型（按顺序）")),
        fallbacks.length ? h("ol", { class: "route-fallbacks" }, fallbacks.map((id, index) => {
          const takeover = sim && index === 0;
          return h("li", { class: `route-fallback${takeover ? " is-takeover" : !sim ? " is-dim" : ""}` },
            h("span", { class: "route-index", text: String(index + 1) }),
            modelNode(id, t("备用模型 {0}", index + 1), (next) => changeDraft((draft) => { draft.fallbacks[index] = next; }), null, takeover),
            h("span", { class: "route-tools" },
              iconButton("up", t("上移备用模型 {0}", index + 1), () => move(index, -1), index === 0),
              iconButton("down", t("下移备用模型 {0}", index + 1), () => move(index, 1), index === fallbacks.length - 1),
              iconButton("close", t("移除备用模型 {0}", index + 1), () => changeDraft((draft) => { draft.fallbacks.splice(index, 1); }))));
        })) : null,
        fallbacks.length < MAX_FALLBACKS ? addNode(t("添加备用模型"), () => changeDraft((draft) => {
          const used = new Set([...fallbacks, route.source]);
          const ids = routeModelOptions().map((model) => model.id);
          draft.fallbacks = [...fallbacks, ids.find((id) => !used.has(id)) || ids[0]];
        })) : null),
      h("div", { class: "fusion-topo-caption" },
        h("span", { class: `fusion-dot ${sim ? "is-warn" : "is-live"}` }),
        h("span", { text: caption }))),
    rules);
}

// Name and entry: the only form fields. Typing never re-renders, so focus stays.
function routeNameField(route, optional) {
  const entry = h("span", { class: "field-hint" });
  const show = () => {
    const name = (route.id || "").trim();
    entry.textContent = t("客户端中选择的模型：{0}", !name && optional ? route.source : ROUTE_PREFIX + name);
  };
  show();
  const input = textInput("route_name", route.id || "", { placeholder: optional ? t("可选；留空则直接接管原模型") : "" });
  input.addEventListener("input", () => { route.id = input.value; routing.draft.dirty = true; show(); });
  return h("label", { class: "field" }, h("span", { class: "field-label", text: t("名称") }), input, entry);
}

function fusionAdvanced(route) {
  const number = (key, label, value, props, apply) => field(label, textInput(key, String(value), { type: "number", ...props, oninput: (event) => { apply(event.target.value); routing.draft.dirty = true; } }));
  const check = (label, checked, apply) => h("label", { class: "route-check" },
    h("input", { class: "check", type: "checkbox", checked, onchange: (event) => { apply(event.target.checked); routing.draft.dirty = true; } }), label);
  const criticTools = routeCriticTools(route);
  return h("details", { class: "route-advanced" }, h("summary", { text: t("高级选项") }),
    h("div", { class: "form-row" },
      number("min_successful", t("最少有效复审"), route.min_successful ?? 1, { min: "1", max: String(MAX_CRITICS), step: "1" }, (value) => { route.min_successful = Number(value); }),
      number("timeout", t("单模型超时（秒）"), (route.timeout_ms ?? 300000) / 1000, { min: "1", step: "1" }, (value) => { route.timeout_ms = Math.round(Number(value) * 1000); })),
    h("div", { class: "frow-title" }, check(t("在回答中显示串联评分与专家复审摘要"), route.show_intermediate_results !== false, (value) => { route.show_intermediate_results = value; }), helpTip(t("关闭后仅输出最终回复与必要降级提示，日常仅 Flash 轮次始终保持精简输出。"))),
    h("div", { class: "frow-title" }, check(t("允许复审专家使用只读工作区工具"), criticTools?.enabled === true, (value) => {
      route.critic_tools = { max_rounds: 16, max_calls_per_model: 64, ...criticTools, enabled: value };
      delete route.panel_tools;
    }), helpTip(t("默认关闭；仅在配置了授权工作区根目录或本机受信工作区头时，向复审专家提供只读文件工具。"))));
}

// Same checks as the native shells; the CLI validates again on save.
function routePayload(draft, models) {
  const route = structuredClone(draft.route);
  delete route.model;
  delete route.activity;
  route.kind = draft.kind;
  const name = String(route.id || "").trim();
  if (name.includes("/")) throw new Error(t("名称不能包含 /。"));
  if (draft.kind !== "failover" && !name) throw new Error(t("名称不能为空。"));
  if (name) route.id = name; else delete route.id;
  if (draft.kind === "fusion") {
    const critics = routeCritics(route);
    if (critics.length < 1 || critics.length > MAX_CRITICS) throw new Error(t("请选择 1–8 个复审专家模型。"));
    const minimum = route.min_successful ?? 1;
    if (!Number.isInteger(minimum) || minimum < 1 || minimum > critics.length) throw new Error(t("最少有效复审必须是 1 到复审模型数量之间的整数。"));
    if (!(route.timeout_ms > 0)) route.timeout_ms = 300000;
    route.mode = "orchestration";
    route.effort = FUSION_EFFORTS.some((item) => item.id === route.effort) ? route.effort : "high";
    if (!String(route.fast_model || "").trim()) delete route.fast_model;
    route.critic_models = critics;
    delete route.panel_models;
    route.min_successful = minimum;
    route.show_intermediate_results = route.show_intermediate_results !== false;
    route.critic_tools = { max_rounds: 16, max_calls_per_model: 64, enabled: false, ...routeCriticTools(route) };
    delete route.panel_tools;
  } else if (draft.kind === "schedule") {
    const slots = route.time_routes || [];
    if (slots.length < 1 || slots.length > MAX_SLOTS) throw new Error(t("请配置 1–24 个时段。"));
    if (slots.some((slot) => slot.start_minute === slot.end_minute)) throw new Error(t("时段的开始和结束时间不能相同。"));
    for (let minute = 0; minute < 1440; minute += 1) {
      if (slots.filter((slot) => covers(slot.start_minute, slot.end_minute, minute)).length > 1) throw new Error(t("时段不能重叠。"));
    }
    route.mode = "time_rotation";
    route.critic_models = routeCritics(route);
    delete route.panel_models;
    route.judge_model ||= route.final_model;
  } else {
    const fallbacks = route.fallbacks || [];
    if (fallbacks.length < 1 || fallbacks.length > MAX_FALLBACKS) throw new Error(t("请配置 1–4 个备用模型。"));
    if (fallbacks.includes(route.source) || new Set(fallbacks).size !== fallbacks.length) throw new Error(t("备用模型不能重复，也不能与原模型相同。"));
    if (!name && route.source !== draft.oldModel && models.includes(route.source)) throw new Error(t("{0} 已配置故障转移。", routeModelName(route.source)));
  }
  return route;
}

// Retire an acknowledged identity before a slow GET can offer it for editing.
function replaceRouteRow(model, replacement = null) {
  const rows = routing.data?.routes;
  const index = rows?.findIndex((row) => row.model === model) ?? -1;
  if (index < 0) return;
  if (replacement) rows[index] = replacement;
  else rows.splice(index, 1);
  if (state.page === "routing") render({ animate: false });
}

async function saveRoute(button) {
  const draft = routing.draft;
  let route;
  try {
    route = routePayload(draft, (routing.data?.routes || []).map((row) => row.model));
  } catch (error) {
    toast("bad", t("无法保存"), error.message, error);
    return;
  }
  const submitted = structuredClone(draft.route);
  const params = { route };
  if (draft.oldModel) params.replace_model = draft.oldModel;
  const result = await runAction(button, "route_set", params, { ok: t("模型路由已保存并应用") });
  if (!result) return;
  const model = route.id ? ROUTE_PREFIX + route.id : route.source;
  if (routing.draft === draft) {
    routing.selected = model;
    // A second edit of a new or renamed route must replace the committed ID.
    draft.oldModel = routing.selected;
    draft.dirty = !sameSnapshot(draft.route, submitted);
  }
  if (params.replace_model && params.replace_model !== model) replaceRouteRow(params.replace_model, { ...route, model });
  await loadRoutes();
}

async function routeAction(action, model, messages) {
  const draft = routing.draft;
  const deleting = action === "route_delete";
  const submitted = deleting && draft ? structuredClone(draft.route) : null;
  const result = await runAction(null, action, { model }, messages);
  if (!result) return;
  if (draft && routing.draft === draft && draft.oldModel === model) {
    if (deleting) {
      routing.selected = null;
      draft.oldModel = null;
      draft.dirty = !sameSnapshot(draft.route, submitted);
    } else {
      draft.route.enabled = action === "route_enable";
    }
  }
  if (deleting) replaceRouteRow(model);
  await loadRoutes();
}

function routeEditor(draft) {
  const kind = ROUTE_KINDS[draft.kind];
  const route = draft.route;
  const saved = (routing.data?.routes || []).find((row) => row.model === draft.oldModel);
  const more = saved ? popoverMenu(t("更多"), [
    { label: saved.enabled === false ? t("启用路由") : t("停用路由"), run: () => routeAction(saved.enabled === false ? "route_enable" : "route_disable", saved.model, { ok: saved.enabled === false ? t("路由已启用") : t("路由已停用") }) },
    "-",
    { label: t("删除路由…"), run: () => routeAction("route_delete", saved.model, { ok: t("模型路由已删除"), confirm: [t("删除模型路由？"), t("将删除 {0}，并立即应用到网关。此操作不可撤销。", saved.model), t("删除")] }) },
  ]) : null;
  const flow = draft.kind === "fusion" ? fusionFlow(route) : draft.kind === "schedule" ? scheduleFlow(route) : failoverFlow(route);
  const save = h("button", { class: "btn btn-primary", type: "button", "data-action": "", text: t("保存并应用"), disabled: state.busy || !draft.dirty });
  save.addEventListener("click", () => saveRoute(save));
  const status = h("span", {
    class: `route-status${saved && saved.enabled !== false && !draft.dirty ? " is-live" : ""}`,
    text: !saved || draft.dirty ? t("未保存") : saved.enabled === false ? t("已停用") : t("生效中"),
  });
  // Typing marks the draft dirty without re-rendering, so enable Save here.
  const editor = h("section", { class: "route-detail", "aria-label": saved ? routeTitle(saved) : t("新建{0}", kind.title) },
    h("header", { class: "route-head" },
      routeGlyph(draft.kind, true),
      h("div", { class: "route-head-main" },
        h("h2", { class: "route-title", text: saved ? routeTitle(saved) : t("新建{0}", kind.title) }),
        h("div", { class: "route-meta" },
          h("span", { text: kind.title }),
          status)),
      more),
    h("p", { class: "route-description", text: kind.description }),
    h("div", { class: "route-canvas" }, flow),
    h("div", { class: "form route-form" },
      routeNameField(route, draft.kind === "failover"),
      draft.kind === "fusion" ? fusionAdvanced(route) : null,
      h("div", { class: "form-actions" }, draft.oldModel ? null : h("button", { class: "btn btn-ghost", type: "button", text: t("放弃"), onclick: () => { routing.draft = null; render({ animate: false }); } }), save)));
  for (const event of ["input", "change"]) editor.addEventListener(event, () => {
    save.disabled = state.busy || !draft.dirty;
    if (draft.dirty) {
      status.classList.remove("is-live");
      status.textContent = t("未保存");
    }
  });
  return editor;
}

RENDERERS.routing = () => {
  if (!routing.data && !routing.loading && !routing.error) void loadRoutes();
  if (routing.error) {
    const retry = h("button", {
      class: "btn btn-sm", type: "button", text: t("重试"),
      onclick: () => { resetRouteCatalog(); render({ animate: false }); },
    });
    return card(null, null, emptyState(t("模型路由"), routing.error.message, [technicalDetails(routing.error), retry]));
  }
  if (!routing.data) return h("div", { class: "skeleton" });
  const options = routeModelOptions();
  const ids = options.map((model) => model.id);
  if (!ids.length) return card(null, null, emptyState(t("暂无可用模型"), t("先在「服务商」中添加供应商并选择模型，再配置模型路由。")));
  const routes = routing.data.routes || [];
  if (!routing.draft && routes.length) {
    const initial = routes.find((route) => route.model === routing.selected) || routes[0];
    routing.selected = initial.model;
    routing.draft = savedRouteDraft(initial);
    routing.fusionPreview = "single";
  }
  const list = h("div", { class: "svc-list-rows", role: "listbox", "aria-label": t("模型路由") }, routes.map((route) => {
    const selected = routing.draft?.oldModel === route.model;
    const row = h("div", {
      class: `svc-row ${selected ? "is-selected" : ""} ${route.enabled === false ? "is-disabled" : ""}`.replace(/\s+/g, " ").trim(),
      role: "option", tabindex: "0", "aria-selected": String(selected), title: `${ROUTE_KINDS[route.kind].title} · ${routeSummary(route)}`,
      onclick: () => openRoute(route.model),
      onkeydown: (event) => { if (event.key === "Enter" || event.key === " ") { event.preventDefault(); openRoute(route.model); } },
    },
    routeGlyph(route.kind),
    h("div", { class: "svc-row-main" }, h("div", { class: "svc-row-name", text: routeTitle(route) }), h("div", { class: "svc-row-sub", text: routeCaption(route) })));
    return row;
  }));
  const suggestions = routeSuggestions(ids, routes);
  const create = popoverMenu(t("新建路由"), Object.entries(ROUTE_KINDS).map(([kind, meta]) => ({ label: t("新建{0}", meta.title), run: () => startDraft(kind, null) })), "btn btn-ghost btn-icon btn-sm");
  create.querySelector("button").replaceChildren(h("span", { class: "icon icon-plus", "aria-hidden": "true" }));
  const side = h("aside", { class: "svc-list" },
    h("header", { class: "svc-list-head" }, h("span", { text: t("路由") }), create),
    routes.length ? list : h("p", { class: "route-empty", text: t("还没有模型路由。") }),
    suggestions.length ? h("div", { class: "route-suggestions" },
      h("div", { class: "svc-list-head", text: t("推荐路由") }),
      suggestions.map((suggestion) => h("div", { class: "route-suggestion", title: `${ROUTE_KINDS[suggestion.kind].title} · ${routeSummary(suggestion)}` },
        routeGlyph(suggestion.kind),
        h("div", { class: "svc-row-main" },
          h("div", { class: "route-suggestion-name", text: ROUTE_PREFIX + suggestion.id }),
          h("div", { class: "svc-row-sub", text: ROUTE_KINDS[suggestion.kind].title })),
        h("button", { class: "btn btn-sm btn-tinted", type: "button", text: t("启用"), "aria-label": t("启用 {0}{1}", ROUTE_PREFIX, suggestion.id), onclick: () => startDraft(suggestion.kind, suggestion) })))) : null);
  const detail = routing.draft ? routeEditor(routing.draft)
    : h("section", { class: "route-detail" }, emptyState(t("新建模型路由"), t("融合、定时与故障转移都在这里配置，保存后立即应用到网关。")));
  return h("div", { class: "svc svc-routing" }, side, detail);
};

// ---------- Agents ----------

function newAgentView() {
  const session = panelSession;
  return {
    query: "", loading: null, reloadPending: false, confirmingCodexMode: false, showUndetected: false, versions: {},
    onDialogClose() {
      if (session === panelSession) renderAgentInventory();
    },
  };
}

let agentView = newAgentView();

function loadAgents({ afterChange = false } = {}) {
  if (agentView.loading) {
    // A read started before a mutation finished cannot confirm its result.
    // Ordinary refreshes share that read. Changes queue one fresh inventory.
    agentView.reloadPending ||= afterChange;
  } else {
    agentView.loading = readAgents();
  }
  return agentView.loading;
}

async function readAgents() {
  const session = panelSession;
  try {
    do {
      agentView.reloadPending = false;
      try {
        const inventory = await api("/api/agents");
        if (session !== panelSession) return;
        if (agentView.reloadPending) continue;
        agentView.confirmingCodexMode = false;
        state.agents = inventory;
        state.agentsError = null;
      } catch (error) {
        if (session !== panelSession || error.status === 401) return;
        if (!agentView.reloadPending) state.agentsError = error;
      }
    } while (agentView.reloadPending);
  } finally {
    if (session === panelSession) agentView.loading = null;
  }
  renderAgentInventory();
}

function renderAgentInventory() {
  if (state.page !== "apps") return;
  if (!userIsEditing()) return render({ animate: false });
  const dialog = $("#operation[open], #confirm[open], #sheet[open]");
  if (dialog) {
    dialog.addEventListener("close", agentView.onDialogClose, { once: true });
    return;
  }
  const active = document.activeElement;
  // A dialog can return focus to its switch. It has no unsaved draft.
  if (active?.type === "checkbox") return render({ animate: false });
  if (active?.name !== "agent-query") return;
  const selection = [active.selectionStart, active.selectionEnd, active.selectionDirection];
  render({ animate: false });
  const search = $('input[name="agent-query"]', $("#view"));
  search?.focus({ preventScroll: true });
  search?.setSelectionRange(...selection);
}

async function checkAgentVersions(button) {
  const session = panelSession;
  button.classList.add("is-busy");
  try {
    const result = await api("/api/agents/versions");
    if (session !== panelSession) return;
    for (const entry of result.agents || []) if (entry && entry.id) agentView.versions[entry.id] = entry.cli || entry;
    toast("ok", t("版本检查完成"));
  } catch (error) {
    if (session !== panelSession) return;
    if (error.status !== 401) toast("bad", t("版本检查失败"), error.message, error);
  } finally {
    button.classList.remove("is-busy");
  }
  renderAgentInventory();
}

function agentStatus(agent) {
  const integration = agent.integration || {};
  const officialMode = agent.id === "codex" ? t("官方账号 + 自定义模型") : t("官方账号模式");
  // A recovery record can carry the last mode even when the files are gone.
  const mode = agent.id === "codex" && integration.state !== "managed" ? null : ({
    custom_only: t("仅自定义模式"), codex_oauth_proxy: officialMode, official_account: officialMode,
    native_models: t("厂商原生模型管理"), native_credentials: t("原生凭据存储"),
    native_runtime: t("原生运行时"), native_app: t("原生应用 API"), confirmed_import: t("应用内确认导入"),
  })[integration.mode] || integration.mode || null;
  switch (integration.state) {
    case "managed": {
      const label = agent.id === "codex" ? t("已配置") : integration.mode === "native_models" ? t("原生模型已托管") : t("已接入");
      return { tone: "is-ok", text: [label, mode].filter(Boolean).join(" · "), on: true };
    }
    case "unmanaged":
      return { tone: "", text: [t("未接入"), mode].filter(Boolean).join(" · "), on: false };
    case "pending":
      return { tone: "", text: t("等待原生应用确认"), on: true, hint: integration.detail };
    case "pending_removal":
      return { tone: "", text: t("等待原生应用移除"), on: true, hint: integration.detail };
    case "drift":
      if (agent.id === "codex" && !integration.error) {
        return { tone: "is-bad", text: t("Codex 配置已更改或缺失，Mixin 保留了恢复记录。"), on: true };
      }
      return { tone: "is-bad", text: t("配置已改变：") + (integration.error || integration.detail), on: true };
    case "unsupported":
      return { tone: "", text: t("暂不支持"), on: false, locked: true, hint: integration.detail };
    default:
      return { tone: "is-bad", text: t("状态异常：{0}", integration.error || t("未知错误")), on: false };
  }
}

function agentDisconnectConfirmation(agent) {
  if (agent.id === "codex") {
    return [
      t("断开 Codex 并重置配置？"),
      t("请先备份要保留的设置。断开会将 config.toml 重置为官方 OpenAI 服务商，清除文件中的其他设置，移除 Mixin 密钥和模型目录，并尝试将本地历史归回 OpenAI。断开后请重启 Codex。如有提示，请重新登录 OpenAI。"),
      t("断开并重置"),
    ];
  }
  return [t("断开 {0}？", agent.name), agent.integration?.detail || t("将恢复该 Agent 的原始配置。"), t("断开")];
}

function chooseCodexMode() {
  const dialog = $("#sheet");
  let selected = "";
  const choice = (mode, label, detail) => h("div", { class: "field" },
    h("button", { class: "btn btn-block", type: "submit", value: mode, text: label, "aria-describedby": `codex-${mode}` }),
    h("p", { id: `codex-${mode}`, text: detail }));
  const form = h("form", { class: "form" },
    choice("official_account", t("官方账号 + 自定义模型"), t("保留 OpenAI 登录和账号功能，同时使用官方和自定义模型。")),
    choice("custom_only", t("仅自定义模型"), t("只显示自定义模型。官方插件、云端任务和账号功能将不可用。")),
    h("div", { class: "form-actions" }, h("button", { class: "btn btn-ghost", type: "submit", value: "", text: t("取消") })));
  form.addEventListener("submit", (event) => {
    event.preventDefault();
    if (dialog.inert || !dialog.open || !dialog.contains(form)) return;
    selected = event.submitter?.value || "";
    dialog.close();
  });
  return new Promise((resolve) => {
    const onClose = () => {
      if (dialog.open && dialog.contains(form)) return;
      dialog.removeEventListener("close", onClose);
      resolve(selected);
    };
    dialog.addEventListener("close", onClose);
    openSheet(t("接入 Codex"), form);
  });
}

function agentRow(agent, templates) {
  const session = panelSession;
  const status = agentStatus(agent);
  const connectMessages = agent.id === "codex" ? {
    ok: t("Codex 接入配置已更新"),
    summary: t("当前会话的服务商和计费方式尚未核实。请重启 Codex 应用或新开 CLI 会话，在全新对话中确认模型。可在「用量」核对网关已记录请求的服务商和预估费用，实际扣费以服务商账单为准。"),
  } : { ok: t("{0} 已接入", agent.name) };
  const confirmingMode = agent.id === "codex" && agentView.confirmingCodexMode;
  if (confirmingMode) {
    status.text = state.agentsError ? t("无法确认接入模式，请重新检测") : t("正在确认接入模式…");
    status.tone = state.agentsError ? "is-bad" : "";
  }
  const cli = { ...(agent.cli || {}), ...(agentView.versions[agent.id] || {}) };
  const versions = [cli.version ? (cli.app_version ? `CLI ${cli.version}` : cli.version) : null, cli.app_version ? `App ${cli.app_version}` : null].filter(Boolean).join("  ");
  const iconId = typeof agent.icon === "string" && /^[a-z0-9_-]{1,64}$/.test(agent.icon) ? agent.icon : agent.id;
  const icon = h("img", { class: `agent-icon ${templates.has(iconId) ? "is-template" : ""}`.trim(), src: `/agent-icons/${encodeURIComponent(iconId)}`, alt: "", width: "32", height: "32", loading: "lazy" });
  icon.addEventListener("error", () => icon.replaceWith(h("span", { class: "agent-icon agent-icon-fallback", "aria-hidden": "true", text: agent.name.slice(0, 1) })), { once: true });
  const toggle = h("input", { class: "switch", type: "checkbox", role: "switch", checked: status.on, disabled: status.locked || state.busy || confirmingMode, "aria-label": `${status.on ? t("断开") : t("接入")} ${agent.name}`, "data-action": "", title: status.hint || null });
  toggle.addEventListener("change", async () => {
    if (session !== panelSession) return;
    const connecting = toggle.checked;
    toggle.checked = status.on; // reflect real state until the CLI confirms
    if (agent.id === "codex" && (agentView.confirmingCodexMode || !toggle.isConnected)) return;
    const params = { id: agent.id };
    if (connecting && agent.id === "codex") {
      params.mode = await chooseCodexMode();
      if (session !== panelSession || !params.mode || agentView.confirmingCodexMode) return;
    }
    if (connecting) await runAction(null, "agent_connect", params, connectMessages);
    else await runAction(null, "agent_disconnect", params, { ok: t("{0} 已断开", agent.name), confirm: agentDisconnectConfirmation(agent) });
  });
  const detailParts = [status.text];
  if (cli.error && agent.detected) detailParts.push(t("版本检查失败：{0}", cli.error));
  const codexConnected = agent.id === "codex" && agent.integration?.state === "managed";
  const codexMode = codexConnected && (agent.integration.mode === "codex_oauth_proxy" ? "official_account" : agent.integration.mode);
  const codexOverrides = agent.id === "codex" ? codexOverridesSubpanel(codexConnected) : null;
  const mainLine = h(
    "div",
    { class: "agent-row-main" },
    icon,
    h(
      "div",
      { class: "agent-main" },
      h("div", { class: "agent-title" }, h("span", { class: "agent-name", text: agent.name }), versions ? h("span", { class: "agent-version mono", text: versions }) : null),
      status.locked ? null : h("div", { class: "agent-status", title: detailParts.join(" · ") },
        h("span", { class: `dot ${status.tone}`, "aria-hidden": "true" }),
        h("span", { class: "agent-status-text", text: status.text }),
        codexConnected && !confirmingMode ? helpTip(connectMessages.summary) : null),
    ),
    ["custom_only", "official_account"].includes(codexMode)
      ? segmented([["official_account", t("官方账号")], ["custom_only", t("仅自定义")]], codexMode, async (mode) => {
          if (session !== panelSession || agentView.confirmingCodexMode) return;
          await runAction(null, "agent_connect", { id: "codex", mode }, connectMessages);
        }, t("Codex 接入模式"), { deferSelection: true, disabled: confirmingMode })
      : null,
    cli.update && cli.latest
      ? actionButton(t("更新到 {0}", cli.latest), "agent_upgrade", { id: agent.id }, { ok: t("{0} 已更新", agent.name) }, "btn-sm")
      : null,
    toggle,
    ...pluginRowActionButtons("agent", agent.id, agent.name),
  );
  return h(
    "div",
    { class: "agent-row", role: "listitem", "data-search": [agent.id, agent.name, ...(agent.aliases || [])].join(" ").toLowerCase() },
    mainLine,
    codexOverrides,
  );
}

function codexOverridesSubpanel(connected) {
  const providers = configuredProviders();
  const activeCount = Number(providers.some((p) => Boolean(p.auto_review_model)))
    + Number(providers.some((p) => Boolean(p.codex_thread_title_model)));
  if (!connected && activeCount === 0) return null;
  const rows = [
    [t("自动审查模型覆盖"), "auto_review_model", "clear_auto_review_model", t("拦截自动审查请求并改用此处指定的模型处理。")],
    [t("会话命名模型覆盖"), "codex_thread_title_model", "clear_codex_thread_title_model", t("拦截自动生成会话标题的请求并改用此处指定的轻量模型。")],
  ].map(([label, flag, clearFlag, help]) => {
    const owner = providers.find((provider) => provider[flag]);
    const choices = [];
    for (const provider of providers) {
      const models = new Set(provider.enabled ? provider.selected_models || [] : []);
      if (provider[flag]) models.add(provider[flag]);
      for (const model of models) choices.push({ provider, model });
    }
    const current = choices.findIndex(({ provider, model }) => provider === owner && model === owner[flag]);
    const options = [["", t("关闭 · 使用 Codex 默认模型")], ...choices.map(({ provider, model }, index) => [String(index), `${provider.display_name} / ${model}`])];
    const control = selectControl(flag, options, current < 0 ? "" : String(current));
    const form = h("form", { class: "svc-form" }, formRow(label, control, null, help), h("div", { class: "form-actions" }, submitButton(t("应用更改"))));
    form.addEventListener("submit", (event) => {
      event.preventDefault();
      const value = formValues(form)[flag];
      const chosen = value === "" ? null : choices[Number(value)];
      if (chosen) {
        runAction(event.submitter, "provider_update", { id: chosen.provider.id, options: { [flag]: chosen.model } }, { ok: t("设置已应用") });
      } else if (owner) {
        runAction(event.submitter, "provider_update", { id: owner.id, options: { [clearFlag]: true } }, { ok: t("设置已应用") });
      }
    });
    return form;
  });
  const summaryLabel = activeCount > 0 ? t("模型映射 · {0}", activeCount) : t("模型映射");
  const details = h(
    "details",
    { class: "agent-sub-panel", open: agentView.codexOverridesOpen ? true : null },
    h("summary", { class: "agent-sub-summary", text: summaryLabel }),
    h("div", { class: "agent-sub-body" }, ...rows),
  );
  details.addEventListener("toggle", () => {
    if (details.isConnected) agentView.codexOverridesOpen = details.open;
  });
  return details;
}

RENDERERS.apps = () => {
  if (!state.agents && !state.agentsError) {
    loadAgents();
    return [h("div", { class: "skeleton" })];
  }
  const reload = async (event) => {
    const button = event.currentTarget;
    button.disabled = true;
    button.classList.add("is-busy");
    try {
      await loadAgents();
    } finally {
      button.disabled = false;
      button.classList.remove("is-busy");
    }
  };
  const failure = state.agentsError ? h("div", { class: "notice", role: "alert" },
    h("span", { class: "dot is-bad notice-mark", "aria-hidden": "true" }),
    h("div", null,
      h("strong", { text: state.agents ? t("重新检测失败，显示上一次的 Agent 列表") : t("无法读取 Agent 列表") }),
      h("div", { class: "card-note", text: state.agentsError.message }),
      technicalDetails(state.agentsError),
      state.agents && !agentView.confirmingCodexMode ? null : h("button", { class: "btn btn-sm", type: "button", text: t("重试"), onclick: reload })),
  ) : null;
  if (!state.agents) return [failure];
  const agents = state.agents.agents || [];

  const templates = new Set(state.agents.template_icons || []);
  const detected = agents.filter((agent) => agent.detected);
  const missing = agents.filter((agent) => !agent.detected);
  const connected = agents.filter((agent) => agent.integration?.state === "managed").length;
  const search = textInput("agent-query", agentView.query, { type: "search", placeholder: t("搜索 {0} 个 Agent", agents.length), "aria-label": t("按名称、ID 或别名搜索 Agent") });
  const summary = h("span", { class: "card-note", role: "status" });
  const empty = emptyState(agents.length ? t("没有匹配的 Agent") : t("Agent 列表为空"), null,
    agents.length ? h("button", { class: "btn btn-sm", type: "button", text: t("清除搜索"), onclick: () => {
      search.value = "";
      applyFilter();
      search.focus();
    } }) : null);
  const groups = [];
  function group(title, items, collapsible) {
    if (!items.length) return;
    const header = h(collapsible ? "summary" : "header", { class: "agent-group-head" });
    const list = h("div", { class: "agent-list card card-flush", role: "list" }, ...items.map((agent) => agentRow(agent, templates)));
    const section = h(collapsible ? "details" : "section", { class: "agent-group section", "aria-label": title }, header, list);
    if (collapsible) section.addEventListener("toggle", () => {
      if (section.isConnected && !agentView.query.trim()) agentView.showUndetected = section.open;
    });
    groups.push({ title, header, list, section, collapsible });
  }
  group(t("已检测到"), detected, false);
  group(t("未检测到"), missing, true);

  function applyFilter() {
    const query = search.value.trim().toLowerCase();
    let shown = 0;
    for (const { title, header, list, section, collapsible } of groups) {
      let visible = 0;
      for (const row of list.children) {
        row.hidden = !row.dataset.search.includes(query);
        if (!row.hidden) visible += 1;
      }
      section.hidden = visible === 0;
      header.textContent = `${title} · ${visible}`;
      if (collapsible) {
        // Capture a manual toggle even if its queued event hasn't fired yet.
        if (query && !agentView.query.trim()) agentView.showUndetected = section.open;
        section.open = Boolean(query) || agentView.showUndetected;
      }
      shown += visible;
    }
    agentView.query = search.value;
    empty.hidden = shown !== 0;
    summary.textContent = query ? t("匹配 {0} 个，共 {1} 个 Agent", shown, agents.length)
      : t("{0} 个已接入 · {1} 个已检测到", connected, detected.length);
  }
  search.addEventListener("input", applyFilter);
  applyFilter();
  const check = h("button", { class: "btn btn-ghost", type: "button", text: t("检查更新") });
  check.addEventListener("click", () => checkAgentVersions(check));
  const detect = h("button", { class: "btn btn-ghost btn-icon", type: "button", "aria-label": t("重新检测"), onclick: reload }, h("span", { class: "icon icon-refresh", "aria-hidden": "true" }));
  return [
    failure,
    h("div", { class: "toolbar" }, h("div", { class: "toolbar-search" }, search), summary, h("div", { class: "card-actions" }, check, detect)),
    ...groups.map(({ section }) => section),
    empty,
  ];
};

// ---------- Plugins ----------

const PLUGIN_GROUPS = [
  ["provider", "服务商", ["provider"]],
  ["middleware", "中间件", ["middleware"]],
  ["monitoring", "观测与探测", ["observer", "probe"]],
  ["other", "其他", []],
];
const PLUGIN_KINDS = {
  provider: "服务商", middleware: "中间件", observer: "观测", probe: "探测", agent: "Agent", tools: "工具",
};
const pluginView = {
  tab: "discover", query: "", kind: "", uninstalled: false,
  status: {}, market: {}, search: null, searchTimer: 0,
  credentials: new Map(), quotas: new Map(), cardErrors: new Map(), detail: null, pagePending: false,
};
const seenPluginToasts = new Set();

function pluginError(title, error, retry, text = error.message) {
  return h("div", { class: "notice plugin-error", role: "alert" },
    h("span", { class: "dot is-bad notice-mark", "aria-hidden": "true" }),
    h("div", null, h("strong", { text: title }), h("p", { class: "card-note", text }), technicalDetails(error),
      retry ? h("button", { class: "btn btn-sm btn-ghost", type: "button", text: t("重试"), onclick: retry }) : null));
}

function pluginSkeleton(count = 3) {
  return h("div", { class: "plugin-grid", role: "status", "aria-label": t("正在加载插件…") },
    Array.from({ length: count }, () => h("div", { class: "plugin-card plugin-skeleton", "aria-hidden": "true" },
      h("div", { class: "plugin-card-top" }, h("span", { class: "plugin-logo" }),
        h("span", { class: "plugin-skeleton-name" }), h("span", { class: "plugin-skeleton-action" })),
      h("span", { class: "plugin-skeleton-line" }), h("span", { class: "plugin-skeleton-line" }))));
}

function installedNativePlugin(id) {
  return pluginView.status.data?.plugins?.find((plugin) => plugin.id === id);
}

function showNativePluginToasts(status) {
  if (!Array.isArray(status?.toasts)) return;
  const names = new Map((status.plugins || []).map((plugin) => [plugin.id, plugin.name]));
  const variants = new Map([["success", "ok"], ["warning", "warning"], ["error", "bad"]]);
  for (const notice of status.toasts) {
    if (typeof notice?.id !== "string" || !notice.id || typeof notice.plugin_id !== "string" || seenPluginToasts.has(notice.id)) continue;
    seenPluginToasts.add(notice.id);
    const name = names.get(notice.plugin_id) || notice.plugin_id;
    const title = typeof notice.title === "string" ? notice.title.slice(0, 160) : "";
    const message = typeof notice.message === "string" ? notice.message.slice(0, 1600) : "";
    toast(variants.get(notice.variant) || "info", title ? `${name} · ${title}` : name, message);
  }
}

async function loadNativePluginStatus() {
  const status = { data: pluginView.status.data, loading: true };
  pluginView.status = status;
  updateNativePluginPage();
  try {
    status.data = await api("/api/native-plugins");
    if (pluginView.status === status) showNativePluginToasts(status.data);
  } catch (error) {
    if (error.status !== 401) status.error = error;
  } finally {
    if (pluginView.status !== status) return;
    status.loading = false;
    if (!status.error && status.data) {
      const required = (status.data.plugins || []).filter((plugin) =>
        plugin.manifest?.settings_schema?.some((spec) => spec.kind === "secret" && spec.required));
      const ids = new Set(required.map((plugin) => plugin.id));
      for (const id of pluginView.credentials.keys()) {
        if (!ids.has(id)) pluginView.credentials.delete(id);
      }
      for (const { id } of required) void loadNativePluginCredentials(id);
    }
    updateNativePluginPage();
    updateNativePluginProvider();
    for (const node of document.querySelectorAll("[data-native-slot]")) node.refreshPluginSlot?.();
    const detail = pluginView.detail;
    if (detail) {
      const installed = installedNativePlugin(detail.id);
      if (detail.installed !== installed &&
          (detail.installed?.installed_at_ms !== installed?.installed_at_ms || detail.installed?.enabled !== installed?.enabled)) {
        renderNativePluginDetail(detail);
      }
    }
  }
}

async function loadNativePluginCredentials(id) {
  const previous = pluginView.credentials.get(id);
  if (previous?.loading) return;
  const credentials = { data: previous?.data, loading: true };
  pluginView.credentials.set(id, credentials);
  try {
    const config = await api(`/api/native-plugins/${encodeURIComponent(id)}/config`);
    credentials.data = config.configured_secrets || [];
  } catch (error) {
    if (error.status !== 401) credentials.error = error;
  } finally {
    credentials.loading = false;
    if (pluginView.credentials.get(id) === credentials) updateNativePluginPage();
  }
}

async function loadNativePluginMarket(resource, query = "", signal) {
  resource.error = null;
  resource.loading = true;
  updateNativePluginPage();
  try {
    const params = new URLSearchParams({ q: query, limit: "100" });
    const requestSignal = signal ? AbortSignal.any([signal, AbortSignal.timeout(15000)]) : undefined;
    resource.data = await api(`/api/native-plugins/market?${params}`, { signal: requestSignal });
  } catch (error) {
    if (error.name !== "AbortError" && error.status !== 401) resource.error = error;
  } finally {
    resource.loading = false;
    if (resource === pluginView.market || resource === pluginView.search) updateNativePluginPage();
  }
}

function searchNativePlugins(delay = 220) {
  clearTimeout(pluginView.searchTimer);
  pluginView.search?.controller.abort();
  pluginView.search = null;
  const query = pluginView.query.trim();
  if ([...query].length >= 2 && new TextEncoder().encode(query).length <= 256) {
    const search = { loading: true, controller: new AbortController() };
    pluginView.search = search;
    pluginView.searchTimer = setTimeout(() => void loadNativePluginMarket(search, query, search.controller.signal), delay);
  }
  updateNativePluginPage();
}

function reloadPlugins() {
  void loadNativePluginStatus();
  void loadPluginWindowParts();
  const market = { data: pluginView.market.data };
  pluginView.market = market;
  void loadNativePluginMarket(market);
  searchNativePlugins(0);
}

function nativePluginDescription(plugin) {
  return (LANG === "zh" ? plugin.description_zh : null) || plugin.description || t("暂无插件简介");
}

function nativePluginLogo(plugin, large = false) {
  const kinds = plugin.kinds || [];
  let paths;
  if (kinds.includes("probe")) {
    paths = ["M3 7V5a2 2 0 0 1 2-2h2", "M17 3h2a2 2 0 0 1 2 2v2", "M21 17v2a2 2 0 0 1-2 2h-2", "M7 21H5a2 2 0 0 1-2-2v-2", "M11 11m-3 0a3 3 0 1 0 6 0a3 3 0 1 0 -6 0", "m16 16-1.9-1.9"];
  } else if (kinds.includes("provider")) {
    paths = ["M3 5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z", "M3 15a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z", "M7 7h.01", "M7 17h.01"];
  } else if (kinds.includes("middleware")) {
    paths = ["M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"];
  } else if (kinds.includes("observer")) {
    paths = ["M22 12h-4l-3 9L9 3l-3 9H2"];
  } else if (kinds.includes("agent")) {
    paths = ["M12 8V4H8", "M4 8h16a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2v-8a2 2 0 0 1 2-2z", "M9 14v.01", "M15 14v.01"];
  } else if (kinds.includes("tools")) {
    paths = ["M14.7 6.3a1 1 0 0 0 0 1.4l1.6 1.6a1 1 0 0 0 1.4 0l3.77-3.77a6 6 0 0 1-7.94 7.94l-6.91 6.91a2.12 2.12 0 0 1-3-3l6.91-6.91a6 6 0 0 1 7.94-7.94l-3.76 3.76z"];
  } else {
    paths = ["M19.439 7.85c-.049.322.059.648.289.878l1.568 1.568c.47.47.706 1.087.706 1.704s-.235 1.233-.706 1.704l-1.611 1.611a.98.98 0 0 1-.837.276c-.47-.07-.802-.48-.968-.925a2.501 2.501 0 1 0-3.214 3.214c.446.166.855.497.925.968a.979.979 0 0 1-.276.837l-1.61 1.61a2.404 2.404 0 0 1-1.705.707 2.402 2.402 0 0 1-1.704-.706l-1.568-1.568a1.026 1.026 0 0 0-.877-.29c-.493.074-.84.504-1.02.968a2.5 2.5 0 1 1-3.237-3.237c.464-.18.894-.527.967-1.02a1.026 1.026 0 0 0-.289-.877l-1.568-1.568A2.402 2.402 0 0 1 1.998 12c0-.617.236-1.234.706-1.704L4.23 8.77c.24-.24.581-.353.917-.303.515.077.877.528 1.073 1.01a2.5 2.5 0 1 0 3.259-3.259c-.482-.196-.933-.558-1.01-1.073-.05-.336.062-.676.303-.917l1.525-1.525A2.402 2.402 0 0 1 12 1.998c.617 0 1.234.236 1.704.706l1.568 1.568c.23.23.556.338.877.29.493-.074.84-.504 1.02-.968a2.5 2.5 0 1 1 3.237 3.237c-.464.18-.894.527-.967 1.02Z"];
  }
  const size = large ? 18 : 16;
  const svg = svgNode("svg", {
    width: size, height: size, viewBox: "0 0 24 24",
    fill: "none", stroke: "currentColor", "stroke-width": "1.8",
    "stroke-linecap": "round", "stroke-linejoin": "round",
  });
  for (const d of paths) svg.append(svgNode("path", { d }));
  return h("span", { class: `plugin-logo${large ? " plugin-logo-large" : ""}`, "aria-hidden": "true" }, svg);
}

function nativePluginAction(label, action, params, messages, variant, inline) {
  const onSuccess = (result) => {
    messages.onSuccess?.(result);
    void refresh(true);
  };
  return actionButton(label, `native_plugin_${action}`, params, { ...messages, inline, onSuccess }, variant);
}

function reviewNativePlugin(source, update, chooseSource = false) {
  const title = t("审查插件权限");
  const feedback = h("div", { class: "plugin-plan-content", "aria-live": "polite" });
  const body = h("div", { class: "dialog-body plugin-plan-body" },
    h("h2", { id: "plugin-plan-title", class: "dialog-title", text: title }),
    feedback);
  const dialog = h("dialog", { class: "dialog dialog-wide", "aria-labelledby": "plugin-plan-title" }, body);
  const abort = new AbortController();
  dialog.addEventListener("close", () => { abort.abort(); dialog.remove(); }, { once: true });
  const cancel = h("button", { class: "btn btn-ghost", type: "button", text: t("取消"), onclick: () => dialog.close() });
  const controls = h("div", { class: "dialog-actions" }, cancel);
  body.append(controls);
  const load = async (value) => {
    feedback.replaceChildren(h("p", { text: t("正在检查…") }));
    controls.replaceChildren(cancel);
    try {
      const plan = await api("/api/native-plugins/plan", { method: "POST", body: { source: value, update }, signal: abort.signal });
      if (!dialog.open) return;
      if (!plan.plan_digest) throw new Error(t("授权预览缺少摘要"));
      const permissions = plan.permissions || {};
      const prior = update ? installedNativePlugin(value)?.activation : null;
      const choices = [];
      const choice = (flag, key, required) => {
        const [method, ...slot] = key.split(":");
        const retained = (flag === "grant" && (prior?.offered || prior?.accepted)?.includes(key))
          || (flag === "grant_origin" && prior?.upstream_origins?.includes(key))
          || (flag === "grant_auth_origin" && prior?.auth_origins?.includes(key))
          || (flag === "grant_credential" && prior?.credentials?.[method]?.includes(slot.join(":")));
        const check = h("input", { type: "checkbox", checked: required || retained, disabled: required || retained });
        if (!retained) choices.push({ flag, key, check });
        let label = key;
        const grantKey = flag === "grant_credential" ? method : key;
        const grant = Object.hasOwn(PLUGIN_GRANTS, grantKey) ? PLUGIN_GRANTS[grantKey][LANG === "zh" ? 1 : 0] : null;
        if ((flag === "grant" || flag === "grant_credential" || flag === "grant_scope") && grant) {
          label = `${grant} · ${key}`;
        }
        if (flag === "grant_origin") label = required ? t("必需上游：{0}", key) : t("可选上游：{0}", key);
        if (flag === "grant_auth_origin") label = t("浏览器登录：{0}", key);
        if (retained) label = t("保留已有授权 · {0}", label);
        return h("label", { class: "plugin-filter-check" }, check, label);
      };
      const scopeGroup = (key, label) => {
        if (!plan[key]?.length) return null;
        return h("section", {},
          h("h3", { text: t(label) }),
          plan[key].map((scope) => h("details", {},
            h("summary", { text: scope.scope_id }),
            h("pre", { class: "output", text: JSON.stringify(scope, null, 2) }),
            key === "removed" ? null : choice("grant_scope", scope.scope_id, scope.required))));
      };
      feedback.replaceChildren(
        h("p", { text: `${plan.id} · ${plan.version}` }),
        h("p", { class: "mono", text: plan.source }),
        h("details", {}, h("summary", { text: t("插件包与来源") }),
          h("pre", { class: "output", text: JSON.stringify(plan.artifact, null, 2) })),
        h("h3", { text: t("宿主权限") }),
        ...[
          ...(plan.requires || []).map((capability) => choice("grant", capability, true)),
          ...(plan.optional || []).map((capability) => choice("grant", capability, false)),
          ...(permissions.upstream_origins || []).map((origin) =>
            choice("grant_origin", origin, plan.required_upstream_origins?.includes(origin) ?? false)),
          ...(permissions.auth_origins || []).map((origin) => choice("grant_auth_origin", origin, false)),
          ...Object.entries(permissions.credentials || {}).flatMap(([method, keys]) =>
            keys.map((key) => choice("grant_credential", `${method}:${key}`, false))),
        ],
        h("details", {}, h("summary", { text: t("技术权限详情") }),
          h("pre", { class: "output", text: JSON.stringify(permissions, null, 2) })),
        ...[
          scopeGroup("added", "新增范围"),
          scopeGroup("retained", "保留范围"),
          scopeGroup("removed", "移除范围"),
        ].filter(Boolean));
      const approval = () => {
        const params = update ? { id: value } : { source: value };
        params.approve_plan = plan.plan_digest;
        for (const { flag, key, check } of choices) {
          if (check.checked) (params[flag] ||= []).push(key);
        }
        return params;
      };
      const inline = h("div", { class: "plugin-inline", "aria-live": "polite" });
      controls.append(nativePluginAction(update ? t("更新") : t("安装"), update ? "update" : "install", approval, {
        ok: update ? t("原生插件已更新") : t("原生插件已安装"),
        onSuccess: () => { dialog.close(); reloadPlugins(); },
        onFailure: (title, message, error) => inline.replaceChildren(pluginError(title, error, () => void load(value), message)),
      }, "btn-primary", inline));
      feedback.append(inline);
    } catch (error) {
      if (dialog.open) feedback.replaceChildren(pluginError(t("无法读取插件授权预览"), error, () => void load(value)));
    }
  };
  if (chooseSource) {
    const input = textInput("plugin-source", "", { required: true, placeholder: t("市场 ID 或插件包 URL"), "aria-label": t("市场 ID 或插件包 URL") });
    const form = h("form", {}, input, h("button", { class: "btn", type: "submit", text: title }));
    form.addEventListener("submit", (event) => {
      event.preventDefault();
      const value = input.value.trim();
      if (value) { form.remove(); void load(value); }
    });
    feedback.before(form);
  }
  document.body.append(dialog);
  dialog.showModal();
  if (!chooseSource) void load(source);
}

function nativePluginPrimary(entry, installed, inline, inDetail = false) {
  const id = installed?.id || entry.id;
  const variant = inDetail ? "plugin-main-action btn-primary" : "plugin-main-action";
  const onFailure = inDetail ? null : (title, message, error) => pluginView.cardErrors.set(id, { title, message, error });
  const locallyInstalled = pluginView.status.data ? Boolean(installed) : entry?.installed;
  const review = (label, update) => h("button", {
    class: `btn ${variant}`, type: "button", text: label, disabled: state.busy,
    onclick: () => reviewNativePlugin(id, update),
  });
  if (!locallyInstalled) {
    return review(t("安装"), false);
  }
  if (!(installed?.enabled ?? entry?.enabled)) {
    return nativePluginAction(t("启用"), "enable", { id }, { ok: t("原生插件已启用"), onFailure, onSuccess: reloadPlugins }, variant, inline);
  }
  const credentials = pluginView.credentials.get(id);
  const secrets = installed?.manifest?.settings_schema?.filter((spec) => spec.kind === "secret" && spec.required) || [];
  if (secrets.length && credentials?.loading && !credentials.data) {
    return h("button", { class: "btn plugin-main-action", type: "button", disabled: true, text: t("正在检查…") });
  }
  if (secrets.some((spec) => !credentials?.data?.includes(spec.key))) {
    return h("button", { class: `btn ${variant}`, type: "button", text: t("去配置"), onclick: () => {
      if (inDetail) focusNativePluginConfig(pluginView.detail);
      else openNativePluginDetail(id, entry, true);
    } });
  }
  if (entry?.update_available) {
    return review(t("更新"), true);
  }
  return h("button", { class: "btn plugin-main-action plugin-done", type: "button", disabled: true, text: t("已安装") });
}

function nativePluginCard(plugin, entry) {
  const open = () => openNativePluginDetail(plugin.id, entry);
  const installed = installedNativePlugin(plugin.id);
  const inline = h("div", { class: "plugin-inline", "aria-live": "polite" });
  const action = nativePluginPrimary(entry, installed, inline);
  action.addEventListener("click", (event) => {
    event.stopPropagation();
    pluginView.cardErrors.delete(plugin.id);
  });
  const error = pluginView.cardErrors.get(plugin.id);
  if (error) inline.append(pluginError(error.title, error.error, action.disabled ? null : () => action.click(), error.message));
  return h("article", {
    class: "plugin-card", role: "button", tabindex: "0", "aria-label": plugin.name, "aria-haspopup": "dialog", "data-plugin-id": plugin.id,
    onclick: (event) => { if (!event.target.closest("button")) open(); },
    onkeydown: (event) => {
      if (event.target !== event.currentTarget || !["Enter", " "].includes(event.key)) return;
      event.preventDefault();
      open();
    },
  },
  h("div", { class: "plugin-card-top" }, nativePluginLogo(plugin),
    h("div", { class: "plugin-card-who" }, h("strong", { text: plugin.name }), h("span", { text: plugin.author || plugin.manifest?.author || plugin.id })),
    action),
  h("p", { class: "plugin-summary", text: nativePluginDescription(plugin) }),
  h("div", { class: "plugin-metadata" }, pluginView.tab === "installed" && installed
    ? h("span", { class: `badge plugin-chip${installed.enabled ? " badge-ok" : ""}`, text: installed.enabled ? t("已启用") : t("已停用") }) : null,
    (plugin.kinds || []).map((kind) => h("span", { class: "badge plugin-chip", text: t(PLUGIN_KINDS[kind] || kind) })),
    h("span", { class: "mono", text: installed?.version ?? plugin.negotiated?.version ?? plugin.version })), inline);
}

function nativePluginHealth(records) {
  if (!records.length) return null;
  const columns = [t("探测目标"), t("状态"), t("插件"), t("摘要")];
  const rows = records.map((item) => h("tr", null,
    h("td", { class: "mono", text: `${item.provider_id}/${item.model_id}` }),
    h("td", null, h("span", { class: nativeBadgeClass(item.status === "healthy" ? "success" : "danger"), text: item.status })),
    h("td", { text: item.plugin_id }), h("td", { text: item.summary })));
  const table = h("table", { class: "np-table" },
    h("thead", null, h("tr", null, columns.map((label) => h("th", { scope: "col", text: label })))),
    h("tbody", null, rows));
  return card(t("模型健康与降智监控"), null, h("div", { class: "np-table-wrap" }, table), null, "card-flush");
}

function renderNativePluginResults() {
  const { status, market, search, query, kind, uninstalled, tab } = pluginView;
  const entries = new Map((market.data?.plugins || []).map((entry) => [entry.id, entry]));
  for (const entry of search?.data?.plugins || []) entries.set(entry.id, entry);
  const statusError = status.error ? pluginError(t("无法读取原生插件状态"), status.error, loadNativePluginStatus) : null;
  if (tab === "installed") {
    if (!status.data) return [statusError || pluginSkeleton()];
    const plugins = status.data.plugins || [];
    return [statusError, plugins.length
      ? h("div", { class: "plugin-grid" }, plugins.map((plugin) => nativePluginCard(plugin, entries.get(plugin.id))))
      : emptyState(t("尚未安装插件"), t("在市场中查找可安装的插件。"), h("button", {
        class: "btn btn-tinted", type: "button", text: t("浏览市场"), onclick: () => selectPluginTab("discover"),
      })), nativePluginHealth(status.data.health || [])];
  }

  const terms = query.trim().toLowerCase().split(/\s+/).filter(Boolean);
  const matches = [...entries.values()].filter((entry) => {
    const text = [entry.id, entry.name, entry.author, entry.description, entry.description_zh].join(" ").toLowerCase();
    const installed = status.data ? Boolean(installedNativePlugin(entry.id)) : entry.installed;
    return (!uninstalled || !installed) && terms.every((term) => text.includes(term));
  });
  const shelves = [];
  for (const [id, label, kinds] of PLUGIN_GROUPS) {
    if (kind && kind !== id) continue;
    const plugins = matches.filter((entry) => {
      if (kind && kinds.length) return kinds.some((k) => entry.kinds?.includes(k));
      const primary = PLUGIN_GROUPS.find(([, , list]) => list.some((k) => entry.kinds?.includes(k)));
      return (primary?.[0] || "other") === id;
    });
    if (plugins.length) shelves.push(h("section", { class: "plugin-shelf", "aria-label": t(label) },
      h("h2", { text: t(label) }), h("div", { class: "plugin-grid" }, plugins.map((entry) => nativePluginCard(entry, entry)))));
  }
  const marketError = market.error ? pluginError(t("无法搜索 Mixin 插件市场"), market.error, reloadPlugins) : null;
  const searchError = search?.error ? pluginError(t("无法搜索 Mixin 插件市场"), search.error, () => searchNativePlugins(0)) : null;
  const pending = search?.loading || market.loading || !market.data && !market.error;
  if (!shelves.length && pending) shelves.push(pluginSkeleton());
  if (!shelves.length && !marketError && !searchError) {
    const filtered = terms.length || kind || uninstalled;
    shelves.push(emptyState(t("没有找到匹配的插件"), filtered ? t("没有插件符合当前搜索与筛选条件。") : t("当前市场没有可显示的插件。"),
      filtered ? h("button", { class: "btn btn-tinted", type: "button", text: t("显示全部"), onclick: () => {
        pluginView.query = "";
        pluginView.kind = "";
        pluginView.uninstalled = false;
        $("#plugin-search").value = "";
        $("#plugin-kind").value = "";
        $("#plugin-uninstalled").checked = false;
        searchNativePlugins();
        $("#plugin-search").focus();
      } }) : null));
  }
  return [statusError, marketError, searchError, ...shelves].filter(Boolean);
}

function updateNativePluginPage() {
  const results = $("#plugin-results");
  if (!results) return;
  pluginView.pagePending = state.busy;
  if (state.busy) return;
  const focused = document.activeElement?.closest("[data-plugin-id]");
  const { tab, status, market, search } = pluginView;
  const count = $("#plugin-installed-count");
  count.textContent = String(status.data?.plugins?.length ?? 0);
  count.hidden = !status.data;
  $("#plugin-filters").hidden = tab !== "discover";
  results.setAttribute("aria-busy", String(Boolean(tab === "installed" ? status.loading : market.loading || search?.loading)));
  results.replaceChildren(...renderNativePluginResults().filter(Boolean));
  if (focused && !focused.isConnected) {
    $(`[data-plugin-id="${CSS.escape(focused.dataset.pluginId)}"]`, results)?.focus({ preventScroll: true });
  }
}

function selectPluginTab(tab) {
  pluginView.tab = tab;
  const tabs = $("#plugin-tabs");
  markPressed(tabs, tabs.querySelectorAll("button")[tab === "discover" ? 0 : 1]);
  updateNativePluginPage();
}

RENDERERS.plugins = () => {
  const tabs = segmented([["discover", t("发现")], ["installed", t("已安装")]], pluginView.tab, selectPluginTab, t("插件页面"));
  tabs.id = "plugin-tabs";
  const count = pluginView.status.data?.plugins?.length;
  tabs.lastElementChild.append(h("span", { class: "badge plugin-chip", id: "plugin-installed-count", hidden: count === undefined, text: count }));
  const search = textInput("q", pluginView.query, { id: "plugin-search", type: "search", maxlength: 256, placeholder: t("搜索插件"), "aria-label": t("搜索插件") });
  const searchChanged = () => {
    pluginView.query = search.value;
    if (pluginView.tab !== "discover") selectPluginTab("discover");
    searchNativePlugins();
  };
  search.addEventListener("input", searchChanged);
  search.addEventListener("keydown", (event) => {
    if (event.key !== "Escape" || !search.value) return;
    event.preventDefault();
    search.value = "";
    searchChanged();
  });
  const kinds = h("select", { class: "select", id: "plugin-kind", "aria-label": t("插件类型"), onchange: (event) => {
    pluginView.kind = event.currentTarget.value;
    updateNativePluginPage();
  } }, [["", "全部类型"], ...PLUGIN_GROUPS].map(([key, label]) => h("option", { value: key, selected: key === pluginView.kind, text: t(label) })));
  const uninstalled = h("label", { class: "plugin-filter-check" }, h("input", { id: "plugin-uninstalled", type: "checkbox", checked: pluginView.uninstalled, onchange: (event) => {
    pluginView.uninstalled = event.currentTarget.checked;
    updateNativePluginPage();
  } }), t("仅未安装"));
  return h("section", { class: "plugin-page" },
    h("div", { class: "plugin-toolbar" }, tabs, search,
      h("button", { class: "btn", type: "button", text: t("从来源安装"), onclick: () => reviewNativePlugin("", false, true) })),
    h("div", { id: "plugin-filters", class: "plugin-filters", hidden: pluginView.tab !== "discover" }, kinds, uninstalled),
    h("div", { id: "plugin-results", class: "plugin-results", "aria-live": "polite" }, renderNativePluginResults()));
};

function nativeBadgeClass(tone) {
  if (tone === "danger" || tone === "warning") return "badge np-badge-danger";
  if (tone === "primary" || tone === "success") return "badge np-badge-primary";
  return "badge";
}

function renderUiBlocks(view) {
  if (!view) return [];
  const nodes = [];
  if (Array.isArray(view.badges) && view.badges.length) {
    nodes.push(h("div", { class: "np-badges" },
      view.badges.map((b) => h("span", { class: nativeBadgeClass(b.tone), text: pluginText(b.label) }))));
  }
  for (const block of view.blocks || []) {
    if (block.type === "notice") {
      nodes.push(h("div", { class: "notice", role: "status" },
        h("div", null, h("strong", { text: pluginText(block.title) }), h("p", { class: "card-note", text: pluginText(block.message) }))));
    } else if (block.type === "summary_cards") {
      nodes.push(h("div", { class: "np-stat-grid" },
        (block.cards || []).map((c) => h("div", { class: "np-stat-card" },
          h("div", { class: "np-stat-label", text: pluginText(c.label) }),
          h("div", { class: "np-stat-value", text: pluginText(c.value) }),
          c.sublabel ? h("div", { class: "np-stat-sub", text: pluginText(c.sublabel) }) : null))));
    } else if (block.type === "progress_list") {
      nodes.push(card(pluginText(block.title), null, h("div", { class: "np-progress-list" },
        (block.items || []).map((it) => h("div", null,
          h("div", { class: "np-progress-head" }, h("span", { text: pluginText(it.label) }), h("span", { class: "mono", text: pluginText(it.value_text) })),
          h("progress", { class: "np-progress", value: String(Math.max(0, Math.min(1, Number(it.ratio || 0)))), max: "1" }),
          it.detail ? h("div", { class: "np-stat-sub", text: pluginText(it.detail) }) : null))), null, "card-flush"));
    } else if (block.type === "table") {
      nodes.push(card(pluginText(block.title), null, h("div", { class: "np-table-wrap" },
        h("table", { class: "np-table" },
          h("thead", null, h("tr", null, (block.columns || []).map((col) => h("th", { text: pluginText(col) })))),
          h("tbody", null, (block.rows || []).map((row) => h("tr", null, row.map((cell) => h("td", { text: pluginText(String(cell)) }))))))), null, "card-flush"));
    } else if (block.type === "key_values") {
      nodes.push(card(pluginText(block.title), null, h("dl", { class: "kv np-table-wrap" },
        (block.items || []).flatMap((kv) => [h("dt", { text: pluginText(kv.key) }), h("dd", { class: "mono", text: pluginText(kv.value) })])), null, "card-flush"));
    } else if (block.type === "badges") {
      nodes.push(card(pluginText(block.title), null, h("div", { class: "np-badges" },
        (block.items || []).map((b) => h("span", { class: nativeBadgeClass(b.tone), text: pluginText(b.label) }))), null, "card-flush"));
    } else if (block.type === "text") {
      nodes.push(card(pluginText(block.title || ""), null, h("div", { class: "np-text-block", text: pluginText(block.body || "") }), null, "card-flush"));
    }
  }
  return nodes;
}

function nativeSlot(slot, providerId, modelId) {
  const host = h("div", { "data-native-slot": slot, hidden: true });
  const target = modelId ? { provider_id: providerId, model_id: modelId } : null;
  const show = () => {
    const plugins = (pluginView.status.data?.plugins || []).filter((plugin) =>
      plugin.enabled && !plugin.unavailable_optional?.["ui.view@1"] && plugin.manifest?.ui?.slots?.includes(slot)
      && (!providerId || plugin.manifest.schema_version === 2));
    host.hidden = !plugins.length;
    const load = async (parent) => {
      const loading = h("span", { class: "card-note", text: t("正在检查…") });
      parent.replaceChildren(loading);
      for (const plugin of plugins) {
        if (!host.isConnected) return;
        const section = h("section", { "aria-label": plugin.name });
        try {
          const params = new URLSearchParams({ slot, locale: document.documentElement.lang });
          if (providerId) params.set("provider", providerId);
          if (modelId) params.set("model", modelId);
          const view = await api(`/api/native-plugins/${encodeURIComponent(plugin.id)}/view?${params}`);
          section.append(...renderUiBlocks(view));
          if (target) {
            const actions = nativePluginCommands(plugin, null, target);
            if (actions) section.append(actions);
          }
        } catch (error) {
          if (error.status === 401) break;
          section.append(pluginError(t("无法读取插件详情"), error));
        }
        if (section.childElementCount) parent.append(section);
      }
      loading.remove();
    };
    host.replaceChildren();
    if (!plugins.length) return;
    if (target) {
      const body = h("div", {});
      const detail = h("details", {}, h("summary", { text: t("插件") }), body);
      detail.addEventListener("toggle", () => {
        if (detail.open && !body.hasChildNodes()) void load(body);
      });
      host.append(detail);
    } else {
      // The caller attaches the returned node synchronously; don't start work for detached views.
      queueMicrotask(() => { if (host.isConnected) void load(host); });
    }
  };
  host.refreshPluginSlot = show;
  if (!pluginView.status.data && !pluginView.status.loading && !pluginView.status.error) void loadNativePluginStatus();
  show();
  return host;
}

function openNativePluginDetail(id, entry, configure = false) {
  const root = h("div", { class: "plugin-detail" });
  const detail = { id, entry, root, configure, origin: document.activeElement };
  pluginView.detail = detail;
  const name = installedNativePlugin(id)?.name || entry?.name || id;
  $("#sheet").classList.add("plugin-dialog");
  openSheet(name, root);
  renderNativePluginDetail(detail);
}

function refreshNativePluginDetailAction(detail) {
  const target = $(".plugin-detail-primary", detail.root);
  if (target) target.replaceChildren(nativePluginPrimary(detail.entry, detail.installed, $(".plugin-detail-feedback", detail.root), true));
}

function focusNativePluginConfig(detail) {
  const settings = $(".plugin-settings", detail.root);
  if (!settings) return;
  settings.open = true;
  settings.scrollIntoView({ block: "nearest" });
  const control = $("input:invalid, select:invalid, textarea:invalid", settings) || $("input, select, textarea", settings);
  if (!control) detail.configure = true;
  (control || $("summary", settings))?.focus({ preventScroll: true });
}

function nativePluginConfigForm(plugin, config, detail) {
  const configured = new Set(config.configured_secrets || []);
  const form = h("form", { class: "form plugin-config-form" });
  const inputs = [];
  for (const spec of plugin.manifest.settings_schema) {
    const current = config.values?.[spec.key] ?? spec.default;
    const common = { name: spec.key, required: spec.required };
    let control;
    switch (spec.kind) {
      case "boolean":
        control = h("input", { class: "switch", role: "switch", type: "checkbox", name: spec.key, checked: Boolean(current) });
        break;
      case "select":
        control = h("select", { class: "select", ...common },
          h("option", { value: "", text: t("请选择"), selected: current == null }),
          (spec.options || []).map((option) => h("option", { value: option.value, text: pluginText(option.label), selected: current === option.value })));
        break;
      case "secret":
        control = textInput(spec.key, "", { type: "password", autocomplete: "new-password", required: spec.required && !configured.has(spec.key),
          placeholder: configured.has(spec.key) ? t("已配置密钥（留空保持不变）") : pluginText(spec.placeholder) });
        break;
      case "string_list":
        control = h("textarea", { class: "input", rows: "3", ...common, placeholder: pluginText(spec.placeholder) || t("每行一项"),
          value: Array.isArray(current) ? current.join("\n") : "" });
        break;
      case "number":
        control = textInput(spec.key, current ?? "", { type: "number", step: "any", min: spec.min, max: spec.max,
          required: spec.required, placeholder: pluginText(spec.placeholder) });
        break;
      default:
        control = textInput(spec.key, current ?? "", { required: spec.required, placeholder: pluginText(spec.placeholder) });
    }
    inputs.push({ spec, control, initial: spec.kind === "boolean" ? control.checked : control.value });
    form.append(field(pluginText(spec.label), control, pluginText(spec.description)));
  }
  const save = h("button", { class: "btn btn-sm btn-primary", type: "submit", "data-action": "", disabled: state.busy,
    "data-action-waiting": state.busy ? "" : null, text: t("保存配置") });
  const inline = h("div", { class: "plugin-inline", "aria-live": "polite" });
  form.append(inline, h("div", { class: "form-actions" }, save));
  form.addEventListener("input", () => { detail.configDirty = true; });
  form.addEventListener("change", () => { detail.configDirty = true; });
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    const values = Object.create(null);
    const secrets = Object.create(null);
    for (const { spec, control, initial } of inputs) {
      const value = spec.kind === "boolean" ? control.checked : control.value;
      if (value === initial) continue;
      switch (spec.kind) {
        case "secret":
          if (value.trim()) secrets[spec.key] = value.trim();
          break;
        case "number": values[spec.key] = value === "" ? null : control.valueAsNumber; break;
        case "string_list": values[spec.key] = value.split(/\r?\n/).map((line) => line.trim()).filter(Boolean); break;
        default: values[spec.key] = value;
      }
    }
    const result = await runAction(save, "native_plugin_config_set", { id: plugin.id, values, secrets }, { ok: t("配置已保存"), inline });
    if (!result?.json) return;
    if (pluginView.credentials.has(plugin.id)) pluginView.credentials.set(plugin.id, { data: result.json.configured_secrets || [] });
    updateNativePluginPage();
    if (pluginView.detail !== detail || !form.isConnected) return;
    form.replaceWith(nativePluginConfigForm(plugin, result.json, detail));
    detail.configDirty = false;
    refreshNativePluginDetailAction(detail);
    if (plugin.enabled) void loadNativePluginView(detail);
  });
  return form;
}

async function loadNativePluginConfig(detail, settings) {
  const content = $(".plugin-config-content", settings);
  const plugin = detail.installed;
  content.replaceChildren(pluginSkeleton(1));
  try {
    const config = await api(`/api/native-plugins/${encodeURIComponent(detail.id)}/config`);
    if (pluginView.detail !== detail || !settings.isConnected) return;
    content.replaceChildren(nativePluginConfigForm(plugin, config, detail));
    detail.configDirty = false;
    if (pluginView.credentials.has(detail.id)) pluginView.credentials.set(detail.id, { data: config.configured_secrets || [] });
    refreshNativePluginDetailAction(detail);
    updateNativePluginPage();
    if (detail.configure && settings.open && settings.contains(document.activeElement)) focusNativePluginConfig(detail);
    detail.configure = false;
  } catch (error) {
    if (error.status !== 401 && settings.isConnected) {
      content.replaceChildren(pluginError(t("无法读取插件配置"), error, () => loadNativePluginConfig(detail, settings)));
    }
  }
}

async function loadNativePluginView(detail) {
  const target = $(".plugin-detail-view", detail.root);
  const canCheckIn = detail.installed?.activation?.accepted?.includes("auth.checkin@1");
  if (!target || (!canCheckIn && detail.installed?.unavailable_optional?.["ui.view@1"])) return;
  const request = detail.viewRequest = (detail.viewRequest || 0) + 1;
  target.replaceChildren(pluginSkeleton(1));
  try {
    const view = await api(`/api/native-plugins/${encodeURIComponent(detail.id)}/view?slot=plugin_detail&locale=${encodeURIComponent(document.documentElement.lang)}`);
    if (request === detail.viewRequest) {
      target.replaceChildren(...renderUiBlocks(view));
      detail.viewDirty = false;
    }
  } catch (error) {
    if (request === detail.viewRequest && error.status !== 401) {
      target.replaceChildren(pluginError(t("无法读取插件详情"), error, () => loadNativePluginView(detail)));
    }
  }
}

async function loadNativePluginAccounts(detail, target) {
  const plugin = detail.installed;
  const grants = plugin?.activation?.accepted || [];
  const hasCheckin = grants.includes("auth.checkin@1");
  const canRefresh = grants.includes("auth.refresh@1");
  const encoded = encodeURIComponent(detail.id);
  const selectedPurpose = detail.accountPurpose || "";
  const purpose = new URLSearchParams();
  if (selectedPurpose) purpose.set("purpose", selectedPurpose);
  const refresh = () => {
    void loadNativePluginAccounts(detail, target);
    void loadNativePluginView(detail);
  };
  try {
    const checkin = hasCheckin ? await api(`/api/native-plugins/${encoded}/checkins`) : null;
    const purposes = [...new Set(["", ...(checkin?.accounts || []).map(account => account.slot)])];
    const profiles = await api(`/api/native-plugins/${encoded}/accounts?${purpose}`).catch(error => {
      if (error.status === 401 || (!hasCheckin && !grants.includes("auth.vendor_cli@1"))) throw error;
      return { profiles: [] };
    });
    const [actionData, vendor] = await Promise.all([
      grants.includes("auth.actions@1") && profiles.profiles.length
        ? api(`/api/native-plugins/${encoded}/account-actions?${purpose}`) : null,
      grants.includes("auth.vendor_cli@1")
        ? api(`/api/native-plugins/${encoded}/vendor-cli`) : null,
    ]);
    if (!target.isConnected) return;
    const output = h("div", { "aria-live": "polite" });
    const button = (text, operation, params = {}, confirm) => nativePluginAction(text, "account", {
      id: detail.id, purpose: selectedPurpose || undefined, operation, ...params,
    }, { ok: t("操作已完成"), onSuccess: refresh, confirm }, "btn-sm", output);
    const selector = purposes.length > 1 ? h("select", {
      class: "select select-sm", "aria-label": t("账号凭据"), onchange: event => {
        detail.accountPurpose = event.target.value;
        refresh();
      },
    }, purposes.map(slot => h("option", { value: slot, selected: slot === selectedPurpose, text: slot || t("默认凭据") }))) : null;
    const entries = profiles.profiles.map(profile => h("div", { class: "row" },
      h("div", { class: "row-main" }, h("strong", { text: profile.name }),
        profile.expires_at_ms ? h("p", { text: t("到期时间 {0}", new Date(profile.expires_at_ms).toLocaleString()) }) : null),
      profile.selected ? h("span", { text: t("当前账号") }) : button(t("切换"), "use", { name: profile.name }),
      profile.selected && canRefresh ? button(t("续签"), "refresh", { purpose: selectedPurpose || undefined }) : null));
    const checkinOptions = checkin ? nativePluginCheckinOptions(detail, checkin, button) : null;
    const accountActions = (actionData?.actions || []).map(action => button(pluginText(action.label),
      "run", { action_id: action.id, confirmed: true, confirmation: action.confirmation },
      [t("执行账号操作？"), pluginText(action.confirm || action.label), t("继续")]));
    const vendorAction = vendor ? vendor.installed ? h("span", { text: t("厂商 CLI 已安装") })
      : button(t("安装厂商 CLI"), "install_vendor_cli", { confirmed: true },
        [t("安装厂商 CLI？"), t("插件会运行其厂商 CLI 安装程序。"), t("安装")]) : null;
    target.replaceChildren(card(t("账户与签到"), null, h("div", { class: "form plugin-accounts" }, selector, ...entries,
      checkinOptions, ...accountActions, vendorAction, output)));
  } catch (error) {
    if (error.status !== 401 && target.isConnected) {
      target.replaceChildren(pluginError(t("无法读取插件账户"), error, refresh));
    }
  }
}

function nativePluginCheckinOptions(detail, checkin, button) {
  const time = h("input", { class: "input", type: "time", value: checkin.schedule?.time || "", "aria-label": t("签到时刻") });
  const zone = h("input", { class: "input", type: "text", value: checkin.schedule?.timezone || Intl.DateTimeFormat().resolvedOptions().timeZone,
    maxlength: "64", "aria-label": t("签到时区") });
  const status = h("div", { "aria-live": "polite" });
  const schedule = h("button", { class: "btn btn-sm", type: "button", text: t("保存签到时刻"),
    onclick: event => void runAction(event.currentTarget, "native_plugin_account", {
      id: detail.id, operation: "schedule", at: time.value, timezone: zone.value,
    }, { ok: t("操作已完成"), inline: status }).then(result => {
      const target = $(".plugin-detail-accounts", detail.root);
      if (result && target) void loadNativePluginAccounts(detail, target);
    }) });
  return h("div", {},
    h("p", { text: checkin.auto_checkin ? t("自动签到已开启") : t("自动签到已关闭") }),
    h("div", { class: "card-actions" }, time, zone, schedule, checkin.schedule ? button(t("清除签到时刻"), "clear_schedule") : null), status,
    ...(checkin.accounts || []).map(account => h("div", { class: "row" },
      h("span", { class: "row-main", text: [account.slot, account.outcome].filter(Boolean).join(" · ") }),
      button(account.enabled ? t("暂停签到") : t("恢复签到"),
        account.enabled ? "disable_checkin" : "enable_checkin", { purpose: account.slot }))));
}

// A plugin page writes the same non-secret options the detail sheet shows.
// Refresh that one open detail after a successful save, but leave any region
// the user has edited (unsaved config form or ui.view inputs) untouched.
function refreshNativePluginDetailAfterPageOptions(pluginId) {
  const detail = pluginView.detail;
  if (!detail || detail.id !== pluginId) return;
  const settings = $(".plugin-settings", detail.root);
  if (settings && !detail.configDirty) void loadNativePluginConfig(detail, settings);
  if (!detail.viewDirty) void loadNativePluginView(detail);
}

function nativePluginCommands(plugin, detail, target = null) {
  const inline = h("div", { class: "plugin-inline", "aria-live": "polite" });
  const output = h("div", { class: "plugin-command-output", "aria-live": "polite" });
  const showResult = (result) => {
    output.replaceChildren();
    if (result?.message) output.append(h("p", { class: "card-note", text: pluginText(result.message) }));
    if (result?.data != null) output.append(h("pre", { class: "output", text: JSON.stringify(result.data, null, 2) }));
    if (!detail) return;
    if (result?.view) {
      detail.viewRequest = (detail.viewRequest || 0) + 1;
      $(".plugin-detail-view", detail.root)?.replaceChildren(...renderUiBlocks(result.view));
    } else {
      void loadNativePluginView(detail);
    }
    void loadNativePluginStatus();
  };
  const actions = (plugin.manifest.ui?.actions || []).filter((action) => detail || action.requires_target_model);
  const targetChoices = (state.snapshot?.providers || []).filter((provider) => provider.enabled)
    .flatMap((provider) => (provider.selected_models || []).map((model) => ({
      provider_id: provider.id, model_id: model, name: `${providerName(provider)} / ${model}`,
    })));
  const commands = actions.map((action) => {
    const properties = action.input_schema?.properties || {};
    const inputs = Object.entries(properties).map(([key, spec]) => {
      const control = spec.type === "boolean" ? h("select", { class: "select" },
        ["", "true", "false"].map((value) => h("option", { value, text: value || "–" }))) :
        h("input", { class: "input", type: spec.type === "string" ? "text" : "number", step: spec.type === "integer" ? "1" : "any" });
      return { key, spec, control };
    });
    const targetSelect = action.requires_target_model && !target
      ? h("select", { class: "select", "aria-label": t("选择操作目标") },
        targetChoices.map((choice, index) => h("option", { value: String(index), text: choice.name })))
      : null;
    const button = nativePluginAction(pluginText(action.label), "action", () => {
      const params = Object.create(null);
      for (const { key, spec, control } of inputs) {
        if (control.value === "") continue;
        params[key] = spec.type === "boolean" ? control.value === "true" :
          spec.type === "string" ? control.value : control.valueAsNumber;
      }
      if (action.requires_target_model) {
        const { provider_id, model_id } = target || targetChoices[Number(targetSelect.value)];
        params.target = { provider_id, model_id };
      }
      return { id: plugin.id, action_id: action.id, params, confirmed: action.dangerous === true };
    }, { ok: t("操作完成"), onSuccess: showResult,
      confirm: action.dangerous ? ({ params }) => {
        const description = pluginText(action.description) || plugin.name;
        const target = params.target;
        return [t("执行 {0}？", pluginText(action.label)),
          target ? `${description}\n${target.provider_id} / ${target.model_id}` : description, pluginText(action.label)];
      } : null,
    }, action.dangerous ? "btn-sm btn-danger" : "btn-sm", inline);
    if (targetSelect && !targetChoices.length) return null;
    return inputs.length || targetSelect ? h("div", { class: "np-probe-form" }, targetSelect, inputs.map(({key,control}) =>
      h("label", {}, `${key}${action.input_schema.required?.includes(key) ? " *" : ""}`, control)), button) : button;
  });
  if (detail && plugin.manifest.capabilities?.probe?.enabled) {
    const targets = (state.snapshot?.providers || []).filter((provider) => provider.enabled)
      .flatMap((provider) => (provider.selected_models || []).map((model) => ({ provider: provider.id, model, name: `${providerName(provider)} / ${model}` })));
    const select = h("select", { class: "select", "aria-label": t("选择探测目标") },
      targets.map((target, index) => h("option", { value: String(index), text: target.name })));
    const run = nativePluginAction(t("运行探测"), "probe", () => {
      const { provider, model } = targets[Number(select.value)];
      return { id: plugin.id, provider, model };
    }, { ok: t("探测完成"), onSuccess: showResult }, "btn-sm", inline);
    if (!targets.length) {
      run.disabled = true;
      run.removeAttribute("data-action-waiting");
    }
    commands.push(h("div", { class: "np-probe-form" }, targets.length ? select : h("p", { class: "card-note", text: t("暂无可探测的模型") }), run));
  }
  return commands.length ? h("section", { class: "plugin-detail-section" },
    h("h3", { text: t("插件操作") }), h("div", { class: "card-actions" }, commands), inline, output) : null;
}

function renderNativePluginDetail(detail) {
  const installed = detail.installed = installedNativePlugin(detail.id);
  const listing = detail.entry;
  const plugin = installed || listing;
  if (!plugin) {
    detail.root.replaceChildren(emptyState(t("插件已卸载")));
    return;
  }
  const pageSlot = h("div", { class: "plugin-detail-page" });
  detail.pageSlot = pageSlot;
  detail.page = null;
  detail.pageRequest = (detail.pageRequest || 0) + 1;
  detail.configDirty = false;
  detail.viewDirty = false;
  const pageRequest = detail.pageRequest;
  const manifest = installed?.manifest;
  const inline = h("div", { class: "plugin-inline plugin-detail-feedback", "aria-live": "polite" });
  const settings = manifest?.settings_schema?.length ? h("details", { class: "plugin-settings", open: detail.configure },
    h("summary", { text: t("配置") }), h("div", { class: "plugin-config-content" })) : null;
  const runtime = plugin.runtime === "declarative" ? t("声明式（零子进程）") : "Node.js · stdio";
  const availableVersion = listing?.negotiated?.version ?? listing?.version;
  const metadata = [[installed ? t("已安装版本") : t("版本"), installed?.version ?? availableVersion],
    [t("市场版本"), installed && installed.version !== availableVersion ? availableVersion : null], [t("运行时"), runtime],
    [t("插件类型"), (plugin.kinds || []).map((kind) => t(PLUGIN_KINDS[kind] || kind)).join(" · ")]];
  const homepage = manifest?.homepage || listing?.homepage;
  if (homepage && /^https?:\/\//i.test(homepage)) {
    metadata.push([t("主页"), h("a", { href: homepage, target: "_blank", rel: "noopener noreferrer", text: homepage })]);
  }
  const readme = listing?.readme || manifest?.readme;
  const footer = installed ? h("footer", { class: "plugin-detail-footer" },
    h("button", { class: "btn btn-sm", type: "button", text: t("检查更新与授权"), onclick: () => reviewNativePlugin(detail.id, true) }),
    installed.enabled ? nativePluginAction(t("停用插件"), "disable", { id: detail.id }, { ok: t("原生插件已停用"), onSuccess: reloadPlugins }, "btn-sm", inline)
      : nativePluginAction(t("启用"), "enable", { id: detail.id }, { ok: t("原生插件已启用"), onSuccess: reloadPlugins }, "btn-sm", inline),
    installed.enabled && installed.mixin_provider_id ? nativePluginAction(t("同步模型"), "sync", { id: detail.id }, { ok: t("插件模型已同步") }, "btn-sm", inline) : null,
    nativePluginAction(t("卸载"), "remove", { id: detail.id }, {
      ok: t("原生插件已卸载"), onSuccess: () => { closeSheet(); reloadPlugins(); },
      confirm: [t("卸载 {0}？", plugin.name), t("卸载会移除插件及其关联服务商。"), t("卸载")],
    }, "btn-sm btn-danger", inline)) : null;
  const content = [
    h("div", { class: "plugin-detail-hero" }, nativePluginLogo(plugin, true),
      h("div", { class: "plugin-card-who" }, h("strong", { text: plugin.name }), h("span", { text: [manifest?.author || listing?.author, plugin.id].filter(Boolean).join(" · ") })),
      h("div", { class: "plugin-detail-primary" })),
    h("p", { class: "plugin-detail-description", text: nativePluginDescription(plugin) }),
    pageSlot,
    h("dl", { class: "plugin-facts" }, metadata.filter(([, value]) => value).map(([label, value]) => h("div", null, h("dt", { text: label }), h("dd", null, value)))),
    readme ? h("section", { class: "plugin-detail-section" }, h("h3", { text: "README" }), h("p", { class: "plugin-readme", text: readme })) : null,
    settings,
    installed?.enabled && installed.activation?.accepted?.some(grant =>
      ["auth.checkin@1", "auth.refresh@1", "auth.interactive@1", "auth.import@1", "auth.calls@1", "auth.browser@1", "auth.actions@1", "auth.vendor_cli@1"].includes(grant))
      ? h("div", { class: "plugin-detail-accounts" }) : null,
    ...(installed?.enabled ? [h("div", {
      class: "plugin-detail-view",
      oninput: () => { detail.viewDirty = true; },
      onchange: () => { detail.viewDirty = true; },
    }), nativePluginCommands(installed, detail)] : []),
    inline, footer];
  detail.root.replaceChildren(...content.filter(Boolean));
  refreshNativePluginDetailAction(detail);
  // Probe `plugin page` for every enabled plugin: a plugin without a granted
  // page makes the probe fail, and the slot stays empty (no separate status
  // field tells the panel which plugins have a page).
  if (installed?.enabled) void loadNativePluginPage(detail, pageSlot, pageRequest);
  if (settings) {
    void loadNativePluginConfig(detail, settings);
    if (detail.configure) focusNativePluginConfig(detail);
  }
  if (installed?.enabled) void loadNativePluginView(detail);
  const accounts = $(".plugin-detail-accounts", detail.root);
  if (accounts) void loadNativePluginAccounts(detail, accounts);
}

// ---------- Plugin pages ----------

// A plugin page is third-party content: it only ever runs in an opaque-origin
// iframe (`sandbox="allow-scripts"`, no allow-same-origin) served from the
// first-party shell `/plugin-page.html`. The panel never puts page markup in
// its own DOM and never gives the frame the bearer token; page data arrives
// over a MessagePort after a source-checked `mixin:hello` handshake, and every
// page request is re-authorized here and by the CLI routes. A second iframe
// load is treated as navigation and revokes the channel; clipboard writes
// also require confirmation in the trusted parent document.
const PLUGIN_PAGE_MAX_HTML = 4 * 1024 * 1024;
const PLUGIN_PAGE_MAX_ASSET = 2 * 1024 * 1024;
const PLUGIN_PAGE_MAX_ASSETS = 64;
const PLUGIN_PAGE_MAX_COPY = 200000;
const PLUGIN_PAGE_MAX_PNG = 16 * 1024 * 1024;
const PLUGIN_PAGE_OPEN_DELAY_MS = 1500;
const PLUGIN_PAGE_READ_CAPABILITIES = new Map([
  ["usage:summary", "host.read.usage_summary@1"],
  ["usage:day", "host.read.usage_day@1"],
  ["providers:list", "host.read.providers_list@1"],
]);
const PLUGIN_PAGE_IFRAME_ALLOW =
  "accelerometer 'none'; autoplay 'none'; bluetooth 'none'; camera 'none'; display-capture 'none'; " +
  "encrypted-media 'none'; geolocation 'none'; gyroscope 'none'; microphone 'none'; midi 'none'; " +
  "payment 'none'; picture-in-picture 'none'; publickey-credentials-get 'none'; screen-wake-lock 'none'; " +
  "serial 'none'; usb 'none'; xr-spatial-tracking 'none'";

const pluginPageView = {
  dialog: null, iframe: null, port: null, doc: null,
  id: "", title: "", revision: "", permissions: [], options: {},
  busy: false, errorShown: false, origin: null,
  onMessage: null, onFrameLoad: null, themeQuery: null, onTheme: null, onVisibility: null,
  shellLoaded: false, pendingHello: false, navigated: false,
};
const pluginWindowParts = { pages: [], panels: [], request: 0, loadedAt: 0 };
const livePluginPanels = new Set();
const pluginPageOptionWrites = new Map();
const pluginPageKey = /^[a-z0-9_-]{1,64}$/;

function drawPluginPageNav() {
  const list = $("#nav-list");
  if (!list) return;
  for (const node of list.querySelectorAll("[data-plugin-page-nav]")) node.remove();
  for (const entry of pluginWindowParts.pages) {
    if (entry.replaces) continue;
    list.append(h("li", { "data-plugin-page-nav": "" }, h("button", {
      class: "nav-item", type: "button", text: entry.title, onclick: () => void openPluginPage(entry.id),
    })));
  }
}

async function loadPluginWindowParts(skipReplacement = false) {
  pluginWindowParts.loadedAt = performance.now();
  const request = ++pluginWindowParts.request;
  try {
    const data = await api("/api/plugin-pages");
    if (request !== pluginWindowParts.request) return;
    const pages = (data.pages || []).filter((entry) => pluginPageKey.test(entry.id));
    const panels = (data.panels || []).filter((entry) => pluginPageKey.test(entry.id) && pluginPageKey.test(entry.panel));
    const changed = !sameSnapshot(pluginWindowParts.pages, pages) || !sameSnapshot(pluginWindowParts.panels, panels);
    pluginWindowParts.pages = pages;
    pluginWindowParts.panels = panels;
    const view = pluginPageView;
    if (view.dialog?.open && !pluginWindowParts.pages.some((entry) => entry.id === view.id && entry.revision === view.revision)) view.dialog.close();
    if (changed) {
      drawPluginPageNav();
      if (["apps", "usage", "advanced", "providers"].includes(state.page)) render({ animate: false });
      const replacement = pages.find((entry) => entry.replaces === state.page);
      if (!skipReplacement && replacement && !view.dialog?.open) void openPluginPage(replacement.id);
    }
  } catch { /* Keep the last observed registry if the host is temporarily unavailable. */ }
}

function pluginPanelSlot(slot, provider) {
  const matches = pluginWindowParts.panels.filter((panel) => panel.slot === slot &&
    (!provider || !panel.provider || [provider.id, provider.native_plugin_id].includes(panel.provider) || provider.native_plugin_id === panel.id));
  if (!matches.length) return null;
  return h("section", { class: "plugin-inline-panels" }, ...matches.map((panel) => {
    const mount = h("div", { class: "plugin-inline-panel" });
    const observer = new IntersectionObserver((entries) => {
      if (!entries.some((entry) => entry.isIntersecting) || !mount.isConnected) return;
      observer.disconnect();
      void mountPluginPanel(mount, panel, provider);
    });
    observer.observe(mount);
    return mount;
  }));
}

async function mountPluginPanel(mount, panel, provider) {
  try {
    const query = new URLSearchParams({ panel: panel.panel });
    const doc = cleanPluginPageDoc(await api(`/api/native-plugins/${encodeURIComponent(panel.id)}/page/panel?${query}`));
    if (!mount.isConnected || doc.revision !== panel.revision) return;
    const iframe = h("iframe", {
      class: "plugin-inline-frame", title: doc.title, sandbox: "allow-scripts",
      referrerpolicy: "no-referrer", allow: PLUGIN_PAGE_IFRAME_ALLOW, height: "160",
    });
    const view = {
      doc, iframe, id: doc.id, panel: panel.panel, revision: doc.revision,
      options: { ...doc.options }, permissions: [...doc.permissions], lastOpenAt: -Infinity,
      context: provider ? { provider: { id: provider.id, name: provider.name || provider.display_name || provider.id } } : {},
    };
    view.close = () => {
      window.removeEventListener("message", onMessage);
      view.port?.close();
      view.port = null;
      livePluginPanels.delete(view);
    };
    const onMessage = (event) => {
      if (event.source !== iframe.contentWindow || event.origin !== "null" || event.data?.type !== "mixin:hello") return;
      view.pendingHello = true;
      startPluginPageChannel(view);
    };
    iframe.addEventListener("load", () => {
      if (view.shellLoaded) { view.close(); mount.replaceChildren(); return; }
      view.shellLoaded = true;
      if (view.pendingHello) startPluginPageChannel(view);
    });
    window.addEventListener("message", onMessage);
    livePluginPanels.add(view);
    iframe.src = "/plugin-page.html";
    mount.replaceChildren(iframe);
  } catch {
    if (mount.isConnected) mount.replaceChildren(h("p", { text: t("无法打开插件页面"), role: "alert" }));
  }
}

function onPluginPanelPortMessage(view, message) {
  if (!message || typeof message !== "object" || !view.iframe.isConnected) return;
  if (message.type === "mixin:request") void handlePluginPageRequest(message, view);
  if (message.type === "mixin:size" && Number.isFinite(message.height)) {
    view.iframe.height = String(Math.min(2400, Math.max(0, Math.ceil(message.height))));
  }
  if (message.type === "mixin:pageError") {
    view.iframe.replaceWith(h("p", { text: t("无法打开插件页面"), role: "alert" }));
    view.close();
  }
}

function pluginRowActionButtons(menu, id, name) {
  return pluginWindowParts.pages.flatMap((page) => (page.actions || [])
    .filter((action) => action.menu === menu)
    .map((action) => h("button", {
      class: "btn btn-sm btn-ghost", type: "button", text: action.title,
      onclick: () => void openPluginPage(page.id, { id: action.id, [menu]: { id, name } }),
    })));
}

function panelThemeSnapshot() {
  const css = getComputedStyle(document.documentElement);
  const readToken = (name) => css.getPropertyValue(`--${name}`).trim();
  const tokens = Object.fromEntries(Object.entries({
    bg: "c-base", card: "material-solid", pane: "material-solid", fg: "c-ink",
    "fg-2": "ink-90", muted: "ink-64", faint: "ink-54", line: "ink-16",
    accent: "c-accent", "accent-soft": "accent-12", "accent-fg": "on-accent",
    green: "c-ok", red: "c-alert", amber: "c-warn", font: "font-sans", code: "font-mono",
  }).map(([name, property]) => [name, readToken(property)]));
  return {
    dark: window.matchMedia("(prefers-color-scheme: dark)").matches,
    lang: LANG === "zh" ? "zh" : "en",
    locale: LANG === "zh" ? "zh-CN" : "en",
    tokens,
    wall: false,
  };
}

function cleanPluginPageDoc(raw) {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) throw new Error(t("插件页面数据无效"));
  const assets = (value) => {
    if (value === undefined || value === null) return [];
    if (!Array.isArray(value) || value.length > PLUGIN_PAGE_MAX_ASSETS) throw new Error(t("插件页面数据无效"));
    return value.map((item) => {
      if (typeof item !== "string" || item.length > PLUGIN_PAGE_MAX_ASSET) throw new Error(t("插件页面资源过大"));
      return item;
    });
  };
  if (typeof raw.html !== "string" || raw.html.length > PLUGIN_PAGE_MAX_HTML) throw new Error(t("插件页面内容过大"));
  if (typeof raw.revision !== "string" || !/^[A-Za-z0-9:_-]{1,128}$/.test(raw.revision)) throw new Error(t("插件页面数据无效"));
  const options = raw.options && typeof raw.options === "object" && !Array.isArray(raw.options) ? raw.options : {};
  return {
    id: typeof raw.id === "string" ? raw.id : "",
    title: typeof raw.title === "string" ? raw.title.slice(0, 200) : "",
    html: raw.html,
    styles: assets(raw.styles),
    scripts: assets(raw.scripts),
    options: structuredClone(options),
    revision: raw.revision,
    permissions: Array.isArray(raw.permissions) ? raw.permissions.filter((item) => typeof item === "string") : [],
    actions: Array.isArray(raw.actions) ? raw.actions : [],
    service: Array.isArray(raw.service) ? raw.service : [],
  };
}

async function loadNativePluginPage(detail, slot, request) {
  try {
    const page = await api(`/api/native-plugins/${encodeURIComponent(detail.id)}/page`);
    if (pluginView.detail !== detail || detail.pageRequest !== request || !slot.isConnected) return;
    const doc = cleanPluginPageDoc(page);
    detail.page = doc;
    slot.replaceChildren(h("button", {
      class: "btn btn-sm btn-primary", type: "button", text: t("打开页面"),
      onclick: () => { void openPluginPage(detail.id); },
    }));
  } catch (error) {
    if (error.status !== 401 && detail.pageRequest === request) slot.replaceChildren();
  }
}

async function openPluginPage(id, action) {
  let doc;
  try {
    doc = cleanPluginPageDoc(await api(`/api/native-plugins/${encodeURIComponent(id)}/page`));
  } catch (error) {
    if (error.status !== 401) toast("bad", t("无法打开插件页面"), error.message, error);
    return;
  }
  showPluginPage(doc, action);
}

function pluginPageVisible(view = pluginPageView) {
  return (view.panel ? Boolean(view.iframe?.isConnected && view.iframe.offsetParent) : Boolean(view.dialog?.open)) &&
    !view.covered && document.visibilityState === "visible";
}

function updatePluginPageBusy() {
  const badge = $("#plugin-page-busy");
  if (badge) badge.hidden = !pluginPageView.busy;
  const frame = $("#plugin-page-frame");
  if (frame) frame.setAttribute("aria-busy", pluginPageView.busy ? "true" : "false");
}

function showPluginPage(doc, action) {
  const dialog = $("#plugin-page");
  const frame = $("#plugin-page-frame");
  if (!dialog || !frame) return;
  teardownPluginPage();
  if (dialog.open) dialog.close();
  const view = pluginPageView;
  view.dialog = dialog;
  view.doc = doc;
  view.id = doc.id;
  view.title = doc.title;
  view.revision = doc.revision;
  view.permissions = [...doc.permissions];
  view.options = { ...doc.options };
  view.busy = false;
  view.errorShown = false;
  view.origin = document.activeElement;
  view.shellLoaded = false;
  view.pendingHello = false;
  view.navigated = false;
  view.lastOpenAt = -Infinity;
  view.covered = false;
  view.action = action;
  $("#plugin-page-title").textContent = doc.title || installedNativePlugin(doc.id)?.name || t("插件页面");
  updatePluginPageBusy();

  const iframe = document.createElement("iframe");
  iframe.className = "plugin-page-iframe";
  iframe.setAttribute("sandbox", "allow-scripts");
  iframe.setAttribute("referrerpolicy", "no-referrer");
  iframe.setAttribute("allow", PLUGIN_PAGE_IFRAME_ALLOW);
  iframe.setAttribute("title", t("插件页面"));
  view.iframe = iframe;
  view.onMessage = (event) => onPluginPageMessage(event);
  window.addEventListener("message", view.onMessage);
  view.themeQuery = window.matchMedia("(prefers-color-scheme: dark)");
  view.onTheme = () => postPluginPage({ type: "mixin:theme", theme: panelThemeSnapshot() });
  view.themeQuery.addEventListener("change", view.onTheme);
  view.onVisibility = () => postPluginPage({ type: "mixin:visibility", visible: pluginPageVisible() });
  document.addEventListener("visibilitychange", view.onVisibility);
  view.onFrameLoad = () => onPluginPageFrameLoad(iframe);
  iframe.addEventListener("load", view.onFrameLoad);
  iframe.src = "/plugin-page.html";

  frame.replaceChildren(iframe);
  pendingDialogCloses.get(dialog)?.();
  dialog.showModal();
  $("#plugin-page-close")?.focus({ preventScroll: true });
}

function teardownPluginPage() {
  const view = pluginPageView;
  if (view.onMessage) window.removeEventListener("message", view.onMessage);
  if (view.iframe && view.onFrameLoad) view.iframe.removeEventListener("load", view.onFrameLoad);
  if (view.themeQuery && view.onTheme) view.themeQuery.removeEventListener("change", view.onTheme);
  if (view.onVisibility) document.removeEventListener("visibilitychange", view.onVisibility);
  if (view.port) {
    try {
      view.port.onmessage = null;
      view.port.close();
    } catch { /* port already closed */ }
  }
  if (view.iframe) {
    view.iframe.src = "about:blank";
    view.iframe.remove();
  }
  view.dialog = null;
  view.iframe = null;
  view.port = null;
  view.doc = null;
  view.onMessage = null;
  view.onFrameLoad = null;
  view.themeQuery = null;
  view.onTheme = null;
  view.onVisibility = null;
  view.id = "";
  view.title = "";
  view.revision = "";
  view.permissions = [];
  view.options = {};
  view.busy = false;
  view.errorShown = false;
  view.shellLoaded = false;
  view.pendingHello = false;
  view.navigated = false;
  const frame = $("#plugin-page-frame");
  if (frame) {
    frame.replaceChildren();
    frame.removeAttribute("aria-busy");
  }
  updatePluginPageBusy();
}

function dropPluginPagePort() {
  const view = pluginPageView;
  if (view.port) {
    try {
      view.port.onmessage = null;
      view.port.close();
    } catch { /* port already closed */ }
  }
  view.port = null;
  view.pendingHello = false;
}

function invalidatePluginPageChannel() {
  dropPluginPagePort();
  const view = pluginPageView;
  view.navigated = true;
  view.doc = null;
  view.permissions = [];
  view.options = {};
}

function startPluginPageChannel(view = pluginPageView) {
  if (!view.iframe || !view.doc || view.port || !view.shellLoaded || view.navigated) return;
  view.pendingHello = false;
  const channel = new MessageChannel();
  view.port = channel.port1;
  view.port.onmessage = (message) => view.panel
    ? onPluginPanelPortMessage(view, message.data)
    : onPluginPagePortMessage(message.data);
  view.port.start?.();
  const init = {
    type: "mixin:init",
    page: {
      id: view.doc.id,
      title: view.doc.title,
      html: view.doc.html,
      styles: view.doc.styles,
      scripts: view.doc.scripts,
      options: { ...view.options },
      revision: view.revision,
      permissions: [...view.permissions],
      service: view.panel ? [] : view.doc.service,
      panel: Boolean(view.panel),
    },
    theme: panelThemeSnapshot(),
    context: {
      pluginId: view.id,
      title: view.title,
      revision: view.revision,
      permissions: [...view.permissions],
      visible: pluginPageVisible(view),
      ...view.context,
    },
  };
  view.iframe.contentWindow.postMessage(init, "*", [channel.port2]);
  if (view.action) view.port.postMessage({ type: "mixin:action", action: view.action });
}

function onPluginPageFrameLoad(iframe) {
  const view = pluginPageView;
  if (view.iframe !== iframe) return;
  if (!view.shellLoaded) {
    view.shellLoaded = true;
    if (view.pendingHello) startPluginPageChannel();
    return;
  }
  // A sandboxed document can navigate itself even with connect-src 'none';
  // CSP does not reliably stop that navigation. Never let the replacement
  // document inherit or reopen the page channel.
  const dialog = view.dialog;
  invalidatePluginPageChannel();
  teardownPluginPage();
  if (dialog?.open) dialog.close();
}

function onPluginPageMessage(event) {
  const view = pluginPageView;
  if (!view.iframe || event.source !== view.iframe.contentWindow) return;
  // The sandboxed frame has an opaque origin, which browsers report as "null".
  if (event.origin !== "null" || view.port || view.navigated) return;
  const data = event.data;
  if (!data || typeof data !== "object" || data.type !== "mixin:hello") return;
  if (!view.shellLoaded) {
    view.pendingHello = true;
    return;
  }
  startPluginPageChannel();
}

function onPluginPagePortMessage(message) {
  if (!message || typeof message !== "object") return;
  const view = pluginPageView;
  switch (message.type) {
    case "mixin:request":
      void handlePluginPageRequest(message);
      break;
    case "mixin:busy":
      view.busy = Boolean(message.busy);
      updatePluginPageBusy();
      break;
    case "mixin:pageError":
      if (!view.errorShown) {
        view.errorShown = true;
        toast("bad", t("插件页面脚本出错"), String(message.message || "").slice(0, 300));
      }
      break;
    default:
      break;
  }
}

function postPluginPage(message) {
  const port = pluginPageView.port;
  if (!port) return;
  try {
    port.postMessage(message);
  } catch { /* port closed */ }
}

async function copyPluginPageText(text) {
  if (navigator.clipboard?.writeText) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch { /* fall back to a temporary host textarea */ }
  }
  const area = document.createElement("textarea");
  area.value = text;
  area.setAttribute("readonly", "");
  area.className = "plugin-page-clipboard";
  document.body.append(area);
  area.select();
  let copied = false;
  try {
    copied = document.execCommand("copy");
  } catch {
    copied = false;
  }
  area.remove();
  if (!copied) throw new Error(t("无法写入剪贴板"));
  return true;
}

async function pluginPageImage(method, params, port, view) {
  const png = params.png;
  if (!(png instanceof Blob) || png.type !== "image/png" || png.size < 8 || png.size > PLUGIN_PAGE_MAX_PNG) {
    throw new Error("image must be a PNG of at most 16 MiB");
  }
  const signature = new Uint8Array(await png.slice(0, 8).arrayBuffer());
  if (signature.join(",") !== "137,80,78,71,13,10,26,10") throw new Error("invalid PNG");
  const save = method === "image.save";
  const accepted = await confirmPluginPageEffect(view, port, save ? "允许插件页面下载图片？" : "允许插件页面复制图片？");
  if (!accepted) throw new Error("image request was not confirmed");
  if (!save) {
    if (!navigator.clipboard?.write || typeof ClipboardItem !== "function") throw new Error("image clipboard is unavailable");
    await navigator.clipboard.write([new ClipboardItem({ "image/png": png })]);
    return { ok: true };
  }
  const filename = (typeof params.name === "string" ? params.name : "").slice(0, 120)
    .replace(/[<>:"/\\|?*\u0000-\u001f]/g, "-").replace(/\.png$/i, "").trim();
  const link = document.createElement("a");
  link.href = URL.createObjectURL(png);
  link.download = `${filename || "mixin"}.png`;
  link.click();
  setTimeout(() => URL.revokeObjectURL(link.href), 60000);
  return { path: "" };
}

function pluginPageUnobstructed(view = pluginPageView) {
  const page = view.dialog;
  const sheet = $("#sheet");
  return pluginPageVisible(view) && ![...document.querySelectorAll("dialog[open]")].some((dialog) =>
    dialog !== page && (view.panel || dialog !== sheet || !sheet.classList.contains("plugin-dialog")));
}

async function confirmPluginPageEffect(view, port, title, detail = "") {
  if (view.port !== port || !pluginPageUnobstructed(view)) return false;
  if (!document.hasFocus() || document.activeElement !== view.iframe || navigator.userActivation?.isActive === false) return false;
  const approved = await confirmAction(t(title), detail, t("确认"));
  return approved && view.port === port && pluginPageVisible(view);
}

async function handlePluginPageRequest(message, view = pluginPageView) {
  const port = view.port;
  if (!port) return;
  const { id, method } = message;
  if (typeof id !== "number" && typeof id !== "string") return;
  const params = message.params && typeof message.params === "object" ? message.params : {};
  const reply = (ok, value) => {
    if (view.port !== port) return;
    try {
      port.postMessage(ok
        ? { type: "mixin:result", id, ok: true, result: value }
        : { type: "mixin:result", id, ok: false, error: value });
    } catch { /* port closed */ }
  };
  const fail = (code, detail) => reply(false, { code, message: detail });
  const pluginId = view.id;
  try {
    switch (method) {
      case "options.get": {
        const query = new URLSearchParams({ revision: view.revision });
        const next = await api(`/api/native-plugins/${encodeURIComponent(pluginId)}/page/options?${query}`);
        if (view.port !== port) return;
        view.options = { ...next };
        reply(true, { ...view.options });
        break;
      }
      case "options.set": {
        if (!view.permissions.includes("ui.page.options@1")) {
          fail("capability_denied", "ui.page.options@1 is not granted");
          break;
        }
        const values = params.values;
        if (!values || typeof values !== "object" || Array.isArray(values)) {
          fail("invalid_arguments", "options must be an object");
          break;
        }
        const keys = Object.keys(values);
        if (keys.length === 0 || keys.length > 64) {
          fail("invalid_arguments", "plugin options must contain 1 to 64 keys");
          break;
        }
        const now = performance.now();
        if (now - (pluginPageOptionWrites.get(pluginId) ?? -Infinity) < 1000) {
          fail("rate_limited", "a page can set options once per second");
          break;
        }
        pluginPageOptionWrites.set(pluginId, now);
        const next = await api(`/api/native-plugins/${encodeURIComponent(pluginId)}/page/options`, {
          method: "POST", body: { revision: view.revision, values },
        });
        if (view.port !== port) return;
        if (next && typeof next === "object" && !Array.isArray(next)) view.options = { ...next };
        refreshNativePluginDetailAfterPageOptions(pluginId);
        reply(true, { ...view.options });
        break;
      }
      case "read": {
        const capability = PLUGIN_PAGE_READ_CAPABILITIES.get(params.name);
        if (!capability) {
          fail("unsupported", "unsupported page read");
          break;
        }
        if (!view.permissions.includes(capability)) {
          fail("capability_denied", `${capability} is not granted`);
          break;
        }
        const query = new URLSearchParams({ name: params.name, revision: view.revision });
        const fields = params.name === "usage:summary" ? ["period"] : params.name === "usage:day" ? ["date", "from", "tz", "currency"] : [];
        for (const field of fields) {
          const value = params.params?.[field];
          if (value == null) continue;
          if (typeof value !== "string" || value.length > 128) throw new TypeError(`invalid ${field}`);
          query.set(field, value);
        }
        if (params.name === "usage:day" && params.params?.rate != null) {
          const rate = params.params.rate;
          if (!Number.isFinite(rate) || rate <= 0) throw new TypeError("invalid exchange rate");
          query.set("rate", String(rate));
        }
        const result = await api(`/api/native-plugins/${encodeURIComponent(pluginId)}/page-read?${query}`);
        reply(true, result);
        break;
      }
      case "asset": {
        const path = params.path;
        if (typeof path !== "string" || path.length > 256) throw new TypeError("invalid asset path");
        const query = new URLSearchParams({ path, revision: view.revision });
        if (view.panel) query.set("panel", view.panel);
        const asset = await api(`/api/native-plugins/${encodeURIComponent(pluginId)}/page/asset?${query}`);
        const data = Uint8Array.from(atob(asset.base64), (byte) => byte.charCodeAt(0)).buffer;
        reply(true, { type: asset.type, data });
        break;
      }
      case "service": {
        if (view.panel || !view.doc?.service.includes(params.method)) {
          fail("capability_denied", "page service method is not granted");
          break;
        }
        const result = await api(`/api/native-plugins/${encodeURIComponent(pluginId)}/page/service`, {
          method: "POST", body: { revision: view.revision, method: params.method, params: params.params || {} },
        });
        reply(true, result);
        break;
      }
      case "image.copy":
      case "image.save":
        reply(true, await pluginPageImage(method, params, port, view));
        break;
      case "url.open": {
        if (typeof params.url !== "string" || params.url.length > 4096) throw new TypeError("invalid URL");
        const url = new URL(params.url);
        if (!["http:", "https:"].includes(url.protocol) || url.username || url.password || url.origin === location.origin) throw new TypeError("external HTTP(S) URL required");
        if (!await confirmPluginPageEffect(view, port, "允许插件页面打开此链接？", url.href)) {
          fail("user_gesture_required", "link opening was not confirmed");
          break;
        }
        window.open(url.href, "_blank", "noopener,noreferrer");
        reply(true, { ok: true });
        break;
      }
      case "copy":
      case "text.copy": {
        const text = params.text;
        if (typeof text !== "string" || text.length > PLUGIN_PAGE_MAX_COPY) {
          fail("invalid_arguments", "invalid copy text");
          break;
        }
        // The SDK's gesture check runs in the plugin's realm. Require a
        // separate confirmation owned by the trusted parent document.
        const approved = await confirmPluginPageEffect(view, port,
          "允许插件页面写入剪贴板？",
          t("请确认插件页面请求复制的内容来自可信来源。"),
        );
        if (view.port !== port) return;
        if (!approved) {
          fail("user_gesture_required", "copy was not confirmed by the user");
          break;
        }
        const copied = await copyPluginPageText(text);
        reply(true, method === "copy" ? copied : { ok: copied });
        break;
      }
      case "openPlugin":
      case "plugin.open": {
        if (!pluginPageUnobstructed(view) || performance.now() - view.lastOpenAt < PLUGIN_PAGE_OPEN_DELAY_MS) {
          fail("unavailable", "plugin details cannot be opened right now");
          break;
        }
        view.lastOpenAt = performance.now();
        const target = method === "openPlugin" ? params.pluginId : params.name;
        if (typeof target !== "string" || !/^[a-z0-9_-]{1,64}$/.test(target)) {
          fail("invalid_arguments", "invalid plugin id");
          break;
        }
        let entry = [pluginView.market.data, pluginView.search?.data].flatMap((market) => market?.plugins || [])
          .find((item) => item.id === target) || installedNativePlugin(target);
        if (!entry) {
          const query = new URLSearchParams({ q: target, limit: "20" });
          const market = await api(`/api/native-plugins/market?${query}`, { signal: AbortSignal.timeout(15000) });
          if (view.port !== port) return;
          entry = market?.plugins?.find((item) => item.id === target);
        }
        if (!entry) {
          fail("not_found", "plugin is not installed or listed in the market");
          break;
        }
        if (!pluginPageUnobstructed(view)) {
          fail("unavailable", "plugin details cannot be opened right now");
          break;
        }
        if ($("#sheet").open) $("#sheet").close();
        openNativePluginDetail(target, entry);
        if (!view.panel) {
          view.covered = true;
          view.onVisibility();
        }
        reply(true, method === "openPlugin" ? true : { opened: true });
        break;
      }
      default:
        fail("unsupported", "unsupported page request");
    }
  } catch (error) {
    if (error.status === 401) {
      fail("unauthorized", "panel authorization failed");
      return;
    }
    reply(false, { code: error.code || "request_failed", message: error instanceof ApiError ? error.diagnostic : error.message || "plugin page request failed" });
  }
}

function updateNativePluginProvider() {
  const target = $("#native-plugin-provider");
  const provider = state.snapshot?.providers?.find((item) => item.id === svc.selected);
  if (target && provider?.native_plugin_id) target.replaceWith(pluginProviderTab(provider));
}

async function loadNativePluginQuota(provider) {
  const quota = { loading: true };
  pluginView.quotas.set(provider.id, quota);
  updateNativePluginProvider();
  try {
    quota.data = await api(`/api/quota?${new URLSearchParams({ provider: provider.id })}`);
  } catch (error) {
    if (error.status !== 401) quota.error = error;
  } finally {
    quota.loading = false;
    if (pluginView.quotas.get(provider.id) === quota) updateNativePluginProvider();
  }
}

function pluginProviderTab(provider) {
  const { status } = pluginView;
  if (!status.data && !status.loading && !status.error) queueMicrotask(() => {
    if (!pluginView.status.loading) void loadNativePluginStatus();
  });
  const plugin = installedNativePlugin(provider.native_plugin_id);
  const inline = h("div", { class: "plugin-inline", "aria-live": "polite" });
  const open = h("button", { class: "btn btn-sm btn-tinted", type: "button", text: t("打开插件详情"), disabled: !plugin, onclick: () => {
    navigate("plugins");
    openNativePluginDetail(plugin.id, pluginView.market.data?.plugins?.find((entry) => entry.id === plugin.id));
  } });
  const quota = pluginView.quotas.get(provider.id);
  const supportsQuota = plugin?.manifest?.capabilities?.provider?.supports_quota;
  const reload = () => loadNativePluginQuota(provider);
  const quotaButton = h("button", { class: "btn btn-sm", type: "button", text: quota?.loading ? t("进行中…") : t("查询额度"), disabled: quota?.loading, onclick: reload });
  const groups = quota?.data ? quotaGroups(quota.data) : [];
  const inactive = emptyState(t("服务商未启用"));
  const quotaContent = quota?.error ? pluginError(t("额度查询失败"), quota.error, reload)
    : quota?.loading ? pluginSkeleton(1)
      : groups.length ? quotaLegend(groups[0].entries, "bar")
        : quota?.data ? emptyState(t("暂无额度数据")) : null;
  return h("div", { class: "plugin-provider-panel", id: "native-plugin-provider" },
    card(t("插件与额度"), t("由插件 {0} 提供", plugin?.name || provider.native_plugin_id), inline, [open,
      plugin?.enabled ? nativePluginAction(t("同步模型"), "sync", { id: plugin.id }, { ok: t("插件模型已同步") }, "btn-sm", inline) : null]),
    status.error ? pluginError(t("无法读取原生插件状态"), status.error, loadNativePluginStatus) : null,
    !plugin && !status.error ? (status.data ? emptyState(t("该服务商关联的插件未安装")) : pluginSkeleton(1)) : null,
    supportsQuota ? card(t("额度"), null, provider.enabled ? quotaContent : inactive, provider.enabled ? quotaButton : null) : null);
}

// ---------- System ----------

RENDERERS.system = () => {
  const panel = state.snapshot.panel || {};
  const status = state.snapshot.status || {};
  const maintenance = [
    [t("检查更新"), t("下载并安装最新版本的 Codex Mixin"), actionButton(t("更新"), "update", null, { ok: t("更新完成") })],
    [t("快速修复"), t("运行诊断并自动修复可修复的问题"), actionButton(t("修复"), "doctor_fix", null, { ok: t("修复完成") })],
    [t("刷新模型目录"), t("重新生成已接入客户端可见的模型列表"), actionButton(t("刷新"), "refresh_codex_catalog", null, { ok: t("模型目录已刷新") })],
    [t("停止并恢复客户端"), t("停止网关，并把已接入的客户端恢复为原始配置"), actionButton(t("停止并恢复"), "service_stop_restore_clients", null, { ok: t("已停止并恢复"), confirm: [t("停止网关并恢复客户端？"), t("所有客户端将不再经过 Codex Mixin，需要时可重新接入。"), t("停止并恢复")] }, "btn-danger")],
    [t("语言"), t("界面显示语言"), h("div", { class: "select-wrap" }, h("select", { class: "select select-sm", "aria-label": t("语言"), onchange: (event) => setLang(event.target.value) },
      ...[["auto", t("跟随浏览器")], ["zh", "中文"], ["en", "English"]].map(([value, text]) => h("option", { value, text, selected: value === savedLang() }))))],
  ];
  return [
    exposureNotice(),
    card(t("维护"), null, h("div", { class: "rows" }, ...maintenance.map(([title, text, button]) => h("div", { class: "row" }, h("div", { class: "row-main" }, h("div", { class: "row-title", text: title }), h("div", { class: "row-sub", text })), button)))),
    card(
      t("环境"),
      null,
      h(
        "dl",
        { class: "kv" },
        ...[
          [t("面板版本"), panel.version],
          [t("网关版本"), status.gateway_version],
          [t("网关监听"), status.bind || state.snapshot.gateway_bind],
          [t("网关访问密钥"), state.snapshot.gateway_auth_configured ? t("已设置") : t("未设置")],
          [t("入站鉴权"), panel.client_auth_build ? t("所有来源按密钥校验") : t("本机与局域网免密钥，公网来源按密钥校验")],
          [t("已安装命令"), panel.installed_cli_path],
          [t("日志文件"), status.log],
        ].flatMap(([key, value]) => [h("dt", { text: key }), h("dd", { class: "mono", text: str(value) })]),
      ),
    ),
  ];
};

// ---------- Advanced ----------

const advanced = { ech: null, echTest: null };

async function loadEch() {
  try {
    advanced.ech = await api("/api/ech");
  } catch (error) {
    if (error.status !== 401) advanced.ech = { error };
  }
  if (state.page === "advanced") render({ animate: false });
}

async function exportBackup(button) {
  const ok = await confirmAction(t("导出配置备份？"), t("备份使用 Base64 编码但未加密，包含 API Key、AWS 凭据和本地访问密钥，请妥善保管，勿公开分享。"), t("导出"));
  if (!ok) return;
  button.classList.add("is-busy");
  try {
    const response = await fetch("/api/config/export", { headers: { Authorization: `Bearer ${state.token}` }, cache: "no-store" }).catch(unreachable);
    if (!response.ok) throw new ApiError(response.status, await response.json().catch(() => null));
    const url = URL.createObjectURL(await response.blob());
    const link = h("a", { href: url, download: `codex-mixin-${new Date().toISOString().slice(0, 10)}.backup` });
    document.body.append(link);
    link.click();
    link.remove();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
    toast("ok", t("配置备份已导出"), t("Base64 不是加密，请勿公开分享。"));
  } catch (error) {
    const [title, detail] = describeError(error, t("导出配置备份失败"));
    toast("bad", title, detail, error);
  } finally {
    button.classList.remove("is-busy");
  }
}

function importBackup(button) {
  const picker = h("input", { type: "file", accept: ".backup,.txt,application/octet-stream,text/plain", hidden: true });
  picker.addEventListener("change", async () => {
    const file = picker.files?.[0];
    picker.remove();
    if (!file) return;
    const ok = await confirmAction(t("导入配置备份？"), t("将用「{0}」替换当前 Provider、模型选择、Fusion 和凭据配置，然后重启本地网关。", file.name), t("导入并重启"));
    if (!ok) return;
    button.classList.add("is-busy");
    try {
      const response = await fetch("/api/config/import", { method: "POST", headers: { Authorization: `Bearer ${state.token}`, "Content-Type": "application/octet-stream" }, body: file }).catch(unreachable);
      if (!response.ok) throw new ApiError(response.status, await response.json().catch(() => null));
      toast("ok", t("配置备份已导入"), t("配置已安全写入并应用，本地网关已重启。"));
      svc.drafts = {};
    } catch (error) {
      const [title, detail] = describeError(error, t("导入配置备份失败"));
      toast("bad", title, detail, error);
    } finally {
      button.classList.remove("is-busy");
      refresh(true);
    }
  });
  document.body.append(picker);
  picker.click();
}

const keysPage = { data: null, loading: false, error: null, created: null, request: 0, shareMethod: null, shareUrl: "" };
const DEFAULT_INVITE_MINUTES = "10";
const MAX_INVITE_MINUTES = 365 * 24 * 60;
const MAX_INVITE_DEVICES = 65535;

// The host validates IDs and selects the authoritative quota window. Both
// issuance forms submit the same optional policy through the CLI.
function accessLimits() {
  const directory = (keysPage.data?.models || []).filter(m => m.origin && m.owned_by === m.origin.provider_id);
  const providers = new Map(directory.filter(m => !m.origin.route_kind)
    .map(m => [m.owned_by, m.origin.provider_display_name || m.owned_by]));
  const parallel = textInput("max_concurrent", "", { type: "number", min: 1, step: 1, placeholder: t("不限") });
  const visibility = selectControl("visibility", [["all", t("全部已发布模型")], ["pick", t("指定模型")]], "all");
  const choices = h("div", { class: "access-models" }, directory.map(model =>
    h("label", { title: model.id },
      h("input", { type: "checkbox", name: "allowed_model", value: model.id }),
      h("span", null, model.display_name || model.id, h("small", { class: "row-sub mono", text: model.id })))));
  const selection = h("div", { hidden: true },
    directory.length ? choices : h("p", { class: "muted", text: t("请先发布模型，再选择可见范围。") }),
    h("p", { class: "field-hint", text: t("授权虚拟路由时，还需勾选它的所有成员。未授权的备用模型不会被调用。") }));
  const budgets = h("div", { class: "access-budgets" });
  const add = h("button", { type: "button", class: "btn btn-sm", text: t("添加预算") });
  const status = h("span", { class: "row-sub", text: t("默认不限") });
  const editor = h("details", { class: "access-limits" },
    h("summary", null, t("访问限制"), status),
    h("div", { class: "form" },
      h("div", { class: "form-row" }, field(t("最大并发请求数"), parallel), field(t("可见模型"), visibility)),
      selection, budgets,
      h("div", { class: "card-actions" }, add),
      h("p", { class: "field-hint", text: t("只限制已添加的预算。同一服务商的模型共享份额，全部服务商可另设总上限。") })));
  const scope = visibility.querySelector("select");
  const update = () => {
    selection.hidden = scope.value === "all";
    const count = choices.querySelectorAll("input:checked").length;
    status.textContent = [
      parallel.value && t("并发 {0}", parallel.value),
      !selection.hidden && t("{0} 个模型", count),
      budgets.children.length && t("{0} 项预算", budgets.children.length),
    ].filter(Boolean).join(" · ") || t("默认不限");
    add.disabled = budgets.children.length >= providers.size + 1;
  };
  editor.addEventListener("input", update);
  editor.addEventListener("change", update);
  add.addEventListener("click", () => {
    const options = [...providers].map(([id, name]) => [id, name === id ? id : name + " · " + id]);
    options.push(["", t("全部服务商合计")]);
    const existing = new Set([...budgets.querySelectorAll('[name="provider_id"]')].map(input => input.value));
    const owner = selectControl("provider_id", options, options.find(([id]) => !existing.has(id))?.[0] ?? "");
    const source = selectControl("source", [["auto", t("优先官方额度")], ["sampled", t("分摊官方窗口用量")], ["official", t("仅用官方额度")], ["custom", t("自定预算")]], "auto");
    const bucket = selectControl("quota_id", [], "");
    const bucketInput = bucket.querySelector("select");
    const bucketField = field(t("额度窗口"), bucket);
    const share = textInput("percent", "100", { type: "number", min: 1, max: 100, step: 1, required: true });
    const total = textInput("total", "", { type: "number", min: 1, max: Number.MAX_SAFE_INTEGER, step: 1 });
    const unit = selectControl("unit", [["requests", t("请求次数")], ["tokens", "Token"]], "requests");
    const period = selectControl("period", [["day", t("每天")], ["month", t("每月")]], "day");
    const hint = h("p", { class: "field-hint" });
    const custom = h("div", { class: "access-custom" }, field(t("自定总量"), total), field(t("单位"), unit), field(t("重置周期 · UTC"), period));
    const remove = h("button", { class: "btn btn-sm btn-ghost", type: "button", text: t("移除预算") });
    const row = h("fieldset", { class: "access-budget" },
      h("div", { class: "form-row" }, field(t("预算范围"), owner), field(t("分配比例（%）"), share)),
      field(t("额度来源"), source), bucketField, custom, hint, h("div", { class: "card-actions" }, remove));
    const sourceInput = source.querySelector("select");
    const ownerInput = owner.querySelector("select");
    let loadingFor = "";
    const loadWindows = async id => {
      loadingFor = id;
      bucketInput.replaceChildren(h("option",{value:"",text:t("正在读取额度…")}));
      try {
        const data = await api(`/api/quota?${new URLSearchParams({provider:id})}`);
        if (loadingFor !== id || !row.isConnected) return;
        const windows = data.filter(q => !q.error && q.quota_id && q.unit === "percent" && q.limit === 100
          && Number.isFinite(q.used) && (q.reset_at || (q.used === 0 && q.window_seconds > 0))
          && (!q.model_prefixes || directory.some(m => m.owned_by === id && q.model_prefixes.some(prefix => m.origin.model_id.startsWith(prefix)))));
        bucketInput.replaceChildren(...windows.map(q => h("option", {value:q.quota_id,
          text: t("{0} · 剩余 {1}%", q.label, numberFormat.format(100 - q.used))})));
        if (!windows.length) bucketInput.append(h("option",{value:"",text:t("暂无可分摊的额度窗口")}));
      } catch {
        if (loadingFor === id) bucketInput.replaceChildren(h("option",{value:"",text:t("读取失败，请重新选择服务商")}));
      }
    };
    const sync = () => {
      const global = !ownerInput.value;
      if (sourceInput.disabled !== global) sourceInput.value = global ? "custom" : "auto";
      sourceInput.disabled = global;
      const manual = sourceInput.value === "custom";
      const sampled = sourceInput.value === "sampled";
      bucketField.hidden = !sampled;
      bucketInput.disabled = !sampled;
      bucketInput.required = sampled;
      if (sampled && loadingFor !== ownerInput.value) {
        scope.value = "pick";
        update();
        void loadWindows(ownerInput.value);
      } else if (!sampled) loadingFor = "";
      custom.hidden = sampled || sourceInput.value === "official";
      total.disabled = custom.hidden;
      total.required = manual;
      total.placeholder = manual ? t("请输入总量") : t("官方不可用时必填");
      const label = unit.querySelector("select").selectedOptions[0]?.textContent;
      const shareCount = Math.floor(Number(total.value) * Number(share.value) / 100);
      hint.textContent = [
        sampled && t("请勾选窗口内的模型。活跃时每 10 秒按美元成本分摊官方用量变化，统计延迟可能导致超限。"),
        !manual && !sampled && t("官方固定预算只接受有重置时间的请求数或 Token 总额。"),
        !custom.hidden && total.value && t("按自定总量可用 {0} {1}", numberFormat.format(shareCount), label),
        !custom.hidden && unit.querySelector("select").value === "tokens" && t("Token 会先预占，再按实际用量结算。缺少用量回执时保留预占。"),
      ].filter(Boolean).join(" ");
    };
    row.addEventListener("input", sync);
    row.addEventListener("change", sync);
    remove.addEventListener("click", () => { row.remove(); update(); });
    budgets.append(row);
    sync();
    update();
    ownerInput.focus();
  });
  const read = () => {
    const limits = {};
    if (parallel.value) limits.max_concurrent = Number(parallel.value);
    if (scope.value === "pick") {
      limits.models = [...choices.querySelectorAll("input:checked")].map(input => input.value);
      if (!limits.models.length) {
        editor.open = true;
        toast("bad", t("请至少勾选一个模型"));
        return null;
      }
    }
    if (budgets.children.length) {
      const selected = new Set();
      limits.budgets = [];
      for (const row of budgets.children) {
        const value = name => row.querySelector(`[name="${name}"]`).value;
        const provider_id = value("provider_id") || null;
        if (selected.has(provider_id)) {
          editor.open = true;
          toast("bad", t("每个预算范围只能添加一次"));
          return null;
        }
        selected.add(provider_id);
        const rule = { provider_id, source: value("source"), percent: Number(value("percent")) };
        if (rule.source === "sampled") {
          if (!limits.models || !value("quota_id")) {
            editor.open = true;
            toast("bad", t("请指定模型和额度窗口"));
            return null;
          }
          Object.assign(rule, {quota_id:value("quota_id"), unit:"percent"});
        } else if (rule.source !== "official") Object.assign(rule, {
          unit: value("unit"), period: value("period"), total: Number(value("total")) || null,
        });
        limits.budgets.push(rule);
      }
    }
    return Object.keys(limits).length ? { limits } : {};
  };
  return { editor, read };
}

function accessSummary(entry) {
  const limits = entry.limits || {};
  const overview = [limits.max_concurrent && t("并发 {0}", limits.max_concurrent),
    limits.models && t("{0} 个模型", limits.models.length)].filter(Boolean);
  const meters = (entry.meters || []).map((meter, i) => {
    const name = meter.provider_id || t("全部服务商合计");
    if (meter.source === "sampled") {
      const label = meter.label || meter.quota_id;
      const last = meter.last_allocation;
      return h("div", {class:"row-sub"}, [
        t("{0} · {1} · 估算已用 {2}% / {3}%", name, label, numberFormat.format(meter.used), meter.limit),
        last && t("最近一次分摊 {0} 个百分点", numberFormat.format(last.points)),
        ["exhausted","upstream_exhausted"].includes(meter.sample_status) && t("额度已用完"),
        !["active","idle","exhausted","upstream_exhausted"].includes(meter.sample_status) && t("采样异常，已暂停"),
        meter.reset_at && t("{0} 重置", new Date(meter.reset_at * 1000).toLocaleString()),
      ].filter(Boolean).join(" · "));
    }
    const unit = meter.unit === "tokens" ? "Token" : t("请求次数");
    const source = meter.source === "official" ? t("官方额度") : t("自定预算");
    const reset = new Date(meter.reset_at * 1000).toLocaleString();
    return h("div", { class: "row-sub", text: `${name} · ${source} ${limits.budgets[i].percent}% · ${numberFormat.format(meter.used)} / ${numberFormat.format(meter.limit)} ${unit} · ${t("{0} 重置", reset)}` });
  });
  return h("div", { class: "access-summary" }, overview.length ? h("div", { text: overview.join(" · ") }) : null,
    limits.models ? h("details", null, h("summary", { text: t("查看模型") }), h("div", { class: "mono", text: limits.models.join(" · ") })) : null,
    meters, !overview.length && !meters.length ? t("不限") : null);
}

function invitationStatus({ expires_at, paired_devices, max_devices, remaining_devices }) {
  const expires = new Date(expires_at * 1000).toLocaleString(document.documentElement.lang || undefined);
  return h("div", null,
    h("div", { text: t("{0} 到期", expires) }),
    Number.isInteger(max_devices) ? h("div", { class: "row-sub", text: t("已配对 {0} / {1} · 剩余 {2}",
      numberFormat.format(paired_devices), numberFormat.format(max_devices), numberFormat.format(remaining_devices)) }) : null);
}

async function loadKeys() {
  const request = ++keysPage.request;
  keysPage.loading = true;
  keysPage.error = null;
  try {
    const data = await api("/api/keys");
    if (request === keysPage.request) keysPage.data = data;
  } catch (error) {
    if (request === keysPage.request) keysPage.error = error;
  } finally {
    if (request === keysPage.request) {
      keysPage.loading = false;
      if (state.page === "keys") render({ animate: false });
    }
  }
}

RENDERERS.keys = () => {
  if (!keysPage.data && !keysPage.error) {
    if (!keysPage.loading) void loadKeys();
    return h("div", { class: "skeleton" });
  }
  const name = textInput("name", "", { placeholder: t("例如：笔记本、同事 A"), maxlength: "64", "aria-label": t("密钥名称") });
  const create = submitButton(t("生成密钥"));
  create.dataset.action = "";
  const keyScope = accessLimits();
  const keyNotice = h("div", { role: "status" });
  const keyForm = h("form", { class: "form" }, field(t("名称"), name), keyScope.editor, h("div", { class: "card-actions" }, create), keyNotice);
  keyForm.addEventListener("submit", async (event) => {
    event.preventDefault();
    const value = name.value.trim();
    if (!value) {
      toast("bad", t("请填写名称"), t("名称用来区分密钥的用途。"));
      name.focus();
      return;
    }
    const access = keyScope.read();
    if (!access) return;
    const result = await runAction(create, "key_create", { name: value, ...access }, { ok: t("已生成访问密钥"), inline: keyNotice });
    if (!result?.json?.key || state.page !== "keys") return;
    keysPage.created = result.json;
    await loadKeys();
  });
  const createCard = card(
    t("生成访问密钥"),
    t("受限密钥使用 /mixin/v1 接入。对外分享时只公开 /mixin/，避免本机和局域网的免密入口。"),
    h("div", { class: "form" }, keyForm, keysPage.created
      ? h("div", { class: "notice", role: "status" },
        h("div", null,
          h("strong", { text: t("新密钥「{0}」只显示这一次", keysPage.created.name) }),
          h("div", { class: "row-sub mono", text: keysPage.created.key })),
        h("button", { class: "btn btn-sm", type: "button", text: t("复制"), onclick: () => copyText(keysPage.created.key) }))
      : null),
  );
  let body;
  if (keysPage.error) body = h("div", { class: "issue" }, keysPage.error.message, technicalDetails(keysPage.error));
  else if (!keysPage.data) body = h("div", { class: "skeleton" });
  else if (!keysPage.data.keys.length) {
    body = emptyState(t("还没有访问密钥"), t("生成后即可从公网访问网关。"));
    body.prepend(h("span", { class: "empty-glyph", "aria-hidden": "true" }));
  }
  else body = h("div", { class: "table-wrap" }, h("table", { class: "table" },
    h("thead", null, h("tr", null, ...[t("名称"), t("密钥"), t("访问限制"), t("创建时间"), ""].map((text) => h("th", { scope: "col", text })))),
    h("tbody", null, ...keysPage.data.keys.map((key) => {
      const revoke = h("button", { class: "btn btn-sm btn-danger", type: "button", "data-action": "", text: t("吊销"), "aria-label": t("吊销 {0}", key.name) });
      revoke.addEventListener("click", async () => {
        const result = await runAction(revoke, "key_revoke", { id: key.id }, {
          ok: t("已吊销"),
          confirm: [t("吊销访问密钥"), t("使用「{0}」的客户端会立即收到 401。", key.name), t("吊销")],
        });
        if (result && keysPage.created?.id === key.id) keysPage.created = null;
        await loadKeys();
      });
      return h("tr", null,
        h("td", { text: key.name }),
        h("td", { class: "mono", text: key.masked_key }),
        h("td", null, accessSummary(key)),
        h("td", { text: key.created_at ? new Date(key.created_at).toLocaleString() : t("早期版本生成") }),
        h("td", { class: "r" }, revoke));
    }))));
  const host = textInput("url", keysPage.shareUrl, { type: "url", required: true, placeholder: "https://ai.example.com", autocomplete: "off" });
  host.addEventListener("input", () => {
    keysPage.shareUrl = host.value;
  });
  const device = textInput("device", "", { required: true, maxlength: "64", placeholder: t("例如：工作笔记本") });
  const expiry = selectControl("invite_expiry", [
    [DEFAULT_INVITE_MINUTES, t("10 分钟")], ["60", t("1 小时")], ["1440", t("1 天")], ["10080", t("7 天")],
    ["custom", t("自定义时长")],
  ], DEFAULT_INVITE_MINUTES);
  const expiryChoice = expiry.querySelector("select");
  const customMinutes = textInput("expires_in_minutes", DEFAULT_INVITE_MINUTES,
    { type: "number", min: 1, max: MAX_INVITE_MINUTES, step: 1, required: true, disabled: true });
  const customExpiry = field(t("自定义时长（分钟）"), customMinutes);
  customExpiry.hidden = true;
  expiryChoice.addEventListener("change", () => {
    customExpiry.hidden = expiryChoice.value !== "custom";
    customMinutes.disabled = customExpiry.hidden;
  });
  const deviceCount = textInput("max_devices", "1", { type: "number", min: 1, max: MAX_INVITE_DEVICES, step: 1, required: true });
  const addresses = keysPage.data?.gateway_urls || [];
  const addressField = h("div", { class: "gateway-address" }, field(t("网关地址"), host),
    addresses.length ? h("div", { class: "card-actions", role: "group", "aria-label": t("可选网关地址") },
      h("span", { class: "field-hint", text: t("点击填入") }),
      addresses.map(url => h("button", {
        type: "button", class: "btn btn-sm btn-tinted mono", text: url,
        onclick: () => {
          host.value = url;
          host.dispatchEvent(new Event("input", { bubbles: true }));
          device.focus();
        },
      }))) : null);
  const invite = submitButton(t("生成配对短链"));
  invite.dataset.action = "";
  const notice = h("div", { role: "status" });
  const deviceScope = accessLimits();
  const sharing = keysPage.data?.sharing;
  const onRelay = Boolean(sharing?.relay && sharing.target === sharing.relay);
  const activeMethod = onRelay ? "community" : sharing?.target;
  const methods = [
    ...(sharing?.direct || []).map(url => `direct:${url}`),
    ...(sharing?.lan_ips || []).map(ip => `lan:${ip}`),
    ...(sharing?.relay ? ["community"] : []),
    "direct",
  ];
  const selectedMethod = activeMethod || keysPage.shareMethod || methods[0];
  if (!methods.includes(selectedMethod)) methods.push(selectedMethod);
  const methodLabel = (method) => {
    if (method === "community") return t("公益加密中转");
    if (method === "direct") return t("网关直连");
    if (method === "local") return t("本机预览");
    if (method.startsWith("lan:") || method.startsWith("direct:")) {
      return t("局域网 · {0}", method.slice(method.indexOf(":") + 1));
    }
    return method;
  };
  const mode = selectControl("share_mode", methods.map(method => [method, methodLabel(method)]), selectedMethod);
  const picker = mode.querySelector("select");
  picker.disabled = Boolean(activeMethod);
  const privacy = h("p", { class: "field-hint" });
  const relayWarning = h("p", { class: "issue", text: communityRelayWarning() });
  const syncMode = () => {
    const encrypted = picker.value === "community";
    addressField.hidden = picker.value !== "direct";
    host.disabled = addressField.hidden;
    relayWarning.hidden = !encrypted;
    privacy.textContent = encrypted
      ? t("配对和对话在设备间加密。中转可见 IP、连接时间和流量大小。请私下传递短链。")
      : picker.value === "local"
        ? t("短链只能在本机使用。")
        : t("HTTP 会明文传输设备密钥和对话，仅在可信内网使用。");
  };
  picker.addEventListener("change", () => {
    keysPage.shareMethod = picker.value;
    syncMode();
  });
  syncMode();
  const stop = h("button", {type:"button",class:"btn btn-sm btn-danger",text:t("停止分享"),onclick: async () => {
    const result = await runAction(stop,"remote_unshare",null,{ok:t("已停止分享"),
      confirm:[t("停止分享"),t("本次分享的所有短链和设备授权都将失效。")]});
    if (result) await loadKeys();
  }});
  const remote = h("form", { class: "form" },
    field(t("分享方式"), mode), privacy, relayWarning,
    activeMethod ? h("div", { class: "card-actions" }, t(sharing.connected ? "分享已连接" : "分享连接中"), stop) : null,
    addressField, field(t("短链名称"), device),
    h("div", { class: "form-row" }, field(t("配对有效期"), expiry), field(t("最多配对设备数"), deviceCount)),
    customExpiry, h("p", { class: "field-hint", text: t("每台设备独立计算额度和并发。短链到期不影响已配对设备，撤销设备不退还名额。") }),
    deviceScope.editor,
    h("div", { class: "card-actions" }, invite), notice);
  remote.addEventListener("submit", async (event) => {
    event.preventDefault();
    const access = deviceScope.read();
    if (!access) return;
    let destination;
    if (picker.value === "community") destination = { community: true };
    else if (picker.value === "direct") destination = { url: host.value.trim() };
    else if (picker.value.startsWith("direct:")) destination = { url: picker.value.slice("direct:".length) };
    else destination = { via: picker.value };
    const result = await runAction(invite, "remote_invite", {
      name: device.value.trim(), ...destination, ...access,
      expires_in_minutes: Number(expiryChoice.value === "custom" ? customMinutes.value : expiryChoice.value),
      max_devices: deviceCount.valueAsNumber,
    }, { ok: t("已生成配对短链"), inline: notice });
    if (!result?.json?.link || state.page !== "keys") return;
    const session = panelSession;
    const { link } = result.json;
    const value = textInput("link", link, { readonly: true, "aria-label": t("Mixin 配对短链") });
    const copy = h("button", { type: "button", class: "btn btn-primary", text: t("复制"), onclick: () => copyText(link) });
    openSheet(t("Mixin 配对短链"), h("div", { class: "form" },
      value, invitationStatus(result.json),
      accessSummary(result.json),
      link.startsWith(COMMUNITY_LINK_SCHEME) ? h("p", { class: "issue", text: communityRelayWarning() }) : null,
      h("p", { class: "muted", text: t("在另一台电脑的新增服务商中选择 Remote Mixin，粘贴此短链。") }),
      h("div", { class: "card-actions" }, copy)));
    $("#sheet").addEventListener("close", () => {
      value.value = "";
      if (session === panelSession && state.page === "keys") void loadKeys();
    }, { once: true });
  });
  const devices = keysPage.data?.devices || [];
  if (devices.length) remote.append(h("div", { class: "table-wrap" }, h("table", { class: "table" },
    h("thead", null, h("tr", null, ...[t("设备或短链"), t("状态"), t("访问限制"), ""].map((text) => h("th", { scope: "col", text })))),
    h("tbody", null, ...devices.map((entry) => {
      const paired = entry.status === "paired";
      const revokeDevice = paired ? actionButton(t("吊销设备"), "remote_revoke", { id: entry.id }, {
        ok: t("已吊销"), confirm: [t("吊销设备"), t("仅撤销「{0}」这台设备的授权。", entry.name), t("吊销设备")],
        onSuccess: loadKeys,
      }, "btn-sm btn-danger") : null;
      revokeDevice?.setAttribute("aria-label", `${t("吊销设备")} · ${entry.name}`);
      const invitationId = paired ? entry.invitation_id : entry.id;
      const revokeLink = invitationId ? actionButton(t("吊销短链"), "remote_revoke", { id: invitationId }, {
        ok: t("已吊销"),
        confirm: [t("吊销短链"), t("此短链将立即失效，并撤销通过它配对的所有设备，包括确认期间新配对的设备。"), t("吊销短链")],
        onSuccess: loadKeys,
      }, "btn-sm btn-danger") : null;
      revokeLink?.setAttribute("aria-label", `${t("吊销短链")} · ${entry.name}`);
      return h("tr", null, h("td", null, h("div", { class: "card-actions" },
        paired ? h("img", { src: "/logo.png", alt: "", width: 18, height: 18 }) : null,
        entry.name)),
        h("td", null, paired ? t("已配对") : invitationStatus(entry)),
        h("td", null, accessSummary(entry)),
        h("td", { class: "r" }, h("div", { class: "card-actions" }, revokeDevice, revokeLink)));
    })))));
  const refresh = h("button", { type: "button", class: "btn btn-sm", text: t("刷新"), onclick: loadKeys });
  return [card(t("远程共享"), t("每台设备使用独立授权，调用消耗分享者的额度。"), remote, refresh),
    createCard, card(t("已有密钥"), null, body)];
};

RENDERERS.advanced = () => {
  if (!advanced.ech) loadEch();
  const ech = advanced.ech || {};
  const echOn = Boolean(ech.enabled);
  const echToggle = h("input", { class: "switch", type: "checkbox", role: "switch", checked: echOn, disabled: state.busy || !advanced.ech || ech.error, "aria-label": t("ECH 代理访问 GPT"), "data-action": "" });
  echToggle.addEventListener("change", async () => {
    const enabling = echToggle.checked;
    echToggle.checked = !enabling;
    await runAction(null, enabling ? "ech_enable" : "ech_disable", null, { ok: enabling ? t("ECH 已启用，网关已重启") : t("ECH 已关闭，已恢复普通网络设置") });
    loadEch();
  });
  const echTest = h("button", { class: "btn btn-sm", type: "button", "data-action": "", text: t("仅测试连接") });
  echTest.addEventListener("click", async () => {
    const result = await runAction(echTest, "ech_test", null, { ok: t("ECH 连接测试完成") });
    if (result) {
      advanced.echTest = result.json || result.stdout;
      render({ animate: false });
    }
  });
  const echStatus = ech.error ? t("无法读取：{0}", ech.error.message) : !advanced.ech ? t("读取中…") : echOn ? t("已启用") : ech.fallback_reason ? t("已自动关闭，恢复普通网络设置：{0}", ech.fallback_reason) : t("未启用");
  const echCard = card(
    t("ECH 代理访问 GPT"),
    helpTip(t("仅接管本地网关的官方 GPT 请求，保留端到端 TLS；连接失败会自动关闭并恢复普通网络设置（环境变量代理、系统静态代理，否则直连）。")),
    h(
      "div",
      { class: "svc-form" },
      formGroup(null,
        formRow(t("启用 ECH"), echToggle, t("启用前会先测试连接，再保存设置并重启网关")),
        formRow(t("当前状态"), h("div", { class: ech.fallback_reason && !echOn ? "issue" : "muted", text: echStatus }, technicalDetails(ech.error))),
        formRow("DoH", h("span", { class: "mono muted", text: str(ech.doh_url) })),
        formRow(t("接管的域名"), h("span", { class: "mono muted", text: (ech.hosts || []).join("、") || "—" })),
        formRow(t("连接测试"), echTest, t("不发送凭据或模型请求")),
      ),
      advanced.echTest ? h("div", { class: "output-wrap" }, typeof advanced.echTest === "string" ? h("pre", { class: "output", text: advanced.echTest }) : valueView(advanced.echTest)) : null,
      h("p", { class: "card-note", text: t("ECH 成功不能证明中继出口位于 Azure；不影响浏览器登录或第三方 Provider。") }),
    ),
  );
  const exportButton = h("button", { class: "btn", type: "button", text: t("导出配置备份…") });
  exportButton.addEventListener("click", () => exportBackup(exportButton));
  const importButton = h("button", { class: "btn", type: "button", "data-action": "", text: t("导入配置备份…") });
  importButton.addEventListener("click", () => importBackup(importButton));
  return [
    echCard,
    card(t("配置备份"), t("备份包含 Provider、模型选择、Fusion 与凭据；使用 Base64 编码但未加密，导入会替换当前配置并重启网关。"), h("div", { class: "card-actions" }, exportButton, importButton)),
  ];
};

// ---------- Logs ----------

let logTab = "service";

async function loadLogs() {
  try {
    const result = await api(`/api/logs?lines=${state.logLines}`);
    state.logs = result.text || "";
    state.logError = null;
  } catch (error) {
    if (error.status === 401) return;
    state.logs = t("无法读取日志：{0}", error.message);
    state.logError = error;
  }
  if (state.page === "logs") render({ animate: false });
}

async function loadDoctor(button) {
  button?.classList.add("is-busy");
  try {
    state.doctor = await api("/api/doctor");
  } catch (error) {
    if (error.status !== 401) toast("bad", t("诊断失败"), error.message, error);
  } finally {
    button?.classList.remove("is-busy");
  }
  if (state.page === "logs") render({ animate: false });
}

RENDERERS.logs = () => {
  const tabs = segmented([["service", t("服务日志")], ["doctor", t("诊断")]], logTab, (value) => {
    logTab = value;
    if (value === "doctor" && !state.doctor) loadDoctor();
    render({ animate: true });
  }, t("日志类型"));
  if (logTab === "doctor") return doctorCard(tabs);
  const lines = selectControl("lines", [["200", t("最近 200 行")], ["500", t("最近 500 行")], ["2000", t("最近 2000 行")]], String(state.logLines));
  lines.querySelector("select").addEventListener("change", (event) => {
    state.logLines = Number(event.target.value);
    loadLogs();
  });
  const reload = h("button", { class: "btn btn-ghost", type: "button", text: t("刷新"), onclick: loadLogs });
  const pre = h("pre", { class: "log", tabindex: "0", "aria-label": t("服务日志"), text: state.logs ?? t("读取中…") });
  requestAnimationFrame(() => (pre.scrollTop = pre.scrollHeight));
  return card(t("服务日志"), null, [pre, technicalDetails(state.logError)], [tabs, lines, reload], "card-flush");
};

function doctorCard(tabs) {
  const rerun = h("button", { class: "btn btn-ghost", type: "button", text: t("重新诊断") });
  rerun.addEventListener("click", () => loadDoctor(rerun));
  const checks = state.doctor?.checks || [];
  const body = !state.doctor
    ? h("div", { class: "skeleton" })
    : h(
        "div",
        { class: "rows" },
        ...checks.map((check) =>
          h(
            "div",
            { class: "row" },
            h("span", { class: `dot ${check.status === "ok" ? "is-ok" : check.status === "error" ? "is-bad" : "is-warn"}`, "aria-label": check.status }),
            h("div", { class: "row-main" }, h("div", { class: "row-title", text: check.name || check.id }), h("div", { class: "row-sub", text: [check.message, check.fix_hint].filter(Boolean).join(" · ") })),
          ),
        ),
      );
  return card(t("诊断报告"), null, body, [tabs, rerun, actionButton(t("自动修复"), "doctor_fix", null, { ok: t("修复完成") }, "btn-primary")], "card-flush");
}

// ---------- Context ----------

const contextArchive = { session: null, data: null, loading: false, error: null, request: 0, controller: null };

async function loadContextArchive(session) {
  contextArchive.controller?.abort();
  const controller = new AbortController();
  contextArchive.controller = controller;
  const request = ++contextArchive.request;
  Object.assign(contextArchive, { session, data: null, error: null, loading: true });
  render({ animate: false });
  try {
    const data = await api(`/api/context?session=${encodeURIComponent(session)}`, { signal: AbortSignal.any([controller.signal, AbortSignal.timeout(30000)]) });
    if (request !== contextArchive.request) return;
    if (data.compact !== true || data.session !== session || !Array.isArray(data.history) || !Array.isArray(data.blocks) || !Array.isArray(data.segments)) {
      throw new Error(t("归档数据不完整，请更新 CLI 后重试。"));
    }
    for (const row of data.history) {
      if (!Number.isSafeInteger(row.bytes) || row.bytes < 0 || typeof row.kind !== "string" ||
          (row.tool != null && typeof row.tool !== "string")) throw new Error(t("消息元数据格式无效。"));
    }
    // Parse references once; malformed data is a visible error, not an empty archive.
    for (const block of data.blocks) {
      block.refs = JSON.parse(block.full_refs);
      if (!Array.isArray(block.refs) || block.refs.some((ref) => typeof ref !== "string")) throw new Error(t("压缩块引用格式无效。"));
    }
    contextArchive.data = data;
  } catch (error) {
    if (request !== contextArchive.request || controller.signal.aborted) return;
    contextArchive.error = error;
  } finally {
    if (request === contextArchive.request) {
      contextArchive.loading = false;
      if (state.page === "context") render({ animate: false });
    }
  }
}

function contextGrowth(archive) {
  const bytes = (text) => new TextEncoder().encode(text).length;
  const originals = new Map(archive.history.map((row) => [row.reference, row.bytes]));
  const blocks = new Map(archive.blocks.map((block) => [block.id, block]));
  const visibleAt = new Map();
  for (const segment of archive.segments) {
    const size = segment.kind === "block" ? bytes(blocks.get(segment.reference)?.summary || "") : originals.get(segment.reference) || 0;
    const position = segment.kind === "block" ? segment.end_position : segment.position;
    visibleAt.set(position, (visibleAt.get(position) || 0) + size);
  }
  let original = 0;
  let visible = 0;
  const points = [{ index: 0, original: 0, visible: 0 }];
  const stride = Math.max(1, Math.ceil(archive.history.length / 400));
  archive.history.forEach((row, index) => {
    original += originals.get(row.reference) || 0;
    visible += visibleAt.get(row.position) || 0;
    if ((index + 1) % stride === 0 || index === archive.history.length - 1) points.push({ index: index + 1, original, visible });
  });
  const max = Math.max(1, original, visible);
  const width = 600, height = 200, left = 50, right = 584, top = 12, bottom = 166;
  const x = (index) => left + index / Math.max(1, archive.history.length) * (right - left);
  const y = (value) => bottom - value / max * (bottom - top);
  const svg = svgNode("svg", { viewBox: `0 0 ${width} ${height}`, class: "ctx-growth", role: "img", "aria-label": t("归档文本增长：原始 {0} KiB，当前视图 {1} KiB", (original / 1024).toFixed(1), (visible / 1024).toFixed(1)) });
  for (let step = 0; step <= 3; step++) {
    const value = max * step / 3;
    svg.append(svgNode("line", { x1: left, x2: right, y1: y(value), y2: y(value), class: "ctx-grid-line" }));
    const label = svgNode("text", { x: left - 8, y: y(value) + 4, "text-anchor": "end", class: "ctx-axis" });
    label.textContent = (value / 1024).toFixed(0);
    svg.append(label);
  }
  for (const [key, className] of [["original", "ctx-line-original"], ["visible", "ctx-line-visible"]]) {
    svg.append(svgNode("polyline", { points: points.map((point) => `${x(point.index)},${y(point[key])}`).join(" "), class: className }));
  }
  for (const index of [0, archive.history.length]) {
    const label = svgNode("text", { x: x(index), y: bottom + 22, "text-anchor": index ? "end" : "start", class: "ctx-axis" });
    label.textContent = t("{0} 条消息", index);
    svg.append(label);
  }
  return h("div", { class: "ctx-chart" }, h("div", { class: "ctx-legend" },
    h("span", { class: "ctx-original-key", text: t("原始归档") }), h("span", { class: "ctx-visible-key", text: t("当前视图") }), h("span", { class: "muted", text: "KiB" })), svg,
    h("p", { class: "card-note", text: t("按消息顺序累计 JSON UTF-8 体积。当前视图表示现有压缩的分布，不代表历史模型 token 用量；不含摘要包装文本。") }));
}

function contextCompressionBlock(block, messages) {
  const groups = new Map();
  const labels = { user: t("用户消息"), assistant: t("助手消息"), function_call: t("工具调用"), function_call_output: t("工具结果"), reasoning: t("推理"), other: t("其他") };
  const paths = {
    user: "M20 21v-2a6 6 0 0 0-12 0v2M14 11a4 4 0 1 0 0-8 4 4 0 0 0 0 8Z",
    assistant: "M21 11a8 8 0 0 1-8 8H7l-5 3V11a9 9 0 0 1 19 0Z",
    function_call: "m7 7 5 5-5 5M14 17h6",
    function_call_output: "M14 2H6v20h14V8ZM14 2v6h6M9 13h8M9 17h8",
    reasoning: "M9 18h6M9 22h6M8 14a7 7 0 1 1 8 0l-1 4H9Z",
    other: "M5 12h2M11 12h2M17 12h2",
  };
  for (const reference of block.refs) {
    const row = messages.get(reference) || { kind: "other", tool: null };
    const key = JSON.stringify([row.kind, row.tool]);
    if (groups.has(key)) groups.get(key).count++;
    else groups.set(key, { kind: row.kind, tool: row.tool, count: 1 });
  }
  const sorted = [...groups.values()].sort((a, b) => b.count - a.count || `${a.kind}:${a.tool || ""}`.localeCompare(`${b.kind}:${b.tool || ""}`));
  const sources = h("div", { class: "ctx-compression-sources", "aria-label": t("被压缩的内容") });
  for (const group of sorted.slice(0, 5)) {
    const label = group.tool ? group.tool.split(".").pop().split("__").pop() : labels[group.kind] || labels.other;
    const icon = svgNode("svg", { viewBox: "0 0 24 24", class: "ctx-source-icon", "aria-hidden": "true" });
    icon.append(svgNode("path", { d: paths[group.kind] || paths.other }));
    sources.append(h("div", { class: "ctx-source-chip", title: group.tool || label }, icon,
      h("span", { class: "ctx-source-label", text: label }), h("span", { class: "ctx-source-count", text: `×${group.count}` })));
  }
  if (sorted.length > 5) sources.append(h("span", { class: "card-note", text: t("其他 {0} 条", sorted.slice(5).reduce((sum, group) => sum + group.count, 0)) }));
  const details = h("details", { class: "ctx-summary" }, h("summary", { text: t("查看摘要") }));
  details.addEventListener("toggle", () => {
    if (details.open && details.children.length === 1) details.append(h("div", { class: "ctx-summary-text", text: block.summary }));
  });
  return h("div", { class: "ctx-compression" },
    h("div", { class: "ctx-compression-flow" }, sources, h("span", { class: "ctx-brace", "aria-hidden": "true", text: "}" }),
      h("div", { class: "ctx-compression-output" }, h("div", { class: "row-title", text: block.topic || t("精简摘要") }),
        h("p", { class: "card-note", text: t("{0} 条内容 → 1 条摘要", block.refs.length) }),
        h("p", { class: "ctx-summary-preview", text: block.summary.slice(0, 240) }))), details);
}

function contextArchiveCard(sessions, reload) {
  const selected = sessions.find((row) => row.session === contextArchive.session);
  let body;
  if (contextArchive.loading) body = h("div", { class: "empty", role: "status", text: t("正在读取归档…") });
  else if (contextArchive.error) body = h("div", { class: "notice", role: "alert" },
    h("div", null, contextArchive.error.message, technicalDetails(contextArchive.error)), h("button", { class: "btn", type: "button", text: t("重试"), onclick: () => loadContextArchive(contextArchive.session) }));
  else if (!contextArchive.data) body = emptyState(t("选择一个会话"), t("查看上下文增长，以及消息和工具如何合并成精简摘要。"));
  else {
    const archive = contextArchive.data;
    const messages = new Map(archive.history.map((row) => [row.reference, row]));
    const active = archive.blocks.filter((block) => !block.superseded_by);
    const earlier = archive.blocks.filter((block) => block.superseded_by);
    const history = h("details", { class: "ctx-history" }, h("summary", { text: t("历史压缩（{0}）", earlier.length) }));
    history.addEventListener("toggle", () => {
      if (history.open && history.children.length === 1) history.append(h("div", { class: "ctx-inspector-body" }, ...earlier.map((block) => contextCompressionBlock(block, messages))));
    });
    const remaining = archive.segments.filter((segment) => segment.kind === "message").length;
    body = h("div", { class: "ctx-inspector-body" },
      selected ? h("p", { class: "card-note", text: t("当前视图 {0} token · 已节省 {1} token", compact(selected.view_tokens), compact(selected.saved_tokens)) }) : null,
      contextGrowth(archive), h("h4", { text: t("压缩概览") }),
      ...active.map((block) => contextCompressionBlock(block, messages)),
      !archive.blocks.length ? h("p", { class: "card-note", text: t("此会话尚无压缩块。") }) : null,
      remaining ? h("p", { class: "card-note", text: t("尚未压缩 · {0} 条内容", remaining) }) : null,
      earlier.length ? history : null);
  }
  return card(selected?.display || t("上下文详情"), null, body, [reload], "ctx-inspector");
}

async function loadContext() {
  state.contextLoading = true;
  try {
    state.context = await api("/api/context");
    state.contextError = null;
  } catch (error) {
    if (error.status === 401) return;
    state.contextError = error;
  } finally {
    state.contextLoading = false;
  }
  if (state.page === "context") render({ animate: false });
}

function contextSettingsCard(context) {
  const settings = context.settings || {};
  const toggle = h("input", { class: "switch", type: "checkbox", role: "switch", checked: Boolean(settings.enabled), disabled: state.busy, "aria-label": t("启用上下文引擎"), "data-action": "" });
  const save = h("button", { class: "btn btn-primary", type: "submit", text: t("保存设置"), disabled: state.busy });
  const body = h(
    "form",
    { class: "rows" },
    h(
      "div",
      { class: "row" },
      h(
        "div",
        { class: "row-main" },
        h("div", { class: "row-title", text: t("启用上下文引擎"), title: t("保存更改后自动重启运行中的网关并生效") }),
      ),
      toggle,
    ),
    h("div", { class: "row" }, h("span", { class: "row-main row-sub", text: t("保存后自动应用到运行中的网关。") }), save),
  );
  body.addEventListener("submit", async (event) => {
    event.preventDefault();
    const params = { enabled: toggle.checked };
    await runAction(save, "context_configure", params, { ok: t("上下文设置已保存") });
    await loadContext();
  });
  return card(t("上下文引擎"), null, body);
}

function contextMetrics(totals) {
  const cache = totals.cache || {};
  return h(
    "div",
    { class: "grid grid-4" },
    metricCard(t("会话"), totals.sessions || 0),
    metricCard(t("压缩次数"), totals.compressions || 0),
    metricCard(t("节省 token"), totals.saved_tokens || 0),
    metricCard(t("缓存命中"), fixed(cache.hit_percent, 1, "%")),
  );
}

function contextSessionsCard(sessions, totals) {
  if (!sessions.length) {
    return card(t("会话"), null, emptyState(t("暂无会话"), ""));
  }
  const maxSaved = Math.max(1, ...sessions.map((row) => row.saved_tokens || 0));
  const head = [t("会话"), t("消息"), t("压缩次数"), t("节省 token"), t("视图 token"), t("缓存命中"), t("最近活动")].map((label, index) =>
    h("th", { class: index > 0 && index < 6 ? "r" : null, text: label }),
  );
  const body = sessions.map((row) => {
    const cache = row.cache || {};
    const saved = Math.min(1, (row.saved_tokens || 0) / maxSaved);
    const hit = Math.min(1, (cache.hit_percent || 0) / 100);
    return h(
      "tr",
      null,
      h("td", { title: t("{0} · 修订 {1}", row.session, str(row.revision)) }, h("button", {
        class: "ctx-session-button", type: "button", text: row.display,
        "aria-pressed": String(contextArchive.session === row.session),
        onclick: () => loadContextArchive(row.session),
      })),
      h("td", { class: "r", text: compact(row.messages || 0) }),
      h("td", { class: "r", text: compact(row.compressions || 0) }),
      h(
        "td",
        { class: "r" },
        h("div", { text: compact(row.saved_tokens || 0) }),
        h("div", { class: "progress", style: { marginTop: "4px" }, role: "progressbar", "aria-label": t("节省 token 占比"), "aria-valuemin": "0", "aria-valuemax": "100", "aria-valuenow": String(Math.round(saved * 100)) },
          h("div", { class: "progress-bar", style: { transform: "scaleX(" + fixed(saved, 3, "") + ")" } })),
      ),
      h("td", { class: "r", text: compact(row.view_tokens || 0) }),
      h(
        "td",
        { class: "r" },
        h("div", { text: fixed(cache.hit_percent, 1, "%") }),
        cache.hit_percent == null ? null : h("div", { class: "progress", style: { marginTop: "4px" }, role: "progressbar", "aria-label": t("缓存命中率"), "aria-valuemin": "0", "aria-valuemax": "100", "aria-valuenow": String(Math.round(hit * 100)) },
          h("div", { class: "progress-bar", style: { transform: "scaleX(" + fixed(hit, 3, "") + ")" } })),
      ),
      h("td", { class: "r", text: timeAgo((row.updated_at || 0) * 1000) }),
    );
  });
  const cache = totals.cache || {};
  const foot = h(
    "tfoot",
    null,
    h(
      "tr",
      null,
      h("td", { text: t("合计") }),
      h("td", { class: "r", text: compact(totals.messages || 0) }),
      h("td", { class: "r", text: compact(totals.compressions || 0) }),
      h("td", { class: "r", text: compact(totals.saved_tokens || 0) }),
      h("td", { class: "r", text: compact(totals.view_tokens || 0) }),
      h("td", { class: "r", text: fixed(cache.hit_percent, 1, "%") }),
      h("td", { class: "r", text: compact(cache.turns || 0) + t(" 轮") }),
    ),
  );
  return card(t("会话"), null, h("div", { class: "table-wrap" }, h("table", { class: "table" }, h("thead", null, h("tr", null, head)), h("tbody", null, body), foot)), null, "card-flush ctx-sessions");
}

RENDERERS.context = () => {
  const reload = h("button", { class: "btn btn-ghost", type: "button", text: t("刷新"), disabled: state.contextLoading,
    onclick: async () => { await loadContext(); if (contextArchive.session) await loadContextArchive(contextArchive.session); } });
  if (!state.context) {
    const body = state.contextError
      ? h("div", { class: "notice", role: "alert" }, h("span", { class: "dot is-bad notice-mark", "aria-hidden": "true" }), h("div", null, h("strong", { text: t("无法读取上下文统计") }), h("div", { class: "card-note", text: state.contextError.message }), technicalDetails(state.contextError)))
      : h("div", { class: "skeleton" });
    return [card(t("上下文引擎"), null, body, [reload], "card-flush")];
  }
  const context = state.context;
  const sessions = context.sessions || [];
  const totals = context.totals || { cache: {}, sessions: sessions.length };
  return [contextSettingsCard(context), contextMetrics(totals), h("div", { class: "ctx-workspace" },
    contextSessionsCard(sessions, totals), contextArchiveCard(sessions, reload))];
};

// ---------- Boot ----------

function boot() {
  buildNav();
  new MutationObserver(() => {
    for (const view of livePluginPanels) if (!view.iframe.isConnected) view.close();
  }).observe($("#view"), { childList: true, subtree: true });
  window.matchMedia("(prefers-color-scheme: dark)").addEventListener("change", () => {
    const theme = panelThemeSnapshot();
    for (const view of livePluginPanels) view.port?.postMessage({ type: "mixin:theme", theme });
  });
  document.addEventListener("visibilitychange", () => {
    for (const view of livePluginPanels) view.port?.postMessage({ type: "mixin:visibility", visible: pluginPageVisible(view) });
  });
  const { page, token, pluginPage } = readHash();
  if (page && PAGES.some((candidate) => candidate.id === page)) state.page = page;
  // Drop the token from the address bar and history right away.
  history.replaceState(null, "", `#${state.page}`);
  $("#refresh").addEventListener("click", () => {
    refresh(true);
    if (state.page === "apps") loadAgents();
    if (state.page === "plugins") reloadPlugins();
    if (state.page === "providers" && svc.tab === "plugin") void loadNativePluginStatus();
  });
  $("#sheet-close").addEventListener("click", closeSheet);
  $("#plugin-page-close").addEventListener("click", () => closeDialog($("#plugin-page")));
  $("#plugin-page").addEventListener("close", () => {
    if (!$("#plugin-page").open) teardownPluginPage();
  });
  $("#sheet").addEventListener("cancel", (event) => {
    event.preventDefault();
    closeSheet();
  });
  $("#sheet").addEventListener("click", (event) => {
    if (pluginView.detail && event.target === event.currentTarget) closeSheet();
  });
  $("#sheet").addEventListener("close", (event) => {
    if (event.currentTarget.open) return;
    if (pluginPageView.covered) {
      pluginPageView.covered = false;
      pluginPageView.onVisibility?.();
    }
    const detail = pluginView.detail;
    if (!detail) return;
    pluginView.detail = null;
    detail.root.replaceChildren();
    event.currentTarget.classList.remove("plugin-dialog");
    if (state.page === "plugins") {
      const focus = detail.origin?.isConnected && $("#view").contains(detail.origin) ? detail.origin
        : $(`[data-plugin-id="${CSS.escape(detail.id)}"]`, $("#view")) || $("#plugin-tabs button[aria-pressed=true]");
      focus?.focus({ preventScroll: true });
    }
  });
  $("#gate-form").addEventListener("submit", (event) => {
    event.preventDefault();
    const value = $("#gate-token").value.trim();
    if (value) enterPanel(value);
  });
  window.addEventListener("popstate", followPanelLocation);
  window.addEventListener("hashchange", followPanelLocation);
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "visible" && state.token) refresh(false);
    else clearTimeout(state.timer);
  });
  const saved = token || sessionStorage.getItem(TOKEN_KEY);
  if (saved) enterPanel(saved, pluginPage);
  else showGate();
}

boot();
