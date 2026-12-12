// Finds the AxioSozo browser, starts it on the agent profile and stops it.
import { spawn, spawnSync } from "node:child_process";
import { closeSync, existsSync, mkdirSync, openSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { delimiter, join } from "node:path";
import { WorkspaceClient } from "./client.mjs";
import { agentHome, clearHold, paths, prepareHome, processAlive, readConfig, readEndpoint, readHold, setHold, supervisorPid } from "./home.mjs";

const BINARY_NAMES = ["axiosozo", "axiosozo-dev", "zen", "firefox"];
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));

function candidates(env) {
  const home = homedir();
  if (process.platform === "darwin") {
    return ["/Applications/AxioSozo.app", join(home, "Applications", "AxioSozo.app"), join(home, "Applications", "AxioSozo Agent.app"), "/Applications/AxioSozo Dev.app", join(home, "Applications", "AxioSozo Dev.app")];
  }
  if (process.platform === "win32") {
    return [env.LOCALAPPDATA && join(env.LOCALAPPDATA, "AxioSozo"), env.ProgramFiles && join(env.ProgramFiles, "AxioSozo"),
      env["ProgramFiles(x86)"] && join(env["ProgramFiles(x86)"], "AxioSozo")].filter(Boolean);
  }
  const onPath = (env.PATH ?? "").split(delimiter).filter(Boolean).map(dir => join(dir, "axiosozo"));
  return [...onPath, "/opt/axiosozo", join(home, ".local", "share", "axiosozo"), "/usr/lib/axiosozo"];
}

/** A path to an .app bundle, an install folder or the binary itself → the binary, or null. */
export function resolveBinary(path) {
  if (!path || !existsSync(path)) return null;
  const stat = statSync(path);
  if (stat.isFile()) return path;
  if (path.replace(/\/+$/, "").endsWith(".app")) {
    const macos = join(path, "Contents", "MacOS");
    let name = null;
    try { name = /<key>CFBundleExecutable<\/key>\s*<string>([^<]+)<\/string>/.exec(readFileSync(join(path, "Contents", "Info.plist"), "utf8"))?.[1] ?? null; } catch {}
    for (const candidate of [name, ...BINARY_NAMES].filter(Boolean)) if (existsSync(join(macos, candidate))) return join(macos, candidate);
    return null;
  }
  const suffix = process.platform === "win32" ? ".exe" : "";
  for (const name of BINARY_NAMES) if (existsSync(join(path, name + suffix))) return join(path, name + suffix);
  try {
    const app = readdirSync(path).find(entry => entry.endsWith(".app"));
    if (app) return resolveBinary(join(path, app));
  } catch {}
  return null;
}

export function findBrowser({ app, home = agentHome(), env = process.env } = {}) {
  const tried = [];
  for (const candidate of [app, env.AXIOSOZO_BROWSER, readConfig(home).app, ...candidates(env)]) {
    if (!candidate) continue;
    tried.push(candidate);
    const binary = resolveBinary(candidate);
    if (binary) return { binary, source: candidate };
  }
  const error = new Error(`AxioSozo was not found. Tried: ${tried.join(", ") || "(nothing)"}. Point to it with: axiosozo-agent start --app <path>, or set AXIOSOZO_BROWSER.`);
  error.code = "NO_BROWSER";
  throw error;
}

export function hasDisplay(env = process.env) {
  if (process.platform === "linux") return !!(env.DISPLAY || env.WAYLAND_DISPLAY);
  return true;
}

/** → {state: "running", endpoint, status} | {state: "stopped"} | {state: "stale", endpoint} */
export async function probe(home = agentHome()) {
  const endpoint = readEndpoint(home);
  if (!endpoint) return { state: "stopped" };
  try {
    const client = await WorkspaceClient.connect({ endpoint, hello: { role: "admin", client: { name: "cli" } }, timeoutMs: 3000 });
    try { return { state: "running", endpoint, status: await client.call("status") }; }
    finally { client.close(); }
  } catch {
    return { state: processAlive(endpoint.pid) ? "unreachable" : "stale", endpoint };
  }
}

function failure(code, message) { return Object.assign(new Error(message), { code }); }

