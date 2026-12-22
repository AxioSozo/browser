// axiosozo-agent: the person's handle on the agent browser.
import { fileURLToPath } from "node:url";
import { WorkspaceClient } from "./client.mjs";
import { agentHome, paths, proxyPrefs, readConfig, readJson, writeConfig } from "./home.mjs";
import { findBrowser, probe, resolveBinary, restart, start, stop, withWindow } from "./launcher.mjs";
import { checkSites, loadSites, notifyPerson } from "./sites.mjs";
import { parseMcpOptions, serveMcp, VERSION } from "./mcp.mjs";

const HELP = `axiosozo-agent ${VERSION} — the AxioSozo agent browser

  start [--window] [--app <path>]                start the agent browser: without a window (default), or with one
  restart [--window]                             start it again in the other mode (agent tabs are reopened and reloaded)
  stop [--force]                                 quit it
  run                                            keep it running in the foreground: start it, and again when it goes away
  service install|remove|status                  keep it running from sign-in on (macOS launchd, Linux systemd)
  status [--json]                                sessions, tabs, identities, sign-ins waiting for you
  show                                           bring its window to the front (window mode)
  login [site|url ...] [--identity <name>]       sign in yourself; agents then use that sign-in. Sites: google, x, linkedin, github,
                                                 chatgpt and those in <home>/sites.json; none = the sites found signed out.
                                                 Opens a window for it and goes back to no window when you are done; agents keep their tabs.
  auth status | auth check [site ...] [--notify] which sites are signed in: the last result | check now (also keeps the sign-ins in use)
  open <url> [--identity <name>]                 open a URL in a tab of your own
  identities                                     list identities (cookie jars)
  identities add <name>                          create one
  identities rm <name>                           remove one and all its data
  identities clear <name> [--site <host>]        sign it out (everywhere or on one site)
  identities set <name> [--cookies on|off] [--agents on|off] [--rename <new>]
                                                 --cookies: agents may read and write this identity's cookie values
                                                 --agents:  agents may open pages in this identity
  cookies <identity> [--domain <host>]           cookie names per site (never values)
  watch <pageId> | take <pageId> | give <pageId> look at an agent's tab | take it over | give it back (window mode)
  shot <pageId> [file.png]                       save a picture of an agent's tab (any mode)
  disconnect <session>                           end an agent session and close its tabs
  metrics                                        call counts and latencies per tool
  mcp [options]                                  run the MCP server on stdio (what agents launch)
  mcp-config [--name <server>]                   print the MCP configuration for agents (server name: axiosozo-browser)
  setup [--app <path>] [--proxy <http://host:port>|off] [--proxy-bypass <list>]
                                                 remember where AxioSozo is installed, and the proxy its pages go through
  install-app <AxioSozo.app|folder> [--to <path>] copy a build to this machine's own disk (links followed, test programs left out)
                                                 and use it; default ~/Applications/AxioSozo Agent.app (macOS)
  overlay install|remove --app <path>            load the agent workspace into a stock Zen/Gecko 160 browser (testing, Windows)

  Global: --home <dir> (default ~/.axiosozo/agent, or AXIOSOZO_AGENT_HOME)`;

function parse(argv) {
  const positional = [], flags = {};
  for (let index = 0; index < argv.length; index++) {
    const arg = argv[index];
    if (!arg.startsWith("--")) { positional.push(arg); continue; }
    const [name, inline] = arg.slice(2).split(/=(.*)/s, 2);
    if (["window", "headless", "force", "json", "no-wait", "keep-window", "help", "notify"].includes(name)) flags[name] = true;
    else flags[name] = inline ?? argv[++index];
  }
  return { positional, flags };
}

const onOff = value => { if (value === "on" || value === "true") return true; if (value === "off" || value === "false") return false; throw new Error("expected on or off"); };
const ago = time => { const s = Math.max(0, Math.round((Date.now() - time) / 1000)); return s < 90 ? `${s}s ago` : s < 5400 ? `${Math.round(s / 60)}m ago` : `${Math.round(s / 3600)}h ago`; };

