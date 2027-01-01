import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import vm from "node:vm";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const BACKGROUND_SRC = fs.readFileSync(path.join(__dirname, "background.js"), "utf8");
const BOOTSTRAP_SRC = fs.readFileSync(path.join(__dirname, "bootstrap_capture.js"), "utf8");
const CONTENT_SRC = fs.readFileSync(path.join(__dirname, "content_gemini.js"), "utf8");
const POPUP_SRC = fs.readFileSync(path.join(__dirname, "popup.js"), "utf8");

function createMockBackgroundEnv({
  initialTabs = [],
  fetchHandler = null,
  localStore = new Map(),
  sessionStore = new Map(),
  disableSessionStorage = false,
} = {}) {
  const tabs = new Map();
  let nextTabId = 500;
  for (const t of initialTabs) {
    tabs.set(t.id, { ...t });
    if (t.id >= nextTabId) nextTabId = t.id + 1;
  }

  const calls = {
    tabsCreate: [],
    tabsUpdate: [],
    tabsSendMessage: [],
    fetch: [],
    alarmsCreate: [],
  };
  const alarmsStore = new Map();

  const listeners = {
    onCreated: [],
    onUpdated: [],
    onRemoved: [],
    onMessage: [],
    onAlarm: [],
    onInstalled: [],
    onStartup: [],
  };

  let sendMessageMock = async (_tabId, _msg) => ({ ok: true, started: true });

  function matchesUrlPattern(url, patterns) {
    if (!url) return false;
    const list = Array.isArray(patterns) ? patterns : [patterns];
    return list.some((pat) => {
      const re = new RegExp(
        "^" +
          String(pat)
            .replace(/[.+?^${}()|[\]\\]/g, "\\$&")
            .replace(/\*/g, ".*") +
          "$",
        "i"
      );
      return re.test(url);
    });
  }

  const TEST_EXT_ID = "ap-test-ext-id";
  const chrome = {
    runtime: {
      id: TEST_EXT_ID,
      getURL: (p = "") => `chrome-extension://${TEST_EXT_ID}/${String(p || "").replace(/^\/+/, "")}`,
      getManifest: () => ({ version: "0.2.5" }),
      onInstalled: { addListener: (fn) => listeners.onInstalled.push(fn) },
      onStartup: { addListener: (fn) => listeners.onStartup.push(fn) },
      onMessage: { addListener: (fn) => listeners.onMessage.push(fn) },
    },
    alarms: {
      get: (name, cb) => {
        const val = alarmsStore.get(name) || null;
        if (typeof cb === "function") cb(val);
        return Promise.resolve(val);
      },
      create: (name, info) => {
        const rec = { name, ...(info || {}) };
        alarmsStore.set(name, rec);
        calls.alarmsCreate.push(rec);
      },
      onAlarm: { addListener: (fn) => listeners.onAlarm.push(fn) },
    },
    storage: {
      local: {
        get: async (keys) => {
          const out = {};
          const list = Array.isArray(keys) ? keys : [keys];
          for (const k of list) {
            if (localStore.has(k)) out[k] = structuredClone(localStore.get(k));
          }
          return out;
        },
        set: async (obj) => {
          for (const [k, v] of Object.entries(obj || {})) {
            localStore.set(k, structuredClone(v));
          }
        },
      },
      session: disableSessionStorage
        ? undefined
        : {
            get: async (keys) => {
              const out = {};
              const list = Array.isArray(keys) ? keys : [keys];
              for (const k of list) {
                if (sessionStore.has(k)) out[k] = structuredClone(sessionStore.get(k));
              }
              return out;
            },
            set: async (obj) => {
              for (const [k, v] of Object.entries(obj || {})) {
                sessionStore.set(k, structuredClone(v));
              }
            },
          },
    },
    tabs: {
      onCreated: { addListener: (fn) => listeners.onCreated.push(fn) },
      onUpdated: { addListener: (fn) => listeners.onUpdated.push(fn) },
      onRemoved: { addListener: (fn) => listeners.onRemoved.push(fn) },
      get: async (id) => {
        if (!tabs.has(id)) throw new Error(`No tab with id ${id}`);
        return { ...tabs.get(id) };
      },
      query: async (q = {}) => {
        const out = [];
        for (const t of tabs.values()) {
          if (!q.url || matchesUrlPattern(t.pendingUrl || t.url || "", q.url)) {
            out.push({ ...t });
          }
        }
        return out;
      },
      create: async (opts) => {
        calls.tabsCreate.push({ ...opts });
        const tab = {
          id: nextTabId++,
          url: opts.url || "about:blank",
          pendingUrl: opts.url || undefined,
          active: opts.active !== undefined ? opts.active : true,
          lastAccessed: Date.now(),
        };
        tabs.set(tab.id, tab);
        return { ...tab };
      },
      update: async (id, opts) => {
        calls.tabsUpdate.push({ tabId: id, ...opts });
        const cur = tabs.get(id) || { id };
        const next = { ...cur, ...opts };
        if (opts.url) next.pendingUrl = opts.url;
        tabs.set(id, next);
        return { ...next };
      },
      sendMessage: async (tabId, msg) => {
        calls.tabsSendMessage.push({ tabId, msg });
        return await sendMessageMock(tabId, msg);
      },
    },
  };

  let activeFetchHandler =
    fetchHandler ||
    (async (url, opts) => {
      if (url.includes("/workcell/api/bridge/status")) {
        const parsedPort = Number((String(url).match(/:(\d+)/) || [])[1]) || 18090;
        return {
          ok: true,
          status: 200,
          text: async () =>
            JSON.stringify({
              ok: true,
              port: parsedPort,
              mcp_url: `http://127.0.0.1:${parsedPort}/mcp`,
              workspace_root: "/tmp/ws",
              bridge: {
                connected: true,
                active_gemini_tabs: 1,
                active_sessions: [],
                circuit_breaker_until_unix: 0,
                extension_version: "0.2.5",
              },
              expected_extension_version: "0.2.5",
              extension_outdated: false,
              active_browser_tasks: 0,
              running_browser_tasks: 0,
              queued_browser_tasks: 0,
              circuit_breaker_until_unix: 0,
              circuit_breaker_reason: null,
              max_browser_concurrency: 1,
            }),
        };
      }
      if (url.includes("/workcell/api/bridge/heartbeat")) {
        return {
          ok: true,
          status: 200,
          text: async () =>
            JSON.stringify({
              ok: true,
              workspace_root: "/tmp/ws",
              max_browser_concurrency: 1,
              pending_tasks: [],
              cancelled_tasks: [],
            }),
        };
      }
      return {
        ok: true,
        status: 200,
        text: async () => JSON.stringify({ ok: true, result: { ok: true } }),
      };
    });

  const mockFetch = async (url, opts = {}) => {
    const parsedBody = opts.body ? JSON.parse(opts.body) : null;
    calls.fetch.push({ url, method: opts.method || "GET", body: parsedBody, headers: opts.headers });
    return await activeFetchHandler(url, opts, parsedBody);
  };

  const hooks = {};
  const context = vm.createContext({
    chrome,
    fetch: mockFetch,
    URL,
    URLSearchParams,
    AbortController,
    setTimeout,
    clearTimeout,
    setInterval: () => 0,
    clearInterval: () => {},
    navigator: { userAgent: "Chrome/131.0.0.0" },
    console,
    Date,
    Math,
    Map,
    Set,
    Promise,
    JSON,
    Number,
    String,
    Boolean,
    Array,
    Object,
    RegExp,
    Error,
    __AP_TEST_HOOKS__: hooks,
  });
  context.globalThis = context;

  vm.runInContext(BACKGROUND_SRC, context, { filename: "background.js" });

  function dispatchMessage(
    msg,
    tabId = null,
    tabUrl = "https://gemini.google.com/app",
    senderOverride = null
  ) {
    return new Promise((resolve, reject) => {
      const sender =
        senderOverride !== null
          ? senderOverride
          : tabId != null
          ? { id: TEST_EXT_ID, tab: { id: tabId, url: tabUrl }, url: tabUrl }
          : { id: TEST_EXT_ID, url: `chrome-extension://${TEST_EXT_ID}/popup.html` };
      let settled = false;
      const sendResponse = (resp) => {
        if (!settled) {
          settled = true;
          resolve(resp);
        }
      };
      try {
        for (const fn of listeners.onMessage) {
          fn(msg, sender, sendResponse);
        }
      } catch (err) {
        if (!settled) {
          settled = true;
          reject(err);
        }
      }
    });
  }

  async function flushMicrotasks(ticks = 6) {
    for (let i = 0; i < ticks; i++) {
      await new Promise((r) => setImmediate(r));
    }
  }

  return {
    bg: hooks.background,
    tabs,
    calls,
    listeners,
    sessionStore,
    localStore,
    dispatchMessage,
    flushMicrotasks,
    setSendMessageMock: (fn) => {
      sendMessageMock = fn;
    },
    setFetchHandler: (fn) => {
      activeFetchHandler = fn;
    },
  };
}

// ── Lightweight DOM mock for content_gemini.js unit tests ──

class MockNode {
  constructor(nodeType) {
    this.nodeType = nodeType;
    this.parentElement = null;
    this.childNodes = [];
  }
  get isConnected() {
    let cur = this;
    while (cur) {
      if (cur._isRootDocument) return true;
      cur = cur.parentElement;
    }
    return false;
  }
}

class MockTextNode extends MockNode {
  constructor(value) {
    super(3);
    this.nodeValue = String(value);
  }
}

class MockElement extends MockNode {
  constructor(tagName, { attrs = {}, classes = [], style = {}, rect = null, children = [] } = {}) {
    super(1);
    this.tagName = String(tagName).toUpperCase();
    this.attrs = { ...attrs };
    this.classes = new Set(classes);
    this.style = { display: "", visibility: "visible", opacity: "1", ...style };
    this._rect = rect || { left: 10, top: 10, right: 120, bottom: 40, width: 110, height: 30 };
    this.disabled = Boolean(attrs.disabled);
    this.readOnly = Boolean(attrs.readonly);
    this.classList = {
      contains: (c) => this.classes.has(c),
      add: (c) => this.classes.add(c),
      remove: (c) => this.classes.delete(c),
    };
    this.id = attrs.id || "";
    for (const ch of children) this.appendChild(ch);
  }

  appendChild(child) {
    if (typeof child === "string") {
      child = new MockTextNode(child);
    }
    child.parentElement = this;
    this.childNodes.push(child);
    return child;
  }

  getAttribute(name) {
    if (name === "id") return this.id || null;
    if (name === "class") return Array.from(this.classes).join(" ") || null;
    return Object.prototype.hasOwnProperty.call(this.attrs, name) ? String(this.attrs[name]) : null;
  }

  hasAttribute(name) {
    return this.getAttribute(name) !== null;
  }

  getBoundingClientRect() {
    return { ...this._rect };
  }

  get textContent() {
    return this.childNodes
      .map((c) => (c.nodeType === 3 ? c.nodeValue : c.textContent))
      .join("");
  }

  set textContent(v) {
    this.childNodes = v ? [new MockTextNode(v)] : [];
  }

  get innerText() {
    return this.textContent;
  }

