import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import vm from "node:vm";
import { createHash, randomUUID, webcrypto } from "node:crypto";

const moduleSource = (await readFile(new URL("download-watch.js", import.meta.url), "utf8")).replace(/^export /gm, "");
const source = (await readFile(new URL("background.js", import.meta.url), "utf8"))
  .replace(/^import .*from "\.\/download-watch\.js";/m, () => `
    const { downloadHistoryFeature, downloadTypeFilterFeature, downloadWatchFeature, isDownloadWatchRequest, handleDownloadWatch } = (() => {
      ${moduleSource}
      return { downloadHistoryFeature, downloadTypeFilterFeature, downloadWatchFeature, isDownloadWatchRequest, handleDownloadWatch };
    })();`)
  .replace(/^export /gm, "");

function pageOperationChrome(event) {
  return {
    tabs: { onUpdated: event, onRemoved: event }, action: { onClicked: event },
    alarms: { onAlarm: event, async clear() {}, async create() {} },
    runtime: { connectNative() { return { onMessage: event, onDisconnect: event, postMessage() {} }; } },
  };
}

test("companion has no host-wide content access and declares URL metadata only for tab readback", async () => {
  const manifest = JSON.parse(await readFile(new URL("manifest.json", import.meta.url), "utf8"));
  assert.deepEqual([...manifest.permissions].sort(), ["activeTab", "alarms", "bookmarks", "nativeMessaging", "scripting", "sessions", "tabs"]);
  assert.deepEqual(manifest.optional_permissions, ["downloads"]);
  assert.equal(manifest.host_permissions, undefined);
  assert.equal(manifest.optional_host_permissions, undefined);
  assert.equal(manifest.content_scripts, undefined);
});

test("worker startup and native disconnect reconnect the same host without restoring page access or replaying requests", async () => {
  const listeners = {}, alarms = new Map(), ports = [], tabReads = [];
  const event = (target, name) => ({ addListener: callback => { target[name] = callback; } });
  const chrome = {
    tabs: { onUpdated: event(listeners, "updated"), onRemoved: event(listeners, "removed"),
      async get(id) { tabReads.push(id); throw Error("An unpaired connection cannot read tabs"); } },
    action: { onClicked: event(listeners, "clicked"), async setBadgeText() {}, async setTitle() {} },
    alarms: { onAlarm: event(listeners, "alarm"),
      async clear(name) { alarms.delete(name); }, async create(name, options) { alarms.set(name, options); } },
    runtime: { onStartup: event(listeners, "startup"), onInstalled: event(listeners, "installed"),
      connectNative(host) {
        assert.equal(host, "com.ivanpadeliya.sage.browser");
        const events = {}, sent = [];
        const port = { events, sent, onMessage: event(events, "message"), onDisconnect: event(events, "disconnect"),
          postMessage(message) { sent.push(message); }, disconnect() {} };
        ports.push(port);
        return port;
      } },
  };
  vm.runInNewContext(source, { chrome, URL, Date, TextEncoder, performance, setTimeout, clearTimeout });
  assert.equal(ports.length, 1);
  assert.equal(ports[0].sent[0].type, "sage_browser_companion_hello");
  listeners.startup();
  assert.equal(ports.length, 1, "an existing native port is never duplicated");
  ports[0].events.disconnect();
  assert.equal(alarms.get("sage-native-reconnect").delayInMinutes, 0.5);
  listeners.alarm({ name: "unrelated" });
  assert.equal(ports.length, 1);
  listeners.alarm({ name: "sage-native-reconnect" });
  assert.equal(ports.length, 2);
  assert.equal(alarms.size, 0);
  assert.equal(ports[1].sent.length, 1, "reconnect sends only the handshake, never an earlier operation");
  const request = { request_id: randomUUID(), operation: "binding", payload: {}, expires_at_unix_ms: Date.now() + 5000 };
  ports[0].events.message(request);
  assert.equal(ports[0].sent.length, 1, "retired native ports cannot admit requests");
  ports[1].events.message(request);
  await new Promise(resolve => setTimeout(resolve, 0));
  assert.equal(ports[1].sent.at(-1).success, false, "reconnecting does not pair a page");
  assert.equal(tabReads.length, 0);
});

async function browser({ pair = true, initialZoom = 1, defaultZoom = 1, initialMuted = false, initialFullscreen = false, initialScrollX = 0, initialScrollY = 0, historyBackUrl = "https://example.com/previous", historyForwardUrl = "https://example.com/next" } = {}) {
  const listeners = {};
  const event = name => ({ addListener: callback => { listeners[name] = callback; } });
  const tab = { id: 7, windowId: 4, index: 1, url: "https://example.com/start", status: "complete" };
  const adjacentTabs = [
    { id: 6, windowId: 4, index: 0, url: "https://previous.example/", status: "complete" },
    { id: 8, windowId: 4, index: 2, url: "https://next.example/", status: "complete" },
  ];
  const restoredTabs = [];
  const currentTabs = () => [tab, ...adjacentTabs, ...restoredTabs].filter(item => item.id >= 0);
  let nextWindowQuery;
  let document = "initial-document", mutations = 0, referenceReads = 0, discoveryReads = 0, textChanges = 0, fieldValue = "", selectedOption = "", selectChanges = 0, linkClicks = 0, activeTabId = 7, nextIdentity, nextReference, nextDiscovery, nextUpdate, createdTabCount = 0, createdAddressOverride, readbackAddressOverride;
  let zoomFactor = initialZoom, defaultZoomFactor = defaultZoom, muted = initialMuted, fullscreen = initialFullscreen;
  let scrollX = initialScrollX, scrollY = initialScrollY;
  let visiblePageText = "A site policy explains privacy settings and account options.";
  let selectedSearchText = "";
  function navigateForTest(url) {
    mutations++;
    document = `document-navigation-${mutations}`;
    tab.url = url;
    tab.status = "loading";
    listeners.updated(tab.id, { status: "loading", url });
    tab.status = "complete";
    listeners.updated(tab.id, { status: "complete" });
  }
  const createdTabs = new Map();
  const bookmarkEntries = new Map();
  let bookmarkCreations = 0;
  let recentlyClosed = { tab: { sessionId: "closed-session-1", id: 5, windowId: 4, url: "https://closed.example/" } };
  let restoredTabCount = 0;
  let createdWindowCount = 0, tabCreateCalls = 0, invalidCreatedWindow = false, readbackWindowOverride;
  const domOperations = [];
  const textFindQueries = [];
  const downloadQueries = [];
  let downloadAccess = false, downloadItems = [], nextDownload, clockAdvance = 0;
  class BrowserDate extends Date {
    static now() { return Date.now() + clockAdvance; }
  }
  let activationAnchor, activationClicks = 0, activationVisible = false;
  let searchDestination = "https://example.com/search?q=rust+tutorials";
  const referencePayloads = [];
  const replies = [];
  const waiters = new Map();
  const port = { onMessage: event("message"), onDisconnect: event("disconnect"), disconnect() {},
    postMessage(value) {
      if (value.type === "sage_browser_companion_hello") return;
      replies.push(value);
      const key = `${value.request_id}:${value.operation || "result"}`;
      waiters.get(key)?.(value); waiters.delete(key);
    } };
  const chrome = {
    tabs: { onUpdated: event("updated"), onRemoved: event("removed"),
      async get(id) {
        const existing = currentTabs().find(item => item.id === id);
        if (existing) return { ...existing, mutedInfo: { muted: id === tab.id ? muted : false } };
        const created = createdTabs.get(id);
        if (!created) throw Error("No tab with id");
        return { ...created, ...(readbackAddressOverride ? { url: readbackAddressOverride, pendingUrl: readbackAddressOverride } : {}), ...(readbackWindowOverride ? { windowId: readbackWindowOverride } : {}) };
      },
      async getZoom(id) { assert.equal(id, tab.id); return zoomFactor; },
      async getZoomSettings(id) { assert.equal(id, tab.id); return { defaultZoomFactor }; },
      async setZoom(id, factor) { assert.equal(id, tab.id); zoomFactor = factor; },
      async reload(id) { assert.equal(id, tab.id); navigateForTest(tab.url); },
      async goBack(id) { assert.equal(id, tab.id); navigateForTest(historyBackUrl); },
      async goForward(id) { assert.equal(id, tab.id); navigateForTest(historyForwardUrl); },
      async create(options) {
        tabCreateCalls++;
        createdTabCount++;
        const address = createdAddressOverride || options.url;
        const opened = { id: 20 + createdTabCount, windowId: 9, url: address, pendingUrl: address, active: options.active };
        createdTabs.set(opened.id, opened);
        return { ...opened };
      },
      async query(options = {}) {
        let matches = currentTabs().filter(item => options.windowId === undefined || item.windowId === options.windowId);
        if (options.active) matches = matches.filter(item => item.id === activeTabId);
        const result = matches.map(item => ({ ...item, active: item.id === activeTabId }));
        if (options.windowId !== undefined) {
          const barrier = nextWindowQuery; nextWindowQuery = undefined; if (barrier) await barrier();
        }
        return result;
      },
      async remove(id) {
        const removed = currentTabs().find(item => item.id === id);
        assert.ok(removed);
        if (id === tab.id) {
          tab.id = -1;
          activeTabId = 0;
        } else {
          removed.id = -1;
        }
        mutations++;
        listeners.removed(id);
      },
      async update(id, change) {
        const updatedTab = currentTabs().find(item => item.id === id);
        assert.ok(updatedTab);
        Object.assign(updatedTab, change);
        if (Object.hasOwn(change, "active") && change.active) {
          activeTabId = id;
          mutations++;
        }
        if (Object.hasOwn(change, "muted")) { assert.equal(id, tab.id); muted = change.muted; }
        if (Object.hasOwn(change, "url")) {
          mutations++; document = `document-${mutations}`;
          listeners.updated(tab.id, { status: "loading" });
          const barrier = nextUpdate; nextUpdate = undefined; if (barrier) await barrier();
        }
        return { ...updatedTab };
      } },
    bookmarks: {
      async search(query) { return [...bookmarkEntries.values()].filter(item => item.url === query.url); },
      async create(item) {
        bookmarkCreations++;
        const created = { id: `bookmark-${bookmarkCreations}`, ...item };
        bookmarkEntries.set(created.id, created);
        return { ...created };
      },
    },
    sessions: {
      async getRecentlyClosed({ maxResults }) {
        return recentlyClosed ? [recentlyClosed].slice(0, maxResults) : [];
      },
      async restore(sessionId) {
        assert.equal(recentlyClosed?.tab?.sessionId, sessionId);
        recentlyClosed = undefined;
        restoredTabCount++;
        const restored = { id: 30 + restoredTabCount, windowId: 4, index: 3, url: "https://closed.example/", status: "complete" };
        restoredTabs.push(restored);
        activeTabId = restored.id;
        return { tab: { ...restored } };
      },
    },
    windows: {
      async create(options) {
        createdWindowCount++;
        assert.equal(options.type, "normal");
        assert.equal(options.incognito, false);
        createdTabCount++;
        const address = createdAddressOverride || options.url;
        const opened = { id: 20 + createdTabCount, windowId: 100 + createdWindowCount, url: address, pendingUrl: address, active: true };
        createdTabs.set(opened.id, opened);
        return { id: opened.windowId, type: "normal", incognito: false, tabs: invalidCreatedWindow ? [] : [{ ...opened }] };
      },
      async get(id, options) {
        assert.equal(options.populate, false, "verification does not read other window tabs");
        return { id, type: "normal", incognito: false, state: fullscreen ? "fullscreen" : "normal" };
      },
      async update(id, options) { assert.equal(id, tab.windowId); fullscreen = options.state === "fullscreen"; return { id, state: options.state }; },
    },
    action: { onClicked: event("clicked"), async setBadgeText() {}, async setTitle() {} },
    runtime: { onStartup: event("startup"), onInstalled: event("installed"), connectNative() { return port; } },
    alarms: { onAlarm: event("alarm"), async clear() {}, async create() {} },
    permissions: {
      onRemoved: event("permissionRemoved"),
      async contains(query) {
        assert.deepEqual(Array.from(query.permissions), ["downloads"]);
        return downloadAccess;
      },
    },
    downloads: {
      async search(query) {
        assert.equal(downloadAccess, true, "a download query requires the opt-in permission");
        assert.equal(query.limit, query.endedBefore === undefined ? 2 : 25, "download queries are bounded");
        downloadQueries.push(structuredClone(query));
        const barrier = nextDownload; nextDownload = undefined; if (barrier) await barrier();
        const matches = downloadItems.filter(item =>
          (query.id === undefined || item.id === query.id)
          && (query.state === undefined || item.state === query.state)
          && (query.danger === undefined || item.danger === query.danger)
          && (query.exists === undefined || item.exists === query.exists)
          && (query.endedAfter === undefined || Date.parse(item.endTime) > Date.parse(query.endedAfter))
          && (query.endedBefore === undefined || Date.parse(item.endTime) < Date.parse(query.endedBefore))
          && (query.filenameRegex === undefined || new RegExp(query.filenameRegex, "u").test(item.filename)));
        if (query.orderBy) {
          assert.deepEqual(Array.from(query.orderBy), ["-endTime"]);
          matches.sort((left, right) => Date.parse(right.endTime) - Date.parse(left.endTime));
        }
        return matches.slice(0, query.limit).map(item => ({ ...item }));
      },
    },
    scripting: { async executeScript(request) {
      const barrier = nextIdentity; nextIdentity = undefined; if (barrier) await barrier();
      if (request.args?.[1] === "reference") {
        const referenceBarrier = nextReference; nextReference = undefined; if (referenceBarrier) await referenceBarrier();
        referenceReads++;
        referencePayloads.push(request.args[2]);
        return [{ frameId: 0, documentId: document, result: { title: "Example", url: tab.url, selected_text: "selected", page_text: request.args[2].include_page_text ? "visible page" : "" } }];
      }
      if (request.args?.[1] === "discover") {
        const discoveryBarrier = nextDiscovery; nextDiscovery = undefined; if (discoveryBarrier) await discoveryBarrier();
        discoveryReads++;
        return [{ frameId: 0, documentId: document, result: { controls: [
          { role: "button", kind: "button", label: "Save", enabled: true, ancestors: ["Editor"] },
        ], truncated: false } }];
      }
      if (request.args?.[1] === "set_text") {
        domOperations.push("set_text");
        fieldValue = request.args[2].text;
        textChanges++;
        return [{ frameId: 0, documentId: document, result: { value_sha256: digest(fieldValue), changed: true } }];
      }
      if (request.args?.[1] === "select_option") {
        domOperations.push("select_option");
        selectedOption = request.args[2].option_label;
        selectChanges++;
        return [{ frameId: 0, documentId: document, result: { option_sha256: digest(selectedOption), changed: true } }];
      }
      if (request.args?.[1] === "scroll_position") {
        domOperations.push("scroll_position");
        return [{ frameId: 0, documentId: document, result: { scroll_x: scrollX, scroll_y: scrollY } }];
      }
      if (request.args?.[1] === "scroll_to_top") {
        domOperations.push("scroll_to_top");
        assert.ok(Math.abs(scrollX - request.args[2].start_x) <= 1);
        assert.ok(Math.abs(scrollY - request.args[2].start_y) <= 1);
        scrollY = 0;
        return [{ frameId: 0, documentId: document, result: { scroll_x: scrollX, scroll_y: scrollY } }];
      }
      if (request.args?.[1] === "find_text" || request.args?.[1] === "observe_find_text") {
        const [operation, payload] = request.args.slice(1);
        textFindQueries.push({ operation, query: payload.query });
        const found = visiblePageText.toLowerCase().includes(payload.query.toLowerCase());
        if (operation === "find_text") selectedSearchText = found ? payload.query : "";
        return [{ frameId: 0, documentId: document, result: {
          searched: true,
          found: found && selectedSearchText.toLowerCase() === payload.query.toLowerCase(),
        } }];
      }
      if (request.args?.[1] === "resolve_link") {
        return [{ frameId: 0, documentId: document, result: { url: "https://example.com/deadlines" } }];
      }
      if (request.args?.[1] === "resolve_search") {
        domOperations.push("resolve_search");
        return [{ frameId: 0, documentId: document, result: { url: searchDestination, query_key: "q" } }];
      }
      if (request.args?.[1] === "prepare_activation") {
        domOperations.push("prepare_activation");
        activationAnchor = { token: randomUUID(), expires_at_unix_ms: Date.now() + 120_000, before_visible: !request.args[2].action.expected_visible };
        return [{ frameId: 0, documentId: document, result: { activation_anchor: activationAnchor } }];
      }
      if (request.args?.[1] === "activate_control") {
        domOperations.push("activate_control");
        assert.equal(request.args[2].activation_anchor.token, activationAnchor.token);
        activationClicks++;
        activationVisible = request.args[2].action.expected_visible;
        return [{ frameId: 0, documentId: document, result: { activated: true, external_effects_verified: false } }];
      }
      if (request.args?.[1] === "observe" && request.args[2]?.condition?.kind === "browser_element_visibility") {
        domOperations.push("observe_visibility");
        return [{ frameId: 0, documentId: document, result: { visible: activationVisible } }];
      }
      if (request.args?.[1] === "click_link") {
        linkClicks++;
        tab.url = request.args[2].url;
        document = `document-link-${linkClicks}`;
        listeners.updated(tab.id, { url: tab.url });
        return [{ frameId: 0, documentId: `initial-document`, result: { url: tab.url } }];
      }
      if (request.args?.[1] === "observe" && request.args[2]?.kind === "browser_select_value") {
        domOperations.push("observe_select");
        return [{ frameId: 0, documentId: document, result: { option_sha256: digest(selectedOption) } }];
      }
      if (request.args?.[1] === "observe" && request.args[2]?.kind === "browser_field_value") {
        domOperations.push("observe_field");
        return [{ frameId: 0, documentId: document, result: { value_sha256: digest(fieldValue) } }];
      }
      return [{ frameId: 0, documentId: document, result: { url: tab.url, origin: new URL(tab.url).origin } }];
    } },
  };
  vm.runInNewContext(source, { chrome, URL, Date: BrowserDate, TextEncoder, crypto: webcrypto, performance, setTimeout, clearTimeout });
  if (pair) await listeners.clicked(tab);
  function waitFor(id, operation = "result") {
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => { waiters.delete(`${id}:${operation}`); reject(Error("Browser reply timed out")); }, 2000);
      waiters.set(`${id}:${operation}`, value => { clearTimeout(timer); resolve(value); });
    });
  }
  function start(operation, payload = {}, id = randomUUID()) {
    const response = waitFor(id);
    listeners.message({ request_id: id, operation, payload, expires_at_unix_ms: BrowserDate.now() + 5000 });
    return { id, response };
  }
  function barrier(install) {
    let release, entered;
    const blocked = new Promise(resolve => { release = resolve; });
    const ready = new Promise(resolve => { entered = resolve; });
    install(() => { entered(); return blocked; });
    return { ready, release };
  }
  return {
    get mutations() { return mutations; }, get referenceReads() { return referenceReads; }, get discoveryReads() { return discoveryReads; }, get textChanges() { return textChanges; }, get selectChanges() { return selectChanges; }, get linkClicks() { return linkClicks; }, get domOperations() { return domOperations; }, get textFindQueries() { return textFindQueries; }, referencePayloads, replies, start,
    get activationClicks() { return activationClicks; },
    get createdTabCount() { return createdTabCount; },
    get createdWindowCount() { return createdWindowCount; },
    get tabCreateCalls() { return tabCreateCalls; },
    get bookmarkCreations() { return bookmarkCreations; },
    get restoredTabCount() { return restoredTabCount; },
    downloadQueries,
    setDownloads(items) { downloadItems = items; },
    setDownloadAccess(allowed) {
      const removed = downloadAccess && !allowed;
      downloadAccess = allowed;
      if (removed) listeners.permissionRemoved({ permissions: ["downloads"] });
    },
    advanceClock(milliseconds) { clockAdvance += milliseconds; },
    holdDownloadQuery() { return barrier(value => { nextDownload = value; }); },
    holdWindowQuery() { return barrier(value => { nextWindowQuery = value; }); },
    setSessionTab(id, changes) { Object.assign(currentTabs().find(item => item.id === id), changes); },
    addSessionTab(item) { adjacentTabs.push(item); },
    invalidateCreatedWindow() { invalidCreatedWindow = true; },
    setReadbackWindow(value) { readbackWindowOverride = value; },
    setCreatedAddress(value) { createdAddressOverride = value; },
    setReadbackAddress(value) { readbackAddressOverride = value; },
    setActiveTab(id) { activeTabId = id; },
    setZoom(factor) { zoomFactor = factor; },
    setMuted(value) { muted = value; },
    setFullscreen(value) { fullscreen = value; },
    setScrollPosition(x, y) { scrollX = x; scrollY = y; },
    setVisiblePageText(value) { visiblePageText = value; },
    get scrollY() { return scrollY; },
    setSearchDestination(url) { searchDestination = url; },
    holdIdentity() { return barrier(value => { nextIdentity = value; }); },
    holdReference() { return barrier(value => { nextReference = value; }); },
    holdDiscovery() { return barrier(value => { nextDiscovery = value; }); },
    holdUpdate() { return barrier(value => { nextUpdate = value; }); },
    async request(operation, payload = {}) { return start(operation, payload).response; },
    async cancel(id) {
      const response = waitFor(id, "cancel_ack");
      listeners.message({ request_id: id, operation: "cancel", expires_at_unix_ms: BrowserDate.now() + 5000 });
      return response;
    },
  };
}
function grant(id = "one-use", operations = ["network", "control"]) {
  return { id, domain: "browser", policy_version: 2, remaining_uses: 0, revoked: false,
    expires_at: new Date(Date.now() + 5000).toISOString(),
    resource: { kind: "browser_origin", origin: "https://example.com" }, operations };
}
function browserOpenGrant(url, id = "browser-open-once") {
  return { id, domain: "browser", policy_version: 2, remaining_uses: 0, revoked: false,
    expires_at: new Date(Date.now() + 5000).toISOString(),
    resource: { kind: "browser_origin", origin: url.startsWith("chrome://") ? url : new URL(url).origin },
    operations: url.startsWith("chrome://") ? ["control"] : ["control", "network"] };
}

