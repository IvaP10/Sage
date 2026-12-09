import { downloadHistoryFeature, downloadTypeFilterFeature, downloadWatchFeature, isDownloadWatchRequest, handleDownloadWatch } from "./download-watch.js";

const formContinuationFeature = "browser_form_continuation_v1";
const workSessionFeature = "browser_work_session_metadata_v1";
// A user gesture pairs one tab. Every page action binds its prepared document.
let port, paired;
const generations = new Map();
const openedTabs = new Map();
const reconnectAlarm = "sage-native-reconnect";
const allowedChromeInternalPages = new Set([
  "chrome://newtab/",
  "chrome://history/",
  "chrome://downloads/",
  "chrome://bookmarks/",
]);

chrome.tabs.onUpdated.addListener((id, change) => {
  if (paired?.tabId === id && (change.status === "loading" || change.url))
    generations.set(id, (generations.get(id) || 0) + 1);
});
chrome.tabs.onRemoved.addListener(id => {
  generations.delete(id);
  if (paired?.tabId === id) paired = undefined;
  for (const [key, record] of openedTabs) if (record.tabId === id) openedTabs.delete(key);
});
chrome.runtime.onStartup?.addListener(connect);
chrome.runtime.onInstalled?.addListener(connect);
chrome.alarms.onAlarm.addListener(alarm => {
  if (alarm.name === reconnectAlarm && !port) connect();
});

function connect() {
  if (port) return port;
  const connection = chrome.runtime.connectNative("com.ivanpadeliya.sage.browser");
  port = connection;
  chrome.alarms.clear(reconnectAlarm);
  // Each connection owns its queue and revocation records. Stop is handled
  // outside that queue, including while an earlier Chrome API is awaiting.
  const state = { queue: Promise.resolve(), pending: 0, records: new Map(), usedGrants: new Map(), openedTabs, downloadWatches: new Map(), historyReads: new Map() };
  connection.onMessage.addListener(request => {
    if (port !== connection) return;
    if (!isDownloadWatchRequest(request.operation, request.payload)) {
      if (paired) chrome.action.setTitle({ title: "Connected to Sage for the paired tab" });
      else chrome.action.setTitle({ title: "Connected to Sage; page access is not paired" });
    }
    try {
      const id = request.request_id, expiry = request.expires_at_unix_ms;
      if (typeof id !== "string" || !/^[0-9a-f-]{36}$/i.test(id) || !Number.isSafeInteger(expiry)) throw Error("Invalid browser request identity");
      for (const [key, record] of state.records) {
        if (!record.active && record.expiry < Date.now() - 60000) state.records.delete(key);
      }
      let record = state.records.get(id);
      if (request.operation === "cancel") {
        if (!record) {
          if (state.records.size >= 4096) throw Error("Browser cancellation capacity exceeded");
          record = { expiry, active: false, cancelled: true, admitted: false };
          state.records.set(id, record);
        }
        record.cancelled = true;
        connection.postMessage({ request_id: id, operation: "cancel_ack" });
        return;
      }
      if (record?.admitted) throw Error("Duplicate browser request");
      if (state.pending >= 32 || (!record && state.records.size >= 4096)) {
        connection.postMessage({ request_id: id, success: false, error: "Browser worker capacity exceeded", data: {} });
        return;
      }
      record ||= { expiry, cancelled: false };
      record.active = true; record.admitted = true;
      state.records.set(id, record); state.pending++;
      state.queue = state.queue.then(() => handle(request, connection, record, state))
        .finally(() => { record.active = false; state.pending--; }).catch(() => {});
    } catch (_) {
      // A revocation that cannot be retained closes its whole authority scope.
      if (port === connection) { port = undefined; paired = undefined; }
      connection.disconnect();
    }
  });
  connection.onDisconnect.addListener(() => {
    const message = chrome.runtime.lastError?.message;
    if (port !== connection) return;
    port = undefined; paired = undefined; openedTabs.clear();
    chrome.action.setBadgeText({ text: "" });
    chrome.action.setTitle({ title: message ? `${message}; reconnecting to Sage` : "Sage disconnected; reconnecting" });
    // MV3 may stop a disconnected service worker before a JS timer fires.
    // An alarm wakes only the connection; it never replays an operation or
    // restores page access from the retired native session.
    chrome.alarms.create(reconnectAlarm, { delayInMinutes: 0.5 });
  });
  connection.postMessage({
    type: "sage_browser_companion_hello",
    protocol_version: 1,
    supported_features: [downloadHistoryFeature, downloadTypeFilterFeature, downloadWatchFeature, formContinuationFeature, workSessionFeature, "browser_tab_opening_v2"],
  });
  return connection;
}

// A navigation-only native connection grants no access to existing pages.
// Page access still begins only after an explicit toolbar click below.
chrome.action.onClicked.addListener(async tab => {
  connect();
  if (!Number.isInteger(tab.id) || !/^https?:/.test(tab.url || "")) {
    paired = undefined;
    await chrome.action.setBadgeText({ text: "" });
    await chrome.action.setTitle({ title: "Open a regular web page to pair with Sage" });
    return;
  }
  await chrome.action.setBadgeText({ text: "" });
  await chrome.action.setTitle({ title: "Pairing this tab with Sage…" });
  generations.set(tab.id, (generations.get(tab.id) || 0) + 1);
  paired = { tabId: tab.id, windowId: tab.windowId, origin: new URL(tab.url).origin };
  connect();
  await chrome.action.setBadgeText({ text: "ON" });
});

// Re-establish the native connection whenever Chrome wakes this worker,
// including after Sage registration or a prior worker suspension.
connect();

export function sameTarget(a, b) {
  const fields = ["tab_id", "window_id", "frame_id", "document_id", "navigation_generation", "origin", "url"];
  return !!a && !!b && fields.every(key => a[key] !== undefined && a[key] === b[key]);
}

async function binding() {
  const session = paired;
  if (!session) throw Error("Pair a browser tab first");
  const generation = generations.get(session.tabId);
  const tab = await chrome.tabs.get(session.tabId);
  if (tab.windowId !== session.windowId || new URL(tab.url).origin !== session.origin) throw Error("Paired tab changed; pair it again");
  const results = await chrome.scripting.executeScript({ target: { tabId: tab.id, frameIds: [0] }, world: "ISOLATED", func: () => ({ url: location.href, origin: location.origin }) });
  const result = results[0];
  if (paired !== session || generation !== generations.get(session.tabId) || results.length !== 1 || result?.frameId !== 0 || !result.documentId
    || result.result?.url !== tab.url || result.result?.origin !== session.origin) throw Error("Document changed while observing its identity");
  return { tab_id: tab.id, window_id: tab.windowId, frame_id: 0, document_id: result.documentId,
    navigation_generation: generation, origin: session.origin, url: tab.url };
}

async function readWorkSessionWindow(request, payload, checkAlive) {
  if (Object.keys(payload).length || request.grant || request.browser_target || request.application_target)
    throw Error("Working-session inspection accepts only the current paired window");
  const target = await binding();
  checkAlive();
  const readWindow = async () => {
    const observed = await chrome.tabs.query({ windowId: target.window_id });
    checkAlive();
    if (!Array.isArray(observed) || observed.length > 64 || !observed.length
      || observed.some(tab => tab.incognito || tab.windowId !== target.window_id
        || !Number.isSafeInteger(tab.id) || tab.id <= 0 || !Number.isSafeInteger(tab.index) || tab.index < 0)
      || new Set(observed.map(tab => tab.index)).size !== observed.length
      || observed.find(tab => tab.id === target.tab_id)?.url !== target.url)
      throw Error("The paired window is unavailable, private, too large or changed");
    const tabs = [];
    let omitted = 0;
    for (const tab of observed.toSorted((a, b) => a.index - b.index)) {
      try {
        if (tab.pendingUrl || allowedChromeInternalPages.has(tab.url)) throw Error("Unsupported tab metadata");
        tabs.push({ id: tab.id, url: tabDestination(tab.url).href });
      } catch { omitted++; }
    }
    if (tabs.length > 24) throw Error("The paired window contains more than 24 eligible tab addresses");
    return { window_id: target.window_id, paired_tab_id: target.tab_id, document_id: target.document_id,
      navigation_generation: target.navigation_generation, tabs, omitted };
  };
  const first = await readWindow();
  const after = await readWindow();
  if (!sameTarget(await binding(), target) || JSON.stringify(first) !== JSON.stringify(after))
    throw Error("The paired Chrome window changed while its metadata was read");
  checkAlive();
  return first;
}

const tabControlOperations = new Set([
  "zoom_in", "reset_zoom", "mute", "unmute", "enter_fullscreen", "exit_fullscreen", "scroll_to_top",
  "reload", "go_back", "go_forward", "close_tab", "previous_tab", "next_tab", "bookmark_page",
  "reopen_last_closed_tab",
]);
const navigationTabControlOperations = new Set(["reload", "go_back", "go_forward"]);
const tabSwitchControlOperations = new Set(["previous_tab", "next_tab"]);
const tabMetadataControlOperations = new Set([
  ...navigationTabControlOperations, "close_tab", ...tabSwitchControlOperations, "reopen_last_closed_tab",
]);
const presetZoomFactors = [0.25, 1 / 3, 0.5, 2 / 3, 0.75, 0.8, 0.9, 1, 1.1, 1.25, 1.5, 1.75, 2, 2.5, 3, 4, 5];

function expectedTabControlState(operation, before) {
  const nextZoomFactor = before?.kind === "zoom" && Number.isFinite(before.factor)
    ? presetZoomFactors.find(factor => factor > before.factor + 0.005)
    : undefined;
  if (operation === "zoom_in" && before?.kind === "zoom"
    && Number.isFinite(before.factor) && before.factor >= 0.25 && before.factor < 5
    && Number.isFinite(before.default_factor) && before.default_factor >= 0.25 && before.default_factor <= 5
    && Number.isFinite(nextZoomFactor)) {
    return { kind: "zoom", factor: Math.round(nextZoomFactor * 1000) / 1000,
      default_factor: before.default_factor };
  }
  if (operation === "reset_zoom" && before?.kind === "zoom"
    && Number.isFinite(before.default_factor) && before.default_factor >= 0.25 && before.default_factor <= 5) {
    return { kind: "zoom", factor: before.default_factor, default_factor: before.default_factor };
  }
  if (operation === "mute" && before?.kind === "muted") return { kind: "muted", muted: true };
  if (operation === "unmute" && before?.kind === "muted") return { kind: "muted", muted: false };
  if (operation === "enter_fullscreen" && before?.kind === "fullscreen")
    return { kind: "fullscreen", fullscreen: true };
  if (operation === "exit_fullscreen" && before?.kind === "fullscreen" && before.fullscreen === true)
    return { kind: "fullscreen", fullscreen: false };
  if (operation === "scroll_to_top" && before?.kind === "scroll_position"
    && Number.isFinite(before.scroll_x) && Math.abs(before.scroll_x) <= 10_000_000
    && Number.isFinite(before.scroll_y) && before.scroll_y >= 0 && before.scroll_y <= 10_000_000)
    return { kind: "scroll_position", scroll_x: before.scroll_x, scroll_y: 0 };
  if (navigationTabControlOperations.has(operation) && before?.kind === "navigation"
    && Number.isSafeInteger(before.navigation_generation) && before.navigation_generation > 0
    && before.navigation_generation < Number.MAX_SAFE_INTEGER)
    return { kind: "navigation", navigation_generation: before.navigation_generation + 1 };
  if (operation === "close_tab" && before?.kind === "tab_presence"
    && Number.isSafeInteger(before.tab_id) && before.tab_id >= 0
    && Number.isSafeInteger(before.window_id) && before.window_id >= 0 && before.exists === true)
    return { kind: "tab_presence", tab_id: before.tab_id, window_id: before.window_id, exists: false };
  if (operation === "bookmark_page" && before?.kind === "bookmark"
    && typeof before.url === "string" && before.url.length > 0 && before.url.length <= 8192
    && typeof before.exists === "boolean")
    return { kind: "bookmark", url: before.url, exists: true };
  if (operation === "reopen_last_closed_tab" && before?.kind === "restorable_tab_session"
    && typeof before.session_id === "string" && before.session_id.length > 0 && before.session_id.length <= 128)
    return { kind: "restored_tab_session", session_id: before.session_id, tab_id: -1, window_id: -1 };
  if (tabSwitchControlOperations.has(operation) && before?.kind === "tab_selection"
    && Number.isSafeInteger(before.source_tab_id) && before.source_tab_id >= 0
    && Number.isSafeInteger(before.destination_tab_id) && before.destination_tab_id >= 0
    && before.destination_tab_id !== before.source_tab_id
    && Number.isSafeInteger(before.window_id) && before.window_id >= 0)
    return { kind: "active_tab", tab_id: before.destination_tab_id, window_id: before.window_id };
  throw Error("Current browser tab state cannot safely perform this control");
}

