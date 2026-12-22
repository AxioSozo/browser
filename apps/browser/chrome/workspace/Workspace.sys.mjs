/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. https://mozilla.org/MPL/2.0/ */

// Agent workspace: the agent browser, built into AxioSozo
// (contracts/agent-workspace-v1.md, docs/AGENT_WORKSPACE.md).
//
// Runs only in a profile whose role is "agent" (axiosozo/profile-role.json,
// written by `axiosozo-agent setup`). It owns one local endpoint; agents
// connect through the MCP bridge. Every tab has one owner: an agent session,
// the human, or the browser itself. An agent sees, reads and drives only its
// own tabs. Every tab belongs to one identity (a cookie jar).
//
// This module set is self-contained: it uses Gecko and tabbrowser APIs only,
// no other AxioSozo module, so it can be loaded into any Gecko 160 browser.

import { WorkspaceListener, unixSocketsAvailable, UNIX_PATH_LIMIT } from "./WorkspaceTransport.sys.mjs";
import { WorkspaceIdentities, IdentityError, hostOf } from "./WorkspaceIdentities.sys.mjs";
import { WorkspaceNetwork, SECRET_HEADERS } from "./WorkspaceNetwork.sys.mjs";

const { setTimeout, clearTimeout, setInterval, clearInterval } = ChromeUtils.importESModule("resource://gre/modules/Timer.sys.mjs");
const { AppConstants } = ChromeUtils.importESModule("resource://gre/modules/AppConstants.sys.mjs");

export const PROTOCOL_VERSION = 1;
const ACTOR = "AxioSozoWorkspacePage";
const PAGES_KEY = "axiosozo:workspace:pages";
const ROLE_FILE = ["axiosozo", "profile-role.json"];
const STATE_FILE = "sessions.json";
const XHTML = "http://www.w3.org/1999/xhtml";

const LIMITS = Object.freeze({ connections: 32, sessions: 16, pagesPerSession: 24, consoleMessages: 1000, parkMs: 10 * 60 * 1000,
  navigationMs: 15000, maxNavigationMs: 120000, actionSettleMs: 5000, screenshotHeight: 16384, takeoverMs: 15 * 60 * 1000,
  loginWaitMs: 5 * 60 * 1000, maxLoginWaitMs: 60 * 60 * 1000, loginExpiryMs: 24 * 60 * 60 * 1000 });
const READ_QUERIES = new Set(["snapshot", "info", "rect", "styles", "waitFor"]);
const ALLOWED_SCHEMES = new Set(["http:", "https:", "file:", "data:", "blob:", "view-source:"]);
const PRIVATE_HOST = /^(localhost|.*\.localhost|.*\.local|.*\.test|.*\.internal|127\.\d+\.\d+\.\d+|10\.\d+\.\d+\.\d+|192\.168\.\d+\.\d+|172\.(1[6-9]|2\d|3[01])\.\d+\.\d+|\[::1\]|::1)$/i;

export class WorkspaceError extends Error {
  constructor(code, message, data) { super(message || code); this.code = code; if (data !== undefined) this.data = data; }
}
// Node.ownerGlobal became Node.documentGlobal in Gecko 160.
const windowOf = node => node.documentGlobal ?? node.ownerGlobal ?? node.ownerDocument?.defaultView ?? null;
const fail = (code, message, data) => { throw new WorkspaceError(code, message, data); };
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
// Used where an asynchronous write would not finish: the browser is quitting.
function writeFileNow(path, text) {
  const file = Cc["@mozilla.org/file/local;1"].createInstance(Ci.nsIFile);
  file.initWithPath(path);
  const stream = Cc["@mozilla.org/network/file-output-stream;1"].createInstance(Ci.nsIFileOutputStream);
  stream.init(file, 0x02 | 0x08 | 0x20, 0o600, 0);
  const out = Cc["@mozilla.org/intl/converter-output-stream;1"].createInstance(Ci.nsIConverterOutputStream);
  out.init(stream, "UTF-8");
  out.writeString(text);
  out.close();
}
const randomToken = () => (Services.uuid.generateUUID().toString() + Services.uuid.generateUUID().toString()).replace(/[^0-9a-f]/g, "");

function intParam(value, fallback, min, max) {
  if (value === undefined || value === null) return fallback;
  const number = Number(value);
  if (!Number.isFinite(number)) fail("INVALID_PARAMS", "expected a number");
  return Math.min(max, Math.max(min, Math.round(number)));
}

class WorkspaceService {
  #state = "off";            // off | starting | on | failed
  #starting = null;
  #reason = null;
  #profileDir = null;
  #home = null;
  #listener = null;
  #endpoint = null;
  #token = null;
  #identities = null;
  #network = null;
  #sessions = new Map();     // id → session
  #connections = new Set();
  #pages = new Map();        // id → page
  #byBrowser = new WeakMap();
  #byBrowserId = new Map();
  #nextPage = 1;
  #nextSession = 1;
  #windows = new Set();
  #creating = 0;
  #metrics = [];
  #logins = new Map();
  #nextLogin = 1;
  #sweeper = null;
  #focused = null;           // page that holds the focus token
  #answering = false;        // true while this module presses a dialog button
  #startedAt = null;
  #listeners = new Set();    // UI observers (agents page)
  #saved = null;             // sessions and tabs of the previous run, until they are reopened
  #saveTimer = null;
  #quitting = false;

