// `axiosozo-agent install-app`: puts a browser build where the agent browser
// and its service can always reach it.
//
// A development build is a tree of links into the build folder, usually on an
// external volume, and a macOS background service may not read other volumes.
// This makes a self-contained copy (links followed, test programs left out) on
// the startup disk, swaps it in when the browser is not using the old one, and
// remembers it in <home>/config.json.
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, readdirSync, renameSync, rmSync } from "node:fs";
import { homedir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import { agentHome, clearHold, paths, readConfig, readEndpoint, readHold, setHold, supervisorPid, writeConfig } from "./home.mjs";
import { resolveBinary, start, stop } from "./launcher.mjs";

export function defaultAppPlace(env = process.env) {
  if (process.platform === "darwin") return join(homedir(), "Applications", "AxioSozo Agent.app");
  if (process.platform === "win32") return join(env.LOCALAPPDATA ?? join(homedir(), "AppData", "Local"), "AxioSozo");
  return join(homedir(), ".local", "share", "axiosozo");
}

// What a development build carries for its own tests; never needed to browse.
const TEST_ONLY = /^(Test[A-Z].*|gtest|xpcshell|http3server|.*Server|GenerateOCSPResponse|ShowSSEConfig|ChannelPrefs|.*Artifact[A-Za-z]*\.json|ssltunnel|certutil|pk12util|BadCertAndPinningServer|minidump-analyzer-test|fileid|crashinject.*|jsapi-tests|.*\.test)$/;

function dropTestOnly(root) {
  let dropped = 0;
  for (const dir of [join(root, "Contents", "MacOS"), join(root, "Contents", "Resources"), root]) {
    let entries = [];
    try { entries = readdirSync(dir); } catch { continue; }
    for (const name of entries) {
      if (!TEST_ONLY.test(name)) continue;
      rmSync(join(dir, name), { recursive: true, force: true });
      dropped++;
    }
  }
  return dropped;
}

const run = (command, args, ok = status => status === 0) => {
  const result = spawnSync(command, args, { encoding: "utf8", maxBuffer: 16 * 1024 * 1024 });
  if (!ok(result.status)) throw new Error(`${command} failed: ${(result.stderr || result.stdout || result.error?.message || "").trim().slice(0, 600)}`);
  return result;
};

/** Copies `from` (an .app or an install folder) to `to`, replacing what was there. */
export async function installApp({ from, to = defaultAppPlace(), home = agentHome(), log = () => {} } = {}) {
  if (!from) throw new Error("install-app needs the build to copy: install-app <path to AxioSozo.app or its folder>");
  from = resolve(from); to = resolve(to);
  if (!resolveBinary(from)) throw new Error(`no browser found at ${from}`);
  if (from === to) throw new Error("the build is already there");
  if (process.platform === "darwin" && to.endsWith(".app") !== from.endsWith(".app")) throw new Error("copy an .app to a place that ends in .app");
  // Kept beside the target (same volume, so the swap is a rename) under the same name.
  const work = join(dirname(to), `.axiosozo-install-${basename(to)}`), fresh = join(work, "new", basename(to)), old = join(work, "old", basename(to));
  rmSync(work, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
  mkdirSync(dirname(fresh), { recursive: true });
  mkdirSync(dirname(old), { recursive: true });
  log(`Copying ${from} (links followed) …`);
  if (process.platform === "win32") run("robocopy", [from, fresh, "/E", "/NFL", "/NDL", "/NJH", "/NJS"], status => status !== null && status < 8); // robocopy: below 8 is success
  else run("cp", ["-RL", from, fresh]);
  const dropped = dropTestOnly(fresh);
  // The copy must not lead back to the build folder.
  const outside = process.platform === "win32" ? "" : run("find", [fresh, "-type", "l"]).stdout.trim();
  if (outside) throw new Error(`the copy still has links: ${outside.split("\n").slice(0, 3).join(", ")}`);
  if (!resolveBinary(fresh)) { rmSync(work, { recursive: true, force: true }); throw new Error("the copy has no browser in it"); }

  // The browser loads files from its folder while it runs: swap only while nothing runs from it.
  // A running agent browser is stopped for the swap and started again from the new copy; agent tabs are reopened.
  const running = !!readEndpoint(home);
  const supervised = !!supervisorPid(home);
  const holding = supervised && !readHold(home);
  if (holding) setHold(home, { reason: "updating" });
  try {
    if (running) { log("Stopping the agent browser to swap the build; agent tabs are reopened afterwards."); await stop({ home, force: true, hold: false }); }
    if (existsSync(to)) renameSync(to, old);
    renameSync(fresh, to);
    // The profile keeps compiled chrome modules across starts, keyed by build id: a build whose modules changed
    // without a new build id would otherwise run the old ones. It is a cache; the next start rebuilds it.
    rmSync(join(paths(home).profile, "startupCache"), { recursive: true, force: true });
    writeConfig(home, { ...readConfig(home), app: to });
  } finally { if (holding) clearHold(home); }
  // The old copy goes last, and its leftovers never fail the install: macOS may still touch files in it for a moment.
  try { rmSync(work, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 }); }
  catch (error) { log(`Could not remove all of ${work} (${error.code}); it can be deleted by hand.`); }
  if (running && !supervised) await start({ home });
  const size = process.platform === "win32" ? null : run("du", ["-sh", to]).stdout.split(/\s/)[0];
  return { to, dropped, size, restarted: running, binary: resolveBinary(to) };
}
