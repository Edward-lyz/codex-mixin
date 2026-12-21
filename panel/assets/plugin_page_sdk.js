// Sandboxed plugin page runtime. This file is served from the first-party
// panel origin and runs inside an iframe with sandbox="allow-scripts" (opaque
// origin). It never receives the panel token: the page document, options and
// RPC results arrive over a private MessagePort established with the parent
// panel page after a source/type-validated handshake.
"use strict";

(() => {
  const SVG_NS = "http://www.w3.org/2000/svg";
  const READ_CAPABILITIES = new Map([
    ["usage:summary", "host.read.usage_summary@1"],
    ["usage:day", "host.read.usage_day@1"],
    ["providers:list", "host.read.providers_list@1"],
  ]);
  const DEFAULT_REQUEST_TIMEOUT_MS = 20000;
  const MAX_MARKUP_NODES = 20000;
  const MAX_MARKUP_DEPTH = 96;
  const MAX_ATTRIBUTE_LENGTH = 20000;
  // Writing the host clipboard is a privileged side effect. This local check
  // is only defense in depth: the parent panel independently requires its own
  // confirmation because plugin scripts share this realm and can tamper with
  // JavaScript-side checks.
  const COPY_GESTURE_WINDOW_MS = 5000;
  const nowFn = Date.now.bind(Date);
  let lastGestureAt = -Infinity;
  for (const type of ["pointerdown", "mousedown", "touchstart", "keydown"]) {
    window.addEventListener(type, (event) => {
      if (event.isTrusted) lastGestureAt = nowFn();
    }, { capture: true, passive: true });
  }

  // Palette mirrors the panel tokens in panel/assets/app.css. The host sends
  // only the theme mode; pages style themselves with --magpie-* variables.
  const LIGHT_PALETTE = {
    bg: "#ffffff",
    card: "#f6f6f7",
    fg: "#37352f",
    muted: "#6b6a65",
    line: "#e6e5e3",
    accent: "#2383e2",
    "accent-soft": "rgba(35, 131, 226, 0.14)",
    red: "#e03e3e",
    green: "#2b9a66",
    amber: "#d9730d",
    shadow: "0 1px 3px rgba(0, 0, 0, 0.08)",
    tint: "rgba(35, 131, 226, 0.08)",
    font: '-apple-system, BlinkMacSystemFont, "Segoe UI", "PingFang SC", "Microsoft YaHei", system-ui, sans-serif',
    code: 'ui-monospace, SFMono-Regular, Menlo, Consolas, monospace',
  };
  const DARK_PALETTE = {
    ...LIGHT_PALETTE,
    bg: "#191919",
    card: "#232323",
    fg: "#e6e6e5",
    muted: "#a3a29e",
    line: "#333333",
    "accent-soft": "rgba(35, 131, 226, 0.22)",
    red: "#ff7369",
    green: "#35a872",
    amber: "#ffa344",
    shadow: "0 1px 3px rgba(0, 0, 0, 0.4)",
    tint: "rgba(35, 131, 226, 0.12)",
  };

  // Markup is parsed inertly and rebuilt from this whitelist. Anything that
  // can execute, navigate, fetch or style through attributes is dropped.
  const HTML_TAGS = new Set([
    "a", "abbr", "article", "aside", "b", "blockquote", "br", "button",
    "caption", "cite", "code", "col", "colgroup", "dd", "defs", "details",
    "dfn", "div", "dl", "dt", "em", "fieldset", "figcaption", "figure",
    "footer", "form", "h1", "h2", "h3", "h4", "h5", "h6", "header", "hr",
    "i", "input", "kbd", "label", "legend", "li", "main", "mark", "meter",
    "nav", "ol", "optgroup", "option", "p", "pre", "progress", "q", "s",
    "samp", "section", "select", "small", "span", "strong", "summary",
    "table", "tbody", "td", "textarea", "tfoot", "th", "thead", "time",
    "tr", "u", "ul", "var",
  ]);
  const SVG_TAGS = new Set([
    "circle", "clipPath", "defs", "ellipse", "g", "line", "linearGradient",
    "path", "polygon", "polyline", "radialGradient", "rect", "stop", "svg",
    "text", "tspan",
  ]);
  const GLOBAL_ATTRS = new Set([
    "class", "dir", "hidden", "id", "lang", "role", "tabindex", "title",
  ]);
  const HTML_ATTRS = new Set([
    "autocomplete", "checked", "cols", "colspan", "disabled", "for", "headers",
    "high", "inputmode", "label", "low", "max", "maxlength", "min", "minlength",
    "multiple", "name", "novalidate", "open", "optimum", "pattern", "placeholder",
    "readonly", "required", "reversed", "rows", "rowspan", "scope", "selected",
    "size", "span", "start", "step", "type", "value", "wrap",
  ]);
  const TYPE_VALUES = new Set([
    "button", "checkbox", "color", "date", "datetime-local", "email", "hidden",
    "month", "number", "password", "range", "reset", "search", "submit", "tel",
    "text", "time", "url", "week",
  ]);
  const HTML_BOOL_TYPE_VALUES = new Set(["button", "reset", "submit"]);
  const SVG_ATTRS = new Map(Object.entries({
    "aria-hidden": "aria-hidden",
    "clip-rule": "clip-rule",
    "cx": "cx",
    "cy": "cy",
    "d": "d",
    "dominant-baseline": "dominant-baseline",
    "fill": "fill",
    "fill-opacity": "fill-opacity",
    "fill-rule": "fill-rule",
    "focusable": "focusable",
    "font-family": "font-family",
    "font-size": "font-size",
    "font-weight": "font-weight",
    "gradienttransform": "gradientTransform",
    "gradientunits": "gradientUnits",
    "offset": "offset",
    "opacity": "opacity",
    "points": "points",
    "preserveaspectratio": "preserveAspectRatio",
    "r": "r",
    "rx": "rx",
    "ry": "ry",
    "stop-color": "stop-color",
    "stop-opacity": "stop-opacity",
    "stroke": "stroke",
    "stroke-dasharray": "stroke-dasharray",
    "stroke-linecap": "stroke-linecap",
    "stroke-linejoin": "stroke-linejoin",
    "stroke-miterlimit": "stroke-miterlimit",
    "stroke-opacity": "stroke-opacity",
    "stroke-width": "stroke-width",
    "text-anchor": "text-anchor",
    "transform": "transform",
    "viewbox": "viewBox",
    "x": "x",
    "x1": "x1",
    "x2": "x2",
    "y": "y",
    "y1": "y1",
    "y2": "y2",
  }));
  const SAFE_PAINT = /^(?:none|currentcolor|[a-z]+|#[0-9a-f]{3,8}|url\(\s*#[a-z0-9_-]+\s*\))$/i;
  const SAFE_PATH = /^[0-9a-z.,+\-()\s]*$/i;

  const root = document.documentElement;
  const parentWindow = window.parent;

  let port = null;
  let initialized = false;
  let requestSeq = 0;
  const pending = new Map();
  let currentTheme = { dark: false, lang: "en", locale: "" };
  let currentContext = {};
  let visible = true;
  let busyState = false;
  let optionsState = {};
  let permissionsState = [];
  let serviceMethods = [];
  const themeListeners = new Set();
  const visibilityListeners = new Set();
  const actionListeners = new Set();
  let queuedAction = null;
  let resolveReady;
  let rejectReady;
  const ready = new Promise((resolve, reject) => {
    resolveReady = resolve;
    rejectReady = reject;
  });
  // Avoid an unhandled rejection warning if a page never observes ready.
  ready.catch(() => {});

  const mixin = {
    ready,
    get theme() { return { ...currentTheme, tokens: { ...currentTheme.tokens } }; },
    get context() { return currentContext; },
    get visible() { return visible; },
    get busy() { return busyState; },
    set busy(value) {
      setBusy(Boolean(value));
      if (port) port.postMessage({ type: "mixin:busy", busy: busyState });
    },
    onTheme(callback) {
      if (typeof callback !== "function") return () => {};
      themeListeners.add(callback);
      return () => themeListeners.delete(callback);
    },
    onVisibility(callback) {
      if (typeof callback !== "function") return () => {};
      visibilityListeners.add(callback);
      return () => visibilityListeners.delete(callback);
    },
    onAction(callback) {
      if (typeof callback !== "function") return () => {};
      actionListeners.add(callback);
      if (queuedAction) {
        const action = queuedAction;
        queuedAction = null;
        queueMicrotask(() => callback(action));
      }
      return () => actionListeners.delete(callback);
    },
    options: {
      get() {
        return request("options.get", {}).then((value) => {
          if (isPlainObject(value)) optionsState = { ...value };
          return { ...optionsState };
        });
      },
      set(values) {
        if (!isPlainObject(values)) {
          return Promise.reject(new TypeError("options must be a plain object"));
        }
        if (!hasPermission("ui.page.options@1")) {
          return Promise.reject(capabilityError("ui.page.options@1"));
        }
        return request("options.set", { values }).then((value) => {
          if (isPlainObject(value)) optionsState = { ...value };
          return { ...optionsState };
        });
      },
    },
    read(name, params = {}) {
      const capability = READ_CAPABILITIES.get(name);
      if (!capability || !hasPermission(capability)) {
        return Promise.reject(capabilityError(capability || String(name)));
      }
      if (!isPlainObject(params)) return Promise.reject(new TypeError("read params must be an object"));
      return request("read", { name, params });
    },
    copy(text) {
      if (typeof text !== "string" || text.length > 200000) {
        return Promise.reject(new TypeError("copy expects a string of at most 200000 characters"));
      }
      if (nowFn() - lastGestureAt > COPY_GESTURE_WINDOW_MS) {
        const error = new Error("copy requires a recent user gesture");
        error.code = "user_gesture_required";
        return Promise.reject(error);
      }
      return request("copy", { text });
    },
    openPlugin(pluginId) {
      if (typeof pluginId !== "string" || !/^[a-z0-9_-]{1,64}$/.test(pluginId)) {
        return Promise.reject(new TypeError("invalid plugin id"));
      }
      return request("openPlugin", { pluginId });
    },
    plugin: {
      open(name) { return request("plugin.open", { name }); },
    },
    service: {
      get methods() { return [...serviceMethods]; },
      call(method, params = {}) {
        if (!serviceMethods.includes(method)) return Promise.reject(capabilityError("ui.page.service@1"));
        if (!isPlainObject(params)) return Promise.reject(new TypeError("service params must be an object"));
        return request("service", { method, params });
      },
    },
    text: {
      copy(text) { return request("text.copy", { text }); },
    },
    open(url) { return request("url.open", { url }); },
    asset(path) { return request("asset", { path }); },
    image: {
      copy(png) { return request("image.copy", { png }); },
      save(png, name) { return request("image.save", { png, name }); },
    },
  };

  Object.defineProperty(window, "mixin", {
    value: mixin,
    configurable: false,
    enumerable: true,
    writable: false,
  });

  function isPlainObject(value) {
    return Boolean(value) && typeof value === "object" && !Array.isArray(value);
  }

  function hasPermission(name) {
    return permissionsState.includes(name);
  }

  function capabilityError(name) {
    const error = new Error(`capability not granted: ${name}`);
    error.code = "capability_denied";
    return error;
  }

  function setBusy(value) {
    busyState = Boolean(value);
  }

  function request(method, params) {
    return new Promise((resolve, reject) => {
      if (!port) {
        reject(new Error("plugin page is not connected to the panel"));
        return;
      }
      const id = ++requestSeq;
      const timer = setTimeout(() => {
        pending.delete(id);
        reject(new Error("plugin page request timed out"));
      }, DEFAULT_REQUEST_TIMEOUT_MS);
      pending.set(id, { resolve, reject, timer });
      port.postMessage({ type: "mixin:request", id, method, params });
    });
  }

  function onPortMessage(event) {
    const message = event.data;
    if (!isPlainObject(message)) return;
    switch (message.type) {
      case "mixin:result": {
        const entry = pending.get(message.id);
        if (!entry) return;
        pending.delete(message.id);
        clearTimeout(entry.timer);
        if (message.ok) {
          entry.resolve(message.result);
        } else {
          const error = new Error(message.error?.message || "plugin page request failed");
          error.code = message.error?.code || "request_failed";
          entry.reject(error);
        }
        break;
      }
      case "mixin:theme":
        applyTheme(message.theme);
        for (const listener of [...themeListeners]) {
          try { listener(mixin.theme); } catch { /* page listener errors stay in the sandbox */ }
        }
        break;
      case "mixin:visibility":
        visible = Boolean(message.visible);
        for (const listener of [...visibilityListeners]) {
          try { listener(visible); } catch { /* page listener errors stay in the sandbox */ }
        }
        break;
      case "mixin:action":
        if (actionListeners.size === 0) queuedAction = message.action;
        for (const listener of [...actionListeners]) {
          try { listener(message.action); } catch { /* page listener errors stay in the sandbox */ }
        }
        break;
      case "mixin:busy":
        setBusy(message.busy);
        break;
      default:
        break;
    }
  }

  function applyTheme(input) {
    const theme = isPlainObject(input) ? input : {};
    currentTheme = {
      dark: Boolean(theme.dark),
      lang: theme.lang === "zh" ? "zh" : "en",
      locale: typeof theme.locale === "string" ? theme.locale : "",
      wall: Boolean(theme.wall),
      tokens: { ...(theme.dark ? DARK_PALETTE : LIGHT_PALETTE), ...theme.tokens },
    };
    for (const [name, value] of Object.entries(currentTheme.tokens)) {
      root.style.setProperty(`--magpie-${name}`, value);
    }
    root.style.colorScheme = currentTheme.dark ? "dark" : "light";
    root.dataset.theme = currentTheme.dark ? "dark" : "light";
    if (currentTheme.locale) root.lang = currentTheme.locale;
    else root.lang = currentTheme.lang === "zh" ? "zh-CN" : "en";
  }

  function reportPageError(error, where) {
    const raw = error && typeof error === "object" && "message" in error ? error.message : String(error);
    const message = `${where}: ${String(raw || "unknown error")}`.slice(0, 500);
    try { console.error(message); } catch { /* console is best-effort */ }
    if (port) {
      try { port.postMessage({ type: "mixin:pageError", message }); } catch { /* ignore */ }
    }
  }

  window.addEventListener("error", (event) => {
    reportPageError(event.error || event.message || "script error", "error");
  });
  window.addEventListener("unhandledrejection", (event) => {
    reportPageError(event.reason, "unhandledrejection");
  });

  // ---------- Inert HTML sanitizer ----------

  function safePaint(value) {
    const trimmed = String(value || "").trim();
    if (trimmed.length > 128) return false;
    return SAFE_PAINT.test(trimmed);
  }

  function sanitizeNode(node, stats, depth) {
    if (depth > MAX_MARKUP_DEPTH) throw new Error("page markup is nested too deeply");
    if (stats.nodes++ > MAX_MARKUP_NODES) throw new Error("page markup is too large");
    if (node.nodeType === Node.TEXT_NODE) {
      return document.createTextNode(node.nodeValue || "");
    }
    if (node.nodeType !== Node.ELEMENT_NODE) return null;
    const localName = (node.localName || "").toLowerCase();
    const svgCanonical = Array.from(SVG_TAGS).find((tag) => tag.toLowerCase() === localName);
    const isSvg = node.namespaceURI === SVG_NS && Boolean(svgCanonical);
    if (!isSvg && !HTML_TAGS.has(localName)) return null;
    const element = isSvg
      ? document.createElementNS(SVG_NS, svgCanonical)
      : document.createElement(localName);
    for (const attribute of Array.from(node.attributes)) {
      const rawName = attribute.name;
      const lower = rawName.toLowerCase();
      const value = attribute.value;
      if (value.length > MAX_ATTRIBUTE_LENGTH) continue;
      if (lower === "xmlns" && isSvg) {
        if (value === SVG_NS) element.setAttribute("xmlns", value);
        continue;
      }
      if (rawName.includes(":")) continue;
      let outName = null;
      if (/^(aria|data)-[a-z0-9_-]{1,48}$/.test(lower)) {
        outName = lower;
      } else if (isSvg && SVG_ATTRS.has(lower)) {
        outName = SVG_ATTRS.get(lower);
      } else if (GLOBAL_ATTRS.has(lower) || HTML_ATTRS.has(lower)) {
        outName = lower;
      }
      if (!outName) continue;
      if (outName === "type") {
        const normalized = value.toLowerCase();
        const allowed = isSvg ? false : (localName === "button" || localName === "input")
          ? (localName === "button" ? HTML_BOOL_TYPE_VALUES.has(normalized) || normalized === "button" : TYPE_VALUES.has(normalized))
          : (localName === "ol" ? /^[1aAiI]$/.test(value) : HTML_BOOL_TYPE_VALUES.has(normalized));
        if (!allowed) continue;
        element.setAttribute("type", value);
        continue;
      }
      if (isSvg && (outName === "fill" || outName === "stroke") && !safePaint(value)) continue;
      if (isSvg && ["d", "points", "transform", "gradientTransform"].includes(outName) && !SAFE_PATH.test(value)) continue;
      element.setAttribute(outName, value);
    }
    for (const child of Array.from(node.childNodes)) {
      const clean = sanitizeNode(child, stats, depth + 1);
      if (clean) element.appendChild(clean);
    }
    return element;
  }

  function sanitizeCss(source) {
    return String(source)
      // External stylesheet loads and legacy script hooks are never allowed.
      .replace(/@import[^;]*(?:;|$)/gi, "")
      .replace(/expression\s*\(/gi, "(")
      .replace(/expression\s*\(/gi, "(")
      .replace(/behavior\s*:[^;}]*/gi, "");
  }

  function loadStyles(sources) {
    for (const source of sources) {
      if (typeof source !== "string" || !source.trim()) continue;
      const url = URL.createObjectURL(new Blob([sanitizeCss(source)], { type: "text/css" }));
      const link = document.createElement("link");
      link.rel = "stylesheet";
      link.href = url;
      link.addEventListener("load", () => URL.revokeObjectURL(url), { once: true });
      link.addEventListener("error", () => URL.revokeObjectURL(url), { once: true });
      document.head.appendChild(link);
    }
  }

  function loadScript(source) {
    const text = typeof source === "string" ? source : "";
    if (!text.trim()) return Promise.resolve();
    const url = URL.createObjectURL(new Blob([text], { type: "text/javascript" }));
    return new Promise((resolve, reject) => {
      const script = document.createElement("script");
      script.src = url;
      script.async = false;
      script.addEventListener("load", () => { URL.revokeObjectURL(url); resolve(); }, { once: true });
      script.addEventListener("error", () => {
        URL.revokeObjectURL(url);
        reject(new Error("plugin script failed to load"));
      }, { once: true });
      document.head.appendChild(script);
    });
  }

  async function loadScripts(sources) {
    for (const source of sources) {
      await loadScript(source);
    }
  }

  function renderPage(page) {
    if (!hasPermission("ui.page@1")) {
      throw capabilityError("ui.page@1");
    }
    const html = typeof page.html === "string" ? page.html : "";
    const parsed = new DOMParser().parseFromString(html, "text/html");
    const title = (parsed.title || "").trim().slice(0, 200);
    if (title) document.title = title;
    const lang = parsed.documentElement.getAttribute("lang");
    if (lang && /^[A-Za-z]{2,3}(-[A-Za-z0-9]{2,8})*$/.test(lang)) root.lang = lang;
    const stats = { nodes: 0 };
    const fragment = document.createDocumentFragment();
    for (const child of Array.from(parsed.body.childNodes)) {
      const clean = sanitizeNode(child, stats, 0);
      if (clean) fragment.appendChild(clean);
    }
    document.body.replaceChildren(fragment);
    document.addEventListener("submit", (event) => event.preventDefault(), true);
    document.addEventListener("click", (event) => {
      const target = event.target instanceof Element ? event.target : null;
      if (target?.closest("a, [data-mixin-no-navigation]")) event.preventDefault();
    }, true);
    loadStyles(Array.isArray(page.styles) ? page.styles : []);
    return loadScripts(Array.isArray(page.scripts) ? page.scripts : []);
  }

  // ---------- Parent handshake ----------

  function onInit(event) {
    if (initialized) return;
    if (event.source !== parentWindow) return;
    const message = event.data;
    if (!isPlainObject(message) || message.type !== "mixin:init") return;
    const candidate = event.ports && event.ports[0];
    if (!candidate || typeof candidate.postMessage !== "function") return;
    initialized = true;
    window.removeEventListener("message", onInit);
    port = candidate;
    port.onmessage = onPortMessage;
    port.start?.();

    const page = isPlainObject(message.page) ? message.page : {};
    permissionsState = Array.isArray(page.permissions)
      ? page.permissions.filter((item) => typeof item === "string")
      : [];
    serviceMethods = Array.isArray(page.service) ? page.service.filter((method) => typeof method === "string") : [];
    optionsState = isPlainObject(page.options) ? { ...page.options } : {};
    currentContext = isPlainObject(message.context) ? { ...message.context } : {};
    visible = currentContext.visible !== false;
    applyTheme(message.theme);
    setBusy(false);

    if (!hasPermission("ui.page@1")) {
      rejectReady(capabilityError("ui.page@1"));
      reportPageError(capabilityError("ui.page@1"), "init");
      return;
    }
    resolveReady(mixin.theme);
    Promise.resolve()
      .then(() => renderPage(page))
      .then(() => {
        if (page.panel) {
          new ResizeObserver(() => port.postMessage({
            type: "mixin:size", height: Math.ceil(document.body.getBoundingClientRect().height),
          })).observe(document.body);
        }
      })
      .catch((error) => reportPageError(error, "page"));
  }

  window.addEventListener("message", onInit);
  if (parentWindow !== window) {
    parentWindow.postMessage({ type: "mixin:hello" }, "*");
  }
})();