function downloadFixture(overrides = {}) {
  return {
    id: 13,
    filename: "/Users/Fixture/Downloads/Notes (review)+[two].txt",
    startTime: new Date(Date.now() - 60_000).toISOString(),
    danger: "safe",
    state: "in_progress",
    incognito: false,
    url: "https://example.com/private-token",
    referrer: "https://example.com/private-page",
    exists: true,
    ...overrides,
  };
}

function finishedDownload(item, bytes = 314) {
  return { ...item, state: "complete", endTime: new Date(Date.now() - 500).toISOString(), fileSize: bytes };
}

async function prepareDownload(b, selector = { kind: "active" }) {
  return b.request("prepare_download_watch", { selector });
}

function approvedDownload(anchor, waitSeconds = 5, expiry = Date.now() + 300_000) {
  const workerSession = randomUUID();
  const reviewJson = JSON.stringify({
    browser_session: workerSession,
    anchor,
    canonical_path: anchor.path,
    parent_identity: "13:79",
    wait_seconds: waitSeconds,
    prepared_file_sha256: null,
  });
  return {
    action: { type: "watch_browser_download" },
    review_json: reviewJson,
    capability: {
      id: randomUUID(),
      task_id: randomUUID(),
      action_id: randomUUID(),
      action_digest: digest("fixture action"),
      worker_session: workerSession,
      policy_version: 2,
      domain: "browser",
      expires_at: new Date(expiry).toISOString(),
      operations: ["observe"],
      resource: { kind: "browser_download", review_digest: digest(reviewJson) },
      remaining_uses: 0,
      revoked: false,
    },
  };
}

function sampleDownload(approval, final = false) {
  return {
    lease_id: approval.capability.id,
    review_digest: approval.capability.resource.review_digest,
    final_readback: final,
  };
}

function approvedHistory(root, from, before) {
  const { capability } = approvedDownload({ path: root });
  const scope = JSON.stringify({
    root, extension: "pdf", from_unix_ms: from, before_unix_ms: before,
    browser_session: capability.worker_session,
  });
  return {
    action: { type: "read_download_history" },
    scope_json: scope,
    capability: { ...capability, domain: "native", operations: ["read", "observe"],
      resource: { kind: "browser_download", review_digest: digest(scope) } },
  };
}

test("approved download history uses exact completion times and returns only scoped public metadata", async () => {
  const b = await browser({ pair: false });
  const root = "/Users/Fixture/Scope [x]+";
  const from = Date.now() - 30_000, before = from + 15_000;
  const item = { ...finishedDownload(downloadFixture({ filename: root + "/Paper.PDF", incognito: false })),
    endTime: new Date(from).toISOString() };
  b.setDownloads([
    item,
    { ...item, id: 14, filename: root + "/Too late.pdf", endTime: new Date(before).toISOString() },
    { ...item, id: 15, filename: root + "/Nested/Item.pdf" },
    { ...item, id: 16, filename: root + "/Private.pdf", incognito: true },
    { ...item, id: 17, filename: root + "/Flagged.pdf", danger: "accepted" },
  ]);
  const approved = approvedHistory(root, from, before);
  assert.match((await b.request("execute", approved)).error, /Allow Downloads/);
  b.setDownloadAccess(true);
  assert.match((await b.request("execute", { ...approved, scope_json: approved.scope_json.replace("pdf", "txt") })).error, /scope changed/);
  assert.equal(b.downloadQueries.length, 0);
  const listed = await b.request("execute", approved);
  assert.equal(listed.success, true, listed.error);
  assert.equal(listed.effect_state, "not_dispatched");
  assert.equal(JSON.stringify(listed.data.records), JSON.stringify([{
    id: item.id, started_at_unix_ms: Date.parse(item.startTime), path: item.filename,
    finished_at_unix_ms: from, bytes: item.fileSize,
  }]));
  assert.equal(b.downloadQueries[0].endedBefore, new Date(before).toISOString());
  assert.equal(b.downloadQueries[0].endedAfter, new Date(from - 1).toISOString());
  const lease = { lease_id: listed.data.lease_id, scope_sha256: approved.capability.resource.review_digest };
  assert.equal((await b.request("execute", approved)).success, false);
  assert.deepEqual((await b.request("observe_download_history", lease)).data, listed.data);
  assert.equal((await b.request("observe_download_history", lease)).success, false);
  assert.equal(b.downloadQueries.length, 2);
  assert.equal(b.tabCreateCalls, 0);
  assert.equal(b.mutations, 0);
});

