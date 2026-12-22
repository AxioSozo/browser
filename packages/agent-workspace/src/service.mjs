// Keeps the agent browser running: `axiosozo-agent run` is a small supervisor,
// and `service install` registers it with the system so that it starts at
// sign-in (launchd on macOS, a systemd user unit on Linux).
//
// The supervisor starts the browser without a window and starts it again when
// it goes away, except while a hold is in force (hold.json: a sign-in window is
// open, or the person stopped the browser). Every few hours it runs the sign-in
// check and tells the person when a sign-in ended.
import { spawnSync } from "node:child_process";
import { cpSync, existsSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { homedir, userInfo } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { WorkspaceClient } from "./client.mjs";
import { agentHome, paths, processAlive, readConfig, readEndpoint, readHold, readJson, supervisorPid, writeJson } from "./home.mjs";
import { probe, spawnBrowser } from "./launcher.mjs";
import { checkSites, notifyPerson } from "./sites.mjs";

const BIN = fileURLToPath(new URL("../bin/axiosozo-agent.mjs", import.meta.url));
export const DEFAULT_LABEL = "com.axiosozo.agent-browser";
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));

/** Runs until it is told to stop (SIGTERM, SIGINT). `once` and `signal` are for tests. */
export async function supervise({ home = agentHome(), app, env = process.env, log = line => console.log(`${new Date().toISOString()} ${line}`),
  signal, pollMs = 1000, authCheckHours = readConfig(home).authCheckHours ?? 4, transport } = {}) {
  const p = paths(home);
  const other = supervisorPid(home);
  if (other) throw Object.assign(new Error(`a supervisor already keeps this agent browser running (pid ${other})`), { code: "BUSY" });
  mkdirSync(home, { recursive: true, mode: 0o700 });
  writeJson(p.supervisor, { pid: process.pid, startedAt: new Date().toISOString() });
  let stopping = false, child = null, quick = 0, lastCheck = Date.now(), checking = false;
  const quitBrowser = async () => {
    const endpoint = readEndpoint(home);
    if (!endpoint) return;
    try {
      const client = await WorkspaceClient.connect({ endpoint, hello: { role: "admin", client: { name: "supervisor" } }, timeoutMs: 3000 });
      try { await client.call("quit"); } catch {} finally { client.close(); }
    } catch {}
    for (let waited = 0; waited < 15000 && processAlive(endpoint.pid); waited += 100) await sleep(100);
    if (processAlive(endpoint.pid)) { try { process.kill(endpoint.pid, "SIGKILL"); } catch {} }
  };
  // Waits that end at once when the keeper is told to stop.
  let wake = null;
  const pause = ms => new Promise(resolve => {
    const timer = setTimeout(() => { wake = null; resolve(); }, ms);
    wake = () => { clearTimeout(timer); wake = null; resolve(); };
  });
  const stop = () => { stopping = true; wake?.(); };
  process.on("SIGTERM", stop);
  process.on("SIGINT", stop);
  signal?.addEventListener("abort", stop);
  log(`keeping the agent browser running (home ${home})`);
  try {
    while (!stopping) {
      const hold = readHold(home);
      const endpoint = readEndpoint(home);
      const up = endpoint && processAlive(endpoint.pid);
      if (!hold && !up && !existsSync(join(home, "starting.json"))) {
        const startedAt = Date.now();
        let exit;
        try {
          ({ child } = spawnBrowser({ home, app, mode: "headless", env, transport, detached: false }));
          log(`started the browser (pid ${child.pid})`);
          exit = await new Promise(resolve => {
            child.once("exit", (code, why) => resolve(why ?? code));
            child.once("error", error => resolve(error.message));
            const watch = setInterval(() => { if (stopping) { clearInterval(watch); quitBrowser(); } }, 200);
            child.once("exit", () => clearInterval(watch));
          });
        } catch (error) { exit = error.message; }
        child = null;
        if (stopping) break;
        log(`the browser ended (${exit})`);
        // A browser that keeps dying at once is started less and less often, up to once a minute.
        // Being stopped on purpose (a sign-in window, the person) is not dying.
        quick = Date.now() - startedAt < 15000 && !readHold(home) ? quick + 1 : 0;
        if (quick) await pause(Math.min(60000, 2000 * 2 ** (quick - 1)));
        continue;
      }
      if (up && !hold && authCheckHours > 0 && !checking && Date.now() - lastCheck > authCheckHours * 3600 * 1000) {
        checking = true;
        lastCheck = Date.now();
        checkSites({ home }).then(({ results, ended }) => {
          log(`sign-in check: ${Object.entries(results).map(([name, state]) => `${name} ${state}`).join(", ")}`);
          if (ended.length) notifyPerson("Agent browser", `Signed out: ${ended.join(", ")}. Sign in again: axiosozo-agent login ${ended.join(" ")}`);
        }).catch(error => log(`sign-in check failed: ${error.message}`)).finally(() => { checking = false; });
      }
      await pause(pollMs);
    }
  } finally {
    process.removeListener("SIGTERM", stop);
    process.removeListener("SIGINT", stop);
    // The browser was started here; it goes when its keeper goes. One that a sign-in command started stays.
    if (!readHold(home)) await quitBrowser();
    if (readJson(p.supervisor)?.pid === process.pid) rmSync(p.supervisor, { force: true });
    log("stopped");
  }
}

