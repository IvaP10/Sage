// Read a single reviewed Chrome download. Core schedules each sample so a
// pending download never holds the service worker's ordinary request queue.
export const downloadWatchFeature = "browser_download_watch_v1";
export const downloadHistoryFeature = "browser_download_history_v1";
export const downloadTypeFilterFeature = "browser_download_type_filter_v1";

const permission = { permissions: ["downloads"] };
const watchAction = "watch_browser_download";
const historyAction = "read_download_history";
const historyReadback = "observe_download_history";
const maxHistoryRecords = 24;
const maxDownloadExtensions = 32;
const watchOperations = new Set([
  "download_watch_readiness", "prepare_download_watch", "recheck_download_watch", "observe_download_watch", historyReadback,
]);
const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const digest = /^[0-9a-f]{64}$/;
const validUuid = value => typeof value === "string" && uuid.test(value);
const validDigest = value => typeof value === "string" && digest.test(value);
const isRecord = value => value && typeof value === "object" && !Array.isArray(value);
const exactKeys = (object, keys) => isRecord(object) && Object.keys(object).length === keys.length
  && keys.every(key => Object.hasOwn(object, key));
const regexLiteral = value => value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");

let permissionGeneration = Symbol();
chrome.permissions?.onRemoved?.addListener(removed => {
  if (removed.permissions?.includes("downloads")) permissionGeneration = Symbol();
});

export function isDownloadWatchRequest(operation, payload) {
  return watchOperations.has(operation) || (operation === "execute"
    && [watchAction, historyAction].includes(payload?.action?.type));
}

function pathIsValid(path) {
  return typeof path === "string" && path.startsWith("/") && path.length > 1
    && new TextEncoder().encode(path).length <= 4096 && !/\p{Cc}/u.test(path)
    && path.split("/").slice(1).every(part => part && part !== "." && part !== "..");
}

function startTime(item) {
  const time = Date.parse(item.startTime);
  if (!Number.isSafeInteger(time) || time <= 0 || time > Date.now() + 1000)
    throw Error("Chrome returned an invalid download start time");
  return time;
}

function anchorFor(item) {
  if (!isRecord(item) || !Number.isSafeInteger(item.id) || item.id < 0 || item.id > 2147483647 || !pathIsValid(item.filename))
    throw Error("Chrome has not provided a usable destination for this download");
  return { id: item.id, started_at_unix_ms: startTime(item), path: item.filename };
}

function verifyAnchor(anchor) {
  if (!exactKeys(anchor, ["id", "started_at_unix_ms", "path"]) || !pathIsValid(anchor.path)
    || !Number.isSafeInteger(anchor.id) || anchor.id < 0 || anchor.id > 2147483647
    || !Number.isSafeInteger(anchor.started_at_unix_ms) || anchor.started_at_unix_ms <= 0
    || anchor.started_at_unix_ms > Date.now() + 1000)
    throw Error("The download review has an invalid identity");
}

function stateOf(item, anchor) {
  if (item.danger !== "safe") throw Error("Chrome has flagged this download");
  if (item.state === "interrupted") throw Error("Chrome reported an interrupted download");
  if (item.state === "in_progress") return { state: "in_progress" };
  // Chrome can report stale existence. Core verifies the actual local file.
  const finished = Date.parse(item.endTime);
  if (item.state !== "complete" || item.exists !== true
    || !Number.isSafeInteger(item.fileSize) || item.fileSize < 0
    || !Number.isSafeInteger(finished) || finished < anchor.started_at_unix_ms || finished > Date.now() + 1000)
    throw Error("Chrome has no complete local file for this download");
  return { state: "complete", finished_at_unix_ms: finished, bytes: item.fileSize };
}

function extensionPattern(extension) {
  return [...extension].map(character => {
    const lower = character.toLowerCase();
    const upper = character.toUpperCase();
    return lower === upper ? lower : "[" + lower + upper + "]";
  }).join("");
}