test("download history refuses truncated queries and retires permissions during readback", async () => {
  const b = await browser({ pair: false });
  b.setDownloadAccess(true);
  const root = "/Users/Fixture/Downloads";
  const from = Date.now() - 5000, before = Date.now();
  const items = Array.from({ length: 25 }, (_, id) => finishedDownload(downloadFixture({
    id, filename: root + "/Paper " + id + ".pdf", incognito: false,
  })));
  b.setDownloads(items);
  assert.match((await b.request("execute", approvedHistory(root, from, before))).error, /Too many/);
  b.setDownloads([items[0]]);
  const approved = approvedHistory(root, from, before);
  assert.equal((await b.request("execute", approved)).success, true);
  const held = b.holdDownloadQuery();
  const pending = b.start("observe_download_history", {
    lease_id: approved.capability.id, scope_sha256: approved.capability.resource.review_digest,
  });
  await held.ready;
  b.setDownloadAccess(false);
  held.release();
  assert.match((await pending.response).error, /download access changed/);
});

test("an unpaired worker queries downloads only after optional access and returns just the reviewed target", async () => {
  const b = await browser({ pair: false });
  const item = downloadFixture();
  b.setDownloads([item]);
  assert.equal((await b.request("download_watch_readiness")).data.allowed, false);
  assert.match((await prepareDownload(b)).error, /Allow Downloads/);
  assert.equal(b.downloadQueries.length, 0);
  b.setDownloadAccess(true);
  assert.equal((await b.request("download_watch_readiness")).data.allowed, true);
  const prepared = await prepareDownload(b);
  assert.equal(prepared.success, true, prepared.error);
  assert.equal(JSON.stringify(prepared.data), JSON.stringify({
    anchor: { id: item.id, started_at_unix_ms: Date.parse(item.startTime), path: item.filename },
    sample: { state: "in_progress" },
  }));
  assert.deepEqual(b.downloadQueries, [{ state: "in_progress", limit: 2 }]);
  assert.equal(b.tabCreateCalls, 0);
  assert.equal(b.mutations, 0);
  assert.equal(b.referenceReads, 0);
});

test("download selectors reject ambiguous transfers, preserve literal filenames and sort completion time", async () => {
  const b = await browser({ pair: false });
  b.setDownloadAccess(true);
  const item = downloadFixture();
  const other = downloadFixture({ id: 14, filename: "/Users/Fixture/Downloads/Another.txt" });
  b.setDownloads([item, other]);
  assert.match((await prepareDownload(b)).error, /Several Chrome downloads/);
  const file = { kind: "file_name", name: "Notes (review)+[two].txt" };
  const exact = await prepareDownload(b, file);
  assert.equal(exact.data.anchor.path, item.filename, exact.error);
  assert.match((await prepareDownload(b, { kind: "file_name", name: "../Notes.txt" })).error, /exact file name/);
  b.setDownloads([item, { ...item, id: 15, filename: "/Users/Fixture/Desktop/Notes (review)+[two].txt" }]);
  assert.match((await prepareDownload(b, file)).error, /Several Chrome downloads/);
  assert.match((await prepareDownload(b, { kind: "file_name", name: "Missing.txt" })).error, /no eligible download/);

  const newer = finishedDownload(item);
  const older = { ...finishedDownload(other), endTime: new Date(Date.now() - 30_000).toISOString() };
  const latest = { kind: "latest_completed" };
  b.setDownloads([older, newer, downloadFixture({ id: 16 })]);
  assert.equal((await prepareDownload(b, latest)).data.anchor.id, newer.id);
  b.setDownloads([older, { ...newer, endTime: older.endTime }]);
  assert.match((await prepareDownload(b, latest)).error, /Several Chrome downloads/);
});

test("latest matching downloads narrow Chrome's query and never skip the most recent matching record", async () => {
  const b = await browser({ pair: false });
  b.setDownloadAccess(true);
  const root = "/Users/Fixture/Downloads/";
  const now = Date.now();
  const item = (id, name, seconds, overrides = {}) => ({ ...finishedDownload(downloadFixture({
    id, filename: root + name,
  })), endTime: new Date(now - seconds * 1000).toISOString(), ...overrides });
  const older = item(20, "Older.pdf", 20);
  const latest = item(10, "Notes.DOCX", 10);
  const newer = item(15, "Newer.zip", 5);
  const hidden = item(25, ".hidden.pdf", 2);
  const selector = { kind: "latest_matching", extensions: ["pdf", "docx"] };
  b.setDownloads([older, newer, latest, hidden]);
  const result = await prepareDownload(b, selector);
  assert.equal(result.data?.anchor.id, latest.id, result.error);
  assert.equal(result.data?.sample.finished_at_unix_ms, Date.parse(latest.endTime));
  assert.equal(Object.hasOwn(result.data, "url"), false);
  assert.equal(b.downloadQueries.length, 1);
  assert.equal(b.downloadQueries[0].limit, 2);
  assert.deepEqual(b.downloadQueries[0].orderBy, ["-endTime"]);
  assert.ok(!new RegExp(b.downloadQueries[0].filenameRegex).test(newer.filename));
  b.setDownloads([older, { ...latest, endTime: older.endTime }]);
  assert.match((await prepareDownload(b, selector)).error, /Several Chrome downloads/);
  for (const [overrides, error] of [
    [{ danger: "file" }, /flagged/],
    [{ exists: false }, /no complete local file/],
    [{ incognito: true }, /regular Chrome profile/],
  ]) {
    b.setDownloads([older, { ...latest, ...overrides }]);
    assert.match((await prepareDownload(b, selector)).error, error);
  }
  const count = b.downloadQueries.length;
  for (const extensions of [[], ["pdf", "pdf"], ["P+DF"], ["pdf|zip"], [true]]) {
    assert.match((await prepareDownload(b, { ...selector, extensions })).error, /lowercase/);
  }
  assert.equal(b.downloadQueries.length, count);
});

test("one exact observe grant and two separate completed reads are required for final download readback", async () => {
  const b = await browser({ pair: false });
  b.setDownloadAccess(true);
  const item = downloadFixture();
  b.setDownloads([item]);
  const prepared = await prepareDownload(b);
  const approval = approvedDownload(prepared.data.anchor);
  const invalid = structuredClone(approval);
  invalid.capability.operations.push("control");
  const changedReview = { ...approval, review_json: approval.review_json.replace("13:79", "13:80") };
  assert.equal((await b.request("execute", invalid)).success, false);
  assert.equal((await b.request("execute", changedReview)).success, false);
  assert.equal(b.downloadQueries.length, 1, "invalid approvals cannot query the bound download");
  assert.equal((await b.request("recheck_download_watch", { anchor: prepared.data.anchor })).data.current, true);
  const opened = await b.request("execute", approval);
  assert.equal(opened.success, true, opened.error);
  assert.equal(opened.data.lease_id, approval.capability.id);
  assert.equal(opened.effect_state, "not_dispatched");
  assert.equal((await b.request("execute", approval)).success, false);
  assert.equal((await b.request("observe_download_watch", sampleDownload(approval, true))).success, false);
  assert.equal((await b.request("observe_download_watch", sampleDownload(approval))).data.state, "in_progress");
  const complete = finishedDownload(item);
  b.setDownloads([complete]);
  const sample = await b.request("observe_download_watch", sampleDownload(approval));
  assert.equal(sample.data.state, "complete");
  assert.equal(sample.data.bytes, complete.fileSize);
  const beforeFinal = b.downloadQueries.length;
  const final = await b.request("observe_download_watch", sampleDownload(approval, true));
  assert.equal(final.success, true, final.error);
  assert.deepEqual(final.data, sample.data);
  assert.equal(b.downloadQueries.length, beforeFinal + 1);
  assert.equal(b.downloadQueries.slice(1).every(query => query.id === item.id), true);
  assert.equal((await b.request("observe_download_watch", sampleDownload(approval, true))).success, false);
  assert.equal(b.tabCreateCalls, 0);
  assert.equal(b.mutations, 0);
});

test("download leases retire on interruption, a flagged file, changed identity or a missing destination", async () => {
  const outcomes = [
    [{ state: "interrupted" }, /interrupted/],
    [{ danger: "accepted" }, /flagged/],
    [{ filename: "/Users/Fixture/Downloads/Different.txt" }, /destination changed/],
    [{ startTime: new Date(Date.now() - 20_000).toISOString() }, /destination changed/],
    [{ state: "complete", exists: false, endTime: new Date().toISOString(), fileSize: 12 }, /no complete local file/],
  ];
  for (const [changes, error] of outcomes) {
    const b = await browser({ pair: false });
    b.setDownloadAccess(true);
    const item = downloadFixture();
    b.setDownloads([item]);
    const prepared = await prepareDownload(b);
    const approval = approvedDownload(prepared.data.anchor);
    assert.equal((await b.request("execute", approval)).success, true);
    b.setDownloads([{ ...item, ...changes }]);
    const observed = await b.request("observe_download_watch", sampleDownload(approval));
    assert.equal(observed.success, false);
    assert.match(observed.error, error);
    b.setDownloads([item]);
    assert.match((await b.request("observe_download_watch", sampleDownload(approval))).error, /expired or is unavailable/);
  }
});

test("final download verification rejects a replaced sample and cannot be replayed", async () => {
  const b = await browser({ pair: false });
  b.setDownloadAccess(true);
  const item = finishedDownload(downloadFixture());
  b.setDownloads([item]);
  const prepared = await prepareDownload(b, { kind: "latest_completed" });
  const approval = approvedDownload(prepared.data.anchor);
  assert.equal((await b.request("execute", approval)).success, true);
  assert.equal((await b.request("observe_download_watch", sampleDownload(approval))).success, true);
  b.setDownloads([{ ...item, fileSize: item.fileSize + 1 }]);
  const final = await b.request("observe_download_watch", sampleDownload(approval, true));
  assert.match(final.error, /changed during verification/);
  b.setDownloads([item]);
  assert.equal((await b.request("observe_download_watch", sampleDownload(approval, true))).success, false);
});

test("expired download grants and leases cannot admit new samples", async () => {
  const b = await browser({ pair: false });
  b.setDownloadAccess(true);
  b.setDownloads([downloadFixture()]);
  const prepared = await prepareDownload(b);
  const expired = approvedDownload(prepared.data.anchor, 1, Date.now() - 1000);
  assert.equal((await b.request("execute", expired)).success, false);
  assert.equal(b.downloadQueries.length, 1);
  const expiring = approvedDownload(prepared.data.anchor, 1, Date.now() + 3000);
  const held = b.holdDownloadQuery();
  const starting = b.start("execute", expiring);
  await held.ready;
  b.advanceClock(3500);
  held.release();
  assert.match((await starting.response).error, /grant expired/);
  const approval = approvedDownload(prepared.data.anchor, 1);
  assert.equal((await b.request("execute", approval)).success, true);
  b.advanceClock(10_000);
  const before = b.downloadQueries.length;
  assert.match((await b.request("observe_download_watch", sampleDownload(approval))).error, /expired/);
  assert.equal(b.downloadQueries.length, before);
});

test("Stop and Chrome permission removal settle in-flight download reads without releasing a sample", async () => {
  for (const revoked of [false, true]) {
    const b = await browser({ pair: false });
    b.setDownloadAccess(true);
    const item = downloadFixture();
    b.setDownloads([item]);
    const prepared = await prepareDownload(b);
    const approval = approvedDownload(prepared.data.anchor);
    assert.equal((await b.request("execute", approval)).success, true);
    b.setDownloads([finishedDownload(item)]);
    const held = b.holdDownloadQuery();
    const pending = b.start("observe_download_watch", sampleDownload(approval));
    await held.ready;
    if (revoked) {
      b.setDownloadAccess(false);
      b.setDownloadAccess(true);
    } else {
      assert.equal((await b.cancel(pending.id)).operation, "cancel_ack");
    }
    held.release();
    const result = await pending.response;
    assert.equal(result.success, false);
    assert.match(result.error, revoked ? /download access changed/ : /cancelled/);
    assert.equal((await b.request("observe_download_watch", sampleDownload(approval))).success, false);
  }
});

test("working-session inspection reads only eligible addresses in the explicitly paired window", async () => {
  const b = await browser();
  b.setSessionTab(6, { url: "https://example.com/reference?q=one#chapter-two" });
  b.setSessionTab(8, { url: "chrome://downloads/", title: "Private test title" });
  b.addSessionTab({ id: 20, windowId: 5, index: 0, url: "https://example.com/other-window" });
  const snapshot = await b.request("observe_work_session_window", {});
  assert.equal(snapshot.success, true, snapshot.error);
  assert.deepEqual(structuredClone(snapshot.data), {
    window_id: 4, paired_tab_id: 7, document_id: "initial-document", navigation_generation: 1,
    tabs: [{ id: 6, url: "https://example.com/reference?q=one#chapter-two" },
      { id: 7, url: "https://example.com/start" }], omitted: 1,
  });
  assert.equal(b.referenceReads + b.discoveryReads + b.mutations + b.tabCreateCalls, 0);
  assert.equal((await b.request("observe_work_session_window", { window_id: 5 })).success, false);
  b.setSessionTab(7, { incognito: true });
  assert.equal((await b.request("observe_work_session_window", {})).success, false);
  const unpaired = await browser({ pair: false });
  assert.equal((await unpaired.request("observe_work_session_window", {})).success, false);
});

test("the paired browser working set must stay unchanged during observation", async () => {
  const b = await browser();
  const held = b.holdWindowQuery();
  const snapshot = b.start("observe_work_session_window");
  await held.ready;
  b.setSessionTab(6, { url: "https://example.com/changed" });
  held.release();
  const result = await snapshot.response;
  assert.equal(result.success, false);
  assert.match(result.error, /window changed/);
  assert.deepEqual(structuredClone(result.data), {});
});