async function observeTabControlState(target, operation) {
  if (!tabControlOperations.has(operation)) throw Error("Unsupported browser tab control");
  if (navigationTabControlOperations.has(operation))
    return { kind: "navigation", navigation_generation: target.navigation_generation };
  if (operation === "close_tab") {
    const tab = await chrome.tabs.get(target.tab_id);
    if (!tab || tab.windowId !== target.window_id) throw Error("Prepared browser tab no longer exists");
    return { kind: "tab_presence", tab_id: target.tab_id, window_id: target.window_id, exists: true };
  }
  if (operation === "bookmark_page") {
    const matches = await chrome.bookmarks.search({ url: target.url });
    return {
      kind: "bookmark",
      url: target.url,
      exists: matches.some(item => item.url === target.url),
    };
  }
  if (operation === "reopen_last_closed_tab") {
    const recentlyClosed = await chrome.sessions.getRecentlyClosed({ maxResults: 1 });
    const sessionId = recentlyClosed[0]?.tab?.sessionId;
    if (typeof sessionId !== "string" || !sessionId || sessionId.length > 128)
      throw Error("The most recently closed Chrome item is not a restorable tab");
    return { kind: "restorable_tab_session", session_id: sessionId };
  }
  if (tabSwitchControlOperations.has(operation)) {
    const tabs = await chrome.tabs.query({ windowId: target.window_id });
    const ordered = tabs.filter(tab => Number.isSafeInteger(tab.id) && Number.isInteger(tab.index))
      .sort((a, b) => a.index - b.index);
    const currentIndex = ordered.findIndex(tab => tab.id === target.tab_id);
    const destinationIndex = currentIndex + (operation === "previous_tab" ? -1 : 1);
    const destination = ordered[destinationIndex];
    if (currentIndex < 0 || !destination || destination.id === target.tab_id)
      throw Error("There is no adjacent tab in that direction");
    return {
      kind: "tab_selection",
      source_tab_id: target.tab_id,
      destination_tab_id: destination.id,
      window_id: target.window_id,
    };
  }
  if (operation === "scroll_to_top") {
    const position = await dom(target, "scroll_position", {});
    if (!Number.isFinite(position.scroll_x) || Math.abs(position.scroll_x) > 10_000_000
      || !Number.isFinite(position.scroll_y) || position.scroll_y < 0 || position.scroll_y > 10_000_000)
      throw Error("The paired page returned an invalid scroll position");
    return { kind: "scroll_position", scroll_x: position.scroll_x, scroll_y: position.scroll_y };
  }
  if (operation === "zoom_in" || operation === "reset_zoom") {
    const [factor, settings] = await Promise.all([
      chrome.tabs.getZoom(target.tab_id), chrome.tabs.getZoomSettings(target.tab_id),
    ]);
    const defaultFactor = settings?.defaultZoomFactor;
    if (!Number.isFinite(factor) || factor < 0.25 || factor > 5
      || !Number.isFinite(defaultFactor) || defaultFactor < 0.25 || defaultFactor > 5)
      throw Error("Chrome returned an invalid tab zoom state");
    return { kind: "zoom", factor: Math.round(factor * 1000) / 1000,
      default_factor: Math.round(defaultFactor * 1000) / 1000 };
  }
  if (operation === "mute" || operation === "unmute") {
    const tab = await chrome.tabs.get(target.tab_id);
    return { kind: "muted", muted: tab.mutedInfo?.muted === true };
  }
  const window = await chrome.windows.get(target.window_id, { populate: false });
  return { kind: "fullscreen", fullscreen: window.state === "fullscreen" };
}

async function waitForTabNavigation(target, minimumGeneration, checkAlive) {
  const deadline = Date.now() + 350;
  while (Date.now() <= deadline) {
    checkAlive();
    const generation = generations.get(target.tab_id) || 0;
    if (generation >= minimumGeneration) {
      const tab = await chrome.tabs.get(target.tab_id);
      checkAlive();
      if (!tab || tab.id !== target.tab_id || tab.windowId !== target.window_id)
        throw Error("Browser tab identity changed during navigation");
      return generation;
    }
    await new Promise(resolve => setTimeout(resolve, 10));
  }
  throw Error("Chrome did not start the requested navigation in time; completion is unverified");
}

async function waitForTabClose(target, checkAlive) {
  const deadline = Date.now() + 350;
  while (Date.now() <= deadline) {
    checkAlive();
    const tabs = await chrome.tabs.query({ windowId: target.window_id });
    if (!tabs.some(tab => tab.id === target.tab_id)) return;
    await new Promise(resolve => setTimeout(resolve, 10));
  }
  throw Error("Chrome did not close the prepared tab in time; completion is unverified");
}

async function readTabControlMetadata(payload) {
  const target = payload.browser_target || {};
  const operation = payload.operation;
  if (!tabMetadataControlOperations.has(operation)
    || !Number.isSafeInteger(target.tab_id) || target.tab_id < 0
    || !Number.isSafeInteger(target.window_id) || target.window_id < 0
    || !Number.isSafeInteger(target.navigation_generation) || target.navigation_generation < 1)
    throw Error("Prepared browser tab metadata readback is invalid");
  if (navigationTabControlOperations.has(operation)) {
    const minimumGeneration = payload.minimum_navigation_generation;
    if (!Number.isSafeInteger(minimumGeneration) || minimumGeneration <= target.navigation_generation
      || minimumGeneration > Number.MAX_SAFE_INTEGER)
      throw Error("Prepared browser navigation generation is invalid");
    const generation = generations.get(target.tab_id) || 0;
    if (generation < minimumGeneration)
      throw Error("The browser tab has not reached the prepared navigation generation");
    const tab = await chrome.tabs.get(target.tab_id);
    if (!tab || tab.id !== target.tab_id || tab.windowId !== target.window_id)
      throw Error("The browser tab changed before navigation readback");
    if (paired?.tabId === target.tab_id && paired.windowId === target.window_id) {
      const candidateUrl = tab.pendingUrl || tab.url;
      let candidateOrigin;
      try {
        const parsed = new URL(candidateUrl);
        if (["http:", "https:"].includes(parsed.protocol)) candidateOrigin = parsed.origin;
      } catch {}
      if (candidateOrigin !== paired.origin) {
        paired = undefined;
        await chrome.action.setBadgeText({ text: "" });
        await chrome.action.setTitle({ title: "Pair this tab with Sage" });
      }
    }
    return {
      tab_id: tab.id,
      window_id: tab.windowId,
      state: { kind: "navigation", navigation_generation: generation },
    };
  }
  if (tabSwitchControlOperations.has(operation)) {
    const active = await chrome.tabs.query({ active: true, windowId: target.window_id });
    if (active.length !== 1 || !Number.isSafeInteger(active[0].id))
      throw Error("Chrome did not return one active tab for the prepared window");
    if (paired?.tabId === target.tab_id && paired.windowId === target.window_id
      && active[0].id !== target.tab_id) {
      paired = undefined;
      await chrome.action.setBadgeText({ text: "" });
      await chrome.action.setTitle({ title: "Pair this tab with Sage" });
    }
    return {
      tab_id: active[0].id,
      window_id: target.window_id,
      state: { kind: "active_tab", tab_id: active[0].id, window_id: target.window_id },
    };
  }
  if (operation === "reopen_last_closed_tab") {
    const restoredSessionId = payload.restored_session_id;
    const restoredTabId = payload.restored_tab_id;
    const restoredWindowId = payload.restored_window_id;
    const expected = payload.expected_state || {};
    if (typeof restoredSessionId !== "string" || restoredSessionId !== expected.session_id
      || !Number.isSafeInteger(restoredTabId) || restoredTabId < 0
      || !Number.isSafeInteger(restoredWindowId) || restoredWindowId < 0)
      throw Error("Restored tab identity does not match the prepared session");
    const tab = await chrome.tabs.get(restoredTabId);
    if (!tab || tab.windowId !== restoredWindowId)
      throw Error("The restored Chrome tab is no longer available");
    const active = await chrome.tabs.query({ active: true, windowId: restoredWindowId });
    if (active.length !== 1 || active[0].id !== restoredTabId)
      throw Error("Chrome did not activate the restored tab");
    if (paired?.tabId === target.tab_id && paired.windowId === target.window_id) {
      paired = undefined;
      await chrome.action.setBadgeText({ text: "" });
      await chrome.action.setTitle({ title: "Pair this tab with Sage" });
    }
    return {
      tab_id: restoredTabId,
      window_id: restoredWindowId,
      state: {
        kind: "restored_tab_session",
        session_id: restoredSessionId,
        tab_id: restoredTabId,
        window_id: restoredWindowId,
      },
    };
  }
  const tabs = await chrome.tabs.query({ windowId: target.window_id });
  if (tabs.some(tab => tab.id === target.tab_id))
    throw Error("The requested browser tab is still open");
  return {
    tab_id: target.tab_id,
    window_id: target.window_id,
    state: { kind: "tab_presence", tab_id: target.tab_id, window_id: target.window_id, exists: false },
  };
}