async function prepare(selector) {
  let query;
  let typeFilter;
  const latest = ["latest_completed", "latest_matching"].includes(selector?.kind);
  if (exactKeys(selector, ["kind"]) && selector.kind === "active") {
    query = { state: "in_progress", limit: 2 };
  } else if (exactKeys(selector, ["kind"]) && selector.kind === "latest_completed") {
    query = { state: "complete", orderBy: ["-endTime"], limit: 2 };
  } else if (exactKeys(selector, ["kind", "extensions"]) && selector.kind === "latest_matching") {
    const extensions = selector.extensions;
    if (!Array.isArray(extensions) || extensions.length === 0 || extensions.length > maxDownloadExtensions
      || extensions.some(extension => typeof extension !== "string" || !/^[a-z0-9]{1,16}$/.test(extension))
      || new Set(extensions).size !== extensions.length)
      throw Error("Choose distinct lowercase file extensions for the download search");
    const filenameRegex = "/[^/.][^/]*\\.(?:" + extensions.map(extensionPattern).join("|") + ")$";
    query = { state: "complete", orderBy: ["-endTime"], filenameRegex, limit: 2 };
    typeFilter = new RegExp(filenameRegex, "u");
  } else if (exactKeys(selector, ["kind", "name"]) && selector.kind === "file_name"
    && typeof selector.name === "string" && selector.name.trim() === selector.name
    && selector.name !== "." && selector.name !== ".."
    && selector.name.length > 0 && new TextEncoder().encode(selector.name).length <= 255
    && !/[\/\\\p{Cc}]/u.test(selector.name)) {
    const escaped = regexLiteral(selector.name);
    query = { filenameRegex: `/${escaped}$`, limit: 2 };
  } else throw Error("Choose the active download, the most recent finished download, or an exact file name");

  const items = await chrome.downloads.search(query);
  if (!Array.isArray(items) || items.length === 0 || items.length > query.limit)
    throw Error("Chrome found no eligible download");
  if (typeFilter && items.some(item => item?.state !== "complete"
    || typeof item.filename !== "string" || !typeFilter.test(item.filename)))
    throw Error("Chrome returned a different download type than requested");
  if (items.length > 1 && (!latest
    || !(Date.parse(items[0].endTime) > Date.parse(items[1].endTime))))
    throw Error("Several Chrome downloads match. Give the exact file name.");
  const item = items[0];
  if (typeFilter && item.incognito !== false)
    throw Error("This download search requires a regular Chrome profile");
  const anchor = anchorFor(item);
  if ((selector.kind === "active" && item.state !== "in_progress")
    || (latest && item.state !== "complete")
    || (selector.kind === "file_name" && anchor.path.split("/").at(-1) !== selector.name))
    throw Error("Chrome returned a different download than requested");
  return { anchor, sample: stateOf(item, anchor) };
}

async function readDownload(anchor) {
  verifyAnchor(anchor);
  const items = await chrome.downloads.search({ id: anchor.id, limit: 2 });
  if (!Array.isArray(items) || items.length !== 1) throw Error("The reviewed download is no longer available");
  const current = anchorFor(items[0]);
  if (current.id !== anchor.id || current.started_at_unix_ms !== anchor.started_at_unix_ms || current.path !== anchor.path)
    throw Error("The reviewed download or destination changed");
  return stateOf(items[0], anchor);
}

async function sha256(value) {
  const bytes = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(value));
  return Array.from(new Uint8Array(bytes), byte => byte.toString(16).padStart(2, "0")).join("");
}

function validateHistoryScope(scope) {
  if (!exactKeys(scope, ["browser_session", "root", "extension", "from_unix_ms", "before_unix_ms"])
    || !validUuid(scope.browser_session) || !pathIsValid(scope.root) || !/^[A-Za-z0-9]{1,16}$/.test(scope.extension)
    || !Number.isSafeInteger(scope.from_unix_ms) || scope.from_unix_ms <= 0
    || !Number.isSafeInteger(scope.before_unix_ms) || scope.before_unix_ms <= scope.from_unix_ms
    || scope.before_unix_ms - scope.from_unix_ms > 31 * 86400000 || scope.before_unix_ms > Date.now() + 2 * 86400000)
    throw Error("Invalid reviewed download time, folder or document type");
}

