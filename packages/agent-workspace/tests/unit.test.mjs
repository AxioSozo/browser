// Tests that need no browser: the tool surface, the MCP server over a fake
// browser endpoint, option parsing, the agent home and the overlay.
import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, readFileSync, writeFileSync, existsSync, statSync, rmSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { PassThrough } from "node:stream";
import { test } from "node:test";
import { WorkspaceClient } from "../src/client.mjs";
import { clearHold, prepareHome, paths, proxyPrefs, readEndpoint, readHold, setHold, supervisorPid, writeConfig, writeJson, PROXY_BYPASS } from "../src/home.mjs";
import { launchdPlist, systemdUnit } from "../src/service.mjs";
import { BUILT_IN_SITES, judge, loadSites, nextState } from "../src/sites.mjs";
import { resolveBinary } from "../src/launcher.mjs";
import { parseMcpOptions, serveMcp, Session } from "../src/mcp.mjs";
import { installOverlay, removeOverlay } from "../src/overlay.mjs";
import { createTools } from "../src/tools.mjs";

const pinned = JSON.parse(readFileSync(new URL("./pinned-tools.json", import.meta.url), "utf8"));
const temp = () => mkdtempSync(join(tmpdir(), "axa-unit-"));

test("tools: every pinned chrome-devtools-mcp tool is offered with its arguments, except the Chromium-only ones", () => {
  const { list } = createTools({ call: async () => ({}) });
  const mine = new Map(list.map(tool => [tool.name, tool]));
  for (const [name, spec] of Object.entries(pinned.tools)) {
    if (pinned.notOffered.includes(name)) { assert.equal(mine.has(name), false, name); continue; }
    const own = mine.get(name);
    assert.ok(own, `missing ${name}`);
    for (const argument of spec.arguments) assert.ok(argument in own.inputSchema.properties, `${name}.${argument}`);
    assert.deepEqual([...own.inputSchema.required].sort(), [...spec.required].sort(), `${name} required`);
  }
  for (const name of ["list_identities", "create_identity", "clear_identity", "list_cookies", "set_cookie", "delete_cookies", "request_human_login", "wait_for_login"]) assert.ok(mine.has(name), name);
  for (const tool of list) assert.ok(tool.description.length > 10 && tool.inputSchema.type === "object", tool.name);
});