test("approved new-tab open creates once and verifies the exact Chrome tab without reading an existing page", async () => {
  const b = await browser({ pair: false });
  const url = "https://www.google.com/search?q=YouTube#results";
  const payload = { action: { type: "open_browser_tab", application: "com.google.Chrome", url },
    capability: browserOpenGrant(url) };
  const opened = await b.request("execute", payload);
  assert.equal(opened.success, true, opened.error);
  assert.equal(opened.effect_state, "dispatched");
  assert.equal(b.createdTabCount, 1);
  assert.equal(b.referenceReads, 0);
  assert.equal(b.mutations, 0);
  const observed = await b.request("observe_open_tab", { binding_id: opened.data.binding_id, url });
  assert.equal(observed.success, true, observed.error);
  assert.equal(observed.data.url, url);
  assert.equal(observed.data.new_tab, true);
  assert.equal(observed.data.tab_id, 21);
  assert.equal(b.createdTabCount, 1);
  assert.equal((await b.request("observe_open_tab", { binding_id: opened.data.binding_id, url })).success, false);
  assert.equal(b.createdTabCount, 1);
});

test("only fixed local Chrome utility pages open without network authority", async () => {
  for (const url of ["chrome://newtab/", "chrome://history/", "chrome://downloads/", "chrome://bookmarks/"]) {
    const b = await browser({ pair: false });
    const opened = await b.request("execute", {
      action: { type: "open_browser_tab", application: "com.google.Chrome", url },
      capability: browserOpenGrant(url),
    });
    assert.equal(opened.success, true, opened.error);
    assert.equal(opened.effect_state, "dispatched");
    const observed = await b.request("observe_open_tab", { binding_id: opened.data.binding_id, url });
    assert.equal(observed.success, true, observed.error);
    assert.equal(observed.data.url, url);
    assert.equal(b.referenceReads, 0);
  }
  const b = await browser({ pair: false });
  const denied = await b.request("execute", {
    action: { type: "open_browser_tab", application: "com.google.Chrome", url: "chrome://settings/" },
    capability: browserOpenGrant("chrome://settings/"),
  });
  assert.equal(denied.success, false);
  assert.equal(denied.effect_state, "not_dispatched");
  assert.equal(b.createdTabCount, 0);
});

test("a requested new Chrome window is created once and its own window and tab are verified", async () => {
  const b = await browser({ pair: false });
  const url = "https://www.youtube.com/";
  const opened = await b.request("execute", {
    action: { type: "open_browser_tab", application: "com.google.Chrome", url, new_window: true },
    capability: browserOpenGrant(url),
  });
  assert.equal(opened.success, true, opened.error);
  assert.equal(opened.effect_state, "dispatched");
  const readback = await b.request("observe_open_tab", { binding_id: opened.data.binding_id, url, new_window: true });
  assert.equal(readback.success, true, readback.error);
  assert.equal(readback.data.new_window, true);
  assert.equal(readback.data.window_id, 101);
  assert.equal(readback.data.tab_id, 21);
  assert.equal(b.createdWindowCount, 1);
  assert.equal(b.tabCreateCalls, 0, "window creation never falls back to a new tab");
  assert.equal(b.referenceReads, 0);
  assert.equal(b.mutations, 0);
});

test("window placement cannot be weakened and a moved tab cannot verify the new window", async () => {
  const url = "https://www.youtube.com/";
  for (const mode of ["missing_window", "moved_tab", "weakened_placement"]) {
    const b = await browser({ pair: false });
    if (mode === "missing_window") b.invalidateCreatedWindow();
    const opened = await b.request("execute", {
      action: { type: "open_browser_tab", application: "com.google.Chrome", url, new_window: true },
      capability: browserOpenGrant(url),
    });
    if (mode === "missing_window") {
      assert.equal(opened.success, false);
      assert.equal(opened.effect_state, "dispatched");
    } else {
      assert.equal(opened.success, true, opened.error);
      if (mode === "moved_tab") b.setReadbackWindow(999);
      const observed = await b.request("observe_open_tab", {
        binding_id: opened.data.binding_id, url, new_window: mode !== "weakened_placement",
      });
      assert.equal(observed.success, false);
    }
    assert.equal(b.createdWindowCount, 1);
    assert.equal(b.tabCreateCalls, 0);
  }
  const malformed = await browser({ pair: false });
  const denied = await malformed.request("execute", {
    action: { type: "open_browser_tab", application: "com.google.Chrome", url, new_window: "true" },
    capability: browserOpenGrant(url),
  });
  assert.equal(denied.effect_state, "not_dispatched");
  assert.equal(malformed.createdWindowCount, 0);
});

test("unsafe or mismatched approved destinations fail closed and are never retried", async () => {
  const url = "https://www.google.com/search?q=YouTube";
  for (const action of [
    { type: "open_browser_tab", application: "com.apple.Safari", url },
    { type: "open_browser_tab", application: "com.google.Chrome", url: "http://127.0.0.1/" },
  ]) {
    const b = await browser();
    const result = await b.request("execute", { action, capability: browserOpenGrant(url, `reject-${action.application}-${action.url}`) });
    assert.equal(result.success, false);
    assert.equal(result.effect_state, "not_dispatched");
    assert.equal(b.createdTabCount, 0);
  }
  const createdWrong = await browser();
  createdWrong.setCreatedAddress("https://www.google.com/search?q=other");
  const rejectedAfterDispatch = await createdWrong.request("execute", {
    action: { type: "open_browser_tab", application: "com.google.Chrome", url },
    capability: browserOpenGrant(url, randomUUID()),
  });
  assert.equal(rejectedAfterDispatch.success, false);
  assert.equal(rejectedAfterDispatch.effect_state, "dispatched");
  assert.equal(createdWrong.createdTabCount, 1);

  const changedAfterCreation = await browser();
  changedAfterCreation.setReadbackAddress("https://www.google.com/search?q=other");
  const opened = await changedAfterCreation.request("execute", {
    action: { type: "open_browser_tab", application: "com.google.Chrome", url },
    capability: browserOpenGrant(url, randomUUID()),
  });
  assert.equal(opened.success, true, opened.error);
  const failedReadback = await changedAfterCreation.request("observe_open_tab", { binding_id: opened.data.binding_id, url });
  assert.equal(failedReadback.success, false);
  assert.equal(changedAfterCreation.createdTabCount, 1);
});
function textGrant(id = "text-one-use") {
  return { ...grant(id), operations: ["observe", "control", "network"] };
}
function digest(value) {
  return createHash("sha256").update(value).digest("hex");
}
const action = { type: "navigate_url", url: "https://example.com/next", new_tab: false };

test("on-demand page inspection reads the active document with an observe-only single-use grant", async () => {
  const b = await browser();
  const target = (await b.request("binding")).data;
  const payload = { action: { type: "inspect_browser_page" }, browser_target: target,
    capability: { ...grant("page-read"), operations: ["observe"] } };
  const observed = await b.request("execute", payload);
  assert.equal(observed.success, true, observed.error);
  assert.equal(observed.effect_state, "not_dispatched");
  assert.equal(observed.data.observation.page_text, "visible page");
  assert.equal(observed.data.observation.visible_controls[0].label, "Save");
  assert.equal(b.referenceReads, 1);
  assert.equal(b.discoveryReads, 1);
  assert.equal(b.mutations, 0);
  assert.equal((await b.request("execute", payload)).success, false);
  assert.equal(b.referenceReads, 1);
  const overbroad = await b.request("execute", { ...payload, capability: textGrant("overbroad-read") });
  assert.equal(overbroad.success, false);
  b.setActiveTab(8);
  assert.equal((await b.request("execute", { ...payload, capability: { ...grant("inactive-read"), operations: ["observe"] } })).success, false);
  assert.equal(b.referenceReads, 1);
});

test("a foreground change during page inspection discards the entire snapshot", async () => {
  const b = await browser();
  const target = (await b.request("binding")).data;
  const barrier = b.holdReference();
  const running = b.start("execute", { action: { type: "inspect_browser_page" }, browser_target: target,
    capability: { ...grant("changed-page-read"), operations: ["observe"] } });
  await barrier.ready;
  b.setActiveTab(8);
  barrier.release();
  const result = await running.response;
  assert.equal(result.success, false);
  assert.equal(result.effect_state, "not_dispatched");
  assert.equal(result.data?.observation, undefined);
  assert.equal(b.mutations, 0);
});

test("paired search prepares an exact destination, navigates once and verifies a new document", async () => {
  const b = await browser();
  const target = (await b.request("binding")).data;
  const search = { type: "search_browser_page", selector: { role: "searchbox", label: "Search" }, query: "rust tutorials" };
  const prepared = await b.request("prepare_search", { browser_target: target, ...search });
  assert.equal(prepared.success, true, prepared.error);
  assert.equal(b.mutations, 0);
  const payload = { browser_target: target, browser_search_url: prepared.data.url, action: search, capability: textGrant("search-once") };
  const result = await b.request("execute", payload);
  assert.equal(result.success, true, result.error);
  assert.equal(result.effect_state, "dispatched");
  assert.equal(result.data.browser_target.url, prepared.data.url);
  assert.notEqual(result.data.browser_target.document_id, target.document_id);
  assert.equal(b.mutations, 1);
  assert.deepEqual(b.domOperations, ["resolve_search", "resolve_search"]);
  assert.equal((await b.request("execute", payload)).success, false);
  assert.equal(b.mutations, 1);
});

test("changed search forms, origins, inactive tabs and Stop all prevent search dispatch", async () => {
  for (const change of [
    b => b.setSearchDestination("https://example.com/changed?q=rust+tutorials"),
    b => b.setActiveTab(8),
    () => {},
    () => {},
  ].entries()) {
    const [index, mutate] = change;
    const b = await browser();
    const target = (await b.request("binding")).data;
    const search = { type: "search_browser_page", selector: { role: "searchbox", label: "Search" }, query: "rust tutorials" };
    const prepared = await b.request("prepare_search", { browser_target: target, ...search });
    mutate(b);
    const payload = { browser_target: target, browser_search_url: index === 2 ? "https://other.example/search?q=rust+tutorials" : prepared.data.url,
      action: search, capability: textGrant(`search-denied-${index}`) };
    let result;
    if (index === 3) {
      const barrier = b.holdIdentity();
      const running = b.start("execute", payload);
      await barrier.ready;
      await b.cancel(running.id);
      barrier.release();
      result = await running.response;
    } else result = await b.request("execute", payload);
    assert.equal(result.success, false);
    assert.equal(result.effect_state, "not_dispatched");
    assert.equal(b.mutations, 0);
  }
});

test("GET search resolution encodes only the explicit query and never reads or changes field contents", async () => {
  const query = "café & C++ 🙂";
  const prepared = await runPageField({ role: "combobox", label: "Search", name: "q", value: "private draft",
    form: { method: "get", target: "_self", action: "/results?mode=video" } }, "resolve_search",
    { selector: { role: "combobox", label: "Search" }, query });
  assert.equal(prepared.result.error, undefined, prepared.result.error);
  const destination = new URL(prepared.result.url);
  assert.equal(destination.origin, "https://example.com");
  assert.equal(destination.pathname, "/results");
  assert.equal(destination.searchParams.get("q"), query);
  assert.deepEqual([...destination.searchParams.keys()], ["mode", "q"]);
  assert.equal(prepared.valueReads, 0);
  assert.equal(prepared.value, "private draft");
  assert.equal(prepared.events.length, 0);
});

test("GET search refuses unsafe or ambiguous fields and unsupported form submissions", async () => {
  const form = { method: "get", action: "https://example.com/search" };
  for (const variant of [
    { form: undefined }, { form: { ...form, method: "post" } },
    { form: { ...form, target: "_blank" } }, { form: { ...form, action: "https://other.example/search" } },
    { form: { ...form, action: "https://name:secret@example.com/search" } },
    { form: { ...form, action: "https://example.com/search#fragment" } },
    { name: "" }, { type: "password" }, { type: "number" },
    { autocomplete: "one-time-code" }, { label: "API key" }, { visible: false }, { duplicates: 2 },
  ]) {
    const rejected = await runPageField({ form, name: "q", label: "Search", ...variant }, "resolve_search",
      { selector: { role: "textbox", label: variant.label || "Search" }, query: "rust tutorials" });
    assert.ok(rejected.result.error, JSON.stringify(variant));
    assert.equal(rejected.valueReads, 0);
    assert.equal(rejected.events.length, 0);
  }
});

test("editable combobox text entry succeeds while a native select cannot be treated as a text field", async () => {
  const result = await runPageField({ role: "combobox", label: "Search" }, "set_text",
    { selector: { role: "combobox", label: "Search" }, text: "rust tutorials" });
  assert.equal(result.result.error, undefined, result.result.error);
  assert.equal(result.result.value_sha256, digest("rust tutorials"));
  assert.equal(result.value, "rust tutorials");
  const select = await runPageField({ tag: "SELECT", role: "combobox", label: "Country" }, "set_text",
    { selector: { role: "combobox", label: "Country" }, text: "Canada" });
  assert.ok(select.result.error);
  assert.equal(select.events.length, 0);
});