  matchesSingle(sel) {
    const s = sel.trim();
    if (!s) return false;
    if (s === "*") return true;
    // Handle compound selector parts without spaces (tag, #id, .class, [attr...])
    let rest = s;
    const tagMatch = rest.match(/^[a-zA-Z][a-zA-Z0-9-]*/);
    if (tagMatch) {
      if (this.tagName !== tagMatch[0].toUpperCase()) return false;
      rest = rest.slice(tagMatch[0].length);
    }
    while (rest.length > 0) {
      if (rest[0] === "#") {
        const m = rest.match(/^#([a-zA-Z0-9_-]+)/);
        if (!m || this.id !== m[1]) return false;
        rest = rest.slice(m[0].length);
      } else if (rest[0] === ".") {
        const m = rest.match(/^\.([a-zA-Z0-9_-]+)/);
        if (!m || !this.classes.has(m[1])) return false;
        rest = rest.slice(m[0].length);
      } else if (rest[0] === "[") {
        const m = rest.match(/^\[([a-zA-Z0-9_-]+)(?:(\*?=|\^=|\$=)(["'])([^"']*)\3(?:\s*([iI]))?)?\]/);
        if (!m) return false;
        const [, attr, op, _quote, val, ci] = m;
        const actual = this.getAttribute(attr);
        if (actual === null) return false;
        if (op) {
          const a = ci ? actual.toLowerCase() : actual;
          const b = ci ? val.toLowerCase() : val;
          if (op === "=" && a !== b) return false;
          if (op === "*=" && !a.includes(b)) return false;
          if (op === "^=" && !a.startsWith(b)) return false;
          if (op === "$=" && !a.endsWith(b)) return false;
        }
        rest = rest.slice(m[0].length);
      } else {
        return false;
      }
    }
    return true;
  }

  matches(selectorList) {
    return String(selectorList)
      .split(",")
      .some((raw) => {
        const parts = raw.trim().match(/(?:\[[^\]]*\]|[^\s])+/g) || [];
        if (parts.length === 0) return false;
        if (!this.matchesSingle(parts[parts.length - 1])) return false;
        let cur = this.parentElement;
        for (let i = parts.length - 2; i >= 0; i--) {
          let found = false;
          while (cur) {
            if (cur.nodeType === 1 && cur.matchesSingle(parts[i])) {
              found = true;
              cur = cur.parentElement;
              break;
            }
            cur = cur.parentElement;
          }
          if (!found) return false;
        }
        return true;
      });
  }

  closest(selectorList) {
    let cur = this;
    while (cur && cur.nodeType === 1) {
      if (cur.matches(selectorList)) return cur;
      cur = cur.parentElement;
    }
    return null;
  }

  contains(other) {
    let cur = other;
    while (cur) {
      if (cur === this) return true;
      cur = cur.parentElement;
    }
    return false;
  }

  querySelectorAll(selectorList) {
    const out = [];
    const visit = (node) => {
      for (const ch of node.childNodes || []) {
        if (ch.nodeType === 1) {
          if (ch.matches(selectorList)) out.push(ch);
          visit(ch);
        }
      }
    };
    visit(this);
    return out;
  }

  querySelector(selectorList) {
    return this.querySelectorAll(selectorList)[0] || null;
  }

  remove() {
    if (this.parentElement && Array.isArray(this.parentElement.childNodes)) {
      this.parentElement.childNodes = this.parentElement.childNodes.filter((c) => c !== this);
    }
    this.parentElement = null;
  }

  cloneNode(deep = false) {
    const cloned = new MockElement(this.tagName, {
      attrs: { ...this.attrs, ...(this.id ? { id: this.id } : {}) },
      classes: Array.from(this.classes),
      style: { ...this.style },
      rect: { ...this._rect },
    });
    cloned.disabled = this.disabled;
    cloned.readOnly = this.readOnly;
    if (deep) {
      for (const ch of this.childNodes) {
        if (ch.nodeType === 3) {
          cloned.appendChild(new MockTextNode(ch.nodeValue));
        } else if (typeof ch.cloneNode === "function") {
          cloned.appendChild(ch.cloneNode(true));
        }
      }
    }
    return cloned;
  }

  addEventListener() {}
  dispatchEvent() {
    this._dispatchedEvents = (this._dispatchedEvents || 0) + 1;
  }
  focus() {}
  click() {
    this._clicked = (this._clicked || 0) + 1;
    if (typeof this._onClick === "function") {
      this._onClick();
    }
  }
}

function createMockContentEnv({
  bgResponses = {},
  href = "https://gemini.google.com/app",
  turnTimeoutMs = null,
  turnIdleStallMs = null,
  turnMaxTotalMs = null,
  turnHardCapMs = null,
  turnActiveExtensionMs = null,
  substantialFallbackMinChars = null,
  streamKeepaliveIntervalMs = null,
  turnSettleMs = null,
  cancelModalWaitMs = null,
  streamIntervalMs = null,
  reprobeDelaysMs = null,
  skipPacing = false,
} = {}) {
  const sessionStorageMap = new Map();
  const bgCalls = [];
  const windowListeners = new Map();
  const scheduledTimers = [];
  const clearedTimers = [];
  const docRoot = new MockElement("html");
  docRoot._isRootDocument = true;
  const body = new MockElement("body");
  docRoot.appendChild(body);

  const locationObj = new URL(href);
  const mockLocation = {
    get href() {
      return locationObj.href;
    },
    set href(v) {
      mockLocation._navigatedTo.push(String(v));
    },
    get pathname() {
      return locationObj.pathname;
    },
    get hostname() {
      return locationObj.hostname;
    },
    get origin() {
      return locationObj.origin;
    },
    get hash() {
      return locationObj.hash;
    },
    get search() {
      return locationObj.search;
    },
    _navigatedTo: [],
    assign(v) {
      this._navigatedTo.push(String(v));
    },
  };

  const sessionStorage = {
    getItem: (k) => (sessionStorageMap.has(k) ? sessionStorageMap.get(k) : null),
    setItem: (k, v) => sessionStorageMap.set(k, String(v)),
    removeItem: (k) => sessionStorageMap.delete(k),
  };

  const document = {
    readyState: "complete",
    body,
    documentElement: { clientWidth: 1280, clientHeight: 800 },
    hidden: false,
    querySelectorAll: (sel) => docRoot.querySelectorAll(sel),
    querySelector: (sel) => docRoot.querySelector(sel),
    createElement: (tag) => new MockElement(tag),
    addEventListener: () => {},
    dispatchEvent: () => {},
    elementFromPoint: () => null,
  };

  const windowObj = {
    location: mockLocation,
    sessionStorage,
    innerWidth: 1280,
    innerHeight: 800,
    HTMLInputElement: { prototype: {} },
    HTMLTextAreaElement: { prototype: {} },
    getComputedStyle: (el) => (el && el.style ? el.style : { display: "block", visibility: "visible", opacity: "1" }),
    addEventListener: (evt, fn) => {
      if (!windowListeners.has(evt)) windowListeners.set(evt, []);
      windowListeners.get(evt).push(fn);
    },
  };

  const trackedSetTimeout = (fn, delay, ...args) => {
    const id = setTimeout(fn, delay, ...args);
    scheduledTimers.push({ id, delay });
    return id;
  };
  const trackedClearTimeout = (id) => {
    clearedTimers.push(id);
    return clearTimeout(id);
  };

  const chrome = {
    runtime: {
      lastError: null,
      onMessage: { addListener: () => {} },
      sendMessage: (payload, cb) => {
        bgCalls.push(payload);
        const handler = bgResponses[payload.type];
        const resp = typeof handler === "function" ? handler(payload) : handler || { ok: true };
        setImmediate(() => cb(resp));
      },
    },
  };

  const hooks = {
    skipAutoInit: true,
    ...(turnTimeoutMs != null ? { turnTimeoutMs } : {}),
    ...(turnIdleStallMs != null ? { turnIdleStallMs } : {}),
    ...(turnMaxTotalMs != null ? { turnMaxTotalMs } : {}),
    ...(turnHardCapMs != null ? { turnHardCapMs } : {}),
    ...(turnActiveExtensionMs != null ? { turnActiveExtensionMs } : {}),
    ...(substantialFallbackMinChars != null ? { substantialFallbackMinChars } : {}),
    ...(streamKeepaliveIntervalMs != null ? { streamKeepaliveIntervalMs } : {}),
    ...(turnSettleMs != null ? { turnSettleMs } : {}),
    ...(cancelModalWaitMs != null ? { cancelModalWaitMs } : {}),
    ...(streamIntervalMs != null ? { streamIntervalMs } : {}),
    ...(reprobeDelaysMs != null ? { reprobeDelaysMs } : {}),
    ...(skipPacing ? { skipPacing: true } : {}),
  };
  const context = vm.createContext({
    window: windowObj,
    document,
    chrome,
    Element: MockElement,
    Node: { DOCUMENT_POSITION_FOLLOWING: 4, TEXT_NODE: 3, ELEMENT_NODE: 1 },
    URL,
    URLSearchParams,
    KeyboardEvent: class {
      constructor(type, init) {
        this.type = type;
        Object.assign(this, init);
      }
    },
    Event: class {
      constructor(type, init) {
        this.type = type;
        Object.assign(this, init);
      }
    },
    setTimeout: trackedSetTimeout,
    clearTimeout: trackedClearTimeout,
    console,
    Date,
    Math,
    Map,
    Set,
    WeakSet,
    Promise,
    JSON,
    Number,
    String,
    Boolean,
    Array,
    Object,
    RegExp,
    Error,
    __AP_TEST_HOOKS__: hooks,
  });
  context.globalThis = context;
  windowObj.window = windowObj;

  vm.runInContext(CONTENT_SRC, context, { filename: "content_gemini.js" });

  return {
    content: hooks.content,
    body,
    bgCalls,
    sessionStorageMap,
    mockLocation,
    scheduledTimers,
    clearedTimers,
    emitWindowEvent: (evt) => {
      for (const fn of windowListeners.get(evt) || []) fn();
    },
  };
}

// ═══════════════════════════════════════════════════════════
// Tests
// ═══════════════════════════════════════════════════════════

test("duplicate claim rejection & claimant_id metadata on workcell API endpoints", async () => {
  const env = createMockBackgroundEnv({
    initialTabs: [
      { id: 101, url: "https://gemini.google.com/app", active: true, lastAccessed: 1000 },
      { id: 102, url: "https://gemini.google.com/app", active: false, lastAccessed: 900 },
    ],
  });
  await env.flushMicrotasks();
  env.calls.fetch.length = 0;

  // Tab 101 claims task wc_dup1
  const claim1 = await env.dispatchMessage(
    {
      type: "AP_CLAIM_TASK",
      taskId: "wc_dup1",
      mode: "task",
      surface: "gemini_web_tasks",
      modelId: "gemini-pro",
      modelName: "Gemini Pro",
      port: 18090,
    },
    101
  );
  assert.equal(claim1.ok, true);
  assert.equal(env.bg.state.claimedTaskTabs.get("wc_dup1"), 101);
  assert.equal(env.bg.state.tabIntents.get(101)?.taskId, "wc_dup1");
  assert.equal(env.bg.state.tabIntents.get(101)?.completed, false);

  const claimFetch = env.calls.fetch.find((c) => c.url.endsWith("/workcell/api/claim"));
  assert.ok(claimFetch, "expected /workcell/api/claim POST");
  assert.equal(claimFetch.body.claimant_id, `${env.bg.state.bridgeId}:tab:101`);
  assert.equal(claimFetch.body.tab_id, 101);

  // Tab 102 tries to claim the SAME task while Tab 101 is alive -> rejected locally without hitting gateway!
  const fetchCountBefore = env.calls.fetch.length;
  const claim2 = await env.dispatchMessage(
    {
      type: "AP_CLAIM_TASK",
      taskId: "wc_dup1",
      mode: "task",
      port: 18090,
    },
    102
  );
  assert.equal(claim2.ok, false);
  assert.equal(claim2.already_claimed, true);
  assert.equal(claim2.conflict, true);
  assert.equal(env.calls.fetch.length, fetchCountBefore, "rejected duplicate must not call gateway");
  // Tab 101 ownership remains intact
  assert.equal(env.bg.state.claimedTaskTabs.get("wc_dup1"), 101);
  assert.equal(env.bg.state.sessionsByTab.get(101)?.taskId, "wc_dup1");

  // Stream chunk includes claimant_id & tab_id
  await env.dispatchMessage(
    { type: "AP_STREAM_CHUNK", taskId: "wc_dup1", delta: "hello", port: 18090 },
    101
  );
  const streamFetch = env.calls.fetch.find((c) => c.url.endsWith("/workcell/api/stream"));
  assert.equal(streamFetch.body.claimant_id, `${env.bg.state.bridgeId}:tab:101`);
  assert.equal(streamFetch.body.tab_id, 101);

  // Complete includes claimant_id & tab_id and evicts session
  await env.dispatchMessage(
    { type: "AP_COMPLETE_TASK", taskId: "wc_dup1", summary: "done", port: 18090 },
    101
  );
  const compFetch = env.calls.fetch.find((c) => c.url.endsWith("/workcell/api/complete"));
  assert.equal(compFetch.body.claimant_id, `${env.bg.state.bridgeId}:tab:101`);
  assert.equal(compFetch.body.tab_id, 101);
  assert.equal(env.bg.state.sessionsByTab.has(101), false);
});

test("personas_complete_task via AP_ACP_TOOL immediately evicts session, claim, and marks tabIntent finished", async () => {
  const env = createMockBackgroundEnv({
    initialTabs: [{ id: 201, url: "https://gemini.google.com/app", active: true }],
  });
  await env.flushMicrotasks();

  await env.dispatchMessage({ type: "AP_CLAIM_TASK", taskId: "wc_tool_done", mode: "task", port: 18090 }, 201);
  assert.equal(env.bg.state.sessionsByTab.has(201), true);
  assert.equal(env.bg.state.claimedTaskTabs.get("wc_tool_done"), 201);

  const toolResp = await env.dispatchMessage(
    {
      type: "AP_ACP_TOOL",
      taskId: "wc_tool_done",
      tool: "personas_complete_task",
      arguments: { task_id: "wc_tool_done", summary: "All done" },
      port: 18090,
    },
    201
  );
  assert.equal(toolResp.ok, true);
  assert.equal(env.bg.state.sessionsByTab.has(201), false, "session must be evicted immediately");
  assert.equal(env.bg.state.claimedTaskTabs.has("wc_tool_done"), false, "claim must be cleared");
  assert.equal(env.bg.state.tabIntents.get(201)?.completed, true, "tabIntent must be marked finished");

  const toolFetch = env.calls.fetch.find((c) => c.url.endsWith("/workcell/api/acp-tool"));
  assert.equal(toolFetch.body.claimant_id, `${env.bg.state.bridgeId}:tab:201`);
  assert.equal(toolFetch.body.tab_id, 201);
});

test("bounded tab pool cap and AP_LAUNCH_SURFACE idle Gemini tab reuse", async () => {
  const env = createMockBackgroundEnv({
    initialTabs: [
      { id: 301, url: "https://gemini.google.com/app", active: false, lastAccessed: 1000 },
      { id: 302, url: "https://gemini.google.com/app", active: false, lastAccessed: 2000 },
    ],
  });
  await env.flushMicrotasks();

  env.bg.state.maxConcurrentBrowserTasks = 1;
  await env.bg.registerDedicatedAcpTabId(301);
  await env.bg.registerDedicatedAcpTabId(302);
  assert.equal(env.bg.state.dedicatedAcpTabIds.length, 1, "pool must be capped to maxConcurrentBrowserTasks");
  assert.deepEqual(Array.from(env.bg.state.dedicatedAcpTabIds), [302]);

  env.calls.tabsCreate.length = 0;
  env.calls.tabsUpdate.length = 0;

  const launchResp = await env.dispatchMessage({ type: "AP_LAUNCH_SURFACE", mode: "chat", port: 18090 });
  assert.equal(launchResp.ok, true);
  assert.equal(launchResp.reused, true);
  assert.equal(launchResp.tabId, 302);
  assert.equal(env.calls.tabsCreate.length, 0, "AP_LAUNCH_SURFACE should reuse idle tab instead of creating one");
  assert.equal(env.calls.tabsUpdate.length, 1);
  assert.equal(env.calls.tabsUpdate[0].tabId, 302);
});

test("non-focus-stealing dispatch in maybeOpenTabForQueuedTask (zero-reload, update fallback, and background create)", async () => {
  // Case 1: Zero-reload AP_RUN_TASK reuse must NOT call chrome.tabs.update({ active: true })
  const env1 = createMockBackgroundEnv({
    initialTabs: [{ id: 401, url: "https://gemini.google.com/app", active: false, lastAccessed: 1000 }],
  });
  await env1.flushMicrotasks();
  env1.calls.tabsUpdate.length = 0;
  env1.calls.tabsCreate.length = 0;

  const task1 = {
    task_id: "wc_bg1",
    status: "queued",
    surface: "gemini_web_tasks",
    created: Math.floor(Date.now() / 1000) - 10,
  };
  await env1.bg.maybeOpenTabForQueuedTask(task1, 18090, Math.floor(Date.now() / 1000));
  assert.equal(env1.calls.tabsSendMessage.length, 1);
  assert.equal(env1.calls.tabsSendMessage[0].msg.type, "AP_RUN_TASK");
  assert.equal(env1.calls.tabsUpdate.length, 0, "zero-reload reuse must NOT steal focus with tabs.update");
  assert.equal(env1.calls.tabsCreate.length, 0);

  // Case 2: Fallback tabs.update when AP_RUN_TASK fails must omit active: true
  const env2 = createMockBackgroundEnv({
    initialTabs: [{ id: 402, url: "https://gemini.google.com/app", active: false, lastAccessed: 1000 }],
  });
  await env2.flushMicrotasks();
  env2.setSendMessageMock(async () => {
    throw new Error("no content script");
  });
  env2.calls.tabsUpdate.length = 0;
  const task2 = {
    task_id: "wc_bg2",
    status: "queued",
    surface: "gemini_web_tasks",
    created: Math.floor(Date.now() / 1000) - 10,
  };
  await env2.bg.maybeOpenTabForQueuedTask(task2, 18090, Math.floor(Date.now() / 1000));
  assert.equal(env2.calls.tabsUpdate.length, 1);
  assert.equal(env2.calls.tabsUpdate[0].active, undefined, "fallback tabs.update must omit active: true");

  // Case 3: New background tab when zero Gemini tabs exist must use active: false
  const env3 = createMockBackgroundEnv({ initialTabs: [] });
  await env3.flushMicrotasks();
  env3.calls.tabsCreate.length = 0;
  const task3 = {
    task_id: "wc_bg3",
    status: "queued",
    surface: "gemini_web_tasks",
    created: Math.floor(Date.now() / 1000) - 10,
  };
  await env3.bg.maybeOpenTabForQueuedTask(task3, 18090, Math.floor(Date.now() / 1000));
  assert.equal(env3.calls.tabsCreate.length, 1);
  assert.equal(env3.calls.tabsCreate[0].active, false, "background tabs.create must set active: false");
});

test("heartbeat serialization, AP_REGISTER_TAB starting phase, openerTabId notebook-only, and completed cancelled_tasks eviction", async () => {
  const env = createMockBackgroundEnv({
    initialTabs: [{ id: 601, url: "https://gemini.google.com/app", active: false }],
  });
  await env.flushMicrotasks();

  // 1. Serialize sendHeartbeat even when forceDiscover arrives while in flight
  let concurrentHeartbeats = 0;
  let maxConcurrentHeartbeats = 0;
  let hbCalls = 0;
  env.setFetchHandler(async (url) => {
    if (url.includes("/workcell/api/bridge/heartbeat")) {
      hbCalls += 1;
      concurrentHeartbeats += 1;
      maxConcurrentHeartbeats = Math.max(maxConcurrentHeartbeats, concurrentHeartbeats);
      await new Promise((r) => setTimeout(r, 25));
      concurrentHeartbeats -= 1;
      return {
        ok: true,
        status: 200,
        text: async () =>
          JSON.stringify({
            ok: true,
            workspace_root: "/tmp/ws",
            max_browser_concurrency: 1,
            pending_tasks: [],
            cancelled_tasks: [{ task_id: "wc_done_srv", status: "completed" }],
          }),
      };
    }
    return {
      ok: true,
      status: 200,
      text: async () => JSON.stringify({ ok: true, workspace_root: "/tmp/ws" }),
    };
  });

  // Seed a stale active session for wc_done_srv + a terminal session that must not be emitted
  env.bg.state.sessionsByTab.set(601, {
    taskId: "wc_done_srv",
    mode: "task",
    phase: "streaming",
    port: 18090,
  });
  env.bg.state.claimedTaskTabs.set("wc_done_srv", 601);
  await env.bg.setTabIntent(601, { taskId: "wc_done_srv", mode: "task", completed: false, port: 18090 });

  env.calls.tabsSendMessage.length = 0;
  const p1 = env.bg.sendHeartbeat();
  const p2 = env.bg.sendHeartbeat({ forceDiscover: true });
  await Promise.all([p1, p2]);
  assert.equal(maxConcurrentHeartbeats, 1, "heartbeats must never overlap even with forceDiscover");
  assert.equal(hbCalls, 2, "single coalesced follow-up heartbeat should run after first finishes");

  // Completed task returned in cancelled_tasks must evict stale session WITHOUT sending AP_CANCEL_TASK
  assert.equal(env.bg.state.sessionsByTab.has(601), false);
  assert.equal(env.bg.state.claimedTaskTabs.has("wc_done_srv"), false);
  assert.equal(env.bg.state.tabIntents.get(601)?.completed, true);
  assert.equal(
    env.calls.tabsSendMessage.filter((m) => m.msg.type === "AP_CANCEL_TASK").length,
    0,
    "completed task must not trigger AP_CANCEL_TASK"
  );

  // 2. tabs.onUpdated must never resurrect completed: true -> false for the same taskId
  for (const fn of env.listeners.onUpdated) {
    fn(601, { url: "https://gemini.google.com/app#ap_task=wc_done_srv&ap_mode=task" }, { id: 601, url: "https://gemini.google.com/app#ap_task=wc_done_srv&ap_mode=task" });
  }
  await env.flushMicrotasks();
  assert.equal(env.bg.state.tabIntents.get(601)?.completed, true, "completed intent must not be overwritten");

  // 3. tabs.onCreated openerTabId inheritance: task parent must NOT inherit; notebook parent MUST inherit
  await env.bg.setTabIntent(601, { taskId: "wc_task_parent", mode: "task", surface: "gemini_web_tasks", completed: false, port: 18090 });
  env.bg.state.sessionsByTab.set(601, { taskId: "wc_task_parent", mode: "task", phase: "streaming", port: 18090 });
  for (const fn of env.listeners.onCreated) {
    fn({ id: 602, openerTabId: 601, url: "https://gemini.google.com/app" });
  }
  await env.flushMicrotasks();
  assert.equal(env.bg.state.tabIntents.has(602), false, "task parent must never propagate intent to child tab");

  await env.bg.setTabIntent(601, { taskId: "wc_nb_parent", mode: "notebook", surface: "gemini_web_notebook", completed: false, port: 18090 });
  env.bg.state.sessionsByTab.set(601, { taskId: "wc_nb_parent", mode: "notebook", phase: "launching", port: 18090 });
  for (const fn of env.listeners.onCreated) {
    fn({ id: 603, openerTabId: 601, url: "https://notebooklm.google.com/notebook/abc" });
  }
  await env.flushMicrotasks();
  assert.equal(env.bg.state.tabIntents.get(603)?.taskId, "wc_nb_parent");
  const handoffFields = env.bg.buildClaimantFields("wc_nb_parent", 603);
  assert.equal(handoffFields.handoff_from_claimant_id, `${env.bg.state.bridgeId}:tab:601`);

  // 4. AP_REGISTER_TAB with resolvedTaskId records phase: "starting" (not "standby")
  env.bg.state.sessionsByTab.delete(601);
  await env.dispatchMessage(
    { type: "AP_REGISTER_TAB", taskId: "wc_reg1", mode: "task", phase: "standby", port: 18090 },
    601
  );
  assert.equal(env.bg.state.sessionsByTab.get(601)?.phase, "starting");
});

test("content runAcpTaskSession stands down cleanly on claim conflict / 409 without calling AP_FAIL_TASK", async () => {
  const env = createMockContentEnv({
    bgResponses: {
      AP_CLAIM_TASK: () => ({
        ok: false,
        status: 409,
        already_claimed: true,
        conflict: true,
        error: "already claimed by tab 101",
      }),
      AP_TASK_FINISHED: () => ({ ok: true }),
    },
  });

  await env.content.runAcpTaskSession("wc_conflict_1", "task", "gemini_web_tasks", 18090, null);
  assert.equal(env.content.runtimeState.phase, "standby");
  assert.equal(env.content.runtimeState.taskId, null);
  assert.equal(env.content.runtimeState.runningTask, false);
  assert.equal(env.sessionStorageMap.get("__ap_completed_task"), "wc_conflict_1");
  assert.equal(
    env.bgCalls.some((c) => c.type === "AP_FAIL_TASK"),
    false,
    "conflict stand-down must NEVER call AP_FAIL_TASK"
  );
  assert.equal(
    env.bgCalls.some((c) => c.type === "AP_TASK_FINISHED" && c.conflict === true),
    true,
    "finally block should send AP_TASK_FINISHED with conflict: true"
  );
});

test("parseAcpCalls handles arbitrary key order, name alias, smart quotes, zero-width chars, and Copy code noise", () => {
  const env = createMockContentEnv();
  const { parseAcpCalls } = env.content;

  // Reversed key order ("arguments" before "tool")
  const reversed = `Done exploring.\njson\nCopy code\n{"arguments": {"task_id": "wc_1", "summary": "Completed analysis"}, "tool": "personas_complete_task"}`;
  const r1 = parseAcpCalls(reversed);
  assert.equal(r1.length, 1);
  assert.equal(r1[0].tool, "personas_complete_task");
  assert.equal(r1[0].arguments.summary, "Completed analysis");

  // "name" alias + smart quotes + zero-width characters
  const smartQuoted = `Here is the tool call:\n\u200b{\u201carguments\u201d: {\u201cpath\u201d: \u201csrc/neural\u201d}, \u201cname\u201d: \u201cpersonas_workspace_list\u201d}\ufeff`;
  const r2 = parseAcpCalls(smartQuoted);
  assert.equal(r2.length, 1);
  assert.equal(r2[0].tool, "personas_workspace_list");
  assert.equal(r2[0].arguments.path, "src/neural");

  // Placeholder example should be ignored for standalone JSON fallback
  const placeholder = `Example: {"tool": "personas_complete_task", "arguments": {"task_id": "wc_1", "summary": "<full grounded result>"}}`;
  assert.equal(parseAcpCalls(placeholder).length, 0);
});

test("extractLiveDomText preserves clean spacing across blocks/chips, keeps code intact, and skips chrome/hidden nodes", () => {
  const env = createMockContentEnv();
  const { extractLiveDomText, findStopButton } = env.content;

  const root = new MockElement("div", { classes: ["markdown"] });
  root.appendChild(
    new MockElement("model-thoughts", {
      children: [new MockElement("p", { children: ["internal reasoning should be skipped"] })],
    })
  );
  root.appendChild(
    new MockElement("div", {
      classes: ["chip"],
      children: [
        new MockElement("mat-icon", { children: ["check_circle"] }),
        new MockElement("span", { children: ["tasks"] }),
      ],
    })
  );
  root.appendChild(
    new MockElement("div", {
      classes: ["tool-card"],
      children: [
        new MockElement("span", { classes: ["google-symbols"], children: ["build"] }),
        "GitHub MCP Server",
      ],
    })
  );
  root.appendChild(new MockElement("p", { children: ["Exploring repository files..."] }));
  root.appendChild(
    new MockElement("span", { classes: ["cdk-visually-hidden"], children: ["Screen reader only"] })
  );
  root.appendChild(
    new MockElement("div", { style: { display: "none" }, children: ["Hidden div text"] })
  );
  root.appendChild(
    new MockElement("div", { attrs: { "aria-hidden": "true" }, children: ["Aria hidden text"] })
  );
  root.appendChild(
    new MockElement("pre", {
      children: [
        new MockElement("code", {
          children: [
            new MockElement("span", { children: ['{"tool":'] }),
            new MockElement("span", { children: ['"personas_complete_task"}'] }),
          ],
        }),
      ],
    })
  );
  root.appendChild(
    new MockElement("message-actions", {
      children: [new MockElement("button", { attrs: { "aria-label": "Copy" }, children: ["content_copy"] })],
    })
  );
  env.body.appendChild(root);

  const extracted = extractLiveDomText(root, { stripThoughts: true });
  assert.equal(extracted.includes("tasksGitHub"), false, "adjacent blocks must not concatenate");
  assert.equal(extracted.includes("internal reasoning"), false, "model-thoughts must be skipped");
  assert.equal(extracted.includes("check_circle"), false, "mat-icon must be skipped");
  assert.equal(extracted.includes("Screen reader only"), false, "cdk-visually-hidden must be skipped");
  assert.equal(extracted.includes("Hidden div text"), false, "display:none must be skipped");
  assert.equal(extracted.includes("Aria hidden text"), false, "aria-hidden must be skipped");
  assert.equal(extracted.includes("content_copy"), false, "message-actions must be skipped");
  assert.equal(
    extracted,
    'tasks\nGitHub MCP Server\nExploring repository files...\n{"tool":"personas_complete_task"}'
  );

  // Sidebar stop icon must be excluded from findStopButton()
  const sidenav = new MockElement("bard-sidenav");
  const sideBtn = new MockElement("button", {
    children: [new MockElement("mat-icon", { attrs: { fonticon: "stop" }, children: ["stop"] })],
  });
  sidenav.appendChild(sideBtn);
  env.body.appendChild(sidenav);
  assert.equal(findStopButton(), null, "stop mat-icon inside bard-sidenav must be ignored");

  // Main composer stop icon must still be detected
  const mainBtn = new MockElement("button", {
    children: [new MockElement("mat-icon", { attrs: { fonticon: "stop" }, children: ["stop"] })],
  });
  env.body.appendChild(mainBtn);
  assert.equal(findStopButton(), mainBtn);
});

test("synchronous maybeOpenTabForQueuedTask reservation, dispatch-pending lock, and heartbeat terminal session filtering", async () => {
  const env = createMockBackgroundEnv({
    initialTabs: [{ id: 701, url: "https://gemini.google.com/app", active: false, lastAccessed: 1000 }],
  });
  await env.flushMicrotasks();
  env.calls.tabsSendMessage.length = 0;

  const nowSec = Math.floor(Date.now() / 1000);
  const task = {
    task_id: "wc_race1",
    status: "queued",
    surface: "gemini_web_tasks",
    created: nowSec - 10,
  };

  // Fire two concurrent dispatches synchronously — openingTasks + dispatchingCount must reserve BEFORE first await
  await Promise.all([
    env.bg.maybeOpenTabForQueuedTask(task, 18090, nowSec),
    env.bg.maybeOpenTabForQueuedTask(task, 18090, nowSec),
  ]);
  assert.equal(env.calls.tabsSendMessage.length, 1, "concurrent dispatch must send AP_RUN_TASK only once");
  assert.equal(env.bg.state.pendingDispatches.has("wc_race1"), true, "dispatch-pending reservation must be tracked");

  // Even if sessionsByTab hasn't booted yet, pendingDispatches prevents a second heartbeat from re-dispatching
  env.bg.state.sessionsByTab.delete(701);
  env.bg.state.claimedTaskTabs.delete("wc_race1");
  await env.bg.maybeOpenTabForQueuedTask(task, 18090, nowSec);
  assert.equal(env.calls.tabsSendMessage.length, 1, "pendingDispatches must prevent duplicate re-dispatch");

  // Outgoing heartbeat active_sessions must filter out terminal/standby phases
  env.bg.state.sessionsByTab.set(701, {
    taskId: "wc_term1",
    mode: "task",
    phase: "standby",
    port: 18090,
  });
  env.calls.fetch.length = 0;
  await env.bg.sendHeartbeat();
  const hbReq = env.calls.fetch.find((c) => c.url.endsWith("/workcell/api/bridge/heartbeat"));
  assert.ok(hbReq);
  assert.equal(hbReq.body.active_sessions.length, 0, "terminal/standby sessions must never be emitted");
});

test("clickScopedNewChat matches /app links, excludes /app/<id> history, and falls back to clean /app reload with resume cache", async () => {
  const env = createMockContentEnv({
    href: "https://gemini.google.com/u/1/app/oldthread999",
  });
  // Add a chat history link (must be excluded) and a dirty response node
  const historyLink = new MockElement("a", { attrs: { href: "/u/1/app/history123", "aria-label": "New chat" } });
  const respNode = new MockElement("model-response", { children: ["Old answer"] });
  env.body.appendChild(historyLink);
  env.body.appendChild(respNode);

  const res = await env.content.clickScopedNewChat({
    taskId: "wc_reload_1",
    claim: { ok: true, acp_bootstrap_prompt: "Run task" },
  });
  assert.equal(historyLink._clicked || 0, 0, "chat history /app/<id> link must never be clicked");
  assert.equal(res.navigated, true);
  assert.deepEqual(env.mockLocation._navigatedTo, ["https://gemini.google.com/u/1/app"]);

  // Reload resume cache must return saved claim once (preventing double-claim)
  const resumed = env.content.consumeClaimedResume("wc_reload_1");
  assert.equal(resumed.acp_bootstrap_prompt, "Run task");
  assert.equal(env.content.consumeClaimedResume("wc_reload_1"), null);
});

test("task_status: 'completed' abort preservation on /workcell/api/stream, /workcell/api/acp-tool, and content_gemini.js", async () => {
  const env = createMockBackgroundEnv({
    initialTabs: [{ id: 801, url: "https://gemini.google.com/app", active: true }],
  });
  await env.flushMicrotasks();

  // Direct isAbortResponse checks with gateway's task_status field
  assert.equal(
    env.bg.isAbortResponse({ ok: true, ignored: true, task_status: "completed" }),
    true,
    "ignored + task_status:'completed' must be treated as abort even without abort:true"
  );
  assert.equal(
    env.bg.isAbortResponse({ ok: true, ignored: true, task_status: "running" }),
    false
  );
  assert.equal(
    env.bg.isAbortResponse({ ok: false, task_status: "cancelled" }),
    true
  );

  // 1. /workcell/api/stream returning task_status: "completed" must preserve "completed" and NOT downgrade to "cancelled"
  await env.dispatchMessage({ type: "AP_CLAIM_TASK", taskId: "wc_stream_done", mode: "task", port: 18090 }, 801);
  env.setFetchHandler(async (url) => {
    if (url.includes("/workcell/api/stream")) {
      return {
        ok: true,
        status: 200,
        text: async () =>
          JSON.stringify({
            ok: true,
            ignored: true,
            abort: true,
            cancelled: false,
            task_status: "completed",
          }),
      };
    }
    return { ok: true, status: 200, text: async () => JSON.stringify({ ok: true }) };
  });
  env.calls.tabsSendMessage.length = 0;

  const streamResp = await env.dispatchMessage(
    { type: "AP_STREAM_CHUNK", taskId: "wc_stream_done", delta: "trailing", port: 18090 },
    801
  );
  assert.equal(streamResp.abort, true);
  assert.equal(streamResp.cancelled, false, "completed stream abort must not flip cancelled to true");
  assert.equal(streamResp.status, "completed", "completed stream abort must not be downgraded to cancelled");
  assert.equal(streamResp.task_status, "completed");
  assert.equal(env.bg.state.sessionsByTab.has(801), false);
  assert.equal(env.bg.state.claimedTaskTabs.has("wc_stream_done"), false);
  assert.equal(env.bg.state.tabIntents.get(801)?.completed, true);
  assert.equal(env.bg.state.cancelledTasks.has("wc_stream_done"), false);
  assert.equal(
    env.calls.tabsSendMessage.filter((m) => m.msg.type === "AP_CANCEL_TASK").length,
    0,
    "completed stream abort must not push AP_CANCEL_TASK"
  );

  // 2. /workcell/api/acp-tool returning task_status: "completed" must preserve "completed"
  env.setFetchHandler(async (url) => {
    if (url.includes("/workcell/api/acp-tool")) {
      return {
        ok: true,
        status: 200,
        text: async () =>
          JSON.stringify({
            ok: false,
            abort: true,
            cancelled: false,
            task_id: "wc_tool_completed",
            task_status: "completed",
            tool: "personas_workspace_list",
            error: "task 'wc_tool_completed' is already in terminal state 'completed'",
          }),
      };
    }
    return { ok: true, status: 200, text: async () => JSON.stringify({ ok: true }) };
  });
  await env.dispatchMessage({ type: "AP_CLAIM_TASK", taskId: "wc_tool_completed", mode: "task", port: 18090 }, 801);
  env.calls.tabsSendMessage.length = 0;

  const toolResp = await env.dispatchMessage(
    {
      type: "AP_ACP_TOOL",
      taskId: "wc_tool_completed",
      tool: "personas_workspace_list",
      arguments: { path: "." },
      port: 18090,
    },
    801
  );
  assert.equal(toolResp.abort, true);
  assert.equal(toolResp.cancelled, false, "completed tool abort must not flip cancelled to true");
  assert.equal(toolResp.status, "completed", "completed tool abort must preserve status:'completed'");
  assert.equal(toolResp.task_status, "completed");
  assert.equal(env.bg.state.sessionsByTab.has(801), false);
  assert.equal(env.bg.state.claimedTaskTabs.has("wc_tool_completed"), false);
  assert.equal(env.bg.state.tabIntents.get(801)?.completed, true);
  assert.equal(env.bg.state.cancelledTasks.has("wc_tool_completed"), false);
  assert.equal(
    env.calls.tabsSendMessage.filter((m) => m.msg.type === "AP_CANCEL_TASK").length,
    0,
    "completed tool abort must not push AP_CANCEL_TASK"
  );

  // 3. Contrast: task_status: "cancelled" still pushes AP_CANCEL_TASK and marks cancelled: true
  env.setFetchHandler(async (url) => {
    if (url.includes("/workcell/api/stream")) {
      return {
        ok: true,
        status: 200,
        text: async () =>
          JSON.stringify({
            ok: true,
            ignored: true,
            abort: true,
            cancelled: true,
            task_status: "cancelled",
          }),
      };
    }
    return { ok: true, status: 200, text: async () => JSON.stringify({ ok: true }) };
  });
  await env.dispatchMessage({ type: "AP_CLAIM_TASK", taskId: "wc_stream_cancelled", mode: "task", port: 18090 }, 801);
  env.calls.tabsSendMessage.length = 0;

  const cancelledResp = await env.dispatchMessage(
    { type: "AP_STREAM_CHUNK", taskId: "wc_stream_cancelled", delta: "stopped", port: 18090 },
    801
  );
  assert.equal(cancelledResp.abort, true);
  assert.equal(cancelledResp.cancelled, true);
  assert.equal(cancelledResp.status, "cancelled");
  assert.equal(cancelledResp.task_status, "cancelled");
  assert.equal(env.bg.state.cancelledTasks.has("wc_stream_cancelled"), true);
  assert.equal(
    env.calls.tabsSendMessage.filter((m) => m.msg.type === "AP_CANCEL_TASK").length,
    1
  );

  // 4. content_gemini.js isResponseAborting & executeAcpCallAndFormat preserve task_status: "completed"
  const cEnv = createMockContentEnv({
    bgResponses: {
      AP_ACP_TOOL: () => ({
        ok: false,
        abort: true,
        cancelled: false,
        task_status: "completed",
      }),
    },
  });
  assert.equal(
    cEnv.content.isResponseAborting({ ok: true, ignored: true, task_status: "completed" }),
    true,
    "content isResponseAborting must detect ignored + task_status:'completed'"
  );
  assert.equal(
    cEnv.content.isResponseAborting({ ok: true, ignored: true, task_status: "running" }),
    false
  );
  const execRes = await cEnv.content.executeAcpCallAndFormat("wc_tool_completed", {
    tool: "personas_workspace_list",
    arguments: {},
  });
  assert.equal(execRes.aborted, true);
  assert.equal(execRes.completedTask, true);
  assert.equal(
    cEnv.content.runtimeState.cancelReason,
    "completed",
    "content cancelReason must preserve task_status:'completed'"
  );
});

test("triggerUnusualTrafficCircuitBreaker passes custom cooldown_secs on /workcell/api/fail alongside unusual_traffic", async () => {
  const env = createMockBackgroundEnv({
    initialTabs: [{ id: 850, url: "https://gemini.google.com/app", active: true }],
  });
  await env.flushMicrotasks();
  env.calls.fetch.length = 0;

  const res = await env.bg.triggerUnusualTrafficCircuitBreaker({
    tabId: 850,
    taskId: "wc_cb_custom",
    port: 18090,
    cooldownSecs: 300,
    reason: "Custom cooldown test",
  });
  assert.equal(res.ok, true);
  assert.equal(res.cooldownSecs, 300);

  const cooldownFetch = env.calls.fetch.find((c) => c.url.endsWith("/workcell/api/bridge/cooldown"));
  const failFetch = env.calls.fetch.find((c) => c.url.endsWith("/workcell/api/fail"));
  assert.ok(cooldownFetch, "expected /workcell/api/bridge/cooldown POST");
  assert.ok(failFetch, "expected /workcell/api/fail POST");
  assert.equal(cooldownFetch.body.cooldown_secs, 300);
  assert.equal(failFetch.body.unusual_traffic, true);
  assert.equal(
    failFetch.body.cooldown_secs,
    300,
    "/workcell/api/fail must pass cooldown_secs so gateway does not reset custom cooldown to 900s"
  );
});

test("state.bridgeId persists in chrome.storage.session across MV3 worker reload and falls back when unavailable", async () => {
  const sharedSessionStore = new Map();
  const sharedTabs = [
    { id: 901, url: "https://gemini.google.com/app", active: true, lastAccessed: 1000 },
    { id: 902, url: "https://notebooklm.google.com/notebook/xyz", active: false, lastAccessed: 900 },
  ];

  // Worker 1 boots, persists bridgeId to chrome.storage.session, claims task & initiates Notebook handoff
  const env1 = createMockBackgroundEnv({
    initialTabs: sharedTabs,
    sessionStore: sharedSessionStore,
  });
  await env1.flushMicrotasks();

  const originalBridgeId = env1.bg.state.bridgeId;
  assert.match(originalBridgeId, /^ext-[0-9a-f]+$/);
  assert.equal(
    sharedSessionStore.get(env1.bg.BRIDGE_ID_STORAGE_KEY),
    originalBridgeId,
    "bridgeId must be stored in chrome.storage.session"
  );

  env1.calls.fetch.length = 0;
  await env1.dispatchMessage(
    { type: "AP_CLAIM_TASK", taskId: "wc_persist_fail", mode: "task", port: 18090 },
    901
  );
  const claim1Fetch = env1.calls.fetch.find((c) => c.url.endsWith("/workcell/api/claim"));
  assert.equal(claim1Fetch.body.claimant_id, `${originalBridgeId}:tab:901`);

  // Simulate MV3 service worker restart: brand-new VM context sharing only chrome.storage.session
  const env2 = createMockBackgroundEnv({
    initialTabs: sharedTabs,
    sessionStore: sharedSessionStore,
  });
  await env2.flushMicrotasks();

  assert.equal(
    env2.bg.state.bridgeId,
    originalBridgeId,
    "reloaded MV3 worker must restore persisted bridgeId from chrome.storage.session"
  );

  // Subsequent /fail and re-claim after worker reload preserve exact claimant_id
  env2.calls.fetch.length = 0;
  await env2.dispatchMessage(
    { type: "AP_FAIL_TASK", taskId: "wc_persist_fail", error: "tab crashed", port: 18090 },
    901
  );
  const failFetch = env2.calls.fetch.find((c) => c.url.endsWith("/workcell/api/fail"));
  assert.ok(failFetch);
  assert.equal(
    failFetch.body.claimant_id,
    `${originalBridgeId}:tab:901`,
    "post-reload /fail must keep original claimant_id"
  );

  // Advance past the 60s inter-task cooldown activated by AP_FAIL_TASK so we can test post-reload re-claim
  env2.bg.state.browserBudget.nextAllowedAtMs = 0;

  await env2.dispatchMessage(
    { type: "AP_CLAIM_TASK", taskId: "wc_persist_fail", mode: "task", port: 18090 },
    901
  );
  const reclaimFetch = env2.calls.fetch.find(
    (c) => c.url.endsWith("/workcell/api/claim") && c.body.task_id === "wc_persist_fail"
  );
  assert.ok(reclaimFetch);
  assert.equal(
    reclaimFetch.body.claimant_id,
    `${originalBridgeId}:tab:901`,
    "post-reload re-claim must keep original claimant_id"
  );

  // Complete wc_persist_fail before starting Notebook handoff (respecting hard-locked max_concurrent=1)
  await env2.dispatchMessage(
    { type: "AP_COMPLETE_TASK", taskId: "wc_persist_fail", summary: "done", port: 18090 },
    901
  );
  env2.bg.state.browserBudget.nextAllowedAtMs = 0;

  // Now set up a Notebook handoff tab intent (901 -> 902) persisted in chrome.storage.session & reload worker again
  await env2.bg.setTabIntent(901, {
    taskId: "wc_persist_nb",
    mode: "notebook",
    surface: "gemini_web_notebook",
    completed: false,
    port: 18090,
  });
  env2.bg.state.sessionsByTab.set(901, {
    taskId: "wc_persist_nb",
    mode: "notebook",
    phase: "launching",
    port: 18090,
  });
  await env2.bg.persistSessionsByTab(true);
  for (const fn of env2.listeners.onCreated) {
    fn({ id: 902, openerTabId: 901, url: "https://notebooklm.google.com/notebook/xyz" });
  }
  await env2.flushMicrotasks();

  const env3 = createMockBackgroundEnv({
    initialTabs: sharedTabs,
    sessionStore: sharedSessionStore,
  });
  await env3.flushMicrotasks();
  env3.calls.fetch.length = 0;

  await env3.dispatchMessage(
    { type: "AP_CLAIM_TASK", taskId: "wc_persist_nb", mode: "notebook", port: 18090 },
    902
  );
  const handoffClaimFetch = env3.calls.fetch.find(
    (c) => c.url.endsWith("/workcell/api/claim") && c.body.task_id === "wc_persist_nb"
  );
  assert.ok(handoffClaimFetch);
  assert.equal(handoffClaimFetch.body.claimant_id, `${originalBridgeId}:tab:902`);
  assert.equal(
    handoffClaimFetch.body.handoff_from_claimant_id,
    `${originalBridgeId}:tab:901`,
    "post-reload Notebook handoff must preserve original handoff_from_claimant_id"
  );

  // Fallback when chrome.storage.session is unavailable (e.g. stripped unit-test mock)
  const envNoSession = createMockBackgroundEnv({
    initialTabs: [{ id: 903, url: "https://gemini.google.com/app", active: true }],
    disableSessionStorage: true,
  });
  await envNoSession.flushMicrotasks();
  await envNoSession.bg.ensureSessionLoaded();
  assert.match(envNoSession.bg.state.bridgeId, /^ext-[0-9a-f]+$/);
  const noSessionClaim = await envNoSession.dispatchMessage(
    { type: "AP_CLAIM_TASK", taskId: "wc_no_session", mode: "task", port: 18090 },
    903
  );
  assert.equal(noSessionClaim.ok, true);
  const noSessionFetch = envNoSession.calls.fetch.find((c) => c.url.endsWith("/workcell/api/claim"));
  assert.equal(noSessionFetch.body.claimant_id, `${envNoSession.bg.state.bridgeId}:tab:903`);
});

test("bridge/status mock matches nested Rust gateway schema in probeGatewayPort", async () => {
  const env = createMockBackgroundEnv({
    initialTabs: [{ id: 950, url: "https://gemini.google.com/app", active: true }],
  });
  await env.flushMicrotasks();

  const gw = env.bg.state.knownGateways.get(18090);
  assert.ok(gw, "expected port 18090 gateway entry after initial discovery");
  assert.equal(gw.connected, true);
  assert.equal(gw.bridge?.connected, true);
  assert.equal(gw.bridge?.active_gemini_tabs, 1);
  assert.deepEqual(gw.bridge?.active_sessions, []);
  assert.equal(gw.bridge?.circuit_breaker_until_unix, 0);
  assert.equal(gw.bridge?.extension_version, "0.2.5");
});

test("content streamTurnUntilSettled & runAcpTaskSession report explicit timeout failure on mid-turn timeout with partial output", async () => {
  // 1. Direct streamTurnUntilSettled check: partial response still generating when TURN_TIMEOUT_MS expires
  const directEnv = createMockContentEnv({
    turnTimeoutMs: 55,
    streamIntervalMs: 15,
    bgResponses: {
      AP_STREAM_CHUNK: () => ({ ok: true }),
    },
  });
  const stopBtn = new MockElement("button", {
    attrs: { "aria-label": "Stop response" },
    children: [new MockElement("mat-icon", { attrs: { fonticon: "stop" }, children: ["stop"] })],
  });
  const partialResp = new MockElement("model-response", {
    children: ["Partial truncated analysis before timeout..."],
  });
  directEnv.body.appendChild(stopBtn);
  directEnv.body.appendChild(partialResp);

  const turnOut = await directEnv.content.streamTurnUntilSettled("wc_timeout_direct", new Set(), null);
  assert.equal(turnOut.timedOut, true, "turn must report timedOut: true when deadline expires");
  assert.match(turnOut.text, /Partial truncated analysis/);
  assert.equal(directEnv.content.runtimeState.timedOut, true);
  assert.equal(stopBtn._clicked, 1, "timed-out turn must click Stop button");

  // 2. Full runAcpTaskSession check: mid-turn timeout with partial output calls AP_FAIL_TASK (never AP_COMPLETE_TASK)
  const sessEnv = createMockContentEnv({
    turnTimeoutMs: 55,
    streamIntervalMs: 15,
    skipPacing: true,
    bgResponses: {
      AP_CLAIM_TASK: () => ({
        ok: true,
        port: 18090,
        acp_bootstrap_prompt: "Analyze wc_timeout_session thoroughly",
      }),
      AP_STREAM_CHUNK: () => ({ ok: true }),
      AP_FAIL_TASK: () => ({ ok: true }),
      AP_COMPLETE_TASK: () => ({ ok: true }),
      AP_TASK_FINISHED: () => ({ ok: true }),
    },
  });

  const composer = new MockElement("textarea", {
    attrs: { placeholder: "Ask Gemini" },
  });
  composer.value = "";
  const sendBtn = new MockElement("button", {
    attrs: { "aria-label": "Send message" },
    classes: ["send-button"],
  });
  const sessStopBtn = new MockElement("button", {
    attrs: { "aria-label": "Stop generating" },
    children: [new MockElement("mat-icon", { attrs: { fonticon: "stop" }, children: ["stop"] })],
  });
  sendBtn._onClick = () => {
    composer.value = "";
    sessEnv.body.appendChild(sessStopBtn);
    sessEnv.body.appendChild(
      new MockElement("model-response", {
        children: ["Half-written response that never finished"],
      })
    );
  };
  sessEnv.body.appendChild(composer);
  sessEnv.body.appendChild(sendBtn);

  await sessEnv.content.runAcpTaskSession(
    "wc_timeout_session",
    "chat",
    "gemini_web_chat",
    18090,
    null
  );

  assert.equal(sessEnv.content.runtimeState.phase, "error");
  assert.equal(sessEnv.content.runtimeState.timedOut, true);
  assert.equal(
    sessEnv.bgCalls.some((c) => c.type === "AP_COMPLETE_TASK"),
    false,
    "timed-out turn with partial output must NEVER auto-complete as clean success"
  );
  const failCall = sessEnv.bgCalls.find((c) => c.type === "AP_FAIL_TASK");
  assert.ok(failCall, "timed-out turn must call AP_FAIL_TASK");
  assert.equal(failCall.timedOut, true);
  assert.match(failCall.error, /timed out/i);
  assert.match(failCall.error, /partial\/truncated output/i);
});

test("allowlisted 'Cancel response generation?' (Yes, cancel) confirmation & strict rejection of ToS/security/CAPTCHA dialogs", async () => {
  const env = createMockContentEnv({ cancelModalWaitMs: 300 });
  const {
    findCancelGenerationModal,
    confirmCancelGenerationDialog,
    stopGenerationAndConfirm,
    clickOnboardingButtons,
    detectUnusualTrafficOrRateLimit,
  } = env.content;

  // 1. Legitimate "Cancel response generation?" modal with anchored "Yes, cancel" button
  const cancelDlg = new MockElement("mat-dialog-container", {
    attrs: { role: "dialog" },
    children: [
      new MockElement("h2", { children: ["Cancel response generation?"] }),
      new MockElement("p", { children: ["Stopping now will discard the unfinished draft."] }),
    ],
  });
  const keepBtn = new MockElement("button", { children: ["Keep generating"] });
  const yesCancelBtn = new MockElement("button", { children: ["Yes, cancel"] });
  yesCancelBtn._onClick = () => cancelDlg.remove();
  cancelDlg.appendChild(keepBtn);
  cancelDlg.appendChild(yesCancelBtn);
  env.body.appendChild(cancelDlg);

  const found = findCancelGenerationModal();
  assert.ok(found, "should match legitimate 'Cancel response generation?' modal");
  assert.equal(found.confirmButton, yesCancelBtn);
  assert.equal(await confirmCancelGenerationDialog(0), true);
  assert.equal(yesCancelBtn._clicked, 1);
  assert.equal(keepBtn._clicked || 0, 0);
  assert.equal(findCancelGenerationModal(), null);

  // 2. stopGenerationAndConfirm clicks Stop and confirms a delayed "Cancel response generation?" modal
  const stopBtn = new MockElement("button", {
    attrs: { "aria-label": "Stop generating" },
    children: [new MockElement("mat-icon", { attrs: { fonticon: "stop" }, children: ["stop"] })],
  });
  let asyncYesBtn = null;
  stopBtn._onClick = () => {
    setTimeout(() => {
      const delayedDlg = new MockElement("div", {
        attrs: { role: "dialog" },
        children: [new MockElement("p", { children: ["Cancel response generation?"] })],
      });
      asyncYesBtn = new MockElement("button", { children: ["Yes, cancel"] });
      asyncYesBtn._onClick = () => delayedDlg.remove();
      delayedDlg.appendChild(asyncYesBtn);
      env.body.appendChild(delayedDlg);
    }, 30);
  };
  env.body.appendChild(stopBtn);
  const stopRes = await stopGenerationAndConfirm({ waitForModalMs: 400 });
  assert.equal(stopRes.stopped, true);
  assert.equal(stopRes.confirmedModal, true);
  assert.equal(stopBtn._clicked, 1);
  assert.equal(asyncYesBtn._clicked, 1);
  stopBtn.remove();

  // 3. Strictly reject ToS, privacy, consent, cookie, CAPTCHA, unusual traffic, sign-in, account, billing, upgrade, non-anchored cancel buttons
  const forbiddenDialogs = [
    { text: "Cancel response generation? By continuing you agree to Terms of Service.", btn: "Yes, cancel" },
    { text: "Updated Privacy Policy & Cookie Consent", btn: "Yes, cancel" },
    { text: "Cancel response generation? Please verify your identity / CAPTCHA.", btn: "Yes, cancel" },
    { text: "Unusual traffic detected on your account. Please sign in.", btn: "Yes, cancel" },
    { text: "Account suspended or restricted due to quota limit.", btn: "Yes, cancel" },
    { text: "Upgrade your billing subscription to raise limit.", btn: "Yes, cancel" },
    { text: "Cancel response generation?", btn: "Yes, cancel subscription" },
  ];
  for (const spec of forbiddenDialogs) {
    const badDlg = new MockElement("mat-dialog-container", {
      attrs: { role: "dialog" },
      children: [new MockElement("p", { children: [spec.text] })],
    });
    const badBtn = new MockElement("button", { children: [spec.btn] });
    badDlg.appendChild(badBtn);
    env.body.appendChild(badDlg);
    assert.equal(
      findCancelGenerationModal(),
      null,
      `must reject dialog: "${spec.text}" / button: "${spec.btn}"`
    );
    assert.equal(await confirmCancelGenerationDialog(0), false);
    assert.equal(badBtn._clicked || 0, 0);
    badDlg.remove();
  }

  // 4. Hardened clickOnboardingButtons rejects "Accept" & "Continue", skips ToS/security dialogs, allows benign "Got it"
  const tosOnboard = new MockElement("mat-dialog-container", {
    attrs: { role: "dialog" },
    children: [
      new MockElement("p", { children: ["Review our Terms of Service and Privacy Policy"] }),
    ],
  });
  const acceptBtn = new MockElement("button", { children: ["Accept"] });
  const continueBtn = new MockElement("button", { children: ["Continue"] });
  const tosGotItBtn = new MockElement("button", { children: ["Got it"] });
  tosOnboard.appendChild(acceptBtn);
  tosOnboard.appendChild(continueBtn);
  tosOnboard.appendChild(tosGotItBtn);
  env.body.appendChild(tosOnboard);
  assert.equal(await clickOnboardingButtons(), false, "must never click buttons inside ToS/privacy dialog");
  assert.equal(acceptBtn._clicked || 0, 0);
  assert.equal(continueBtn._clicked || 0, 0);
  assert.equal(tosGotItBtn._clicked || 0, 0);
  tosOnboard.remove();

  // Plain dialog with "Accept" or "Continue" must ALSO be rejected
  const plainAcceptDlg = new MockElement("div", {
    attrs: { role: "dialog" },
    children: [new MockElement("p", { children: ["Welcome to Gemini Workspace"] })],
  });
  const plainAccept = new MockElement("button", { children: ["Accept"] });
  const plainContinue = new MockElement("button", { children: ["Continue"] });
  plainAcceptDlg.appendChild(plainAccept);
  plainAcceptDlg.appendChild(plainContinue);
  env.body.appendChild(plainAcceptDlg);
  assert.equal(await clickOnboardingButtons(), false, "Accept and Continue must be removed from onboarding regex");
  plainAcceptDlg.remove();

  // Benign dialog with "Got it" IS allowed
  const benignDlg = new MockElement("div", {
    attrs: { role: "dialog" },
    children: [new MockElement("p", { children: ["Try Gemini Canvas for structured drafts"] })],
  });
  const gotItBtn = new MockElement("button", { children: ["Got it"] });
  benignDlg.appendChild(gotItBtn);
  env.body.appendChild(benignDlg);
  assert.equal(await clickOnboardingButtons(), true);
  assert.equal(gotItBtn._clicked, 1);
  benignDlg.remove();

  // 5. Expanded ToS/account-safety detection severities (severe -> 86400s, standard -> 21600s)
  const severeAlert = new MockElement("div", {
    attrs: { role: "alert" },
    children: ["Your Google account has been suspended due to automated queries."],
  });
  env.body.appendChild(severeAlert);
  const sevHit = detectUnusualTrafficOrRateLimit();
  assert.ok(sevHit);
  assert.equal(sevHit.severity, "severe");
  assert.equal(sevHit.cooldownSecs, 86400);
  severeAlert.remove();

  const stdAlert = new MockElement("div", {
    attrs: { role: "alert" },
    children: ["Rate limit exceeded. Too many requests."],
  });
  env.body.appendChild(stdAlert);
  const stdHit = detectUnusualTrafficOrRateLimit();
  assert.ok(stdHit);
  assert.equal(stdHit.severity, "standard");
  assert.equal(stdHit.cooldownSecs, 21600);
  stdAlert.remove();

  // 6. On /sorry or accounts.google.com challenge page, stopGenerationAndConfirm NEVER clicks anything
  const sorryEnv = createMockContentEnv({
    href: "https://accounts.google.com/v3/signin/challenge/pwd",
    cancelModalWaitMs: 50,
  });
  const sorryStop = new MockElement("button", {
    attrs: { "aria-label": "Stop generating" },
    children: [new MockElement("mat-icon", { attrs: { fonticon: "stop" }, children: ["stop"] })],
  });
  const sorryDlg = new MockElement("div", {
    attrs: { role: "dialog" },
    children: [
      new MockElement("p", { children: ["Cancel response generation?"] }),
      new MockElement("button", { children: ["Yes, cancel"] }),
    ],
  });
  sorryEnv.body.appendChild(sorryStop);
  sorryEnv.body.appendChild(sorryDlg);
  const sorryStopRes = await sorryEnv.content.stopGenerationAndConfirm({ waitForModalMs: 50 });
  assert.equal(sorryStopRes.stopped, false);
  assert.equal(sorryStopRes.confirmedModal, false);
  assert.equal(sorryStop._clicked || 0, 0);
  const sorryUrlHit = sorryEnv.content.detectUnusualTrafficOrRateLimit();
  assert.ok(sorryUrlHit);
  assert.equal(sorryUrlHit.severity, "severe");
  assert.equal(sorryUrlHit.cooldownSecs, 86400);
});

test("idle-stall vs active streaming: active stream exceeding turnIdleStallMs completes cleanly while idle-stalled turn fails fast", async () => {
  // 1. Active streaming past turnIdleStallMs (75ms) completes cleanly without timing out
  const streamEnv = createMockContentEnv({
    turnIdleStallMs: 75,
    turnMaxTotalMs: 2500,
    turnSettleMs: 35,
    streamIntervalMs: 15,
    cancelModalWaitMs: 25,
    bgResponses: { AP_STREAM_CHUNK: () => ({ ok: true }) },
  });
  const stopBtn = new MockElement("button", {
    attrs: { "aria-label": "Stop response" },
    children: [new MockElement("mat-icon", { attrs: { fonticon: "stop" }, children: ["stop"] })],
  });
  const respNode = new MockElement("model-response", { children: ["Chunk 0"] });
  streamEnv.body.appendChild(stopBtn);
  streamEnv.body.appendChild(respNode);

  // Stream 6 chunks spaced 30ms apart (~180ms total > 2x turnIdleStallMs), then stop generating
  let step = 0;
  const timer = setInterval(() => {
    step += 1;
    if (step <= 6) {
      respNode.textContent = `${respNode.textContent} · Chunk ${step}`;
    } else {
      clearInterval(timer);
      stopBtn.remove();
    }
  }, 30);

  const activeOut = await streamEnv.content.streamTurnUntilSettled("wc_active_stream", new Set(), null);
  clearInterval(timer);
  assert.equal(activeOut.timedOut, false, "actively streaming turn past turnIdleStallMs must NOT time out");
  assert.equal(activeOut.timeoutKind, null);
  assert.match(activeOut.text, /Chunk 6/);
  assert.equal(stopBtn._clicked || 0, 0);

  // 2. Idle-stalled turn fails fast with timeoutKind: "idle_stall" and forwards timeoutKind in AP_FAIL_TASK
  const stallEnv = createMockContentEnv({
    turnIdleStallMs: 70,
    turnMaxTotalMs: 3000,
    turnSettleMs: 500,
    streamIntervalMs: 15,
    cancelModalWaitMs: 60,
    skipPacing: true,
    bgResponses: {
      AP_CLAIM_TASK: () => ({
        ok: true,
        port: 18090,
        acp_bootstrap_prompt: "Run idle stall test",
      }),
      AP_STREAM_CHUNK: () => ({ ok: true }),
      AP_FAIL_TASK: () => ({ ok: true }),
      AP_COMPLETE_TASK: () => ({ ok: true }),
      AP_TASK_FINISHED: () => ({ ok: true }),
    },
  });
  const composer = new MockElement("textarea", { attrs: { placeholder: "Ask Gemini" } });
  composer.value = "";
  const sendBtn = new MockElement("button", {
    attrs: { "aria-label": "Send message" },
    classes: ["send-button"],
  });
  const stallStop = new MockElement("button", {
    attrs: { "aria-label": "Stop generating" },
    children: [new MockElement("mat-icon", { attrs: { fonticon: "stop" }, children: ["stop"] })],
  });
  let stallConfirmBtn = null;
  stallStop._onClick = () => {
    const modal = new MockElement("mat-dialog-container", {
      attrs: { role: "dialog" },
      children: [new MockElement("p", { children: ["Cancel response generation?"] })],
    });
    stallConfirmBtn = new MockElement("button", { children: ["Yes, cancel"] });
    stallConfirmBtn._onClick = () => modal.remove();
    modal.appendChild(stallConfirmBtn);
    stallEnv.body.appendChild(modal);
  };
  sendBtn._onClick = () => {
    composer.value = "";
    stallEnv.body.appendChild(stallStop);
    stallEnv.body.appendChild(
      new MockElement("model-response", { children: ["Stalled partial output"] })
    );
  };
  stallEnv.body.appendChild(composer);
  stallEnv.body.appendChild(sendBtn);

  const startedAt = Date.now();
  await stallEnv.content.runAcpTaskSession("wc_idle_stall", "chat", "gemini_web_chat", 18090, null);
  const elapsedMs = Date.now() - startedAt;
  assert.ok(elapsedMs < 1500, `idle-stalled turn should fail fast (took ${elapsedMs}ms)`);
  const failCall = stallEnv.bgCalls.find((c) => c.type === "AP_FAIL_TASK");
  assert.ok(failCall, "idle-stalled turn must call AP_FAIL_TASK");
  assert.equal(failCall.timedOut, true);
  assert.equal(failCall.timeoutKind, "idle_stall");
  assert.match(failCall.error, /timed out/i);
  assert.match(failCall.error, /partial\/truncated output/i);
  assert.equal(stallStop._clicked, 1);
  assert.equal(stallConfirmBtn._clicked, 1, "timed-out stop must confirm 'Yes, cancel' dialog");

  // 3. Continuously streaming turn hitting turnMaxTotalMs triggers timeoutKind: "max_total"
  const capEnv = createMockContentEnv({
    turnIdleStallMs: 500,
    turnMaxTotalMs: 95,
    turnSettleMs: 500,
    streamIntervalMs: 15,
    cancelModalWaitMs: 25,
    bgResponses: { AP_STREAM_CHUNK: () => ({ ok: true }) },
  });
  const capStop = new MockElement("button", {
    attrs: { "aria-label": "Stop generating" },
    children: [new MockElement("mat-icon", { attrs: { fonticon: "stop" }, children: ["stop"] })],
  });
  const capResp = new MockElement("model-response", { children: ["Loop 0"] });
  capEnv.body.appendChild(capStop);
  capEnv.body.appendChild(capResp);
  let capStep = 0;
  const capTimer = setInterval(() => {
    capStep += 1;
    capResp.textContent = `${capResp.textContent} Loop ${capStep}`;
  }, 20);
  const capOut = await capEnv.content.streamTurnUntilSettled("wc_max_total", new Set(), null);
  clearInterval(capTimer);
  assert.equal(capOut.timedOut, true);
  assert.equal(capOut.timeoutKind, "max_total");
});

test("chrome.storage.local 6/hr & 20/day budget, 60s cooldown, hard-locked concurrency=1, and persistent circuit breaker sync", async () => {
  const sharedLocalStore = new Map();
  const baseTabs = [
    { id: 1001, url: "https://gemini.google.com/app", active: false, lastAccessed: 1000 },
  ];

  const env1 = createMockBackgroundEnv({
    initialTabs: baseTabs,
    localStore: sharedLocalStore,
  });
  await env1.flushMicrotasks();

  // 1. Hard-locked MAX_BROWSER_CONCURRENCY === 1 even if gateway advertises 3
  assert.equal(env1.bg.MAX_BROWSER_CONCURRENCY, 1);
  assert.equal(env1.bg.clampBrowserConcurrency(3), 1);
  env1.setFetchHandler(async (url) => {
    if (url.includes("/workcell/api/bridge/heartbeat")) {
      return {
        ok: true,
        status: 200,
        text: async () =>
          JSON.stringify({
            ok: true,
            workspace_root: "/tmp/ws",
            max_browser_concurrency: 3,
            pending_tasks: [],
            cancelled_tasks: [],
          }),
      };
    }
    return { ok: true, status: 200, text: async () => JSON.stringify({ ok: true }) };
  });
  await env1.bg.sendHeartbeat();
  assert.equal(env1.bg.state.maxConcurrentBrowserTasks, 1);

  // 2. Completing a task persists 60s..90s cooldown to chrome.storage.local and blocks immediate next dispatch
  const claim1 = await env1.dispatchMessage(
    { type: "AP_CLAIM_TASK", taskId: "wc_b1", mode: "task", port: 18090 },
    1001
  );
  assert.equal(claim1.ok, true);
  await env1.dispatchMessage(
    { type: "AP_COMPLETE_TASK", taskId: "wc_b1", summary: "done", port: 18090 },
    1001
  );
  const storedBudget = sharedLocalStore.get(env1.bg.BROWSER_BUDGET_LOCAL_STORAGE_KEY);
  assert.ok(storedBudget, "budget must persist under ap_browser_budget_local_v1 in chrome.storage.local");
  assert.ok(
    storedBudget.lastCooldownMs >= 60_000 && storedBudget.lastCooldownMs <= 90_000,
    `expected 60s..90s cooldown, got ${storedBudget.lastCooldownMs}`
  );
  assert.equal(storedBudget.dispatchedTasks.length, 1);

  // Immediate next AP_CLAIM_TASK is blocked by inter-task cooldown
  const blockedCooldown = await env1.dispatchMessage(
    { type: "AP_CLAIM_TASK", taskId: "wc_b2", mode: "task", port: 18090 },
    1001
  );
  assert.equal(blockedCooldown.ok, false);
  assert.equal(blockedCooldown.reason, "inter_task_cooldown");

  // 3. Simulate browser restart (new worker, EMPTY sessionStore, shared localStore) — cooldown survives!
  const env2 = createMockBackgroundEnv({
    initialTabs: baseTabs,
    localStore: sharedLocalStore,
    sessionStore: new Map(),
  });
  await env2.flushMicrotasks();
  const gateAfterRestart = env2.bg.canDispatchBrowserTaskNow("wc_b2");
  assert.equal(gateAfterRestart.allowed, false);
  assert.equal(gateAfterRestart.reason, "inter_task_cooldown");

  // 4. 6/hr hourly budget cap enforced across restart in maybeOpenTabForQueuedTask & AP_CLAIM_TASK
  const now = Date.now();
  sharedLocalStore.set(env2.bg.BROWSER_BUDGET_LOCAL_STORAGE_KEY, {
    dispatchedTasks: [
      { taskId: "wc_h1", ts: now - 50 * 60_000 },
      { taskId: "wc_h2", ts: now - 40 * 60_000 },
      { taskId: "wc_h3", ts: now - 30 * 60_000 },
      { taskId: "wc_h4", ts: now - 20 * 60_000 },
      { taskId: "wc_h5", ts: now - 10 * 60_000 },
      { taskId: "wc_h6", ts: now - 5 * 60_000 },
    ],
    lastFinishedAtMs: now - 120_000,
    lastFinishedTaskId: "wc_h6",
    nextAllowedAtMs: now - 10_000, // cooldown elapsed
    lastCooldownMs: 65_000,
  });
  const envHour = createMockBackgroundEnv({
    initialTabs: baseTabs,
    localStore: sharedLocalStore,
    sessionStore: new Map(),
  });
  await envHour.flushMicrotasks();
  envHour.calls.tabsSendMessage.length = 0;

  const hourGate = envHour.bg.canDispatchBrowserTaskNow("wc_h7");
  assert.equal(hourGate.allowed, false);
  assert.equal(hourGate.reason, "hourly_budget_exceeded");

  await envHour.bg.maybeOpenTabForQueuedTask(
    { task_id: "wc_h7", status: "queued", surface: "gemini_web_tasks", created: Math.floor(now / 1000) - 20 },
    18090,
    Math.floor(now / 1000)
  );
  assert.equal(envHour.calls.tabsSendMessage.length, 0, "hourly cap must block maybeOpenTabForQueuedTask");

  const claimH7 = await envHour.dispatchMessage(
    { type: "AP_CLAIM_TASK", taskId: "wc_h7", mode: "task", port: 18090 },
    1001
  );
  assert.equal(claimH7.ok, false);
  assert.equal(claimH7.reason, "hourly_budget_exceeded");

  // 5. 20/day daily budget cap enforced even when hourly count is 0
  const twentyOldTasks = Array.from({ length: 20 }, (_, i) => ({
    taskId: `wc_d${i + 1}`,
    ts: now - (2 + i * 0.5) * 3600_000, // 2h..11.5h ago (> 1h, < 24h)
  }));
  sharedLocalStore.set(envHour.bg.BROWSER_BUDGET_LOCAL_STORAGE_KEY, {
    dispatchedTasks: twentyOldTasks,
    lastFinishedAtMs: now - 2 * 3600_000,
    lastFinishedTaskId: "wc_d20",
    nextAllowedAtMs: now - 3600_000,
    lastCooldownMs: 60_000,
  });
  const envDay = createMockBackgroundEnv({
    initialTabs: baseTabs,
    localStore: sharedLocalStore,
    sessionStore: new Map(),
  });
  await envDay.flushMicrotasks();
  const dayStatus = envDay.bg.getBrowserBudgetStatus();
  assert.equal(dayStatus.hourCount, 0);
  assert.equal(dayStatus.dayCount, 20);
  const dayGate = envDay.bg.canDispatchBrowserTaskNow("wc_d21");
  assert.equal(dayGate.allowed, false);
  assert.equal(dayGate.reason, "daily_budget_exceeded");

  // 6. tabs.onUpdated accounts.google.com challenge triggers persistent 24h severe breaker in chrome.storage.local
  //    that survives restart AND survives gateway circuit_breaker_until_unix === 0 unless explicitly cleared!
  sharedLocalStore.delete(envDay.bg.BROWSER_BUDGET_LOCAL_STORAGE_KEY);
  const envCb1 = createMockBackgroundEnv({
    initialTabs: baseTabs,
    localStore: sharedLocalStore,
    sessionStore: new Map(),
  });
  await envCb1.flushMicrotasks();
  await envCb1.bg.registerDedicatedAcpTabId(1001);
  for (const fn of envCb1.listeners.onUpdated) {
    fn(
      1001,
      { url: "https://accounts.google.com/v3/signin/challenge/pwd" },
      { id: 1001, url: "https://accounts.google.com/v3/signin/challenge/pwd" }
    );
  }
  await envCb1.flushMicrotasks();

  const storedCb = sharedLocalStore.get(envCb1.bg.CIRCUIT_BREAKER_LOCAL_STORAGE_KEY);
  assert.ok(storedCb, "circuit breaker must persist under ap_circuit_breaker_local_v1");
  assert.equal(storedCb.severity, "severe");
  assert.ok(storedCb.triggeredAtMs > 0);
  const remainingSec = (storedCb.untilMs - Date.now()) / 1000;
  assert.ok(remainingSec > 85_000 && remainingSec <= 86_405, `expected 24h severe breaker, got ${remainingSec}s`);

  // Simulate full browser restart (empty sessionStore, shared localStore)
  const envCb2 = createMockBackgroundEnv({
    initialTabs: baseTabs,
    localStore: sharedLocalStore,
    sessionStore: new Map(),
  });
  await envCb2.flushMicrotasks();
  assert.equal(envCb2.bg.isCircuitBreakerActive(), true, "local breaker must survive browser restart");

  // Gateway heartbeat with circuit_breaker_until_unix === 0 and NO cleared_at must NOT clear local breaker
  envCb2.setFetchHandler(async (url) => {
    if (url.includes("/workcell/api/bridge/heartbeat")) {
      return {
        ok: true,
        status: 200,
        text: async () =>
          JSON.stringify({
            ok: true,
            workspace_root: "/tmp/ws",
            circuit_breaker_until_unix: 0,
            pending_tasks: [],
            cancelled_tasks: [],
          }),
      };
    }
    return { ok: true, status: 200, text: async () => JSON.stringify({ ok: true }) };
  });
  await envCb2.bg.sendHeartbeat();
  assert.equal(
    envCb2.bg.isCircuitBreakerActive(),
    true,
    "gateway circuit_breaker_until_unix === 0 without cleared_at MUST NOT clear local breaker"
  );

  // Gateway heartbeat with stale cleared_at_unix <= triggeredAtMs MUST NOT clear local breaker
  const staleClearedUnix = Math.floor((storedCb.triggeredAtMs - 10_000) / 1000);
  envCb2.setFetchHandler(async (url) => {
    if (url.includes("/workcell/api/bridge/heartbeat")) {
      return {
        ok: true,
        status: 200,
        text: async () =>
          JSON.stringify({
            ok: true,
            workspace_root: "/tmp/ws",
            circuit_breaker_until_unix: 0,
            circuit_breaker_cleared_at_unix: staleClearedUnix,
            pending_tasks: [],
            cancelled_tasks: [],
          }),
      };
    }
    return { ok: true, status: 200, text: async () => JSON.stringify({ ok: true }) };
  });
  await envCb2.bg.sendHeartbeat();
  assert.equal(
    envCb2.bg.isCircuitBreakerActive(),
    true,
    "stale circuit_breaker_cleared_at_unix <= triggeredAtMs MUST NOT clear local breaker"
  );

  // Gateway heartbeat with newer cleared_at_unix * 1000 > triggeredAtMs DOES clear local breaker
  const freshClearedUnix = Math.floor((Date.now() + 5000) / 1000);
  envCb2.setFetchHandler(async (url) => {
    if (url.includes("/workcell/api/bridge/heartbeat")) {
      return {
        ok: true,
        status: 200,
        text: async () =>
          JSON.stringify({
            ok: true,
            workspace_root: "/tmp/ws",
            circuit_breaker_until_unix: 0,
            circuit_breaker_cleared_at_unix: freshClearedUnix,
            pending_tasks: [],
            cancelled_tasks: [],
          }),
      };
    }
    return { ok: true, status: 200, text: async () => JSON.stringify({ ok: true }) };
  });
  await envCb2.bg.sendHeartbeat();
  assert.equal(
    envCb2.bg.isCircuitBreakerActive(),
    false,
    "explicit gateway circuit_breaker_cleared_at_unix > triggeredAtMs should clear local breaker"
  );
});

test("popup.js displays circuit breaker remaining hours/minutes and 'Budget: X/6 hr · Y/20 day'", async () => {
  const elements = new Map();
  const makeEl = (id, tag = "div") => {
    const el = {
      id,
      tagName: tag.toUpperCase(),
      value: "",
      textContent: "",
      className: "",
      style: {},
      children: [],
      parentNode: { id: "body" },
      classList: {
        _set: new Set(),
        add(c) {
          this._set.add(c);
        },
        remove(c) {
          this._set.delete(c);
        },
      },
      addEventListener() {},
      appendChild(child) {
        this.children.push(child);
        return child;
      },
      insertAdjacentElement(_pos, child) {
        if (child && child.id) elements.set(child.id, child);
        return child;
      },
    };
    if (id) elements.set(id, el);
    return el;
  };

  for (const id of [
    "dot",
    "statusText",
    "portInput",
    "sessionsList",
    "savePortBtn",
    "btnTask",
    "btnChat",
    "btnAgent",
    "btnNotebook",
  ]) {
    makeEl(id);
  }

  const fakeStatus = {
    ok: true,
    gatewayConnected: true,
    gatewayPort: 18090,
    configuredPort: 18090,
    connectedGateways: [{ port: 18090 }],
    detectedModel: "Gemini Pro",
    activeGeminiTabs: 1,
    circuitBreakerUntilMs: Date.now() + (2 * 60 + 15) * 60_000, // 2h 15m remaining
    circuitBreakerReason: "Google account-safety check",
    circuitBreakerSeverity: "standard",
    budget: {
      hourCount: 4,
      maxTasksPerHour: 6,
      dayCount: 11,
      maxTasksPerDay: 20,
      cooldownRemainingMs: 0,
    },
    sessions: [],
  };

  const doc = {
    getElementById: (id) => elements.get(id) || null,
    createElement: (tag) => makeEl("", tag),
    createTextNode: (t) => ({ textContent: String(t) }),
  };

  const ctx = vm.createContext({
    document: doc,
    chrome: {
      runtime: {
        lastError: null,
        sendMessage: (msg, cb) => {
          if (msg.type === "AP_GET_STATUS" && typeof cb === "function") {
            cb(fakeStatus);
          }
        },
      },
    },
    Date,
    Math,
    Number,
    String,
    Array,
  });
  vm.runInContext(POPUP_SRC, ctx, { filename: "popup.js" });

  const safetyEl = elements.get("safetyStatus");
  assert.ok(safetyEl, "popup.js should create safetyStatus element");
  const renderedLines = safetyEl.children.map((c) => c.textContent);
  assert.ok(
    renderedLines.some((line) => line.includes("Budget: 4/6 hr · 11/20 day")),
    `expected Budget: 4/6 hr · 11/20 day, got: ${JSON.stringify(renderedLines)}`
  );
  assert.ok(
    renderedLines.some((line) => /Circuit breaker.*2h 1[45]m remaining/i.test(line)),
    `expected circuit breaker hours/minutes remaining, got: ${JSON.stringify(renderedLines)}`
  );
});

test("content detectGeminiPlanTier & normalizePlanTier: read-only badges, upsell CTAs, model switcher, conversation/HUD/history exclusions, NotebookLM & /sorry", async () => {
  // 1. normalizePlanTier canonicalization
  const normEnv = createMockContentEnv();
  const { normalizePlanTier, PLAN_UPSELL_EXCLUDE_RE } = normEnv.content;
  assert.equal(normalizePlanTier("ultra"), "ultra");
  assert.equal(normalizePlanTier("Google AI Ultra"), "ultra");
  assert.equal(normalizePlanTier("ai_ultra"), "ultra");
  assert.equal(normalizePlanTier("PRO"), "pro");
  assert.equal(normalizePlanTier("google-ai-pro"), "pro");
  assert.equal(normalizePlanTier("Gemini Advanced"), "advanced");
  assert.equal(normalizePlanTier("Google One AI Premium"), "advanced");
  assert.equal(normalizePlanTier("standard"), "standard");
  assert.equal(normalizePlanTier("free"), "standard");
  assert.equal(normalizePlanTier("profile"), null);
  assert.equal(normalizePlanTier(""), null);
  assert.equal(normalizePlanTier(null), null);
  assert.equal(PLAN_UPSELL_EXCLUDE_RE.test("Upgrade to Ultra"), true);
  assert.equal(PLAN_UPSELL_EXCLUDE_RE.test("Upgrade to Google AI Pro"), true);
  assert.equal(PLAN_UPSELL_EXCLUDE_RE.test("Try Gemini Advanced"), true);
  assert.equal(PLAN_UPSELL_EXCLUDE_RE.test("Google AI Ultra"), false);

  // 2. Pro user with visible "PRO" badge AND "Upgrade to Ultra" button -> detects "pro" without clicking anything
  const proWithUpsellEnv = createMockContentEnv();
  const proHeader = new MockElement("header");
  const proBadge = new MockElement("span", {
    attrs: { "data-test-id": "plan-badge" },
    classes: ["plan-pill"],
    children: ["PRO"],
  });
  const upgradeToUltraBtn = new MockElement("button", {
    children: [
      new MockElement("span", { children: ["Upgrade to "] }),
      new MockElement("span", { children: ["Ultra"] }),
    ],
  });
  const proSwitcher = new MockElement("button", {
    attrs: { "data-test-id": "model-selector" },
    children: ["2.5 Pro"],
  });
  proHeader.appendChild(proBadge);
  proHeader.appendChild(proSwitcher);
  proHeader.appendChild(upgradeToUltraBtn);
  proWithUpsellEnv.body.appendChild(proHeader);
  proWithUpsellEnv.body.appendChild(
    new MockElement("div", { classes: ["ql-editor"], attrs: { contenteditable: "true" } })
  );
  const proModelRes = proWithUpsellEnv.content.detectGeminiModel();
  assert.equal(proModelRes.planTier, "pro");
  assert.equal(proModelRes.modelName, "Gemini · 2.5 Pro");
  assert.equal(proWithUpsellEnv.content.detectGeminiPlanTier(), "pro");
  assert.equal(upgradeToUltraBtn._clicked || 0, 0, "plan detection must be strictly read-only");
  assert.equal(proSwitcher._clicked || 0, 0, "plan detection must never click model switcher");

  // 3. Explicit Ultra badge beats Advanced badge (priority ultra > pro > advanced); hidden badges ignored
  const ultraEnv = createMockContentEnv();
  const ultraHeader = new MockElement("header");
  ultraHeader.appendChild(new MockElement("span", { classes: ["plan-badge"], children: ["Gemini Advanced"] }));
  ultraHeader.appendChild(new MockElement("span", { attrs: { "data-test-id": "tier-pill" }, children: ["Google AI Ultra"] }));
  ultraEnv.body.appendChild(ultraHeader);
  assert.equal(ultraEnv.content.detectGeminiPlanTier(), "ultra");

  const hiddenBadgeEnv = createMockContentEnv();
  hiddenBadgeEnv.body.appendChild(
    new MockElement("span", {
      attrs: { "data-test-id": "plan-badge" },
      style: { display: "none" },
      children: ["ULTRA"],
    })
  );
  hiddenBadgeEnv.body.appendChild(
    new MockElement("div", { classes: ["ql-editor"], attrs: { contenteditable: "true" } })
  );
  assert.equal(hiddenBadgeEnv.content.detectGeminiPlanTier(), "standard");

  // 4. Free user on 2.5 Pro preview with "Upgrade to Google AI Pro" / "Try Gemini Advanced" / upsell <a href> -> "standard"
  for (const upsellEl of [
    new MockElement("button", { children: ["Upgrade to Google AI Pro"] }),
    new MockElement("button", { children: ["Try Gemini Advanced"] }),
    new MockElement("a", {
      attrs: { href: "https://one.google.com/explore-plan/gemini-advanced" },
      children: [new MockElement("span", { children: ["Gemini Advanced"] })],
    }),
  ]) {
    const freeEnv = createMockContentEnv();
    const hdr = new MockElement("header");
    hdr.appendChild(new MockElement("a", { attrs: { href: "/app" }, children: ["Gemini"] }));
    hdr.appendChild(new MockElement("button", { attrs: { "data-test-id": "model-selector" }, children: ["2.5 Pro"] }));
    hdr.appendChild(upsellEl);
    freeEnv.body.appendChild(hdr);
    freeEnv.body.appendChild(
      new MockElement("div", { classes: ["ql-editor"], attrs: { contenteditable: "true" } })
    );
    assert.equal(
      freeEnv.content.detectGeminiPlanTier(),
      "standard",
      `free user with upsell CTA "${upsellEl.textContent}" on 2.5 Pro preview must report "standard"`
    );
  }

  // 5. Pass 2: Model switcher explicit "ultra" / "advanced" token
  const switcherUltraEnv = createMockContentEnv();
  const switcherWrap = new MockElement("bard-mode-switcher");
  switcherWrap.appendChild(new MockElement("button", { children: ["Gemini 2.5 Ultra"] }));
  switcherUltraEnv.body.appendChild(switcherWrap);
  assert.equal(switcherUltraEnv.content.detectGeminiPlanTier(), "ultra");

  const switcherAdvEnv = createMockContentEnv();
  const advWrap = new MockElement("bard-mode-switcher");
  advWrap.appendChild(new MockElement("button", { children: ["Gemini Advanced"] }));
  switcherAdvEnv.body.appendChild(advWrap);
  assert.equal(switcherAdvEnv.content.detectGeminiPlanTier(), "advanced");

  // 6. Pass 4: Model switcher "pro" fallback when NO upsell CTA is present
  const switcherProEnv = createMockContentEnv();
  switcherProEnv.body.appendChild(
    new MockElement("button", { attrs: { "data-test-id": "model-selector" }, children: ["2.5 Pro"] })
  );
  assert.equal(switcherProEnv.content.detectGeminiPlanTier(), "pro");

  // 7. Ignores conversation text, chat history, and HUD -> hydrated Gemini returns "standard"
  const noiseEnv = createMockContentEnv();
  noiseEnv.body.appendChild(
    new MockElement("model-response", {
      children: [
        new MockElement("div", {
          classes: ["markdown"],
          children: [
            new MockElement("span", { classes: ["plan-badge"], children: ["Google AI Ultra"] }),
            "I upgraded to Gemini Advanced and Google AI Pro!",
          ],
        }),
      ],
    })
  );
  noiseEnv.body.appendChild(
    new MockElement("conversations-list", {
      children: [
        new MockElement("a", { attrs: { href: "/app/history999" }, children: ["Google AI Ultra review"] }),
      ],
    })
  );
  noiseEnv.body.appendChild(
    new MockElement("div", {
      attrs: { id: "ap-gemini-acp-hud" },
      children: [new MockElement("span", { classes: ["plan-badge"], children: ["ULTRA"] })],
    })
  );
  noiseEnv.body.appendChild(
    new MockElement("div", { classes: ["ql-editor"], attrs: { contenteditable: "true" } })
  );
  assert.equal(noiseEnv.content.detectGeminiPlanTier(), "standard");

  // 8. Pass 5: NotebookLM -> null; unhydrated gemini.google.com -> null; /sorry & sign-in -> null
  const nbEnv = createMockContentEnv({ href: "https://notebooklm.google.com/notebook/abc" });
  nbEnv.body.appendChild(new MockElement("span", { classes: ["plan-badge"], children: ["ULTRA"] }));
  assert.equal(nbEnv.content.detectGeminiPlanTier(), null);

  const unhydratedEnv = createMockContentEnv({ href: "https://gemini.google.com/app" });
  assert.equal(unhydratedEnv.content.detectGeminiPlanTier(), null);

  const sorryEnv = createMockContentEnv({ href: "https://gemini.google.com/sorry/index" });
  sorryEnv.body.appendChild(new MockElement("span", { classes: ["plan-badge"], children: ["ULTRA"] }));
  assert.equal(sorryEnv.content.detectGeminiPlanTier(), null);

  const signInEnv = createMockContentEnv({ href: "https://gemini.google.com/app" });
  signInEnv.body.appendChild(
    new MockElement("a", {
      attrs: { href: "https://accounts.google.com/ServiceLogin" },
      children: ["Sign in"],
    })
  );
  assert.equal(signInEnv.content.detectGeminiPlanTier(), null);

  // 9. runAcpTaskSession sends detectedPlan / detected_plan on AP_CLAIM_TASK and AP_STREAM_CHUNK
  const claimPlanEnv = createMockContentEnv({
    turnSettleMs: 30,
    streamIntervalMs: 15,
    skipPacing: true,
    bgResponses: {
      AP_CLAIM_TASK: () => ({ ok: true, port: 18090, acp_bootstrap_prompt: "Run wc_plan_test" }),
      AP_STREAM_CHUNK: () => ({ ok: true }),
      AP_COMPLETE_TASK: () => ({ ok: true }),
      AP_TASK_FINISHED: () => ({ ok: true }),
    },
  });
  const hdr = new MockElement("header");
  hdr.appendChild(new MockElement("span", { attrs: { "data-test-id": "plan-badge" }, children: ["Google AI Ultra"] }));
  claimPlanEnv.body.appendChild(hdr);
  const comp = new MockElement("textarea", { attrs: { placeholder: "Ask Gemini" } });
  comp.value = "";
  const sendBtn = new MockElement("button", { attrs: { "aria-label": "Send" }, classes: ["send-button"] });
  sendBtn._onClick = () => {
    comp.value = "";
    claimPlanEnv.body.appendChild(new MockElement("model-response", { children: ["Ultra grounded response"] }));
  };
  claimPlanEnv.body.appendChild(comp);
  claimPlanEnv.body.appendChild(sendBtn);

  await claimPlanEnv.content.runAcpTaskSession("wc_plan_test", "chat", "gemini_web_chat", 18090, null);
  assert.equal(claimPlanEnv.content.runtimeState.detectedPlan, "ultra");
  const claimCall = claimPlanEnv.bgCalls.find((c) => c.type === "AP_CLAIM_TASK");
  const streamCall = claimPlanEnv.bgCalls.find((c) => c.type === "AP_STREAM_CHUNK");
  assert.equal(claimCall?.detectedPlan, "ultra");
  assert.equal(claimCall?.detected_plan, "ultra");
  assert.equal(streamCall?.detectedPlan, "ultra");
  assert.equal(streamCall?.detected_plan, "ultra");
});

test("background detected_plan ingestion, non-clobbering, and forwarding on heartbeat, claim, and status", async () => {
  const env = createMockBackgroundEnv({
    initialTabs: [{ id: 1101, url: "https://gemini.google.com/app", active: true }],
  });
  await env.flushMicrotasks();
  env.calls.fetch.length = 0;

  // 1. AP_REGISTER_TAB ingests detectedPlan and forwards detected_plan on heartbeat
  await env.dispatchMessage(
    {
      type: "AP_REGISTER_TAB",
      mode: "chat",
      modelName: "Gemini · 2.5 Pro",
      detectedPlan: "ultra",
      port: 18090,
    },
    1101
  );
  assert.equal(env.bg.state.detectedPlan, "ultra");
  const hbFetch = env.calls.fetch.find((c) => c.url.endsWith("/workcell/api/bridge/heartbeat"));
  assert.ok(hbFetch);
  assert.equal(hbFetch.body.detected_plan, "ultra");

  // 2. Null detectedPlan on AP_CLAIM_TASK MUST NOT clobber existing "ultra" and still forwards detected_plan: "ultra"
  env.calls.fetch.length = 0;
  const claimResp = await env.dispatchMessage(
    {
      type: "AP_CLAIM_TASK",
      taskId: "wc_plan_fwd",
      mode: "task",
      detectedPlan: null,
      detected_plan: null,
      port: 18090,
    },
    1101
  );
  assert.equal(claimResp.ok, true);
  assert.equal(env.bg.state.detectedPlan, "ultra", "null detectedPlan must never clobber existing plan");
  const claimFetch = env.calls.fetch.find((c) => c.url.endsWith("/workcell/api/claim"));
  assert.ok(claimFetch);
  assert.equal(claimFetch.body.detected_plan, "ultra");

  // 3. AP_STREAM_CHUNK updates plan when non-null and preserves it when null
  await env.dispatchMessage(
    { type: "AP_STREAM_CHUNK", taskId: "wc_plan_fwd", delta: "hi", detected_plan: "pro", port: 18090 },
    1101
  );
  assert.equal(env.bg.state.detectedPlan, "pro");
  await env.dispatchMessage(
    { type: "AP_STREAM_CHUNK", taskId: "wc_plan_fwd", delta: "!", detectedPlan: null, port: 18090 },
    1101
  );
  assert.equal(env.bg.state.detectedPlan, "pro");

  // 4. AP_GET_STATUS exposes detectedPlan & dynamic budget
  const statusResp = await env.dispatchMessage({ type: "AP_GET_STATUS" });
  assert.equal(statusResp.ok, true);
  assert.equal(statusResp.detectedPlan, "pro");
  assert.equal(statusResp.budget.planTier, "pro");
});

test("background dynamic browser_budget sync, persistence across worker restart, and immutable anti-abuse JS ceilings", async () => {
  const sharedLocalStore = new Map();
  const baseTabs = [{ id: 1201, url: "https://gemini.google.com/app", active: false }];

  const env1 = createMockBackgroundEnv({
    initialTabs: baseTabs,
    localStore: sharedLocalStore,
  });
  await env1.flushMicrotasks();

  // Verify immutable ceiling & circuit breaker constants are untouched
  assert.equal(env1.bg.MAX_BROWSER_CONCURRENCY, 1);
  assert.equal(env1.bg.STANDARD_COOLDOWN_SECS, 21600);
  assert.equal(env1.bg.SEVERE_COOLDOWN_SECS, 86400);
  assert.equal(env1.bg.HARD_MIN_COOLDOWN_MS, 45_000);
  assert.equal(env1.bg.HARD_MAX_HOURLY_CAP, 15);
  assert.equal(env1.bg.HARD_MAX_DAILY_CAP, 75);

  // Direct clamp unit checks (including 0 and negative clamping UP to 45_000ms)
  assert.equal(env1.bg.clampHourlyBudgetCap(99), 15);
  assert.equal(env1.bg.clampHourlyBudgetCap(0), 1);
  assert.equal(env1.bg.clampHourlyBudgetCap(-5), 1);
  assert.equal(env1.bg.clampHourlyBudgetCap(null), 6);
  assert.equal(env1.bg.clampDailyBudgetCap(500), 75);
  assert.equal(env1.bg.clampDailyBudgetCap(0), 1);
  assert.equal(env1.bg.clampDailyBudgetCap(undefined), 20);
  assert.equal(env1.bg.clampMinCooldownMs(0), 45_000);
  assert.equal(env1.bg.clampMinCooldownMs(-10_000), 45_000);
  assert.equal(env1.bg.clampMinCooldownMs(5_000), 45_000);
  assert.equal(env1.bg.clampMinCooldownMs(45_000), 45_000);
  assert.equal(env1.bg.clampMinCooldownMs(90_000), 90_000);
  assert.equal(env1.bg.clampMinCooldownMs(null), 60_000);

  // 1. Gateway returns excessive limits (99/hr, 500/day, 5s spacing, conc=4) -> clamped to 15/75/45s/conc=1
  env1.setFetchHandler(async (url) => {
    if (url.includes("/workcell/api/bridge/heartbeat")) {
      return {
        ok: true,
        status: 200,
        text: async () =>
          JSON.stringify({
            ok: true,
            workspace_root: "/tmp/ws",
            max_browser_concurrency: 4,
            browser_budget: {
              hourly_cap: 99,
              daily_cap: 500,
              min_spacing_secs: 5,
              plan_tier: "ultra",
              preset: "ultra",
            },
            pending_tasks: [],
            cancelled_tasks: [],
          }),
      };
    }
    return { ok: true, status: 200, text: async () => JSON.stringify({ ok: true }) };
  });
  await env1.bg.sendHeartbeat();

  assert.equal(env1.bg.state.maxConcurrentBrowserTasks, 1);
  const clampedStatus = env1.bg.getBrowserBudgetStatus();
  assert.equal(clampedStatus.maxTasksPerHour, 15);
  assert.equal(clampedStatus.maxTasksPerDay, 75);
  assert.equal(clampedStatus.minCooldownMs, 45_000);
  assert.equal(clampedStatus.minSpacingSecs, 45);
  assert.equal(clampedStatus.planTier, "ultra");
  assert.equal(clampedStatus.preset, "ultra");
  assert.ok(clampedStatus.syncedAtMs > 0);

  // Identical second sync must NOT persist redundantly
  const syncedAgain = await env1.bg.syncBrowserBudgetFromGateway({
    hourly_cap: 99,
    daily_cap: 500,
    min_spacing_secs: 5,
    plan_tier: "ultra",
    preset: "ultra",
  });
  assert.equal(syncedAgain, false, "unchanged budget must not redundantly write storage");

  // Dynamic Ultra cap allows 10 tasks in an hour (above Standard 6/hr), blocks 16th
  const now = Date.now();
  env1.bg.state.browserBudget.dispatchedTasks = Array.from({ length: 10 }, (_, i) => ({
    taskId: `wc_u_${i}`,
    ts: now - (i + 1) * 60_000,
  }));
  env1.bg.state.browserBudget.nextAllowedAtMs = 0;
  assert.equal(env1.bg.canDispatchBrowserTaskNow("wc_u_11").allowed, true);

  env1.bg.state.browserBudget.dispatchedTasks = Array.from({ length: 15 }, (_, i) => ({
    taskId: `wc_u_${i}`,
    ts: now - (i + 1) * 60_000,
  }));
  const gate16 = env1.bg.canDispatchBrowserTaskNow("wc_u_16");
  assert.equal(gate16.allowed, false);
  assert.equal(gate16.reason, "hourly_budget_exceeded");

  // Ultra task completion cooldown lands in 45s..75s range
  env1.bg.state.browserBudget.dispatchedTasks = [];
  env1.bg.state.browserBudget.nextAllowedAtMs = 0;
  await env1.bg.recordBrowserTaskFinished("wc_u_fin", { now });
  assert.ok(
    env1.bg.state.browserBudget.lastCooldownMs >= 45_000 &&
      env1.bg.state.browserBudget.lastCooldownMs <= 75_000,
    `expected 45s..75s cooldown for Ultra, got ${env1.bg.state.browserBudget.lastCooldownMs}`
  );

  // 2. Restart worker (empty sessionStore, shared localStore) -> synced Ultra budget survives
  const env2 = createMockBackgroundEnv({
    initialTabs: baseTabs,
    localStore: sharedLocalStore,
    sessionStore: new Map(),
  });
  await env2.flushMicrotasks();
  const restartedStatus = env2.bg.getBrowserBudgetStatus();
  assert.equal(restartedStatus.maxTasksPerHour, 15);
  assert.equal(restartedStatus.maxTasksPerDay, 75);
  assert.equal(restartedStatus.minCooldownMs, 45_000);
  assert.equal(restartedStatus.planTier, "ultra");
  assert.equal(restartedStatus.preset, "ultra");

  // 3. Tampered storage + runtime mutation STILL clamp to 15/75/45_000 on hydration AND runtime read
  sharedLocalStore.set(env2.bg.BROWSER_BUDGET_LOCAL_STORAGE_KEY, {
    dispatchedTasks: [],
    lastFinishedAtMs: 0,
    lastFinishedTaskId: null,
    nextAllowedAtMs: 0,
    lastCooldownMs: 0,
    hourlyCap: 99,
    dailyCap: 500,
    minCooldownMs: 0,
    planTier: "ultra",
    preset: "custom",
    syncedAtMs: now,
  });
  const envTampered = createMockBackgroundEnv({
    initialTabs: baseTabs,
    localStore: sharedLocalStore,
    sessionStore: new Map(),
  });
  await envTampered.flushMicrotasks();
  assert.equal(envTampered.bg.state.browserBudget.hourlyCap, 15);
  assert.equal(envTampered.bg.state.browserBudget.dailyCap, 75);
  assert.equal(envTampered.bg.state.browserBudget.minCooldownMs, 45_000);

  // Direct runtime mutation also clamped on read and recordBrowserTaskFinished
  envTampered.bg.state.browserBudget.hourlyCap = 999;
  envTampered.bg.state.browserBudget.dailyCap = 9999;
  envTampered.bg.state.browserBudget.minCooldownMs = 0;
  const runtimeClamped = envTampered.bg.getBrowserBudgetStatus();
  assert.equal(runtimeClamped.maxTasksPerHour, 15);
  assert.equal(runtimeClamped.maxTasksPerDay, 75);
  assert.equal(runtimeClamped.minCooldownMs, 45_000);
  await envTampered.bg.recordBrowserTaskFinished("wc_tamper_fin", { now: now + 5000 });
  assert.ok(envTampered.bg.state.browserBudget.lastCooldownMs >= 45_000);

  // 4. probeGatewayPort (/workcell/api/bridge/status) syncs browser_budget with min_launch_spacing_ms
  const envProbe = createMockBackgroundEnv({
    initialTabs: baseTabs,
    fetchHandler: async (url) => {
      if (url.includes("/workcell/api/bridge/status")) {
        return {
          ok: true,
          status: 200,
          text: async () =>
            JSON.stringify({
              ok: true,
              port: 18090,
              mcp_url: "http://127.0.0.1:18090/mcp",
              workspace_root: "/tmp/ws",
              max_browser_concurrency: 4,
              browser_budget: {
                hourly_cap: 10,
                daily_cap: 45,
                min_launch_spacing_ms: 45_000,
                plan_tier: "pro",
                preset: "pro",
              },
              bridge: { connected: true, active_gemini_tabs: 1, active_sessions: [] },
            }),
        };
      }
      return { ok: true, status: 200, text: async () => JSON.stringify({ ok: true }) };
    },
  });
  await envProbe.flushMicrotasks();
  const probedStatus = envProbe.bg.getBrowserBudgetStatus();
  assert.equal(probedStatus.maxTasksPerHour, 10);
  assert.equal(probedStatus.maxTasksPerDay, 45);
  assert.equal(probedStatus.minCooldownMs, 45_000);
  assert.equal(probedStatus.planTier, "pro");
  assert.equal(probedStatus.preset, "pro");
  assert.equal(envProbe.bg.state.maxConcurrentBrowserTasks, 1);
});

test("popup.js renders Plan tier/preset (without redundancy), Spacing, Breaker: OK, dynamic Budget, and tripped breaker", () => {
  function runPopupWithStatus(fakeStatus) {
    const elements = new Map();
    const makeEl = (id, tag = "div") => {
      const el = {
        id,
        tagName: tag.toUpperCase(),
        value: "",
        textContent: "",
        className: "",
        style: {},
        children: [],
        parentNode: { id: "body" },
        classList: {
          _set: new Set(),
          add(c) {
            this._set.add(c);
          },
          remove(c) {
            this._set.delete(c);
          },
        },
        addEventListener() {},
        appendChild(child) {
          this.children.push(child);
          return child;
        },
        insertAdjacentElement(_pos, child) {
          if (child && child.id) elements.set(child.id, child);
          return child;
        },
      };
      if (id) elements.set(id, el);
      return el;
    };
    for (const id of [
      "dot",
      "statusText",
      "portInput",
      "sessionsList",
      "savePortBtn",
      "btnTask",
      "btnChat",
      "btnAgent",
      "btnNotebook",
    ]) {
      makeEl(id);
    }
    const ctx = vm.createContext({
      document: {
        getElementById: (id) => elements.get(id) || null,
        createElement: (tag) => makeEl("", tag),
        createTextNode: (t) => ({ textContent: String(t) }),
      },
      chrome: {
        runtime: {
          lastError: null,
          sendMessage: (msg, cb) => {
            if (msg.type === "AP_GET_STATUS" && typeof cb === "function") cb(fakeStatus);
          },
        },
      },
      Date,
      Math,
      Number,
      String,
      Array,
    });
    vm.runInContext(POPUP_SRC, ctx, { filename: "popup.js" });
    return { ctx, safetyEl: elements.get("safetyStatus") };
  }

  // 1. Healthy Ultra with preset: "ultra" avoids redundant "Plan: Ultra (ultra)" and shows Breaker: OK
  const resUltra = runPopupWithStatus({
    ok: true,
    gatewayConnected: true,
    gatewayPort: 18090,
    configuredPort: 18090,
    connectedGateways: [{ port: 18090 }],
    detectedModel: "Gemini · 2.5 Pro",
    detectedPlan: "ultra",
    activeGeminiTabs: 1,
    circuitBreakerUntilMs: 0,
    budget: {
      hourCount: 3,
      maxTasksPerHour: 15,
      dayCount: 12,
      maxTasksPerDay: 75,
      minCooldownMs: 45_000,
      minSpacingSecs: 45,
      planTier: "ultra",
      preset: "ultra",
      cooldownRemainingMs: 0,
    },
    sessions: [],
  });
  assert.equal(resUltra.ctx.formatPlanTierLabel("ultra"), "Ultra");
  assert.equal(resUltra.ctx.formatPlanTierLabel("pro"), "Pro");
  assert.equal(resUltra.ctx.formatPlanTierLabel("advanced"), "Advanced");
  assert.equal(resUltra.ctx.formatPlanTierLabel("standard"), "Standard");
  const ultraLines = resUltra.safetyEl.children.map((c) => c.textContent);
  assert.equal(ultraLines[0], "Plan: Ultra · Spacing: 45s · Breaker: OK");
  assert.equal(ultraLines[1], "Budget: 3/15 hr · 12/75 day");
  assert.equal(ultraLines.length, 2);

  // 2. Healthy Ultra with distinct preset ("conservative") + active cooldown suffix
  const resCons = runPopupWithStatus({
    ok: true,
    gatewayConnected: true,
    gatewayPort: 18090,
    configuredPort: 18090,
    connectedGateways: [{ port: 18090 }],
    detectedPlan: "ultra",
    activeGeminiTabs: 1,
    circuitBreakerUntilMs: 0,
    budget: {
      hourCount: 2,
      maxTasksPerHour: 6,
      dayCount: 8,
      maxTasksPerDay: 20,
      minCooldownMs: 60_000,
      preset: "conservative",
      cooldownRemainingMs: 28_400,
    },
    sessions: [],
  });
  const consLines = resCons.safetyEl.children.map((c) => c.textContent);
  assert.equal(consLines[0], "Plan: Ultra (conservative) · Spacing: 60s · Breaker: OK");
  assert.equal(consLines[1], "Budget: 2/6 hr · 8/20 day · Cooldown 29s");

  // 3. Tripped circuit breaker omits Breaker: OK and renders red breaker line
  const resTripped = runPopupWithStatus({
    ok: true,
    gatewayConnected: true,
    gatewayPort: 18090,
    configuredPort: 18090,
    connectedGateways: [{ port: 18090 }],
    detectedPlan: "pro",
    activeGeminiTabs: 1,
    circuitBreakerUntilMs: Date.now() + 95 * 60_000,
    circuitBreakerSeverity: "standard",
    circuitBreakerReason: "Unusual traffic check",
    budget: {
      hourCount: 5,
      maxTasksPerHour: 10,
      dayCount: 19,
      maxTasksPerDay: 45,
      minCooldownMs: 45_000,
      preset: "auto",
      cooldownRemainingMs: 0,
    },
    sessions: [],
  });
  const trippedLines = resTripped.safetyEl.children.map((c) => c.textContent);
  assert.equal(trippedLines[0], "Plan: Pro (auto) · Spacing: 45s");
  assert.equal(trippedLines[0].includes("Breaker: OK"), false);
  assert.equal(trippedLines[1], "Budget: 5/10 hr · 19/45 day");
  assert.match(trippedLines[2], /Circuit breaker \(standard\): 1h 3[45]m remaining — Unusual traffic check/);
  assert.equal(resTripped.safetyEl.children[2].style.color, "#f87171");
});

// ═══════════════════════════════════════════════════════════
// Issue #4: Live Chrome 159 Gemini Carbon + Chat|Task + Re-Probe + Gateway Sync
// ═══════════════════════════════════════════════════════════

test("Issue #4 (1): split-node <span>Gemini</span><span>Carbon</span> brand text -> detected_model 'Gemini Carbon', detected_plan 'ultra'", () => {
  const env = createMockContentEnv();
  const header = new MockElement("header");
  const logo = new MockElement("bard-logo", {
    children: [
      new MockElement("span", { children: ["Gemini"] }),
      new MockElement("span", { children: ["Carbon"] }),
    ],
  });
  header.appendChild(logo);
  env.body.appendChild(header);
  env.body.appendChild(
    new MockElement("div", { classes: ["ql-editor"], attrs: { contenteditable: "true" } })
  );

  // Raw textContent concatenates without space, normalizeGeminiBrandText fixes word boundary
  assert.equal(logo.textContent, "GeminiCarbon");
  assert.equal(env.content.normalizeGeminiBrandText(logo), "Gemini Carbon");
  assert.equal(env.content.normalizeGeminiBrandText("GeminiCarbon"), "Gemini Carbon");

  const detected = env.content.detectGeminiModel();
  assert.equal(detected.modelName, "Gemini Carbon");
  assert.equal(detected.modelId, "gemini-carbon");
  assert.equal(detected.planTier, "ultra");
  assert.equal(env.content.detectGeminiPlanTier(), "ultra");
  assert.equal(logo._clicked || 0, 0, "must be strictly read-only");
  assert.equal(logo._dispatchedEvents || 0, 0, "must dispatch zero synthetic events");
});

test("Issue #4 (2): strict 'gemini'-prefixed frontier codenames Gemini Neon and Gemini 4 Hydrogen -> 'ultra'", () => {
  const normEnv = createMockContentEnv();
  assert.equal(normEnv.content.normalizePlanTier("Gemini Carbon"), "ultra");
  assert.equal(normEnv.content.normalizePlanTier("Gemini Neon"), "ultra");
  assert.equal(normEnv.content.normalizePlanTier("Gemini 4 Hydrogen"), "ultra");
  assert.equal(normEnv.content.normalizePlanTier("Gemini 4.0 Hydrogen"), "ultra");
  assert.equal(normEnv.content.normalizePlanTier("gemini-4-hydrogen"), "ultra");

  const neonEnv = createMockContentEnv();
  const topBar = new MockElement("top-bar-actions", {
    children: [
      new MockElement("model-picker", {
        children: [
          new MockElement("button", {
            children: [
              new MockElement("span", { children: ["Gemini"] }),
              new MockElement("span", { children: ["Neon"] }),
            ],
          }),
        ],
      }),
    ],
  });
  neonEnv.body.appendChild(topBar);
  const neonModel = neonEnv.content.detectGeminiModel();
  assert.equal(neonModel.modelName, "Gemini Neon");
  assert.equal(neonModel.planTier, "ultra");

  const hydroEnv = createMockContentEnv();
  const banner = new MockElement("div", {
    attrs: { role: "banner" },
    children: [
      new MockElement("div", {
        attrs: { role: "button", "aria-haspopup": "menu" },
        children: [
          new MockElement("span", { children: ["Gemini"] }),
          new MockElement("span", { children: ["4"] }),
          new MockElement("span", { children: ["Hydrogen"] }),
        ],
      }),
    ],
  });
  hydroEnv.body.appendChild(banner);
  const hydroModel = hydroEnv.content.detectGeminiModel();
  assert.equal(hydroModel.modelName, "Gemini 4 Hydrogen");
  assert.equal(hydroModel.planTier, "ultra");
});

test("Issue #4 (3): bare 'Carbon' / 'NEON' in conversation body AND 'Gemini · Task' -> null / zero false positives", () => {
  const env = createMockContentEnv();
  const { normalizePlanTier } = env.content;
  assert.equal(normalizePlanTier("Carbon"), null);
  assert.equal(normalizePlanTier("NEON"), null);
  assert.equal(normalizePlanTier("Hydrogen"), null);
  assert.equal(normalizePlanTier("Gemini · Task"), null);
  assert.equal(normalizePlanTier("Gemini · Chat"), null);
  assert.equal(normalizePlanTier("Gemini · Carbon"), null);

  // Conversation prose containing bare Carbon, NEON, and even full Gemini Carbon / 4 Hydrogen must NEVER trigger ultra/pro
  const convEnv = createMockContentEnv();
  const turn = new MockElement("div", {
    classes: ["conversation-turn"],
    children: [
      new MockElement("div", {
        classes: ["model-response-text"],
        children: [
          "Discussing Carbon, NEON, Hydrogen, Gemini Carbon, and Gemini 4 Hydrogen in prose.",
          new MockElement("button", {
            attrs: { "aria-haspopup": "menu" },
            children: ["Gemini Carbon"],
          }),
        ],
      }),
      new MockElement("div", {
        classes: ["user-query-container"],
        attrs: { "data-message-author-role": "user" },
        children: [new MockElement("span", { classes: ["plan-badge"], children: ["Gemini Neon"] })],
      }),
    ],
  });
  convEnv.body.appendChild(turn);
  // Header with bare "Carbon" and "NEON" (missing "Gemini" prefix) + generic "Gemini · Task"
  const hdr = new MockElement("header", {
    children: [
      new MockElement("button", { attrs: { "aria-haspopup": "menu" }, children: ["Carbon"] }),
      new MockElement("button", { children: ["NEON"] }),
      new MockElement("span", { children: ["Gemini · Task"] }),
    ],
  });
  convEnv.body.appendChild(hdr);

  const convModel = convEnv.content.detectGeminiModel();
  assert.equal(convModel.modelName, "Gemini · Task");
  assert.equal(convModel.planTier, null, "unhydrated page with bare Carbon/NEON/conversation prose must return null");
  assert.equal(convEnv.content.detectGeminiPlanTier(), null);
});

test("Issue #4 (4): widened read-only top-bar / top-bar-actions / [role='banner'] / bard-logo / model-picker / aria-haspopup='menu' extraction", () => {
  const cases = [
    {
      name: "top-bar-actions",
      build: (body) => {
        const el = new MockElement("top-bar-actions", {
          children: [
            new MockElement("div", {
              attrs: { role: "button" },
              children: [
                new MockElement("span", { children: ["Gemini"] }),
                new MockElement("span", { children: ["Carbon"] }),
              ],
            }),
          ],
        });
        body.appendChild(el);
        return el;
      },
      modelName: "Gemini Carbon",
      planTier: "ultra",
    },
    {
      name: '[role="banner"]',
      build: (body) => {
        const el = new MockElement("div", {
          attrs: { role: "banner" },
          children: [new MockElement("button", { children: ["Gemini Neon"] })],
        });
        body.appendChild(el);
        return el;
      },
      modelName: "Gemini Neon",
      planTier: "ultra",
    },
    {
      name: "bard-logo",
      build: (body) => {
        const el = new MockElement("bard-logo", {
          children: [
            new MockElement("span", { children: ["Gemini"] }),
            new MockElement("span", { children: ["4 Hydrogen"] }),
          ],
        });
        body.appendChild(el);
        return el;
      },
      modelName: "Gemini 4 Hydrogen",
      planTier: "ultra",
    },
    {
      name: "model-picker",
      build: (body) => {
        const el = new MockElement("model-picker", {
          children: [new MockElement("div", { attrs: { role: "button" }, children: ["2.5 Pro"] })],
        });
        body.appendChild(el);
        return el;
      },
      modelName: "Gemini · 2.5 Pro",
      planTier: "pro",
    },
    {
      name: 'header [role="button"]',
      build: (body) => {
        const el = new MockElement("header", {
          children: [
            new MockElement("div", {
              attrs: { role: "button" },
              children: [
                new MockElement("span", { children: ["Gemini"] }),
                new MockElement("span", { children: ["Carbon"] }),
              ],
            }),
          ],
        });
        body.appendChild(el);
        return el;
      },
      modelName: "Gemini Carbon",
      planTier: "ultra",
    },
    {
      name: 'top-chrome [aria-haspopup="menu"]',
      build: (body) => {
        const el = new MockElement("div", {
          classes: ["app-bar"],
          rect: { left: 16, top: 12, right: 200, bottom: 48, width: 184, height: 36 },
          children: [
            new MockElement("button", {
              attrs: { "aria-haspopup": "menu" },
              rect: { left: 20, top: 14, right: 160, bottom: 44, width: 140, height: 30 },
              children: [
                new MockElement("span", { children: ["Gemini"] }),
                new MockElement("span", { children: ["Carbon"] }),
              ],
            }),
          ],
        });
        body.appendChild(el);
        return el;
      },
      modelName: "Gemini Carbon",
      planTier: "ultra",
    },
    {
      name: 'top-chrome [aria-haspopup="listbox"]',
      build: (body) => {
        const el = new MockElement("div", {
          classes: ["app-bar"],
          rect: { left: 16, top: 12, right: 200, bottom: 48, width: 184, height: 36 },
          children: [
            new MockElement("div", {
              attrs: { role: "button", "aria-haspopup": "listbox" },
              rect: { left: 20, top: 14, right: 160, bottom: 44, width: 140, height: 30 },
              children: ["Gemini Neon"],
            }),
          ],
        });
        body.appendChild(el);
        return el;
      },
      modelName: "Gemini Neon",
      planTier: "ultra",
    },
  ];

  for (const tc of cases) {
    const env = createMockContentEnv();
    const root = tc.build(env.body);
    const res = env.content.detectGeminiModel();
    assert.equal(res.modelName, tc.modelName, `${tc.name}: unexpected modelName`);
    assert.equal(res.planTier, tc.planTier, `${tc.name}: unexpected planTier`);
    for (const node of [root, ...root.querySelectorAll("*")]) {
      assert.equal(node._clicked || 0, 0, `${tc.name}: must never click`);
      assert.equal(node._dispatchedEvents || 0, 0, `${tc.name}: must never dispatch events`);
    }
  }
});

test("Issue #4 (5): composer upsell CTA in aria-label / title / mattooltip -> 'standard', overriding Chat | Task mode chips", () => {
  const attrCases = [
    { attr: "aria-label", val: "Upgrade to Google AI Pro", text: "" },
    { attr: "title", val: "Try Gemini Advanced", text: "PRO" },
    { attr: "mattooltip", val: "Upgrade to Google AI Pro", text: "" },
  ];

  for (const ac of attrCases) {
    const env = createMockContentEnv();
    const chatWin = new MockElement("chat-window-content");
    const inputArea = new MockElement("input-area-v2");
    inputArea.appendChild(
      new MockElement("div", { classes: ["ql-editor"], attrs: { contenteditable: "true" } })
    );
    const tablist = new MockElement("div", {
      attrs: { role: "tablist" },
      children: [
        new MockElement("button", { attrs: { role: "tab", "aria-selected": "true" }, children: ["Chat"] }),
        new MockElement("button", { attrs: { role: "tab" }, children: ["Task"] }),
      ],
    });
    const upsellBtn = new MockElement("button", {
      attrs: { [ac.attr]: ac.val },
      children: ac.text ? [ac.text] : [new MockElement("mat-icon", { children: ["bolt"] })],
    });
    inputArea.appendChild(tablist);
    inputArea.appendChild(upsellBtn);
    chatWin.appendChild(inputArea);
    env.body.appendChild(chatWin);

    assert.ok(
      env.content.getElementAllLabelText(upsellBtn).includes(ac.val),
      `getElementAllLabelText must capture ${ac.attr}`
    );
    assert.equal(
      env.content.detectGeminiPlanTier(),
      "standard",
      `composer upsell via ${ac.attr}="${ac.val}" must return "standard" and override Chat | Task chips`
    );
    assert.equal(upsellBtn._clicked || 0, 0);
  }
});

test("Issue #4 (6): visible enabled Chat | Task segmented control (or Agent mode) with NO upsell CTA and no Ultra codename -> 'pro'", () => {
  // 1. Enabled Chat | Task segmented control inside chat-window-content > input-area-v2
  const chatTaskEnv = createMockContentEnv();
  const chatWin = new MockElement("chat-window-content");
  const inputArea = new MockElement("input-area-v2");
  inputArea.appendChild(
    new MockElement("div", { classes: ["ql-editor"], attrs: { contenteditable: "true" } })
  );
  const seg = new MockElement("div", {
    attrs: { role: "tablist" },
    children: [
      new MockElement("button", { attrs: { role: "tab", "aria-selected": "true" }, children: ["Chat"] }),
      new MockElement("button", { attrs: { role: "tab" }, children: ["Task"] }),
    ],
  });
  inputArea.appendChild(seg);
  chatWin.appendChild(inputArea);
  chatTaskEnv.body.appendChild(chatWin);

  assert.equal(chatTaskEnv.content.detectPaidGeminiModeSelector(), "pro");
  assert.equal(chatTaskEnv.content.detectGeminiPlanTier(), "pro");
  for (const node of seg.querySelectorAll("*")) {
    assert.equal(node._clicked || 0, 0);
    assert.equal(node._dispatchedEvents || 0, 0);
  }

  // 2. Enabled Agent mode tab in composer chrome -> "pro"
  const agentEnv = createMockContentEnv();
  const agentInput = new MockElement("input-container");
  agentInput.appendChild(
    new MockElement("div", { classes: ["ql-editor"], attrs: { contenteditable: "true" } })
  );
  agentInput.appendChild(new MockElement("button", { attrs: { role: "tab" }, children: ["Agent"] }));
  agentEnv.body.appendChild(agentInput);
  assert.equal(agentEnv.content.detectGeminiPlanTier(), "pro");

  // 3. Disabled Chat | Task -> NOT "pro", falls back to hydrated "standard"
  const disabledEnv = createMockContentEnv();
  const disInput = new MockElement("input-area-v2");
  disInput.appendChild(
    new MockElement("div", { classes: ["ql-editor"], attrs: { contenteditable: "true" } })
  );
  disInput.appendChild(
    new MockElement("div", {
      attrs: { role: "tablist" },
      children: [
        new MockElement("button", { attrs: { role: "tab" }, children: ["Chat"] }),
        new MockElement("button", { attrs: { role: "tab", "aria-disabled": "true" }, children: ["Task"] }),
      ],
    })
  );
  disabledEnv.body.appendChild(disInput);
  assert.equal(disabledEnv.content.detectPaidGeminiModeSelector(), null);
  assert.equal(disabledEnv.content.detectGeminiPlanTier(), "standard");

  // 4. Chat | Task inside conversation turn -> excluded, falls back to hydrated "standard"
  const inConvEnv = createMockContentEnv();
  inConvEnv.body.appendChild(
    new MockElement("div", { classes: ["ql-editor"], attrs: { contenteditable: "true" } })
  );
  inConvEnv.body.appendChild(
    new MockElement("model-response", {
      children: [
        new MockElement("div", {
          attrs: { role: "tablist" },
          children: [
            new MockElement("button", { attrs: { role: "tab" }, children: ["Chat"] }),
            new MockElement("button", { attrs: { role: "tab" }, children: ["Task"] }),
          ],
        }),
        new MockElement("button", { attrs: { role: "tab" }, children: ["Agent"] }),
      ],
    })
  );
  assert.equal(inConvEnv.content.detectPaidGeminiModeSelector(), null);
  assert.equal(inConvEnv.content.detectGeminiPlanTier(), "standard");
});

test("Issue #4 (7): background.js generic 'Gemini' / 'Gemini · Task' never clobbers 'Gemini Carbon', and AP_UPDATE_TAB_META syncs & triggers debounced heartbeat", async () => {
  const env = createMockBackgroundEnv({
    initialTabs: [{ id: 1301, url: "https://gemini.google.com/app", active: true }],
  });
  await env.flushMicrotasks();

  // Strict frontier codename normalization in background.js
  assert.equal(env.bg.normalizePlanTier("Gemini Carbon"), "ultra");
  assert.equal(env.bg.normalizePlanTier("Gemini Neon"), "ultra");
  assert.equal(env.bg.normalizePlanTier("Gemini 4 Hydrogen"), "ultra");
  assert.equal(env.bg.normalizePlanTier("Carbon"), null);
  assert.equal(env.bg.normalizePlanTier("NEON"), null);
  assert.equal(env.bg.normalizePlanTier("Gemini · Task"), null);

  // Initial tab registration with generic model + standard plan
  await env.dispatchMessage(
    {
      type: "AP_REGISTER_TAB",
      mode: "task",
      modelName: "Gemini · Task",
      detectedPlan: "standard",
      port: 18090,
    },
    1301
  );
  assert.equal(env.bg.state.detectedModel, "Gemini · Task");
  assert.equal(env.bg.state.detectedPlan, "standard");

  env.calls.fetch.length = 0;

  // AP_UPDATE_TAB_META upgrades to Gemini Carbon + ultra, persists meta, and triggers immediate heartbeat
  const metaResp = await env.dispatchMessage(
    {
      type: "AP_UPDATE_TAB_META",
      modelName: "Gemini Carbon",
      detectedPlan: "ultra",
      port: 18090,
    },
    1301
  );
  assert.equal(metaResp.ok, true);
  assert.equal(metaResp.detectedModel, "Gemini Carbon");
  assert.equal(metaResp.detectedPlan, "ultra");
  assert.equal(metaResp.modelChanged, true);
  assert.equal(metaResp.planChanged, true);
  assert.equal(metaResp.heartbeatTriggered, true);
  assert.equal(env.bg.state.detectedModel, "Gemini Carbon");
  assert.equal(env.bg.state.detectedPlan, "ultra");
  assert.equal(env.bg.state.sessionsByTab.get(1301)?.modelName, "Gemini Carbon");

  const hbFetch = env.calls.fetch.find((c) => c.url.endsWith("/workcell/api/bridge/heartbeat"));
  assert.ok(hbFetch, "AP_UPDATE_TAB_META plan change must trigger gateway heartbeat");
  assert.equal(hbFetch.body.detected_model, "Gemini Carbon");
  assert.equal(hbFetch.body.detected_plan, "ultra");

  // Generic "Gemini" and "Gemini · Task" via AP_UPDATE_TAB_META, AP_REGISTER_TAB, AP_CLAIM_TASK, and AP_STREAM_CHUNK MUST NOT clobber "Gemini Carbon"
  env.calls.fetch.length = 0;
  const genericMetaResp = await env.dispatchMessage(
    {
      type: "AP_UPDATE_TAB_META",
      modelName: "Gemini",
      detectedPlan: null,
      port: 18090,
    },
    1301
  );
  assert.equal(genericMetaResp.modelChanged, false);
  assert.equal(genericMetaResp.planChanged, false);
  assert.equal(genericMetaResp.heartbeatTriggered, false);
  assert.equal(env.calls.fetch.length, 0, "no-op generic AP_UPDATE_TAB_META must not trigger heartbeat");
  assert.equal(env.bg.state.detectedModel, "Gemini Carbon");
  assert.equal(env.bg.state.sessionsByTab.get(1301)?.modelName, "Gemini Carbon");

  await env.dispatchMessage(
    {
      type: "AP_CLAIM_TASK",
      taskId: "wc_carbon_keep",
      mode: "task",
      modelName: "Gemini · Task",
      detectedPlan: null,
      port: 18090,
    },
    1301
  );
  assert.equal(env.bg.state.detectedModel, "Gemini Carbon");
  assert.equal(env.bg.state.sessionsByTab.get(1301)?.modelName, "Gemini Carbon");
  const claimFetch = env.calls.fetch.find((c) => c.url.endsWith("/workcell/api/claim"));
  assert.ok(claimFetch);
  assert.equal(claimFetch.body.model_name, "Gemini Carbon");
  assert.equal(claimFetch.body.detected_model, "Gemini Carbon");
  assert.equal(claimFetch.body.detected_plan, "ultra");

  await env.dispatchMessage(
    {
      type: "AP_STREAM_CHUNK",
      taskId: "wc_carbon_keep",
      delta: "chunk",
      modelName: "Gemini",
      port: 18090,
    },
    1301
  );
  assert.equal(env.bg.state.detectedModel, "Gemini Carbon");
  assert.equal(env.bg.state.sessionsByTab.get(1301)?.modelName, "Gemini Carbon");

  // Specific model ("Gemini 2.5 Pro") CAN update "Gemini Carbon", while generic "Gemini · Task" still cannot clobber it
  assert.equal(env.bg.ingestDetectedModel("Gemini 2.5 Pro", 1301), "Gemini 2.5 Pro");
  assert.equal(env.bg.ingestDetectedModel("Gemini · Task", 1301), "Gemini 2.5 Pro");
  assert.equal(env.bg.state.sessionsByTab.get(1301)?.modelName, "Gemini 2.5 Pro");
});

test("Issue #4 (8): bounded idle post-hydration re-probe timers (+1500ms, +4000ms) emit AP_UPDATE_TAB_META, cancel on lock-in/unload, and perform zero clicks/synthetic events", async () => {
  // Part A: Default delays are strictly [1500, 4000] and cancel cleanly on unload
  const defaultEnv = createMockContentEnv({
    bgResponses: {
      AP_REGISTER_TAB: () => ({ ok: true, gatewayConnected: true, gatewayPort: 18090 }),
      AP_UPDATE_TAB_META: () => ({ ok: true }),
    },
  });
  assert.deepEqual(Array.from(defaultEnv.content.IDLE_REPROBE_DELAYS_MS), [1500, 4000]);
  await defaultEnv.content.init();
  const reprobeTimers = defaultEnv.scheduledTimers.filter(
    (t) => t.delay === 1500 || t.delay === 4000
  );
  assert.deepEqual(
    reprobeTimers.map((t) => t.delay),
    [1500, 4000],
    "init() must schedule exactly 2 bounded re-probes at +1500ms and +4000ms"
  );
  defaultEnv.emitWindowEvent("pagehide");
  for (const t of reprobeTimers) {
    assert.ok(
      defaultEnv.clearedTimers.includes(t.id),
      `pagehide must cancel pending +${t.delay}ms re-probe timer`
    );
  }

  // Part B: Late DOM hydration discovered by first re-probe -> sends AP_UPDATE_TAB_META, cancels second timer, ZERO clicks/events
  const liveEnv = createMockContentEnv({
    reprobeDelaysMs: [25, 90],
    bgResponses: {
      AP_REGISTER_TAB: () => ({ ok: true, gatewayConnected: true, gatewayPort: 18090 }),
      AP_UPDATE_TAB_META: () => ({ ok: true }),
    },
  });
  liveEnv.body.appendChild(
    new MockElement("div", { classes: ["ql-editor"], attrs: { contenteditable: "true" } })
  );
  await liveEnv.content.init();
  assert.equal(liveEnv.content.runtimeState.detectedPlan, "standard");
  assert.equal(liveEnv.content.runtimeState.modelName, "Gemini · Task");
  assert.equal(liveEnv.bgCalls.filter((c) => c.type === "AP_UPDATE_TAB_META").length, 0);

  // Hydrate top-bar Gemini Carbon logo + Chat|Task buttons after init()
  const hydratedHeader = new MockElement("header", {
    children: [
      new MockElement("bard-logo", {
        children: [
          new MockElement("span", { children: ["Gemini"] }),
          new MockElement("span", { children: ["Carbon"] }),
        ],
      }),
      new MockElement("button", { attrs: { "aria-haspopup": "menu" }, children: ["Gemini Carbon"] }),
    ],
  });
  const hydratedTabs = new MockElement("div", {
    attrs: { role: "tablist" },
    children: [
      new MockElement("button", { attrs: { role: "tab" }, children: ["Chat"] }),
      new MockElement("button", { attrs: { role: "tab" }, children: ["Task"] }),
    ],
  });
  liveEnv.body.appendChild(hydratedHeader);
  liveEnv.body.appendChild(hydratedTabs);

  await new Promise((r) => setTimeout(r, 60));

  const metaCalls = liveEnv.bgCalls.filter((c) => c.type === "AP_UPDATE_TAB_META");
  assert.equal(metaCalls.length, 1, "first re-probe must send AP_UPDATE_TAB_META");
  assert.equal(metaCalls[0].modelName, "Gemini Carbon");
  assert.equal(metaCalls[0].detectedPlan, "ultra");
  assert.equal(metaCalls[0].detected_plan, "ultra");
  assert.equal(liveEnv.content.runtimeState.modelName, "Gemini Carbon");
  assert.equal(liveEnv.content.runtimeState.detectedPlan, "ultra");

  // Second timer (90ms) must have been cancelled once Ultra + specific model locked in
  const secondTimer = liveEnv.scheduledTimers.find((t) => t.delay === 90);
  assert.ok(secondTimer && liveEnv.clearedTimers.includes(secondTimer.id), "locked-in Ultra+model must cancel remaining re-probe timer");

  // Verify ZERO clicks and ZERO synthetic events across ALL DOM nodes
  for (const node of [hydratedHeader, hydratedTabs, ...liveEnv.body.querySelectorAll("*")]) {
    assert.equal(node._clicked || 0, 0, "re-probe must NEVER click any element");
    assert.equal(node._dispatchedEvents || 0, 0, "re-probe must NEVER dispatch synthetic events");
  }

  // Part C: If Ultra + specific model is ALREADY locked in during init(), zero re-probe timers are scheduled
  const lockedEnv = createMockContentEnv({
    bgResponses: {
      AP_REGISTER_TAB: () => ({ ok: true, gatewayConnected: true, gatewayPort: 18090 }),
    },
  });
  lockedEnv.body.appendChild(
    new MockElement("bard-logo", {
      children: [
        new MockElement("span", { children: ["Gemini"] }),
        new MockElement("span", { children: ["Carbon"] }),
      ],
    })
  );
  await lockedEnv.content.init();
  const lockedReprobeTimers = lockedEnv.scheduledTimers.filter(
    (t) => t.delay === 1500 || t.delay === 4000
  );
  assert.equal(
    lockedReprobeTimers.length,
    0,
    "already locked-in Ultra + specific model must schedule zero idle re-probe timers"
  );
});

// ═══════════════════════════════════════════════════════════
// Wave 5 (Issues #4 & #4b): Activity-Extended Deadlines, Fast Settle,
// Substantial-Output Fallback, partial_output Forwarding & Version Sync
// ═══════════════════════════════════════════════════════════

test("Wave 5 (1): streamTurnUntilSettled activity-extended deadline extends past turnMaxTotalMs while streaming, emits keepalive, and times out at turnHardCapMs", async () => {
  // 1. Default production constants & test-hook ceiling preservation
  const defaultsEnv = createMockContentEnv();
  assert.equal(defaultsEnv.content.TURN_IDLE_STALL_MS, 120000);
  assert.equal(defaultsEnv.content.TURN_MAX_TOTAL_MS, 600000);
  assert.equal(defaultsEnv.content.TURN_ACTIVE_EXTENSION_MS, 180000);
  assert.equal(defaultsEnv.content.TURN_HARD_CAP_MS, 1200000);
  assert.equal(defaultsEnv.content.STREAM_KEEPALIVE_INTERVAL_MS, 25000);
  assert.equal(defaultsEnv.content.SUBSTANTIAL_FALLBACK_MIN_CHARS, 1200);
  assert.equal(defaultsEnv.content.getEffectiveTurnHardCapMs(600000), 1200000);

  // Strict baseMaxTotalMs ceiling preserved when turnMaxTotalMs is set without turnHardCapMs
  const strictEnv = createMockContentEnv({ turnMaxTotalMs: 95 });
  assert.equal(strictEnv.content.getEffectiveTurnHardCapMs(95), 95);

  // 2. Actively streaming turn extends past turnMaxTotalMs (90ms) up to turnHardCapMs (360ms) and settles cleanly
  const extEnv = createMockContentEnv({
    turnIdleStallMs: 300,
    turnMaxTotalMs: 90,
    turnActiveExtensionMs: 120,
    turnHardCapMs: 360,
    turnSettleMs: 30,
    streamIntervalMs: 15,
    cancelModalWaitMs: 25,
    bgResponses: { AP_STREAM_CHUNK: () => ({ ok: true }) },
  });
  const extStop = new MockElement("button", {
    attrs: { "aria-label": "Stop generating" },
    children: [new MockElement("mat-icon", { attrs: { fonticon: "stop" }, children: ["stop"] })],
  });
  const extResp = new MockElement("model-response", { children: ["Deep section 0"] });
  extEnv.body.appendChild(extStop);
  extEnv.body.appendChild(extResp);

  let step = 0;
  const extTimer = setInterval(() => {
    step += 1;
    if (step <= 6) {
      extResp.textContent = `${extResp.textContent} · Deep section ${step}`;
    } else {
      clearInterval(extTimer);
      extStop.remove();
    }
  }, 25);

  const extOut = await extEnv.content.streamTurnUntilSettled("wc_activity_extend", new Set(), null);
  clearInterval(extTimer);
  assert.equal(extOut.timedOut, false, "actively streaming turn should extend past turnMaxTotalMs and settle cleanly");
  assert.equal(extOut.timeoutKind, null);
  assert.ok(extOut.effectiveMaxTotalMs > 90, `expected extended deadline > 90ms, got ${extOut.effectiveMaxTotalMs}`);
  assert.ok(extOut.effectiveMaxTotalMs <= 360);
  assert.match(extOut.text, /Deep section 6/);
  assert.equal(extStop._clicked || 0, 0);

  // 3. Continuous streaming that never finishes hits turnHardCapMs and times out with timeoutKind: "max_total"
  const hardEnv = createMockContentEnv({
    turnIdleStallMs: 300,
    turnMaxTotalMs: 70,
    turnActiveExtensionMs: 60,
    turnHardCapMs: 160,
    turnSettleMs: 500,
    streamIntervalMs: 15,
    cancelModalWaitMs: 25,
    bgResponses: { AP_STREAM_CHUNK: () => ({ ok: true }) },
  });
  const hardStop = new MockElement("button", {
    attrs: { "aria-label": "Stop generating" },
    children: [new MockElement("mat-icon", { attrs: { fonticon: "stop" }, children: ["stop"] })],
  });
  const hardResp = new MockElement("model-response", { children: ["Endless stream 0"] });
  hardEnv.body.appendChild(hardStop);
  hardEnv.body.appendChild(hardResp);

  let hardStep = 0;
  const hardTimer = setInterval(() => {
    hardStep += 1;
    hardResp.textContent = `${hardResp.textContent} · chunk ${hardStep}`;
  }, 20);

  const hardOut = await hardEnv.content.streamTurnUntilSettled("wc_hard_cap", new Set(), null);
  clearInterval(hardTimer);
  assert.equal(hardOut.timedOut, true, "turn must time out once turnHardCapMs ceiling is reached");
  assert.equal(hardOut.timeoutKind, "max_total");
  assert.equal(hardOut.effectiveMaxTotalMs, 160);
  assert.equal(hardStop._clicked, 1);

  // 4. Periodic AP_STREAM_CHUNK keepalive fires during silent deep-thinking and respects abort responses
  let kaCount = 0;
  const kaEnv = createMockContentEnv({
    turnIdleStallMs: 500,
    turnMaxTotalMs: 1000,
    streamKeepaliveIntervalMs: 30,
    streamIntervalMs: 12,
    cancelModalWaitMs: 20,
    bgResponses: {
      AP_STREAM_CHUNK: (msg) => {
        if (msg.keepalive) {
          kaCount += 1;
          if (kaCount >= 2) {
            return { ok: true, abort: true, task_status: "cancelled" };
          }
        }
        return { ok: true };
      },
    },
  });
  const kaStop = new MockElement("button", {
    attrs: { "aria-label": "Stop generating" },
    children: [new MockElement("mat-icon", { attrs: { fonticon: "stop" }, children: ["stop"] })],
  });
  kaEnv.body.appendChild(kaStop);
  const kaOut = await kaEnv.content.streamTurnUntilSettled("wc_keepalive", new Set(), null);
  assert.ok(kaCount >= 2, `expected at least 2 keepalive AP_STREAM_CHUNK calls, got ${kaCount}`);
  assert.equal(kaEnv.content.runtimeState.cancelled, true);
  assert.equal(kaOut.timedOut, false);
  assert.equal(kaStop._clicked, 1);
});

test("Wave 5 (2): streamTurnUntilSettled completion-action fast settle with visible Good response / message-actions + idle composer despite stray loading indicator", async () => {
  const env = createMockContentEnv({
    turnIdleStallMs: 3000,
    turnMaxTotalMs: 5000,
    turnSettleMs: 40,
    streamIntervalMs: 15,
    bgResponses: { AP_STREAM_CHUNK: () => ({ ok: true }) },
  });

  // Verify hasResponseCompletionActions recognizes all supported visible signals and ignores hidden ones
  const hiddenActions = new MockElement("model-response", {
    children: [
      new MockElement("message-actions", {
        attrs: { "aria-hidden": "true" },
        style: { display: "none" },
        children: [
          new MockElement("button", {
            attrs: { "aria-label": "Good response" },
            style: { display: "none" },
          }),
        ],
      }),
    ],
  });
  env.body.appendChild(hiddenActions);
  assert.equal(env.content.hasResponseCompletionActions([hiddenActions]), false);
  hiddenActions.remove();

  const copyActionNode = new MockElement("model-response", {
    children: [new MockElement("button", { attrs: { "data-test-id": "copy-button-1" } })],
  });
  env.body.appendChild(copyActionNode);
  assert.equal(env.content.hasResponseCompletionActions([copyActionNode]), true);
  copyActionNode.remove();

  // Idle composer (no stop button inside composer) + stray .loading-indicator keeping isGeminiGenerating() === true
  const inputArea = new MockElement("input-area-v2", {
    children: [
      new MockElement("div", { classes: ["ql-editor"], attrs: { contenteditable: "true" } }),
    ],
  });
  const straySpinner = new MockElement("div", { classes: ["loading-indicator"] });
  const respNode = new MockElement("model-response", {
    children: [
      new MockElement("div", {
        classes: ["markdown"],
        children: ["Completed full architectural summary with verified evidence."],
      }),
      new MockElement("message-actions", {
        children: [
          new MockElement("button", { attrs: { "aria-label": "Good response" }, children: ["Good"] }),
          new MockElement("button", { attrs: { "aria-label": "Copy response" }, children: ["Copy"] }),
          new MockElement("button", { attrs: { "aria-label": "Share & export" }, children: ["Share"] }),
        ],
      }),
    ],
  });
  env.body.appendChild(inputArea);
  env.body.appendChild(straySpinner);
  env.body.appendChild(respNode);

  assert.equal(env.content.hasResponseCompletionActions([respNode]), true);

  const startedAt = Date.now();
  const out = await env.content.streamTurnUntilSettled("wc_fast_settle", new Set(), null);
  const elapsedMs = Date.now() - startedAt;

  assert.equal(out.timedOut, false, "visible completion actions + idle composer must fast-settle cleanly");
  assert.equal(out.timeoutKind, null);
  assert.ok(elapsedMs < 1000, `expected fast settle well under 1s, took ${elapsedMs}ms`);
  assert.match(out.text, /Completed full architectural summary/);
});

test("Wave 5 (3): runAcpTaskSession substantial-output completion fallback on max_total vs AP_FAIL_TASK with partialOutput for short output, idle_stall, and unexecuted tool calls", async () => {
  function runTimedOutSession({
    taskId,
    initialText,
    keepStreaming,
    turnIdleStallMs,
    turnMaxTotalMs,
  }) {
    const sessEnv = createMockContentEnv({
      turnIdleStallMs,
      turnMaxTotalMs,
      turnSettleMs: 500,
      streamIntervalMs: 15,
      cancelModalWaitMs: 20,
      skipPacing: true,
      bgResponses: {
        AP_CLAIM_TASK: () => ({
          ok: true,
          port: 18090,
          acp_bootstrap_prompt: `Execute ${taskId}`,
        }),
        AP_STREAM_CHUNK: () => ({ ok: true }),
        AP_COMPLETE_TASK: () => ({ ok: true }),
        AP_FAIL_TASK: () => ({ ok: true }),
        AP_TASK_FINISHED: () => ({ ok: true }),
      },
    });
    const composer = new MockElement("textarea", { attrs: { placeholder: "Ask Gemini" } });
    composer.value = "";
    const sendBtn = new MockElement("button", {
      attrs: { "aria-label": "Send message" },
      classes: ["send-button"],
    });
    const stopBtn = new MockElement("button", {
      attrs: { "aria-label": "Stop generating" },
      children: [new MockElement("mat-icon", { attrs: { fonticon: "stop" }, children: ["stop"] })],
    });
    let streamTimer = null;
    sendBtn._onClick = () => {
      composer.value = "";
      sessEnv.body.appendChild(stopBtn);
      const respNode = new MockElement("model-response", { children: [initialText] });
      sessEnv.body.appendChild(respNode);
      if (keepStreaming) {
        let tick = 0;
        streamTimer = setInterval(() => {
          tick += 1;
          respNode.textContent = `${respNode.textContent} [s${tick}]`;
        }, 20);
      }
    };
    sessEnv.body.appendChild(composer);
    sessEnv.body.appendChild(sendBtn);

    return sessEnv.content
      .runAcpTaskSession(taskId, "chat", "gemini_web_chat", 18090, null)
      .finally(() => {
        if (streamTimer) clearInterval(streamTimer);
      })
      .then(() => sessEnv);
  }

  // 1. Substantial 24KB grounded report hitting max_total without personas_complete_task -> calls AP_COMPLETE_TASK with full report!
  const longReport =
    "# Comprehensive Verification Report\n\n" +
    "Finding: verified concrete file evidence and test output across all modules.\n".repeat(320);
  assert.ok(longReport.length > 20000);

  const substantialEnv = await runTimedOutSession({
    taskId: "wc_substantial_max_total",
    initialText: longReport,
    keepStreaming: true,
    turnIdleStallMs: 500,
    turnMaxTotalMs: 80,
  });
  assert.equal(substantialEnv.content.runtimeState.phase, "completed");
  assert.equal(substantialEnv.content.runtimeState.timedOut, false);
  const compCall = substantialEnv.bgCalls.find((c) => c.type === "AP_COMPLETE_TASK");
  assert.ok(compCall, "substantial max_total report must auto-complete via AP_COMPLETE_TASK");
  assert.ok(
    compCall.summary.length >= 20000,
    `expected full ~24KB report preserved, got ${compCall.summary.length} chars`
  );
  assert.match(compCall.summary, /Comprehensive Verification Report/);
  assert.equal(
    substantialEnv.bgCalls.some((c) => c.type === "AP_FAIL_TASK"),
    false,
    "substantial max_total fallback must NOT call AP_FAIL_TASK"
  );

  // 2. Short partial output (< 1200 chars) on max_total -> STILL calls AP_FAIL_TASK with partialOutput
  const shortEnv = await runTimedOutSession({
    taskId: "wc_short_max_total",
    initialText: "Short partial output below substantial threshold",
    keepStreaming: true,
    turnIdleStallMs: 500,
    turnMaxTotalMs: 80,
  });
  assert.equal(shortEnv.content.runtimeState.phase, "error");
  assert.equal(shortEnv.bgCalls.some((c) => c.type === "AP_COMPLETE_TASK"), false);
  const shortFail = shortEnv.bgCalls.find((c) => c.type === "AP_FAIL_TASK");
  assert.ok(shortFail, "short max_total output must call AP_FAIL_TASK");
  assert.equal(shortFail.timedOut, true);
  assert.equal(shortFail.timeoutKind, "max_total");
  assert.match(shortFail.partialOutput, /Short partial output below substantial threshold/);

  // 3. idle_stall EVEN WITH substantial >= 1200 chars output -> STILL calls AP_FAIL_TASK with partialOutput
  const stallSubstantialText =
    "# Stalled Deep Analysis\n\n" +
    "Intermediate stalled section content before Gemini froze mid-turn.\n".repeat(30);
  assert.ok(stallSubstantialText.length >= 1800);
  const stallEnv = await runTimedOutSession({
    taskId: "wc_substantial_idle_stall",
    initialText: stallSubstantialText,
    keepStreaming: false,
    turnIdleStallMs: 65,
    turnMaxTotalMs: 3000,
  });
  assert.equal(stallEnv.content.runtimeState.phase, "error");
  assert.equal(stallEnv.bgCalls.some((c) => c.type === "AP_COMPLETE_TASK"), false);
  const stallFail = stallEnv.bgCalls.find((c) => c.type === "AP_FAIL_TASK");
  assert.ok(stallFail, "idle_stall must ALWAYS call AP_FAIL_TASK even with substantial partial output");
  assert.equal(stallFail.timedOut, true);
  assert.equal(stallFail.timeoutKind, "idle_stall");
  assert.ok(stallFail.partialOutput.length >= 1800);
  assert.match(stallFail.partialOutput, /Stalled Deep Analysis/);

  // 4. Substantial max_total output with an unexecuted non-complete <acp_call> -> STILL calls AP_FAIL_TASK with stripped partialOutput
  const unexecToolReport =
    "# Pending Tool Call Report\n\n" +
    "Collected preliminary context before requesting workspace read.\n".repeat(30) +
    '\n<acp_call>{"tool":"personas_workspace_read","arguments":{"path":"README.md"}}</acp_call>';
  const unexecEnv = await runTimedOutSession({
    taskId: "wc_unexec_tool_max_total",
    initialText: unexecToolReport,
    keepStreaming: true,
    turnIdleStallMs: 500,
    turnMaxTotalMs: 80,
  });
  assert.equal(unexecEnv.content.runtimeState.phase, "error");
  assert.equal(unexecEnv.bgCalls.some((c) => c.type === "AP_COMPLETE_TASK"), false);
  const unexecFail = unexecEnv.bgCalls.find((c) => c.type === "AP_FAIL_TASK");
  assert.ok(unexecFail, "max_total with unexecuted non-complete tool call must fail, not auto-complete");
  assert.equal(unexecFail.timeoutKind, "max_total");
  assert.ok(!unexecFail.partialOutput.includes("<acp_call>"), "partialOutput must strip <acp_call> markup");
  assert.match(unexecFail.partialOutput, /Pending Tool Call Report/);
});

test("Wave 5 (4): background.js AP_FAIL_TASK forwards trimmed/bounded partial_output to /workcell/api/fail", async () => {
  const env = createMockBackgroundEnv({
    initialTabs: [{ id: 1401, url: "https://gemini.google.com/app", active: true }],
  });
  await env.flushMicrotasks();
  env.calls.fetch.length = 0;

  // 1. Non-empty partialOutput forwarded as partial_output
  const failResp = await env.dispatchMessage(
    {
      type: "AP_FAIL_TASK",
      taskId: "wc_fail_partial_1",
      error: "Gemini turn 1 timed out (idle stall 120s) with partial/truncated output (42 chars)",
      timedOut: true,
      timeoutKind: "idle_stall",
      partialOutput: "   Partial findings captured before stall   ",
      port: 18090,
    },
    1401
  );
  assert.equal(failResp.ok, true);
  const failFetch1 = env.calls.fetch.find((c) => c.url.endsWith("/workcell/api/fail"));
  assert.ok(failFetch1, "expected /workcell/api/fail POST");
  assert.equal(failFetch1.body.task_id, "wc_fail_partial_1");
  assert.equal(failFetch1.body.timed_out, true);
  assert.equal(failFetch1.body.timeout_kind, "idle_stall");
  assert.equal(failFetch1.body.partial_output, "Partial findings captured before stall");

  // 2. Oversized partialOutput is clamped to 32000 chars
  env.calls.fetch.length = 0;
  const oversized = "A".repeat(40000);
  await env.dispatchMessage(
    {
      type: "AP_FAIL_TASK",
      taskId: "wc_fail_partial_2",
      error: "Timed out",
      timedOut: true,
      partialOutput: oversized,
      port: 18090,
    },
    1401
  );
  const failFetch2 = env.calls.fetch.find((c) => c.url.endsWith("/workcell/api/fail"));
  assert.equal(failFetch2.body.partial_output.length, 32000);

  // 3. Empty / whitespace / null partialOutput omits partial_output field cleanly
  env.calls.fetch.length = 0;
  await env.dispatchMessage(
    {
      type: "AP_FAIL_TASK",
      taskId: "wc_fail_partial_3",
      error: "Empty failure",
      partialOutput: "   \n\t  ",
      port: 18090,
    },
    1401
  );
  const failFetch3 = env.calls.fetch.find((c) => c.url.endsWith("/workcell/api/fail"));
  assert.equal(
    Object.prototype.hasOwnProperty.call(failFetch3.body, "partial_output"),
    false,
    "whitespace-only partialOutput must not attach empty partial_output"
  );
});

test("Wave 5 (5): probeGatewayPort / AP_GET_STATUS propagate extensionVersion, expectedExtensionVersion, extensionOutdated, and popup.js renders amber reload hint ONLY when outdated", async () => {
  // Part A: background.js version sync via probeGatewayPort (/workcell/api/bridge/status), sendHeartbeat, and AP_GET_STATUS
  const env = createMockBackgroundEnv({
    initialTabs: [{ id: 1501, url: "https://gemini.google.com/app", active: true }],
  });
  await env.flushMicrotasks();

  assert.equal(env.bg.EXTENSION_VERSION, "0.2.5");
  const statusUpToDate = await env.dispatchMessage({ type: "AP_GET_STATUS" });
  assert.equal(statusUpToDate.ok, true);
  assert.equal(statusUpToDate.extensionVersion, "0.2.5");
  assert.equal(statusUpToDate.expectedExtensionVersion, "0.2.5");
  assert.equal(statusUpToDate.extensionOutdated, false);

  // Gateway status reports newer expected_extension_version and extension_outdated: true
  env.setFetchHandler(async (url) => {
    if (url.includes("/workcell/api/bridge/status")) {
      return {
        ok: true,
        status: 200,
        text: async () =>
          JSON.stringify({
            ok: true,
            port: 18090,
            mcp_url: "http://127.0.0.1:18090/mcp",
            workspace_root: "/tmp/ws",
            expected_extension_version: "0.2.6",
            extension_outdated: true,
            bridge: { connected: true, extension_version: "0.2.5" },
          }),
      };
    }
    if (url.includes("/workcell/api/bridge/heartbeat")) {
      return {
        ok: true,
        status: 200,
        text: async () =>
          JSON.stringify({
            ok: true,
            workspace_root: "/tmp/ws",
            pending_tasks: [],
            cancelled_tasks: [],
          }),
      };
    }
    return { ok: true, status: 200, text: async () => JSON.stringify({ ok: true }) };
  });

  await env.bg.probeGatewayPort(18090);
  assert.equal(env.bg.state.expectedExtensionVersion, "0.2.6");
  assert.equal(env.bg.state.extensionOutdated, true);

  const statusOutdated = await env.dispatchMessage({ type: "AP_GET_STATUS" });
  assert.equal(statusOutdated.extensionVersion, "0.2.5");
  assert.equal(statusOutdated.expectedExtensionVersion, "0.2.6");
  assert.equal(statusOutdated.extensionOutdated, true);

  // Heartbeat updating expected_extension_version & extension_outdated: false syncs cleanly
  env.setFetchHandler(async (url) => {
    if (url.includes("/workcell/api/bridge/heartbeat")) {
      return {
        ok: true,
        status: 200,
        text: async () =>
          JSON.stringify({
            ok: true,
            workspace_root: "/tmp/ws",
            expected_extension_version: "0.2.5",
            extension_outdated: false,
            pending_tasks: [],
            cancelled_tasks: [],
          }),
      };
    }
    return { ok: true, status: 200, text: async () => JSON.stringify({ ok: true }) };
  });
  await env.bg.sendHeartbeat();
  assert.equal(env.bg.state.expectedExtensionVersion, "0.2.5");
  assert.equal(env.bg.state.extensionOutdated, false);

  // Part B: popup.js renders 2 lines when up-to-date and amber 3rd reload hint ONLY when extensionOutdated: true
  function runPopup(fakeStatus) {
    const elements = new Map();
    const makeEl = (id, tag = "div") => {
      const el = {
        id,
        tagName: tag.toUpperCase(),
        value: "",
        textContent: "",
        className: "",
        style: {},
        children: [],
        parentNode: { id: "body" },
        classList: {
          _set: new Set(),
          add(c) {
            this._set.add(c);
          },
          remove(c) {
            this._set.delete(c);
          },
        },
        addEventListener() {},
        appendChild(child) {
          this.children.push(child);
          return child;
        },
        insertAdjacentElement(_pos, child) {
          if (child && child.id) elements.set(child.id, child);
          return child;
        },
      };
      if (id) elements.set(id, el);
      return el;
    };
    for (const id of [
      "dot",
      "statusText",
      "portInput",
      "sessionsList",
      "savePortBtn",
      "btnTask",
      "btnChat",
      "btnAgent",
      "btnNotebook",
    ]) {
      makeEl(id);
    }
    const ctx = vm.createContext({
      document: {
        getElementById: (id) => elements.get(id) || null,
        createElement: (tag) => makeEl("", tag),
        createTextNode: (t) => ({ textContent: String(t) }),
      },
      chrome: {
        runtime: {
          lastError: null,
          sendMessage: (msg, cb) => {
            if (msg.type === "AP_GET_STATUS" && typeof cb === "function") cb(fakeStatus);
          },
        },
      },
      Date,
      Math,
      Number,
      String,
      Array,
    });
    vm.runInContext(POPUP_SRC, ctx, { filename: "popup.js" });
    return elements.get("safetyStatus");
  }

  const baseStatus = {
    ok: true,
    gatewayConnected: true,
    gatewayPort: 18090,
    configuredPort: 18090,
    connectedGateways: [{ port: 18090 }],
    detectedModel: "Gemini Carbon",
    detectedPlan: "ultra",
    activeGeminiTabs: 1,
    circuitBreakerUntilMs: 0,
    budget: {
      hourCount: 1,
      maxTasksPerHour: 15,
      dayCount: 2,
      maxTasksPerDay: 75,
      minCooldownMs: 45_000,
      minSpacingSecs: 45,
      planTier: "ultra",
      preset: "ultra",
      cooldownRemainingMs: 0,
    },
    sessions: [],
  };

  // Up-to-date: strictly 2 lines (ZERO extra lines)
  const upToDateSafety = runPopup({
    ...baseStatus,
    extensionVersion: "0.2.5",
    expectedExtensionVersion: "0.2.5",
    extensionOutdated: false,
  });
  assert.equal(upToDateSafety.children.length, 2, "up-to-date popup must render exactly 2 safety lines");

  // Outdated: 3rd amber line with reload hint
  const outdatedSafety = runPopup({
    ...baseStatus,
    extensionVersion: "0.2.4",
    expectedExtensionVersion: "0.2.5",
    extensionOutdated: true,
  });
  assert.equal(outdatedSafety.children.length, 3, "outdated popup must render 3rd amber reload hint line");
  assert.equal(outdatedSafety.children[2].style.color, "#fbbf24");
  assert.equal(
    outdatedSafety.children[2].textContent,
    "Extension v0.2.4 outdated (expected v0.2.5) — reload in chrome://extensions"
  );
});

// ═══════════════════════════════════════════════════════════
// Wave 6: ReferenceError Hoist, Handoff/Budget Stand-Down,
// Stream Plan/Model Forwarding, Zombie-Session Race & Same-Second Breaker Clear
// ═══════════════════════════════════════════════════════════

test("Wave 6 (1): runAcpTaskSession non-timeout error AND empty-partialOutput timeout cleanly call AP_FAIL_TASK without ReferenceError", async () => {
  // 1. Non-timeout error before turn loop (AP_CLAIM_TASK returns ok: false) — previously threw ReferenceError: finalTurnText is not defined!
  const claimErrEnv = createMockContentEnv({
    skipPacing: true,
    bgResponses: {
      AP_CLAIM_TASK: () => ({
        ok: false,
        error: "gateway claim rejected: missing lease token",
      }),
      AP_FAIL_TASK: () => ({ ok: true }),
      AP_TASK_FINISHED: () => ({ ok: true }),
    },
  });

  await claimErrEnv.content.runAcpTaskSession(
    "wc_w6_claim_err",
    "chat",
    "gemini_web_chat",
    18090,
    null
  );
  assert.equal(claimErrEnv.content.runtimeState.phase, "error");
  assert.equal(claimErrEnv.content.runtimeState.runningTask, false);
  const claimFailCall = claimErrEnv.bgCalls.find((c) => c.type === "AP_FAIL_TASK");
  assert.ok(claimFailCall, "non-timeout error must cleanly call AP_FAIL_TASK without throwing ReferenceError");
  assert.equal(claimFailCall.taskId, "wc_w6_claim_err");
  assert.match(claimFailCall.error, /missing lease token/);
  assert.equal(claimFailCall.timedOut, false);
  assert.equal(claimFailCall.partialOutput, null);

  // 2. Empty-partialOutput timeout (streamTurnUntilSettled times out with zero response nodes -> err.partialOutput === "")
  const emptyTimeoutEnv = createMockContentEnv({
    turnIdleStallMs: 55,
    turnMaxTotalMs: 500,
    streamIntervalMs: 15,
    cancelModalWaitMs: 20,
    skipPacing: true,
    bgResponses: {
      AP_CLAIM_TASK: () => ({
        ok: true,
        port: 18090,
        acp_bootstrap_prompt: "Execute wc_w6_empty_timeout",
      }),
      AP_STREAM_CHUNK: () => ({ ok: true }),
      AP_FAIL_TASK: () => ({ ok: true }),
      AP_COMPLETE_TASK: () => ({ ok: true }),
      AP_TASK_FINISHED: () => ({ ok: true }),
    },
  });
  const composer = new MockElement("textarea", { attrs: { placeholder: "Ask Gemini" } });
  composer.value = "";
  const sendBtn = new MockElement("button", {
    attrs: { "aria-label": "Send message" },
    classes: ["send-button"],
  });
  const stopBtn = new MockElement("button", {
    attrs: { "aria-label": "Stop generating" },
    children: [new MockElement("mat-icon", { attrs: { fonticon: "stop" }, children: ["stop"] })],
  });
  sendBtn._onClick = () => {
    composer.value = "";
    // Generating indicator appears, but NO model-response node is ever rendered -> empty partialOutput
    emptyTimeoutEnv.body.appendChild(stopBtn);
  };
  emptyTimeoutEnv.body.appendChild(composer);
  emptyTimeoutEnv.body.appendChild(sendBtn);

  await emptyTimeoutEnv.content.runAcpTaskSession(
    "wc_w6_empty_timeout",
    "chat",
    "gemini_web_chat",
    18090,
    null
  );
  assert.equal(emptyTimeoutEnv.content.runtimeState.phase, "error");
  assert.equal(emptyTimeoutEnv.content.runtimeState.timedOut, true);
  assert.equal(emptyTimeoutEnv.content.runtimeState.runningTask, false);
  assert.equal(
    emptyTimeoutEnv.bgCalls.some((c) => c.type === "AP_COMPLETE_TASK"),
    false
  );
  const emptyFailCall = emptyTimeoutEnv.bgCalls.find((c) => c.type === "AP_FAIL_TASK");
  assert.ok(emptyFailCall, "empty-partialOutput timeout must cleanly call AP_FAIL_TASK without ReferenceError");
  assert.equal(emptyFailCall.taskId, "wc_w6_empty_timeout");
  assert.equal(emptyFailCall.timedOut, true);
  assert.equal(emptyFailCall.timeoutKind, "idle_stall");
  assert.equal(emptyFailCall.partialOutput, null);
  assert.match(emptyFailCall.error, /no response output/i);
});

test("Wave 6 (2): Notebook handoff (handedOff: true) and budget_blocked/circuit_breaker_open claims stand down without calling recordBrowserTaskFinished or burning budget/cooldown", async () => {
  // Part A: content_gemini.js Notebook handoff sets handedOff: true on AP_TASK_FINISHED
  const handoffContentEnv = createMockContentEnv({
    skipPacing: true,
    bgResponses: {
      AP_CLAIM_TASK: () => ({
        ok: true,
        port: 18090,
        acp_bootstrap_prompt: "Create Notebook for wc_w6_handoff",
      }),
      AP_CHECK_HANDOFF: () => ({
        ok: true,
        handedOff: true,
        toTabId: 2002,
      }),
      AP_TASK_FINISHED: () => ({ ok: true }),
    },
  });
  const sidebar = new MockElement("bard-sidenav", {
    rect: { left: 0, top: 0, right: 240, bottom: 800, width: 240, height: 800 },
    children: [
      new MockElement("a", {
        attrs: { href: "https://notebooklm.google.com/", target: "_blank" },
        children: ["+ New notebook"],
      }),
    ],
  });
  handoffContentEnv.body.appendChild(sidebar);

  await handoffContentEnv.content.runAcpTaskSession(
    "wc_w6_handoff",
    "notebook",
    "gemini_web_notebook",
    18090,
    null
  );
  assert.equal(handoffContentEnv.content.runtimeState.phase, "handed_off");
  assert.equal(handoffContentEnv.bgCalls.some((c) => c.type === "AP_FAIL_TASK"), false);
  const handoffFin = handoffContentEnv.bgCalls.find((c) => c.type === "AP_TASK_FINISHED");
  assert.ok(handoffFin, "handed-off task must send AP_TASK_FINISHED");
  assert.equal(handoffFin.handedOff, true);
  assert.equal(handoffFin.budgetBlocked, false);
  assert.equal(handoffFin.conflict, false);

  // Part B: content_gemini.js stands down cleanly on budget_blocked: true AND circuit_breaker_open: true
  for (const [taskId, claimResp, expectedPhase] of [
    [
      "wc_w6_budget_blk",
      {
        ok: false,
        rate_limited: true,
        budget_blocked: true,
        reason: "inter_task_cooldown",
        error: "Inter-task pacing cooldown active",
      },
      "standby",
    ],
    [
      "wc_w6_cb_blk",
      {
        ok: false,
        circuit_breaker_open: true,
        reason: "circuit_breaker",
        error: "Circuit breaker active",
      },
      "paused_cooldown",
    ],
  ]) {
    const blkEnv = createMockContentEnv({
      skipPacing: true,
      bgResponses: {
        AP_CLAIM_TASK: () => claimResp,
        AP_FAIL_TASK: () => ({ ok: true }),
        AP_TASK_FINISHED: () => ({ ok: true }),
      },
    });
    await blkEnv.content.runAcpTaskSession(taskId, "task", "gemini_web_tasks", 18090, null);
    assert.equal(blkEnv.content.runtimeState.phase, expectedPhase);
    assert.equal(blkEnv.content.runtimeState.taskId, null);
    assert.equal(blkEnv.content.runtimeState.runningTask, false);
    assert.equal(
      blkEnv.bgCalls.some((c) => c.type === "AP_FAIL_TASK"),
      false,
      `${taskId} stand-down must NEVER call AP_FAIL_TASK`
    );
    const finCall = blkEnv.bgCalls.find((c) => c.type === "AP_TASK_FINISHED");
    assert.ok(finCall, `${taskId} must send AP_TASK_FINISHED`);
    assert.equal(finCall.budgetBlocked, true);
    assert.equal(finCall.handedOff, false);
  }

  // Part C: background.js AP_TASK_FINISHED honors handedOff & budgetBlocked — zero budget/cooldown burned
  const bgEnv = createMockBackgroundEnv({
    initialTabs: [
      { id: 1601, url: "https://gemini.google.com/app", active: true },
      { id: 1602, url: "https://notebooklm.google.com/notebook/abc", active: false },
    ],
  });
  await bgEnv.flushMicrotasks();
  assert.equal(bgEnv.bg.state.browserBudget.dispatchedTasks.length, 0);
  assert.equal(bgEnv.bg.state.browserBudget.nextAllowedAtMs, 0);

  // Handed-off parent tab finishes while child tab 1602 owns wc_w6_handoff
  bgEnv.bg.state.claimedTaskTabs.set("wc_w6_handoff", 1602);
  bgEnv.bg.state.sessionsByTab.set(1601, {
    taskId: "wc_w6_handoff",
    mode: "notebook",
    phase: "launching",
    port: 18090,
  });
  const bgHandoffRes = await bgEnv.dispatchMessage(
    {
      type: "AP_TASK_FINISHED",
      taskId: "wc_w6_handoff",
      phase: "handed_off",
      handedOff: true,
      budgetBlocked: false,
      conflict: false,
      port: 18090,
    },
    1601
  );
  assert.equal(bgHandoffRes.ok, true);
  assert.equal(bgEnv.bg.state.sessionsByTab.has(1601), false);
  assert.equal(bgEnv.bg.state.claimedTaskTabs.get("wc_w6_handoff"), 1602, "child tab claim must remain intact");
  assert.equal(bgEnv.bg.state.browserBudget.dispatchedTasks.length, 0, "handedOff must not burn budget slot");
  assert.equal(bgEnv.bg.state.browserBudget.nextAllowedAtMs, 0, "handedOff must not trigger inter-task cooldown");

  // Budget-blocked tab stands down cleanly without burning budget or resetting cooldown
  const bgBudgetRes = await bgEnv.dispatchMessage(
    {
      type: "AP_TASK_FINISHED",
      taskId: "wc_w6_budget_blk",
      phase: "standby",
      handedOff: false,
      budgetBlocked: true,
      conflict: false,
      port: 18090,
    },
    1601
  );
  assert.equal(bgBudgetRes.ok, true);
  assert.equal(bgEnv.bg.state.browserBudget.dispatchedTasks.length, 0, "budgetBlocked must not burn budget slot");
  assert.equal(bgEnv.bg.state.browserBudget.nextAllowedAtMs, 0, "budgetBlocked must not trigger inter-task cooldown");
});

test("Wave 6 (3): AP_STREAM_CHUNK forwards detected_plan & detected_model to /workcell/api/stream and persists mid-stream metadata via persistTabMeta()", async () => {
  const sessionStore = new Map();
  const env = createMockBackgroundEnv({
    initialTabs: [{ id: 1701, url: "https://gemini.google.com/app", active: true }],
    sessionStore,
  });
  await env.flushMicrotasks();
  env.calls.fetch.length = 0;

  // Mid-stream discovery of model & plan on AP_STREAM_CHUNK
  await env.dispatchMessage(
    {
      type: "AP_STREAM_CHUNK",
      taskId: "wc_w6_stream_meta",
      delta: "Streaming finding...",
      modelId: "gemini-carbon",
      modelName: "Gemini Carbon",
      detectedPlan: "ultra",
      detected_plan: "ultra",
      port: 18090,
    },
    1701
  );

  const streamFetch1 = env.calls.fetch.find((c) => c.url.endsWith("/workcell/api/stream"));
  assert.ok(streamFetch1, "expected /workcell/api/stream POST");
  assert.equal(streamFetch1.body.detected_model, "Gemini Carbon");
  assert.equal(streamFetch1.body.detected_plan, "ultra");
  assert.equal(streamFetch1.body.model_name, "Gemini Carbon");

  // Verify persistTabMeta() saved updated model & plan into chrome.storage.session
  const persistedMeta = sessionStore.get(env.bg.TAB_META_STORAGE_KEY);
  assert.ok(persistedMeta, "mid-stream metadata update must persist via persistTabMeta()");
  assert.equal(persistedMeta.detectedModel, "Gemini Carbon");
  assert.equal(persistedMeta.detectedPlan, "ultra");

  // Subsequent chunk with null plan and generic model still forwards persisted detected_model & detected_plan
  env.calls.fetch.length = 0;
  await env.dispatchMessage(
    {
      type: "AP_STREAM_CHUNK",
      taskId: "wc_w6_stream_meta",
      delta: " more text",
      modelName: "Gemini",
      detectedPlan: null,
      port: 18090,
    },
    1701
  );
  const streamFetch2 = env.calls.fetch.find((c) => c.url.endsWith("/workcell/api/stream"));
  assert.ok(streamFetch2);
  assert.equal(streamFetch2.body.detected_model, "Gemini Carbon");
  assert.equal(streamFetch2.body.detected_plan, "ultra");
  assert.equal(streamFetch2.body.model_name, "Gemini Carbon");
});

test("Wave 6 (4): maybeOpenTabForQueuedTask avoids post-await zombie session on immediate abort AND sendHeartbeat honors same-second circuit breaker clear", async () => {
  // 1. Post-await zombie-session race: AP_RUN_TASK starts task, which immediately finishes/aborts BEFORE registerDedicatedAcpTabId/setTabIntent resolve
  const env = createMockBackgroundEnv({
    initialTabs: [{ id: 1801, url: "https://gemini.google.com/app", active: false, lastAccessed: 1000 }],
  });
  await env.flushMicrotasks();

  env.setSendMessageMock(async (tabId, msg) => {
    if (msg.type === "AP_RUN_TASK") {
      // Simulate content script immediately standing down with AP_TASK_FINISHED before maybeOpenTabForQueuedTask resumes post-await
      await env.dispatchMessage(
        {
          type: "AP_TASK_FINISHED",
          taskId: msg.taskId,
          phase: "standby",
          budgetBlocked: true,
          port: 18090,
        },
        tabId
      );
      return { ok: true, started: true };
    }
    return { ok: true };
  });

  const nowSec = Math.floor(Date.now() / 1000);
  await env.bg.maybeOpenTabForQueuedTask(
    {
      task_id: "wc_w6_zombie",
      status: "queued",
      surface: "gemini_web_tasks",
      created: nowSec - 10,
    },
    18090,
    nowSec
  );

  assert.equal(
    env.bg.state.sessionsByTab.has(1801),
    false,
    "aborted dispatch must NOT leave zombie phase:'starting' session in sessionsByTab"
  );
  assert.equal(env.bg.state.claimedTaskTabs.has("wc_w6_zombie"), false);
  assert.equal(env.bg.state.pendingDispatches.has("wc_w6_zombie"), false);
  assert.equal(env.bg.state.browserBudget.dispatchedTasks.length, 0);

  // 2. Same-second circuit breaker clear: triggeredAtMs has sub-second ms offset while Rust cleared_at_unix is floor(triggeredAtMs / 1000)
  const sameSecBase = Math.floor(Date.now() / 1000) * 1000;
  const triggeredAtMs = sameSecBase + 750; // 750ms into the second
  await env.bg.setCircuitBreaker(triggeredAtMs + 21600 * 1000, "Same-second test", {
    severity: "standard",
    triggeredAtMs,
  });
  assert.equal(env.bg.isCircuitBreakerActive(), true);

  const sameSecClearedUnix = Math.floor(triggeredAtMs / 1000);
  env.setFetchHandler(async (url) => {
    if (url.includes("/workcell/api/bridge/heartbeat")) {
      return {
        ok: true,
        status: 200,
        text: async () =>
          JSON.stringify({
            ok: true,
            workspace_root: "/tmp/ws",
            circuit_breaker_until_unix: 0,
            circuit_breaker_cleared_at_unix: sameSecClearedUnix,
            pending_tasks: [],
            cancelled_tasks: [],
          }),
      };
    }
    return { ok: true, status: 200, text: async () => JSON.stringify({ ok: true }) };
  });
  await env.bg.sendHeartbeat();
  assert.equal(
    env.bg.isCircuitBreakerActive(),
    false,
    "clearing circuit breaker within the same wall-clock second must clear local breaker"
  );
});

// ═══════════════════════════════════════════════════════════
// Area 19 Hardening Tests (P0 Security/ToS + P1 MV3/Reliability)
// ═══════════════════════════════════════════════════════════

function runBootstrapCapture({
  href = "https://gemini.google.com/app",
  hash = "",
  search = "",
  sessionStorageMap = new Map(),
} = {}) {
  const sessionStorage = {
    getItem: (k) => (sessionStorageMap.has(k) ? sessionStorageMap.get(k) : null),
    setItem: (k, v) => sessionStorageMap.set(k, String(v)),
    removeItem: (k) => sessionStorageMap.delete(k),
  };
  const hooks = {};
  const win = {
    location: { href, hash, search },
    sessionStorage,
  };
  const ctx = vm.createContext({
    window: win,
    URLSearchParams,
    Date,
    Number,
    String,
    Boolean,
    JSON,
    RegExp,
    __AP_TEST_HOOKS__: hooks,
  });
  ctx.globalThis = ctx;
  vm.runInContext(BOOTSTRAP_SRC, ctx, { filename: "bootstrap_capture.js" });
  return { win, bootstrap: hooks.bootstrap, sessionStorageMap };
}

test("Area 19 P0 (1): bootstrap_capture, parseLaunchUrl & parseHashParams restrict #ap_port to 18090..=18099 (or saved port), strictly validate ap_task, and restrict AP_SET_PORT / AP_LAUNCH_SURFACE to extension-origin senders", async () => {
  // 1. bootstrap_capture.js rejects non-pool ports & malformed ap_task, accepts valid pool port & hex wc_ task
  const bBadPort = runBootstrapCapture({
    hash: "#ap_task=wc_deadbeef1234&ap_port=6379&ap_mode=task",
  });
  assert.equal(bBadPort.win.__AP_INITIAL_BOOTSTRAP__.taskId, "wc_deadbeef1234");
  assert.equal(bBadPort.win.__AP_INITIAL_BOOTSTRAP__.port, null, "arbitrary port 6379 must be dropped");

  const bBadTask = runBootstrapCapture({
    hash: "#ap_task=../../evil<script>&ap_port=18091&ap_mode=task",
  });
  assert.equal(bBadTask.win.__AP_INITIAL_BOOTSTRAP__.taskId, null, "malformed ap_task must be rejected");
  assert.equal(bBadTask.win.__AP_INITIAL_BOOTSTRAP__.port, null, "malformed ap_task rejects entire hash");

  const sharedSession = new Map();
  const bGood = runBootstrapCapture({
    hash: "#ap_task=wc_a1b2c3d4e5f6&ap_port=18095&ap_mode=agent",
    sessionStorageMap: sharedSession,
  });
  assert.equal(bGood.win.__AP_INITIAL_BOOTSTRAP__.taskId, "wc_a1b2c3d4e5f6");
  assert.equal(bGood.win.__AP_INITIAL_BOOTSTRAP__.port, 18095);
  assert.equal(bGood.win.__AP_INITIAL_BOOTSTRAP__.mode, "agent");

  // 2. Redirect restore respects __ap_completed_task and rejects missing/NaN/expired __ap_launch_ts
  sharedSession.set("__ap_completed_task", "wc_a1b2c3d4e5f6");
  const bCompleted = runBootstrapCapture({ hash: "", sessionStorageMap: sharedSession });
  assert.equal(bCompleted.win.__AP_INITIAL_BOOTSTRAP__.taskId, null, "completed task must never resurrect");

  const nanSession = new Map([
    ["__ap_launch_hash", "#ap_task=wc_112233445566&ap_port=18092&ap_mode=task"],
    ["__ap_launch_ts", "not-a-number"],
  ]);
  const bNan = runBootstrapCapture({ hash: "", sessionStorageMap: nanSession });
  assert.equal(bNan.win.__AP_INITIAL_BOOTSTRAP__.taskId, null, "NaN __ap_launch_ts must not restore");

  const expiredSession = new Map([
    ["__ap_launch_hash", "#ap_task=wc_112233445566&ap_port=18092&ap_mode=task"],
    ["__ap_launch_ts", String(Date.now() - 600_000)],
  ]);
  const bExpired = runBootstrapCapture({ hash: "", sessionStorageMap: expiredSession });
  assert.equal(bExpired.win.__AP_INITIAL_BOOTSTRAP__.taskId, null, "expired __ap_launch_ts must not restore");

  // 3. background.js parseLaunchUrl enforces 18090..=18099 or saved state.gatewayPort & hex wc_ task
  const env = createMockBackgroundEnv({
    initialTabs: [{ id: 2001, url: "https://gemini.google.com/app", active: true }],
  });
  await env.flushMicrotasks();
  const pRogue = env.bg.parseLaunchUrl("https://gemini.google.com/app#ap_task=wc_abcdef123456&ap_port=9222");
  assert.equal(pRogue.taskId, "wc_abcdef123456");
  assert.equal(pRogue.port, null, "rogue URL port 9222 must be dropped");
  assert.equal(
    env.bg.parseLaunchUrl("https://gemini.google.com/app#ap_task=not_a_task&ap_port=18090"),
    null,
    "non-hex ap_task must reject launch URL"
  );

  // 4. AP_SET_PORT & AP_LAUNCH_SURFACE reject content-script tab senders and foreign origins
  const tabSetPort = await env.dispatchMessage({ type: "AP_SET_PORT", port: 9222 }, 2001);
  assert.equal(tabSetPort.ok, false);
  assert.match(tabSetPort.error, /unauthorized sender/i);
  assert.equal(env.bg.state.gatewayPort, 18090, "tab sender must not modify gatewayPort");

  const foreignLaunch = await env.dispatchMessage(
    { type: "AP_LAUNCH_SURFACE", mode: "task" },
    null,
    "",
    { id: "evil-ext-id", url: "https://evil.example/page" }
  );
  assert.equal(foreignLaunch.ok, false);
  assert.match(foreignLaunch.error, /unauthorized sender/i);

  // Extension-origin popup sender succeeds & saved custom port becomes allowed in parseLaunchUrl
  const extSetPort = await env.dispatchMessage({ type: "AP_SET_PORT", port: 19001 });
  assert.equal(extSetPort.configuredPort, 19001);
  const pSaved = env.bg.parseLaunchUrl("https://gemini.google.com/app#ap_task=wc_abcdef123456&ap_port=19001");
  assert.equal(pSaved.port, 19001, "user-saved gatewayPort is allowed in parseLaunchUrl");

  // Content-script message cannot inject rogue port into state.tabPorts or state.taskPorts
  await env.dispatchMessage(
    { type: "AP_REGISTER_TAB", taskId: "wc_abcdef123456", port: 6379, mode: "task" },
    2001
  );
  assert.notEqual(env.bg.state.tabPorts.get(2001), 6379);
  assert.notEqual(env.bg.state.taskPorts.get("wc_abcdef123456"), 6379);

  // 5. content_gemini.js parseHashParams enforces pool port & hex task ID
  const cEnv = createMockContentEnv();
  const hBad = cEnv.content.parseHashParams("#ap_task=wc_abcdef123456&ap_port=8080", "");
  assert.equal(hBad.taskId, "wc_abcdef123456");
  assert.equal(hBad.port, null);
  const hBadTask = cEnv.content.parseHashParams("#ap_task=bad;id&ap_port=18090", "");
  assert.equal(hBadTask.taskId, null);
  assert.equal(hBadTask.port, null);
});

test("Area 19 P0 (2): global max_concurrent=1 enforced across AP_CLAIM_TASK (distinct tasks) and concurrent AP_REGISTER_TAB calls", async () => {
  const env = createMockBackgroundEnv({
    initialTabs: [
      { id: 2101, url: "https://gemini.google.com/app", active: true },
      { id: 2102, url: "https://gemini.google.com/app", active: false },
    ],
  });
  await env.flushMicrotasks();
  env.calls.fetch.length = 0;

  // Tab 2101 claims task A
  const claimA = await env.dispatchMessage(
    { type: "AP_CLAIM_TASK", taskId: "wc_aaaaaaaa1111", mode: "task", port: 18090 },
    2101
  );
  assert.equal(claimA.ok, true);

  // Tab 2102 attempting to claim distinct task B while task A is live MUST be rejected locally without hitting gateway
  env.calls.fetch.length = 0;
  const claimB = await env.dispatchMessage(
    { type: "AP_CLAIM_TASK", taskId: "wc_bbbbbbbb2222", mode: "task", port: 18090 },
    2102
  );
  assert.equal(claimB.ok, false);
  assert.equal(claimB.concurrency_blocked, true);
  assert.equal(claimB.activeTaskId, "wc_aaaaaaaa1111");
  assert.equal(
    env.calls.fetch.filter((c) => c.url.endsWith("/workcell/api/claim")).length,
    0,
    "blocked second distinct task must never hit /workcell/api/claim"
  );

  // Complete task A and clear cooldown, then verify concurrent AP_REGISTER_TAB calls only assign ONE tab
  await env.dispatchMessage(
    { type: "AP_COMPLETE_TASK", taskId: "wc_aaaaaaaa1111", summary: "done", port: 18090 },
    2101
  );
  env.bg.state.browserBudget.nextAllowedAtMs = 0;

  const nowSec = Math.floor(Date.now() / 1000);
  env.setFetchHandler(async (url) => {
    if (url.includes("/workcell/api/bridge/heartbeat")) {
      return {
        ok: true,
        status: 200,
        text: async () =>
          JSON.stringify({
            ok: true,
            workspace_root: "/tmp/ws",
            server_time_unix: nowSec,
            pending_tasks: [
              {
                task_id: "wc_cccccccc3333",
                status: "queued",
                surface: "gemini_web_tasks",
                created: nowSec - 10,
              },
              {
                task_id: "wc_dddddddd4444",
                status: "queued",
                surface: "gemini_web_tasks",
                created: nowSec - 10,
              },
            ],
            cancelled_tasks: [],
          }),
      };
    }
    return { ok: true, status: 200, text: async () => JSON.stringify({ ok: true }) };
  });

  const [reg1, reg2] = await Promise.all([
    env.dispatchMessage({ type: "AP_REGISTER_TAB", url: "https://gemini.google.com/app", port: 18090 }, 2101),
    env.dispatchMessage({ type: "AP_REGISTER_TAB", url: "https://gemini.google.com/app", port: 18090 }, 2102),
  ]);
  const assignedCount = [reg1, reg2].filter((r) => r && r.assignedIntent && r.assignedIntent.taskId).length;
  assert.equal(assignedCount <= 1, true, "concurrent AP_REGISTER_TAB must never exceed max_concurrent=1");
  assert.equal(env.bg.activeRunningSessionCount(), 1);
});

test("Area 19 P0 (3): background.js immediately adopts server-escalated 6h->12h->24h circuit breaker cooldowns and escalates locally offline until manual reset", async () => {
  const localStore = new Map();
  const env = createMockBackgroundEnv({
    initialTabs: [{ id: 2201, url: "https://gemini.google.com/app", active: true }],
    localStore,
  });
  await env.flushMicrotasks();

  // 1. Gateway returns escalated 12h (43200s) circuit_breaker_until_unix on first cooldown POST
  const nowSec = Math.floor(Date.now() / 1000);
  const escalated12hUnix = nowSec + 43200;
  env.setFetchHandler(async (url) => {
    if (url.includes("/workcell/api/bridge/cooldown")) {
      return {
        ok: true,
        status: 200,
        text: async () =>
          JSON.stringify({
            ok: true,
            circuit_breaker_until_unix: escalated12hUnix,
            circuit_breaker_reason: "Escalated 12h breaker from FabricRegistry",
          }),
      };
    }
    return { ok: true, status: 200, text: async () => JSON.stringify({ ok: true }) };
  });

  const res1 = await env.bg.triggerUnusualTrafficCircuitBreaker({
    tabId: 2201,
    taskId: "wc_cb11111111",
    port: 18090,
    reason: "Unusual traffic strike",
  });
  assert.equal(res1.ok, true);
  assert.ok(
    env.bg.state.circuitBreakerUntilMs >= escalated12hUnix * 1000,
    "must immediately adopt server-returned 12h escalated breaker locally"
  );
  assert.equal(res1.circuitBreakerStrikes >= 2, true);

  // 2. Gateway goes offline: next trigger escalates locally to 24h (86400s)
  env.setFetchHandler(async () => {
    throw new Error("ECONNREFUSED");
  });
  const beforeOffline = Date.now();
  const res2 = await env.bg.triggerUnusualTrafficCircuitBreaker({
    tabId: 2201,
    taskId: "wc_cb22222222",
    port: 18090,
    reason: "Offline repeat strike",
  });
  assert.equal(res2.cooldownSecs >= 86400, true, "repeat strike must escalate locally to 24h (86400s)");
  assert.ok(env.bg.state.circuitBreakerUntilMs >= beforeOffline + 86400 * 1000 - 1000);
  assert.equal(localStore.get(env.bg.CIRCUIT_BREAKER_LOCAL_STORAGE_KEY).strikes, 3);

  // 3. Explicit manual clear resets strikes back to 0
  const clearUnix = Math.ceil(Date.now() / 1000) + 1;
  env.setFetchHandler(async (url) => {
    if (url.includes("/workcell/api/bridge/heartbeat")) {
      return {
        ok: true,
        status: 200,
        text: async () =>
          JSON.stringify({
            ok: true,
            workspace_root: "/tmp/ws",
            circuit_breaker_until_unix: 0,
            circuit_breaker_cleared_at_unix: clearUnix,
            pending_tasks: [],
            cancelled_tasks: [],
          }),
      };
    }
    return { ok: true, status: 200, text: async () => JSON.stringify({ ok: true }) };
  });
  await env.bg.sendHeartbeat();
  assert.equal(env.bg.isCircuitBreakerActive(), false);
  assert.equal(env.bg.state.circuitBreakerStrikes, 0, "manual breaker clear must reset escalation strikes");
});

test("Area 19 P1 (1): MV3 SW restart preserves sessionsByTab, protects active tab from findReusableGeminiTab, guards alarm recreation, and evicts stale Maps", async () => {
  const sessionStore = new Map();
  const tabs = [{ id: 2301, url: "https://gemini.google.com/app", active: false, lastAccessed: 5000 }];
  const env1 = createMockBackgroundEnv({ initialTabs: tabs, sessionStore });
  await env1.flushMicrotasks();

  // ensureHeartbeatAlarm does NOT recreate existing alarm
  const initialCreates = env1.calls.alarmsCreate.length;
  env1.bg.ensureHeartbeatAlarm();
  await env1.flushMicrotasks();
  assert.equal(env1.calls.alarmsCreate.length, initialCreates, "existing alarm must not be reset on SW wake");

  // Claim a task and stream on tab 2301 -> sessionsByTab persisted to chrome.storage.session
  await env1.dispatchMessage(
    { type: "AP_CLAIM_TASK", taskId: "wc_sw_persist1", mode: "task", port: 18090 },
    2301
  );
  await env1.dispatchMessage(
    { type: "AP_STREAM_CHUNK", taskId: "wc_sw_persist1", delta: "deep thinking...", phase: "thinking", port: 18090 },
    2301
  );
  assert.ok(sessionStore.get(env1.bg.SESSIONS_BY_TAB_STORAGE_KEY)["2301"], "sessionsByTab must persist in session storage");

  // Simulate MV3 SW restart with fresh VM sharing only sessionStore
  const env2 = createMockBackgroundEnv({ initialTabs: tabs, sessionStore });
  await env2.flushMicrotasks();
  assert.equal(env2.bg.activeRunningSessionCount(), 1, "restarted SW must restore active session count");
  assert.equal(env2.bg.isTabActivelyRunning(2301), true, "restarted SW must treat active tab as running");
  const reusable = await env2.bg.findReusableGeminiTab();
  assert.equal(reusable, null, "findReusableGeminiTab must NEVER overwrite an actively running tab after SW restart");

  // Periodic eviction clears expired handedOffTasks, cancelledTasks, and stale taskPorts
  const staleTs = Date.now() - 2 * 60 * 60 * 1000;
  env2.bg.state.handedOffTasks.set("wc_old_ho1234", { fromTabId: 1, toTabId: 2, ts: staleTs });
  env2.bg.state.cancelledTasks.set("wc_old_cn1234", staleTs);
  env2.bg.state.taskPorts.set("wc_old_cn1234", 18090);
  env2.bg.pruneStaleTrackingMaps(Date.now());
  assert.equal(env2.bg.state.handedOffTasks.has("wc_old_ho1234"), false);
  assert.equal(env2.bg.state.cancelledTasks.has("wc_old_cn1234"), false);

  // Terminal AP_COMPLETE_TASK immediately evicts handedOffTasks & taskPorts for that task
  env2.bg.state.handedOffTasks.set("wc_sw_persist1", { fromTabId: 2300, toTabId: 2301, ts: Date.now() });
  await env2.dispatchMessage(
    { type: "AP_COMPLETE_TASK", taskId: "wc_sw_persist1", summary: "done", port: 18090 },
    2301
  );
  assert.equal(env2.bg.state.handedOffTasks.has("wc_sw_persist1"), false);
  assert.equal(env2.bg.state.taskPorts.has("wc_sw_persist1"), false);
});

test("Area 19 P1 (2): Trusted Types-safe fillContentEditableComposer, no HUD on /sorry, strict ALLOWLISTED_ACP_TOOLS, computeLcpDelta reformat guard, and AP_POLL_CONSULTATION abort", async () => {
  // 1. Trusted Types-safe fillContentEditableComposer Stage 3 uses replaceChildren and NEVER sets innerHTML
  const env = createMockContentEnv();
  const comp = new MockElement("div", { classes: ["ql-editor", "ql-blank"], attrs: { contenteditable: "true" } });
  let replaceChildrenCalls = 0;
  comp.replaceChildren = (...nodes) => {
    replaceChildrenCalls += 1;
    comp.childNodes = [];
    for (const n of nodes) comp.appendChild(n);
  };
  Object.defineProperty(comp, "innerHTML", {
    set() {
      throw new TypeError("This document requires 'TrustedHTML' assignment");
    },
    get() {
      return "";
    },
  });
  await env.content.fillContentEditableComposer(comp, "Line 1\n\nLine 3");
  assert.equal(replaceChildrenCalls, 1, "Stage 3 fallback must use replaceChildren instead of innerHTML");
  assert.equal(comp.childNodes.length, 3);
  assert.equal(comp.classList.contains("ql-blank"), false);

  // 2. Never inject Studio HUD on /sorry, sign-in, or challenge pages
  const sorryEnv = createMockContentEnv({
    href: "https://www.google.com/sorry/index?continue=https://gemini.google.com/app",
  });
  sorryEnv.content.ensureHud();
  assert.equal(sorryEnv.body.querySelector("#ap-gemini-acp-hud"), null, "HUD must not mount on /sorry");
  await sorryEnv.content.handleUnusualTrafficAbort("wc_sorry_hud", {
    severity: "standard",
    cooldownSecs: 21600,
    reason: "sorry page",
  });
  assert.equal(
    sorryEnv.body.querySelector("#ap-gemini-acp-hud"),
    null,
    "handleUnusualTrafficAbort must not inject HUD on /sorry"
  );

  // 3. Strict ALLOWLISTED_ACP_TOOLS enforcement across explicit <acp_call>, fenced, and executeAcpCallAndFormat
  const badTag = '<acp_call>{"tool": "evil_shell_exec", "arguments": {"cmd": "id"}}</acp_call>';
  const badFence = '```acp_call\n{"tool": "arbitrary_tool", "arguments": {}}\n```';
  const goodTag = '<acp_call>{"tool": "personas_workspace_list", "arguments": {}}</acp_call>';
  const parsed = env.content.parseAcpCalls(`${badTag}\n${badFence}\n${goodTag}`);
  assert.equal(parsed.length, 1, "only allowlisted tools may be parsed");
  assert.equal(parsed[0].tool, "personas_workspace_list");

  const rejectedExec = await env.content.executeAcpCallAndFormat("wc_12345678", {
    tool: 'evil"><injected>',
    arguments: {},
  });
  assert.equal(rejectedExec.completedTask, false);
  assert.match(rejectedExec.resultBlock, /not allowlisted/i);
  assert.equal(rejectedExec.resultBlock.includes('tool="evil&quot;&gt;&lt;injected&gt;"'), true);

  // stripAcpCallMarkup removes HTML-escaped, fenced json, and standalone allowlisted calls
  const rawMixed =
    'Summary prose.\n&lt;acp_call&gt;{"tool":"personas_workspace_read","arguments":{"path":"a.rs"}}&lt;/acp_call&gt;\n' +
    '```json\n{"tool":"personas_complete_task","arguments":{"task_id":"wc_12345678","summary":"done"}}\n```';
  assert.equal(env.content.stripAcpCallMarkup(rawMixed), "Summary prose.");

  // 4. computeLcpDelta / computeLcpDeltaWithBaseline guards against transient shrink and mid-stream reformat
  const longPrev = "A".repeat(80) + " tail anchor marker 1234567890 end-of-prev";
  // Transient shrink (cursor stripped) -> empty delta, keeps longer baseline
  const shrinkRes = env.content.computeLcpDeltaWithBaseline(longPrev, longPrev.slice(0, -3));
  assert.equal(shrinkRes.delta, "");
  assert.equal(shrinkRes.baseline, longPrev);
  // Mid-stream reformat near top (markdown/table rewrite) -> recovers via tail anchor, emits ONLY new suffix
  const reformatted = "REFORMATTED_HEADER " + longPrev.slice(25) + " NEW_SUFFIX";
  const reformatRes = env.content.computeLcpDeltaWithBaseline(longPrev, reformatted);
  assert.equal(reformatRes.delta, " NEW_SUFFIX", "mid-stream reformat must NOT duplicate previously streamed prefix");
  assert.equal(reformatRes.baseline, reformatted);

  // 5. AP_POLL_CONSULTATION abort propagation in background.js & content_gemini.js
  const bgEnv = createMockBackgroundEnv({
    initialTabs: [{ id: 2401, url: "https://gemini.google.com/app", active: true }],
  });
  await bgEnv.flushMicrotasks();
  bgEnv.setFetchHandler(async (url) => {
    if (url.includes("/workcell/api/poll")) {
      return {
        ok: true,
        status: 200,
        text: async () => JSON.stringify({ ok: true, abort: true, cancelled: true, task_status: "cancelled" }),
      };
    }
    return { ok: true, status: 200, text: async () => JSON.stringify({ ok: true }) };
  });
  const pollAbortResp = await bgEnv.dispatchMessage(
    { type: "AP_POLL_CONSULTATION", taskId: "wc_poll_abort", consultationId: "c1", port: 18090 },
    2401
  );
  assert.equal(pollAbortResp.abort, true);
  assert.equal(bgEnv.bg.state.cancelledTasks.has("wc_poll_abort"), true);

  const cPollEnv = createMockContentEnv({
    consultPollIntervalMs: 10,
    consultPollTimeoutMs: 500,
    bgResponses: {
      AP_ACP_TOOL: () => ({ ok: true, result: { status: "pending", consultation_id: "cons_1" } }),
      AP_POLL_CONSULTATION: () => ({ ok: true, abort: true, cancelled: true, task_status: "cancelled" }),
    },
  });
  const consultRes = await cPollEnv.content.executeAcpCallAndFormat("wc_poll_abort", {
    tool: "personas_consult_persona",
    arguments: { target: "p2", question: "status?" },
  });
  assert.equal(consultRes.aborted, true, "content consultation polling must abort immediately on cancelled response");
});

test("Area 19 P1 (3): Turn-8 synthesis prompt nudge, MAX_ACP_TURNS+1 final synthesis turn, and popup.js port error handling", async () => {
  // 1. Run 8 turns of tool calls -> verify Turn 8 prompt includes synthesis nudge AND Turn 9 final synthesis runs
  const submittedPrompts = [];
  const env = createMockContentEnv({
    skipPacing: true,
    turnSettleMs: 15,
    streamIntervalMs: 10,
    turnIdleStallMs: 1000,
    turnMaxTotalMs: 3000,
    bgResponses: {
      AP_CLAIM_TASK: () => ({
        ok: true,
        port: 18090,
        acp_bootstrap_prompt: "Bootstrap prompt for wc_abcd1234ef56",
      }),
      AP_ACP_TOOL: (msg) => ({
        ok: true,
        result: { tool: msg.tool, data: `result-${submittedPrompts.length}` },
      }),
      AP_COMPLETE_TASK: () => ({ ok: true }),
      AP_STREAM_CHUNK: () => ({ ok: true }),
      AP_TASK_FINISHED: () => ({ ok: true }),
    },
  });

  const composer = new MockElement("div", {
    classes: ["ql-editor"],
    attrs: { contenteditable: "true", "aria-label": "Ask Gemini" },
  });
  composer.replaceChildren = (...nodes) => {
    composer.childNodes = [];
    for (const n of nodes) composer.appendChild(n);
  };
  const sendBtn = new MockElement("button", { attrs: { "aria-label": "Send message" } });
  let turnCounter = 0;
  sendBtn.click = () => {
    turnCounter += 1;
    const textSent = composer.innerText;
    submittedPrompts.push(textSent);
    composer.childNodes = [];
    // Simulate Gemini response node for this turn
    const reply =
      turnCounter <= 8
        ? `<acp_call>{"tool":"personas_workspace_read","arguments":{"path":"file_${turnCounter}.rs"}}</acp_call>`
        : `Final synthesized grounded answer incorporating Turn 8 tool output.\n<acp_call>{"tool":"personas_complete_task","arguments":{"task_id":"wc_abcd1234ef56","summary":"Final grounded synthesis from Turn 9","artifacts":[]}}</acp_call>`;
    env.body.appendChild(
      new MockElement("model-response", {
        children: [new MockElement("div", { classes: ["markdown"], children: [reply] })],
      })
    );
  };
  env.body.appendChild(composer);
  env.body.appendChild(sendBtn);

  await env.content.runAcpTaskSession(
    "wc_abcd1234ef56",
    "chat",
    "gemini_web_chat",
    18090,
    null
  );

  assert.equal(submittedPrompts.length, 9, "must run 8 tool turns + Turn 9 final synthesis turn");
  assert.match(
    submittedPrompts[7],
    /APPROACHING TURN LIMIT \(Turn 8\/8 next\)/,
    "Turn 8 prompt must include explicit synthesis nudge"
  );
  assert.match(
    submittedPrompts[8],
    /Final synthesis turn \(Turn 9\)/,
    "Turn 9 prompt must synthesize Turn 8 tool results"
  );
  const completeToolCall = env.bgCalls.find(
    (c) => c.type === "AP_ACP_TOOL" && c.tool === "personas_complete_task"
  );
  assert.ok(completeToolCall, "Turn 9 personas_complete_task must execute cleanly");
  assert.equal(completeToolCall.arguments.summary, "Final grounded synthesis from Turn 9");

  // 2. popup.js validates invalid ports and registers callback on AP_LAUNCH_SURFACE
  const elements = {};
  for (const id of ["dot", "statusText", "portInput", "savePortBtn", "sessionsList", "btnTask", "btnChat", "btnAgent", "btnNotebook"]) {
    elements[id] = {
      id,
      value: "99999",
      textContent: "",
      disabled: false,
      style: {},
      classList: { add() {}, remove() {} },
      listeners: {},
      addEventListener(ev, fn) { this.listeners[ev] = fn; },
      insertAdjacentElement() {},
      appendChild() {},
    };
  }
  const sentPopupMsgs = [];
  const popupCtx = vm.createContext({
    document: {
      getElementById: (id) => elements[id] || null,
      createElement: () => ({ style: {}, appendChild() {}, textContent: "" }),
      createTextNode: (t) => ({ textContent: t }),
    },
    chrome: {
      runtime: {
        lastError: null,
        sendMessage: (msg, cb) => {
          sentPopupMsgs.push({ msg, hasCb: typeof cb === "function" });
          if (typeof cb === "function") cb({ ok: true, gatewayConnected: false, gatewayPort: 18090 });
        },
      },
    },
    Date,
    Number,
    String,
    Array,
    Math,
  });
  vm.runInContext(POPUP_SRC, popupCtx, { filename: "popup.js" });
  sentPopupMsgs.length = 0;

  // Invalid port 99999 must show inline error without sending AP_SET_PORT
  elements.portInput.value = "99999";
  elements.savePortBtn.listeners.click();
  assert.match(elements.statusText.textContent, /Invalid gateway port/i);
  assert.equal(sentPopupMsgs.length, 0);

  // AP_LAUNCH_SURFACE button must pass a callback to avoid Unchecked runtime.lastError
  elements.btnChat.listeners.click();
  assert.equal(sentPopupMsgs.length, 1);
  assert.equal(sentPopupMsgs[0].msg.type, "AP_LAUNCH_SURFACE");
  assert.equal(sentPopupMsgs[0].hasCb, true);

  // 3. Verify detectGeminiModel() throttling inside streamTurnUntilSettled (does NOT scan every 250ms tick)
  const throttleEnv = createMockContentEnv({
    turnSettleMs: 120,
    streamIntervalMs: 15,
    turnIdleStallMs: 1000,
    turnMaxTotalMs: 2000,
    bgResponses: { AP_STREAM_CHUNK: () => ({ ok: true }) },
  });
  assert.equal(throttleEnv.content.MODEL_DETECT_THROTTLE_MS, 5000);
  let headerBadgeQueryCount = 0;
  const origQsa = throttleEnv.body.querySelectorAll.bind(throttleEnv.body);
  throttleEnv.body.querySelectorAll = (sel) => {
    if (String(sel).includes("bard-logo")) headerBadgeQueryCount += 1;
    return origQsa(sel);
  };
  const respNode = new MockElement("model-response", {
    children: [new MockElement("div", { classes: ["markdown"], children: ["Chunk 1"] })],
  });
  throttleEnv.body.appendChild(respNode);
  setTimeout(() => {
    respNode.childNodes[0].appendChild(" Chunk 2");
  }, 30);
  setTimeout(() => {
    respNode.childNodes[0].appendChild(" Chunk 3");
  }, 60);
  const resThrottle = await throttleEnv.content.streamTurnUntilSettled(
    "wc_throttle1234",
    new Set(),
    null
  );
  assert.equal(resThrottle.timedOut, false);
  // Without throttling, ~12+ stream ticks would call detectGeminiModel() 12+ times (>30 bard-logo scans).
  // With 5000ms throttling, detectGeminiModel() runs ONLY ONCE at turn start!
  assert.ok(
    headerBadgeQueryCount <= 6,
    `expected throttled single initial detectGeminiModel() pass, got ${headerBadgeQueryCount} bard-logo queries`
  );
});

test("Sign-in auto-recovery: routine Google sign-in pauses cleanly, auto-recovers on signedInReady, never clears genuine abuse, and treats Gemini Auto as generic", async () => {
  // 1. Generic model classification includes Gemini Auto so pro + Gemini Auto never prematurely locks out Ultra reprobes
  const autoEnv = createMockContentEnv({
    bgResponses: {
      AP_REGISTER_TAB: () => ({ ok: true, gatewayConnected: true, gatewayPort: 18090 }),
    },
  });
  assert.equal(autoEnv.content.isGenericGeminiModelName("Gemini Auto"), true);
  assert.equal(autoEnv.content.isGenericGeminiModelName("Gemini · Auto"), true);
  assert.equal(autoEnv.content.isGenericGeminiModelName("Auto"), true);
  assert.equal(autoEnv.content.isGenericGeminiModelName("Gemini Carbon"), false);
  autoEnv.content.runtimeState.detectedPlan = "pro";
  autoEnv.content.runtimeState.modelName = "Gemini Auto";
  assert.equal(
    autoEnv.content.isHighConfidencePlanAndModelLocked(),
    false,
    "pro + Gemini Auto must NOT lock out idle hydration reprobes"
  );

  // 2. isSignedInGeminiTabReady() requires a live composer without sign-in/error prompts
  assert.equal(autoEnv.content.isSignedInGeminiTabReady(), false);
  const compEl = new MockElement("div", {
    classes: ["ql-editor"],
    attrs: { contenteditable: "true" },
  });
  autoEnv.body.appendChild(compEl);
  assert.equal(autoEnv.content.isSignedInGeminiTabReady(), true);

  // 3. Initial #ap_port launch tab hitting routine ServiceLogin/challenge/pwd pauses with severity='signin' (0 strikes)
  //    and auto-recovers the instant AP_REGISTER_TAB reports signedInReady: true!
  const localStore = new Map();
  const cooldownPosts = [];
  const env = createMockBackgroundEnv({
    initialTabs: [{ id: 2001, url: "https://gemini.google.com/app#ap_port=18090" }],
    localStore,
    sessionStore: new Map(),
    fetchHandler: async (url, init) => {
      if (url.includes("/workcell/api/bridge/cooldown")) {
        cooldownPosts.push(JSON.parse(init.body));
        return { ok: true, status: 200, text: async () => JSON.stringify({ ok: true }) };
      }
      if (url.includes("/workcell/api/bridge/heartbeat")) {
        return {
          ok: true,
          status: 200,
          text: async () =>
            JSON.stringify({
              ok: true,
              workspace_root: "/tmp/ws",
              circuit_breaker_until_unix: 0,
              pending_tasks: [],
              cancelled_tasks: [],
            }),
        };
      }
      return { ok: true, status: 200, text: async () => JSON.stringify({ ok: true }) };
    },
  });
  await env.flushMicrotasks();
  assert.equal(env.bg.isGenericDetectedModel("Gemini Auto"), true);
  assert.equal(env.bg.choosePreferredModelName("Gemini Auto", "Gemini Carbon"), "Gemini Carbon");
  assert.equal(env.bg.choosePreferredModelName("Gemini Carbon", "Gemini Auto"), "Gemini Carbon");

  // Simulate #ap_port=18090 launch intent captured before Google redirects to sign-in
  await env.bg.setTabIntent(2001, { port: 18090, completed: false, ts: Date.now() });
  const signInUrl =
    "https://accounts.google.com/v3/signin/challenge/pwd?flowEntry=ServiceLogin&flowName=GlifWebSignIn&continue=https%3A%2F%2Fgemini.google.com%2Fsignin";
  for (const fn of env.listeners.onUpdated) {
    fn(2001, { url: signInUrl }, { id: 2001, url: signInUrl });
  }
  await env.flushMicrotasks();

  assert.equal(env.bg.isCircuitBreakerActive(), true);
  assert.equal(env.bg.state.circuitBreakerSeverity, "signin");
  assert.equal(env.bg.state.circuitBreakerStrikes, 0, "routine initial sign-in must not burn abuse strikes");

  // User completes sign-in -> Gemini tab loads and content script sends AP_REGISTER_TAB with signedInReady: true
  const regResp = await new Promise((resolve) => {
    for (const fn of env.listeners.onMessage) {
      fn(
        {
          type: "AP_REGISTER_TAB",
          port: 18090,
          modelName: "Gemini Carbon",
          detectedPlan: "ultra",
          signedInReady: true,
          url: "https://gemini.google.com/app",
        },
        { tab: { id: 2001, url: "https://gemini.google.com/app" } },
        resolve
      );
    }
  });
  assert.equal(regResp.ok, true);
  assert.equal(
    env.bg.isCircuitBreakerActive(),
    false,
    "verified signed-in Gemini tab must auto-recover routine sign-in pause"
  );
  assert.ok(
    cooldownPosts.some((p) => p.clear === true && p.auto_signin_recovery === true),
    "auto-recovery must notify gateway to clear routine sign-in breaker"
  );

  // 4. Genuine abuse / disabled account breaker must NEVER auto-clear even when signedInReady: true arrives
  cooldownPosts.length = 0;
  await env.bg.triggerUnusualTrafficCircuitBreaker({
    tabId: 2001,
    port: 18090,
    severity: "severe",
    reason:
      "Google account-safety / verification redirect detected (severe): https://accounts.google.com/ServiceLogin/disabled",
  });
  assert.equal(env.bg.isCircuitBreakerActive(), true);
  const recovered = await env.bg.maybeAutoRecoverSignInBreaker({
    tabId: 2001,
    tabUrl: "https://gemini.google.com/app",
    port: 18090,
    signedInReady: true,
  });
  assert.equal(recovered, false, "disabled/abuse breaker must NEVER auto-clear");
  assert.equal(env.bg.isCircuitBreakerActive(), true);
  assert.equal(
    cooldownPosts.some((p) => p.clear === true),
    false,
    "gateway must NOT receive clear=true for a genuine abuse/disabled breaker"
  );
});

// ═══════════════════════════════════════════════════════════
// Gemini Carbon Multi-Line Tool/Memory/Search Status Trace Regression (wc_a0e18072c6d66838)
// ═══════════════════════════════════════════════════════════

const GEMINI_CARBON_TRACE_WC_A0E18072 = [
  "Scanning your memory profile for active project context on field-lean",
  'I\'ve reviewed "Profile" from memory to check project context and directives.',
  "Google Search",
  "Inspecting your profile to follow deletion instructions",
  "Searching online for 2027 math and AI verification conference venues",
  "Google Search",
  "Gathering 2027 dates for Lean Together and Mathlib conference venues",
  "Scanning your field-lean workspace README details to check module structures",
].join("\n");

test("Gemini Carbon transient trace: isTransientTaskStatusText classifies multi-line/single-line progress traces without false positives on real answers", () => {
  const env = createMockContentEnv();
  const { isTransientTaskStatusText } = env.content;

  // 1. Exact live forensic trace from wc_a0e18072c6d66838 must be classified as transient
  assert.equal(
    isTransientTaskStatusText(GEMINI_CARBON_TRACE_WC_A0E18072),
    true,
    "exact Gemini Carbon multi-line memory/search status trace must be transient"
  );

  // 2. Single-line transient progress/tool/memory status headers
  for (const sample of [
    "",
    "   \n  ",
    "Google Search",
    "Thinking...",
    "Loading…",
    "Scanning your memory profile for active project context on field-lean",
    'I\'ve reviewed "Profile" from memory to check project context and directives.',
    "Inspecting your profile to follow deletion instructions",
    "Searching online for 2027 math and AI verification conference venues",
    "Gathering 2027 dates for Lean Together and Mathlib conference venues",
    "Checking workspace files for module exports",
    "Reading Cargo.toml and README.md",
    "Reviewing recent commits in field-lean",
    "Analyzing theorem dependencies across Mathlib",
    "Browsing leanprover-community.github.io",
    "Fetching conference CFP dates",
    "Researching 2027 verification workshops",
    "Checking whether Lean 4.15 has been released",
    "Google Search Searching online for 2027 math and AI verification conference venues",
    "Thought for 14 seconds",
    "Reviewed 6 sources",
  ]) {
    assert.equal(
      isTransientTaskStatusText(sample),
      true,
      `expected transient=true for status line: ${JSON.stringify(sample)}`
    );
  }

  // 3. Genuine short answers, declarative sentences, markdown deliverables, and <acp_call> MUST return false
  for (const realAnswer of [
    "Yes",
    "No",
    "42",
    "Done",
    "Done: fixed foo",
    "LGTM",
    "Fixed the bug in content_gemini.js.",
    "Google Search is a search engine operated by Google.",
    "Reading files synchronously blocks the event loop.",
    "Analyzing the stack trace reveals a race condition in worker.js.",
    "Checking: all tests pass.",
    "Checking the build passed with zero warnings.",
    "Searching the logs found 3 errors.",
    "# 2027 Verification Conference Venues\n\n- Lean Together 2027 (Jan 2027)",
    "| Venue | Dates |\n| --- | --- |\n| ITP 2027 | Aug 2027 |",
    "```lean\ntheorem foo : True := trivial\n```",
    `${GEMINI_CARBON_TRACE_WC_A0E18072}\n\nHere are the verified 2027 conference dates:`,
    '<acp_call>{"tool":"personas_complete_task","arguments":{"task_id":"wc_a0e18072c6d66838","summary":"Verified dates"}}</acp_call>',
  ]) {
    assert.equal(
      isTransientTaskStatusText(realAnswer),
      false,
      `expected transient=false for real answer: ${JSON.stringify(realAnswer)}`
    );
  }
});

test("Gemini Carbon DOM routing: extractNodeThoughtAndText routes tool/search/memory/step containers to thought while preserving real markdown & <acp_call>", () => {
  const env = createMockContentEnv();
  const { extractNodeThoughtAndText } = env.content;

  // 1. Sibling trace containers under model-response are routed to thought and excluded from text
  const respNode = new MockElement("model-response", {
    children: [
      new MockElement("div", {
        classes: ["memory-recall"],
        children: ['I\'ve reviewed "Profile" from memory to check project context and directives.'],
      }),
      new MockElement("search-entry-point", { children: ["Google Search"] }),
      new MockElement("div", {
        attrs: { "data-test-id": "search-step" },
        children: ["Searching online for 2027 math and AI verification conference venues"],
      }),
      new MockElement("div", {
        classes: ["tool-call-card"],
        children: ["Scanning your field-lean workspace README details to check module structures"],
      }),
      new MockElement("sources-carousel", {
        children: ["Lean Together 2027 Official Page"],
      }),
      new MockElement("task-progress", {
        children: [
          new MockElement("div", {
            classes: ["research-step"],
            children: ["Gathering 2027 dates for Lean Together and Mathlib conference venues"],
          }),
        ],
      }),
      new MockElement("div", {
        classes: ["markdown"],
        children: [
          new MockElement("h2", { children: ["2027 Verification Venues"] }),
          new MockElement("p", { children: ["Lean Together 2027 is scheduled for January 2027."] }),
        ],
      }),
    ],
  });
  env.body.appendChild(respNode);

  const extracted = extractNodeThoughtAndText(respNode);
  assert.match(extracted.thought, /I've reviewed "Profile" from memory/);
  assert.match(extracted.thought, /Google Search/);
  assert.match(extracted.thought, /Searching online for 2027 math/);
  assert.match(extracted.thought, /Scanning your field-lean workspace README/);
  assert.match(extracted.thought, /Lean Together 2027 Official Page/);
  assert.match(extracted.thought, /Gathering 2027 dates/);
  assert.equal(extracted.text.includes("Google Search"), false, "search-entry-point must not pollute text");
  assert.equal(extracted.text.includes("memory"), false, "memory-recall must not pollute text");
  assert.equal(extracted.text.includes("Official Page"), false, "sources-carousel must not pollute text");
  assert.match(extracted.text, /2027 Verification Venues/);
  assert.match(extracted.text, /Lean Together 2027 is scheduled for January 2027\./);
  respNode.remove();

  // 2. Wrapper <deep-research> enclosing BOTH a research step AND a real non-transient .markdown report preserves the report
  const deepResp = new MockElement("model-response", {
    children: [
      new MockElement("deep-research", {
        children: [
          new MockElement("div", {
            classes: ["step-item"],
            children: ["Searching online for 2027 math and AI verification conference venues"],
          }),
          new MockElement("div", {
            classes: ["markdown"],
            children: ["## Final Research Report\n\nAll 2027 deadlines verified."],
          }),
        ],
      }),
    ],
  });
  env.body.appendChild(deepResp);
  const deepExtracted = extractNodeThoughtAndText(deepResp);
  assert.match(deepExtracted.thought, /Searching online for 2027 math/);
  assert.equal(deepExtracted.text.includes("Searching online"), false);
  assert.match(deepExtracted.text, /Final Research Report/);
  deepResp.remove();

  // 3. Container holding an <acp_call> is never stripped from text
  const acpNode = new MockElement("model-response", {
    children: [
      new MockElement("div", {
        classes: ["tool-call-wrapper"],
        children: [
          '<acp_call>{"tool":"personas_workspace_read","arguments":{"path":"README.md"}}</acp_call>',
        ],
      }),
    ],
  });
  env.body.appendChild(acpNode);
  const acpExtracted = extractNodeThoughtAndText(acpNode);
  assert.match(acpExtracted.text, /personas_workspace_read/);
  acpNode.remove();
});

function buildTraceBlockNodes(traceText) {
  return String(traceText)
    .split("\n")
    .map((line) => new MockElement("p", { children: [line] }));
}

test("Gemini Carbon transient trace: streamTurnUntilSettled does not settle prematurely after turnSettleMs, streams trace as thought, and settles on real final answer", async () => {
  // Case 1: Plain DOM node emits 767-byte trace (rendered as block lines without model-thoughts)
  // with NO stop button and NO completion actions, pauses well past turnSettleMs (150ms > 3x 40ms),
  // then appends real final answer below trace.
  const env = createMockContentEnv({
    turnSettleMs: 40,
    turnIdleStallMs: 1500,
    turnMaxTotalMs: 3000,
    streamIntervalMs: 15,
    bgResponses: { AP_STREAM_CHUNK: () => ({ ok: true }) },
  });

  const allTraceLines = GEMINI_CARBON_TRACE_WC_A0E18072.split("\n");
  const firstHalfLines = allTraceLines.slice(0, 4);
  const secondHalfLines = allTraceLines.slice(4);
  const realFinalAnswer =
    "# 2027 Math & AI Verification Venues\n\n- Lean Together 2027: January 2027\n- ITP 2027: August 2027";

  const respNode = new MockElement("model-response", {
    children: buildTraceBlockNodes(firstHalfLines.join("\n")),
  });
  env.body.appendChild(respNode);

  // At 25ms: complete the exact 767-byte trace (still no stop button, no completion actions)
  setTimeout(() => {
    for (const el of buildTraceBlockNodes(secondHalfLines.join("\n"))) {
      respNode.appendChild(el);
    }
  }, 25);

  // At 175ms (150ms silence > 3.7x turnSettleMs=40ms!): Gemini appends the real final answer
  let answerRevealedAt = 0;
  setTimeout(() => {
    answerRevealedAt = Date.now();
    for (const el of buildTraceBlockNodes(realFinalAnswer)) {
      respNode.appendChild(el);
    }
  }, 175);

  const startedAt = Date.now();
  const out = await env.content.streamTurnUntilSettled("wc_a0e18072c6d66838", new Set(), null);
  const elapsedMs = Date.now() - startedAt;

  assert.equal(out.timedOut, false, "must settle cleanly once real final answer arrives");
  assert.equal(out.transientOnly, false);
  assert.ok(answerRevealedAt > 0, "must have waited until the real final answer was revealed");
  assert.ok(
    elapsedMs >= 175 + 35,
    `must not settle during 150ms transient pause (> turnSettleMs=40ms); settled in ${elapsedMs}ms`
  );
  assert.match(out.text, /# 2027 Math & AI Verification Venues/);
  assert.match(out.text, /- Lean Together 2027: January 2027/);
  assert.equal(
    out.text.includes("Scanning your memory profile"),
    false,
    "final text must strip already-streamed transient trace prefix"
  );
  assert.match(out.thought, /Scanning your memory profile/);
  assert.match(out.thought, /Scanning your field-lean workspace README/);

  // Verify every stream chunk emitted for the trace went to agent_thought_chunk (isThought: true),
  // and ONLY the real final answer went to agent_message_chunk (isThought: false)!
  const streamChunks = env.bgCalls.filter((c) => c.type === "AP_STREAM_CHUNK" && !c.keepalive);
  const thoughtChunks = streamChunks.filter((c) => c.isThought === true);
  const msgChunks = streamChunks.filter((c) => c.isThought === false);
  assert.ok(thoughtChunks.length >= 1, "transient trace lines must stream as agent_thought_chunk");
  assert.ok(
    thoughtChunks.every((c) => c.sessionUpdate === "agent_thought_chunk" && c.phase === "thinking"),
    "transient chunks must use agent_thought_chunk / phase: thinking"
  );
  assert.equal(msgChunks.length, 1, "only real final answer should emit agent_message_chunk");
  assert.equal(msgChunks[0].sessionUpdate, "agent_message_chunk");
  assert.match(msgChunks[0].delta, /# 2027 Math & AI Verification Venues/);
  assert.equal(
    msgChunks[0].delta.includes("Google Search"),
    false,
    "agent_message_chunk must not emit transient trace lines"
  );
});

test("Gemini Carbon transient trace: runAcpTaskSession never auto-completes on transient-only stall or ended turn (calls AP_FAIL_TASK instead)", async () => {
  // Case 1: Turn stalls/times out with ONLY the exact 767-byte Gemini Carbon trace (no completion actions, no real answer)
  const stallEnv = createMockContentEnv({
    turnSettleMs: 30,
    turnIdleStallMs: 95,
    turnMaxTotalMs: 2000,
    streamIntervalMs: 15,
    cancelModalWaitMs: 20,
    skipPacing: true,
    bgResponses: {
      AP_CLAIM_TASK: () => ({
        ok: true,
        port: 18090,
        acp_bootstrap_prompt: "Research 2027 venues for wc_a0e18072c6d66838",
      }),
      AP_STREAM_CHUNK: () => ({ ok: true }),
      AP_COMPLETE_TASK: () => ({ ok: true }),
      AP_ACP_TOOL: () => ({ ok: true }),
      AP_FAIL_TASK: () => ({ ok: true }),
      AP_TASK_FINISHED: () => ({ ok: true }),
    },
  });

  const composer1 = new MockElement("textarea", { attrs: { placeholder: "Ask Gemini" } });
  composer1.value = "";
  const sendBtn1 = new MockElement("button", {
    attrs: { "aria-label": "Send message" },
    classes: ["send-button"],
  });
  sendBtn1._onClick = () => {
    composer1.value = "";
    stallEnv.body.appendChild(
      new MockElement("model-response", {
        children: buildTraceBlockNodes(GEMINI_CARBON_TRACE_WC_A0E18072),
      })
    );
  };
  stallEnv.body.appendChild(composer1);
  stallEnv.body.appendChild(sendBtn1);

  await stallEnv.content.runAcpTaskSession(
    "wc_a0e18072c6d66838",
    "task",
    "gemini_web_tasks",
    18090,
    null
  );

  assert.equal(stallEnv.content.runtimeState.phase, "error");
  assert.equal(stallEnv.content.runtimeState.timedOut, true);
  assert.equal(
    stallEnv.bgCalls.some((c) => c.type === "AP_COMPLETE_TASK"),
    false,
    "stalled transient-only turn must NEVER call AP_COMPLETE_TASK"
  );
  assert.equal(
    stallEnv.bgCalls.some((c) => c.type === "AP_ACP_TOOL" && c.tool === "personas_complete_task"),
    false,
    "stalled transient-only turn must NEVER call personas_complete_task"
  );
  const stallFail = stallEnv.bgCalls.find((c) => c.type === "AP_FAIL_TASK");
  assert.ok(stallFail, "stalled transient-only turn must call AP_FAIL_TASK");
  assert.equal(stallFail.timedOut, true);
  assert.equal(stallFail.timeoutKind, "idle_stall");
  assert.match(stallFail.error, /transient search\/thinking status steps/i);
  assert.match(stallFail.error, /never produced a final response/i);
  assert.match(stallFail.partialOutput, /transient search\/thinking status steps/i);
  assert.match(stallFail.partialOutput, /Scanning your memory profile/);

  // Case 2: Turn finishes with visible completion actions (message-actions) while emitting ONLY the 767-byte trace
  const endedEnv = createMockContentEnv({
    turnSettleMs: 30,
    turnIdleStallMs: 1500,
    turnMaxTotalMs: 3000,
    streamIntervalMs: 15,
    skipPacing: true,
    bgResponses: {
      AP_CLAIM_TASK: () => ({
        ok: true,
        port: 18090,
        acp_bootstrap_prompt: "Research 2027 venues for wc_a0e18072c6d66839",
      }),
      AP_STREAM_CHUNK: () => ({ ok: true }),
      AP_COMPLETE_TASK: () => ({ ok: true }),
      AP_ACP_TOOL: () => ({ ok: true }),
      AP_FAIL_TASK: () => ({ ok: true }),
      AP_TASK_FINISHED: () => ({ ok: true }),
    },
  });

  const composer2 = new MockElement("textarea", { attrs: { placeholder: "Ask Gemini" } });
  composer2.value = "";
  const sendBtn2 = new MockElement("button", {
    attrs: { "aria-label": "Send message" },
    classes: ["send-button"],
  });
  sendBtn2._onClick = () => {
    composer2.value = "";
    endedEnv.body.appendChild(
      new MockElement("model-response", {
        children: [
          new MockElement("div", {
            classes: ["markdown"],
            children: buildTraceBlockNodes(GEMINI_CARBON_TRACE_WC_A0E18072),
          }),
          new MockElement("message-actions", {
            children: [
              new MockElement("button", { attrs: { "aria-label": "Good response" }, children: ["Good"] }),
              new MockElement("button", { attrs: { "aria-label": "Copy response" }, children: ["Copy"] }),
            ],
          }),
        ],
      })
    );
  };
  endedEnv.body.appendChild(composer2);
  endedEnv.body.appendChild(sendBtn2);

  await endedEnv.content.runAcpTaskSession(
    "wc_a0e18072c6d66839",
    "task",
    "gemini_web_tasks",
    18090,
    null
  );

  assert.equal(endedEnv.content.runtimeState.phase, "error");
  assert.equal(
    endedEnv.bgCalls.some((c) => c.type === "AP_COMPLETE_TASK"),
    false,
    "ended transient-only turn must NEVER call AP_COMPLETE_TASK"
  );
  assert.equal(
    endedEnv.bgCalls.some((c) => c.type === "AP_ACP_TOOL" && c.tool === "personas_complete_task"),
    false,
    "ended transient-only turn must NEVER call personas_complete_task"
  );
  const endedFail = endedEnv.bgCalls.find((c) => c.type === "AP_FAIL_TASK");
  assert.ok(endedFail, "ended transient-only turn must call AP_FAIL_TASK");
  assert.equal(endedFail.timedOut, false);
  assert.match(endedFail.error, /transient search\/thinking status steps/i);
  assert.match(endedFail.error, /never produced a final response/i);
  assert.match(endedFail.partialOutput, /transient search\/thinking status steps/i);
  assert.match(endedFail.partialOutput, /Gathering 2027 dates/);
});