test("tools: arguments are mapped to browser calls; errors and files are handled", async () => {
  const calls = [];
  const cwd = temp();
  const replies = {
    "pages.new": { pageId: 4, url: "https://example.test/", title: "Example", identity: { key: "default", name: "Default" }, state: "complete" },
    "page.snapshot": { url: "https://example.test/", title: "Example", snapshot: 'uid=0_1 RootWebArea "Example"' },
    "page.screenshot": { mime: "image/jpeg", width: 10, height: 5, data: Buffer.from("img").toString("base64") },
    "page.emulate": { applied: ["viewport"], unsupported: [] },
    "page.evaluate": { json: "42" },
    "page.click": { target: '<button> "Go"', navigation: "complete", url: "https://example.test/next", dialog: { type: "alert", message: "hi" } },
    "page.upload": { target: "<input>", count: 1 },
  };
  const tools = createTools({ cwd, options: { screenshotFormat: "jpeg", screenshotMaxWidth: 1400, isolated: true },
    call: async (method, params) => {
      calls.push([method, params]);
      if (method === "page.fill") throw Object.assign(new Error("gone"), { code: "STALE_UID" });
      return replies[method];
    } });
  const text = result => result.content.map(item => item.text ?? "").join("\n");

  assert.match(text(await tools.run("new_page", { url: "https://example.test/" })), /Opened page 4 \(identity: Default\)/);
  assert.equal(calls.at(-1)[1].isolatedContext, "session", "--isolated gives pages a throwaway jar");
  await tools.run("new_page", { url: "https://example.test/", identity: "work" });
  assert.equal(calls.at(-1)[1].isolatedContext, undefined, "a named identity wins over --isolated");

  const shot = await tools.run("take_screenshot", { pageId: 4 });
  assert.deepEqual(calls.at(-1), ["page.screenshot", { pageId: 4, uid: undefined, fullPage: undefined, quality: undefined, format: "jpeg", maxWidth: 1400 }]);
  assert.equal(shot.content[1].type, "image");
  await tools.run("take_screenshot", { pageId: 4, filePath: "shots/a.jpg" });
  assert.equal(readFileSync(join(cwd, "shots", "a.jpg"), "utf8"), "img");

  await tools.run("emulate", { pageId: 4, viewport: "390x844x3,mobile,touch", extraHttpHeaders: '{"A":"b"}', colorScheme: "dark" });
  assert.deepEqual(calls.at(-1)[1], { pageId: 4, colorScheme: "dark", viewport: { width: 390, height: 844, deviceScaleFactor: 3, isMobile: true, hasTouch: true }, extraHttpHeaders: { A: "b" } });
  assert.equal((await tools.run("emulate", { pageId: 4, viewport: "wide" })).isError, true);

  await tools.run("evaluate_script", { pageId: 4, function: "1 + 1", format: "script" });
  assert.equal(calls.at(-1)[1].function, '() => (0, eval)("1 + 1")');
  writeFileSync(join(cwd, "s.js"), "() => 42");
  assert.match(text(await tools.run("evaluate_script", { pageId: 4, sourcePath: "s.js", waitForStableDom: false })), /```json\n42\n```/);
  assert.equal(calls.at(-1)[1].settle, false);

  const clicked = text(await tools.run("click", { pageId: 4, uid: "0_2", includeSnapshot: true }));
  assert.match(clicked, /Clicked <button> "Go"\./);
  assert.match(clicked, /navigated to https:\/\/example\.test\/next/);
  assert.match(clicked, /An alert dialog is open: "hi"/);
  assert.match(clicked, /## Page 4: Example/);

  await tools.run("upload_file", { pageId: 4, uid: "0_3", filePaths: ["rel/file.txt"] });
  assert.deepEqual(calls.at(-1)[1].filePaths, [join(cwd, "rel", "file.txt")]);
  await tools.run("navigate_page", { pageId: 4, url: "https://example.test/", handleBeforeUnload: "dismiss" }).catch(() => {});
  assert.equal(calls.at(-1)[1].handleBeforeUnload, "decline");

  const stale = await tools.run("fill", { pageId: 4, uid: "0_9", value: "x" });
  assert.equal(stale.isError, true);
  assert.match(text(stale), /^STALE_UID: gone Take a new snapshot/);
  assert.match(text(await tools.run("click", { pageId: 4 })), /INVALID_PARAMS: uid is required/);
  assert.equal((await tools.run("lighthouse_audit", { pageId: 4 })).isError, true);
  rmSync(cwd, { recursive: true, force: true });
});

test("mcp options: own flags, and chrome-devtools-mcp launch flags are accepted", () => {
  const options = parseMcpOptions(["--browserUrl", "http://127.0.0.1:9222", "--usageStatistics", "false", "--performanceCrux", "false", "--screenshotFormat", "jpeg",
    "--screenshotMaxWidth", "1400", "--identity=work", "--isolated", "--no-start", "--home", "/tmp/x"], {});
  assert.deepEqual({ format: options.screenshotFormat, width: options.screenshotMaxWidth, identity: options.identity, isolated: options.isolated, autoStart: options.autoStart, home: options.home },
    { format: "jpeg", width: 1400, identity: "work", isolated: true, autoStart: false, home: "/tmp/x" });
  assert.throws(() => parseMcpOptions(["--nonsense"], {}), /unknown option/);
  assert.throws(() => parseMcpOptions(["--screenshotFormat", "gif"], {}), /png, jpeg or webp/);
});

// A stand-in for the browser's endpoint: speaks the hello and answers calls.
async function fakeBrowser(home, { transport = process.platform === "win32" ? "tcp" : "unix" } = {}) {
  const seen = { hellos: [], calls: [] };
  const sockets = new Set();
  const server = createServer(socket => {
    sockets.add(socket);
    let buffer = "";
    socket.setEncoding("utf8");
    socket.on("close", () => sockets.delete(socket));
    socket.on("data", chunk => {
      buffer += chunk;
      let end;
      while ((end = buffer.indexOf("\n")) >= 0) {
        const message = JSON.parse(buffer.slice(0, end));
        buffer = buffer.slice(end + 1);
        if (message.type === "hello") {
          seen.hellos.push(message);
          if (transport === "tcp" && message.token !== "secret") { socket.end(JSON.stringify({ v: 1, type: "refused", code: "NOT_AUTHORIZED", message: "token" }) + "\n"); return; }
          socket.write(JSON.stringify({ v: 1, type: "welcome", role: message.role, session: "s_1", resume: "resume-1", browser: {} }) + "\n");
        } else {
          seen.calls.push(message);
          const reply = message.method === "pages.list" ? { result: { pages: [{ pageId: 1, title: "T", url: "https://a.test/", identity: { name: "Default" } }], taken: [] } }
            : message.method === "boom" ? { error: { code: "NO_PAGE", message: "no page" } } : { result: {} };
          socket.write(JSON.stringify({ v: 1, id: message.id, ...reply }) + "\n");
        }
      }
    });
  });
  const p = paths(home);
  mkdirSync(home, { recursive: true });
  const endpoint = { version: 1, transport, token: "secret", pid: process.pid };
  if (transport === "unix") { endpoint.path = p.socket; await new Promise(resolve => server.listen(p.socket, resolve)); }
  else { await new Promise(resolve => server.listen(0, "127.0.0.1", resolve)); endpoint.host = "127.0.0.1"; endpoint.port = server.address().port; }
  writeFileSync(p.endpoint, JSON.stringify(endpoint));
  return { seen, dropAll: () => { for (const socket of sockets) socket.destroy(); }, close: () => new Promise(resolve => { for (const socket of sockets) socket.destroy(); server.close(resolve); }) };
}

for (const transport of process.platform === "win32" ? ["tcp"] : ["unix", "tcp"]) {
  test(`client and MCP server over a ${transport} endpoint: hello, calls, errors, reconnect with resume`, async () => {
    const home = temp();
    const browser = await fakeBrowser(home, { transport });
    assert.equal(readEndpoint(home).transport, transport);
    const direct = await WorkspaceClient.connect({ home, hello: { role: "admin", client: { name: "cli" } } });
    assert.equal(direct.welcome.role, "admin");
    await assert.rejects(direct.call("boom"), error => error.code === "NO_PAGE");
    direct.close();

    const input = new PassThrough(), output = new PassThrough();
    const options = { ...parseMcpOptions(["--home", home, "--no-start"], {}), cwd: home };
    const server = serveMcp({ input, output, options });
    const lines = [];
    let pending = "";
    output.on("data", chunk => { pending += chunk; let end; while ((end = pending.indexOf("\n")) >= 0) { lines.push(JSON.parse(pending.slice(0, end))); pending = pending.slice(end + 1); } });
    const rpc = async (id, method, params) => {
      input.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
      for (let waited = 0; waited < 3000; waited += 5) { const found = lines.find(line => line.id === id); if (found) return found; await new Promise(resolve => setTimeout(resolve, 5)); }
      throw new Error(`no reply to ${method}`);
    };
    const init = await rpc(1, "initialize", { protocolVersion: "2025-06-18", clientInfo: { name: "claude-code", version: "1" }, capabilities: {} });
    assert.equal(init.result.serverInfo.name, "axiosozo-agent");
    assert.equal(init.result.protocolVersion, "2025-06-18");
    assert.ok(init.result.instructions.includes("request_human_login"));
    assert.equal(browser.seen.hellos.length, 1, "initialize does not connect to the browser");
    assert.ok((await rpc(2, "tools/list")).result.tools.length >= 30);
    const listed = await rpc(3, "tools/call", { name: "list_pages", arguments: {} });
    assert.match(listed.result.content[0].text, /1: T — https:\/\/a\.test\//);
    const hello = browser.seen.hellos.at(-1);
    assert.deepEqual([hello.role, hello.client.agent, hello.cwd, hello.resume], ["agent", "claude-code", home, undefined]);
    // The browser drops the connection: the next call reconnects and asks for the same session.
    browser.dropAll();
    await new Promise(resolve => setTimeout(resolve, 50));
    assert.match((await rpc(4, "tools/call", { name: "list_pages", arguments: {} })).result.content[0].text, /1: T/);
    assert.equal(browser.seen.hellos.at(-1).resume, "resume-1");
    assert.equal((await rpc(5, "nope")).error.code, -32601);
    assert.equal((await rpc(6, "tools/call", { name: "no_such_tool", arguments: {} })).result.isError, true);
    input.end();
    await server.finished;
    await browser.close();
    rmSync(home, { recursive: true, force: true });
  });
}

test("a missing browser gives a clear error instead of hanging", async () => {
  const home = temp();
  const session = new Session({ home, autoStart: false, agent: "t", cwd: home });
  await assert.rejects(session.call("pages.list"), error => error.code === "NOT_RUNNING" && /axiosozo-agent start/.test(error.message));
  rmSync(home, { recursive: true, force: true });
});

test("agent home: the role file, private folders and the profile preferences", () => {
  const home = join(temp(), "agent");
  const p = prepareHome({ home, prefs: { "extra.pref": 3 } });
  assert.deepEqual(JSON.parse(readFileSync(p.role, "utf8")), { role: "agent", home });
  const prefs = readFileSync(p.userJs, "utf8");
  for (const line of ['user_pref("focusmanager.testmode", true);', 'user_pref("signon.autofillForms", false);', 'user_pref("privacy.userContext.enabled", true);',
    `user_pref("browser.download.dir", ${JSON.stringify(p.downloads)});`, 'user_pref("extra.pref", 3);']) assert.ok(prefs.includes(line), line);
  assert.ok(!/marionette|remote\.enabled|devtools\.debugger\.remote/.test(prefs), "no remote-control surface is switched on");
  if (process.platform !== "win32") assert.equal(statSync(home).mode & 0o077, 0, "the agent home is private");
  assert.ok(existsSync(p.uploads) && existsSync(p.downloads));
});

test("overlay: installs next to the browser's files, refuses to replace another autoconfig, removes cleanly", () => {
  const root = temp();
  const modules = join(root, "modules");
  mkdirSync(modules);
  for (const name of ["Workspace.sys.mjs", "WorkspacePageChild.sys.mjs", "notes.txt"]) writeFileSync(join(modules, name), "// x");
  const app = join(root, "zen");
  mkdirSync(app);
  writeFileSync(join(app, process.platform === "win32" ? "zen.exe" : "zen"), "");
  assert.ok(resolveBinary(app));
  const installed = installOverlay({ app, modules });
  assert.deepEqual(installed.modules.sort(), ["Workspace.sys.mjs", "WorkspacePageChild.sys.mjs"]);
  assert.match(readFileSync(join(app, "defaults", "pref", "axiosozo-workspace-autoconfig.js"), "utf8"), /general\.config\.filename", "axiosozo-workspace\.cfg"/);
  assert.match(readFileSync(join(app, "axiosozo-workspace.cfg"), "utf8"), /^\/\/.*\n[\s\S]*resource:\/\/axiosozo-workspace\/Workspace\.sys\.mjs/);
  removeOverlay({ app });
  assert.ok(!existsSync(join(app, "axiosozo-workspace.cfg")) && !existsSync(join(app, "axiosozo-workspace")));
  writeFileSync(join(app, "defaults", "pref", "corp.js"), 'pref("general.config.filename", "corp.cfg");');
  assert.throws(() => installOverlay({ app, modules }), /already configures an autoconfig/);
  rmSync(root, { recursive: true, force: true });
});

test("proxy: the configured proxy becomes profile preferences; without one the system's settings apply", () => {
  const prefs = proxyPrefs("http://127.0.0.1:47380");
  assert.equal(prefs["network.proxy.type"], 1);
  assert.deepEqual([prefs["network.proxy.http"], prefs["network.proxy.http_port"], prefs["network.proxy.ssl"], prefs["network.proxy.ssl_port"]], ["127.0.0.1", 47380, "127.0.0.1", 47380]);
  assert.equal(prefs["network.proxy.no_proxies_on"], PROXY_BYPASS);
  assert.equal(prefs["network.proxy.allow_hijacking_localhost"], false);
  assert.equal(proxyPrefs("proxy.internal:3128")["network.proxy.http"], "proxy.internal");
  assert.deepEqual(proxyPrefs(""), {});
  for (const bad of ["socks5://127.0.0.1:1080", "127.0.0.1", "http://host:99999", "http://host:80/path"]) assert.throws(() => proxyPrefs(bad), /proxy must be/, bad);
  const home = join(temp(), "agent");
  writeConfig(home, { proxy: "http://127.0.0.1:47380", proxyBypass: "localhost, .corp" });
  let userJs = readFileSync(prepareHome({ home }).userJs, "utf8");
  assert.ok(userJs.includes('user_pref("network.proxy.type", 1);') && userJs.includes('user_pref("network.proxy.no_proxies_on", "localhost, .corp");'), userJs);
  writeConfig(home, {});
  userJs = readFileSync(prepareHome({ home }).userJs, "utf8");
  assert.ok(userJs.includes('user_pref("network.proxy.type", 5);') && !userJs.includes("network.proxy.http"), "a removed proxy is taken out of the profile again");
});

test("holds and the keeper's record: a dead owner's hold ends by itself", () => {
  const home = join(temp(), "agent");
  assert.equal(readHold(home), null);
  setHold(home, { pid: process.pid, reason: "login" });
  assert.equal(readHold(home).reason, "login");
  setHold(home, { pid: 2 ** 22 + 12345, reason: "login" }); // no such process
  assert.equal(readHold(home), null);
  assert.equal(existsSync(paths(home).hold), false, "the stale hold file is removed");
  setHold(home, { reason: "stopped" });
  assert.equal(readHold(home).reason, "stopped", "a hold without an owner stays until it is cleared");
  clearHold(home);
  assert.equal(readHold(home), null);
  assert.equal(supervisorPid(home), null);
  writeJson(paths(home).supervisor, { pid: process.pid });
  assert.equal(supervisorPid(home), null, "a process is not its own keeper");
  writeJson(paths(home).supervisor, { pid: process.ppid });
  assert.equal(supervisorPid(home), process.ppid);
});

test("sign-in check: what a page says, and when the person is told", () => {
  assert.equal(judge(BUILT_IN_SITES.github, "https://github.com/settings/profile"), "in");
  assert.equal(judge(BUILT_IN_SITES.github, "https://github.com/login?return_to=x"), "out");
  assert.equal(judge(BUILT_IN_SITES.github, "about:blank"), "unknown");
  assert.equal(judge(BUILT_IN_SITES.x, "/home #account"), "in");
  assert.equal(judge(BUILT_IN_SITES.chatgpt, "out"), "out");
  const t0 = Date.parse("2026-12-01T10:00:00Z"), hour = 3600 * 1000;
  let { entry, notify } = nextState(undefined, "out", t0);
  assert.equal(notify, false, "a site that was never signed in stays quiet");
  ({ entry, notify } = nextState(entry, "in", t0 + hour));
  assert.deepEqual([entry.state, entry.everIn, notify], ["in", true, false]);
  const since = entry.since;
  ({ entry, notify } = nextState(entry, "unknown", t0 + 2 * hour));
  assert.deepEqual([entry.state, entry.since, notify], ["in", since, false], "a check that could not tell keeps the last answer");
  ({ entry, notify } = nextState(entry, "out", t0 + 3 * hour));
  assert.deepEqual([entry.state, notify], ["out", true], "a sign-in that ended is reported");
  ({ entry, notify } = nextState(entry, "out", t0 + 4 * hour));
  assert.equal(notify, false, "not again the same day");
  ({ entry, notify } = nextState(entry, "out", t0 + 30 * hour));
  assert.equal(notify, true, "again a day later");
  ({ entry } = nextState(entry, "in", t0 + 31 * hour));
  assert.equal(entry.notified, undefined);
  const home = join(temp(), "agent");
  mkdirSync(home, { recursive: true });
  writeFileSync(paths(home).sites, JSON.stringify({ intranet: { login: "https://intra.test/login", url: "https://intra.test/", in: "intra\\.test/$", out: "/login" }, github: { url: "https://github.com/settings/emails" } }));
  const sites = loadSites(home);
  assert.equal(sites.intranet.login, "https://intra.test/login");
  assert.deepEqual([sites.github.url, sites.github.login], ["https://github.com/settings/emails", BUILT_IN_SITES.github.login], "an own entry overrides fields of a built-in site");
});

test("service: the launchd job and the systemd unit run the keeper for this home", () => {
  const plist = launchdPlist({ label: "com.example.test", home: "/Users/a b/agent", node: "/opt/node/bin/node", bin: "/tool/bin/axiosozo-agent.mjs", log: "/Users/a b/Library/Logs/x.log", env: { HOME: "/Users/a b" } });
  for (const part of ["<string>com.example.test</string>", "<string>/opt/node/bin/node</string>", "<string>/tool/bin/axiosozo-agent.mjs</string>", "<string>run</string>",
    "<string>/Users/a b/agent</string>", "<key>KeepAlive</key><true/>", "<string>/Users/a b/Library/Logs/x.log</string>", "/opt/node/bin:/usr/bin"]) assert.ok(plist.includes(part), part);
  assert.ok(launchdPlist({ label: "a&b", home: "/h", node: "/n", bin: "/b", log: "/l" }).includes("a&amp;b"));
  const unit = systemdUnit({ home: "/home/a b/agent", node: "/usr/bin/node", bin: "/tool/bin/axiosozo-agent.mjs" });
  assert.ok(unit.includes('ExecStart="/usr/bin/node" "/tool/bin/axiosozo-agent.mjs" "run" "--home" "/home/a b/agent"') && unit.includes("Restart=always"), unit);
});

test("client: a browser that accepts and drops the connection is reported, not waited for", async () => {
  const dir = temp();
  const path = join(dir, "s");
  const server = createServer(socket => socket.destroy());
  await new Promise(resolve => server.listen(process.platform === "win32" ? 0 : path, "127.0.0.1", resolve));
  const endpoint = process.platform === "win32" ? { version: 1, transport: "tcp", host: "127.0.0.1", port: server.address().port, token: "t" } : { version: 1, transport: "unix", path };
  await assert.rejects(WorkspaceClient.connect({ endpoint, hello: { role: "admin" }, timeoutMs: 5000 }), error => error.code === "NOT_RUNNING");
  await new Promise(resolve => server.close(resolve));
});

test("install-app: a self-contained copy, links followed, test programs left out, remembered in the config", { skip: process.platform === "win32" }, async () => {
  const { symlinkSync, lstatSync } = await import("node:fs");
  const { installApp } = await import("../src/install.mjs");
  const { readConfig } = await import("../src/home.mjs");
  const dir = temp(), build = join(dir, "build");
  mkdirSync(build);
  writeFileSync(join(build, "libxul"), "xul");
  const from = join(dir, "Dev.app"), macos = join(from, "Contents", "MacOS"), resources = join(from, "Contents", "Resources");
  mkdirSync(macos, { recursive: true }); mkdirSync(resources, { recursive: true });
  writeFileSync(join(from, "Contents", "Info.plist"), "<key>CFBundleExecutable</key>\n<string>axiosozo-dev</string>");
  writeFileSync(join(macos, "axiosozo-dev"), "#!/bin/sh\n", { mode: 0o755 });
  symlinkSync(join(build, "libxul"), join(macos, "XUL"));
  writeFileSync(join(resources, "TestArray"), "test");
  writeFileSync(join(macos, "xpcshell"), "test");
  const home = join(dir, "home"), to = join(dir, "Apps", "AxioSozo Agent.app");
  mkdirSync(join(home, "profile", "startupCache"), { recursive: true });
  writeFileSync(join(home, "profile", "startupCache", "scriptCache.bin"), "old modules");
  const first = await installApp({ from, to, home });
  assert.equal(first.dropped, 2);
  assert.ok(lstatSync(join(to, "Contents", "MacOS", "XUL")).isFile(), "links are followed");
  assert.equal(readFileSync(join(to, "Contents", "MacOS", "XUL"), "utf8"), "xul");
  assert.ok(!existsSync(join(to, "Contents", "Resources", "TestArray")) && !existsSync(join(to, "Contents", "MacOS", "xpcshell")));
  assert.equal(readConfig(home).app, to);
  assert.ok(!existsSync(join(home, "profile", "startupCache")), "the module cache is cleared");
  // Again, over the first copy: replaced in place, nothing left beside it.
  writeFileSync(join(build, "libxul"), "xul 2");
  await installApp({ from, to, home });
  assert.equal(readFileSync(join(to, "Contents", "MacOS", "XUL"), "utf8"), "xul 2");
  const { readdirSync } = await import("node:fs");
  assert.deepEqual(readdirSync(join(dir, "Apps")), ["AxioSozo Agent.app"]);
  await assert.rejects(installApp({ from: join(dir, "nothing.app"), to, home }), /no browser found/);
});
