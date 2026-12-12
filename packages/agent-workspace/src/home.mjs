// The agent home: one folder that holds everything the agent browser owns.
//
//   <home>/profile/         the browser profile (cookies, identities, sign-ins)
//   <home>/endpoint.json    written by the running browser: how to reach it
//   <home>/s                the endpoint socket (POSIX)
//   <home>/uploads/         files agents may upload from any working folder
//   <home>/downloads/       where the agent browser saves downloads
//   <home>/config.json      optional: {"app": "/path/to/AxioSozo.app", "proxy": "http://127.0.0.1:47380", "proxyBypass": "…"}
//   <home>/browser.log      the browser's own output
//   <home>/sessions.json    written by the browser: agent sessions and tabs, reopened after a restart
//   <home>/hold.json        "do not start the browser now": a sign-in window is open, or the person stopped it
//   <home>/supervisor.json  the process that keeps the browser running (axiosozo-agent run), if any
//   <home>/sites.json       optional: sites for `auth check` and `login`, added to the built-in ones
//   <home>/auth-state.json  the last sign-in check per site
import { chmodSync, existsSync, mkdirSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { join, resolve } from "node:path";

export function agentHome(env = process.env) {
  return resolve(env.AXIOSOZO_AGENT_HOME || join(homedir(), ".axiosozo", "agent"));
}

export function paths(home = agentHome()) {
  return { home, profile: join(home, "profile"), endpoint: join(home, "endpoint.json"), socket: join(home, "s"), uploads: join(home, "uploads"),
    downloads: join(home, "downloads"), config: join(home, "config.json"), log: join(home, "browser.log"),
    role: join(home, "profile", "axiosozo", "profile-role.json"), userJs: join(home, "profile", "user.js"),
    hold: join(home, "hold.json"), supervisor: join(home, "supervisor.json"), sites: join(home, "sites.json"), authState: join(home, "auth-state.json"),
    serviceLog: join(home, "service.log") };
}

export function readJson(file) {
  try { return JSON.parse(readFileSync(file, "utf8")); } catch { return null; }
}

export function readEndpoint(home = agentHome()) {
  const endpoint = readJson(paths(home).endpoint);
  if (!endpoint || endpoint.version !== 1 || (endpoint.transport !== "unix" && endpoint.transport !== "tcp")) return null;
  return endpoint;
}

export function processAlive(pid) {
  if (!Number.isInteger(pid) || pid <= 0) return false;
  try { process.kill(pid, 0); return true; } catch (error) { return error.code === "EPERM"; }
}

export function writeJson(file, value) {
  writeFileSync(file + ".tmp", JSON.stringify(value, null, 2) + "\n", { mode: 0o600 });
  renameSync(file + ".tmp", file);
}

/** The hold that is in force, or null. A hold with a pid ends when that process does. */
export function readHold(home = agentHome()) {
  const hold = readJson(paths(home).hold);
  if (!hold || typeof hold.reason !== "string") return null;
  if (hold.pid !== undefined && !processAlive(hold.pid)) { rmSync(paths(home).hold, { force: true }); return null; }
  return hold;
}
export function setHold(home, hold) { mkdirSync(home, { recursive: true, mode: 0o700 }); writeJson(paths(home).hold, { ...hold, at: new Date().toISOString() }); }
export function clearHold(home) { rmSync(paths(home).hold, { force: true }); }

/** The pid of a live `axiosozo-agent run` for this home, or null. */
export function supervisorPid(home = agentHome()) {
  const pid = readJson(paths(home).supervisor)?.pid;
  return processAlive(pid) && pid !== process.pid ? pid : null;
}

// Addresses that never go through the proxy: this machine, the local network, the tailnet.
export const PROXY_BYPASS = "localhost, 127.0.0.1, ::1, .local, .ts.net, 100.64.0.0/10, 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16";

/** "http://host:port" or "host:port" → the browser's proxy preferences; nothing for no proxy. */
export function proxyPrefs(proxy, bypass = PROXY_BYPASS) {
  if (!proxy) return {};
  const match = /^(?:http:\/\/)?(\[[0-9a-f:]+\]|[^:/\s]+):(\d{1,5})\/?$/i.exec(String(proxy).trim());
  if (!match || Number(match[2]) < 1 || Number(match[2]) > 65535) throw Object.assign(new Error(`proxy must be http://host:port, got ${proxy}`), { code: "INVALID_PROXY" });
  const host = match[1].replace(/^\[|\]$/g, ""), port = Number(match[2]);
  return { "network.proxy.type": 1, "network.proxy.http": host, "network.proxy.http_port": port, "network.proxy.ssl": host, "network.proxy.ssl_port": port,
    "network.proxy.share_proxy_settings": true, "network.proxy.no_proxies_on": bypass, "network.proxy.allow_hijacking_localhost": false,
    // Names are resolved by the proxy, never here: no lookups ahead of a navigation, no DNS over HTTPS beside it.
    "network.dns.disablePrefetch": true, "network.predictor.enabled": false, "network.trr.mode": 5 };
}

// Preferences of the agent profile. They are written to user.js on every start,
// so the profile always matches the version of the tool that started it.
export function profilePrefs({ home, extra = {}, proxy = readConfig(home).proxy, proxyBypass = readConfig(home).proxyBypass }) {
  const p = paths(home);
  return {
    // Input needs focus inside the browser; this keeps it from taking the system's focus.
    "focusmanager.testmode": true,
    // The agent workspace itself.
    "axiosozo.workspace.enabled": true,
    // A covered window must keep rendering (Windows; macOS uses MOZ_WINDOW_OCCLUSION).
    "widget.windows.window_occlusion_tracking.enabled": false,
    // Identities are containers.
    "privacy.userContext.enabled": true,
    "privacy.userContext.ui.enabled": true,
    // Saved passwords are never filled in for an agent to submit or read.
    "signon.autofillForms": false,
    "signon.autofillForms.http": false,
    // A fresh window on every start: sign-ins persist, tabs do not.
    "browser.sessionstore.resume_from_crash": false,
    "browser.sessionstore.max_resumed_crashes": 0,
    "browser.startup.page": 0,
    "browser.startup.homepage": "about:blank",
    "browser.startup.homepage_override.mstone": "ignore",
    "startup.homepage_welcome_url": "",
    "startup.homepage_welcome_url.additional": "",
    "browser.aboutwelcome.enabled": false,
    "zen.welcome-screen.seen": true,
    "zen.updates.show-update-notification": false,
    "axiosozo.home.introduced": true,
    "browser.shell.checkDefaultBrowser": false,
    "browser.tabs.warnOnClose": false,
    "browser.tabs.warnOnCloseOtherTabs": false,
    "browser.warnOnQuit": false,
    "browser.warnOnQuitShortcut": false,
    "browser.tabs.closeWindowWithLastTab": false,
    "browser.tabs.unloadOnLowMemory": false,
    "datareporting.policy.dataSubmissionEnabled": false,
    "toolkit.telemetry.reportingpolicy.firstRun": false,
    // Downloads go to the agent home without a prompt.
    "browser.download.dir": p.downloads,
    "browser.download.folderList": 2,
    "browser.download.useDownloadDir": true,
    "browser.download.always_ask_before_handling_new_types": false,
    "browser.download.alwaysOpenPanel": false,
    // No proxy configured: the system's settings, as in any profile.
    ...(proxy ? proxyPrefs(proxy, proxyBypass || PROXY_BYPASS) : { "network.proxy.type": 5 }),
    ...extra,
  };
}

export function prepareHome({ home = agentHome(), prefs = {} } = {}) {
  const p = paths(home);
  for (const dir of [p.home, p.profile, join(p.profile, "axiosozo"), p.uploads, p.downloads]) mkdirSync(dir, { recursive: true, mode: 0o700 });
  try { chmodSync(p.home, 0o700); } catch {}
  writeFileSync(p.role, JSON.stringify({ role: "agent", home: p.home }, null, 2) + "\n", { mode: 0o600 });
  const all = profilePrefs({ home, extra: prefs });
  const lines = Object.entries(all).map(([name, value]) => `user_pref(${JSON.stringify(name)}, ${JSON.stringify(value)});`);
  writeFileSync(p.userJs, "// Written by axiosozo-agent on every start. Changes here are overwritten.\n" + lines.join("\n") + "\n", { mode: 0o600 });
  return p;
}

export function readConfig(home = agentHome()) {
  const config = readJson(paths(home).config);
  return config && typeof config === "object" ? config : {};
}

export function writeConfig(home, config) {
  mkdirSync(home, { recursive: true, mode: 0o700 });
  writeFileSync(paths(home).config, JSON.stringify(config, null, 2) + "\n", { mode: 0o600 });
}

export { existsSync };
