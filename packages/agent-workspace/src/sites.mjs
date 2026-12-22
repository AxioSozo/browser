// Sites the person signs in to, and the check that says whether a sign-in still holds.
//
// A site: { login: page to sign in on, url: page to check, in / out: patterns that
// say "signed in" / "signed out" when matched against the checked page's address,
// or against the result of `probe` (a JavaScript expression run in that page) }.
// <home>/sites.json adds sites and overrides fields of the built-in ones.
import { spawnSync } from "node:child_process";
import { WorkspaceClient } from "./client.mjs";
import { agentHome, paths, readJson, writeJson } from "./home.mjs";

export const BUILT_IN_SITES = {
  google: { login: "https://accounts.google.com/", url: "https://myaccount.google.com/", in: "^https://myaccount\\.google\\.com/", out: "accounts\\.google\\.com|google\\.com/account/about",
    domain: "google.com", cookie: "SID" },
  x: { login: "https://x.com/i/flow/login", url: "https://x.com/home",
    probe: "location.pathname + (document.querySelector('[data-testid=SideNav_AccountSwitcher_Button], [data-testid=AppTabBar_Notifications_Link], a[href=\\'/notifications\\']') ? ' #account' : '')", in: "#account", out: "^/(login|logout|i/flow)",
    domain: "x.com", cookie: "auth_token" },
  linkedin: { login: "https://www.linkedin.com/login", url: "https://www.linkedin.com/feed/", in: "linkedin\\.com/feed", out: "/(login|authwall|uas/|checkpoint/lg|signup)",
    domain: "linkedin.com", cookie: "li_at" },
  github: { login: "https://github.com/login", url: "https://github.com/settings/profile", in: "github\\.com/settings", out: "github\\.com/(login|session)",
    domain: "github.com", cookie: "user_session" },
  chatgpt: { login: "https://chatgpt.com/auth/login", url: "https://chatgpt.com/",
    probe: "fetch('/api/auth/session').then(r => r.ok ? r.json() : null).then(s => !s ? '' : (s.user ? 'in' : 'out')).catch(() => '')", in: "^in$", out: "^out$",
    domain: "chatgpt.com", cookie: "__Secure-next-auth.session-token" },
};

export function loadSites(home = agentHome()) {
  const own = readJson(paths(home).sites);
  const sites = structuredClone(BUILT_IN_SITES);
  if (own && typeof own === "object") {
    for (const [name, site] of Object.entries(own)) if (site && typeof site === "object") sites[name] = { ...sites[name], ...site };
  }
  return sites;
}

const REMIND_MS = 24 * 3600 * 1000;
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));

/** "in" | "out" | "unknown" from what the page said. */
export function judge(site, value) {
  const text = String(value ?? "");
  if (site.in && new RegExp(site.in).test(text)) return "in";
  if (site.out && new RegExp(site.out).test(text)) return "out";
  return "unknown";
}

/**
 * The new state entry of a site after a check, and whether the person should be told.
 * Only a sign-in that existed is reported when it ends, at most once a day; a site that was
 * never signed in stays quiet, and "unknown" (slow page, a bot check) keeps the last real answer.
 */
export function nextState(previous = {}, result, now = Date.now()) {
  const stamp = new Date(now).toISOString();
  const entry = { state: result, checked: stamp, since: previous.state === result ? previous.since : stamp, notified: previous.notified,
    everIn: previous.everIn || result === "in" || undefined };
  let notify = false;
  if (result === "out" && previous.everIn && (previous.state !== "out" || !previous.notified || now - Date.parse(previous.notified) > REMIND_MS)) {
    notify = true;
    entry.notified = stamp;
  }
  if (result === "in") delete entry.notified;
  if (result === "unknown" && previous.state) Object.assign(entry, { state: previous.state, since: previous.since, checked: previous.checked, unknownAt: stamp });
  return { entry, notify };
}

export function notifyPerson(title, text) {
  try {
    if (process.platform === "darwin") {
      const quote = value => JSON.stringify(String(value));
      spawnSync("/usr/bin/osascript", ["-e", `display notification ${quote(text)} with title ${quote(title)} sound name "Glass"`], { stdio: "ignore", timeout: 5000 });
    } else if (process.platform === "linux") spawnSync("notify-send", [title, text], { stdio: "ignore", timeout: 5000 });
  } catch { /* no desktop session: the state file still has it */ }
}

/**
 * Visits each site's check page in a background tab of the identity, which also keeps the
 * session in use, and records whether it is signed in. No cookie value is read.
 * → { name: "in" | "out" | "unknown" }, and the names whose sign-in ended.
 */
export async function checkSites({ home = agentHome(), names, identity = "default", sites = loadSites(home), log = () => {}, timeoutMs = 25000 } = {}) {
  const list = names?.length ? names : Object.keys(sites);
  const unknown = list.filter(name => !sites[name]);
  if (unknown.length) throw Object.assign(new Error(`unknown site(s): ${unknown.join(", ")}. Known: ${Object.keys(sites).join(", ")}; add your own in ${paths(home).sites}`), { code: "UNKNOWN_SITE" });
  const client = await WorkspaceClient.connect({ home, hello: { role: "agent", client: { name: "axiosozo-agent", agent: "sign-in check" }, title: "sign-in check", identity } });
  const stateKey = name => identity === "default" ? name : `${name}@${identity}`;
  const state = readJson(paths(home).authState) ?? {};
  const results = {}, ended = [];
  try {
    for (const name of list) {
      const site = sites[name];
      let result = "unknown";
      let pageId = null;
      try {
        const page = await client.call("pages.new", { url: site.url, background: true, identity, timeout: 20000 });
        pageId = page.pageId;
        const deadline = Date.now() + (site.timeoutMs || timeoutMs);
        while (Date.now() < deadline && result === "unknown") {
          await sleep(1500);
          let value;
          try { value = (await client.call("page.evaluate", { pageId, function: `() => (${site.probe || "location.href"})`, settle: false })).json; }
          catch { continue; } // mid-navigation
          result = judge(site, typeof value === "string" ? JSON.parse(value) : value);
        }
      } catch (error) { log(`${name}: ${error.message}`); }
      finally { if (pageId !== null) await client.call("pages.close", { pageId }).catch(() => {}); }
      const { entry, notify } = nextState(state[stateKey(name)], result);
      state[stateKey(name)] = entry;
      if (notify) ended.push(name);
      results[name] = result;
    }
    await client.call("session.end").catch(() => {});
  } finally { client.close(); }
  writeJson(paths(home).authState, state);
  return { results, ended };
}