const xml = value => String(value).replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");

/** Where the keeper's own output goes. On macOS launchd opens the file, and launchd may not write to an external volume; systemd keeps a journal. */
export function serviceLog({ label = DEFAULT_LABEL, home = agentHome() } = {}) {
  if (process.platform === "darwin") return join(homedir(), "Library", "Logs", "AxioSozo", `${label}.log`);
  if (process.platform === "linux") return `journalctl --user -u ${label === DEFAULT_LABEL ? "axiosozo-agent-browser" : label}`;
  return paths(home).serviceLog;
}

export function launchdPlist({ label = DEFAULT_LABEL, home = agentHome(), node = process.execPath, bin = BIN, env = process.env, log = serviceLog({ label, home }) }) {
  const args = [node, bin, "run", "--home", home];
  return `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>${xml(label)}</string>
  <key>ProgramArguments</key><array>
${args.map(arg => `    <string>${xml(arg)}</string>`).join("\n")}
  </array>
  <key>EnvironmentVariables</key><dict>
    <key>PATH</key><string>${xml(`${dirname(node)}:/usr/bin:/bin:/usr/sbin:/sbin`)}</string>
    <key>HOME</key><string>${xml(env.HOME ?? homedir())}</string>
  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>15</integer>
  <key>ExitTimeOut</key><integer>30</integer>
  <key>StandardOutPath</key><string>${xml(log)}</string>
  <key>StandardErrorPath</key><string>${xml(log)}</string>
</dict></plist>
`;
}

export function systemdUnit({ home = agentHome(), node = process.execPath, bin = BIN }) {
  const quote = value => `"${String(value).replace(/(["\\$%])/g, "\\$1")}"`;
  return `[Unit]
Description=AxioSozo agent browser

[Service]
ExecStart=${[node, bin, "run", "--home", home].map(quote).join(" ")}
Restart=always
RestartSec=5
TimeoutStopSec=30

[Install]
WantedBy=default.target
`;
}

function servicePlace(label) {
  if (process.platform === "darwin") return { kind: "launchd", file: join(homedir(), "Library", "LaunchAgents", `${label}.plist`), target: `gui/${userInfo().uid}` };
  if (process.platform === "linux") {
    const unit = `${label === DEFAULT_LABEL ? "axiosozo-agent-browser" : label}.service`;
    return { kind: "systemd", unit, file: join(process.env.XDG_CONFIG_HOME || join(homedir(), ".config"), "systemd", "user", unit) };
  }
  throw Object.assign(new Error("a service is offered on macOS and Linux. On Windows, run `axiosozo-agent run` from Task Scheduler at sign-in."), { code: "UNSUPPORTED" });
}