async function handle(request, replyPort, record, state) {
  if (replyPort !== port) return;
  const response = { request_id: request.request_id, success: false, data: {} };
  const payload = request.payload || {};
  const openTabRequest = request.operation === "execute" && payload.action?.type === "open_browser_tab";
  const verifyTabRequest = request.operation === "observe_open_tab";
  const tabMetadataReadbackRequest = request.operation === "tab_control_metadata_readback";
  const downloadWatchRequest = isDownloadWatchRequest(request.operation, payload);
  const closesPairedTab = request.operation === "execute" && payload.action?.type === "browser_tab_control"
    && payload.action?.operation === "close_tab";
  const requiresPair = !openTabRequest && !verifyTabRequest && !tabMetadataReadbackRequest && !downloadWatchRequest;
  const usedGrants = state.usedGrants;
  let dispatched = false;
  const checkAlive = () => {
    if (record.cancelled || replyPort !== port) throw Error(dispatched
      ? "Stop was requested after a browser operation was dispatched; the page may have changed"
      : "Browser request cancelled before dispatch");
    if ((requiresPair && !paired && !(dispatched && closesPairedTab)) || request.expires_at_unix_ms <= Date.now()) throw Error(dispatched
      ? "Browser request expired after a browser operation was dispatched; the page may have changed"
      : requiresPair ? "Browser request is stale or unpaired" : "Browser request is stale");
  };
  try {
    checkAlive();
    if (downloadWatchRequest) {
      response.data = await handleDownloadWatch(request.operation, payload, state, checkAlive);
      checkAlive();
    } else if (openTabRequest) {
      response.data = await createApprovedTab(request, payload, state, checkAlive, () => { dispatched = true; });
    } else if (verifyTabRequest) {
      response.data = await verifyCreatedTab(request, payload, state, checkAlive);
    } else if (request.operation === "observe_work_session_window") {
      response.data = await readWorkSessionWindow(request, payload, checkAlive);
    } else if (tabMetadataReadbackRequest) {
      response.data = await readTabControlMetadata(payload);
      checkAlive();
    } else {
    const target = await binding();
    checkAlive();
    if (request.operation === "binding") response.data = target;
    else if (request.operation === "discover_interface") {
      const active = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
      checkAlive();
      if (active.length !== 1 || active[0].id !== target.tab_id) {
        response.data = { available: false, reason: "paired_tab_not_active" };
      } else {
        const captured = await dom(target, "discover", {});
        checkAlive();
        const targetAfter = await binding();
        const activeAfter = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
        if (!sameTarget(target, targetAfter)) {
          response.data = { available: false, reason: "document_changed_during_observation" };
        } else if (activeAfter.length !== 1 || activeAfter[0].id !== target.tab_id) {
          response.data = { available: false, reason: "active_tab_changed_during_observation" };
        } else {
          response.data = { ...captured, available: true, browser_target: target };
        }
      }
    }
    else if (request.operation === "prepare_activation") {
      if (!sameTarget(target, payload.browser_target)) throw Error("Paired document changed before control preparation");
      const active = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
      checkAlive();
      if (active.length !== 1 || active[0].id !== target.tab_id) throw Error("The paired tab must be active to prepare a control");
      const prepared = await dom(target, "prepare_activation", payload);
      checkAlive();
      const targetAfter = await binding();
      const activeAfter = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
      if (!sameTarget(target, targetAfter) || activeAfter.length !== 1 || activeAfter[0].id !== target.tab_id)
        throw Error("Browser document or active tab changed during control preparation");
      response.data = { ...prepared, browser_target: targetAfter };
    }
    else if (request.operation === "prepare_link") {
      if (!sameTarget(target, payload.browser_target)) throw Error("Paired document changed before link preparation");
      const active = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
      checkAlive();
      if (active.length !== 1 || active[0].id !== target.tab_id) throw Error("The paired tab must be active to prepare a link");
      const resolved = await dom(target, "resolve_link", payload);
      checkAlive();
      const targetAfter = await binding();
      const activeAfter = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
      if (!sameTarget(target, targetAfter) || activeAfter.length !== 1 || activeAfter[0].id !== target.tab_id)
        throw Error("Browser document or active tab changed during link preparation");
      response.data = { ...resolved, browser_target: targetAfter };
    }
    else if (request.operation === "prepare_search") {
      if (!sameTarget(target, payload.browser_target)) throw Error("Paired document changed before search preparation");
      const active = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
      checkAlive();
      if (active.length !== 1 || active[0].id !== target.tab_id) throw Error("The paired page must be active to prepare a search");
      const resolved = await dom(target, "resolve_search", payload);
      checkAlive();
      const after = await binding();
      const activeAfter = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
      if (!sameTarget(target, after) || activeAfter.length !== 1 || activeAfter[0].id !== target.tab_id)
        throw Error("The paired document changed during search preparation");
      response.data = { ...resolved, browser_target: after };
    }
    else if (request.operation === "prepare_tab_control") {
      if (!sameTarget(target, payload.browser_target)) throw Error("Paired tab changed before control preparation");
      if (!tabControlOperations.has(payload.operation)) throw Error("Unsupported browser tab control");
      const active = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
      checkAlive();
      if (active.length !== 1 || active[0].id !== target.tab_id) throw Error("The paired tab must be active to prepare a control");
      const before = await observeTabControlState(target, payload.operation);
      const after = expectedTabControlState(payload.operation, before);
      checkAlive();
      const targetAfter = await binding();
      const activeAfter = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
      if (!sameTarget(target, targetAfter) || activeAfter.length !== 1 || activeAfter[0].id !== target.tab_id)
        throw Error("Paired tab changed during control preparation");
      response.data = { browser_target: targetAfter, state: before, expected_state: after };
    }
    else if (request.operation === "prepare_scroll") {
      if (!sameTarget(target, payload.browser_target)) throw Error("Paired document changed before scroll preparation");
      const active = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
      checkAlive();
      if (active.length !== 1 || active[0].id !== target.tab_id) throw Error("The paired tab must be active to prepare a scroll");
      const position = await dom(target, "scroll_position", {});
      checkAlive();
      const targetAfter = await binding();
      const activeAfter = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
      if (!sameTarget(target, targetAfter) || activeAfter.length !== 1 || activeAfter[0].id !== target.tab_id)
        throw Error("Browser document or active tab changed during scroll preparation");
      response.data = { ...position, browser_target: targetAfter };
    }
    else if (request.operation === "reference") {
      const active = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
      checkAlive();
      if (active.length !== 1 || active[0].id !== target.tab_id) {
        response.data = { available: false, reason: "paired_tab_not_active" };
      } else {
        const captured = await dom(target, "reference", payload);
        checkAlive();
        const activeAfter = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
        if (activeAfter.length !== 1 || activeAfter[0].id !== target.tab_id) {
          response.data = { available: false, reason: "active_tab_changed_during_observation" };
        } else {
          response.data = { ...captured, available: true, browser_target: target };
        }
      }
    }
    else if (request.operation === "observe") {
      const condition = payload.condition || {};
      if (condition.kind === "url_equals") response.data = { url: target.url, browser_target: target };
      else if (condition.kind === "element_present") response.data = await dom(target, "observe", condition);
      else if (condition.kind === "browser_element_visibility") {
        if (!sameTarget(target, condition.target)) throw Error("Prepared browser visibility target is stale");
        const active = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
        checkAlive();
        if (active.length !== 1 || active[0].id !== target.tab_id) throw Error("The paired tab must be active for visibility verification");
        const observed = await dom(target, "observe", { condition });
        checkAlive();
        const targetAfter = await binding();
        const activeAfter = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
        if (!sameTarget(target, targetAfter) || activeAfter.length !== 1 || activeAfter[0].id !== target.tab_id)
          throw Error("Browser document or active tab changed during visibility readback");
        response.data = { ...observed, browser_target: targetAfter };
      }
      else if (condition.kind === "browser_control_value") {
        if (!sameTarget(target, condition.target)) throw Error("Prepared browser control target is stale");
        const active = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
        checkAlive();
        if (active.length !== 1 || active[0].id !== target.tab_id) throw Error("The paired tab must be active for control verification");
        const observed = await dom(target, "observe", condition);
        checkAlive();
        const targetAfter = await binding();
        const activeAfter = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
        if (!sameTarget(target, targetAfter) || activeAfter.length !== 1 || activeAfter[0].id !== target.tab_id)
          throw Error("Browser document or active tab changed during control readback");
        response.data = { ...observed, browser_target: targetAfter };
      }
      else if (condition.kind === "browser_field_value") {
        if (!sameTarget(target, condition.target)) throw Error("Prepared browser field target is stale");
        const active = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
        checkAlive();
        if (active.length !== 1 || active[0].id !== target.tab_id) throw Error("The paired tab must be active for field verification");
        const observed = await dom(target, "observe", condition);
        checkAlive();
        const targetAfter = await binding();
        const activeAfter = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
        if (!sameTarget(target, targetAfter) || activeAfter.length !== 1 || activeAfter[0].id !== target.tab_id)
          throw Error("Browser document or active tab changed during field readback");
        response.data = { ...observed, browser_target: targetAfter };
      }
      else if (condition.kind === "browser_select_value") {
        if (!sameTarget(target, condition.target)) throw Error("Prepared browser dropdown target is stale");
        const active = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
        checkAlive();
        if (active.length !== 1 || active[0].id !== target.tab_id) throw Error("The paired tab must be active for dropdown verification");
        const observed = await dom(target, "observe", condition);
        checkAlive();
        const targetAfter = await binding();
        const activeAfter = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
        if (!sameTarget(target, targetAfter) || activeAfter.length !== 1 || activeAfter[0].id !== target.tab_id)
          throw Error("Browser document or active tab changed during dropdown readback");
        response.data = { ...observed, browser_target: targetAfter };
      }
      else throw Error("Unsupported browser observation");
    } else if (["form_verify", "form_fence", "form_readback"].includes(request.operation)) {
      if (!sameTarget(target, payload.browser_target)) throw Error("Prepared form document changed");
      const active = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
      checkAlive();
      if (active.length !== 1 || active[0].id !== target.tab_id) throw Error("Focus the reviewed form in the paired tab");
      const observed = await dom(target, request.operation, payload);
      checkAlive();
      const targetAfter = await binding();
      const activeAfter = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
      if (!sameTarget(targetAfter, target) || activeAfter.length !== 1 || activeAfter[0].id !== target.tab_id)
        throw Error("The paired form changed during verification");
      response.data = { ...observed, browser_target: targetAfter };
    } else if (request.operation === "scroll_readback") {
      if (!sameTarget(target, payload.browser_target)) throw Error("Prepared browser scroll target is stale");
      const active = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
      checkAlive();
      if (active.length !== 1 || active[0].id !== target.tab_id) throw Error("The paired tab must be active for scroll verification");
      const observed = await dom(target, "observe", { kind: "browser_scroll_position" });
      checkAlive();
      const targetAfter = await binding();
      const activeAfter = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
      if (!sameTarget(target, targetAfter) || activeAfter.length !== 1 || activeAfter[0].id !== target.tab_id)
        throw Error("Browser document or active tab changed during scroll readback");
      response.data = { ...observed, browser_target: targetAfter };
    } else if (request.operation === "find_text_readback") {
      if (!sameTarget(target, payload.browser_target)) throw Error("Prepared browser text-search target is stale");
      if (typeof payload.query !== "string" || !payload.query.trim() || payload.query.length > 128
        || /[\u0000-\u001f\u007f]/.test(payload.query))
        throw Error("Browser text-search query is invalid");
      const active = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
      checkAlive();
      if (active.length !== 1 || active[0].id !== target.tab_id)
        throw Error("The paired tab must be active for text-search verification");
      const observed = await dom(target, "observe_find_text", { query: payload.query });
      checkAlive();
      const targetAfter = await binding();
      const activeAfter = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
      if (!sameTarget(target, targetAfter) || activeAfter.length !== 1 || activeAfter[0].id !== target.tab_id)
        throw Error("Browser document or active tab changed during text-search readback");
      response.data = { ...observed, browser_target: targetAfter };
    } else if (request.operation === "tab_control_readback") {
      if (!sameTarget(target, payload.browser_target)) throw Error("Prepared browser tab-control target is stale");
      if (!tabControlOperations.has(payload.operation)) throw Error("Unsupported browser tab control readback");
      const active = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
      checkAlive();
      if (active.length !== 1 || active[0].id !== target.tab_id) throw Error("The paired tab must be active for control verification");
      const observed = await observeTabControlState(target, payload.operation);
      checkAlive();
      const targetAfter = await binding();
      const activeAfter = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
      if (!sameTarget(target, targetAfter) || activeAfter.length !== 1 || activeAfter[0].id !== target.tab_id)
        throw Error("Paired tab changed during tab-control readback");
      response.data = { browser_target: targetAfter, state: observed };
    } else if (request.operation === "execute") {
      const action = payload.action || {}, grant = payload.capability || {};
      if (!sameTarget(target, payload.browser_target)) throw Error("Approved browser target is stale; prepare the action again");
      for (const [id, expiry] of usedGrants) if (expiry <= Date.now()) usedGrants.delete(id);
      const inspection = ["inspect_browser_page", "inspect_browser_form"].includes(action.type);
      const requiredOperations = inspection ? ["observe"] : action.type === "navigate_url"
        ? ["network", "control"]
        : action.type === "browser_tab_control" ? ["observe", "control"]
        : action.type === "find_browser_text" ? ["observe", "control"]
        : action.type === "set_browser_control" || action.type === "fill_browser_field" || action.type === "fill_browser_form" || action.type === "select_browser_option" || action.type === "follow_browser_link" || action.type === "scroll_browser_page" || action.type === "activate_browser_control" || action.type === "search_browser_page"
          ? ["observe", "control", "network"]
          : [];
      if (grant.domain !== "browser" || grant.policy_version !== 2 || grant.remaining_uses !== 0 || grant.revoked || !grant.id
        || !Number.isFinite(Date.parse(grant.expires_at)) || Date.parse(grant.expires_at) <= Date.now()
        || grant.resource?.kind !== "browser_origin" || grant.resource.origin !== target.origin || usedGrants.has(grant.id)
        || requiredOperations.length === 0 || requiredOperations.some(operation => !grant.operations?.includes(operation))
        || ((inspection || action.type === "fill_browser_form") && grant.operations?.length !== requiredOperations.length))
        throw Error("Browser capability does not match this session");
      let destination;
      let preparedLinkUrl;
      if (action.type === "navigate_url") {
        destination = new URL(action.url);
        if (destination.origin !== target.origin || !["http:", "https:"].includes(destination.protocol) || destination.username || destination.password)
          throw Error("Pair a tab on the destination origin before navigating");
        if (action.new_tab) throw Error("Open and pair the new tab first");
      } else if (action.type === "search_browser_page") {
        destination = new URL(payload.browser_search_url);
        if (destination.origin !== target.origin || !["http:", "https:"].includes(destination.protocol)
          || destination.username || destination.password || destination.hash || destination.href.length > 4096)
          throw Error("The prepared search destination is invalid");
        const active = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
        checkAlive();
        if (active.length !== 1 || active[0].id !== target.tab_id) throw Error("The paired search page is no longer active");
        const current = await dom(target, "resolve_search", { selector: action.selector, query: action.query });
        if (current.url !== destination.href) throw Error("The search form changed after approval");
      } else if (action.type === "follow_browser_link") {
        preparedLinkUrl = new URL(payload.browser_link_url);
        if (preparedLinkUrl.href.length > 4096 || preparedLinkUrl.origin !== target.origin || !["http:", "https:"].includes(preparedLinkUrl.protocol)
          || preparedLinkUrl.username || preparedLinkUrl.password || preparedLinkUrl.search || preparedLinkUrl.hash
          || preparedLinkUrl.href === target.url)
          throw Error("Prepared link differs from the approved same-origin destination");
      } else if (inspection || action.type === "fill_browser_form" || action.type === "set_browser_control" || action.type === "fill_browser_field" || action.type === "select_browser_option" || action.type === "scroll_browser_page" || action.type === "browser_tab_control" || action.type === "find_browser_text" || action.type === "activate_browser_control") {
        const active = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
        checkAlive();
        if (active.length !== 1 || active[0].id !== target.tab_id) throw Error("The paired tab must be active before changing a control");
      }
      usedGrants.set(grant.id, Date.parse(grant.expires_at));
      if (!sameTarget(await binding(), target)) throw Error("Browser target changed before dispatch");
      checkAlive();
      if (action.type === "fill_browser_form") {
        await dom(target, "form_fence", { snapshot_id: action.snapshot_id, field_ids: action.answers?.map(answer => answer.field_id) });
        checkAlive();
        const active = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
        if (active.length !== 1 || active[0].id !== target.tab_id || !sameTarget(await binding(), target))
          throw Error("Paired form lost focus before entry");
        checkAlive();
      }
      dispatched = !inspection && action.type !== "browser_tab_control";
      if (action.type === "inspect_browser_form" || action.type === "fill_browser_form") {
        const observed = await dom(target, inspection ? "form_inspect" : "form_fill", action);
        checkAlive();
        const targetAfter = await binding();
        const activeAfter = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
        if (!sameTarget(targetAfter, target) || activeAfter.length !== 1 || activeAfter[0].id !== target.tab_id)
          throw Error("The paired document changed while working on the form");
        response.data = { ...observed, browser_target: targetAfter };
      } else if (action.type === "inspect_browser_page") {
        const reference = await dom(target, "reference", { include_page_text: true, reference_kind: "page" });
        const discovered = await dom(target, "discover", {});
        checkAlive();
        const targetAfter = await binding();
        const activeAfter = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
        if (!sameTarget(target, targetAfter) || activeAfter.length !== 1 || activeAfter[0].id !== target.tab_id)
          throw Error("The paired document changed during inspection");
        const observation = { ...reference, visible_controls: discovered.controls, truncated: discovered.truncated };
        if (new TextEncoder().encode(JSON.stringify(observation)).length > 32768)
          throw Error("The paired page snapshot exceeds its 32 KiB bound");
        response.data = { observation, browser_target: targetAfter };
      } else if (action.type === "find_browser_text") {
        if (typeof action.query !== "string" || !action.query.trim() || action.query.length > 128
          || /[\u0000-\u001f\u007f]/.test(action.query))
          throw Error("Browser text-search query is invalid");
        const result = await dom(target, "find_text", { query: action.query });
        checkAlive();
        const targetAfter = await binding();
        const activeAfter = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
        if (!sameTarget(target, targetAfter) || activeAfter.length !== 1 || activeAfter[0].id !== target.tab_id)
          throw Error("Browser document or active tab changed during text search");
        response.data = { found: result.found === true, browser_target: targetAfter };
      } else if (action.type === "activate_browser_control") {
        const activated = await dom(target, "activate_control", { action, activation_anchor: payload.browser_activation_anchor });
        checkAlive();
        const targetAfter = await binding();
        const activeAfter = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
        if (!sameTarget(target, targetAfter) || activeAfter.length !== 1 || activeAfter[0].id !== target.tab_id)
          throw Error("Browser document or active tab changed after control activation; website effects are unverified");
        response.data = { ...activated, browser_target: targetAfter };
      } else if (action.type === "navigate_url" || action.type === "search_browser_page") {
        await chrome.tabs.update(target.tab_id, { url: destination.href });
        checkAlive();
        const resultTarget = await waitForNavigation(target.tab_id, destination.href, target, checkAlive);
        response.data = { browser_target: resultTarget };
      } else if (action.type === "follow_browser_link") {
        await dom(target, "click_link", { selector: action.selector, url: preparedLinkUrl.href });
        checkAlive();
        const resultTarget = await waitForNavigation(target.tab_id, preparedLinkUrl.href, target, checkAlive);
        const activeAfter = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
        if (activeAfter.length !== 1 || activeAfter[0].id !== target.tab_id)
          throw Error("The paired tab lost focus during link navigation");
        response.data = { browser_target: resultTarget };
      } else if (action.type === "scroll_browser_page") {
        const startY = Number(payload.browser_scroll_start_y);
        if (!Number.isFinite(startY) || startY < 0 || startY > 10_000_000
          || !["up", "down"].includes(action.direction)
          || !Number.isInteger(action.pixels) || action.pixels < 100 || action.pixels > 1000)
          throw Error("Prepared browser scroll parameters are invalid");
        const changed = await dom(target, "scroll_page", {
          direction: action.direction,
          pixels: action.pixels,
          start_y: startY,
        });
        checkAlive();
        const targetAfter = await binding();
        const activeAfter = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
        if (!sameTarget(target, targetAfter) || activeAfter.length !== 1 || activeAfter[0].id !== target.tab_id)
          throw Error("Browser document or active tab changed while scrolling");
        response.data = { ...changed, browser_target: targetAfter };
      } else if (action.type === "browser_tab_control") {
        const operation = action.operation;
        if (!tabControlOperations.has(operation)) throw Error("Unsupported browser tab control");
        const before = payload.browser_tab_control_before;
        const current = await observeTabControlState(target, operation);
        if (!before || JSON.stringify(current) !== JSON.stringify(before))
          throw Error("Browser tab state changed after preparation; prepare the action again");
        const expected = expectedTabControlState(operation, before);
        if (!sameTarget(await binding(), target)) throw Error("Browser target changed before dispatch");
        checkAlive();
        dispatched = true;
        if (operation === "zoom_in" || operation === "reset_zoom") {
          await chrome.tabs.setZoom(target.tab_id, expected.factor);
        } else if (operation === "mute" || operation === "unmute") {
          await chrome.tabs.update(target.tab_id, { muted: expected.muted });
        } else if (operation === "reload") {
          await chrome.tabs.reload(target.tab_id);
        } else if (operation === "go_back") {
          await chrome.tabs.goBack(target.tab_id);
        } else if (operation === "go_forward") {
          await chrome.tabs.goForward(target.tab_id);
        } else if (operation === "close_tab") {
          await chrome.tabs.remove(target.tab_id);
        } else if (operation === "bookmark_page") {
          const matches = await chrome.bookmarks.search({ url: target.url });
          if (!matches.some(item => item.url === target.url)) {
            const tab = await chrome.tabs.get(target.tab_id);
            const title = typeof tab.title === "string" && tab.title.trim()
              ? tab.title.trim().slice(0, 256) : new URL(target.url).hostname;
            const created = await chrome.bookmarks.create({ title, url: target.url });
            if (!created || created.url !== target.url)
              throw Error("Chrome did not create the prepared page bookmark");
          }
        } else if (operation === "reopen_last_closed_tab") {
          const sessionId = before?.session_id;
          const recentlyClosed = await chrome.sessions.getRecentlyClosed({ maxResults: 1 });
          if (typeof sessionId !== "string" || recentlyClosed[0]?.tab?.sessionId !== sessionId)
            throw Error("The most recently closed tab changed after preparation");
          const restored = await chrome.sessions.restore(sessionId);
          const restoredTab = restored?.tab;
          if (!restoredTab || !Number.isSafeInteger(restoredTab.id) || restoredTab.id < 0
            || !Number.isSafeInteger(restoredTab.windowId) || restoredTab.windowId < 0)
            throw Error("Chrome restored a window or returned no verifiable tab identity");
          const activated = await chrome.tabs.update(restoredTab.id, { active: true });
          if (!activated || activated.id !== restoredTab.id || activated.windowId !== restoredTab.windowId)
            throw Error("Chrome restored the tab but did not activate its verified identity");
          response.data = {
            session_id: sessionId,
            tab_id: restoredTab.id,
            window_id: restoredTab.windowId,
          };
        } else if (tabSwitchControlOperations.has(operation)) {
          const activated = await chrome.tabs.update(expected.tab_id, { active: true });
          if (!activated || activated.id !== expected.tab_id || activated.windowId !== expected.window_id)
            throw Error("Chrome did not activate the prepared adjacent tab");
        } else if (operation === "scroll_to_top") {
          const result = await dom(target, "scroll_to_top", {
            start_x: before.scroll_x,
            start_y: before.scroll_y,
          });
          if (!Number.isFinite(result.scroll_x) || !Number.isFinite(result.scroll_y)
            || Math.abs(result.scroll_x - expected.scroll_x) > 1 || result.scroll_y > 1)
            throw Error("The paired page did not reach the top during scrolling");
        } else {
          await chrome.windows.update(target.window_id, {
            state: expected.fullscreen ? "fullscreen" : "normal",
          });
        }
        checkAlive();
        if (navigationTabControlOperations.has(operation)) {
          const generation = await waitForTabNavigation(target, expected.navigation_generation, checkAlive);
          response.data = { navigation_generation: generation };
        } else if (operation === "close_tab") {
          await waitForTabClose(target, checkAlive);
          response.data = { tab_id: target.tab_id, window_id: target.window_id };
        } else if (operation === "reopen_last_closed_tab") {
          // The restored tab identity is returned by sessions.restore and is
          // independently checked by the metadata-only observer.
        } else if (tabSwitchControlOperations.has(operation)) {
          const active = await chrome.tabs.query({ active: true, windowId: target.window_id });
          if (active.length !== 1 || active[0].id !== expected.tab_id)
            throw Error("Chrome did not activate the prepared adjacent tab");
          response.data = { tab_id: expected.tab_id, window_id: expected.window_id };
        } else {
          const targetAfter = await binding();
          const activeAfter = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
          if (!sameTarget(target, targetAfter) || activeAfter.length !== 1 || activeAfter[0].id !== target.tab_id)
            throw Error("Paired tab changed while applying the tab control");
          response.data = { browser_target: targetAfter, expected_state: expected };
        }
      } else {
        const operation = action.type === "set_browser_control" ? "set_control"
          : action.type === "fill_browser_field" ? "set_text" : "select_option";
        const changed = await dom(target, operation, action);
        checkAlive();
        const targetAfter = await binding();
        if (!sameTarget(target, targetAfter)) throw Error("Browser document changed while changing the control");
        const activeAfter = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
        if (activeAfter.length !== 1 || activeAfter[0].id !== target.tab_id) throw Error("The paired tab lost focus during the control change");
        response.data = { ...changed, browser_target: targetAfter };
      }
    } else throw Error("Unknown browser operation");
    }
    checkAlive();
    response.success = true;
  } catch (error) { response.error = String(error.message || error).slice(0, 4000); }
  if (request.operation === "execute") response.effect_state = dispatched ? "dispatched" : "not_dispatched";
  if (replyPort === port) replyPort.postMessage(response);
}