  // ── lifecycle ─────────────────────────────────────────────────────────────
  get state() { return this.#state; }
  get identities() { return this.#identities; }

  /** Called by the browser for every normal window. Starts the workspace when the profile's role is "agent". */
  async attachWindow(window) {
    try {
      if (this.#state === "off" && !this.#starting) this.#starting = this.#start();
      await this.#starting;
      if (this.#state !== "on") return false;
      this.#adoptWindow(window);
      if (this.#saved) this.#reopen(window);
      return true;
    } catch (error) {
      console.error("AxioSozo workspace: start failed", error);
      return false;
    }
  }

  async #readRole() {
    const profile = Services.dirsvc.get("ProfD", Ci.nsIFile).path;
    try {
      const role = await IOUtils.readJSON(PathUtils.join(profile, ...ROLE_FILE));
      if (role?.role === "agent") return { profile, home: typeof role.home === "string" && role.home ? role.home : PathUtils.parent(profile) };
    } catch {}
    return null;
  }

  async #start() {
    const role = await this.#readRole();
    if (!role) { this.#state = "off"; this.#reason = "profile role is not agent"; return; }
    this.#state = "starting";
    try {
      this.#profileDir = role.profile;
      this.#home = role.home;
      await IOUtils.makeDirectory(this.#home, { ignoreExisting: true });
      await IOUtils.makeDirectory(PathUtils.join(this.#home, "uploads"), { ignoreExisting: true });
      this.#saved = await this.#readSaved();
      this.#identities = new WorkspaceIdentities(this.#profileDir);
      await this.#identities.load({ keepScratchOf: new Set((this.#saved?.sessions ?? []).map(session => session.id)) });
      this.#identities.onChange = () => this.#notify();
      ChromeUtils.registerWindowActor(ACTOR, {
        parent: { esModuleURI: new URL("./WorkspacePageParent.sys.mjs", import.meta.url).href },
        child: { esModuleURI: new URL("./WorkspacePageChild.sys.mjs", import.meta.url).href, events: { DOMWindowCreated: {} } },
        allFrames: true, safeForUntrustedWebProcess: true, messageManagerGroups: ["browsers"],
      });
      this.#network = new WorkspaceNetwork({ pageForBrowserId: id => this.#byBrowserId.get(id) ?? null });
      this.#network.start();
      this.#token = randomToken();
      this.#listener = new WorkspaceListener({ onConnection: (connection, closed) => this.#connected(connection, closed) });
      const wanted = Services.env.get("AXIOSOZO_AGENT_TRANSPORT") || Services.prefs.getStringPref("axiosozo.workspace.transport", "auto");
      const socketPath = PathUtils.join(this.#home, "s");
      let endpoint;
      if (wanted !== "tcp" && unixSocketsAvailable() && new TextEncoder().encode(socketPath).length <= UNIX_PATH_LIMIT) {
        endpoint = this.#listener.listenUnix(socketPath);
      } else {
        endpoint = this.#listener.listenTcp();
      }
      this.#startedAt = new Date().toISOString();
      this.#endpoint = { version: PROTOCOL_VERSION, ...endpoint, token: this.#token, pid: Services.appinfo.processID, profile: this.#profileDir,
        home: this.#home, headless: this.#headless, startedAt: this.#startedAt,
        app: { name: Services.appinfo.name, version: Services.appinfo.version, gecko: Services.appinfo.platformVersion, os: Services.appinfo.OS } };
      const file = PathUtils.join(this.#home, "endpoint.json");
      await IOUtils.writeUTF8(file, JSON.stringify(this.#endpoint, null, 2) + "\n", { tmpPath: file + ".tmp" });
      try { await IOUtils.setPermissions(file, 0o600); } catch {}
      Services.obs.addObserver(this, "quit-application");
      Services.obs.addObserver(this, "quit-application-granted");
      this.#sweeper = setInterval(() => this.#sweep(), 2000);
      this.#state = "on";
    } catch (error) {
      this.#state = "failed";
      this.#reason = String(error?.message ?? error);
      try { this.#listener?.close(); } catch {}
      throw error;
    }
  }

  observe(_subject, topic) {
    // Windows close after this point; the tabs they take with them must stay in the saved state.
    this.#saveNow();
    if (topic === "quit-application") this.#shutdown();
  }

  // ── sessions and tabs across a restart ────────────────────────────────────
  // The browser may be restarted under working agents (a sign-in needs a
  // window, an update, a crash). Sessions and their tabs are written to
  // <home>/sessions.json; the next start reopens them, parked, with the same
  // session and page ids, and the agents' bridges resume them. A page comes
  // back at its address, reloaded: what was typed into it is gone.
  #snapshotState() {
    const sessions = [...this.#sessions.values()].map(session => ({ id: session.id, resume: session.resume, agent: session.agent, version: session.version,
      title: session.title, cwd: session.cwd, defaultIdentity: session.defaultIdentity, startedAt: session.startedAt,
      pages: this.#ownedPages(session, true).map(page => {
        let url = "about:blank";
        try { url = page.browser.currentURI?.spec ?? url; } catch {}
        // A page that was sent somewhere and has not arrived yet is saved with where it was going.
        if (url === "about:blank" && page.wantedUrl) url = page.wantedUrl;
        return { id: page.id, url, identity: page.identity.key, ...(page.identity.kind === "scratch" ? { scratch: page.identity.name } : {}), viewport: page.viewport, initScript: page.initScript, openedBy: page.openedBy ?? null };
      }) }));
    return { v: 1, savedAt: Date.now(), nextPage: this.#nextPage, nextSession: this.#nextSession, sessions };
  }

  #saveSoon() {
    if (this.#quitting || this.#state !== "on" || this.#saved || this.#saveTimer) return;
    this.#saveTimer = setTimeout(() => {
      this.#saveTimer = null;
      if (this.#quitting || this.#state !== "on") return;
      const file = PathUtils.join(this.#home, STATE_FILE);
      IOUtils.writeUTF8(file, JSON.stringify(this.#snapshotState()), { tmpPath: file + ".tmp" })
        .then(() => IOUtils.setPermissions(file, 0o600)).catch(() => {});
    }, 250);
  }

  #saveNow() {
    if (this.#quitting || this.#state !== "on") return;
    this.#quitting = true;
    clearTimeout(this.#saveTimer);
    if (this.#saved) return; // nothing was reopened yet: the file on disk is still the truth
    try { writeFileNow(PathUtils.join(this.#home, STATE_FILE), JSON.stringify(this.#snapshotState())); }
    catch (error) { console.error("AxioSozo workspace: saving sessions", error); }
  }

  async #readSaved() {
    const file = PathUtils.join(this.#home, STATE_FILE);
    let saved = null;
    try { saved = await IOUtils.readJSON(file); } catch {}
    const maxAge = Services.prefs.getIntPref("axiosozo.workspace.parkSeconds", LIMITS.parkMs / 1000) * 1000;
    if (saved?.v !== 1 || !Array.isArray(saved.sessions) || !saved.sessions.length || !(Date.now() - saved.savedAt < maxAge)) {
      try { await IOUtils.remove(file, { ignoreAbsent: true }); } catch {}
      return null;
    }
    return saved;
  }

  #reopen(window) {
    const saved = this.#saved;
    if (!saved) return;
    this.#nextPage = Math.max(this.#nextPage, Number(saved.nextPage) || 1);
    this.#nextSession = Math.max(this.#nextSession, Number(saved.nextSession) || 1);
    for (const item of saved.sessions.slice(0, LIMITS.sessions)) {
      if (typeof item?.id !== "string" || typeof item.resume !== "string" || this.#sessions.has(item.id)) continue;
      const session = { id: item.id, resume: item.resume, agent: String(item.agent || "agent").slice(0, 40), version: String(item.version || "").slice(0, 32),
        title: String(item.title || "").slice(0, 120), cwd: typeof item.cwd === "string" ? item.cwd : null, startedAt: Number(item.startedAt) || Date.now(),
        calls: 0, lastCall: null, link: null, parkTimer: null, defaultIdentity: item.defaultIdentity ?? null, uploadRoots: [], reopened: true };
      if (session.cwd) session.uploadRoots = [session.cwd];
      this.#sessions.set(session.id, session);
      this.#nextSession = Math.max(this.#nextSession, (Number(session.id.slice(2)) || 0) + 1);
      for (const entry of (Array.isArray(item.pages) ? item.pages : []).slice(0, LIMITS.pagesPerSession)) {
        if (!Number.isInteger(entry.id) || this.#pages.has(entry.id)) continue;
        let identity = this.#identities.find(String(entry.identity));
        // A throwaway jar made moments before a crash may not have reached the disk: the page comes back in a fresh one.
        if (!identity && typeof entry.scratch === "string") {
          try {
            identity = this.#identities.all().find(record => record.kind === "scratch" && record.owner === session.id && record.name === entry.scratch)
              ?? this.#identities.create({ name: entry.scratch, kind: "scratch", createdBy: "agent", owner: session.id });
          } catch (error) { console.error("AxioSozo workspace: reopening a throwaway jar", error); }
        }
        if (!identity) continue;
        try {
          let uri = Services.io.newURI("about:blank");
          try { if (!/^(blob|data):/.test(entry.url)) uri = this.#checkUrl(entry.url); } catch {}
          let tab;
          this.#creating++;
          try {
            tab = window.gBrowser.addTab("about:blank", { triggeringPrincipal: Services.scriptSecurityManager.getSystemPrincipal(),
              userContextId: identity.userContextId, inBackground: true, skipAnimation: true, skipRoute: true });
          } finally { this.#creating--; }
          const page = this.#registerPage(tab, { owner: session.id, identity, id: entry.id });
          page.reopened = true;
          if (entry.openedBy) page.openedBy = entry.openedBy;
          if (typeof entry.initScript === "string" && entry.initScript) { page.initScript = entry.initScript; this.#syncShared(); }
          if (entry.viewport?.width) this.#resize(page, entry.viewport.width, entry.viewport.height).catch(() => {});
          if (uri.spec !== "about:blank") this.#load(page, uri, 0);
        } catch (error) { console.error("AxioSozo workspace: reopening a page", error); }
      }
      this.#park(session, null);
    }
    this.#saved = null;
    this.#saveSoon();
  }

  #shutdown() {
    if (this.#state !== "on") return;
    this.#state = "off";
    clearInterval(this.#sweeper);
    for (const connection of [...this.#connections]) { try { connection.close(); } catch {} }
    try { this.#listener?.close(); } catch {}
    try { this.#network?.stop(); } catch {}
    try {
      const file = Cc["@mozilla.org/file/local;1"].createInstance(Ci.nsIFile);
      file.initWithPath(PathUtils.join(this.#home, "endpoint.json"));
      if (file.exists()) file.remove(false);
    } catch {}
  }

  get #headless() {
    try { return Cc["@mozilla.org/gfx/info;1"].getService(Ci.nsIGfxInfo).isHeadless; } catch { return false; }
  }

  // ── windows ───────────────────────────────────────────────────────────────
  #adoptWindow(window) {
    if (this.#windows.has(window)) return;
    this.#windows.add(window);
    const { gBrowser } = window;
    const tabs = gBrowser.tabContainer;
    const onOpen = event => this.#tabOpened(window, event.target);
    const onClose = event => { const page = this.#byBrowser.get(event.target.linkedBrowser); if (page) this.#forgetPage(page, "closed"); };
    const onSelect = () => this.#notify();
    const onInput = event => this.#humanInput(window, event);
    tabs.addEventListener("TabOpen", onOpen);
    tabs.addEventListener("TabClose", onClose);
    tabs.addEventListener("TabSelect", onSelect);
    gBrowser.tabpanels.addEventListener("mousedown", onInput, true);
    gBrowser.tabpanels.addEventListener("keydown", onInput, true);
    window.addEventListener("unload", () => {
      this.#windows.delete(window);
      for (const page of [...this.#pages.values()]) if (windowOf(page.browser) === window) this.#forgetPage(page, "closed");
    }, { once: true });
    window.document.documentElement.setAttribute("axiosozo-agent-workspace", "true");
  }

  #window() {
    for (const window of this.#windows) if (!window.closed && window.gBrowser) return window;
    const recent = Services.wm.getMostRecentWindow("navigator:browser");
    if (recent && !recent.closed && recent.gBrowser && !recent.gBrowser.selectedBrowser?.browsingContext?.usePrivateBrowsing) {
      this.#adoptWindow(recent);
      return recent;
    }
    fail("UNAVAILABLE", "the agent workspace has no browser window");
  }

  // The person can close the last window (on macOS the browser keeps running without one, for instance
  // after a sign-in). Agents then get a new window instead of an error. One opening at a time.
  #opening = null;
  async #windowReady() {
    try { return this.#window(); } catch (error) { if (error.code !== "UNAVAILABLE") throw error; }
    this.#opening ??= (async () => {
      const { BrowserWindowTracker } = ChromeUtils.importESModule("resource:///modules/BrowserWindowTracker.sys.mjs");
      await BrowserWindowTracker.promiseOpenWindow({ private: false });
    })().finally(() => { this.#opening = null; });
    await this.#opening;
    return this.#window();
  }

  // ── connections and sessions ──────────────────────────────────────────────
  #connected(connection, closed) {
    if (this.#connections.size >= LIMITS.connections) { connection.close(); closed(); return; }
    this.#connections.add(connection);
    const link = { connection, session: null, admin: false };
    const helloTimer = setTimeout(() => { if (!link.session && !link.admin) connection.close(); }, 10000);
    connection.onMessage = message => this.#message(link, message);
    connection.onClose = () => {
      clearTimeout(helloTimer);
      this.#connections.delete(connection);
      closed();
      if (link.session) this.#park(link.session, link);
    };
  }

  #message(link, message) {
    const { connection } = link;
    if (!message || typeof message !== "object") { connection.close(); return; }
    if (message.type === "hello") { this.#hello(link, message); return; }
    if (!link.session && !link.admin) { connection.close(); return; }
    if (!Number.isInteger(message.id) || typeof message.method !== "string") {
      connection.send({ v: PROTOCOL_VERSION, id: message.id ?? null, error: { code: "INVALID_REQUEST", message: "expected {id, method, params}" } });
      return;
    }
    const started = ChromeUtils.now();
    this.#dispatch(link, message.method, message.params ?? {}).then(
      result => { this.#metric(link, message.method, started, "OK"); connection.send({ v: PROTOCOL_VERSION, id: message.id, result: result ?? null }); },
      error => {
        const known = error instanceof WorkspaceError || error instanceof IdentityError || typeof error?.code === "string";
        if (!known) console.error("AxioSozo workspace:", message.method, error);
        const code = known ? error.code : "INTERNAL";
        this.#metric(link, message.method, started, code);
        const reply = { code, message: String(error?.message ?? error) };
        if (error?.data !== undefined) reply.data = error.data;
        connection.send({ v: PROTOCOL_VERSION, id: message.id, error: reply });
      });
  }

  #metric(link, method, started, code) {
    this.#metrics.push({ at: Date.now(), session: link.session?.id ?? "admin", method, ms: Math.round(ChromeUtils.now() - started), code });
    if (this.#metrics.length > 2048) this.#metrics.splice(0, this.#metrics.length - 2048);
    if (link.session) { link.session.lastCall = { method, code, at: Date.now() }; link.session.calls++; }
  }

  #hello(link, message) {
    const { connection } = link;
    const refuse = (code, text) => { connection.send({ v: PROTOCOL_VERSION, type: "refused", code, message: text }).then(() => connection.close()); };
    if (link.session || link.admin) return refuse("INVALID_REQUEST", "hello was already sent");
    if (message.v !== PROTOCOL_VERSION) return refuse("VERSION", `this browser speaks protocol ${PROTOCOL_VERSION}`);
    if (this.#endpoint.transport === "tcp" && message.token !== this.#token) return refuse("NOT_AUTHORIZED", "missing or wrong endpoint token");
    const client = message.client ?? {};
    const browser = { name: Services.appinfo.name, version: Services.appinfo.version, gecko: Services.appinfo.platformVersion,
      os: Services.appinfo.OS, headless: this.#headless };
    if (message.role === "admin") {
      link.admin = true;
      connection.send({ v: PROTOCOL_VERSION, type: "welcome", role: "admin", browser });
      return undefined;
    }
    if (message.role !== "agent") return refuse("INVALID_REQUEST", "role must be agent or admin");
    let session = null;
    if (typeof message.resume === "string" && message.resume) {
      session = [...this.#sessions.values()].find(item => item.resume === message.resume) ?? null;
      if (session?.link) { try { session.link.connection.close(); } catch {} }
    }
    if (!session) {
      if (this.#sessions.size >= LIMITS.sessions) return refuse("BUSY", "too many agent sessions");
      session = { id: `s_${this.#nextSession++}`, resume: randomToken(), agent: String(client.agent || "agent").slice(0, 40),
        version: String(client.version || "").slice(0, 32), title: "", cwd: null, startedAt: Date.now(), calls: 0, lastCall: null,
        link: null, parkTimer: null, defaultIdentity: null, uploadRoots: [] };
      this.#sessions.set(session.id, session);
    }
    clearTimeout(session.parkTimer);
    session.parkTimer = null;
    session.link = link;
    link.session = session;
    if (typeof message.title === "string") session.title = message.title.slice(0, 120);
    if (typeof message.cwd === "string" && PathUtils.isAbsolute(message.cwd)) { session.cwd = message.cwd; session.uploadRoots = [message.cwd]; }
    if (typeof message.identity === "string" && message.identity) {
      const record = this.#identities.find(message.identity);
      if (record?.agents) session.defaultIdentity = record.key;
    }
    connection.send({ v: PROTOCOL_VERSION, type: "welcome", role: "agent", session: session.id, resume: session.resume, browser,
      pages: this.#ownedPages(session).length, uploads: PathUtils.join(this.#home, "uploads"), ...(session.reopened ? { reopened: true } : {}) });
    session.reopened = false;
    this.#notify();
    return undefined;
  }

  // A dropped connection parks the session: its tabs stay, owned and unseen, until it resumes or the park time passes.
  #park(session, link) {
    if (session.link !== link) return;
    session.link = null;
    clearTimeout(session.parkTimer);
    session.parkTimer = setTimeout(() => this.#endSession(session), Services.prefs.getIntPref("axiosozo.workspace.parkSeconds", LIMITS.parkMs / 1000) * 1000);
    this.#notify();
  }

  async #endSession(session) {
    if (!this.#sessions.has(session.id)) return;
    clearTimeout(session.parkTimer);
    this.#sessions.delete(session.id);
    try { session.link?.connection.close(); } catch {}
    for (const page of this.#ownedPages(session, true)) this.#closePage(page);
    for (const login of this.#logins.values()) login.waiters.delete(session.id);
    try { await this.#identities.removeOwned(session.id); } catch (error) { console.error(error); }
    this.#notify();
  }

  // ── pages ─────────────────────────────────────────────────────────────────
  #ownedPages(session, includeTaken = false) {
    return [...this.#pages.values()].filter(page => page.owner === session.id || (includeTaken && page.previousOwner === session.id));
  }

  #page(session, pageId) {
    const page = this.#pages.get(Number(pageId));
    // Another owner's page and a page that never existed look the same.
    if (!page || (page.owner !== session.id && page.previousOwner !== session.id)) fail("NO_PAGE", `no page with id ${pageId}; call list_pages`);
    if (page.owner !== session.id) {
      fail("HUMAN_IN_CONTROL", "a person took over this tab; it comes back when they give it back", { retry_after: 30 });
    }
    return page;
  }

  #registerPage(tab, { owner, identity, kind = "agent", id = null }) {
    const browser = tab.linkedBrowser;
    if (id !== null) this.#nextPage = Math.max(this.#nextPage, id + 1);
    const page = { id: id ?? this.#nextPage++, tab, browser, owner, previousOwner: null, identity, kind, createdAt: Date.now(), lastUsed: Date.now(),
      awake: false, console: [], nextConsoleId: 1, network: [], nextRequestId: 1, navigation: 0, loadSeq: 0, loading: false, waiters: new Set(),
      frames: new Map(), nextFrame: 1, focusFrame: null, extraHeaders: null, captureBodies: Services.prefs.getBoolPref("axiosozo.workspace.captureBodies", true),
      initScript: null, queue: Promise.resolve(), listener: null, viewport: null, takeoverTimer: null, lastAction: null };
    page.listener = {
      QueryInterface: ChromeUtils.generateQI(["nsIWebProgressListener", "nsISupportsWeakReference"]),
      onStateChange: (progress, _request, flags) => {
        if (!progress.isTopLevel || !(flags & Ci.nsIWebProgressListener.STATE_IS_NETWORK)) return;
        if (flags & Ci.nsIWebProgressListener.STATE_START) { page.loading = true; page.loadSeq++; }
        else if (flags & Ci.nsIWebProgressListener.STATE_STOP) page.loading = false;
        for (const wake of [...page.waiters]) wake();
        this.#notify();
      },
      onLocationChange: (progress, _request, _location, flags) => {
        if (!progress.isTopLevel) return;
        if (_location?.spec !== "about:blank") page.wantedUrl = null;
        if (!(flags & Ci.nsIWebProgressListener.LOCATION_CHANGE_SAME_DOCUMENT)) {
          page.navigation++;
          // The network log of "this navigation" starts at the document request that led here.
          let first = page.nextRequestId;
          for (let index = page.network.length - 1; index >= 0; index--) {
            if (page.network[index].type === "document") { first = page.network[index].id; break; }
          }
          page.sinceRequest = first;
          page.frames.clear();
          page.focusFrame = null;
        }
        for (const wake of [...page.waiters]) wake();
        this.#saveSoon();
      },
      onProgressChange() {}, onStatusChange() {}, onSecurityChange() {}, onContentBlockingEvent() {},
    };
    browser.addProgressListener(page.listener, Ci.nsIWebProgress.NOTIFY_STATE_NETWORK | Ci.nsIWebProgress.NOTIFY_LOCATION);
    this.#pages.set(page.id, page);
    this.#byBrowser.set(browser, page);
    this.#byBrowserId.set(browser.browserId, page);
    this.#syncShared();
    tab.setAttribute("axiosozo-agent-owner", owner);
    this.#notify();
    return page;
  }

  #syncShared() {
    const map = new Map();
    for (const page of this.#pages.values()) map.set(page.browser.browserId, { initScript: page.initScript });
    Services.ppmm.sharedData.set(PAGES_KEY, map);
    Services.ppmm.sharedData.flush();
  }

  #forgetPage(page, _why) {
    if (!this.#pages.delete(page.id)) return;
    this.#byBrowserId.delete(page.browser.browserId);
    this.#byBrowser.delete(page.browser);
    try { page.browser.removeProgressListener(page.listener); } catch {}
    clearTimeout(page.takeoverTimer);
    this.#network.forget(page);
    if (this.#focused === page) this.#focused = null;
    for (const wake of [...page.waiters]) wake();
    for (const login of this.#logins.values()) if (login.page === page) this.#resolveLogin(login, login.state === "waiting" ? "signed_in" : login.state);
    this.#syncShared();
    this.#notify();
  }

  #closePage(page) {
    const { tab } = page;
    this.#forgetPage(page, "closed");
    try {
      const { gBrowser } = windowOf(tab);
      // The window keeps one tab so that it never closes with its last agent page.
      if (gBrowser.tabs.length <= 1) gBrowser.addTrustedTab("about:blank", { skipAnimation: true, inBackground: true });
      gBrowser.removeTab(tab, { skipPermitUnload: true, animate: false });
    } catch (error) { console.error("AxioSozo workspace: close tab", error); }
  }

  // A tab opened by an agent page (window.open, target=_blank) belongs to the same owner and identity.
  #tabOpened(window, tab) {
    if (this.#creating) return;
    let opener = null;
    try { opener = tab.linkedBrowser.browsingContext?.opener?.top?.embedderElement ?? null; } catch {}
    const parent = (opener && this.#byBrowser.get(opener)) || (tab.openerTab && this.#byBrowser.get(tab.openerTab.linkedBrowser))
      || (tab.owner && tab.owner === window.gBrowser.selectedTab && this.#byBrowser.get(tab.owner.linkedBrowser) && tab.linkedBrowser.browsingContext?.opener
        ? this.#byBrowser.get(tab.owner.linkedBrowser) : null);
    if (!parent || parent.kind !== "agent") return;
    const session = this.#sessions.get(parent.owner);
    if (!session || this.#ownedPages(session).length >= LIMITS.pagesPerSession) return;
    const page = this.#registerPage(tab, { owner: parent.owner, identity: parent.identity });
    page.openedBy = parent.id;
    this.#wake(page);
  }

  consoleMessage(browser, entry) {
    const page = this.#byBrowser.get(browser);
    if (!page) return;
    page.console.push({ id: page.nextConsoleId++, type: String(entry.type || "log"), text: String(entry.text ?? "").slice(0, 10000),
      url: String(entry.url ?? "").slice(0, 2048), line: Number(entry.line) || 0, stack: String(entry.stack ?? "").slice(0, 4000),
      time: Number(entry.time) || Date.now(), navigation: page.navigation });
    if (page.console.length > LIMITS.consoleMessages) page.console.splice(0, page.console.length - LIMITS.consoleMessages);
  }

  // ── rendering and focus ───────────────────────────────────────────────────
  // An agent tab is "awake" while it is being used: its document is active
  // (timers and animation frames run, it reports itself visible) although the
  // tab is not the selected one. Idle tabs go back to sleep and cost nothing.
  #wake(page) {
    page.lastUsed = Date.now();
    const { browser } = page;
    try {
      browser.zenModeActive = true; // Zen: the tab switcher leaves this browser active
      if (!page.awake || !browser.browsingContext.isActive) {
        browser.renderLayers = true;
        browser.browsingContext.isActive = true;
      }
      page.awake = true;
    } catch (error) { console.error("AxioSozo workspace: wake", error); }
  }

  #sweep() {
    const idle = Services.prefs.getIntPref("axiosozo.workspace.idleSeconds", 30) * 1000;
    const now = Date.now();
    for (const page of this.#pages.values()) {
      if (!page.awake) continue;
      const selected = page.tab.selected;
      if (now - page.lastUsed > idle && !page.loading) {
        page.awake = false;
        try {
          page.browser.zenModeActive = false;
          if (!selected) { page.browser.browsingContext.isActive = false; page.browser.renderLayers = false; }
        } catch {}
      } else if (!selected) {
        try { if (!page.browser.browsingContext.isActive) { page.browser.renderLayers = true; page.browser.browsingContext.isActive = true; } } catch {}
      }
    }
    for (const login of [...this.#logins.values()]) {
      if (now - login.createdAt > LIMITS.loginExpiryMs && login.state === "waiting") this.#resolveLogin(login, "expired");
      else if (login.state !== "waiting" && now - login.resolvedAt > 3600 * 1000) this.#logins.delete(login.id);
    }
  }

  // Input needs real focus: the page must be the selected tab of the active
  // window. With focusmanager.testmode (set in the agent profile) this never
  // touches the system's focus.
  async #focus(page) {
    const window = windowOf(page.browser);
    const { gBrowser } = window;
    let changed = this.#focused !== page;
    if (gBrowser.selectedTab !== page.tab) { gBrowser.selectedTab = page.tab; changed = true; }
    const testMode = Services.prefs.getBoolPref("focusmanager.testmode", false);
    if (Services.focus.activeWindow !== window && (testMode || this.#headless)) { try { window.focus(); } catch {} changed = true; }
    if (Services.focus.focusedElement !== page.browser) { try { page.browser.focus(); } catch {} changed = true; }
    this.#focused = page;
    if (!changed) return;
    this.#wake(page);
    for (let attempt = 0; attempt < 25; attempt++) {
      try {
        const info = await this.#ask(page.browser.browsingContext, "info", {});
        if (info.hasFocus) return;
      } catch { return; }
      await sleep(20);
    }
  }

  // ── takeover ──────────────────────────────────────────────────────────────
  // Synthetic agent input is created inside the content process and never
  // passes through chrome, so trusted input seen here comes from a person.
  #humanInput(window, event) {
    // XUL's click() on a dialog button sends trusted mouse events; those are ours, not a person's.
    if (!event.isTrusted || this.#answering) return;
    const browser = window.gBrowser.selectedBrowser;
    const page = this.#byBrowser.get(browser);
    if (!page || page.kind !== "agent") return;
    if (page.owner === "human") { this.#armTakeoverTimer(page); return; }
    this.takeOver(page.id);
  }

  takeOver(pageId) {
    const page = this.#pages.get(pageId);
    if (!page || page.owner === "human" || page.kind !== "agent") return false;
    page.previousOwner = page.owner;
    page.owner = "human";
    page.tab.setAttribute("axiosozo-agent-owner", "human");
    this.#armTakeoverTimer(page);
    const session = this.#sessions.get(page.previousOwner);
    try {
      const box = windowOf(page.browser).gBrowser.getNotificationBox(page.browser);
      box.getNotificationWithValue("axiosozo-takeover")?.close();
      box.appendNotification("axiosozo-takeover", {
        label: `You took over from ${session?.agent ?? "the agent"}. It can't read or type here until you give the tab back.`,
        priority: box.PRIORITY_INFO_HIGH,
      }, [{ label: "Give back", accessKey: "G", callback: () => { this.giveBack(page.id); } }]);
    } catch (error) { console.error(error); }
    this.#notify();
    return true;
  }

  #armTakeoverTimer(page) {
    clearTimeout(page.takeoverTimer);
    page.takeoverTimer = setTimeout(() => this.giveBack(page.id), LIMITS.takeoverMs);
  }

  giveBack(pageId) {
    const page = this.#pages.get(pageId);
    if (!page || page.owner !== "human" || !page.previousOwner) return false;
    clearTimeout(page.takeoverTimer);
    if (!this.#sessions.has(page.previousOwner)) { this.#closePage(page); return true; }
    page.owner = page.previousOwner;
    page.previousOwner = null;
    page.tab.setAttribute("axiosozo-agent-owner", page.owner);
    try { windowOf(page.browser).gBrowser.getNotificationBox(page.browser).getNotificationWithValue("axiosozo-takeover")?.close(); } catch {}
    this.#notify();
    return true;
  }

  // ── actor plumbing ────────────────────────────────────────────────────────
  async #ask(context, name, data, retried = false) {
    let actor;
    try {
      const global = context?.currentWindowGlobal;
      if (!global || global.isClosed) fail("PAGE_UNAVAILABLE", "the page has no document yet");
      actor = global.getActor(ACTOR);
    } catch (error) {
      if (error instanceof WorkspaceError) throw error;
      fail("PAGE_UNAVAILABLE", `this document cannot be driven (${context?.currentURI?.scheme ?? "unknown"}: page)`);
    }
    let reply;
    try { reply = await actor.sendQuery(name, data); }
    catch (error) {
      // The document went away mid-call. Reading can simply look at the new one; acting must not repeat.
      if (!READ_QUERIES.has(name) || retried) fail("PAGE_CHANGED", "the document changed while the call was running; take a new snapshot");
      await sleep(150);
      return this.#ask(context, name, data, true);
    }
    if (reply?.error) fail(reply.error.code, reply.error.message);
    return reply?.ok;
  }

  #frameAlias(page, context) {
    if (context === page.browser.browsingContext) return "0";
    let alias = page.frames.get(context.id);
    if (!alias) { alias = String(page.nextFrame++); page.frames.set(context.id, alias); }
    return alias;
  }

  #frameOf(page, uid) {
    if (typeof uid !== "string" || !/^\d+_\d+$/.test(uid)) fail("INVALID_PARAMS", "uid must come from take_snapshot");
    const alias = uid.split("_")[0];
    if (alias === "0") return page.browser.browsingContext;
    for (const [id, value] of page.frames) {
      if (value === alias) {
        const context = BrowsingContext.get(id);
        if (context && !context.isDiscarded) return context;
      }
    }
    return fail("STALE_UID", `uid ${uid} is no longer on the page; take a new snapshot`);
  }

  #dialog(page) {
    try {
      const box = page.browser.tabDialogBox;
      if (!box) return null;
      for (const manager of [box.getContentDialogManager(), box.getTabDialogManager()]) {
        const dialog = manager?.dialogs?.[0];
        const window = dialog?.frameContentWindow;
        if (window?.Dialog?.ui) {
          const { args, ui } = window.Dialog;
          // alertCheck/confirmCheck carry the "don't show more dialogs" box; confirmEx is a confirm with custom buttons.
          const raw = String(args.promptType || "alert");
          const type = args.inPermitUnload || raw === "beforeunload" ? "beforeunload" : /^prompt(UserAndPass|Password)$/.test(raw) ? "auth" : raw.replace(/(Check|Ex)$/, "");
          return { window, type, message: String(ui.infoBody?.textContent ?? args.text ?? ""),
            defaultValue: raw === "prompt" ? String(args.value ?? "") : undefined };
        }
      }
    } catch {}
    return null;
  }

  #dialogInfo(dialog) {
    return dialog ? { type: dialog.type, message: dialog.message, defaultValue: dialog.defaultValue } : null;
  }

  // A page blocked in alert()/confirm() cannot answer; watch for the dialog while the call runs.
  async #guarded(page, promise) {
    let done = false;
    const settled = promise.then(value => { done = true; return { value }; }, error => { done = true; return { error }; });
    const watch = (async () => {
      while (!done) {
        await sleep(40);
        const dialog = this.#dialog(page);
        if (dialog) return { dialog };
        if (!this.#pages.has(page.id)) return { gone: true };
      }
      return null;
    })();
    const first = await Promise.race([settled, watch]);
    const outcome = first ?? await settled;
    if (outcome.error) throw outcome.error;
    if (outcome.gone) fail("NO_PAGE", "the page was closed");
    if (outcome.dialog) return { dialog: this.#dialogInfo(outcome.dialog) };
    return outcome.value;
  }

  #waitChange(page, ms) {
    return new Promise(resolve => {
      const wake = () => { clearTimeout(timer); page.waiters.delete(wake); resolve(); };
      const timer = setTimeout(wake, ms);
      page.waiters.add(wake);
    });
  }

  /**
   * Waits for a load that started after `sinceSeq` to finish. `pending` (optional) says that the
   * navigation has not committed yet, so a finished load is not the one we wait for (a new tab
   * first reports its initial about:blank). → "complete" | "still_loading" | "dialog" | "closed"
   */
  async #loadSettled(page, sinceSeq, timeoutMs, startGraceMs = 600, pending = null) {
    const deadline = Date.now() + timeoutMs;
    const startBy = Date.now() + startGraceMs;
    for (;;) {
      if (!this.#pages.has(page.id)) return "closed";
      if (this.#dialog(page)) return "dialog";
      const waiting = page.loading || (page.loadSeq === sinceSeq && Date.now() < startBy) || pending?.() === true;
      if (!waiting) return "complete";
      const left = deadline - Date.now();
      if (left <= 0) return page.loading || pending?.() === true ? "still_loading" : "complete";
      await this.#waitChange(page, Math.min(left, page.loading || page.loadSeq !== sinceSeq ? 100 : 40));
    }
  }

  #pageInfo(page, session) {
    let url = "", title = "";
    try { url = page.browser.currentURI?.spec ?? ""; title = page.browser.contentTitle || page.tab.label || ""; } catch {}
    if (url === "about:blank" && page.wantedUrl) { url = page.wantedUrl; title = ""; }
    const info = { pageId: page.id, url, title, loading: page.loading, selected: page.tab.selected,
      identity: { key: page.identity.key, name: page.identity.name } };
    if (page.openedBy) info.openedBy = page.openedBy;
    if (page.reopened) info.reopened = true;
    if (!session) { info.owner = page.owner; info.kind = page.kind; info.awake = page.awake; }
    const dialog = this.#dialogInfo(this.#dialog(page));
    if (dialog) info.dialog = dialog;
    return info;
  }

  #refuseCredentials(page) {
    const mode = Services.prefs.getStringPref("axiosozo.workspace.credentials", "protect-human");
    if (mode === "allow") return false;
    if (mode === "refuse") return true;
    // Jars an agent made are the agent's own; test accounts on local servers are fine everywhere.
    if (page.identity.createdBy === "agent") return false;
    let host = "";
    try { host = page.browser.currentURI.host; } catch { return false; }
    return !PRIVATE_HOST.test(host);
  }

  // ── dispatch ──────────────────────────────────────────────────────────────
  async #dispatch(link, method, params) {
    if (typeof params !== "object" || params === null || Array.isArray(params)) fail("INVALID_PARAMS", "params must be an object");
    if (link.admin) {
      const handler = ADMIN[method];
      if (!handler) fail("UNKNOWN_METHOD", method);
      return handler.call(this, params);
    }
    const session = link.session;
    const handler = METHODS[method];
    if (!handler) fail("UNKNOWN_METHOD", method);
    if (!handler.page) return handler.run.call(this, session, params);
    const page = this.#page(session, params.pageId);
    // One call at a time per page, in arrival order.
    const run = async () => {
      if (!this.#pages.has(page.id)) fail("NO_PAGE", "the page was closed");
      if (page.owner !== session.id) fail("HUMAN_IN_CONTROL", "a person took over this tab", { retry_after: 30 });
      const dialog = this.#dialog(page);
      if (dialog && !handler.dialogOk) {
        fail("DIALOG_OPEN", `${/^[aeiou]/.test(dialog.type) ? "an" : "a"} ${dialog.type} dialog is open: ${JSON.stringify(dialog.message)}. Use handle_dialog first.`, { dialog: this.#dialogInfo(dialog) });
      }
      // A minimized window gets no animation frames: its pages stop updating. Bring it back (not to the front).
      const window = windowOf(page.browser);
      if (window.windowState === window.STATE_MINIMIZED) { try { window.restore(); } catch {} }
      this.#wake(page);
      page.lastAction = { method, at: Date.now() };
      // A page reopened after a restart is on its way to its address; reading or reloading it now would catch the empty tab.
      if (page.reopened && page.wantedUrl && method !== "pages.close" && !(method === "pages.navigate" && params.url)) {
        const deadline = Date.now() + LIMITS.navigationMs;
        while (page.wantedUrl && this.#pages.has(page.id) && Date.now() < deadline) await this.#waitChange(page, 100);
        if (page.wantedUrl && method === "pages.navigate" && (params.type ?? "reload") === "reload") params = { ...params, type: "url", url: page.wantedUrl };
        else if (!page.loading) await sleep(30);
      }
      if (page.reopened && (method === "page.snapshot" || method === "pages.navigate")) page.reopened = false;
      return handler.run.call(this, session, page, params);
    };
    const result = page.queue.then(run, run);
    page.queue = result.catch(() => {});
    return result;
  }

  // ── identities ────────────────────────────────────────────────────────────
  #mayUse(session, record) {
    if (record.kind === "scratch") return record.owner === session.id;
    return record.agents === true;
  }

  #identityView(record, session) {
    const view = { key: record.key, name: record.name, kind: record.kind, color: record.color, createdBy: record.createdBy,
      cookieAccess: record.cookieAccess === true || (record.kind === "scratch" && record.owner === session?.id) };
    if (!session) { view.agents = record.agents; view.owner = record.owner; view.lastUsed = record.lastUsed; view.sites = this.#identities.sites(record); }
    view.pages = [...this.#pages.values()].filter(page => page.identity.key === record.key && (!session || page.owner === session.id)).length;
    return view;
  }

  #resolveIdentity(session, params) {
    const named = params.identity;
    const isolated = params.isolatedContext;
    if (named !== undefined && named !== null && named !== "") {
      const scratch = this.#identities.all().find(record => record.kind === "scratch" && record.owner === session.id && (record.key === named || record.name === named));
      const record = scratch ?? this.#identities.find(String(named));
      if (!record) {
        fail("UNKNOWN_IDENTITY", `no identity "${named}". Known: ${this.#identities.all().filter(item => this.#mayUse(session, item)).map(item => item.name).join(", ")}. Use create_identity, or isolatedContext for a throwaway jar.`);
      }
      if (!this.#mayUse(session, record)) fail("IDENTITY_NOT_ALLOWED", `agents may not use the identity "${record.name}"`);
      return record;
    }
    if (isolated !== undefined && isolated !== null && isolated !== "") {
      const name = String(isolated).slice(0, 64);
      return this.#identities.all().find(record => record.kind === "scratch" && record.owner === session.id && record.name === name)
        ?? this.#identities.create({ name, kind: "scratch", createdBy: "agent", owner: session.id });
    }
    return (session.defaultIdentity && this.#identities.find(session.defaultIdentity)) || this.#identities.find("default");
  }

  #cookieIdentity(session, params, page) {
    let record;
    if (page) record = page.identity;
    else record = this.#resolveIdentity(session, { identity: params.identity });
    const live = this.#identities.find(record.key) ?? record;
    const allowed = live.cookieAccess === true || (live.kind === "scratch" && live.owner === session.id);
    return { record: live, values: allowed };
  }

  // ── tools: tabs ───────────────────────────────────────────────────────────
  #checkUrl(url) {
    if (typeof url !== "string" || !url || url.length > 16384) fail("INVALID_PARAMS", "url must be a string");
    if (url === "about:blank") return Services.io.newURI(url);
    let parsed = URL.parse(url);
    if (!parsed && /^[\w.-]+(:\d+)?(\/|$)/.test(url)) parsed = URL.parse((/^(localhost|127\.|\[::1\])/.test(url) ? "http://" : "https://") + url);
    if (!parsed || !ALLOWED_SCHEMES.has(parsed.protocol)) fail("INVALID_URL", `cannot open ${url.slice(0, 200)}: only http, https, file, data and about:blank`);
    return Services.io.newURI(parsed.href);
  }

  async #newPage(session, params) {
    if (this.#ownedPages(session).length >= LIMITS.pagesPerSession) fail("BUSY", `at most ${LIMITS.pagesPerSession} pages per session; close one first`);
    const uri = this.#checkUrl(params.url ?? "about:blank");
    const identity = this.#resolveIdentity(session, params);
    this.#identities.touch(identity);
    const window = await this.#windowReady();
    const { gBrowser } = window;
    let tab;
    this.#creating++;
    try {
      tab = gBrowser.addTab("about:blank", { triggeringPrincipal: Services.scriptSecurityManager.getSystemPrincipal(),
        userContextId: identity.userContextId, inBackground: true, skipAnimation: true, skipRoute: true });
    } finally { this.#creating--; }
    const page = this.#registerPage(tab, { owner: session.id, identity });
    if (typeof params.initScript === "string" && params.initScript) { page.initScript = params.initScript; this.#syncShared(); }
    this.#wake(page);
    if (params.background !== true) gBrowser.selectedTab = tab;
    let state = "complete";
    if (uri.spec !== "about:blank") state = await this.#go(page, () => this.#load(page, uri, 0), params.timeout, "accept", uri.spec);
    return { ...this.#pageInfo(page, session), state };
  }

  #load(page, uri, flags) {
    page.wantedUrl = uri.spec;
    page.browser.loadURI(uri, { triggeringPrincipal: Services.scriptSecurityManager.getSystemPrincipal(), loadFlags: flags });
  }

  async #go(page, start, timeout, beforeUnload = "accept", target = null) {
    const since = page.loadSeq;
    const timeoutMs = intParam(timeout, LIMITS.navigationMs, 0, LIMITS.maxNavigationMs);
    // Leaving the initial about:blank: its own load events may still arrive, and they are not this navigation.
    const blank = () => { try { return page.browser.currentURI.spec === "about:blank"; } catch { return false; } };
    const pending = target && target !== "about:blank" && blank() ? blank : null;
    start();
    let state = await this.#loadSettled(page, since, timeoutMs, 600, pending);
    if (state === "dialog") {
      const dialog = this.#dialog(page);
      if (dialog?.type === "beforeunload") {
        await this.#answered(page, dialog, beforeUnload !== "decline");
        state = beforeUnload === "decline" ? "cancelled" : await this.#loadSettled(page, since, timeoutMs, 600, pending);
      }
    }
    if (state === "complete") await sleep(30);
    return state;
  }

  #answer(dialog, accept, text) {
    const { ui } = dialog.window.Dialog;
    if (accept && typeof text === "string" && ui.loginTextbox) ui.loginTextbox.value = text;
    this.#answering = true;
    try { (accept ? ui.button0 : (ui.button1 ?? ui.button0)).click(); } finally { this.#answering = false; }
  }

  // The dialog leaves the page a moment after its button is pressed; the next call must not still see it.
  async #answered(page, dialog, accept, text) {
    this.#answer(dialog, accept, text);
    for (let waited = 0; waited < 2000; waited += 15) {
      const open = this.#dialog(page);
      if (!open || open.window !== dialog.window) return;
      await sleep(15);
    }
  }

  async #navigate(session, page, params) {
    const type = params.type ?? (params.url ? "url" : "reload");
    const flags = params.ignoreCache ? Ci.nsIWebNavigation.LOAD_FLAGS_BYPASS_CACHE : Ci.nsIWebNavigation.LOAD_FLAGS_NONE;
    const { browser } = page;
    if (typeof params.initScript === "string") { page.initScript = params.initScript || null; this.#syncShared(); }
    let start;
    let target = null;
    if (type === "url") { const uri = this.#checkUrl(params.url); target = uri.spec; start = () => this.#load(page, uri, flags); }
    else if (type === "back") { if (!browser.canGoBack) fail("NO_HISTORY", "there is no page to go back to"); start = () => browser.goBack(); }
    else if (type === "forward") { if (!browser.canGoForward) fail("NO_HISTORY", "there is no page to go forward to"); start = () => browser.goForward(); }
    else if (type === "reload") start = () => browser.reloadWithFlags(params.ignoreCache ? Ci.nsIWebNavigation.LOAD_FLAGS_BYPASS_CACHE : Ci.nsIWebNavigation.LOAD_FLAGS_NONE);
    else fail("INVALID_PARAMS", "type must be url, back, forward or reload");
    const state = await this.#go(page, start, params.timeout, params.handleBeforeUnload, target);
    return { ...this.#pageInfo(page, session), state };
  }

  // ── tools: reading ────────────────────────────────────────────────────────
  async #snapshot(page, { verbose = false } = {}) {
    const lines = [];
    const top = page.browser.browsingContext;
    let title = "", url = "";
    const visit = async (context, depth, level) => {
      if (level > 8) return;
      let result;
      try { result = await this.#ask(context, "snapshot", { frame: this.#frameAlias(page, context), verbose: !!verbose }); }
      catch (error) {
        if (context === top) throw error;
        return; // a frame that cannot be read is left out
      }
      if (context === top) { title = result.title; url = result.url; }
      for (const line of result.lines) {
        if (line[1] === null) {
          const child = BrowsingContext.get(line[2]);
          if (child && !child.isDiscarded) await visit(child, depth + line[0], level + 1);
        } else lines.push("  ".repeat(depth + line[0]) + line[1]);
      }
    };
    await visit(top, 0, 0);
    return { url, title, snapshot: lines.join("\n") };
  }

  async #screenshot(page, params) {
    const window = windowOf(page.browser);
    const format = ["png", "jpeg", "webp"].includes(params.format) ? params.format : "png";
    const top = page.browser.browsingContext;
    let context = top, rect = null;
    const info = await this.#ask(top, "info", {});
    if (params.uid) {
      context = this.#frameOf(page, params.uid);
      const box = await this.#ask(context, "rect", { uid: params.uid });
      if (box.width < 1 || box.height < 1) fail("NOT_VISIBLE", "the element has no visible box");
      rect = new window.DOMRect(box.x, box.y, box.width, Math.min(box.height, LIMITS.screenshotHeight));
    } else if (params.fullPage) {
      rect = new window.DOMRect(0, 0, Math.max(info.scrollWidth, info.width), Math.min(Math.max(info.scrollHeight, info.height), LIMITS.screenshotHeight));
    }
    const width = rect ? rect.width : info.width;
    let scale = 1;
    const maxWidth = intParam(params.maxWidth, 0, 0, 8192);
    if (maxWidth && width > maxWidth) scale = maxWidth / width;
    const global = context.currentWindowGlobal;
    if (!global) fail("PAGE_UNAVAILABLE", "the page has no document yet");
    const bitmap = await global.drawSnapshot(rect, scale, "rgb(255,255,255)");
    const canvas = window.document.createElementNS(XHTML, "canvas");
    canvas.width = bitmap.width;
    canvas.height = bitmap.height;
    canvas.getContext("2d").drawImage(bitmap, 0, 0);
    bitmap.close?.();
    const mime = `image/${format}`;
    const quality = format === "png" ? undefined : intParam(params.quality, 80, 1, 100) / 100;
    const url = canvas.toDataURL(mime, quality);
    return { mime, width: canvas.width, height: canvas.height, data: url.slice(url.indexOf(",") + 1) };
  }

  async #waitFor(page, params) {
    const texts = (Array.isArray(params.text) ? params.text : [params.text]).filter(item => typeof item === "string" && item);
    if (!texts.length) fail("INVALID_PARAMS", "text is required");
    const timeout = intParam(params.timeout, 10000, 0, 120000);
    const deadline = Date.now() + timeout;
    for (;;) {
      const contexts = page.browser.browsingContext.getAllBrowsingContextsInSubtree();
      const round = Math.max(0, Math.min(1000, deadline - Date.now()));
      const answers = await Promise.all(contexts.map(context =>
        this.#ask(context, "waitFor", { texts, timeout: round }).catch(() => ({ found: null }))));
      const hit = answers.find(answer => answer?.found);
      if (hit) return { found: hit.found };
      if (Date.now() >= deadline) return { found: null, timeout };
      if (this.#dialog(page)) return { found: null, dialog: this.#dialogInfo(this.#dialog(page)) };
      if (!this.#pages.has(page.id)) fail("NO_PAGE", "the page was closed");
      await sleep(50);
    }
  }

  // ── tools: acting ─────────────────────────────────────────────────────────
  async #settle(page, since) {
    // A click may start a navigation; give it a moment to begin, then wait for it.
    await sleep(60);
    if (page.loading || page.loadSeq !== since) {
      const state = await this.#loadSettled(page, since, LIMITS.actionSettleMs, 0);
      if (state === "complete") await sleep(30);
      return state;
    }
    return null;
  }

  async #pointer(session, page, action, params) {
    const context = this.#frameOf(page, params.uid ?? params.from_uid);
    await this.#focus(page);
    const since = page.loadSeq;
    const data = { action, uid: params.uid ?? params.from_uid, toUid: params.to_uid, dblClick: !!params.dblClick,
      refuseCredentials: this.#refuseCredentials(page) };
    if (action === "drag" && this.#frameOf(page, params.to_uid) !== context) fail("UNAVAILABLE", "drag between frames is not supported");
    const result = await this.#guarded(page, this.#ask(context, "act", data));
    page.focusFrame = context === page.browser.browsingContext ? null : context.id;
    if (result?.dialog) return result;
    const navigation = await this.#settle(page, since);
    const dialog = this.#dialogInfo(this.#dialog(page));
    return { ...result, ...(navigation ? { navigation, url: page.browser.currentURI?.spec } : {}), ...(dialog ? { dialog } : {}) };
  }

  async #fill(session, page, params) {
    const refuseCredentials = this.#refuseCredentials(page);
    const entries = Array.isArray(params.elements) ? params.elements : [{ uid: params.uid, value: params.value }];
    if (!entries.length || entries.length > 100) fail("INVALID_PARAMS", "elements must have 1–100 entries");
    await this.#focus(page);
    const since = page.loadSeq;
    const filled = [];
    for (const entry of entries) {
      const context = this.#frameOf(page, entry?.uid);
      const result = await this.#guarded(page, this.#ask(context, "fill", { uid: entry.uid, value: entry.value, refuseCredentials }));
      page.focusFrame = context === page.browser.browsingContext ? null : context.id;
      filled.push(result);
      if (result?.dialog) break;
    }
    const navigation = await this.#settle(page, since);
    return { filled, ...(navigation ? { navigation } : {}) };
  }

  #keyContext(page) {
    if (page.focusFrame) {
      const context = BrowsingContext.get(page.focusFrame);
      if (context && !context.isDiscarded) return context;
      page.focusFrame = null;
    }
    return page.browser.browsingContext;
  }

  async #keys(session, page, params) {
    await this.#focus(page);
    const since = page.loadSeq;
    const result = await this.#guarded(page, this.#ask(this.#keyContext(page), "keys", { text: params.text, key: params.key,
      submitKey: params.submitKey, refuseCredentials: this.#refuseCredentials(page) }));
    if (result?.dialog) return result;
    const navigation = await this.#settle(page, since);
    const dialog = this.#dialogInfo(this.#dialog(page));
    return { ...result, ...(navigation ? { navigation, url: page.browser.currentURI?.spec } : {}), ...(dialog ? { dialog } : {}) };
  }

  async #upload(session, page, params) {
    const paths = Array.isArray(params.filePaths) ? params.filePaths : [params.filePath ?? params.filePaths];
    if (!paths.length || paths.some(path => typeof path !== "string" || !PathUtils.isAbsolute(path))) fail("INVALID_PARAMS", "filePaths must be absolute paths");
    const roots = [PathUtils.join(this.#home, "uploads"), ...session.uploadRoots,
      ...Services.prefs.getStringPref("axiosozo.workspace.uploadRoots", "").split(/[\n;]/).map(item => item.trim()).filter(Boolean)];
    const window = windowOf(page.browser);
    const files = [];
    for (const path of paths) {
      const normal = PathUtils.normalize(path);
      if (!roots.some(root => normal === root || normal.startsWith(root.replace(/[\\/]+$/, "") + (AppConstants.platform === "win" ? "\\" : "/")))) {
        fail("NOT_ALLOWED", `uploads are limited to the agent's working folder and ${roots[0]}; ${normal} is outside them`);
      }
      const file = Cc["@mozilla.org/file/local;1"].createInstance(Ci.nsIFile);
      file.initWithPath(normal);
      if (!file.exists() || !file.isFile()) fail("NOT_FOUND", `${normal} is not a file`);
      files.push(await window.File.createFromNsIFile(file));
    }
    const context = this.#frameOf(page, params.uid);
    return this.#ask(context, "setFiles", { uid: params.uid, files });
  }

  async #evaluate(session, page, params) {
    if (typeof params.function !== "string" || !params.function.trim()) fail("INVALID_PARAMS", "function is required");
    if (params.function.length > 1024 * 1024) fail("TOO_LARGE", "function is too large");
    const uids = (params.args ?? []).map(item => typeof item === "string" ? item : item?.uid);
    let context = page.browser.browsingContext;
    if (uids.length) {
      context = this.#frameOf(page, uids[0]);
      if (uids.some(uid => this.#frameOf(page, uid) !== context)) fail("INVALID_PARAMS", "all args must be in the same frame");
    }
    const since = page.loadSeq;
    const query = this.#ask(context, "evaluate", { source: params.function, args: uids });
    // A script that opens alert/confirm/prompt waits for the answer; give it one and let the script finish.
    const action = params.dialogAction ?? "accept";
    const dialogs = [];
    let result;
    for (;;) {
      result = await this.#guarded(page, query);
      if (!result?.dialog) break;
      const dialog = this.#dialog(page);
      if (dialog) {
        if (action === "leave" || dialogs.length >= 20) return { dialog: result.dialog, dialogs };
        await this.#answered(page, dialog, action !== "dismiss", action !== "accept" && action !== "dismiss" ? String(action) : undefined);
        dialogs.push({ ...result.dialog, action: action === "dismiss" ? "dismiss" : "accept" });
      } else await sleep(20);
    }
    const navigation = params.settle === false ? null : await this.#settle(page, since);
    return { ...result, ...(dialogs.length ? { dialogs } : {}), ...(navigation ? { navigation } : {}) };
  }

  async #resize(page, width, height) {
    const { browser } = page;
    const w = intParam(width, 1280, 200, 7680), h = intParam(height, 800, 200, 7680);
    for (const [property, value] of [["min-width", w], ["max-width", w], ["width", w], ["min-height", h], ["max-height", h], ["height", h]]) {
      browser.style.setProperty(property, `${value}px`, "important");
    }
    browser.style.setProperty("flex", "none", "important");
    page.viewport = { width: w, height: h };
    for (let attempt = 0; attempt < 30; attempt++) {
      const info = await this.#ask(browser.browsingContext, "info", {});
      if (Math.abs(info.width - w) <= 1 && Math.abs(info.height - h) <= 1) return { width: info.width, height: info.height };
      await sleep(30);
    }
    const info = await this.#ask(browser.browsingContext, "info", {});
    return { width: info.width, height: info.height, requested: { width: w, height: h } };
  }

  async #emulate(page, params) {
    const context = page.browser.browsingContext;
    const applied = [], unsupported = [];
    if (params.userAgent !== undefined) { context.customUserAgent = params.userAgent || ""; applied.push("userAgent"); }
    if (params.colorScheme !== undefined) {
      context.prefersColorSchemeOverride = params.colorScheme === "dark" || params.colorScheme === "light" ? params.colorScheme : "none";
      applied.push("colorScheme");
    }
    if (params.forcedColors !== undefined) {
      try { context.forcedColorsOverride = params.forcedColors === "active" ? "active" : "none"; applied.push("forcedColors"); } catch { unsupported.push("forcedColors"); }
    }
    if (params.viewport !== undefined) {
      const viewport = params.viewport;
      if (viewport === null) {
        for (const property of ["min-width", "max-width", "width", "min-height", "max-height", "height", "flex"]) page.browser.style.removeProperty(property);
        context.overrideDPPX = 0;
        page.viewport = null;
      } else {
        await this.#resize(page, viewport.width, viewport.height);
        if (viewport.deviceScaleFactor) context.overrideDPPX = Number(viewport.deviceScaleFactor) || 0;
        if (viewport.isMobile || viewport.hasTouch) unsupported.push("viewport.isMobile/hasTouch");
      }
      applied.push("viewport");
    }
    if (params.networkConditions !== undefined) {
      const wanted = String(params.networkConditions ?? "");
      if (/offline/i.test(wanted)) { context.forceOffline = true; applied.push("networkConditions=Offline"); }
      else if (!wanted || /no ?emulation|online|none/i.test(wanted)) { context.forceOffline = false; applied.push("networkConditions=none"); }
      else { context.forceOffline = false; unsupported.push(`networkConditions=${wanted} (only Offline)`); }
    }
    if (params.extraHttpHeaders !== undefined) {
      const headers = params.extraHttpHeaders;
      page.extraHeaders = headers && typeof headers === "object" && Object.keys(headers).length ? Object.fromEntries(Object.entries(headers).map(([k, v]) => [String(k), String(v)])) : null;
      applied.push("extraHttpHeaders");
    }
    if (params.geolocation !== undefined) {
      const wanted = params.geolocation;
      const numbers = typeof wanted === "string" ? wanted.split(/[x,;\s]+/).filter(Boolean).map(Number) : wanted ? [wanted.latitude, wanted.longitude, wanted.accuracy] : [];
      const [latitude, longitude, accuracy = 1] = numbers;
      if (!numbers.length) { await this.#ask(context, "geolocation", {}); applied.push("geolocation=none"); }
      else if (!(Math.abs(latitude) <= 90) || !(Math.abs(longitude) <= 180)) fail("INVALID_PARAMS", "geolocation is '<latitude>x<longitude>', for example 52.37x4.90; empty clears it");
      else {
        await this.#ask(context, "geolocation", { coords: { latitude, longitude, accuracy: Number(accuracy) || 1 } });
        // The override answers only a page that may ask; let this site ask, in this identity, until the browser closes.
        try {
          const principal = page.browser.contentPrincipal;
          if (principal?.isContentPrincipal) Services.perms.addFromPrincipal(principal, "geo", Services.perms.ALLOW_ACTION, Services.perms.EXPIRE_SESSION);
        } catch {}
        applied.push("geolocation");
      }
    }
    for (const key of ["cpuThrottlingRate", "prefersContrast", "prefersReducedMotion"]) {
      if (params[key] !== undefined && params[key] !== null) unsupported.push(key);
    }
    return { applied, unsupported };
  }

  // ── sign-in requests ──────────────────────────────────────────────────────
  #loginView(login) {
    return { request_id: login.id, site: login.site, identity: { key: login.identity.key, name: login.identity.name }, state: login.state,
      waiting: login.waiters.size, reason: login.reason, createdAt: new Date(login.createdAt).toISOString() };
  }

  #resolveLogin(login, state) {
    if (login.state !== "waiting") return;
    login.state = state;
    login.resolvedAt = Date.now();
    for (const wake of [...login.wakers]) wake();
    const page = login.page;
    login.page = null;
    if (page && this.#pages.has(page.id)) this.#closePage(page);
    this.#notify();
  }

  /** Opens the human's sign-in tab for a site and identity. One open request per (identity, site). */
  async openLogin({ url, site, identity, reason = "", session = null, show = false }) {
    const host = hostOf(site || url);
    let login = [...this.#logins.values()].find(item => item.state === "waiting" && item.site === host && item.identity.key === identity.key);
    if (!login) {
      login = { id: `l_${this.#nextLogin++}`, site: host, identity, reason: String(reason).slice(0, 300), state: "waiting", waiters: new Set(),
        wakers: new Set(), createdAt: Date.now(), resolvedAt: null, page: null, url: url || `https://${host}/` };
      this.#logins.set(login.id, login);
      if (this.#headless) {
        login.state = "unavailable";
        login.resolvedAt = Date.now();
        login.message = `the agent browser runs without a window, so nobody can sign in here. Ask the person to run: axiosozo-agent login ${host}${identity.key === "default" ? "" : ` --identity ${JSON.stringify(identity.name)}`} (the browser restarts with a window and again when they are done; your pages are reopened and reloaded each time)`;
      } else {
        let window;
        try { window = await this.#windowReady(); } catch (error) { this.#logins.delete(login.id); throw error; }
        this.#creating++;
        let tab;
        try {
          tab = window.gBrowser.addTab(this.#checkUrl(login.url).spec, { triggeringPrincipal: Services.scriptSecurityManager.getSystemPrincipal(),
            userContextId: identity.userContextId, inBackground: false, skipAnimation: true, skipRoute: true });
        } finally { this.#creating--; }
        login.page = this.#registerPage(tab, { owner: "human", identity, kind: "login" });
        try {
          const box = window.gBrowser.getNotificationBox(tab.linkedBrowser);
          box.appendNotification("axiosozo-login", {
            label: `Sign in to ${host} as ${identity.name}. Agents can't see this tab.${reason ? " Reason: " + login.reason : ""}`,
            priority: box.PRIORITY_INFO_HIGH,
          }, [{ label: "Done", accessKey: "D", callback: () => { this.#resolveLogin(login, "signed_in"); } },
            { label: "Cancel", accessKey: "C", callback: () => { this.#resolveLogin(login, "declined"); } }]);
        } catch (error) { console.error(error); }
        this.#alert(`Sign-in needed: ${host}`, `${session ? session.agent : "An agent"} waits for you to sign in as ${identity.name}.`);
      }
    }
    if (session) login.waiters.add(session.id);
    if (show && login.state === "waiting") this.showWindow();
    this.#notify();
    return login;
  }

  #alert(title, text) {
    try {
      const alerts = Cc["@mozilla.org/alerts-service;1"].getService(Ci.nsIAlertsService);
      const alert = Cc["@mozilla.org/alert-notification;1"].createInstance(Ci.nsIAlertNotification);
      alert.init("axiosozo-workspace-login", "", title, text, true);
      alerts.showAlert(alert, { observe: (_subject, topic) => { if (topic === "alertclickcallback") this.showWindow(); } });
    } catch (error) { /* notifications are optional */ }
  }

  showWindow() {
    const window = this.#window();
    try { if (window.windowState === window.STATE_MINIMIZED) window.restore(); } catch {}
    try {
      if (AppConstants.platform === "macosx") Cc["@mozilla.org/widget/macdocksupport;1"].getService(Ci.nsIMacDockSupport).activateApplication(true);
    } catch {}
    try {
      // focusmanager.testmode keeps window.focus() inside the browser; lift it for this one call.
      const test = Services.prefs.getBoolPref("focusmanager.testmode", false);
      if (test) Services.prefs.setBoolPref("focusmanager.testmode", false);
      try { window.focus(); } finally { if (test) Services.prefs.setBoolPref("focusmanager.testmode", true); }
    } catch {}
    return true;
  }


  // ── status for people (agents page, CLI) ──────────────────────────────────
  subscribe(listener) { this.#listeners.add(listener); return () => this.#listeners.delete(listener); }

  #notifyQueued = false;
  #notify() {
    this.#saveSoon();
    if (this.#notifyQueued || !this.#listeners.size) return;
    this.#notifyQueued = true;
    Promise.resolve().then(() => {
      this.#notifyQueued = false;
      for (const listener of [...this.#listeners]) { try { listener(); } catch (error) { console.error(error); } }
    });
  }

  status() {
    if (this.#state !== "on") return { state: this.#state, reason: this.#reason };
    let humanTabs = 0;
    for (const window of this.#windows) {
      try { for (const tab of window.gBrowser.tabs) if (!this.#byBrowser.has(tab.linkedBrowser)) humanTabs++; } catch {}
    }
    const endpoint = { ...this.#endpoint };
    delete endpoint.token;
    return { state: "on", endpoint, headless: this.#headless, startedAt: this.#startedAt,
      sessions: [...this.#sessions.values()].map(session => ({ id: session.id, agent: session.agent, title: session.title, cwd: session.cwd,
        connected: !!session.link, startedAt: new Date(session.startedAt).toISOString(), calls: session.calls, lastCall: session.lastCall,
        pages: this.#ownedPages(session, true).map(page => this.#pageInfo(page, null)) })),
      humanPages: [...this.#pages.values()].filter(page => page.kind !== "agent").map(page => this.#pageInfo(page, null)),
      humanTabs, identities: this.#identities.all().map(record => this.#identityView(record, null)),
      logins: [...this.#logins.values()].map(login => this.#loginView(login)),
      metrics: this.#metricsSummary() };
  }

  #metricsSummary() {
    const methods = new Map();
    for (const item of this.#metrics) {
      const entry = methods.get(item.method) ?? { method: item.method, calls: 0, errors: 0, ms: [] };
      entry.calls++;
      if (item.code !== "OK") entry.errors++;
      entry.ms.push(item.ms);
      methods.set(item.method, entry);
    }
    return [...methods.values()].map(entry => {
      const sorted = entry.ms.sort((a, b) => a - b);
      return { method: entry.method, calls: entry.calls, errors: entry.errors, p50: sorted[Math.floor(sorted.length / 2)], p95: sorted[Math.floor(sorted.length * 0.95)], max: sorted[sorted.length - 1] };
    }).sort((a, b) => b.calls - a.calls);
  }

  // Methods the agents page calls directly (same process, trusted chrome).
  admin(method, params = {}) {
    const handler = ADMIN[method];
    if (!handler) return Promise.reject(new WorkspaceError("UNKNOWN_METHOD", method));
    try { return Promise.resolve(handler.call(this, params)); } catch (error) { return Promise.reject(error); }
  }

  // Internal accessors for the method tables below.
  get _() {
    return { pages: this.#pages, sessions: this.#sessions, identities: this.#identities, logins: this.#logins, home: this.#home,
      page: (...args) => this.#page(...args), pageInfo: (...args) => this.#pageInfo(...args), ownedPages: (...args) => this.#ownedPages(...args),
      newPage: (...args) => this.#newPage(...args), closePage: (...args) => this.#closePage(...args), navigate: (...args) => this.#navigate(...args),
      snapshot: (...args) => this.#snapshot(...args), screenshot: (...args) => this.#screenshot(...args), waitFor: (...args) => this.#waitFor(...args),
      pointer: (...args) => this.#pointer(...args), fill: (...args) => this.#fill(...args), keys: (...args) => this.#keys(...args),
      upload: (...args) => this.#upload(...args), evaluate: (...args) => this.#evaluate(...args), resize: (...args) => this.#resize(...args),
      emulate: (...args) => this.#emulate(...args), dialog: (...args) => this.#dialog(...args), dialogInfo: (...args) => this.#dialogInfo(...args),
      answered: (...args) => this.#answered(...args), settle: (...args) => this.#settle(...args), ask: (...args) => this.#ask(...args),
      frameOf: (...args) => this.#frameOf(...args), mayUse: (...args) => this.#mayUse(...args), identityView: (...args) => this.#identityView(...args),
      resolveIdentity: (...args) => this.#resolveIdentity(...args), cookieIdentity: (...args) => this.#cookieIdentity(...args),
      loginView: (...args) => this.#loginView(...args), resolveLogin: (...args) => this.#resolveLogin(...args), endSession: (...args) => this.#endSession(...args),
      window: () => this.#window(), windowReady: () => this.#windowReady(), focus: (...args) => this.#focus(...args), metrics: () => this.#metrics, notify: () => this.#notify(),
      headless: this.#headless, saveNow: () => this.#saveNow() };
  }
}

const pageMethod = (run, options = {}) => ({ page: true, run, ...options });
const plain = run => ({ page: false, run });

function redactHeaders(headers, reveal) {
  return headers.map(([name, value]) => [name, !reveal && SECRET_HEADERS.has(name.toLowerCase()) ? "[redacted]" : value]);
}

function paginate(items, params, fallbackSize) {
  const size = intParam(params.pageSize, fallbackSize, 1, 1000);
  const index = intParam(params.pageIdx, 0, 0, 1e6);
  return { total: items.length, pageIdx: index, pageSize: size, items: items.slice(index * size, index * size + size) };
}

// Agent methods. `this` is the service; page methods receive the caller's own page.
const METHODS = {
  "pages.list": plain(function (session) {
    const { _ } = this;
    let hidden = 0;
    for (const page of _.pages.values()) if (page.owner !== session.id) hidden++;
    return { pages: _.ownedPages(session).map(page => _.pageInfo(page, session)), hidden,
      taken: _.ownedPages(session, true).filter(page => page.owner !== session.id).map(page => page.id) };
  }),
  "pages.new": plain(function (session, params) { return this._.newPage(session, params); }),
  "pages.close": pageMethod(function (session, page) { this._.closePage(page); return { closed: page.id }; }, { dialogOk: true }),
  "pages.select": pageMethod(function (session, page, params) {
    if (params.bringToFront !== false) windowOf(page.browser).gBrowser.selectedTab = page.tab;
    return this._.pageInfo(page, session);
  }, { dialogOk: true }),
  "pages.navigate": pageMethod(function (session, page, params) { return this._.navigate(session, page, params); }),
  "page.snapshot": pageMethod(function (session, page, params) { return this._.snapshot(page, params); }),
  "page.screenshot": pageMethod(function (session, page, params) { return this._.screenshot(page, params); }, { dialogOk: true }),
  "page.waitFor": pageMethod(function (session, page, params) { return this._.waitFor(page, params); }),
  "page.click": pageMethod(function (session, page, params) { return this._.pointer(session, page, "click", params); }),
  "page.hover": pageMethod(function (session, page, params) { return this._.pointer(session, page, "hover", params); }),
  "page.drag": pageMethod(function (session, page, params) { return this._.pointer(session, page, "drag", params); }),
  "page.fill": pageMethod(function (session, page, params) { return this._.fill(session, page, params); }),
  "page.type": pageMethod(function (session, page, params) {
    if (typeof params.text !== "string") throw new WorkspaceError("INVALID_PARAMS", "text is required");
    return this._.keys(session, page, { text: params.text, submitKey: params.submitKey });
  }),
  "page.pressKey": pageMethod(function (session, page, params) {
    if (typeof params.key !== "string" || !params.key) throw new WorkspaceError("INVALID_PARAMS", "key is required");
    return this._.keys(session, page, { key: params.key });
  }),
  "page.upload": pageMethod(function (session, page, params) { return this._.upload(session, page, params); }),
  "page.evaluate": pageMethod(function (session, page, params) { return this._.evaluate(session, page, params); }),
  "page.dialog": pageMethod(async function (session, page, params) {
    const { _ } = this;
    const dialog = _.dialog(page);
    if (!dialog) throw new WorkspaceError("NO_DIALOG", "no dialog is open on this page");
    const since = page.loadSeq;
    await _.answered(page, dialog, params.action !== "dismiss", params.promptText);
    await _.settle(page, since);
    return { handled: { type: dialog.type, message: dialog.message, action: params.action === "dismiss" ? "dismiss" : "accept" } };
  }, { dialogOk: true }),
  "page.styles": pageMethod(function (session, page, params) { return this._.ask(this._.frameOf(page, params.uid), "styles", { uid: params.uid }); }),
  "page.resize": pageMethod(function (session, page, params) { return this._.resize(page, params.width, params.height); }),
  "page.emulate": pageMethod(function (session, page, params) { return this._.emulate(page, params); }),
  "page.console.list": pageMethod(function (session, page, params) {
    let items = page.console;
    if (!params.includePreservedMessages) items = items.filter(item => item.navigation === page.navigation);
    if (Array.isArray(params.types) && params.types.length) {
      const wanted = new Set(params.types.map(type => type === "warning" ? "warn" : type));
      items = items.filter(item => wanted.has(item.type));
    }
    const view = paginate(items, params, 100);
    view.items = view.items.map(item => ({ msgid: item.id, type: item.type, text: item.text.slice(0, 500), url: item.url, line: item.line,
      ...(params.includeStackTraces && item.stack ? { stack: item.stack } : {}) }));
    return view;
  }, { dialogOk: true }),
  "page.console.get": pageMethod(function (session, page, params) {
    const item = page.console.find(entry => entry.id === Number(params.msgid));
    if (!item) throw new WorkspaceError("NOT_FOUND", `no console message ${params.msgid}`);
    return { msgid: item.id, type: item.type, text: item.text, url: item.url, line: item.line, stack: item.stack, time: new Date(item.time).toISOString() };
  }, { dialogOk: true }),
  "page.network.list": pageMethod(function (session, page, params) {
    let items = page.network;
    if (!params.includePreservedRequests) items = items.filter(item => item.id >= (page.sinceRequest ?? 0));
    if (Array.isArray(params.resourceTypes) && params.resourceTypes.length) {
      const wanted = new Set(params.resourceTypes.map(type => String(type).toLowerCase()));
      items = items.filter(item => wanted.has(item.type));
    }
    const view = paginate(items, params, 100);
    view.items = view.items.map(item => ({ reqid: item.id, method: item.method, url: item.url, type: item.type, status: item.status,
      failed: item.failed, ms: item.durationMs, fromCache: item.fromCache }));
    return view;
  }, { dialogOk: true }),
  "page.network.get": pageMethod(function (session, page, params) {
    const item = params.reqid === undefined || params.reqid === null ? page.network[page.network.length - 1] : page.network.find(entry => entry.id === Number(params.reqid));
    if (!item) throw new WorkspaceError("NOT_FOUND", `no network request ${params.reqid ?? ""}`);
    const reveal = this._.cookieIdentity(session, {}, page).values;
    return { reqid: item.id, method: item.method, url: item.url, type: item.type, status: item.status, statusText: item.statusText, mime: item.mime,
      failed: item.failed, ms: item.durationMs, size: item.size, fromCache: item.fromCache, redirects: item.redirects ?? 0,
      requestHeaders: redactHeaders(item.requestHeaders, reveal), responseHeaders: redactHeaders(item.responseHeaders, reveal),
      responseBody: item.body, responseBodyTruncated: item.bodyTruncated };
  }, { dialogOk: true }),

  // Identities and cookies
  "identities.list": plain(function (session) {
    const { _ } = this;
    return { identities: _.identities.all().filter(record => _.mayUse(session, record)).map(record => _.identityView(record, session)) };
  }),
  "identities.create": plain(function (session, params) {
    const { _ } = this;
    const record = _.identities.create({ name: params.name, createdBy: "agent", kind: "named", color: params.color });
    return _.identityView(record, session);
  }),
  "identities.clear": plain(async function (session, params) {
    const { _ } = this;
    const { record, values } = _.cookieIdentity(session, params, null);
    if (!values) throw new WorkspaceError("NOT_ALLOWED", `only a person may sign out the identity "${record.name}"`);
    await _.identities.clear(record, { site: params.site });
    return { cleared: record.name, site: params.site ?? null };
  }),
  "identities.remove": plain(async function (session, params) {
    const { _ } = this;
    const { record, values } = _.cookieIdentity(session, params, null);
    if (!values || record.createdBy !== "agent") throw new WorkspaceError("NOT_ALLOWED", `only a person may remove the identity "${record.name}"`);
    for (const page of [..._.pages.values()]) if (page.identity.key === record.key) _.closePage(page);
    await _.identities.remove(record.key);
    return { removed: record.name };
  }),
  "cookies.list": plain(function (session, params) {
    const { _ } = this;
    const page = params.pageId !== undefined && params.pageId !== null ? _.page(session, params.pageId) : null;
    const { record, values } = _.cookieIdentity(session, params, page);
    let domain = params.domain;
    if (!domain && page) { try { domain = page.browser.currentURI.host; } catch {} }
    return { identity: record.name, values, cookies: _.identities.cookies(record, { domain, values }) };
  }),
  "cookies.set": plain(function (session, params) {
    const { _ } = this;
    const page = params.pageId !== undefined && params.pageId !== null ? _.page(session, params.pageId) : null;
    const { record, values } = _.cookieIdentity(session, params, page);
    if (!values) throw new WorkspaceError("NOT_ALLOWED", `agents may not write cookies of the identity "${record.name}"; a person can allow it on the Agents page`);
    const cookies = Array.isArray(params.cookies) ? params.cookies : [params.cookie ?? params];
    for (const cookie of cookies) {
      const item = { ...cookie };
      if (!item.domain && !item.url && page) item.url = page.browser.currentURI.spec;
      _.identities.setCookie(record, item);
    }
    return { identity: record.name, set: cookies.length };
  }),
  "cookies.delete": plain(function (session, params) {
    const { _ } = this;
    const page = params.pageId !== undefined && params.pageId !== null ? _.page(session, params.pageId) : null;
    const { record, values } = _.cookieIdentity(session, params, page);
    if (!values) throw new WorkspaceError("NOT_ALLOWED", `agents may not delete cookies of the identity "${record.name}"`);
    let domain = params.domain;
    if (!domain && page) { try { domain = page.browser.currentURI.host; } catch {} }
    return { identity: record.name, deleted: _.identities.deleteCookies(record, { name: params.name, domain }) };
  }),

  // Sign-in
  "login.request": plain(async function (session, params) {
    const { _ } = this;
    let identity;
    let url = params.url;
    if (params.pageId !== undefined && params.pageId !== null) {
      const page = _.page(session, params.pageId);
      identity = page.identity;
      url ??= page.browser.currentURI?.spec;
    } else identity = _.resolveIdentity(session, { identity: params.identity });
    if (!params.site && !url) throw new WorkspaceError("INVALID_PARAMS", "site or url is required");
    const login = await this.openLogin({ url, site: params.site, identity, reason: params.reason, session });
    return { ..._.loginView(login), ...(login.message ? { message: login.message } : {}) };
  }),
  "login.wait": plain(async function (session, params) {
    const { _ } = this;
    const login = _.logins.get(String(params.request_id));
    if (!login) throw new WorkspaceError("NOT_FOUND", "no such sign-in request");
    const timeout = intParam(params.timeout, LIMITS.loginWaitMs, 0, LIMITS.maxLoginWaitMs);
    if (login.state === "waiting" && timeout > 0) {
      await new Promise(resolve => {
        const wake = () => { clearTimeout(timer); login.wakers.delete(wake); resolve(); };
        const timer = setTimeout(wake, timeout);
        login.wakers.add(wake);
      });
    }
    return _.loginView(login);
  }),
  "login.status": plain(function () {
    const { _ } = this;
    return { requests: [..._.logins.values()].map(login => _.loginView(login)) };
  }),
  // For a client that is done for good: its tabs and throwaway jars go now, not after the park time.
  "session.end": plain(function (session) {
    setTimeout(() => this._.endSession(session), 0);
    return { ended: session.id };
  }),
  "session.info": plain(function (session, params) {
    if (typeof params.title === "string") { session.title = params.title.slice(0, 120); this._.notify(); }
    return { session: session.id, agent: session.agent, title: session.title, uploads: PathUtils.join(this._.home, "uploads"), headless: this._.headless };
  }),
};

// Methods for the person at the keyboard: the CLI (hello role "admin") and the Agents page.
const ADMIN = {
  "status": function () { return this.status(); },
  "metrics": function () { return { calls: this._.metrics().slice(-500) }; },
  "window.show": async function () { await this._.windowReady(); return { shown: this.showWindow() }; },
  "sessions.disconnect": async function (params) {
    const session = this._.sessions.get(String(params.session));
    if (!session) throw new WorkspaceError("NOT_FOUND", "no such session");
    await this._.endSession(session);
    return { disconnected: session.id };
  },
  "pages.close": function (params) {
    const page = this._.pages.get(Number(params.pageId));
    if (!page) throw new WorkspaceError("NOT_FOUND", "no such page");
    this._.closePage(page);
    return { closed: page.id };
  },
  "pages.watch": function (params) {
    const page = this._.pages.get(Number(params.pageId));
    if (!page) throw new WorkspaceError("NOT_FOUND", "no such page");
    windowOf(page.browser).gBrowser.selectedTab = page.tab;
    this.showWindow();
    return { watching: page.id };
  },
  // Rendering facts of a page, for diagnosis.
  "pages.inspect": function (params) {
    const page = this._.pages.get(Number(params.pageId));
    if (!page) throw new WorkspaceError("NOT_FOUND", "no such page");
    const { browser, tab } = page;
    const window = windowOf(browser);
    const read = get => { try { return get(); } catch (error) { return `error: ${error.message}`; } };
    return { awake: page.awake, selected: tab.selected, isActive: read(() => browser.browsingContext.isActive), renderLayers: read(() => browser.renderLayers),
      docShellIsActive: read(() => browser.docShellIsActive), zenModeActive: read(() => browser.zenModeActive ?? null), hasLayers: read(() => browser.hasLayers),
      windowState: read(() => window.windowState), occluded: read(() => window.isFullyOccluded), activeWindow: Services.focus.activeWindow === window,
      focusedElement: read(() => Services.focus.focusedElement?.localName ?? null), remoteType: read(() => browser.remoteType) };
  },
  // A picture of any page, for the person (the CLI's `shot`); works without a window.
  "pages.screenshot": function (params) {
    const page = this._.pages.get(Number(params.pageId));
    if (!page) throw new WorkspaceError("NOT_FOUND", "no such page");
    return this._.screenshot(page, { format: "png", maxWidth: params.maxWidth });
  },
  "pages.takeOver": function (params) { return { taken: this.takeOver(Number(params.pageId)) }; },
  "pages.giveBack": function (params) { return { given: this.giveBack(Number(params.pageId)) }; },
  "identities.list": function () { return { identities: this._.identities.all().map(record => this._.identityView(record, null)) }; },
  "identities.create": function (params) {
    return this._.identityView(this._.identities.create({ name: params.name, createdBy: "human", color: params.color, cookieAccess: params.cookieAccess }), null);
  },
  "identities.update": function (params) {
    const record = this._.identities.find(String(params.identity));
    if (!record) throw new WorkspaceError("UNKNOWN_IDENTITY", "no such identity");
    return this._.identityView(this._.identities.update(record.key, params), null);
  },
  "identities.clear": async function (params) {
    const record = this._.identities.find(String(params.identity ?? "default"));
    if (!record) throw new WorkspaceError("UNKNOWN_IDENTITY", "no such identity");
    await this._.identities.clear(record, { site: params.site });
    return { cleared: record.name, site: params.site ?? null };
  },
  "identities.remove": async function (params) {
    const record = this._.identities.find(String(params.identity));
    if (!record || record.key === "default") throw new WorkspaceError("UNKNOWN_IDENTITY", "no such identity (the default identity cannot be removed)");
    for (const page of [...this._.pages.values()]) if (page.identity.key === record.key) this._.closePage(page);
    // Human tabs of this container too.
    try {
      const { ContextualIdentityService } = ChromeUtils.importESModule("moz-src:///toolkit/components/contextualidentity/ContextualIdentityService.sys.mjs");
      ContextualIdentityService.closeContainerTabs(record.userContextId);
    } catch {}
    await this._.identities.remove(record.key);
    return { removed: record.name };
  },
  "cookies.list": function (params) {
    const record = this._.identities.find(String(params.identity ?? "default"));
    if (!record) throw new WorkspaceError("UNKNOWN_IDENTITY", "no such identity");
    return { identity: record.name, values: false, cookies: this._.identities.cookies(record, { domain: params.domain, values: false }) };
  },
  "login.open": async function (params) {
    const record = this._.identities.find(String(params.identity ?? "default"));
    if (!record) throw new WorkspaceError("UNKNOWN_IDENTITY", "no such identity");
    const login = await this.openLogin({ url: params.url, site: params.site, identity: record, reason: params.reason ?? "", show: true });
    return { ...this._.loginView(login), ...(login.message ? { message: login.message } : {}) };
  },
  "login.list": function () { return { requests: [...this._.logins.values()].map(login => this._.loginView(login)) }; },
  "login.resolve": function (params) {
    const login = this._.logins.get(String(params.request_id));
    if (!login) throw new WorkspaceError("NOT_FOUND", "no such sign-in request");
    this._.resolveLogin(login, params.state === "declined" ? "declined" : "signed_in");
    return this._.loginView(login);
  },
  "open": function (params) {
    // Open a URL as an identity, in a tab that belongs to the person.
    const record = this._.identities.find(String(params.identity ?? "default"));
    if (!record) throw new WorkspaceError("UNKNOWN_IDENTITY", "no such identity");
    const uri = Services.io.newURI(String(params.url));
    if (!/^https?$/.test(uri.scheme)) throw new WorkspaceError("INVALID_URL", "only http and https");
    const window = this._.window();
    window.gBrowser.addTab(uri.spec, { triggeringPrincipal: Services.scriptSecurityManager.getSystemPrincipal(), userContextId: record.userContextId,
      inBackground: false, skipRoute: true });
    if (params.show !== false) this.showWindow();
    return { opened: uri.spec, identity: record.name };
  },
  "quit": function () {
    this._.saveNow();
    setTimeout(() => Services.startup.quit(Ci.nsIAppStartup.eForceQuit), 50);
    return { quitting: true };
  },
};

export const Workspace = new WorkspaceService();