/** Starts the browser process on the agent profile. → { child, binary, mode, paths } */
export function spawnBrowser({ home = agentHome(), app, mode = "headless", prefs = {}, env = process.env, transport, extraArgs = [], detached = true } = {}) {
  const { binary } = findBrowser({ app, home, env });
  if (mode !== "headless" && mode !== "window") throw failure("INVALID_MODE", "mode must be headless or window");
  if (mode !== "headless" && !hasDisplay(env)) throw failure("NO_DISPLAY", "this machine has no display; start without --window (the browser then runs headless)");
  const p = prepareHome({ home, prefs });
  rmSync(p.endpoint, { force: true });
  if (process.platform !== "win32") rmSync(p.socket, { force: true });
  const args = ["-profile", p.profile, "-no-remote", "-new-instance"];
  if (process.platform === "win32") args.push("-wait-for-browser");
  if (mode === "headless") args.push("--headless");
  args.push(...extraArgs, "about:blank");
  // A window that other windows cover must keep running: no occlusion tracking (macOS; Windows has a pref for it).
  const childEnv = { ...env, AXIOSOZO_AGENT_HOME: p.home, MOZ_CRASHREPORTER_DISABLE: "1", MOZ_WINDOW_OCCLUSION: "0" };
  if (transport) childEnv.AXIOSOZO_AGENT_TRANSPORT = transport;
  // A leftover remote-control variable must not turn the agent browser into a test browser.
  delete childEnv.MOZ_REMOTE_ALLOW_SYSTEM_ACCESS;
  const log = openSync(p.log, "a", 0o600);
  try {
    const child = spawn(binary, args, { detached, stdio: ["ignore", log, log], env: childEnv, windowsHide: mode !== "window" });
    if (detached) child.unref();
    return { child, binary, mode, paths: p };
  } finally { closeSync(log); }
}

async function waitRunning(home, timeoutMs, exited = () => undefined, log = paths(home).log) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const now = await probe(home);
    if (now.state === "running") return now;
    // Exit code 0 is not a failure: on Windows the started process may hand over to the real browser process and leave.
    const code = exited();
    if (code !== undefined && code !== 0) throw failure("START_FAILED", `the browser exited with code ${code} before the agent workspace came up; see ${log}`);
    await sleep(150);
  }
  throw failure("START_TIMEOUT", `the agent workspace did not come up within ${Math.round(timeoutMs / 1000)} s; see ${log}. Is this an AxioSozo build with the agent workspace?`);
}

/**
 * Starts the agent browser if it is not running.
 * mode: "headless" (the default: no window, nothing on screen, the same on every system) or "window"
 * (a real window, for signing in and for watching agents work). A window is never minimized: a
 * minimized or covered window gets no animation frames and its pages stall.
 *
 * Two things can stand in the way of starting it here. A hold (hold.json): a sign-in window is open
 * in another command, which brings the browser back when the person is done; this call waits for
 * that. A supervisor (`axiosozo-agent run`, the service): it starts the browser itself; this call
 * waits for it. `direct` skips both and is for the command that owns the hold.
 */
export async function start({ home = agentHome(), app, mode, prefs = {}, env = process.env, timeoutMs = 90000, transport, extraArgs = [], direct = false } = {}) {
  const before = await probe(home);
  if (before.state === "running") return { started: false, endpoint: before.endpoint, status: before.status };
  if (!direct) {
    const hold = readHold(home);
    // "Stopped by the person" ends when anything asks for the browser again.
    if (hold?.reason === "stopped") clearHold(home);
    else if (hold) {
      const now = await waitRunning(home, 45 * 60 * 1000);
      return { started: false, waited: hold.reason, endpoint: now.endpoint, status: now.status };
    }
    if (supervisorPid(home)) {
      const now = await waitRunning(home, timeoutMs);
      return { started: true, supervised: true, mode: now.status.headless ? "headless" : "window", endpoint: now.endpoint, status: now.status };
    }
  }
  if (before.state === "unreachable") {
    throw failure("UNREACHABLE", `a browser with pid ${before.endpoint.pid} holds the agent profile but does not answer; stop it with: axiosozo-agent stop --force`);
  }
  // One starter at a time: two agents that both find the browser missing must not both start it.
  const lock = join(home, "starting.json");
  mkdirSync(home, { recursive: true, mode: 0o700 });
  for (;;) {
    try { writeFileSync(lock, JSON.stringify({ pid: process.pid }), { flag: "wx", mode: 0o600 }); break; }
    catch (error) {
      if (error.code !== "EEXIST") throw error;
      let owner = null;
      try { owner = JSON.parse(readFileSync(lock, "utf8")).pid; } catch {}
      if (owner === process.pid || !processAlive(owner)) { rmSync(lock, { force: true }); continue; }
      const now = await waitRunning(home, timeoutMs);
      return { started: false, waited: "start", endpoint: now.endpoint, status: now.status };
    }
  }
  try {
    const again = await probe(home);
    if (again.state === "running") return { started: false, endpoint: again.endpoint, status: again.status };
    let exitCode;
    const { child, binary, mode: wanted, paths: p } = spawnBrowser({ home, app, mode: mode ?? "headless", prefs, env, transport, extraArgs });
    child.once("exit", code => { exitCode = code ?? -1; });
    child.once("error", () => { exitCode = -1; });
    const now = await waitRunning(home, timeoutMs, () => exitCode, p.log);
    return { started: true, mode: wanted, binary, endpoint: now.endpoint, status: now.status };
  } finally { rmSync(lock, { force: true }); }
}