async function admin(home) {
  return WorkspaceClient.connect({ home, hello: { role: "admin", client: { name: "cli", version: VERSION } } });
}

async function withAdmin(home, run) {
  const client = await admin(home);
  try { return await run((method, params) => client.call(method, params)); } finally { client.close(); }
}

function identityLine(item) {
  const sites = item.sites?.length ? item.sites.slice(0, 8).map(site => `${site.site} (${site.cookies})`).join(", ") + (item.sites.length > 8 ? `, +${item.sites.length - 8}` : "") : "no cookies";
  const kind = item.kind === "scratch" ? `throwaway of ${item.owner}` : item.createdBy === "agent" ? "made by an agent" : "yours";
  return `  ${item.name} — ${kind} — agents may use: ${item.agents ? "yes" : "no"} — cookie values for agents: ${item.cookieAccess ? "yes" : "no"} — ${sites}`;
}

function printStatus(result, out) {
  if (result.state !== "running") {
    out(result.state === "stopped" ? "Agent browser: not running. Start it with: axiosozo-agent start"
      : `Agent browser: ${result.state} (pid ${result.endpoint?.pid}). Use: axiosozo-agent stop --force`);
    return;
  }
  const { status, endpoint } = result;
  out(`Agent browser: running (pid ${endpoint.pid}, ${status.headless ? "headless" : "with a window"}), ${endpoint.app.name} ${endpoint.app.version} / Gecko ${endpoint.app.gecko}`);
  out(`Endpoint: ${endpoint.transport === "unix" ? endpoint.path : `${endpoint.host}:${endpoint.port} (token in ${paths(endpoint.home).endpoint})`}`);
  out(`Agent sessions (${status.sessions.length}):`);
  for (const session of status.sessions) {
    const last = session.lastCall ? ` — last: ${session.lastCall.method} ${session.lastCall.code} ${ago(session.lastCall.at)}` : "";
    out(`  ${session.id} ${session.agent}${session.title ? ` — ${JSON.stringify(session.title)}` : ""} — ${session.connected ? "connected" : "parked"} — ${session.pages.length} page(s), ${session.calls} call(s)${last}`);
    for (const page of session.pages) out(`     ${page.pageId}: ${page.title || "(no title)"} — ${page.url} (${page.identity.name})${page.owner === "human" ? " [you took over]" : ""}${page.dialog ? " [dialog open]" : ""}`);
  }
  if (!status.sessions.length) out("  (none)");
  out("Identities:");
  for (const item of status.identities) out(identityLine(item));
  const waiting = status.logins.filter(login => login.state === "waiting");
  if (waiting.length) {
    out("Waiting for you:");
    for (const login of waiting) out(`  sign in to ${login.site} as ${login.identity.name}${login.reason ? ` — ${login.reason}` : ""}  (axiosozo-agent show)`);
  }
}

