/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. https://mozilla.org/MPL/2.0/ */

// Network log of agent-owned tabs. HTTP observers in the parent process,
// filtered to the tabs the workspace owns; nothing is recorded for other
// tabs. Records live in RAM on the page object and die with it.

const TOPICS = ["http-on-modify-request", "http-on-examine-response", "http-on-examine-cached-response",
  "http-on-examine-merged-response", "http-on-stop-request"];
const RESOURCE_TYPES = { 1: "other", 2: "script", 3: "image", 4: "stylesheet", 5: "object", 6: "document", 7: "subdocument",
  10: "ping", 11: "xhr", 14: "font", 15: "media", 16: "websocket", 17: "csp_report", 19: "beacon", 20: "fetch", 21: "image",
  22: "manifest", 23: "other", 24: "other" };
const MAX_RECORDS = 1000;
const BODY_LIMIT = 256 * 1024;
const TEXT_MIME = /^(text\/|application\/(json|javascript|x-javascript|xml|xhtml\+xml|x-www-form-urlencoded|graphql|ld\+json|problem\+json|manifest\+json)|image\/svg\+xml)|\+json$|\+xml$/i;
export const SECRET_HEADERS = new Set(["cookie", "set-cookie", "authorization", "proxy-authorization"]);

function headersOf(visit) {
  const out = [];
  try { visit({ visitHeader(name, value) { out.push([name, value]); } }); } catch {}
  return out;
}

export class WorkspaceNetwork {
  #pageFor;
  #byChannel = new Map(); // channelId → { page, record }
  #started = false;

  constructor({ pageForBrowserId }) { this.#pageFor = pageForBrowserId; }

  start() {
    if (this.#started) return;
    this.#started = true;
    for (const topic of TOPICS) Services.obs.addObserver(this, topic);
  }

  stop() {
    if (!this.#started) return;
    this.#started = false;
    for (const topic of TOPICS) { try { Services.obs.removeObserver(this, topic); } catch {} }
    this.#byChannel.clear();
  }

  forget(page) {
    for (const [id, entry] of this.#byChannel) if (entry.page === page) this.#byChannel.delete(id);
  }

  #page(channel) {
    let context = null;
    try {
      const info = channel.loadInfo;
      context = info.targetBrowsingContext ?? info.browsingContext ?? info.frameBrowsingContext ?? info.associatedBrowsingContext;
    } catch {}
    if (!context) return null;
    try { return this.#pageFor(context.top.browserId); } catch { return null; }
  }

  observe(subject, topic) {
    let channel;
    try { channel = subject.QueryInterface(Ci.nsIHttpChannel); } catch { return; }
    try {
      if (topic === "http-on-modify-request") this.#request(channel);
      else if (topic === "http-on-stop-request") this.#stop(channel);
      else this.#response(channel, topic !== "http-on-examine-response");
    } catch (error) { console.error("AxioSozo workspace: network", error); }
  }

  #request(channel) {
    const page = this.#page(channel);
    if (!page) return;
    for (const [name, value] of Object.entries(page.extraHeaders ?? {})) {
      try { channel.setRequestHeader(name, value, false); } catch {}
    }
    const existing = this.#byChannel.get(channel.channelId);
    if (existing) { // a redirect keeps the channel id
      existing.record.redirects = (existing.record.redirects ?? 0) + 1;
      existing.record.url = channel.URI.spec;
      return;
    }
    let type = "other";
    try { type = RESOURCE_TYPES[channel.loadInfo.externalContentPolicyType] ?? "other"; } catch {}
    const record = { id: page.nextRequestId++, url: channel.URI.spec, method: channel.requestMethod, type, status: null, statusText: "",
      mime: "", startedAt: Date.now(), durationMs: null, fromCache: false, failed: null, size: null, navigation: page.navigation,
      requestHeaders: headersOf(visitor => channel.visitRequestHeaders(visitor)), responseHeaders: [], body: null, bodyTruncated: false };
    page.network.push(record);
    if (page.network.length > MAX_RECORDS) page.network.splice(0, page.network.length - MAX_RECORDS);
    this.#byChannel.set(channel.channelId, { page, record });
    if (this.#byChannel.size > 5000) {
      for (const id of this.#byChannel.keys()) { this.#byChannel.delete(id); if (this.#byChannel.size <= 4000) break; }
    }
  }

  #response(channel, cached) {
    const entry = this.#byChannel.get(channel.channelId);
    if (!entry) return;
    const { record, page } = entry;
    try { record.status = channel.responseStatus; record.statusText = channel.responseStatusText; } catch {}
    try { record.mime = channel.contentType || ""; } catch {}
    record.fromCache = cached;
    record.responseHeaders = headersOf(visitor => channel.visitResponseHeaders(visitor));
    if (page.captureBodies && TEXT_MIME.test(record.mime) && channel instanceof Ci.nsITraceableChannel) this.#tee(channel, entry);
  }

  #tee(channel, entry) {
    try {
      const storage = Cc["@mozilla.org/storagestream;1"].createInstance(Ci.nsIStorageStream);
      storage.init(8192, BODY_LIMIT);
      const sink = storage.getOutputStream(0);
      const tee = Cc["@mozilla.org/network/stream-listener-tee;1"].createInstance(Ci.nsIStreamListenerTee);
      const original = channel.setNewListener(tee, true);
      tee.init(original, sink, null);
      entry.storage = storage;
      entry.sink = sink;
      let charset = "";
      try { charset = channel.contentCharset; } catch {}
      entry.charset = charset || "utf-8";
    } catch (error) { /* body capture is best effort; the page load is untouched */ }
  }

  #stop(channel) {
    const entry = this.#byChannel.get(channel.channelId);
    if (!entry) return;
    this.#byChannel.delete(channel.channelId);
    const { record } = entry;
    record.durationMs = Date.now() - record.startedAt;
    try { if (!Components.isSuccessCode(channel.status)) record.failed = errorName(channel.status); } catch {}
    try { record.size = channel.decodedBodySize || channel.transferSize || null; } catch {}
    if (entry.storage) {
      try {
        try { entry.sink.close(); } catch {}
        const length = entry.storage.length;
        if (length > 0) {
          const input = Cc["@mozilla.org/binaryinputstream;1"].createInstance(Ci.nsIBinaryInputStream);
          input.setInputStream(entry.storage.newInputStream(0));
          const bytes = new Uint8Array(input.readByteArray(length));
          let decoder;
          try { decoder = new TextDecoder(entry.charset); } catch { decoder = new TextDecoder(); }
          record.body = decoder.decode(bytes);
          record.bodyTruncated = record.size !== null && record.size > length;
        }
      } catch {}
    }
  }
}

function errorName(status) {
  for (const [name, value] of Object.entries(Cr)) if (value === status) return name;
  return "0x" + (status >>> 0).toString(16);
}