/** Stops the browser if it runs and starts it in the given mode. Agent sessions and tabs are reopened; sign-ins stay. */
export async function restart(options = {}) {
  await stop({ home: options.home, force: true, hold: false });
  return start(options);
}

/**
 * Runs `work` with the browser in a window, and puts the browser back the way it was.
 * A browser that runs without a window is restarted with one; agents' sessions and tabs are
 * reopened after each restart, and nothing else starts the browser while the window is open.
 */
export async function withWindow({ home = agentHome(), app, keepWindow = false, reason = "login", onRestart = () => {} } = {}, work) {
  const before = await probe(home);
  if (before.state === "running" && !before.status.headless) return work();
  const held = readHold(home);
  if (held && held.reason !== "stopped") throw failure("BUSY", `another command already has the agent browser's window open (pid ${held.pid}); finish that first`);
  const wasRunning = before.state === "running";
  const supervised = !!supervisorPid(home);
  setHold(home, { pid: process.pid, reason });
  const release = () => clearHold(home);
  process.once("exit", release);
  try {
    if (wasRunning) onRestart(before.status.sessions.reduce((sum, session) => sum + session.pages.length, 0));
    await stop({ home, force: true, hold: false });
    await start({ home, app, mode: "window", direct: true });
    const result = await work();
    if (!keepWindow) {
      await stop({ home, force: true, hold: false });
      // Back to no window if it ran that way; a supervisor brings it back itself once the hold is gone.
      if (supervised) { release(); await start({ home, app, mode: "headless" }); }
      else if (wasRunning) await start({ home, app, mode: "headless", direct: true });
    }
    return result;
  } finally {
    release();
    process.removeListener("exit", release);
  }
}

/** `hold` (default): with a supervisor running, leave a note so that it does not start the browser again at once. */
export async function stop({ home = agentHome(), force = false, timeoutMs = 20000, hold = true } = {}) {
  const supervised = hold && !!supervisorPid(home) && !readHold(home);
  if (supervised) setHold(home, { reason: "stopped" });
  const endpoint = readEndpoint(home);
  if (!endpoint) return { stopped: false, reason: "not running", supervised };
  const { pid } = endpoint;
  try {
    const client = await WorkspaceClient.connect({ endpoint, hello: { role: "admin", client: { name: "cli" } }, timeoutMs: 3000 });
    try { await client.call("quit"); } catch {} finally { client.close(); }
  } catch {
    if (!processAlive(pid)) { rmSync(paths(home).endpoint, { force: true }); return { stopped: false, reason: "not running (stale endpoint removed)" }; }
    if (!force) {
      const error = new Error(`the browser (pid ${pid}) does not answer; use --force to end it`);
      error.code = "UNREACHABLE";
      throw error;
    }
  }
  const deadline = Date.now() + timeoutMs;
  while (processAlive(pid) && Date.now() < deadline) await sleep(100);
  if (processAlive(pid)) {
    if (!force) {
      const error = new Error(`the browser (pid ${pid}) is still closing; use --force to end it`);
      error.code = "STILL_RUNNING";
      throw error;
    }
    if (process.platform === "win32") spawnSync("taskkill", ["/pid", String(pid), "/t", "/f"], { stdio: "ignore" });
    else { try { process.kill(pid, "SIGKILL"); } catch {} }
    await sleep(300);
  }
  rmSync(paths(home).endpoint, { force: true });
  return { stopped: true, pid, supervised };
}