async function readHistory(scope) {
  validateHistoryScope(scope);
  const root = regexLiteral(scope.root);
  const extension = extensionPattern(scope.extension);
  const items = await chrome.downloads.search({
    state: "complete", exists: true,
    endedAfter: new Date(scope.from_unix_ms - 1).toISOString(),
    endedBefore: new Date(scope.before_unix_ms).toISOString(),
    filenameRegex: `^${root}/[^/.][^/]*\\.${extension}$`,
    limit: maxHistoryRecords + 1,
  });
  if (!Array.isArray(items) || items.length > maxHistoryRecords)
    throw Error("Too many Chrome downloads in this time range. Choose a more specific time or folder.");
  const records = [];
  for (const item of items) {
    if (item?.incognito === true || item?.danger !== "safe") continue;
    const anchor = anchorFor(item);
    const [parent, name] = [anchor.path.slice(0, anchor.path.lastIndexOf("/")), anchor.path.split("/").at(-1)];
    const sample = stateOf(item, anchor);
    if (item.incognito !== false || parent !== scope.root || name.startsWith(".")
      || !name.toLowerCase().endsWith(`.${scope.extension.toLowerCase()}`)
      || sample.state !== "complete" || sample.finished_at_unix_ms < scope.from_unix_ms
      || sample.finished_at_unix_ms >= scope.before_unix_ms
      || records.some(record => record.id === anchor.id || record.path === anchor.path))
      throw Error("Chrome returned a different download than the reviewed search");
    records.push({ ...anchor, finished_at_unix_ms: sample.finished_at_unix_ms, bytes: sample.bytes });
  }
  return records;
}

async function handleHistory(operation, payload, connection, generation, checkAuthorized) {
  const { historyReads, usedGrants } = connection;
  const now = Date.now();
  for (const [id, read] of historyReads)
    if (read.expiresAt <= now || read.generation !== generation) historyReads.delete(id);
  if (operation === historyReadback && exactKeys(payload, ["lease_id", "scope_sha256"])) {
    const read = historyReads.get(payload.lease_id);
    if (!read || read.digest !== payload.scope_sha256) throw Error("The reviewed download search expired");
    historyReads.delete(payload.lease_id);
    const records = await readHistory(read.scope);
    checkAuthorized();
    if (read.expiresAt <= Date.now()) throw Error("The reviewed download search expired");
    return { lease_id: payload.lease_id, records };
  }
  if (operation !== "execute" || !exactKeys(payload, ["action", "scope_json", "capability"])
    || !exactKeys(payload.action, ["type"]) || payload.action.type !== historyAction)
    throw Error("Invalid download history request");
  const grant = payload.capability;
  const expiresAt = typeof grant?.expires_at === "string" ? Date.parse(grant.expires_at) : NaN;
  for (const [id, expiry] of usedGrants) if (expiry <= now) usedGrants.delete(id);
  if (!validUuid(grant?.id) || !validUuid(grant.task_id) || !validUuid(grant.action_id)
    || !validUuid(grant.worker_session) || !validDigest(grant.action_digest) || grant.policy_version !== 2
    || grant.domain !== "native" || grant.revoked !== false || grant.remaining_uses !== 0
    || !Array.isArray(grant.operations) || grant.operations.join(",") !== "read,observe"
    || !exactKeys(grant.resource, ["kind", "review_digest"]) || grant.resource.kind !== "browser_download"
    || !validDigest(grant.resource.review_digest) || usedGrants.has(grant.id)
    || !(expiresAt > now) || expiresAt > now + 301000
    || typeof payload.scope_json !== "string" || new TextEncoder().encode(payload.scope_json).length > 8192)
    throw Error("A current one-use download history approval is required");
  const scope = JSON.parse(payload.scope_json);
  if (scope.browser_session !== grant.worker_session || await sha256(payload.scope_json) !== grant.resource.review_digest)
    throw Error("The approved download history scope changed");
  checkAuthorized();
  if (historyReads.size >= 32 || expiresAt <= Date.now()) throw Error("Download history approval expired or unavailable");
  usedGrants.set(grant.id, expiresAt);
  const records = await readHistory(scope);
  checkAuthorized();
  if (expiresAt <= Date.now()) throw Error("Download history approval expired");
  historyReads.set(grant.id, { scope, digest: grant.resource.review_digest, generation, expiresAt });
  return { lease_id: grant.id, records };
}