function runPageReference(elements, selectedText = "selected") {
  const privateElements = elements.filter(element => element.private);
  const range = { intersectsNode(element) { return element.private; } };
  const selection = {
    rangeCount: 1,
    anchorNode: { parentElement: elements[0] },
    focusNode: { parentElement: elements[0] },
    getRangeAt() { return range; },
    toString() { return selectedText; },
  };
  let cursor = 0;
  const document = {
    title: "Example",
    body: {},
    createTreeWalker() { return { nextNode() { return elements[cursor++] || null; } }; },
    querySelectorAll(selector) { return selector === "[data-sage-private]" ? privateElements : []; },
  };
  const event = { addListener() {} };
  const context = {
    chrome: pageOperationChrome(event),
    document,
    location: { origin: "https://example.com", href: "https://example.com/article" },
    NodeFilter: { SHOW_TEXT: 4 },
    getSelection: () => selection,
    getComputedStyle: () => ({ display: "block", visibility: "visible" }),
  };
  vm.runInNewContext(`${source}; globalThis.__pageOperation = pageOperation;`, context);
  return context.__pageOperation("https://example.com", "reference", { include_page_text: true });
}

function pageGuidance() {
  let controls = [], sequence = 0;
  const hosts = [], observers = [], frames = new Map(), timers = new Map(), pollers = new Map();
  const windowEvents = new Map(), documentEvents = new Map();
  const events = map => ({
    addEventListener(name, callback) { if (!map.has(name)) map.set(name, new Set()); map.get(name).add(callback); },
    removeEventListener(name, callback) { map.get(name)?.delete(callback); },
  });
  const dispatch = (map, name) => { for (const callback of [...(map.get(name) || [])]) callback(); };
  const element = (label, options = {}) => {
    const attributes = { "aria-label": label, ...options.attributes };
    const rect = { left: options.left ?? 32 + sequence++ * 180, top: 80, right: 0, bottom: 116 };
    rect.right = rect.left + 140;
    return {
      attributes, rect, options, tagName: options.tagName || "BUTTON", isConnected: true, parentElement: null,
      disabled: options.disabled ?? false,
      getAttribute(name) { return attributes[name] ?? null; },
      matches(selector) { return selector.includes('input[type="password"]') && attributes.type === "password"; },
      closest(selector) { return attributes["data-sage-private"] !== undefined || attributes["aria-hidden"] === "true" || (selector === "[inert]" && attributes.inert !== undefined) ? this : null; },
      getClientRects() { return options.visible === false ? [] : [rect]; },
      getBoundingClientRect() { return rect; },
      contains(value) { return value === this; },
      click() { if (options.onClick) options.onClick(); else throw Error("Visual guidance must never click a control"); },
      dispatchEvent(event) { if (event.type === "click" && options.onClick) options.onClick(); },
    };
  };
  const body = element("", { tagName: "BODY" });
  const document = {
    ...events(documentEvents), title: "Editor", visibilityState: "visible", body, activeElement: body,
    documentElement: { appendChild(host) { hosts.push(host); } },
    querySelectorAll(selector) { return selector === "[data-sage-private]" ? [] : controls; },
    elementFromPoint(x, y) { return controls.find(control => control.rect.left <= x && control.rect.right >= x && control.rect.top <= y && control.rect.bottom >= y && !control.options.obscured); },
    createElement() {
      return {
        style: {}, children: [], setAttribute() {},
        attachShadow() { return { append: (...children) => { this.children = children; } }; },
        getBoundingClientRect() { return { width: 140, height: 28 }; },
        remove() { this.removed = true; },
      };
    },
  };
  const window = {
    ...events(windowEvents), innerWidth: 1024, innerHeight: 768,
    requestAnimationFrame(callback) { const id = ++sequence; frames.set(id, callback); return id; },
    cancelAnimationFrame(id) { frames.delete(id); },
  };
  class Observer {
    constructor(callback) { this.callback = callback; observers.push(this); }
    observe() {}
    disconnect() { this.disconnected = true; }
  }
  const event = { addListener() {} };
  const context = {
    chrome: pageOperationChrome(event),
    window, document, location: { origin: "https://example.com", href: "https://example.com/editor" },
    crypto: webcrypto,
    MouseEvent: class { constructor(type, options) { this.type = type; Object.assign(this, options); } },
    getSelection: () => null,
    getComputedStyle: control => ({ display: "block", visibility: control.options?.hidden ? "hidden" : "visible", opacity: "1" }),
    MutationObserver: Observer, ResizeObserver: Observer,
    setTimeout(callback) { const id = ++sequence; timers.set(id, callback); return id; },
    clearTimeout(id) { timers.delete(id); },
    setInterval(callback) { const id = ++sequence; pollers.set(id, callback); return id; },
    clearInterval(id) { pollers.delete(id); },
  };
  vm.runInNewContext(`${source}; globalThis.__pageOperation = pageOperation;`, context);
  return {
    element, document, context,
    setControls(value) { controls = value; },
    reference(query, payload = {}) { return context.__pageOperation("https://example.com", "reference", { reference_kind: "screen", highlight_query: query, ...payload }); },
    operation(name, payload) { return context.__pageOperation("https://example.com", name, payload); },
    get hosts() { return hosts.filter(host => !host.removed); },
    scroll() { dispatch(windowEvents, "scroll"); },
    mutate() { for (const observer of observers) if (!observer.disconnected) observer.callback(); },
    focus(control) { document.activeElement = control; dispatch(documentEvents, "focusin"); },
    blur() { dispatch(windowEvents, "blur"); },
    flushFrame() { const callbacks = [...frames.values()]; frames.clear(); for (const callback of callbacks) callback(); },
    expire() { for (const callback of [...timers.values()]) callback(); },
    poll() { for (const callback of [...pollers.values()]) callback(); },
  };
}

async function runPageDiscovery(elements) {
  const element = (tagName, attributes = {}, options = {}) => {
    const value = {
      tagName: tagName.toUpperCase(),
      disabled: options.disabled ?? false,
      readOnly: options.readOnly ?? false,
      isContentEditable: options.contentEditable ?? false,
      textNodes: options.textNodes ?? [],
      labels: options.labels,
      parentElement: null,
      getAttribute(name) { return Object.hasOwn(attributes, name) ? attributes[name] : null; },
      matches(selector) {
        const type = (attributes.type || "").toLowerCase();
        return (selector.includes('input[type="password"]') && this.tagName === "INPUT" && type === "password")
          || (selector.includes('input[autocomplete*="cc-"]') && String(attributes.autocomplete || "").includes("cc-"))
          || (selector.includes('input[autocomplete*="password"]') && String(attributes.autocomplete || "").includes("password"));
      },
      closest(selector) {
        let current = this;
        while (current) {
          if (selector.includes("data-sage-private") && current.attrs?.["data-sage-private"] !== undefined) return current;
          if (selector.includes("[hidden]") && current.attrs?.hidden !== undefined) return current;
          if (selector.includes('aria-hidden="true"') && current.attrs?.["aria-hidden"] === "true") return current;
          current = current.parentElement;
        }
        return null;
      },
      getClientRects() { return options.visible === false ? [] : [1]; },
      attrs: attributes,
    };
    return value;
  };
  const body = { tagName: "BODY", parentElement: null, attrs: {}, getAttribute() { return null; }, matches() { return false; }, closest() { return null; }, getClientRects() { return [1]; } };
  for (const item of elements) item.parentElement ||= body;
  const document = {
    body,
    title: "Ignored title",
    createTreeWalker(root) {
      const sequence = root === body ? elements : root.textNodes.map(text => ({ nodeValue: text, parentElement: root }));
      let cursor = 0;
      return { nextNode() { return sequence[cursor++] || null; } };
    },
  };
  const event = { addListener() {} };
  const context = {
    chrome: pageOperationChrome(event),
    document,
    location: { origin: "https://example.com", href: "https://example.com/app" },
    NodeFilter: { SHOW_TEXT: 4, SHOW_ELEMENT: 1 },
    getComputedStyle: () => ({ display: "block", visibility: "visible" }),
  };
  vm.runInNewContext(`${source}; globalThis.__pageOperation = pageOperation;`, context);
  return { result: await context.__pageOperation("https://example.com", "discover", {}), element };
}

async function runPageField({ type = "text", role, tag = "INPUT", form, name, autocomplete, label = "Message", value = "", visible = true, duplicates = 1 } = {}, operation = "set_text", payload = { selector: { role: "textbox", label }, text: "Hello from Sage" }) {
  let currentValue = value;
  let valueReads = 0;
  const events = [];
  const attributes = { type, "aria-label": label, ...(role ? { role } : {}), ...(name ? { name } : {}), ...(autocomplete ? { autocomplete } : {}) };
  const element = {
    tagName: tag, form, disabled: false, readOnly: false, isContentEditable: false, childElementCount: 0,
    get value() { valueReads++; return currentValue; },
    getAttribute(name) { return Object.hasOwn(attributes, name) ? attributes[name] : null; },
    matches(selector) {
      const actualType = String(attributes.type || "").toLowerCase();
      const actualAutocomplete = String(attributes.autocomplete || "").toLowerCase();
      return (selector.includes('input[type="password"]') && actualType === "password")
        || (selector.includes('input[type="file"]') && actualType === "file")
        || (selector.includes('input[autocomplete*="cc-"]') && actualAutocomplete.includes("cc-"))
        || (selector.includes('input[autocomplete*="password"]') && actualAutocomplete.includes("password"))
        || (selector.includes('input[autocomplete="one-time-code"]') && actualAutocomplete === "one-time-code");
    },
    closest() { return null; },
    getClientRects() { return visible ? [1] : []; },
    dispatchEvent(event) { events.push(event); return true; },
  };
  function HTMLInputElement() {}
  Object.defineProperty(HTMLInputElement.prototype, "value", {
    get() { return currentValue; },
    set(value) { currentValue = String(value); },
  });
  function HTMLTextAreaElement() {}
  Object.defineProperty(HTMLTextAreaElement.prototype, "value", {
    get() { return currentValue; },
    set(value) { currentValue = String(value); },
  });
  class InputEvent { constructor(type, options) { this.type = type; Object.assign(this, options); } }
  class Event { constructor(type, options) { this.type = type; Object.assign(this, options); } }
  const event = { addListener() {} };
  const context = {
    chrome: pageOperationChrome(event),
    document: { querySelectorAll() { return Array.from({ length: duplicates }, () => element); } },
    location: { origin: "https://example.com", href: "https://example.com/app" },
    HTMLInputElement, HTMLTextAreaElement, InputEvent, Event, URL, TextEncoder, Uint8Array, crypto: webcrypto,
  };
  vm.runInNewContext(`${source}; globalThis.__pageOperation = pageOperation;`, context);
  const result = await context.__pageOperation("https://example.com", operation, payload);
  return { result, element, events, value: currentValue, valueReads };
}

async function runPageSelect({ label = "Country", options = [
  { label: "Canada", value: "ca", selected: true },
  { label: "United States", value: "us", selected: false },
], visible = true, multiple = false, disabled = false, custom = false } = {}, operation = "select_option", payload = {
  selector: { role: "combobox", label }, option_label: "United States",
}) {
  const events = [];
  const optionObjects = options.map(option => ({ ...option, textContent: option.label }));
  const select = {
    tagName: custom ? "DIV" : "SELECT", disabled, readOnly: false, multiple, options: optionObjects,
    get selectedOptions() { return optionObjects.filter(option => option.selected); },
    get value() { return optionObjects.find(option => option.selected)?.value || ""; },
    set value(value) { optionObjects.forEach(option => { option.selected = option.value === value; }); },
    getAttribute(name) { return name === "aria-label" ? label : null; },
    matches() { return false; }, closest() { return null; },
    getClientRects() { return visible ? [1] : []; },
    dispatchEvent(event) { events.push(event); return true; },
  };
  const event = { addListener() {} };
  const context = {
    chrome: pageOperationChrome(event),
    document: { querySelectorAll() { return [select]; } },
    location: { origin: "https://example.com", href: "https://example.com/form" },
    Event, TextEncoder, Uint8Array, crypto: webcrypto,
    getComputedStyle: () => ({ display: "block", visibility: "visible" }),
  };
  vm.runInNewContext(`${source}; globalThis.__pageOperation = pageOperation;`, context);
  const result = await context.__pageOperation("https://example.com", operation, payload);
  return { result, select, events, selected: select.selectedOptions.map(option => option.label) };
}

async function runPageLink({ label = "Application deadline", href = "https://example.com/deadlines", visible = true,
  duplicates = 1, target = null, download = false } = {}, operation = "resolve_link", payload = {
    selector: { role: "link", label }, url: href,
  }) {
  const events = [];
  const attributes = { "aria-label": label, href, ...(target === null ? {} : { target }), ...(download ? { download: "" } : {}) };
  const anchor = {
    tagName: "A", href,
    getAttribute(name) { return Object.hasOwn(attributes, name) ? attributes[name] : null; },
    hasAttribute(name) { return Object.hasOwn(attributes, name); },
    matches() { return false; }, closest() { return null; },
    getClientRects() { return visible ? [1] : []; },
    click() { events.push("click"); },
  };
  const event = { addListener() {} };
  const context = {
    chrome: pageOperationChrome(event),
    document: { querySelectorAll() { return Array.from({ length: duplicates }, () => anchor); } },
    location: { origin: "https://example.com", href: "https://example.com/start" },
    Event, URL, TextEncoder, Uint8Array, crypto: webcrypto,
    getComputedStyle: () => ({ display: "block", visibility: "visible" }),
  };
  vm.runInNewContext(`${source}; globalThis.__pageOperation = pageOperation;`, context);
  const result = await context.__pageOperation("https://example.com", operation, payload);
  return { result, events };
}

