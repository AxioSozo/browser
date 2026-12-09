/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. https://mozilla.org/MPL/2.0/ */

// Identities: named cookie jars (contracts/agent-workspace-v1.md §4).
//
// An identity is one Gecko container (userContextId) with a stable key and a
// name. Every tab belongs to exactly one identity and keeps it for life, so
// "cookies per tab" is: pick the identity when the tab opens. Callers use the
// key or the name; the numeric userContextId never leaves this module's
// records. "default" is the profile's own jar (userContextId 0).

const lazy = {};
ChromeUtils.defineESModuleGetters(lazy, {
  ContextualIdentityService: "moz-src:///toolkit/components/contextualidentity/ContextualIdentityService.sys.mjs",
});

const STORE = "identities.json";
const COLORS = ["blue", "turquoise", "green", "yellow", "orange", "red", "pink", "purple"];
const ICONS = ["fingerprint", "briefcase", "dollar", "cart", "vacation", "gift", "food", "fruit", "pet", "tree", "chill", "circle", "fence"];
const NAME_LIMIT = 64;

export class IdentityError extends Error {
  constructor(code, message) { super(message || code); this.code = code; }
}

function cleanName(name) {
  if (typeof name !== "string") throw new IdentityError("INVALID_PARAMS", "identity name must be a string");
  const cleaned = name.replace(/[\u0000-\u001f\u007f]/g, " ").trim();
  if (!cleaned || cleaned.length > NAME_LIMIT) throw new IdentityError("INVALID_PARAMS", `identity name must be 1–${NAME_LIMIT} characters`);
  return cleaned;
}

function randomKey() {
  return "i_" + Services.uuid.generateUUID().toString().replace(/[^0-9a-f]/g, "").slice(0, 12);
}

function cookieExpiry(cookie) {
  if (cookie.isSession) return null;
  let value = Number(cookie.expiry);
  if (!Number.isFinite(value) || value <= 0) return null;
  if (value < 1e11) value *= 1000; // older Gecko reports seconds
  return new Date(value).toISOString();
}

const SAME_SITE = ["none", "lax", "strict"];

function clearData(run) {
  return new Promise(resolve => {
    try { run({ onDataDeleted: () => resolve() }); } catch (error) { console.error("AxioSozo workspace: clear data", error); resolve(); }
  });
}

/**
 * Records: { key, name, userContextId, color, icon, kind: "named"|"scratch",
 *   createdBy: "human"|"agent", owner: session id|null (scratch only),
 *   agents: boolean (agents may open tabs in it),
 *   cookieAccess: boolean (agents may read/write cookie values),
 *   createdAt, lastUsed }
 */
export class WorkspaceIdentities {
  #file;
  #records = [];
  #loaded = false;
  #saving = Promise.resolve();
  onChange = null;

  constructor(profileDir) {
    this.#file = PathUtils.join(profileDir, "axiosozo", STORE);
  }