export async function handleDownloadWatch(operation, payload, connection, checkAlive) {
  const generation = permissionGeneration;
  if (operation === "download_watch_readiness" && exactKeys(payload, [])) {
    const allowed = await chrome.permissions.contains(permission);
    checkAlive();
    return { allowed: allowed && generation === permissionGeneration };
  }
  if (!await chrome.permissions.contains(permission))
    throw Error("Allow Downloads in Sage Browser Companion options first");
  const checkAuthorized = () => {
    checkAlive();
    if (generation !== permissionGeneration) throw Error("Chrome download access changed");
  };
  checkAuthorized();
  if (operation === historyReadback || (operation === "execute" && payload?.action?.type === historyAction))
    return handleHistory(operation, payload, connection, generation, checkAuthorized);

  if (operation === "prepare_download_watch" && exactKeys(payload, ["selector"])) {
    const prepared = await prepare(payload.selector);
    checkAuthorized();
    return prepared;
  }
  if (operation === "recheck_download_watch" && exactKeys(payload, ["anchor"])) {
    await readDownload(payload.anchor);
    checkAuthorized();
    return { current: true };
  }

  const now = Date.now();
  const { downloadWatches, usedGrants } = connection;
  for (const [id, watch] of downloadWatches)
    if (watch.expiresAt <= now || watch.generation !== generation) downloadWatches.delete(id);

  if (operation === "execute" && exactKeys(payload, ["action", "review_json", "capability"])
    && exactKeys(payload.action, ["type"]) && payload.action.type === watchAction) {
    const grant = payload.capability;
    const expiresAt = typeof grant?.expires_at === "string" ? Date.parse(grant.expires_at) : NaN;
    for (const [id, expiry] of usedGrants) if (expiry <= now) usedGrants.delete(id);
    if (!validUuid(grant?.id) || !validUuid(grant.task_id) || !validUuid(grant.action_id)
      || !validUuid(grant.worker_session) || !validDigest(grant.action_digest)
      || grant.policy_version !== 2 || grant.domain !== "browser" || grant.revoked !== false
      || grant.remaining_uses !== 0 || !Array.isArray(grant.operations) || grant.operations.length !== 1
      || grant.operations[0] !== "observe" || !exactKeys(grant.resource, ["kind", "review_digest"])
      || grant.resource.kind !== "browser_download" || !validDigest(grant.resource.review_digest)
      || usedGrants.has(grant.id) || !(expiresAt > now) || expiresAt > now + 301000
      || typeof payload.review_json !== "string" || new TextEncoder().encode(payload.review_json).length > 12288)
      throw Error("A current one-use download review is required");
    const review = JSON.parse(payload.review_json);
    const fields = ["browser_session", "anchor", "canonical_path", "parent_identity", "wait_seconds", "prepared_file_sha256"];
    const reviewedShape = exactKeys(review, fields) || (review?.content_bound === true
      && validDigest(review.prepared_file_sha256) && exactKeys(review, [...fields, "content_bound"]));
    if (!reviewedShape
      || review.browser_session !== grant.worker_session || !pathIsValid(review.canonical_path)
      || typeof review.parent_identity !== "string" || !review.parent_identity || review.parent_identity.length > 128
      || (review.prepared_file_sha256 !== null && !validDigest(review.prepared_file_sha256))
      || !Number.isSafeInteger(review.wait_seconds) || review.wait_seconds < 1 || review.wait_seconds > 120
      || await sha256(payload.review_json) !== grant.resource.review_digest)
      throw Error("The approved download parameters changed");
    checkAuthorized();
    if (expiresAt <= Date.now()) throw Error("The download grant expired before observation began");
    if (downloadWatches.size >= 32) throw Error("Too many active download reviews");
    usedGrants.set(grant.id, expiresAt);
    await readDownload(review.anchor);
    checkAuthorized();
    const started = Date.now();
    if (expiresAt <= started) throw Error("The download grant expired before observation began");
    const deadline = Math.min(expiresAt, started + (review.wait_seconds + 8) * 1000);
    downloadWatches.set(grant.id, { anchor: review.anchor, digest: grant.resource.review_digest, expiresAt: deadline, generation });
    return { lease_id: grant.id, expires_at_unix_ms: deadline };
  }

  if (operation === "observe_download_watch" && exactKeys(payload, ["lease_id", "review_digest", "final_readback"])
    && typeof payload.final_readback === "boolean") {
    const watch = downloadWatches.get(payload.lease_id);
    if (!watch || payload.review_digest !== watch.digest || (payload.final_readback && !watch.completion))
      throw Error("This download review expired or is unavailable");
    try {
      const observed = await readDownload(watch.anchor);
      checkAuthorized();
      if (watch.expiresAt <= Date.now()) throw Error("This download review expired");
      const firstCompletion = watch.completion;
      if (firstCompletion && (observed.state !== "complete" || observed.bytes !== firstCompletion.bytes
        || observed.finished_at_unix_ms !== firstCompletion.finished_at_unix_ms))
        throw Error("The reviewed download changed during verification");
      if (payload.final_readback) downloadWatches.delete(payload.lease_id);
      else if (observed.state === "complete") watch.completion = observed;
      return observed;
    } catch (error) {
      downloadWatches.delete(payload.lease_id);
      throw error;
    }
  }
  throw Error("Invalid download watch request");
}