test("each stale browser identity field prevents navigation", async () => {
  for (const field of ["tab_id", "window_id", "frame_id", "document_id", "navigation_generation", "origin", "url"]) {
    const b = await browser();
    const binding = (await b.request("binding")).data;
    binding[field] = typeof binding[field] === "number" ? binding[field] + 1 : "changed";
    const response = await b.request("execute", { action, capability: grant(), browser_target: binding });
    assert.equal(response.success, false, field);
    assert.equal(b.mutations, 0, field);
  }
});

test("foreground references read only the active paired page and bound page text", async () => {
  const b = await browser();
  const result = await b.request("reference", { include_page_text: true });
  assert.equal(result.success, true);
  assert.equal(result.data.available, true);
  assert.equal(result.data.selected_text, "selected");
  assert.equal(result.data.page_text, "visible page");
  assert.equal(b.referenceReads, 1);

  b.setActiveTab(8);
  const stale = await b.request("reference", { include_page_text: true });
  assert.equal(stale.success, true);
  assert.equal(stale.data.available, false);
  assert.equal(b.referenceReads, 1);
});

test("location hints reach only the active paired page", async () => {
  const b = await browser();
  const payload = { reference_kind: "screen", highlight_query: "save" };
  assert.equal((await b.request("reference", payload)).data.available, true);
  assert.deepEqual(b.referencePayloads[0], payload);
  b.setActiveTab(8);
  assert.equal((await b.request("reference", payload)).data.available, false);
  assert.equal(b.referencePayloads.length, 1);
});

test("page guidance draws one click-through target and survives a passive reference refresh", async () => {
  const page = pageGuidance();
  const save = page.element("Save");
  page.setControls([save]);
  const result = await page.reference("save");
  assert.equal(result.visual_guidance.status, "shown");
  assert.equal(result.visual_guidance.target_label, "Save");
  assert.equal(result.visual_guidance.expires_in_ms, 12_000);
  assert.equal(page.hosts.length, 1);
  assert.match(page.hosts[0].style.cssText, /pointer-events:none!important/);
  const box = page.hosts[0].children.find(child => child.className === "box");
  assert.equal(box.style.left, `${save.rect.left}px`);
  await page.reference();
  assert.equal(page.hosts.length, 1);
  await page.reference(undefined, { clear_highlight: true });
  assert.equal(page.hosts.length, 0);
  assert.equal((await page.reference("save")).visual_guidance.status, "shown");
  page.expire();
  assert.equal(page.hosts.length, 0);
});

test("page guidance refuses ambiguous, private, secure, hidden and covered controls", async () => {
  for (const options of [{ attributes: { "data-sage-private": "" } }, { hidden: true }, { visible: false }, { obscured: true }]) {
    const page = pageGuidance();
    page.setControls([page.element("Save", options)]);
    assert.equal((await page.reference("save")).visual_guidance.status, "unavailable", JSON.stringify(options));
    assert.equal(page.hosts.length, 0);
  }
  const page = pageGuidance();
  page.setControls([page.element("Save"), page.element("Save")]);
  assert.equal((await page.reference("save")).visual_guidance.status, "unavailable");
  page.setControls([page.element("Save")]);
  page.focus(page.element("Password", { tagName: "INPUT", attributes: { type: "password" } }));
  assert.equal((await page.reference("save")).visual_guidance.status, "unavailable");
  assert.equal(page.hosts.length, 0);
});

test("a DOM change still rechecks uniqueness when a scroll frame is already queued", async () => {
  const page = pageGuidance();
  const save = page.element("Save");
  page.setControls([save]);
  assert.equal((await page.reference("save")).visual_guidance.status, "shown");
  page.scroll();
  page.setControls([save, page.element("Save")]);
  page.mutate();
  page.flushFrame();
  assert.equal(page.hosts.length, 0);
});

test("page guidance closes when the label, secure focus, page URL or foreground changes", async () => {
  for (const change of [
    (page, save) => { save.attributes["aria-label"] = "Delete"; page.mutate(); },
    page => page.focus(page.element("Password", { tagName: "INPUT", attributes: { type: "password" } })),
    page => { page.context.location.href += "/changed"; page.poll(); },
    page => page.blur(),
  ]) {
    const page = pageGuidance();
    const save = page.element("Save");
    page.setControls([save]);
    assert.equal((await page.reference("save")).visual_guidance.status, "shown");
    change(page, save);
    page.flushFrame();
    assert.equal(page.hosts.length, 0);
  }
});

test("browser interface discovery requires a stable foreground paired document", async () => {
  const b = await browser();
  b.setActiveTab(8);
  const inactive = await b.request("discover_interface");
  assert.equal(inactive.success, true);
  assert.equal(inactive.data.available, false);
  assert.equal(inactive.data.reason, "paired_tab_not_active");
  assert.equal(b.discoveryReads, 0);

  b.setActiveTab(7);
  const gate = b.holdDiscovery();
  const pending = b.start("discover_interface");
  await gate.ready;
  b.setActiveTab(8);
  gate.release();
  const changed = await pending.response;
  assert.equal(changed.success, true);
  assert.equal(changed.data.available, false);
  assert.equal(changed.data.reason, "active_tab_changed_during_observation");
  assert.equal(b.mutations, 0);

  b.setActiveTab(7);
  const current = await b.request("discover_interface");
  assert.equal(current.success, true);
  assert.equal(current.data.available, true);
  assert.equal(current.data.controls[0].label, "Save");
  assert.equal(b.mutations, 0);
});

test("passive DOM discovery excludes secure, hidden, private and editable contents", async () => {
  const { element } = await runPageDiscovery([]);
  const button = element("button", {}, { textNodes: ["Save"] });
  const secure = element("input", { type: "password", "aria-label": "Password" });
  const privateContainer = element("section", { "data-sage-private": "" });
  const privateButton = element("button", {}, { textNodes: ["Private action"] });
  privateButton.parentElement = privateContainer;
  const hiddenButton = element("button", {}, { textNodes: ["Hidden action"], visible: false });
  const emailButton = element("button", {}, { textNodes: ["person@example.com"] });
  const secretButton = element("button", { "aria-label": "api_key=sk-123456789012345" });
  const editable = element("div", { "aria-label": "Message", contenteditable: "true" }, { contentEditable: true, textNodes: ["draft that must not persist"] });
  const fixture = (await runPageDiscovery([button, secure, privateButton, hiddenButton, emailButton, secretButton, editable])).result;
  assert.equal(fixture.error, undefined);
  assert.deepEqual(Array.from(fixture.controls, control => control.label), ["Save", "Message"]);
  assert.equal(JSON.stringify(fixture).includes("draft that must not persist"), false);
  assert.equal(JSON.stringify(fixture).includes("person@example.com"), false);
  assert.equal(JSON.stringify(fixture).includes("sk-123456789012345"), false);
  assert.equal(fixture.truncated, false);
});

test("passive DOM discovery caps controls and marks a truncated scan", async () => {
  const { element } = await runPageDiscovery([]);
  const controls = Array.from({ length: 40 }, (_, index) => element("button", { "aria-label": `Control ${index}` }));
  const result = (await runPageDiscovery(controls)).result;
  assert.equal(result.controls.length, 28);
  assert.equal(result.truncated, true);
});

test("reference collection discards private selected ranges and marked private page text", async () => {
  const element = ({ text, private: isPrivate = false, visible = true } = {}) => {
    const value = {
      nodeValue: text,
      private: isPrivate,
      matches: () => false,
      closest: selector => isPrivate && selector.includes("data-sage-private") ? {} : null,
      getClientRects: () => visible ? [1] : [],
      parentElement: null,
    };
    value.parentElement = value;
    return value;
  };
  const publicNode = element({ text: "Public page text" });
  const privateNode = element({ text: "private account details", private: true });
  const hiddenNode = element({ text: "hidden text", visible: false });
  const result = await runPageReference([publicNode, privateNode, hiddenNode]);
  assert.equal(result.selected_text, "");
  assert.equal(result.page_text, "Public page text");
});

test("foreground reference text has strict selection and page size limits", async () => {
  const large = "x".repeat(10000);
  const node = {
    nodeValue: large,
    private: false,
    matches: () => false,
    closest: () => null,
    getClientRects: () => [1],
  };
  node.parentElement = node;
  const result = await runPageReference([node], "s".repeat(5000));
  assert.equal(result.selected_text.length, 4000);
  assert.equal(result.page_text.length, 8000);
});

test("a tab switch during reference capture discards the observation", async () => {
  const b = await browser();
  const gate = b.holdReference();
  const pending = b.start("reference", { include_page_text: true });
  await gate.ready;
  b.setActiveTab(8);
  gate.release();
  const result = await pending.response;
  assert.equal(result.success, true);
  assert.equal(result.data.available, false);
});

test("Stop before admission prevents a browser effect", async () => {
  const b = await browser();
  const target = (await b.request("binding")).data;
  const id = randomUUID();
  await b.cancel(id);
  const result = await b.start("execute", { action, capability: grant(), browser_target: target }, id).response;
  assert.equal(result.success, false);
  assert.match(result.error, /cancelled before dispatch/);
  assert.equal(b.mutations, 0);
});

test("Stop bypasses a blocked identity read and cancels both active and queued requests", async () => {
  const b = await browser();
  const target = (await b.request("binding")).data;
  const gate = b.holdIdentity();
  const active = b.start("execute", { action, capability: grant("active"), browser_target: target });
  await gate.ready;
  const queued = b.start("execute", { action, capability: grant("queued"), browser_target: target });
  await b.cancel(active.id);
  await b.cancel(queued.id);
  gate.release();
  assert.equal((await active.response).success, false);
  assert.equal((await queued.response).success, false);
  assert.equal(b.mutations, 0);
});

test("Stop after navigation dispatch reports uncertainty rather than prevented navigation", async () => {
  const b = await browser();
  const target = (await b.request("binding")).data;
  const gate = b.holdUpdate();
  const active = b.start("execute", { action, capability: grant(), browser_target: target });
  await gate.ready;
  await b.cancel(active.id);
  assert.equal(b.mutations, 1);
  gate.release();
  const result = await active.response;
  assert.equal(result.success, false);
  assert.match(result.error, /after a browser operation was dispatched; the page may have changed/);
});

test("a valid navigation returns the new document and consumes its grant", async () => {
  const b = await browser();
  const before = (await b.request("binding")).data;
  const first = await b.request("execute", { action, capability: grant(), browser_target: before });
  assert.equal(first.success, true);
  assert.equal(first.data.browser_target.url, action.url);
  assert.notEqual(first.data.browser_target.document_id, before.document_id);
  const replay = await b.request("execute", { action, capability: grant(), browser_target: first.data.browser_target });
  assert.equal(replay.success, false);
  assert.equal(b.mutations, 1);
});

test("link preparation and follow bind the visible link destination and verify the resulting document", async () => {
  const b = await browser();
  const target = (await b.request("binding")).data;
  const selector = { role: "link", label: "Application deadline" };
  const prepared = await b.request("prepare_link", { browser_target: target, selector });
  assert.equal(prepared.success, true);
  assert.equal(prepared.data.url, "https://example.com/deadlines");
  assert.equal(prepared.data.browser_target.document_id, target.document_id);

  const followed = await b.request("execute", {
    action: { type: "follow_browser_link", selector },
    capability: textGrant("link-one-use"),
    browser_target: target,
    browser_link_url: prepared.data.url,
  });
  assert.equal(followed.success, true);
  assert.equal(followed.data.browser_target.url, prepared.data.url);
  assert.notEqual(followed.data.browser_target.document_id, target.document_id);
  assert.equal(b.linkClicks, 1);

  const replay = await b.request("execute", {
    action: { type: "follow_browser_link", selector },
    capability: textGrant("link-one-use"),
    browser_target: followed.data.browser_target,
    browser_link_url: prepared.data.url,
  });
  assert.equal(replay.success, false);
  assert.equal(b.linkClicks, 1);
});

test("paired browser tab controls dispatch only from prepared state and read the state back", async () => {
  for (const [operation, options, expected] of [
    ["zoom_in", { initialZoom: 1, defaultZoom: 1 }, { kind: "zoom", factor: 1.1, default_factor: 1 }],
    ["zoom_in", { initialZoom: 1.1, defaultZoom: 1.25 }, { kind: "zoom", factor: 1.25, default_factor: 1.25 }],
    ["reset_zoom", { initialZoom: 1.5, defaultZoom: 1 }, { kind: "zoom", factor: 1, default_factor: 1 }],
    ["mute", { initialMuted: false }, { kind: "muted", muted: true }],
    ["unmute", { initialMuted: true }, { kind: "muted", muted: false }],
    ["enter_fullscreen", { initialFullscreen: false }, { kind: "fullscreen", fullscreen: true }],
    ["exit_fullscreen", { initialFullscreen: true }, { kind: "fullscreen", fullscreen: false }],
    ["scroll_to_top", { initialScrollX: 12, initialScrollY: 1200 }, { kind: "scroll_position", scroll_x: 12, scroll_y: 0 }],
  ]) {
    const b = await browser(options);
    const target = (await b.request("binding")).data;
    const prepared = await b.request("prepare_tab_control", { browser_target: target, operation });
    assert.equal(prepared.success, true, `${operation}: ${prepared.error}`);
    const dispatched = await b.request("execute", {
      action: { type: "browser_tab_control", operation },
      capability: grant(`tab-control-${operation}`, ["observe", "control"]),
      browser_target: target,
      browser_tab_control_before: prepared.data.state,
    });
    assert.equal(dispatched.success, true, `${operation}: ${dispatched.error}`);
    assert.equal(dispatched.effect_state, "dispatched");
    const readback = await b.request("tab_control_readback", { browser_target: target, operation });
    assert.equal(readback.success, true, `${operation}: ${readback.error}`);
    assert.equal(JSON.stringify(readback.data.state), JSON.stringify(expected), operation);
    if (operation === "scroll_to_top") {
      assert.equal(b.scrollY, 0);
      assert.equal(b.domOperations.filter(value => value === "scroll_to_top").length, 1);
    }
  }
});