function tabDestination(url) {
  if (typeof url !== "string" || url.length > 4096) throw Error("Browser URL exceeds its bound");
  const destination = new URL(url);
  const internalPage = allowedChromeInternalPages.has(url);
  if (destination.href !== url || destination.username || destination.password
    || (internalPage
      ? destination.protocol !== "chrome:"
      : destination.protocol !== "https:" || !destination.hostname.includes(".")
        || /(?:^|\.)(?:localhost|local|internal)$/.test(destination.hostname)
        || /^\d{1,3}(?:\.\d{1,3}){3}$/.test(destination.hostname) || destination.hostname.includes(":")))
    throw Error("Only a public HTTPS address or fixed local Chrome page can be opened");
  return destination;
}

function validateApprovedTab(action, grant, usedGrants) {
  if (action.type !== "open_browser_tab" || action.application !== "com.google.Chrome")
    throw Error("Only an explicit Chrome new-tab action is supported");
  if (action.new_window !== undefined && typeof action.new_window !== "boolean")
    throw Error("Chrome window placement must be an explicit boolean");
  const destination = tabDestination(action.url);
  const internalPage = allowedChromeInternalPages.has(action.url);
  const origin = internalPage ? action.url : destination.origin;
  const required = internalPage ? ["control"] : ["control", "network"];
  if (!grant || grant.domain !== "browser" || grant.policy_version !== 2 || grant.remaining_uses !== 0 || grant.revoked || !grant.id
    || !Number.isFinite(Date.parse(grant.expires_at)) || Date.parse(grant.expires_at) <= Date.now()
    || grant.resource?.kind !== "browser_origin" || grant.resource.origin !== origin
    || usedGrants.has(grant.id) || required.some(operation => !grant.operations?.includes(operation)))
    throw Error("Browser capability does not match the approved Chrome destination");
  for (const operation of grant.operations) if (!required.includes(operation))
    throw Error("Browser capability exceeds the Chrome navigation contract");
  usedGrants.set(grant.id, Date.parse(grant.expires_at));
  return destination;
}

async function createApprovedTab(request, payload, state, checkAlive, markDispatched) {
  const grant = payload.capability || {};
  const destination = validateApprovedTab(payload.action || {}, grant, state.usedGrants);
  if (state.openedTabs.size >= 256) {
    for (const [id, item] of state.openedTabs) if (item.expiresAt <= Date.now()) state.openedTabs.delete(id);
    if (state.openedTabs.size >= 256) throw Error("Open-tab verification capacity is full; no tab was created");
  }
  checkAlive();
  const started = performance.now();
  markDispatched();
  const newWindow = payload.action.new_window === true;
  let created;
  if (newWindow) {
    const window = await chrome.windows.create({ url: destination.href, focused: true, incognito: false, type: "normal" });
    checkAlive();
    if (!Number.isSafeInteger(window?.id) || window.id <= 0 || !Array.isArray(window.tabs) || window.tabs.length !== 1
      || window.tabs[0]?.windowId !== window.id)
      throw Error("Chrome accepted the request but did not return a verifiable new window and tab");
    created = window.tabs[0];
  } else {
    created = await chrome.tabs.create({ url: destination.href, active: true });
  }
  checkAlive();
  if (!Number.isSafeInteger(created?.id) || created.id <= 0 || !Number.isSafeInteger(created?.windowId) || created.windowId <= 0)
    throw Error("Chrome accepted the request but did not return a verifiable tab identity");
  const createdAddress = created.pendingUrl || created.url;
  if (createdAddress && createdAddress !== destination.href)
    throw Error("Chrome created the tab at a different address; no retry was attempted");
  state.openedTabs.set(request.request_id, {
    tabId: created.id,
    windowId: created.windowId,
    newWindow,
    url: destination.href,
    createdAt: Date.now(),
    expiresAt: Math.min(Date.parse(grant.expires_at), request.expires_at_unix_ms),
  });
  return { binding_id: request.request_id, dispatch_ms: Math.max(0, Math.round(performance.now() - started)) };
}

