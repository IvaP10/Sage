// A user gesture pairs one tab. Every execution binds its prepared document.
let port, paired;
const generations = new Map();

chrome.tabs.onUpdated.addListener((id, change) => {
  if (change.status === "loading" || change.url) generations.set(id, (generations.get(id) || 0) + 1);
});
chrome.tabs.onRemoved.addListener(id => {
  generations.delete(id);
  if (paired?.tabId === id) { port?.disconnect(); port = undefined; paired = undefined; }
});
chrome.action.onClicked.addListener(async tab => {
  port?.disconnect(); port = undefined; paired = undefined;
  if (!Number.isInteger(tab.id) || !/^https?:/.test(tab.url || "")) return;
  generations.set(tab.id, (generations.get(tab.id) || 0) + 1);
  paired = { tabId: tab.id, windowId: tab.windowId, origin: new URL(tab.url).origin };
  const connection = chrome.runtime.connectNative("com.ivanpadeliya.sage.browser");
  port = connection;
  // Each connection owns its queue and revocation records. Stop is handled
  // outside that queue, including while an earlier Chrome API is awaiting.
  const state = { queue: Promise.resolve(), pending: 0, records: new Map(), usedGrants: new Map() };
  connection.onMessage.addListener(request => {
    if (port !== connection) return;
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
      state.queue = state.queue.then(() => handle(request, connection, record, state.usedGrants))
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
    port = undefined; paired = undefined;
    chrome.action.setBadgeText({ text: "" });
    chrome.action.setTitle({ title: message || "Pair this tab with Sage" });
  });
  await chrome.action.setBadgeText({ text: "ON" });
});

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

async function handle(request, replyPort, record, usedGrants) {
  if (replyPort !== port) return;
  const response = { request_id: request.request_id, success: false, data: {} };
  let dispatched = false;
  const checkAlive = () => {
    if (record.cancelled || replyPort !== port) throw Error(dispatched
      ? "Stop was requested after a browser operation was dispatched; the page may have changed"
      : "Browser request cancelled before dispatch");
    if (!paired || request.expires_at_unix_ms <= Date.now()) throw Error(dispatched
      ? "Browser request expired after a browser operation was dispatched; the page may have changed"
      : "Browser request is stale or unpaired");
  };
  try {
    checkAlive();
    const target = await binding();
    checkAlive();
    const payload = request.payload || {};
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
    } else if (request.operation === "execute") {
      const action = payload.action || {}, grant = payload.capability || {};
      if (!sameTarget(target, payload.browser_target)) throw Error("Approved browser target is stale; prepare the action again");
      for (const [id, expiry] of usedGrants) if (expiry <= Date.now()) usedGrants.delete(id);
      const requiredOperations = action.type === "inspect_browser_page" ? ["observe"] : action.type === "navigate_url"
        ? ["network", "control"]
        : action.type === "set_browser_control" || action.type === "fill_browser_field" || action.type === "select_browser_option" || action.type === "follow_browser_link" || action.type === "scroll_browser_page" || action.type === "activate_browser_control" || action.type === "search_browser_page"
          ? ["observe", "control", "network"]
          : [];
      if (grant.domain !== "browser" || grant.policy_version !== 2 || grant.remaining_uses !== 0 || grant.revoked || !grant.id
        || !Number.isFinite(Date.parse(grant.expires_at)) || Date.parse(grant.expires_at) <= Date.now()
        || grant.resource?.kind !== "browser_origin" || grant.resource.origin !== target.origin || usedGrants.has(grant.id)
        || requiredOperations.length === 0 || requiredOperations.some(operation => !grant.operations?.includes(operation))
        || (action.type === "inspect_browser_page" && grant.operations?.length !== 1))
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
      } else if (action.type === "set_browser_control" || action.type === "fill_browser_field" || action.type === "select_browser_option" || action.type === "scroll_browser_page" || action.type === "activate_browser_control" || action.type === "inspect_browser_page") {
        const active = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
        checkAlive();
        if (active.length !== 1 || active[0].id !== target.tab_id) throw Error("The paired tab must be active before changing a control");
      }
      usedGrants.set(grant.id, Date.parse(grant.expires_at));
      if (!sameTarget(await binding(), target)) throw Error("Browser target changed before dispatch");
      checkAlive();
      dispatched = action.type !== "inspect_browser_page";
      if (action.type === "inspect_browser_page") {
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
    checkAlive();
    response.success = true;
  } catch (error) { response.error = String(error.message || error).slice(0, 4000); }
  if (request.operation === "execute") response.effect_state = dispatched ? "dispatched" : "not_dispatched";
  if (replyPort === port) replyPort.postMessage(response);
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
    const boundedText = root => {
      const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
      const parts = []; let size = 0; let nodes = 0;
      while (size < 240 && nodes < 32) {
        const node = walker.nextNode();
        if (!node) break;
        nodes++;
        const parent = node.parentElement;
        if (!parent || !safe(parent) || !visible(parent)) continue;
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