test("browser text find uses the requested term and reads back only a boolean", async () => {
  const b = await browser();
  const target = (await b.request("binding")).data;
  const capability = { ...grant("find-text-once"), operations: ["observe", "control"] };
  const found = await b.request("execute", {
    action: { type: "find_browser_text", query: "privacy" },
    capability,
    browser_target: target,
  });
  assert.equal(found.success, true, found.error);
  assert.equal(found.data.found, true);
  assert.deepEqual(Object.keys(found.data).sort(), ["browser_target", "found"]);
  const readback = await b.request("find_text_readback", {
    browser_target: target,
    query: "privacy",
  });
  assert.equal(readback.success, true, readback.error);
  assert.equal(readback.data.found, true);
  assert.deepEqual(Object.keys(readback.data).sort(), ["browser_target", "found", "searched"]);
  assert.deepEqual(b.textFindQueries, [
    { operation: "find_text", query: "privacy" },
    { operation: "observe_find_text", query: "privacy" },
  ]);
  assert.equal(JSON.stringify(found).includes("A site policy"), false);

  const absent = await browser();
  absent.setVisiblePageText("A page about account settings.");
  const absentTarget = (await absent.request("binding")).data;
  const notFound = await absent.request("execute", {
    action: { type: "find_browser_text", query: "privacy" },
    capability: { ...grant("find-text-absent"), operations: ["observe", "control"] },
    browser_target: absentTarget,
  });
  assert.equal(notFound.success, true, notFound.error);
  assert.equal(notFound.data.found, false);
});

test("reload and history controls use tab metadata, verify a navigation, and unpair after an origin change", async () => {
  for (const [operation, options, shouldRemainPaired] of [
    ["reload", {}, true],
    ["go_back", { historyBackUrl: "https://example.com/previous" }, true],
    ["go_forward", { historyForwardUrl: "https://other.example/next" }, false],
  ]) {
    const b = await browser(options);
    const target = (await b.request("binding")).data;
    const prepared = await b.request("prepare_tab_control", { browser_target: target, operation });
    assert.equal(prepared.success, true, `${operation}: ${prepared.error}`);
    assert.deepEqual(JSON.parse(JSON.stringify(prepared.data.state)), {
      kind: "navigation", navigation_generation: target.navigation_generation,
    });
    const dispatched = await b.request("execute", {
      action: { type: "browser_tab_control", operation },
      capability: grant(`navigation-${operation}`, ["observe", "control"]),
      browser_target: target,
      browser_tab_control_before: prepared.data.state,
    });
    assert.equal(dispatched.success, true, `${operation}: ${dispatched.error}`);
    assert.equal(dispatched.effect_state, "dispatched");
    const readback = await b.request("tab_control_metadata_readback", {
      browser_target: target,
      operation,
      minimum_navigation_generation: prepared.data.expected_state.navigation_generation,
    });
    assert.equal(readback.success, true, `${operation}: ${readback.error}`);
    assert.ok(readback.data.state.navigation_generation >= prepared.data.expected_state.navigation_generation);
    assert.equal(b.referenceReads, 0, "navigation verification reads tab metadata only");
    if (shouldRemainPaired) {
      const current = await b.request("binding");
      assert.equal(current.success, true, `${operation}: same-origin reload should preserve pairing`);
      assert.ok(current.data.navigation_generation > target.navigation_generation);
    } else {
      const unpaired = await b.request("binding");
      assert.equal(unpaired.success, false, "cross-origin history navigation clears the page pairing");
    }
  }
});

test("previous and next tab controls select only an adjacent tab and clear the old page pairing", async () => {
  for (const [operation, expectedTabId] of [["previous_tab", 6], ["next_tab", 8]]) {
    const b = await browser();
    const target = (await b.request("binding")).data;
    const prepared = await b.request("prepare_tab_control", { browser_target: target, operation });
    assert.equal(prepared.success, true, `${operation}: ${prepared.error}`);
    assert.equal(prepared.data.expected_state.tab_id, expectedTabId);
    const dispatched = await b.request("execute", {
      action: { type: "browser_tab_control", operation },
      capability: grant(`switch-tab-${operation}`, ["observe", "control"]),
      browser_target: target,
      browser_tab_control_before: prepared.data.state,
    });
    assert.equal(dispatched.success, true, `${operation}: ${dispatched.error}`);
    const readback = await b.request("tab_control_metadata_readback", {
      browser_target: target,
      operation,
    });
    assert.equal(readback.success, true, `${operation}: ${readback.error}`);
    assert.equal(readback.data.state.tab_id, expectedTabId);
    assert.equal((await b.request("binding")).success, false, "the old page pairing must not follow a tab switch");
    assert.equal(b.referenceReads, 0);
  }
});

test("bookmarking uses the exact paired URL, avoids duplicates, and reads back the bookmark", async () => {
  const b = await browser();
  for (const expectedExists of [false, true]) {
    const target = (await b.request("binding")).data;
    const prepared = await b.request("prepare_tab_control", { browser_target: target, operation: "bookmark_page" });
    assert.equal(prepared.success, true, prepared.error);
    assert.equal(prepared.data.state.kind, "bookmark");
    assert.equal(prepared.data.state.url, target.url);
    assert.equal(prepared.data.state.exists, expectedExists);
    const dispatched = await b.request("execute", {
      action: { type: "browser_tab_control", operation: "bookmark_page" },
      capability: grant(`bookmark-current-page-${expectedExists}`, ["observe", "control"]),
      browser_target: target,
      browser_tab_control_before: prepared.data.state,
    });
    assert.equal(dispatched.success, true, dispatched.error);
    const readback = await b.request("tab_control_readback", { browser_target: target, operation: "bookmark_page" });
    assert.equal(readback.success, true, readback.error);
    assert.equal(readback.data.state.exists, true);
  }
  assert.equal(b.bookmarkCreations, 1, "repeat requests do not create duplicate bookmarks");
  assert.equal(b.referenceReads, 0);
});

test("reopening restores only the prepared most-recently-closed tab and verifies its active identity", async () => {
  const b = await browser();
  const target = (await b.request("binding")).data;
  const prepared = await b.request("prepare_tab_control", {
    browser_target: target,
    operation: "reopen_last_closed_tab",
  });
  assert.equal(prepared.success, true, prepared.error);
  assert.deepEqual(JSON.parse(JSON.stringify(prepared.data.state)), {
    kind: "restorable_tab_session", session_id: "closed-session-1",
  });
  const dispatched = await b.request("execute", {
    action: { type: "browser_tab_control", operation: "reopen_last_closed_tab" },
    capability: grant("reopen-last-closed-tab", ["observe", "control"]),
    browser_target: target,
    browser_tab_control_before: prepared.data.state,
  });
  assert.equal(dispatched.success, true, dispatched.error);
  assert.equal(dispatched.effect_state, "dispatched");
  assert.equal(b.restoredTabCount, 1);
  const readback = await b.request("tab_control_metadata_readback", {
    browser_target: target,
    operation: "reopen_last_closed_tab",
    expected_state: prepared.data.expected_state,
    restored_session_id: dispatched.data.session_id,
    restored_tab_id: dispatched.data.tab_id,
    restored_window_id: dispatched.data.window_id,
  });
  assert.equal(readback.success, true, readback.error);
  assert.equal(readback.data.state.session_id, "closed-session-1");
  assert.equal(readback.data.state.tab_id, dispatched.data.tab_id);
  assert.equal((await b.request("binding")).success, false, "restoration changes the active page and clears pairing");
  assert.equal(b.referenceReads, 0);
});

test("closing a paired tab verifies its removal without requiring the page to remain paired", async () => {
  const b = await browser();
  const target = (await b.request("binding")).data;
  const prepared = await b.request("prepare_tab_control", { browser_target: target, operation: "close_tab" });
  assert.equal(prepared.success, true, prepared.error);
  assert.deepEqual(JSON.parse(JSON.stringify(prepared.data.state)), {
    kind: "tab_presence", tab_id: target.tab_id, window_id: target.window_id, exists: true,
  });
  const dispatched = await b.request("execute", {
    action: { type: "browser_tab_control", operation: "close_tab" },
    capability: grant("close-paired-tab", ["observe", "control"]),
    browser_target: target,
    browser_tab_control_before: prepared.data.state,
  });
  assert.equal(dispatched.success, true, dispatched.error);
  assert.equal(dispatched.effect_state, "dispatched");
  const readback = await b.request("tab_control_metadata_readback", {
    browser_target: target,
    operation: "close_tab",
  });
  assert.equal(readback.success, true, readback.error);
  assert.deepEqual(JSON.parse(JSON.stringify(readback.data.state)), {
    kind: "tab_presence", tab_id: target.tab_id, window_id: target.window_id, exists: false,
  });
  assert.equal(b.referenceReads, 0);
  assert.equal((await b.request("binding")).success, false, "closing the paired tab clears the page pairing");
});

test("a changed browser tab-control precondition is rejected before dispatch", async () => {
  const b = await browser();
  const target = (await b.request("binding")).data;
  const prepared = await b.request("prepare_tab_control", { browser_target: target, operation: "mute" });
  assert.equal(prepared.success, true, prepared.error);
  b.setMuted(true);
  const rejected = await b.request("execute", {
    action: { type: "browser_tab_control", operation: "mute" },
    capability: grant("stale-tab-control", ["observe", "control"]),
    browser_target: target,
    browser_tab_control_before: prepared.data.state,
  });
  assert.equal(rejected.success, false);
  assert.equal(rejected.effect_state, "not_dispatched");
  assert.equal(b.mutations, 0);

  const scrolling = await browser({ initialScrollY: 500 });
  const scrollTarget = (await scrolling.request("binding")).data;
  const scrollPrepared = await scrolling.request("prepare_tab_control", {
    browser_target: scrollTarget,
    operation: "scroll_to_top",
  });
  assert.equal(scrollPrepared.success, true, scrollPrepared.error);
  scrolling.setScrollPosition(0, 700);
  const staleScroll = await scrolling.request("execute", {
    action: { type: "browser_tab_control", operation: "scroll_to_top" },
    capability: grant("stale-scroll-control", ["observe", "control"]),
    browser_target: scrollTarget,
    browser_tab_control_before: scrollPrepared.data.state,
  });
  assert.equal(staleScroll.success, false);
  assert.equal(staleScroll.effect_state, "not_dispatched");
  assert.equal(scrolling.scrollY, 700);
  assert.equal(scrolling.domOperations.filter(value => value === "scroll_to_top").length, 0);
});

test("unsupported operations, other origins, expired and revoked grants do not dispatch", async () => {
  for (const mutation of [
    payload => { payload.action = { type: "type_text", text: "private text" }; },
    payload => { payload.action = { ...action, url: "https://different.example/" }; },
    payload => { payload.capability.revoked = true; },
    payload => { payload.capability.expires_at = "invalid"; },
    payload => { payload.capability.expires_at = new Date(0).toISOString(); },
    payload => { payload.capability.policy_version = 1; },
  ]) {
    const b = await browser();
    const payload = { action, capability: grant(), browser_target: (await b.request("binding")).data };
    mutation(payload);
    assert.equal((await b.request("execute", payload)).success, false);
    assert.equal(b.mutations, 0);
  }
});

test("paired text entry uses one grant and a fresh readback that returns only the value digest", async () => {
  const b = await browser();
  const target = (await b.request("binding")).data;
  const selector = { role: "textbox", label: "Message" };
  const text = "A requested message";
  const fill = await b.request("execute", {
    action: { type: "fill_browser_field", selector, text },
    capability: textGrant(),
    browser_target: target,
  });
  assert.equal(fill.success, true);
  assert.equal(fill.data.value_sha256, digest(text));
  assert.equal(JSON.stringify(fill.data).includes(text), false);
  assert.equal(b.textChanges, 1);
  assert.deepEqual(b.domOperations, ["set_text"]);

  const readback = await b.request("observe", {
    condition: { kind: "browser_field_value", target, selector, value_sha256: digest(text) },
  });
  assert.equal(readback.success, true);
  assert.equal(readback.data.value_sha256, digest(text));
  assert.equal(readback.data.browser_target.document_id, target.document_id);
  assert.deepEqual(b.domOperations, ["set_text", "observe_field"]);

  const replay = await b.request("execute", {
    action: { type: "fill_browser_field", selector, text },
    capability: textGrant(),
    browser_target: target,
  });
  assert.equal(replay.success, false);
  assert.equal(b.textChanges, 1);
});

test("text entry refuses an inactive tab and a grant for another origin", async () => {
  const b = await browser();
  const target = (await b.request("binding")).data;
  const action = { type: "fill_browser_field", selector: { role: "textbox", label: "Message" }, text: "Hello" };
  b.setActiveTab(8);
  const inactive = await b.request("execute", { action, capability: textGrant("inactive"), browser_target: target });
  assert.equal(inactive.success, false);
  assert.equal(b.textChanges, 0);

  b.setActiveTab(7);
  const wrongOrigin = textGrant("wrong-origin");
  wrongOrigin.resource.origin = "https://other.example";
  const mismatched = await b.request("execute", { action, capability: wrongOrigin, browser_target: target });
  assert.equal(mismatched.success, false);
  assert.equal(b.textChanges, 0);
});