async function verifyCreatedTab(request, payload, state, checkAlive) {
  const id = payload.binding_id;
  const expectedUrl = payload.url;
  if (typeof id !== "string" || !/^[0-9a-f-]{36}$/i.test(id))
    throw Error("Open-tab verification identity is invalid");
  const record = state.openedTabs.get(id);
  if (!record || record.expiresAt <= Date.now() || record.url !== expectedUrl || record.newWindow !== (payload.new_window === true))
    throw Error("The created-tab receipt is stale or does not match the requested URL");
  // Consume this readback before querying Chrome. A failure must never turn
  // into a second navigation or an unbounded inspection retry.
  state.openedTabs.delete(id);
  checkAlive();
  if (record.newWindow) {
    const window = await chrome.windows.get(record.windowId, { populate: false });
    checkAlive();
    if (window.id !== record.windowId || window.type !== "normal" || window.incognito)
      throw Error("The created Chrome window identity changed before verification");
  }
  const tab = await chrome.tabs.get(record.tabId);
  checkAlive();
  if (tab.id !== record.tabId || tab.windowId !== record.windowId)
    throw Error("The created tab identity changed before address verification");
  const observedUrl = tab.pendingUrl || tab.url;
  if (typeof observedUrl !== "string" || !observedUrl)
    throw Error("Chrome did not expose the new tab address; the action remains unverified");
  if (observedUrl !== record.url)
    throw Error("The created tab address differs from the approved URL; no retry was attempted");
  return {
    binding_id: id,
    tab_id: tab.id,
    window_id: tab.windowId,
    url: observedUrl,
    new_tab: true,
    new_window: record.newWindow,
    navigation_verified_ms: Math.max(0, Date.now() - record.createdAt),
  };
}

async function waitForNavigation(tabId, expected, previous, checkAlive) {
  const end = Date.now() + 15000;
  let navigationStarted = false;
  while (Date.now() < end) {
    checkAlive();
    const tab = await chrome.tabs.get(tabId);
    checkAlive();
    if (tab.url !== previous.url) navigationStarted = true;
    if (tab.status === "complete") {
      if (tab.url !== expected && navigationStarted)
        throw Error("Navigation redirected away from the approved URL");
      if (tab.url === expected) {
        try {
          const observed = await binding();
          if (observed.url === expected
            && (observed.document_id !== previous.document_id || observed.url !== previous.url)) return observed;
        } catch (_) {
          checkAlive();
        }
      }
    }
    await new Promise(resolve => setTimeout(resolve, 100));
  }
  throw Error("Navigation timed out");
}

async function dom(target, operation, payload) {
  const results = await chrome.scripting.executeScript({ target: { tabId: target.tab_id, documentIds: [target.document_id] }, world: "ISOLATED", func: pageOperation, args: [target.origin, operation, payload] });
  if (results.length !== 1 || results[0].documentId !== target.document_id || !results[0].result) throw Error("Page did not provide a structured result");
  if (results[0].result.error) throw Error(results[0].result.error);
  return results[0].result;
}