export async function main(argv = process.argv.slice(2), { out = line => console.log(line), env = process.env } = {}) {
  const [command, ...rest] = argv;
  if (command === "mcp") {
    const options = parseMcpOptions(rest, env);
    await serveMcp({ options }).finished;
    return 0;
  }
  const { positional, flags } = parse(rest);
  const home = flags.home ? agentHome({ AXIOSOZO_AGENT_HOME: flags.home }) : agentHome(env);
  const json = value => out(JSON.stringify(value, null, 2));
  if (!command || command === "help" || command === "--help" || flags.help) { out(HELP); return 0; }

  switch (command) {
    case "setup": {
      const config = { ...readConfig(home) };
      if (flags.app === undefined && flags.proxy === undefined && flags["proxy-bypass"] === undefined) throw new Error("setup needs --app <path to AxioSozo> and/or --proxy <http://host:port>|off");
      if (flags.app !== undefined) {
        if (!resolveBinary(flags.app)) throw new Error(`no browser found at ${flags.app}`);
        config.app = flags.app;
      }
      if (flags.proxy !== undefined) {
        if (flags.proxy === "off" || flags.proxy === "none" || flags.proxy === "") delete config.proxy;
        else { proxyPrefs(flags.proxy); config.proxy = flags.proxy; }
      }
      if (flags["proxy-bypass"] !== undefined) { if (flags["proxy-bypass"]) config.proxyBypass = flags["proxy-bypass"]; else delete config.proxyBypass; }
      writeConfig(home, config);
      out(`Saved in ${paths(home).config}.`);
      out(`  browser: ${config.app ? resolveBinary(config.app) : "(found on start)"}`);
      out(`  proxy:   ${config.proxy ? `${config.proxy}${config.proxyBypass ? ` (not for: ${config.proxyBypass})` : " (not for this machine, the local network and the tailnet)"}` : "none (the system's settings)"}`);
      if ((await probe(home)).state === "running" && flags.proxy !== undefined) out("The running browser takes the proxy on its next start: axiosozo-agent restart");
      return 0;
    }
    case "run": {
      const { supervise } = await import("./service.mjs");
      await supervise({ home, app: flags.app, transport: flags.transport });
      return 0;
    }
    case "service": {
      const { installService, removeService, serviceStatus, unreachableForService, DEFAULT_LABEL } = await import("./service.mjs");
      const label = flags.label ?? DEFAULT_LABEL;
      if (positional[0] === "install") {
        const { binary } = findBrowser({ home, env });
        const outside = unreachableForService({ home, binary });
        if (outside.length) out(`Note: macOS does not let a background service read other volumes unless you allowed it. Not on the startup disk: ${outside.join(", ")}`);
        const place = installService({ home, label });
        out(`Installed ${place.file}. The agent browser now runs from sign-in on, without a window; log: ${place.log}`);
        await start({ home, timeoutMs: 60000 });
        out("It is running.");
      } else if (positional[0] === "remove") {
        const place = removeService({ label });
        out(place.installed ? `Removed ${place.file}; the agent browser is stopped.` : "No service was installed.");
      } else if (!positional[0] || positional[0] === "status") {
        const status = await serviceStatus({ home, label });
        if (flags.json) json(status);
        else {
          out(`Service: ${status.installed ? `installed (${status.file})` : "not installed"}`);
          out(`Keeper:  ${status.supervisor ? `running (pid ${status.supervisor})` : "not running"}${status.hold ? `; on hold: ${status.hold.reason === "stopped" ? "you stopped the browser (axiosozo-agent start)" : "a sign-in window is open"}` : ""}`);
          out(`Browser: ${status.browser}${status.pid ? ` (pid ${status.pid})` : ""}`);
        }
      } else throw new Error("service install | service remove | service status");
      return 0;
    }
    case "auth": {
      const sites = loadSites(home);
      const state = readJson(paths(home).authState) ?? {};
      const key = name => !flags.identity || flags.identity === "default" ? name : `${name}@${flags.identity}`;
      if (!positional[0] || positional[0] === "status") {
        if (flags.json) { json(state); return 0; }
        for (const name of Object.keys(sites)) {
          const entry = state[key(name)];
          out(`${name.padEnd(10)} ${entry ? `${entry.state.padEnd(4)} since ${entry.since}, checked ${entry.checked}` : "never checked"}`);
        }
        return 0;
      }
      if (positional[0] !== "check") throw new Error("auth status | auth check [site ...]");
      await start({ home, app: flags.app });
      const { results, ended } = await checkSites({ home, names: positional.slice(1), identity: flags.identity ?? "default", sites });
      if (flags.json) json(results); else for (const [name, result] of Object.entries(results)) out(`${name.padEnd(10)} ${result}`);
      if (ended.length && flags.notify) notifyPerson("Agent browser", `Signed out: ${ended.join(", ")}. Sign in again: axiosozo-agent login ${ended.join(" ")}`);
      return 0;
    }
    case "start": {
      const mode = flags.window ? "window" : flags.headless ? "headless" : undefined;
      const result = await start({ home, app: flags.app, mode, transport: flags.transport });
      if (flags.app && result.started) writeConfig(home, { ...readConfig(home), app: flags.app });
      if (flags.json) json({ started: result.started, mode: result.mode, pid: result.endpoint.pid, transport: result.endpoint.transport });
      else out(result.started ? `Started the agent browser (pid ${result.endpoint.pid}, ${result.mode}).` : `The agent browser is already running (pid ${result.endpoint.pid}).`);
      return 0;
    }
    case "restart": {
      const { supervisorPid } = await import("./home.mjs");
      if (flags.window && supervisorPid(home)) throw new Error("the service keeps the agent browser running without a window. To sign in: axiosozo-agent login <site>; for a lasting window: axiosozo-agent service remove, then start --window");
      const result = await restart({ home, app: flags.app, mode: flags.window ? "window" : "headless" });
      out(`Restarted the agent browser (pid ${result.endpoint.pid}, ${result.mode}).`);
      return 0;
    }
    case "stop": {
      const result = await stop({ home, force: !!flags.force });
      out(result.stopped ? `Stopped the agent browser (pid ${result.pid}).` : `Nothing to stop: ${result.reason}.`);
      if (result.supervised) out("It stays stopped until an agent needs it or you run: axiosozo-agent start  (to switch it off for good: axiosozo-agent service remove)");
      return 0;
    }
    case "status": {
      const result = await probe(home);
      if (flags.json) { if (result.endpoint) delete result.endpoint.token; json(result); }
      else printStatus(result, out);
      return result.state === "running" ? 0 : 3;
    }
    case "show": await withAdmin(home, call => call("window.show")); out("The agent browser's window is in front."); return 0;
    case "shot": {
      const { writeFileSync } = await import("node:fs");
      const shot = await withAdmin(home, call => call("pages.screenshot", { pageId: Number(positional[0]) }));
      const file = positional[1] ?? `page-${positional[0]}.png`;
      writeFileSync(file, Buffer.from(shot.data, "base64"));
      out(`Saved ${shot.width}×${shot.height} to ${file}.`);
      return 0;
    }
    case "login": {
      const sites = loadSites(home);
      let targets = positional;
      if (!targets.length) {
        const state = readJson(paths(home).authState) ?? {};
        targets = Object.keys(sites).filter(name => state[name]?.state === "out");
        if (!targets.length) throw new Error(`login needs a site: one of ${Object.keys(sites).join(", ")}, or a URL (no site is known to be signed out)`);
      }
      const identity = flags.identity ?? "default";
      const wanted = targets.map(target => {
        const known = sites[target];
        const url = known ? known.login : /^https?:\/\//.test(target) ? target : `https://${target}/`;
        return { name: known ? target : null, url, site: known?.domain ?? url };
      });
      // Signing in needs a window. A browser that runs without one is restarted with one and put back afterwards;
      // agents' sessions and tabs are reopened each time.
      let code = 0;
      try {
        await withWindow({ home, app: flags.app, keepWindow: !!flags["keep-window"] || !!flags["no-wait"],
          onRestart: busy => out(`Restarting the agent browser with a window${busy ? `; ${busy} agent tab(s) are reopened and reloaded` : ""}.`) }, () => withAdmin(home, async call => {
          const requests = [];
          for (const item of wanted) {
            const request = await call("login.open", { url: item.url, site: item.site, identity });
            if (request.state === "unavailable") throw new Error(request.message);
            requests.push(request);
            out(`Sign in to ${request.site} as ${request.identity.name} in the agent browser's window, then press Done in the bar above the page.`);
          }
          await call("window.show").catch(() => {});
          if (flags["no-wait"]) return;
          const deadline = Date.now() + 30 * 60 * 1000;
          const open = new Map(requests.map(request => [request.request_id, request]));
          while (open.size && Date.now() < deadline) {
            const { requests: all } = await call("login.list");
            for (const [id, request] of open) {
              const mine = all.find(item => item.request_id === id);
              if (mine?.state === "waiting") continue;
              open.delete(id);
              if (mine?.state === "signed_in") out(`${request.site}: done.`);
              else { out(`${request.site}: the sign-in ended (${mine?.state ?? "gone"}).`); code = 1; }
            }
            if (open.size) await new Promise(resolve => setTimeout(resolve, 700));
          }
          if (open.size) { out("Still waiting after 30 minutes; the window closes now."); code = 1; }
        }));
      } catch (error) { if (error.code !== "NO_DISPLAY") throw error; throw new Error("signing in needs a display; this machine has none"); }
      // Record what the sites say now, so `auth status` and the reminders are right. This runs once the browser is
      // back the way agents use it (no window), so it sees what they will see; with --keep-window, in that window.
      const names = wanted.map(item => item.name).filter(Boolean);
      if (names.length && !flags["no-wait"]) {
        try {
          await start({ home, app: flags.app, timeoutMs: 60000 });
          const { results } = await checkSites({ home, names, identity, sites });
          for (const [name, result] of Object.entries(results)) out(`${name.padEnd(10)} ${result === "in" ? "signed in" : result === "out" ? "not signed in" : "could not tell"}`);
        } catch (error) { out(`Could not check the sign-ins (${error.message}); run: axiosozo-agent auth check`); }
      }
      if (!flags["keep-window"] && !flags["no-wait"]) out("Agents can use the sign-in now.");
      return code;
    }
    case "open": {
      if (!positional[0]) throw new Error("open needs a URL");
      const url = /^https?:\/\//.test(positional[0]) ? positional[0] : `https://${positional[0]}`;
      const result = await withAdmin(home, call => call("open", { url, identity: flags.identity ?? "default" }));
      out(`Opened ${result.opened} as ${result.identity}.`);
      return 0;
    }
    case "identities": {
      const [action, name] = positional;
      return withAdmin(home, async call => {
        if (!action || action === "list") {
          const { identities } = await call("identities.list");
          if (flags.json) json(identities); else identities.forEach(item => out(identityLine(item)));
        } else if (action === "add") { const made = await call("identities.create", { name, cookieAccess: flags.cookies ? onOff(flags.cookies) : undefined }); out(`Created identity ${made.name}.`); }
        else if (action === "rm" || action === "remove") { const gone = await call("identities.remove", { identity: name }); out(`Removed identity ${gone.removed} and its data.`); }
        else if (action === "clear") { const result = await call("identities.clear", { identity: name, site: flags.site }); out(`Cleared ${result.site ? result.site + " in " : ""}${result.cleared}.`); }
        else if (action === "set") {
          const change = { identity: name };
          if (flags.cookies !== undefined) change.cookieAccess = onOff(flags.cookies);
          if (flags.agents !== undefined) change.agents = onOff(flags.agents);
          if (flags.rename !== undefined) change.name = flags.rename;
          out(identityLine(await call("identities.update", change)).trim());
        } else throw new Error(`unknown: identities ${action}`);
        return 0;
      });
    }
    case "cookies": {
      const result = await withAdmin(home, call => call("cookies.list", { identity: positional[0] ?? "default", domain: flags.domain }));
      if (flags.json) { json(result); return 0; }
      out(`Cookies in ${result.identity} (${result.cookies.length}); values are never shown here.`);
      const known = Object.entries(loadSites(home)).filter(([, site]) => site.domain && site.cookie
        && result.cookies.some(cookie => cookie.domain.replace(/^\./, "").endsWith(site.domain) && cookie.name.startsWith(site.cookie)));
      if (known.length) out(`Looks signed in on: ${known.map(([name]) => name).join(", ")}`);
      for (const cookie of result.cookies) out(`  ${cookie.domain}${cookie.path} ${cookie.name}${cookie.session ? " (session)" : cookie.expires ? ` (until ${cookie.expires})` : ""}`);
      return 0;
    }
    case "watch": await withAdmin(home, call => call("pages.watch", { pageId: Number(positional[0]) })); out(`Showing page ${positional[0]}. Clicking or typing in it takes it over.`); return 0;
    case "take": { const result = await withAdmin(home, call => call("pages.takeOver", { pageId: Number(positional[0]) })); out(result.taken ? "You have the tab; the agent is paused on it." : "Not an agent's tab."); return 0; }
    case "give": { const result = await withAdmin(home, call => call("pages.giveBack", { pageId: Number(positional[0]) })); out(result.given ? "The agent has the tab back." : "Nothing to give back."); return 0; }
    case "disconnect": await withAdmin(home, call => call("sessions.disconnect", { session: positional[0] })); out(`Ended ${positional[0]} and closed its tabs.`); return 0;
    case "metrics": {
      const { status } = await probe(home);
      if (!status) throw new Error("the agent browser is not running");
      if (flags.json) { json(status.metrics); return 0; }
      out("method                     calls  errors   p50    p95    max (ms)");
      for (const row of status.metrics) out(`${row.method.padEnd(26)} ${String(row.calls).padStart(5)} ${String(row.errors).padStart(7)} ${String(row.p50).padStart(5)} ${String(row.p95).padStart(6)} ${String(row.max).padStart(6)}`);
      return 0;
    }
    case "install-app": {
      const { installApp } = await import("./install.mjs");
      const result = await installApp({ from: positional[0] ?? flags.from, to: flags.to, home, log: out });
      out(`Installed ${result.to}${result.size ? ` (${result.size}` : ""}${result.dropped ? `, ${result.dropped} test programs left out` : ""}${result.size ? ")" : ""}; the agent browser uses it from now on.`);
      if (result.restarted) out("The agent browser was restarted from it.");
      return 0;
    }
    case "overlay": {
      const { installOverlay, removeOverlay } = await import("./overlay.mjs");
      if (!flags.app) throw new Error("overlay needs --app <path to the browser>");
      if (positional[0] === "install") {
        const result = installOverlay({ app: flags.app, ...(flags.modules ? { modules: flags.modules } : {}) });
        out(`Installed the agent workspace overlay in ${result.root} (${result.modules.length} modules).`);
      } else if (positional[0] === "remove") out(`Removed the overlay from ${removeOverlay({ app: flags.app }).root}.`);
      else throw new Error("overlay install | overlay remove");
      return 0;
    }
    case "mcp-config": {
      // With the service installed, agents run its copy of this tool: it stays put when the checkout changes or moves.
      const { toolCopy, DEFAULT_LABEL } = await import("./service.mjs");
      const { existsSync } = await import("node:fs");
      const copy = `${toolCopy(flags.label ?? DEFAULT_LABEL)}/bin/axiosozo-agent.mjs`;
      const bin = existsSync(copy) ? copy : fileURLToPath(new URL("../bin/axiosozo-agent.mjs", import.meta.url));
      const name = flags.name ?? "axiosozo-browser";
      const args = [bin, "mcp", ...(flags.home ? ["--home", home] : []), ...(flags.identity ? ["--identity", flags.identity] : [])];
      let browser = null;
      try { browser = findBrowser({ home, env }).binary; } catch {}
      json({ mcpServers: { [name]: { command: process.execPath, args } } });
      out("");
      out(`Claude Code:  claude mcp add -s user ${name} -- ${[process.execPath, ...args].map(part => /\s/.test(part) ? JSON.stringify(part) : part).join(" ")}`);
      out(browser ? `Browser:      ${browser}` : "Browser:      not found yet; run: axiosozo-agent setup --app <path>");
      return 0;
    }
    default:
      out(HELP);
      return 2;
  }
}