test("page text entry writes one labeled field and does not return the value", async () => {
  const text = "Hello from Sage";
  const changed = await runPageField({}, "set_text", { selector: { role: "textbox", label: "Message" }, text });
  assert.equal(changed.result.error, undefined);
  assert.equal(changed.value, text);
  assert.deepEqual(Array.from(changed.events, event => event.type), ["input", "change"]);
  assert.equal(changed.result.value_sha256, digest(text));
  assert.equal(JSON.stringify(changed.result).includes(text), false);

  const readback = await runPageField({ value: text }, "observe", {
    condition: { kind: "browser_field_value", selector: { role: "textbox", label: "Message" } },
  });
  assert.equal(readback.result.value_sha256, digest(text));
});

test("page text entry rejects sensitive, hidden, and ambiguous fields", async () => {
  for (const field of [
    { type: "password", label: "Message" },
    { type: "text", autocomplete: "cc-number", label: "Message" },
    { type: "text", autocomplete: "one-time-code", label: "Message" },
    { type: "text", label: "Message", visible: false },
    { type: "text", label: "Message", duplicates: 2 },
  ]) {
    const result = await runPageField(field);
    assert.ok(result.result.error, JSON.stringify(field));
    assert.equal(result.events.length, 0);
  }
});

test("paired dropdown selection uses one origin grant and a fresh option-digest readback", async () => {
  const b = await browser();
  const target = (await b.request("binding")).data;
  const selector = { role: "combobox", label: "Country" };
  const option_label = "United States";
  const selected = await b.request("execute", {
    action: { type: "select_browser_option", selector, option_label },
    capability: textGrant("select-one-use"),
    browser_target: target,
  });
  assert.equal(selected.success, true);
  assert.equal(selected.data.option_sha256, digest(option_label));
  assert.equal(JSON.stringify(selected.data).includes(option_label), false);
  assert.equal(b.selectChanges, 1);
  assert.deepEqual(b.domOperations, ["select_option"]);

  const readback = await b.request("observe", {
    condition: { kind: "browser_select_value", target, selector, option_sha256: digest(option_label) },
  });
  assert.equal(readback.success, true);
  assert.equal(readback.data.option_sha256, digest(option_label));
  assert.equal(readback.data.browser_target.document_id, target.document_id);
  assert.deepEqual(b.domOperations, ["select_option", "observe_select"]);

  const replay = await b.request("execute", {
    action: { type: "select_browser_option", selector, option_label },
    capability: textGrant("select-one-use"),
    browser_target: target,
  });
  assert.equal(replay.success, false);
  assert.equal(b.selectChanges, 1);
});

test("page dropdown selection changes only one exact labeled native option", async () => {
  const selected = await runPageSelect();
  assert.equal(selected.result.error, undefined);
  assert.deepEqual(selected.selected, ["United States"]);
  assert.deepEqual(Array.from(selected.events, event => event.type), ["input", "change"]);
  assert.equal(selected.result.option_sha256, digest("United States"));
  assert.equal(JSON.stringify(selected.result).includes("United States"), false);

  const readback = await runPageSelect({ options: [
    { label: "Canada", value: "ca", selected: false },
    { label: "United States", value: "us", selected: true },
  ] }, "observe", { condition: { kind: "browser_select_value", selector: { role: "combobox", label: "Country" }, option_sha256: digest("United States") } });
  assert.equal(readback.result.option_sha256, digest("United States"));

  for (const dropdown of [
    { options: [{ label: "United States", value: "us" }, { label: "United States", value: "usa" }] },
    { options: [{ label: "United States", value: "same" }, { label: "Canada", value: "same" }] },
    { options: [{ label: "United States", value: "us", disabled: true }] },
    { options: [{ label: "United States", value: "us", parentElement: { tagName: "OPTGROUP", disabled: true } }] },
    { custom: true },
    { visible: false },
    { multiple: true },
  ]) {
    const rejected = await runPageSelect(dropdown);
    assert.ok(rejected.result.error, JSON.stringify(dropdown));
    assert.equal(rejected.events.length, 0);
  }
});

test("page link resolution and activation reject unsafe, stale, or ambiguous anchors", async () => {
  const prepared = await runPageLink();
  assert.equal(prepared.result.error, undefined);
  assert.equal(prepared.result.url, "https://example.com/deadlines");

  const clicked = await runPageLink({}, "click_link", {
    selector: { role: "link", label: "Application deadline" },
    url: "https://example.com/deadlines",
  });
  assert.equal(clicked.result.error, undefined);
  assert.deepEqual(clicked.events, ["click"]);

  for (const link of [
    { href: "https://other.example/deadlines" },
    { href: "https://example.com/deadlines?token=value" },
    { href: "https://example.com/deadlines#section" },
    { href: "https://example.com/start" },
    { target: "_blank" },
    { download: true },
    { visible: false },
    { duplicates: 2 },
  ]) {
    const rejected = await runPageLink(link);
    assert.ok(rejected.result.error, JSON.stringify(link));
    assert.deepEqual(rejected.events, []);
  }
  const stale = await runPageLink({}, "click_link", {
    selector: { role: "link", label: "Application deadline" },
    url: "https://example.com/other",
  });
  assert.ok(stale.result.error);
  assert.deepEqual(stale.events, []);
});

test("dropdown selection refuses inactive tabs and grants for another origin", async () => {
  const b = await browser();
  const target = (await b.request("binding")).data;
  const action = { type: "select_browser_option", selector: { role: "combobox", label: "Country" }, option_label: "United States" };
  b.setActiveTab(8);
  const inactive = await b.request("execute", { action, capability: textGrant("inactive-select"), browser_target: target });
  assert.equal(inactive.success, false);
  assert.equal(b.selectChanges, 0);

  b.setActiveTab(7);
  const wrongOrigin = textGrant("wrong-origin-select");
  wrongOrigin.resource.origin = "https://other.example";
  const mismatched = await b.request("execute", { action, capability: wrongOrigin, browser_target: target });
  assert.equal(mismatched.success, false);
  assert.equal(b.selectChanges, 0);
});

const activationAction = {
  type: "activate_browser_control",
  selector: { role: "button", label: "Preferences" },
  expected_selector: { role: "dialog", label: "Settings" },
  expected_visible: true,
};

test("control activation binds preparation, consumes a grant and requires a separate visibility readback", async () => {
  const b = await browser();
  const target = (await b.request("binding")).data;
  const prepared = await b.request("prepare_activation", { browser_target: target, action: activationAction });
  assert.equal(prepared.success, true);
  const payload = { action: activationAction, capability: textGrant("activation-one-use"), browser_target: target, browser_activation_anchor: prepared.data.activation_anchor };
  const activated = await b.request("execute", payload);
  assert.equal(activated.success, true);
  assert.equal(activated.data.activated, true);
  assert.equal(activated.data.external_effects_verified, false);
  assert.equal(b.activationClicks, 1);
  assert.deepEqual(b.domOperations, ["prepare_activation", "activate_control"]);
  const observed = await b.request("observe", { condition: { kind: "browser_element_visibility", target, selector: activationAction.expected_selector, visible: true } });
  assert.equal(observed.success, true);
  assert.equal(observed.data.visible, true);
  assert.equal(observed.data.browser_target.document_id, target.document_id);
  assert.deepEqual(b.domOperations, ["prepare_activation", "activate_control", "observe_visibility"]);
  assert.equal((await b.request("execute", payload)).success, false);
  assert.equal(b.activationClicks, 1);
});

test("control preparation and activation both require the active paired document", async () => {
  const b = await browser();
  const target = (await b.request("binding")).data;
  b.setActiveTab(8);
  assert.equal((await b.request("prepare_activation", { browser_target: target, action: activationAction })).success, false);
  assert.deepEqual(b.domOperations, []);
  b.setActiveTab(7);
  const prepared = await b.request("prepare_activation", { browser_target: target, action: activationAction });
  b.setActiveTab(8);
  assert.equal((await b.request("execute", { action: activationAction, capability: textGrant(), browser_target: target, browser_activation_anchor: prepared.data.activation_anchor })).success, false);
  assert.equal(b.activationClicks, 0);
});

test("a prepared DOM control activates once and its UI result is observed independently", async () => {
  for (const role of ["button", "tab", "menuitem"]) {
    const page = pageGuidance();
    let clicks = 0;
    const dialog = page.element("Settings", { attributes: { role: "dialog" } });
    const control = page.element("Preferences", { attributes: { role }, onClick() { clicks++; page.setControls([control, dialog]); } });
    page.setControls([control]);
    const action = { ...activationAction, selector: { ...activationAction.selector, role } };
    const prepared = await page.operation("prepare_activation", { action });
    assert.equal(prepared.error, undefined, role);
    assert.equal(prepared.activation_anchor.before_visible, false);
    const payload = { action, activation_anchor: prepared.activation_anchor };
    assert.equal((await page.operation("activate_control", payload)).activated, true);
    const observed = await page.operation("observe", { condition: { kind: "browser_element_visibility", selector: action.expected_selector, visible: true } });
    assert.equal(observed.visible, true);
    assert.ok((await page.operation("activate_control", payload)).error);
    assert.equal(clicks, 1);
  }
});

test("replacement nodes, changed starting conditions, expiry and navigation invalidate prepared activation", async () => {
  for (const change of [
    (page, control) => page.setControls([page.element("Preferences")]),
    (page, control) => page.setControls([control, page.element("Settings", { attributes: { role: "dialog" } })]),
    page => { page.context.Date = { now: () => Date.now() + 121_000 }; },
    page => { page.context.location.href += "/changed"; },
    (page, control) => { control.attributes["aria-label"] = "Other"; },
  ]) {
    const page = pageGuidance();
    let clicks = 0;
    const control = page.element("Preferences", { onClick() { clicks++; } });
    page.setControls([control]);
    const prepared = await page.operation("prepare_activation", { action: activationAction });
    assert.equal(prepared.error, undefined);
    change(page, control);
    const result = await page.operation("activate_control", { action: activationAction, activation_anchor: prepared.activation_anchor });
    assert.ok(result.error);
    assert.equal(clicks, 0);
  }
});

test("unsafe, disabled, covered, offscreen and ambiguous browser controls cannot be prepared", async () => {
  for (const options of [{ disabled: true }, { attributes: { inert: "" } }, { attributes: { "data-sage-private": "" } }, { hidden: true }, { obscured: true }, { left: 2048 }]) {
    const page = pageGuidance();
    page.setControls([page.element("Preferences", options)]);
    assert.ok((await page.operation("prepare_activation", { action: activationAction })).error, JSON.stringify(options));
  }
  const page = pageGuidance();
  page.setControls([page.element("Preferences"), page.element("Preferences")]);
  assert.ok((await page.operation("prepare_activation", { action: activationAction })).error);
  page.setControls([page.element("Preferences")]);
  page.focus(page.element("Password", { tagName: "INPUT", attributes: { type: "password" } }));
  assert.ok((await page.operation("prepare_activation", { action: activationAction })).error);
});

test("activation cannot claim completion when a click leaves the expected UI unchanged", async () => {
  const page = pageGuidance();
  let clicks = 0, now = Date.now();
  page.context.Date = { now: () => now };
  page.setControls([page.element("Preferences", { onClick() { clicks++; } })]);
  const prepared = await page.operation("prepare_activation", { action: activationAction });
  assert.equal((await page.operation("activate_control", { action: activationAction, activation_anchor: prepared.activation_anchor })).activated, true);
  page.context.setTimeout = (callback, delay) => { now += delay; callback(); return 1; };
  const observed = await page.operation("observe", { condition: { kind: "browser_element_visibility", selector: activationAction.expected_selector, visible: true } });
  assert.equal(observed.visible, false);
  assert.equal(clicks, 1);
});

test("the visibility postcondition supports closing a dialog and rejects an already-satisfied outcome", async () => {
  const page = pageGuidance();
  const dialog = page.element("Settings", { attributes: { role: "dialog" } });
  const control = page.element("Preferences", { onClick() { page.setControls([control]); } });
  page.setControls([control, dialog]);
  assert.ok((await page.operation("prepare_activation", { action: activationAction })).error);
  const action = { ...activationAction, expected_visible: false };
  const prepared = await page.operation("prepare_activation", { action });
  assert.equal(prepared.error, undefined);
  assert.equal((await page.operation("activate_control", { action, activation_anchor: prepared.activation_anchor })).activated, true);
  assert.equal((await page.operation("observe", { condition: { kind: "browser_element_visibility", selector: action.expected_selector, visible: false } })).visible, false);
});

test("an accessible SVG control uses its bound DOM node without requiring HTMLElement.click", async () => {
  const page = pageGuidance();
  let clicks = 0;
  const dialog = page.element("Settings", { attributes: { role: "dialog" } });
  const control = page.element("Preferences", { tagName: "g", attributes: { role: "button" }, onClick() { clicks++; page.setControls([control, dialog]); } });
  control.click = undefined;
  page.setControls([control]);
  const prepared = await page.operation("prepare_activation", { action: activationAction });
  assert.equal(prepared.error, undefined);
  assert.equal((await page.operation("activate_control", { action: activationAction, activation_anchor: prepared.activation_anchor })).activated, true);
  assert.equal((await page.operation("observe", { condition: { kind: "browser_element_visibility", selector: activationAction.expected_selector, visible: true } })).visible, true);
  assert.equal(clicks, 1);
});