export async function pageOperation(origin, operation, payload) {
  try {
    if (location.origin !== origin) throw Error("Page origin changed");
    const safe = e => !e.matches('input[type="password"],input[type="file"],input[autocomplete*="cc-"],input[autocomplete*="password"],input[autocomplete="one-time-code"]')
      && !e.closest('[data-sage-private],[hidden],[aria-hidden="true"],script,style,noscript,template');
    const clip = (value, limit) => Array.from(String(value || "").replace(/\s+/g, " ").trim()).slice(0, limit).join("");
    const optionText = option => String(option.label || option.textContent || "").replace(/\s+/g, " ").trim();
    const visible = e => e.getClientRects().length > 0;
    const roleFor = e => {
      const explicit = (e.getAttribute("role") || "").trim().split(/\s+/)[0];
      if (explicit) return explicit;
      const tag = e.tagName.toLowerCase();
      const type = (e.getAttribute("type") || "text").toLowerCase();
      if (tag === "button" || (tag === "input" && ["button", "submit", "reset", "image"].includes(type))) return "button";
      if (tag === "a" && e.getAttribute("href") !== null) return "link";
      if (tag === "input" && type === "checkbox") return "checkbox";
      if (tag === "input" && type === "radio") return "radio";
      if (tag === "input" && type === "range") return "slider";
      if (tag === "select") return "combobox";
      if (tag === "dialog") return "dialog";
      if (/^h[1-6]$/.test(tag)) return "heading";
      if (tag === "textarea" || (tag === "input" && !["hidden", "password", "checkbox", "radio", "range", "button", "submit", "reset", "image", "file"].includes(type))) return "textbox";
      if (e.isContentEditable || e.getAttribute("contenteditable") === "true") return "textbox";
      return "";
    };
    const kindFor = (e, role) => {
      const tag = e.tagName.toLowerCase();
      const type = (e.getAttribute("type") || "text").toLowerCase();
      if (role === "button") return "button";
      if (role === "link") return "link";
      if (role === "checkbox") return "checkbox";
      if (role === "switch") return "switch";
      if (role === "slider") return "slider";
      if (role === "radio") return "radio";
      if (role === "tab") return "tab";
      if (role === "menuitem" || role.startsWith("menuitem")) return "menuitem";
      if (role === "combobox" || role === "listbox" || tag === "select") return "select";
      if (role === "textbox" || role === "searchbox" || tag === "textarea" || (tag === "input" && !["hidden", "password", "checkbox", "radio", "range", "button", "submit", "reset", "image", "file"].includes(type))) return "textbox";
      return "";
    };
    const boundedText = (root, include = () => true) => {
      const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
      const parts = []; let size = 0; let nodes = 0;
      while (size < 240 && nodes < 32) {
        const node = walker.nextNode();
        if (!node) break;
        nodes++;
        const parent = node.parentElement;
        if (!parent || !safe(parent) || !visible(parent) || !include(parent)) continue;
        const style = getComputedStyle(parent);
        if (style.display === "none" || style.visibility === "hidden") continue;
        const text = clip(node.nodeValue, 240 - size);
        if (!text) continue;
        parts.push(text); size += text.length + 1;
      }
      return clip(parts.join(" "), 160);
    };
    const labelFor = (e, role) => {
      const direct = clip(e.getAttribute("aria-label") || e.getAttribute("title"), 160);
      if (direct) return direct;
      const associated = e.labels?.[0];
      if (associated && safe(associated) && visible(associated)) return boundedText(associated);
      // Never inspect editable text: a contenteditable element may contain
      // what the user is currently typing.
      if (role === "textbox" || e.isContentEditable || e.getAttribute("contenteditable") === "true") return "";
      return boundedText(e);
    };
    const isSensitiveLabel = value => /\b(?:password|passcode|secret|token|api[_ -]?key|authorization|credit card|card number|security code|verification code|social security)\b/i.test(value);
    const textFor = (element, role) => {
      const tag = element.tagName.toLowerCase();
      const type = (element.getAttribute("type") || "text").toLowerCase();
      if (element.isContentEditable || element.getAttribute("contenteditable") === "true") {
        if (element.childElementCount !== 0) throw Error("Rich editable regions are not supported");
        return element.textContent || "";
      }
      if (tag === "textarea" || (tag === "input" && ["text", "search", "email", "url", "tel"].includes(type)))
        return element.value;
      throw Error(`Unsupported ${role} field type`);
    };
    const textDigest = async value => {
      const bytes = new TextEncoder().encode(value);
      const hash = await crypto.subtle.digest("SHA-256", bytes);
      return [...new Uint8Array(hash)].map(byte => byte.toString(16).padStart(2, "0")).join("");
    };
    const ancestorNames = e => {
      const names = [];
      let parent = e.parentElement;
      while (parent && names.length < 2) {
        if (!safe(parent)) break;
        const role = roleFor(parent);
        const landmark = ["main", "nav", "header", "footer", "aside", "section"].includes(parent.tagName.toLowerCase());
        const name = clip(parent.getAttribute("aria-label") || parent.getAttribute("title"), 64);
        if (name && (role || landmark)) names.push(name);
        parent = parent.parentElement;
      }
      return names.reverse();
    };
    const visiblePageText = () => {
      const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
      const parts = []; let size = 0; let nodes = 0;
      while (size < 8000 && nodes < 600) {
        const node = walker.nextNode();
        if (!node) break;
        nodes++;
        const parent = node.parentElement;
        if (!parent || !safe(parent) || !visible(parent)) continue;
        const style = getComputedStyle(parent);
        if (style.display === "none" || style.visibility === "hidden") continue;
        const text = String(node.nodeValue || "").replace(/\s+/g, " ").trim();
        if (!text) continue;
        const clipped = text.slice(0, Math.max(0, 8000 - size));
        parts.push(clipped); size += clipped.length + 1;
      }
      return parts.join("\n").slice(0, 8000);
    };
    const guidanceKey = Symbol.for("sage.browser.guidance.overlay.v1");
    const clearGuidance = () => {
      try { globalThis[guidanceKey]?.cleanup?.(); } catch (_) {}
    };
    const guidanceVisible = element => {
      if (!visible(element)) return false;
      const style = getComputedStyle(element);
      return style.display !== "none" && !["hidden", "collapse"].includes(style.visibility) && Number(style.opacity) !== 0;
    };
    const guidanceCandidates = query => {
      if (typeof query !== "string" || query.length === 0 || query.length > 128
        || /[\u0000-\u001f\u007f]/.test(query))
        return { matches: [], reason: "The requested location hint is invalid." };
      const terms = query.toLocaleLowerCase().trim().split(/\s+/).filter(Boolean);
      if (terms.length === 0 || terms.length > 6
        || terms.some(term => !/^[\p{L}\p{N}]+$/u.test(term)))
        return { matches: [], reason: "The requested location hint is invalid." };
      const source = document.querySelectorAll("button,input,textarea,a,select,[role],[contenteditable='true']");
      if (source.length > 500)
        return { matches: [], reason: "The page has too many controls to ground a unique target." };
      const tokenize = value => String(value || "").toLocaleLowerCase().match(/[\p{L}\p{N}]+/gu) || [];
      const matches = [];
      for (const element of source) {
        if (!safe(element) || !guidanceVisible(element) || element.isConnected === false) continue;
        const role = roleFor(element), kind = kindFor(element, role);
        if (!kind) continue;
        const label = labelFor(element, role);
        if (!label || isSensitiveLabel(label)) continue;
        const available = tokenize([label, ...ancestorNames(element)].join(" "));
        const matchesTerm = term => available.some(candidate => candidate === term
          || (term.length >= 4 && candidate.startsWith(term))
          || (candidate.length >= 4 && term.startsWith(candidate)));
        if (!terms.every(matchesTerm)) continue;
        const rect = element.getBoundingClientRect();
        if (![rect.left, rect.top, rect.right, rect.bottom].every(Number.isFinite)) continue;
        const left = Math.max(0, rect.left), top = Math.max(0, rect.top);
        const right = Math.min(window.innerWidth, rect.right), bottom = Math.min(window.innerHeight, rect.bottom);
        if (right <= left || bottom <= top) continue;
        const foreground = document.elementFromPoint((left + right) / 2, (top + bottom) / 2);
        if (!foreground || (foreground !== element && !element.contains(foreground))) continue;
        matches.push({ element, role, label });
      }
      return { matches };
    };
    const showGuidance = query => {
      clearGuidance();
      if (document.activeElement && !safe(document.activeElement))
        return { status: "unavailable", reason: "Visual guidance is disabled while a secure or private field has focus." };
      const grounded = guidanceCandidates(query);
      if (grounded.reason) return { status: "unavailable", reason: grounded.reason };
      if (grounded.matches.length !== 1)
        return { status: "unavailable", reason: "No unique visible page control matched the requested location." };
      const { element, role, label } = grounded.matches[0];
      const expectedURL = location.href;
      const host = document.createElement("div");
      host.setAttribute("aria-hidden", "true");
      host.style.cssText = "all:initial!important;position:fixed!important;inset:0!important;z-index:2147483647!important;pointer-events:none!important;contain:strict!important;";
      const shadow = host.attachShadow({ mode: "closed" });
      const style = document.createElement("style");
      style.textContent = `
        :host { all: initial; position: fixed; inset: 0; z-index: 2147483647; pointer-events: none; contain: strict; }
        .box { position: absolute; box-sizing: border-box; border: 3px solid #59d9d4; border-radius: 8px; background: rgba(89,217,212,.08); box-shadow: 0 0 12px rgba(89,217,212,.65); }
        .badge { position: absolute; box-sizing: border-box; padding: 5px 9px; border-radius: 999px; background: #59d9d4; color: #0f3338; font: 600 12px/18px system-ui,sans-serif; white-space: nowrap; max-width: calc(100vw - 16px); overflow: hidden; text-overflow: ellipsis; }
        @media (forced-colors: active) { .box { border-color: Highlight; background: transparent; box-shadow: none; } .badge { background: Highlight; color: HighlightText; forced-color-adjust: none; } }
      `;
      const box = document.createElement("div");
      box.className = "box";
      const badge = document.createElement("div");
      badge.className = "badge";
      badge.textContent = label.slice(0, 128);
      shadow.append(style, box, badge);
      document.documentElement.appendChild(host);
      let disposed = false, animation = 0, expiry = 0, poll = 0;
      let mutationObserver = null, resizeObserver = null;
      const cleanup = () => {
        if (disposed) return;
        disposed = true;
        if (animation) window.cancelAnimationFrame(animation);
        if (expiry) clearTimeout(expiry);
        if (poll) clearInterval(poll);
        window.removeEventListener("scroll", onScroll, true);
        window.removeEventListener("resize", onResize, true);
        window.removeEventListener("hashchange", cleanup, true);
        window.removeEventListener("popstate", cleanup, true);
        window.removeEventListener("blur", cleanup, true);
        document.removeEventListener("visibilitychange", onVisibility);
        document.removeEventListener("focusin", onFocus, true);
        mutationObserver?.disconnect();
        resizeObserver?.disconnect();
        host.remove();
        if (globalThis[guidanceKey]?.cleanup === cleanup) delete globalThis[guidanceKey];
      };
      const update = () => {
        if (disposed) return false;
        if (location.href !== expectedURL || document.visibilityState === "hidden"
          || element.isConnected === false || !safe(element) || !guidanceVisible(element)
          || (document.activeElement && !safe(document.activeElement))
          || roleFor(element) !== role || labelFor(element, role) !== label) {
          cleanup();
          return false;
        }
        const current = guidanceCandidates(query);
        if (current.reason || current.matches.length !== 1 || current.matches[0].element !== element) {
          cleanup();
          return false;
        }
        const rect = element.getBoundingClientRect();
        const left = Math.max(0, rect.left), top = Math.max(0, rect.top);
        const right = Math.min(window.innerWidth, rect.right), bottom = Math.min(window.innerHeight, rect.bottom);
        if (![left, top, right, bottom].every(Number.isFinite) || right <= left || bottom <= top) {
          cleanup();
          return false;
        }
        const foreground = document.elementFromPoint((left + right) / 2, (top + bottom) / 2);
        if (!foreground || (foreground !== element && !element.contains(foreground))) {
          cleanup();
          return false;
        }
        box.style.left = `${left}px`;
        box.style.top = `${top}px`;
        box.style.width = `${right - left}px`;
        box.style.height = `${bottom - top}px`;
        const badgeRect = badge.getBoundingClientRect();
        const badgeWidth = Math.min(window.innerWidth - 16, Math.max(64, badgeRect.width));
        const badgeHeight = Math.max(24, badgeRect.height);
        const badgeLeft = Math.max(8, Math.min(left, window.innerWidth - badgeWidth - 8));
        const above = top >= badgeHeight + 8;
        badge.style.left = `${badgeLeft}px`;
        badge.style.top = `${above ? top - badgeHeight - 6 : Math.min(window.innerHeight - badgeHeight - 8, bottom + 6)}px`;
        return true;
      };
      const schedule = () => {
        if (disposed || animation) return;
        animation = window.requestAnimationFrame(() => {
          animation = 0;
          update();
        });
      };
      const onScroll = () => schedule();
      const onResize = () => schedule();
      const onVisibility = () => { if (document.visibilityState === "hidden") cleanup(); };
      const onFocus = () => schedule();
      if (!update()) return { status: "unavailable", reason: "The page control changed before it could be highlighted." };
      window.addEventListener("scroll", onScroll, true);
      window.addEventListener("resize", onResize, true);
      window.addEventListener("hashchange", cleanup, true);
      window.addEventListener("popstate", cleanup, true);
      window.addEventListener("blur", cleanup, true);
      document.addEventListener("visibilitychange", onVisibility);
      document.addEventListener("focusin", onFocus, true);
      if (typeof MutationObserver === "function") {
        mutationObserver = new MutationObserver(() => schedule());
        mutationObserver.observe(document.documentElement, {
          subtree: true, childList: true, characterData: true,
          attributes: true, attributeFilter: ["aria-label", "title", "role", "class", "style", "hidden", "disabled", "aria-hidden", "data-sage-private", "type", "autocomplete"],
        });
      }
      if (typeof ResizeObserver === "function") {
        resizeObserver = new ResizeObserver(() => schedule());
        resizeObserver.observe(element);
        resizeObserver.observe(document.documentElement);
      }
      expiry = setTimeout(cleanup, 12_000);
      poll = setInterval(() => update(), 250);
      globalThis[guidanceKey] = { cleanup, validate: update };
      return { status: "shown", target_label: label, target_role: role, expires_in_ms: 12_000, coordinate_space: "browser_viewport_css_pixels" };
    };
    // Filter by a fixed semantic role before imposing the inspection bound.
    // A large page with many links must not make its one search field unusable.
    const roleQuery = role => ({
      textbox: 'input,textarea,[role="textbox"],[contenteditable="true"]',
      searchbox: 'input,[role="searchbox"]',
      combobox: 'input,select,[role="combobox"]',
      button: 'button,input[type="submit"],input[type="button"],input[type="reset"],input[type="image"],[role="button"]',
      link: 'a,[role="link"]',
      checkbox: 'input[type="checkbox"],[role="checkbox"]',
      radio: 'input[type="radio"],[role="radio"]',
      switch: '[role="switch"]',
      tab: '[role="tab"]',
      menuitem: '[role="menuitem"]',
    })[String(role || "").toLowerCase()] || 'button,input,textarea,a,select,dialog,h1,h2,h3,h4,h5,h6,[role],[contenteditable="true"]';
    const candidates = selector => {
      if (!selector || !Object.values(selector).some(v => typeof v === "string" && v.length)) throw Error("Explicit selector required");
      const source = selector.browser_selector ? document.querySelectorAll(selector.browser_selector) : document.querySelectorAll(roleQuery(selector.role));
      if (source.length > 500) throw Error("Selector is too broad");
      return [...source].filter(e => {
        if (!visible(e) || !safe(e)) return false;
        const role = roleFor(e), label = labelFor(e, role);
        return !isSensitiveLabel(label)
          && (!selector.automation_id || e.id === selector.automation_id)
          && (!selector.label || label === selector.label)
          && (!selector.role || role.toLowerCase() === selector.role.toLowerCase());
      });
    };
    const activationKey = Symbol.for("sage.browser.prepared.activation.v1");
    const semanticSelector = (selector, roles) => {
      if (!selector || typeof selector !== "object" || Array.isArray(selector)
        || Object.keys(selector).some(key => !["role", "label", "automation_id", "browser_selector"].includes(key))
        || !roles.includes(selector.role) || typeof selector.label !== "string"
        || !selector.label || selector.label.length > 160 || /[\u0000-\u001f\u007f]/.test(selector.label)
        || selector.label !== selector.label.replace(/\s+/g, " ").trim()
        || selector.automation_id != null || selector.browser_selector != null || isSensitiveLabel(selector.label))
        throw Error("A bounded exact semantic role and label are required");
      return selector;
    };
    const visibilityRoles = ["button", "tab", "menuitem", "dialog", "alert", "status", "heading", "region", "listbox", "combobox", "checkbox", "switch", "radio", "link", "textbox", "searchbox", "slider", "tooltip"];
    const semanticMatches = selector => {
      const source = document.querySelectorAll(roleQuery(selector.role));
      if (source.length > 500) throw Error("The page has too many semantic elements to bind a unique control");
      return [...source].filter(element => safe(element) && guidanceVisible(element)
        && element.isConnected !== false && roleFor(element) === selector.role && labelFor(element, selector.role) === selector.label);
    };
    const elementInViewport = element => {
      const rect = element.getBoundingClientRect();
      const left = Math.max(0, rect.left), top = Math.max(0, rect.top);
      const right = Math.min(window.innerWidth, rect.right), bottom = Math.min(window.innerHeight, rect.bottom);
      if (![left, top, right, bottom].every(Number.isFinite) || right <= left || bottom <= top) return false;
      const foreground = document.elementFromPoint((left + right) / 2, (top + bottom) / 2);
      return !!foreground && (foreground === element || element.contains(foreground));
    };
    const elementVisible = selector => {
      semanticSelector(selector, visibilityRoles);
      const matches = semanticMatches(selector);
      if (matches.length > 1) throw Error("The UI visibility target is ambiguous");
      return matches.length === 1 && elementInViewport(matches[0]);
    };
    const activationAction = action => {
      if (action?.type !== "activate_browser_control" || typeof action.expected_visible !== "boolean")
        throw Error("Browser activation requires an explicit UI visibility transition");
      semanticSelector(action.selector, ["button", "tab", "menuitem"]);
      semanticSelector(action.expected_selector, visibilityRoles);
      return JSON.stringify([action.selector.role, action.selector.label, action.expected_selector.role, action.expected_selector.label, action.expected_visible]);
    };
    const activationTarget = selector => {
      if (document.visibilityState === "hidden" || (document.activeElement && !safe(document.activeElement)))
        throw Error("Browser activation is unavailable on a hidden page or while a secure/private field is focused");
      const matches = semanticMatches(selector);
      if (matches.length !== 1) throw Error("Exactly one visible browser control must match the approved role and label");
      const element = matches[0];
      if (element.disabled || element.readOnly || element.getAttribute("aria-disabled") === "true" || element.closest("[inert]"))
        throw Error("The browser control is disabled or inert");
      if (typeof element.click !== "function" && typeof element.dispatchEvent !== "function")
        throw Error("The control exposes no supported DOM activation method");
      if (!elementInViewport(element)) throw Error("The browser control is outside the viewport or covered by another element");
      return element;
    };
    if (operation === "prepare_activation") {
      const action = payload.action;
      const signature = activationAction(action);
      const element = activationTarget(action.selector);
      const before = elementVisible(action.expected_selector);
      if (before === action.expected_visible) throw Error("The requested UI condition already holds; no activation is prepared");
      const records = globalThis[activationKey] ||= new Map();
      const discard = token => { const record = records.get(token); if (record) clearTimeout(record.expiry_timer); records.delete(token); };
      for (const [token, record] of records) if (record.expires_at_unix_ms <= Date.now() || record.url !== location.href) discard(token);
      while (records.size >= 64) discard(records.keys().next().value);
      const token = crypto.randomUUID();
      const anchor = { token, expires_at_unix_ms: Date.now() + 120_000, before_visible: before };
      const record = { ...anchor, element, signature, url: location.href };
      records.set(token, record);
      record.expiry_timer = setTimeout(() => {
        records.delete(token);
        if (records.size === 0 && globalThis[activationKey] === records) delete globalThis[activationKey];
      }, 120_000);
      return { activation_anchor: anchor };
    }
    if (operation === "activate_control") {
      const action = payload.action;
      const signature = activationAction(action);
      const anchor = payload.activation_anchor;
      if (!anchor || typeof anchor.token !== "string" || !/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(anchor.token))
        throw Error("The prepared browser node token is invalid");
      const records = globalThis[activationKey];
      const record = records?.get(anchor.token);
      // A consumed or stale node binding never permits a second attempt.
      records?.delete(anchor.token);
      if (record) clearTimeout(record.expiry_timer);
      if (records?.size === 0) delete globalThis[activationKey];
      if (!record || record.expires_at_unix_ms <= Date.now() || record.expires_at_unix_ms !== anchor.expires_at_unix_ms
        || record.before_visible !== anchor.before_visible || record.url !== location.href || record.signature !== signature
        || activationTarget(action.selector) !== record.element
        || elementVisible(action.expected_selector) !== record.before_visible)
        throw Error("The prepared browser control, document or starting UI condition changed");
      if (typeof record.element.click === "function") record.element.click();
      else {
        // Accessible SVG controls have DOM identity and geometry but no
        // HTMLElement.click(). Use a synthetic DOM click on that same node.
        const rect = record.element.getBoundingClientRect();
        record.element.dispatchEvent(new MouseEvent("click", {
          bubbles: true, cancelable: true, composed: true, view: window, detail: 1, button: 0,
          clientX: (Math.max(0, rect.left) + Math.min(window.innerWidth, rect.right)) / 2,
          clientY: (Math.max(0, rect.top) + Math.min(window.innerHeight, rect.bottom)) / 2,
        }));
      }
      return { activated: true, external_effects_verified: false };
    }
    const scrollPosition = () => {
      const scrollX = Number(window.scrollX), scrollY = Number(window.scrollY);
      if (!Number.isFinite(scrollX) || !Number.isFinite(scrollY)
        || Math.abs(scrollX) > 10_000_000 || scrollY < 0 || scrollY > 10_000_000)
        throw Error("Browser scroll position is outside the supported range");
      return { scroll_x: scrollX, scroll_y: scrollY };
    };
    if (operation === "find_text" || operation === "observe_find_text") {
      const query = payload.query;
      if (typeof query !== "string" || !query.trim() || query.length > 128
        || /[\u0000-\u001f\u007f]/.test(query))
        throw Error("Browser text-search query is invalid");
      const selection = window.getSelection();
      if (!selection) return { searched: false, found: false };
      if (operation === "find_text") selection.removeAllRanges();
      const matched = operation === "find_text"
        ? window.find(query, false, false, true, false, false, false) === true
        : String(selection).toLowerCase() === query.toLowerCase();
      const selected = String(selection).replace(/\s+/g, " ").trim();
      return {
        searched: true,
        found: matched && selected.toLowerCase() === query.replace(/\s+/g, " ").trim().toLowerCase(),
      };
    }
    if (operation === "scroll_position") return scrollPosition();
    if (operation === "scroll_page") {
      const startY = Number(payload.start_y), pixels = Number(payload.pixels);
      const direction = payload.direction;
      if (!Number.isFinite(startY) || startY < 0 || startY > 10_000_000
        || !Number.isInteger(pixels) || pixels < 100 || pixels > 1000
        || !["up", "down"].includes(direction))
        throw Error("Browser scroll request is invalid");
      const before = scrollPosition();
      if (Math.abs(before.scroll_y - startY) > 1)
        throw Error("The prepared browser scroll position changed; prepare the action again");
      window.scrollBy({ left: 0, top: direction === "down" ? pixels : -pixels, behavior: "instant" });
      const after = scrollPosition();
      const delta = after.scroll_y - before.scroll_y;
      if ((direction === "down" && delta <= 0)
        || (direction === "up" && delta >= 0)
        || Math.abs(delta) > pixels + 2)
        throw Error("The browser page did not move within the approved scroll bound");
      return { ...before, scroll_y_after: after.scroll_y };
    }
    if (operation === "scroll_to_top") {
      const startX = Number(payload.start_x), startY = Number(payload.start_y);
      if (!Number.isFinite(startX) || Math.abs(startX) > 10_000_000
        || !Number.isFinite(startY) || startY < 0 || startY > 10_000_000)
        throw Error("Prepared browser scroll position is invalid");
      const before = scrollPosition();
      if (Math.abs(before.scroll_x - startX) > 1 || Math.abs(before.scroll_y - startY) > 1)
        throw Error("The prepared browser scroll position changed; prepare the action again");
      window.scrollTo({ left: startX, top: 0, behavior: "instant" });
      const after = scrollPosition();
      if (Math.abs(after.scroll_x - startX) > 1 || after.scroll_y > 1)
        throw Error("The paired page did not reach the top");
      return after;
    }
    if (["form_inspect", "form_verify", "form_fence", "form_fill", "form_readback"].includes(operation)) {
      if (typeof crypto.randomUUID !== "function" || !crypto.subtle)
        throw Error("Form continuation requires a secure browser context");
      const formKey = Symbol.for("sage.browser.form.continuation.v1");
      const cleanLabel = value => {
        const label = String(value || "").replace(/\s+/g, " ").trim();
        return label.length && new TextEncoder().encode(label).length <= 160
          && !/[\u0000-\u001f\u007f-\u009f\u202a-\u202e\u2066-\u2069]/.test(label)
          && !isSensitiveLabel(label) ? label : null;
      };
      const visibleLabel = element => {
        const refs = (element.getAttribute("aria-labelledby") || "").trim().split(/\s+/).filter(Boolean);
        const nodes = refs.length ? refs.slice(0, 4).map(id => document.getElementById(id))
          : [...(element.labels || [])].slice(0, 4);
        const text = nodes.filter(node => node && safe(node) && guidanceVisible(node))
          .map(node => boundedText(node, parent => !parent.closest("input,textarea,select,[contenteditable],output")));
        return cleanLabel(element.getAttribute("aria-label") || text.join(" ").trim() || element.getAttribute("title"));
      };
      const eligible = (element, form, id) => {
        if (element.form !== form || !element.isConnected || !safe(element) || !guidanceVisible(element)
          || element.matches(":disabled") || element.readOnly || element.getAttribute("aria-disabled") === "true"
          || element.closest("[inert]") || /(?:^|\s)(?:cc-\S*|\S*password|one-time-code|webauthn)(?:\s|$)/i.test(element.autocomplete || "")
          || isSensitiveLabel(element.name || "") || isSensitiveLabel(element.id || "")) return null;
        const fieldLabel = visibleLabel(element);
        const legend = element.closest("fieldset")?.querySelector(":scope > legend");
        const group = legend && safe(legend) && guidanceVisible(legend)
          ? cleanLabel(boundedText(legend, parent => !parent.closest("input,textarea,select,[contenteditable],output"))) : null;
        const label = fieldLabel && (group ? cleanLabel(group + " · " + fieldLabel) : fieldLabel);
        if (!label) return null;
        const tag = element.tagName.toLowerCase();
        let kind, options = [];
        if (tag === "textarea") kind = "textarea";
        else if (tag === "input" && ["text", "email", "tel", "url", "number", "date", "time", "month"].includes(element.type))
          kind = "text";
        else if (tag === "select" && !element.multiple && element.size <= 1 && element.options.length <= 25) {
          kind = "choice";
          options = [...element.options].filter(option => option.value !== "" && !option.hidden && !option.disabled
            && !option.closest("optgroup[disabled],optgroup[hidden]"))
            .map(option => ({ element: option, label: cleanLabel(optionText(option)), value: option.value }));
          for (const item of options) {
            if (!item.label || item.value.length > 1024
              || options.filter(other => item.label === other.label || item.value === other.value).length !== 1)
              return null;
          }
          if (!options.length) return null;
        } else return null;
        const field = { id, label, kind, required: element.required || element.getAttribute("aria-required") === "true",
          empty: element.value === "", choices: options.map(option => option.label) };
        return { field, element, options, shape: [element.type, element.name,
          ...["maxlength", "minlength", "min", "max", "step", "pattern"].map(name => element.getAttribute(name))] };
      };
      const inspect = form => {
        if (!form || form.tagName !== "FORM" || !form.isConnected || !safe(form) || form.elements.length > 128)
          return null;
        const candidates = [];
        let unsupported = 0;
        for (const element of form.elements) {
          if (!["INPUT", "TEXTAREA", "SELECT"].includes(element.tagName)
            || ["hidden", "button", "reset", "submit", "image"].includes(element.type) || !guidanceVisible(element))
            continue;
          const row = eligible(element, form, 0);
          if (row) candidates.push(row);
          else unsupported++;
        }
        const counts = new Map();
        for (const row of candidates) counts.set(row.field.label, (counts.get(row.field.label) || 0) + 1);
        const fields = candidates.filter(row => counts.get(row.field.label) === 1).slice(0, 24);
        unsupported += candidates.length - fields.length;
        fields.forEach((row, index) => { row.field.id = index + 1; });
        if (!fields.length) return null;
        return { fields, unsupported, label: visibleLabel(form),
          destination: [form.action, form.method, form.target, form.noValidate] };
      };
      const serializable = (id, current) => ({
        id, label: current.label, fields: current.fields.map(row => row.field), unsupported_fields: current.unsupported
      });
      // Retain the actual form and control objects in this document's isolated world.
      if (operation === "form_inspect") {
        const focused = document.activeElement?.form;
        let form = focused;
        let current = inspect(focused);
        if (!current) {
          if (document.forms.length > 24) throw Error("Focus a field in the form you want Sage to review");
          const candidates = [...document.forms].map(form => ({ form, current: inspect(form) })).filter(item => item.current);
          if (candidates.length !== 1) throw Error("Focus a field in one supported browser form");
          ({ form, current } = candidates[0]);
        }
        const id = crypto.randomUUID();
        const entry = { id, form, current, expires: Date.now() + 300000 };
        globalThis[formKey] = entry;
        setTimeout(() => { if (globalThis[formKey] === entry) delete globalThis[formKey]; }, 300000);
        return { snapshot: serializable(id, current) };
      }
      const entry = globalThis[formKey];
      if (!entry || entry.expires <= Date.now() || entry.id !== payload.snapshot_id)
        throw Error("The form inspection expired or changed");
      const recheck = () => {
        const live = inspect(entry.form);
        const prior = entry.current;
        const layout = row => ({ ...row.field, empty: false });
        if (!live || live.fields.length !== prior.fields.length || live.unsupported !== prior.unsupported
          || live.label !== prior.label || JSON.stringify(live.destination) !== JSON.stringify(prior.destination)
          || live.fields.some((row, index) => {
            const original = prior.fields[index];
            return row.element !== original.element || JSON.stringify(layout(row)) !== JSON.stringify(layout(original))
              || JSON.stringify(row.shape) !== JSON.stringify(original.shape)
              || row.options.some((option, index) => option.element !== original.options[index].element
                || option.value !== original.options[index].value);
          })) throw Error("The reviewed form or its controls changed");
        return live;
      };
      const live = recheck();
      if (operation === "form_verify") return { snapshot: serializable(entry.id, live) };
      if (operation === "form_readback") {
        const proof = entry.proof;
        if (!proof || proof.expires <= Date.now()) throw Error("The form entry receipt expired");
        delete globalThis[formKey];
        const unchanged = () => proof.protected.every(({ element, value }) => element.value === value);
        const actual = row => row.element.tagName === "SELECT"
          ? optionText(row.element.selectedOptions[0] || {}) : row.element.value;
        const matches = wanted => {
          const row = live.fields[wanted.field_id - 1];
          return actual(row) === wanted.value;
        };
        const verified = await Promise.all(proof.answers.filter(matches).map(async value => ({
          field_id: value.field_id, sha256: await textDigest(value.value)
        })));
        const fresh = recheck();
        if (verified.some(value => !matches(proof.answers.find(answer => answer.field_id === value.field_id))))
          throw Error("Approved form values changed during verification");
        return { snapshot_id: entry.id, verified, preserved: unchanged(), submission_requested: proof.submission_requested,
          remaining_required: fresh.fields.filter(row => row.field.required && row.field.empty).length,
          unsupported_fields: fresh.unsupported };
      }
      const fieldIds = operation === "form_fence" ? payload.field_ids : payload.answers?.map(answer => answer.field_id);
      if (entry.proof || !Array.isArray(fieldIds) || !fieldIds.length || fieldIds.length > 8
        || new Set(fieldIds).size !== fieldIds.length
        || fieldIds.some(id => !Number.isSafeInteger(id) || id < 1 || !live.fields[id - 1]?.field.empty
          || !entry.current.fields[id - 1].field.empty))
        throw Error("An approved field is missing, already filled, or ambiguous");
      if (operation === "form_fence") return { snapshot_id: entry.id, blank_fields: fieldIds };
      const edits = payload.answers.map(answer => {
        const row = live.fields[answer.field_id - 1];
        if (typeof answer.value !== "string" || !answer.value.trim() || new TextEncoder().encode(answer.value).length > 2048
          || /[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f-\u009f\u202a-\u202e\u2066-\u2069]/.test(answer.value))
          throw Error("Form entry is outside the supported text bounds");
        const choice = row.options.find(option => option.label === answer.value);
        const value = row.field.kind === "choice" ? choice?.value : answer.value;
        const probe = row.element.cloneNode(true);
        if (value === undefined || (probe.maxLength >= 0 && value.length > probe.maxLength))
          throw Error("The approved entry does not fit the form field");
        probe.value = value;
        if (probe.value !== value || !probe.validity.valid || (probe.minLength >= 0 && value.length < probe.minLength))
          throw Error("The approved entry does not satisfy the form field");
        return { row, value };
      });
      const proof = { answers: payload.answers, expires: Date.now() + 15000, submission_requested: false,
        protected: live.fields.filter(row => !fieldIds.includes(row.field.id))
          .map(row => ({ element: row.element, value: row.element.value })) };
      if (proof.protected.some(item => item.value.length > 16384)) throw Error("An existing field exceeds the readback limit");
      entry.proof = proof;
      setTimeout(() => { if (globalThis[formKey] === entry) delete globalThis[formKey]; }, 15000);
      let changed_fields = 0;
      const deferSubmission = event => {
        if (event.target !== entry.form) return;
        proof.submission_requested = true;
        event.preventDefault();
      };
      window.addEventListener("submit", deferSubmission, true);
      try {
        for (const edit of edits) {
          const { row, value } = edit;
          try {
            const current = recheck();
            if (!current.fields[row.field.id - 1].field.empty || proof.submission_requested
              || proof.protected.some(item => item.element.value !== item.value)
              || edits.slice(0, changed_fields).some(item => item.row.element.value !== item.value)) break;
            const prototype = row.field.kind === "choice" ? HTMLSelectElement.prototype
              : row.field.kind === "textarea" ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
            Object.getOwnPropertyDescriptor(prototype, "value").set.call(row.element, value);
            changed_fields++;
            row.element.dispatchEvent(row.field.kind === "choice" ? new Event("input", { bubbles: true })
              : new InputEvent("input", { bubbles: true, inputType: "insertText", data: value }));
            if (proof.submission_requested || row.element.form !== entry.form || row.element.value !== value) break;
            row.element.dispatchEvent(new Event("change", { bubbles: true }));
          } catch (_) { break; }
        }
      } finally {
        window.removeEventListener("submit", deferSubmission, true);
      }
      return { snapshot_id: entry.id, changed_fields };
    }
    if (operation === "discover") {
      const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_ELEMENT);
      const controls = []; let visited = 0; let truncated = false;
      while (visited < 2048) {
        const e = walker.nextNode();
        if (!e) break;
        visited++;
        if (!safe(e) || !visible(e)) continue;
        const role = roleFor(e), kind = kindFor(e, role);
        if (!role || !kind) continue;
        const label = labelFor(e, role);
        const lowerLabel = label.toLowerCase();
        if (!label || label.includes("@") || label.includes("://") || lowerLabel.startsWith("www.")
          || Array.from(label).filter(character => /[0-9]/.test(character)).length >= 7
          || /\b(?:api[_ -]?key|authorization|bearer|password|passcode|secret|token)\s*[:=]\s*\S+/i.test(label)
          || /\b(?:sk-|ghp_|github_pat_|xox[bcoprs]-|AKIA)[A-Za-z0-9_-]{9,}/.test(label)
          || ["password", "passcode", "api key", "apikey", "authorization", "bearer", "secret", "token", "credit card", "card number"].some(term => lowerLabel.includes(term))) continue;
        const style = getComputedStyle(e);
        const enabled = !e.disabled && !e.readOnly && e.getAttribute("aria-disabled") !== "true"
          && style.display !== "none" && style.visibility !== "hidden";
        controls.push({ role: clip(role, 48), kind, label, enabled, ancestors: ancestorNames(e) });
        if (controls.length === 28) {
          truncated = !!walker.nextNode();
          break;
        }
      }
      if (visited === 2048) truncated = true;
      return { controls, truncated };
    }
    if (operation === "reference") {
      const selection = getSelection();
      let selectedText = "";
      if (selection && selection.rangeCount > 0) {
        const range = selection.getRangeAt(0);
        const anchors = [selection.anchorNode?.parentElement, selection.focusNode?.parentElement].filter(Boolean);
        const privateNodes = [...document.querySelectorAll('[data-sage-private]')].slice(0, 1000);
        const tooManyPrivateNodes = document.querySelectorAll('[data-sage-private]').length > 1000;
        const crossesPrivate = tooManyPrivateNodes || privateNodes.some(element => {
          try { return range.intersectsNode(element); } catch (_) { return false; }
        });
        if (!crossesPrivate && anchors.length > 0 && anchors.every(safe)) selectedText = String(selection).slice(0, 4000);
      }
      const pageText = payload.include_page_text ? visiblePageText() : "";
      const result = { title: document.title.slice(0, 300), url: location.href, selected_text: selectedText, page_text: pageText };
      if (payload.clear_highlight === true) clearGuidance();
      else if (payload.reference_kind === "screen" && payload.highlight_query)
        result.visual_guidance = showGuidance(payload.highlight_query);
      else globalThis[guidanceKey]?.validate?.();
      return result;
    }
    if (operation === "set_control") {
      const selector = payload.selector || {};
      const role = String(selector.role || "").toLowerCase();
      const wanted = payload.value;
      if (!["checkbox", "switch", "radio"].includes(role) || typeof wanted !== "boolean") throw Error("Only boolean checkbox, switch, and radio controls are supported");
      if (role === "radio" && !wanted) throw Error("A radio control cannot be cleared safely");
      const matches = candidates(selector);
      if (matches.length !== 1) throw Error("Browser control selector must identify exactly one visible control");
      const element = matches[0];
      const actualRole = roleFor(element).toLowerCase();
      const kind = kindFor(element, actualRole);
      if (actualRole !== role || kind !== role || element.disabled || element.readOnly || element.getAttribute("aria-disabled") === "true")
        throw Error("Browser control is disabled or has an unsupported type");
      const readValue = () => {
        if (typeof element.checked === "boolean") return element.checked;
        const ariaValue = element.getAttribute("aria-checked");
        if (ariaValue === "true") return true;
        if (ariaValue === "false") return false;
        throw Error("Browser control does not expose a boolean state");
      };
      const before = readValue();
      if (before !== wanted) element.click();
      const after = readValue();
      if (after !== wanted) throw Error("Browser control did not reach the approved state");
      return { value: after, changed: before !== after };
    }
    if (operation === "resolve_search") {
      const selector = semanticSelector(payload.selector, ["textbox", "searchbox", "combobox"]);
      const query = payload.query;
      if (typeof query !== "string" || !query.trim() || new TextEncoder().encode(query).length > 4096)
        throw Error("Specify one bounded search query");
      const matches = candidates(selector);
      if (matches.length !== 1) throw Error("Exactly one visible search field must match the approved label");
      const field = matches[0];
      if (field.disabled || field.readOnly || field.getAttribute("aria-disabled") === "true"
        || !["input", "textarea"].includes(field.tagName.toLowerCase()))
        throw Error("The search field is disabled or unsupported");
      const type = (field.getAttribute("type") || "text").toLowerCase();
      if (field.tagName.toLowerCase() === "input" && !["text", "search", "email", "url", "tel"].includes(type))
        throw Error("The search field is not a supported text input");
      const form = field.form;
      const key = field.getAttribute("name") || "";
      if (!form || String(form.method || "get").toLowerCase() !== "get"
        || !["", "_self"].includes(form.target || "")
        || !key.trim() || new TextEncoder().encode(key).length > 128 || /[\u0000-\u001f\u007f]/.test(key))
        throw Error("This field is not a supported same-page GET search form");
      const destination = new URL(form.action || location.href, location.href);
      if (destination.origin !== origin || !["http:", "https:"].includes(destination.protocol)
        || destination.username || destination.password || destination.hash)
        throw Error("The search form must use the current paired origin");
      // Serialize only the explicitly requested query, never hidden form values.
      destination.searchParams.set(key, query);
      if (destination.href.length > 4096) throw Error("The search URL exceeds its limit");
      return { url: destination.href, query_key: key };
    }
    if (operation === "set_text") {
      const selector = payload.selector || {};
      const role = String(selector.role || "").toLowerCase();
      const wanted = payload.text;
      if (!["textbox", "searchbox", "combobox"].includes(role) || typeof wanted !== "string" || new TextEncoder().encode(wanted).length > 4096)
        throw Error("Only bounded text may be entered into a text field or editable combobox");
      const matches = candidates(selector);
      if (matches.length !== 1) throw Error("Browser field selector must identify exactly one visible field");
      const element = matches[0];
      const actualRole = roleFor(element).toLowerCase();
      if (actualRole !== role || element.disabled || element.readOnly || element.getAttribute("aria-disabled") === "true")
        throw Error("Browser field is disabled or has an unsupported role");
      if (element.matches('input[type="password"],input[type="file"],input[autocomplete*="cc-"],input[autocomplete*="password"],input[autocomplete="one-time-code"]'))
        throw Error("Sensitive browser fields are unavailable");
      const before = textFor(element, role);
      if (before !== wanted) {
        if (element.isContentEditable || element.getAttribute("contenteditable") === "true") {
          element.textContent = wanted;
        } else if (element.tagName.toLowerCase() === "textarea") {
          Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value").set.call(element, wanted);
        } else {
          Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set.call(element, wanted);
        }
        element.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertText", data: wanted }));
        element.dispatchEvent(new Event("change", { bubbles: true }));
      }
      const after = textFor(element, role);
      if (after !== wanted) throw Error("Browser field did not retain the approved text");
      return { value_sha256: await textDigest(after), changed: before !== after };
    }
    if (operation === "resolve_link" || operation === "click_link") {
      const selector = payload.selector || {};
      if (String(selector.role || "").toLowerCase() !== "link") throw Error("An exact labeled link is required");
      const matches = candidates(selector);
      if (matches.length !== 1 || matches[0].tagName.toLowerCase() !== "a")
        throw Error("Only one visible, uniquely labeled anchor link is supported");
      const element = matches[0];
      const target = (element.getAttribute("target") || "").trim().toLowerCase();
      if (element.hasAttribute("download") || (target && target !== "_self"))
        throw Error("New-tab and download links are unavailable");
      const url = new URL(element.href);
      if (url.href.length > 4096 || url.origin !== origin || !["http:", "https:"].includes(url.protocol)
        || url.username || url.password || url.search || url.hash || url.href === location.href)
        throw Error("Only a stable same-origin link without query or fragment is supported");
      if (operation === "click_link") {
        if (payload.url !== url.href) throw Error("The approved link destination changed before dispatch");
        element.click();
      }
      return { url: url.href };
    }
    if (operation === "select_option") {
      const selector = payload.selector || {};
      const wanted = String(payload.option_label || "");
      if (String(selector.role || "").toLowerCase() !== "combobox" || !wanted || wanted.length > 160 || wanted !== clip(wanted, 160))
        throw Error("Only one exact bounded option may be selected in a labeled dropdown");
      const matches = candidates(selector);
      if (matches.length !== 1 || matches[0].tagName.toLowerCase() !== "select")
        throw Error("Only one visible, uniquely labeled native dropdown is supported");
      const element = matches[0];
      if (element.multiple || element.disabled || element.readOnly || element.getAttribute("aria-disabled") === "true")
        throw Error("Dropdown is disabled or has an unsupported selection mode");
      const matchingOptions = [...element.options].filter(option => optionText(option) === wanted && wanted.length <= 160);
      if (matchingOptions.length !== 1 || matchingOptions[0].disabled
        || (matchingOptions[0].parentElement?.tagName?.toLowerCase() === "optgroup" && matchingOptions[0].parentElement.disabled))
        throw Error("Option label is missing, disabled, or ambiguous");
      const selected = matchingOptions[0];
      if ([...element.options].filter(option => option.value === selected.value).length !== 1)
        throw Error("Dropdown option value is ambiguous");
      const before = element.selectedOptions.length === 1 && element.selectedOptions[0] === selected;
      if (!before) {
        element.value = selected.value;
        element.dispatchEvent(new Event("input", { bubbles: true }));
        element.dispatchEvent(new Event("change", { bubbles: true }));
      }
      if (element.selectedOptions.length !== 1 || element.selectedOptions[0] !== selected)
        throw Error("Dropdown did not reach the approved option");
      return { changed: !before, option_sha256: await textDigest(optionText(selected)) };
    }
    if (operation === "observe") {
      const condition = payload.condition || payload || {};
      if (condition.kind === "browser_element_visibility") {
        if (typeof condition.visible !== "boolean") throw Error("A visibility postcondition is required");
        const expectedURL = location.href, deadline = Date.now() + 2_000;
        while (true) {
          if (location.href !== expectedURL || document.visibilityState === "hidden"
            || (document.activeElement && !safe(document.activeElement)))
            throw Error("The browser page or safe focus changed during verification");
          const visible = elementVisible(condition.selector);
          if (visible === condition.visible || Date.now() >= deadline) return { visible };
          await new Promise(resolve => setTimeout(resolve, 75));
        }
      }
      if (condition.kind === "element_present") return { present: candidates(condition.selector).length === 1 };
      if (condition.kind === "browser_scroll_position") return scrollPosition();
      if (condition.kind === "browser_control_value") {
        const selector = condition.selector || {};
        const role = String(selector.role || "").toLowerCase();
        if (!["checkbox", "switch", "radio"].includes(role)) throw Error("Unsupported browser control readback type");
        const matches = candidates(selector);
        if (matches.length !== 1 || roleFor(matches[0]).toLowerCase() !== role || kindFor(matches[0], role) !== role)
          throw Error("Browser control readback did not identify one supported control");
        const element = matches[0];
        if (typeof element.checked === "boolean") return { value: element.checked };
        if (element.getAttribute("aria-checked") === "true") return { value: true };
        if (element.getAttribute("aria-checked") === "false") return { value: false };
        throw Error("Browser control does not expose a boolean state");
      }
      if (condition.kind === "browser_field_value") {
        const selector = condition.selector || {};
        const role = String(selector.role || "").toLowerCase();
        if (!["textbox", "searchbox", "combobox"].includes(role)) throw Error("Unsupported browser field readback type");
        const matches = candidates(selector);
        if (matches.length !== 1 || roleFor(matches[0]).toLowerCase() !== role)
          throw Error("Browser field readback did not identify one supported field");
        const element = matches[0];
        if (element.matches('input[type="password"],input[type="file"],input[autocomplete*="cc-"],input[autocomplete*="password"],input[autocomplete="one-time-code"]'))
          throw Error("Sensitive browser fields are unavailable");
        return { value_sha256: await textDigest(textFor(element, role)) };
      }
      if (condition.kind === "browser_select_value") {
        const selector = condition.selector || {};
        const expected = String(condition.option_sha256 || "");
        if (!/^[0-9a-f]{64}$/.test(expected) || String(selector.role || "").toLowerCase() !== "combobox")
          throw Error("Prepared dropdown verification is invalid");
        const matches = candidates(selector);
        if (matches.length !== 1 || matches[0].tagName.toLowerCase() !== "select" || matches[0].multiple)
          throw Error("Prepared native dropdown is missing or ambiguous");
        const element = matches[0];
        if (element.selectedOptions.length !== 1) throw Error("Dropdown has no single selected option");
        const selectedLabel = optionText(element.selectedOptions[0]);
        if (!selectedLabel || selectedLabel.length > 160) throw Error("Selected option label is unsupported");
        const selectedDigest = await textDigest(selectedLabel);
        const optionDigests = await Promise.all([...element.options].map(option => {
          const label = optionText(option);
          return label && label.length <= 160 ? textDigest(label) : "";
        }));
        if (optionDigests.filter(digest => digest === expected).length !== 1)
          throw Error("Prepared option is missing or ambiguous in the current dropdown");
        return { option_sha256: selectedDigest };
      }
      throw Error("Unsupported browser observation");
    }
    throw Error("This page operation is not registered");
  } catch (error) { return { error: String(error.message || error).slice(0, 4000) }; }
}