/**
 * The service runs its own copy of this tool, in the user's home folder: it keeps working when the
 * checkout it was installed from moves or changes, and on macOS a background service may not read
 * external volumes at all.
 */
export function toolCopy(label = DEFAULT_LABEL) { return join(homedir(), ".axiosozo", "tool", label); }

function copyTool(label) {
  const to = toolCopy(label);
  const from = dirname(dirname(BIN));
  rmSync(to, { recursive: true, force: true });
  mkdirSync(to, { recursive: true, mode: 0o700 });
  for (const part of ["bin", "src", "package.json"]) cpSync(join(from, part), join(to, part), { recursive: true });
  return join(to, "bin", "axiosozo-agent.mjs");
}

/** Paths a macOS background service cannot read unless the person allowed it: those on other volumes. */
export function unreachableForService({ home = agentHome(), binary } = {}) {
  if (process.platform !== "darwin") return [];
  return [home, binary].filter(path => typeof path === "string" && path.startsWith("/Volumes/"));
}

// launchd unloads a job in the background; loading it again before it is gone fails.
function bootout(place, label) {
  run("launchctl", ["bootout", `${place.target}/${label}`]);
  for (let waited = 0; waited < 40000 && run("launchctl", ["print", `${place.target}/${label}`]).status === 0; waited += 250) {
    spawnSync(process.execPath, ["-e", "setTimeout(() => {}, 250)"]);
  }
}

const run = (command, args) => spawnSync(command, args, { encoding: "utf8", timeout: 30000 });

export function installService({ home = agentHome(), label = DEFAULT_LABEL } = {}) {
  const place = servicePlace(label);
  mkdirSync(dirname(place.file), { recursive: true });
  if (place.kind === "launchd") {
    bootout(place, label);
    mkdirSync(dirname(serviceLog({ label, home })), { recursive: true });
    writeFileSync(place.file, launchdPlist({ label, home, bin: copyTool(label) }), { mode: 0o644 });
    const result = run("launchctl", ["bootstrap", place.target, place.file]);
    if (result.status !== 0) throw new Error(`launchctl could not load ${place.file}: ${(result.stderr || result.stdout || "").trim()}`);
  } else {
    writeFileSync(place.file, systemdUnit({ home, bin: copyTool(label) }), { mode: 0o644 });
    run("systemctl", ["--user", "daemon-reload"]);
    const result = run("systemctl", ["--user", "enable", "--now", place.unit]);
    if (result.status !== 0) throw new Error(`systemctl could not start ${place.unit}: ${(result.stderr || result.stdout || "").trim()}`);
  }
  // The system starts it in the background; say so only when it really runs.
  let pid = null;
  for (let waited = 0; waited < 15000 && !(pid = supervisorPid(home)); waited += 250) spawnSync(process.execPath, ["-e", "setTimeout(() => {}, 250)"]);
  if (!pid) throw new Error(`the service was installed (${place.file}) but did not start; see ${serviceLog({ label, home })}${place.kind === "launchd" ? ` and: launchctl print ${place.target}/${label}` : ""}`);
  return { ...place, log: serviceLog({ label, home }), pid };
}

export function removeService({ label = DEFAULT_LABEL } = {}) {
  const place = servicePlace(label);
  const installed = existsSync(place.file);
  if (place.kind === "launchd") bootout(place, label);
  else { run("systemctl", ["--user", "disable", "--now", place.unit]); }
  rmSync(place.file, { force: true });
  rmSync(toolCopy(label), { recursive: true, force: true });
  if (place.kind === "systemd") run("systemctl", ["--user", "daemon-reload"]);
  return { ...place, installed };
}

export async function serviceStatus({ home = agentHome(), label = DEFAULT_LABEL } = {}) {
  const place = servicePlace(label);
  const browser = await probe(home);
  return { installed: existsSync(place.file), file: place.file, log: serviceLog({ label, home }), supervisor: supervisorPid(home), hold: readHold(home), browser: browser.state, pid: browser.endpoint?.pid ?? null };
}