  async load({ keepScratchOf = new Set() } = {}) {
    if (this.#loaded) return;
    this.#loaded = true;
    lazy.ContextualIdentityService.ensureDataReady();
    let stored = [];
    try {
      const data = await IOUtils.readJSON(this.#file);
      if (Array.isArray(data?.identities)) stored = data.identities;
    } catch {}
    const live = new Set(lazy.ContextualIdentityService.getPublicIdentities().map(item => item.userContextId));
    // Scratch jars survive a restart only with the session that owns them; named ones need their container.
    for (const record of stored) {
      if (record?.kind === "scratch" && !(keepScratchOf.has(record.owner) && live.has(record.userContextId))) {
        if (live.has(record.userContextId)) { try { lazy.ContextualIdentityService.remove(record.userContextId); } catch {} }
        continue;
      }
      if (typeof record?.key === "string" && live.has(record.userContextId)) this.#records.push(record);
    }
    this.#save();
  }

  #save() {
    const snapshot = JSON.stringify({ version: 1, identities: this.#records });
    this.#saving = this.#saving.then(async () => {
      await IOUtils.makeDirectory(PathUtils.parent(this.#file), { ignoreExisting: true });
      await IOUtils.writeUTF8(this.#file, snapshot, { tmpPath: this.#file + ".tmp" });
    }).catch(error => console.error("AxioSozo workspace: identities save", error));
    try { this.onChange?.(); } catch {}
    return this.#saving;
  }

  flush() { return this.#saving; }

  #default() {
    return { key: "default", name: "Default", userContextId: 0, color: "toolbar", icon: "circle", kind: "named",
      createdBy: "human", owner: null, agents: true, cookieAccess: Services.prefs.getBoolPref("axiosozo.workspace.defaultCookieAccess", false),
      createdAt: null, lastUsed: null };
  }

  all() { return [this.#default(), ...this.#records]; }

  byUserContextId(id) {
    if (!id) return this.#default();
    return this.#records.find(record => record.userContextId === id) ?? null;
  }

  /** Lookup by key, or by name (case-insensitive). */
  find(ref) {
    if (ref === undefined || ref === null || ref === "" || ref === "default") return this.#default();
    if (typeof ref !== "string") return null;
    const lowered = ref.trim().toLowerCase();
    if (lowered === this.#default().name.toLowerCase()) return this.#default();
    return this.#records.find(record => record.key === ref)
      ?? this.#records.find(record => record.kind === "named" && record.name.toLowerCase() === lowered) ?? null;
  }

  /** An existing container the human made in Firefox's own UI becomes an identity on first use. */
  adopt(userContextId) {
    const existing = this.byUserContextId(userContextId);
    if (existing) return existing;
    const container = lazy.ContextualIdentityService.getPublicIdentityFromId(userContextId);
    if (!container) return null;
    const record = { key: randomKey(), name: lazy.ContextualIdentityService.getUserContextLabel(userContextId) || `Container ${userContextId}`,
      userContextId, color: container.color, icon: container.icon, kind: "named", createdBy: "human", owner: null,
      agents: true, cookieAccess: false, createdAt: new Date().toISOString(), lastUsed: null };
    this.#records.push(record);
    this.#save();
    return record;
  }

  create({ name, createdBy = "human", kind = "named", owner = null, color, icon, cookieAccess } = {}) {
    const label = kind === "scratch" ? (name ? cleanName(name) : "Scratch") : cleanName(name);
    if (kind === "named" && this.find(label) && this.find(label).key !== "default") throw new IdentityError("IDENTITY_EXISTS", `identity "${label}" already exists`);
    if (kind === "named" && label.toLowerCase() === "default") throw new IdentityError("IDENTITY_EXISTS", "\"default\" is the profile's own identity");
    const index = this.#records.length;
    const container = lazy.ContextualIdentityService.create(label,
      ICONS.includes(icon) ? icon : (kind === "scratch" ? "chill" : createdBy === "agent" ? "circle" : "fingerprint"),
      COLORS.includes(color) ? color : COLORS[index % COLORS.length]);
    const record = { key: randomKey(), name: label, userContextId: container.userContextId, color: container.color, icon: container.icon,
      kind, createdBy, owner, agents: true,
      // Jars an agent made hold only what that agent put there; jars the human
      // made may hold real sign-ins, so their cookie values stay private.
      cookieAccess: typeof cookieAccess === "boolean" ? cookieAccess : createdBy === "agent",
      createdAt: new Date().toISOString(), lastUsed: null };
    this.#records.push(record);
    this.#save();
    return record;
  }

  update(key, changes) {
    const record = this.#records.find(item => item.key === key);
    if (!record) {
      if (key === "default" && typeof changes.cookieAccess === "boolean") {
        Services.prefs.setBoolPref("axiosozo.workspace.defaultCookieAccess", changes.cookieAccess);
        try { this.onChange?.(); } catch {}
        return this.#default();
      }
      throw new IdentityError("UNKNOWN_IDENTITY", "no such identity");
    }
    if (changes.name !== undefined) {
      const name = cleanName(changes.name);
      const clash = this.find(name);
      if (clash && clash.key !== record.key) throw new IdentityError("IDENTITY_EXISTS", `identity "${name}" already exists`);
      record.name = name;
    }
    if (COLORS.includes(changes.color)) record.color = changes.color;
    if (ICONS.includes(changes.icon)) record.icon = changes.icon;
    if (typeof changes.agents === "boolean") record.agents = changes.agents;
    if (typeof changes.cookieAccess === "boolean") record.cookieAccess = changes.cookieAccess;
    try { lazy.ContextualIdentityService.update(record.userContextId, record.name, record.icon, record.color); } catch (error) { console.error(error); }
    this.#save();
    return record;
  }

  touch(record) {
    const live = this.#records.find(item => item.key === record.key);
    if (live) live.lastUsed = new Date().toISOString();
  }

  /** Deletes the identity and all of its data. Tabs must be closed by the caller first. */
  async remove(key) {
    const index = this.#records.findIndex(item => item.key === key);
    if (index < 0) throw new IdentityError(key === "default" ? "INVALID_PARAMS" : "UNKNOWN_IDENTITY", key === "default" ? "the default identity cannot be removed" : "no such identity");
    const [record] = this.#records.splice(index, 1);
    await clearData(callback => Services.clearData.deleteDataFromOriginAttributesPattern({ userContextId: record.userContextId }, callback));
    try { lazy.ContextualIdentityService.remove(record.userContextId); } catch (error) { console.error(error); }
    await this.#save();
    return true;
  }

  /** Sign out: clears cookies and site data, keeps the identity. With a site, only that site. */
  async clear(record, { site } = {}) {
    const pattern = { userContextId: record.userContextId };
    if (site) {
      const host = hostOf(site);
      await clearData(callback => Services.clearData.deleteDataFromSite(host, pattern, true,
        Ci.nsIClearDataService.CLEAR_COOKIES | Ci.nsIClearDataService.CLEAR_DOM_STORAGES | Ci.nsIClearDataService.CLEAR_AUTH_TOKENS
          | Ci.nsIClearDataService.CLEAR_AUTH_CACHE | Ci.nsIClearDataService.CLEAR_ALL_CACHES, callback));
      return;
    }
    if (record.userContextId === 0) {
      // The default jar: only origin attributes with userContextId 0. Other identities are untouched.
      await clearData(callback => Services.clearData.deleteDataFromOriginAttributesPattern({ userContextId: 0 }, callback));
      return;
    }
    await clearData(callback => Services.clearData.deleteDataFromOriginAttributesPattern(pattern, callback));
  }

  #cookies(record, domain) {
    const pattern = JSON.stringify({ userContextId: record.userContextId });
    const host = domain ? hostOf(domain) : undefined;
    return host ? Services.cookies.getCookiesWithOriginAttributes(pattern, host) : Services.cookies.getCookiesWithOriginAttributes(pattern);
  }

  /** Cookie facts. Values are included only when `values` is true (caller checked the permission). */
  cookies(record, { domain, values = false } = {}) {
    return this.#cookies(record, domain).map(cookie => {
      const item = { name: cookie.name, domain: cookie.host, path: cookie.path, secure: cookie.isSecure, httpOnly: cookie.isHttpOnly,
        sameSite: SAME_SITE[cookie.sameSite] ?? "none", session: cookie.isSession, expires: cookieExpiry(cookie) };
      if (values) item.value = cookie.value;
      return item;
    });
  }

  /** Per-site cookie counts, for the human's overview. */
  sites(record) {
    const counts = new Map();
    for (const cookie of this.#cookies(record)) {
      let site = cookie.rawHost || cookie.host.replace(/^\./, "");
      try { site = Services.eTLD.getBaseDomainFromHost(site); } catch {}
      counts.set(site, (counts.get(site) ?? 0) + 1);
    }
    return [...counts].map(([site, cookies]) => ({ site, cookies })).sort((a, b) => a.site.localeCompare(b.site));
  }

  setCookie(record, cookie) {
    const { name, value = "", path = "/", secure, httpOnly = false, sameSite = "lax", expires } = cookie ?? {};
    let domain = cookie?.domain;
    let https = secure;
    if (cookie?.url) {
      const url = URL.parse(cookie.url);
      if (!url || !/^https?:$/.test(url.protocol)) throw new IdentityError("INVALID_PARAMS", "cookie url must be http(s)");
      domain ??= url.hostname;
      https ??= url.protocol === "https:";
    }
    if (typeof name !== "string" || !name || typeof value !== "string" || typeof domain !== "string" || !domain) {
      throw new IdentityError("INVALID_PARAMS", "cookie needs name, value and domain (or url)");
    }
    const sameSiteIndex = SAME_SITE.indexOf(String(sameSite).toLowerCase());
    if (sameSiteIndex < 0) throw new IdentityError("INVALID_PARAMS", "sameSite must be none, lax or strict");
    let expiry = 0, session = true;
    if (expires !== undefined && expires !== null) {
      const at = typeof expires === "number" ? (expires < 1e11 ? expires * 1000 : expires) : Date.parse(expires);
      if (!Number.isFinite(at)) throw new IdentityError("INVALID_PARAMS", "cookie expires must be a date or a timestamp");
      expiry = Math.round(at); session = false;
    } else {
      expiry = Date.now() + 400 * 86400 * 1000; // ignored for session cookies, but must be valid
    }
    const isSecure = !!https;
    const validation = Services.cookies.add(domain, path, name, value, isSecure, !!httpOnly, session, expiry,
      { userContextId: record.userContextId }, sameSiteIndex, isSecure ? Ci.nsICookie.SCHEME_HTTPS : Ci.nsICookie.SCHEME_HTTP);
    const ok = Ci.nsICookieValidation?.eOK ?? 0;
    if (validation && typeof validation.result === "number" && validation.result !== ok) {
      throw new IdentityError("INVALID_PARAMS", `cookie rejected: ${validation.errorString || validation.result}`);
    }
    return true;
  }

  deleteCookies(record, { name, domain } = {}) {
    let removed = 0;
    for (const cookie of this.#cookies(record, domain)) {
      if (name && cookie.name !== name) continue;
      Services.cookies.remove(cookie.host, cookie.name, cookie.path, cookie.originAttributes);
      removed++;
    }
    return removed;
  }

  /** Scratch jars of a session that ended. */
  async removeOwned(owner) {
    for (const record of this.#records.filter(item => item.kind === "scratch" && item.owner === owner)) {
      try { await this.remove(record.key); } catch (error) { console.error(error); }
    }
  }
}

export function hostOf(site) {
  if (typeof site !== "string" || !site.trim()) throw new IdentityError("INVALID_PARAMS", "site must be a host or URL");
  const text = site.trim();
  const url = URL.parse(/^[a-z][a-z0-9+.-]*:\/\//i.test(text) ? text : "https://" + text);
  if (!url?.hostname) throw new IdentityError("INVALID_PARAMS", "site must be a host or URL");
  return url.hostname.replace(/^\./, "");
}
