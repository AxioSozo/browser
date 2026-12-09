#!/usr/bin/env node
// End-to-end run against a real AxioSozo browser, through the MCP server an
// agent would launch. Pages come from a loopback fixture server; no outside
// network, no personal profile, no credentials.
//
//   node tests/e2e.mjs --app <AxioSozo.app | install dir | binary> [--mode headless|window]
//                      [--transport tcp] [--home <dir>] [--out <result.json>] [--only <regex>] [--purge] [--keep]
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync, existsSync, statSync } from "node:fs";
import { tmpdir, platform, release, cpus, totalmem } from "node:os";
import { dirname, join, resolve as resolvePath } from "node:path";
import { WorkspaceClient } from "../src/client.mjs";
import { proxyPrefs } from "../src/home.mjs";
import { restart, start, stop } from "../src/launcher.mjs";
import { startFixture, startProxy } from "./fixture-server.mjs";
import { McpClient, uidOf } from "./mcp-client.mjs";

const flags = {};
for (let index = 2; index < process.argv.length; index++) {
  const name = process.argv[index].replace(/^--/, "");
  if (["purge", "keep"].includes(name)) flags[name] = true; else flags[name] = process.argv[++index];
}
const home = flags.home ?? mkdtempSync(join(tmpdir(), "axa-"));
const mode = flags.mode ?? "headless";
const work = join(home, "work");
mkdirSync(work, { recursive: true });
const only = flags.only ? new RegExp(flags.only) : null;

const results = [];
const expect = (condition, message) => { if (!condition) throw new Error(typeof message === "function" ? message() : message); };
const has = (result, needle) => expect(result.text.includes(needle), () => `expected ${JSON.stringify(needle)} in: ${result.text.slice(0, 600)}`);
const fine = result => { expect(!result.isError, () => `tool error: ${result.text.slice(0, 400)}`); return result; };
const failsWith = (result, code) => expect(result.isError && result.text.includes(code), () => `expected ${code}, got: ${result.text.slice(0, 300)}`);
async function check(name, run) {
  if (only && !only.test(name)) return;
  const started = performance.now();
  try {
    const detail = await run();
    const ms = Math.round(performance.now() - started);
    results.push({ name, ok: true, ms, ...(detail !== undefined ? { detail } : {}) });
    console.log(`ok    ${name} (${ms} ms)`);
  } catch (error) {
    const ms = Math.round(performance.now() - started);
    results.push({ name, ok: false, ms, error: String(error?.message ?? error) });
    console.log(`FAIL  ${name} (${ms} ms): ${error?.message ?? error}`);
  }
}

const fixture = await startFixture();
const PUBLIC = `http://public.example:${fixture.port}`; // resolves to loopback through a test pref; counts as a public site
// Names this machine cannot resolve go through the configured proxy, as hosts-blocked sites do.
const proxy = await startProxy(fixture.port);
const BLOCKED = `http://blocked.example:${fixture.port}`;
rmSync(join(home, "sessions.json"), { force: true }); // a reused test home must not bring back an earlier run's sessions
const startedAt = performance.now();
const launchOptions = { home, app: flags.app, mode, transport: flags.transport,
  prefs: { ...proxyPrefs(`http://127.0.0.1:${proxy.port}`), "network.dns.localDomains": "public.example", "axiosozo.workspace.parkSeconds": 600 } };
const launch = await start({ ...launchOptions, extraArgs: flags.purge ? ["-purgecaches"] : [] });
const startMs = Math.round(performance.now() - startedAt);
console.log(`browser ${launch.started ? "started" : "was running"} in ${startMs} ms: ${launch.endpoint.app.name} ${launch.endpoint.app.version} / Gecko ${launch.endpoint.app.gecko} on ${launch.endpoint.app.os}, ${mode}, ${launch.endpoint.transport}`);

const mcpArgs = ["--home", home, "--no-start", "--agent", "e2e-one"];
const agent = await McpClient.start(mcpArgs, { cwd: work });
let metricsBeforeRestart = null;
let admin = await WorkspaceClient.connect({ home, hello: { role: "admin", client: { name: "cli" } } });
await admin.call("identities.clear", { identity: "default" }); // a reused test home starts signed out
const tool = (name, args) => agent.tool(name, args);
const open = async (path, extra = {}) => {
  const result = fine(await tool("new_page", { url: path.startsWith("http") || path.startsWith("about:") ? path : fixture.origin + path, ...extra }));
  return Number(/Opened page (\d+)/.exec(result.text)[1]);
};
const snap = async (pageId, verbose) => fine(await tool("take_snapshot", { pageId, verbose })).text;
const evaluate = async (pageId, fn, args) => {
  const result = fine(await tool("evaluate_script", { pageId, function: fn, args, waitForStableDom: false }));
  return JSON.parse(/```json\n([\s\S]*?)\n```/.exec(result.text)[1]);
};

try {
  // ── the tool surface ────────────────────────────────────────────────────
  await check("tools: the pinned chrome-devtools-mcp names and required arguments", async () => {
    const { tools } = await agent.request("tools/list");
    const pinned = JSON.parse(readFileSync(new URL("./pinned-tools.json", import.meta.url), "utf8"));
    const mine = new Map(tools.map(item => [item.name, item]));
    const missing = [];
    for (const [name, spec] of Object.entries(pinned.tools)) {
      const own = mine.get(name);
      if (!own) { missing.push(name); continue; }
      for (const argument of spec.arguments) expect(argument in own.inputSchema.properties, `${name} lacks argument ${argument}`);
      expect(JSON.stringify([...own.inputSchema.required].sort()) === JSON.stringify([...spec.required].sort()), `${name} required arguments differ`);
    }
    expect(JSON.stringify(missing.sort()) === JSON.stringify([...pinned.notOffered].sort()), `missing tools: ${missing}`);
    return { tools: tools.length };
  });

  // ── pages, reading, pointer ─────────────────────────────────────────────
  let homePage;
  await check("new_page opens a page and take_snapshot reads it", async () => {
    homePage = await open("/");
    const text = await snap(homePage);
    expect(text.includes('heading "Agent fixture"') && text.includes('button "Click me"'), text);
  });
  await check("click, double click, hover", async () => {
    let text = await snap(homePage);
    has(fine(await tool("click", { pageId: homePage, uid: uidOf(text, "button", "Click me") })), "Clicked");
    fine(await tool("click", { pageId: homePage, uid: uidOf(text, "button", "Double click me"), dblClick: true }));
    const hovered = fine(await tool("hover", { pageId: homePage, uid: uidOf(text, "button", "Hover me"), includeSnapshot: true }));
    expect(hovered.text.includes('button "Clicked 1"') && hovered.text.includes('button "Double"') && hovered.text.includes('button "Hovered"'), hovered.text);
  });
  await check("the page has focus and is visible while an agent drives it", async () => {
    const state = await evaluate(homePage, "() => ({ focus: document.hasFocus(), visibility: document.visibilityState })");
    expect(state.focus === true && state.visibility === "visible", JSON.stringify(state));
  });
  await check("wait_for finds text that arrives later, and times out when it never does", async () => {
    const text = await snap(homePage);
    fine(await tool("click", { pageId: homePage, uid: uidOf(text, "button", "Later") }));
    has(fine(await tool("wait_for", { pageId: homePage, text: ["never there", "arrived later"], timeout: 5000 })), 'Found "arrived later"');
    const missing = await tool("wait_for", { pageId: homePage, text: ["never there"], timeout: 300 });
    expect(missing.isError, "expected a timeout");
  });
  await check("a click that navigates reports the navigation; stale uids are refused", async () => {
    const before = await snap(homePage);
    const link = uidOf(before, "link", "Go to form");
    const result = fine(await tool("click", { pageId: homePage, uid: link }));
    has(result, "/form");
    failsWith(await tool("click", { pageId: homePage, uid: link }), "STALE_UID");
  });

  // ── forms and keys ──────────────────────────────────────────────────────
  await check("fill_form: text, email, textarea, dropdown, checkbox, radio", async () => {
    const text = await snap(homePage);
    fine(await tool("fill_form", { pageId: homePage, elements: [
      { uid: uidOf(text, "textbox", "Name"), value: "Ada Lovelace" }, { uid: uidOf(text, "textbox", "Email"), value: "ada@example.test" },
      { uid: uidOf(text, "textbox", "Notes"), value: "line one\nline two" }, { uid: uidOf(text, "combobox", "Colour"), value: "Green" },
      { uid: uidOf(text, "checkbox", "I agree"), value: "true" }, { uid: uidOf(text, "radio", "Large"), value: "true" }] }));
    const values = await evaluate(homePage, "() => Object.fromEntries(new FormData(document.forms[0]))");
    expect(values.name === "Ada Lovelace" && values.email === "ada@example.test" && values.notes === "line one\nline two" && values.colour === "g"
      && values.agree === "on" && values.size === "l", JSON.stringify(values));
  });
  await check("fill: rich text (contenteditable)", async () => {
    const text = await snap(homePage);
    fine(await tool("fill", { pageId: homePage, uid: uidOf(text, "textbox", "Rich"), value: "rich words" }));
    expect((await evaluate(homePage, "() => document.getElementById('rich').textContent")) === "rich words", "rich text not set");
  });
  await check("type_text and press_key send trusted key events", async () => {
    const text = await snap(homePage);
    fine(await tool("click", { pageId: homePage, uid: uidOf(text, "textbox", "Keys") }));
    fine(await tool("type_text", { pageId: homePage, text: "ab" }));
    fine(await tool("press_key", { pageId: homePage, key: "Control+Shift+K" }));
    fine(await tool("press_key", { pageId: homePage, key: "ArrowLeft" }));
    const state = await evaluate(homePage, "() => ({ log: document.getElementById('keylog').textContent, value: document.getElementById('keys').value })");
    expect(state.value === "ab" && /a b /.test(state.log) && /C-S-K/i.test(state.log) && state.log.includes("ArrowLeft") && !state.log.includes("untrusted"), JSON.stringify(state));
  });
  await check("upload_file: from the working folder yes, from elsewhere no", async () => {
    writeFileSync(join(work, "upload.txt"), "hello upload");
    const text = await snap(homePage);
    const input = uidOf(text, "button", "Browse");
    fine(await tool("upload_file", { pageId: homePage, uid: input, filePaths: ["upload.txt"] }));
    expect((await evaluate(homePage, "() => document.getElementById('picked').textContent")) === "upload.txt:12", "file not chosen");
    const outside = join(home, "endpoint.json");
    failsWith(await tool("upload_file", { pageId: homePage, uid: input, filePaths: [outside] }), "NOT_ALLOWED");
  });
  await check("type_text with submitKey submits the form", async () => {
    const text = await snap(homePage);
    fine(await tool("click", { pageId: homePage, uid: uidOf(text, "textbox", "Name") }));
    const result = fine(await tool("type_text", { pageId: homePage, text: "!", submitKey: "Enter" }));
    has(result, "/submitted");
    has(fine(await tool("take_snapshot", { pageId: homePage })), "name=Ada+Lovelace%21");
  });

  // ── credentials ─────────────────────────────────────────────────────────
  await check("credentials: refused on a public site in the person's identity, allowed in the agent's own and on local servers", async () => {
    const mine = await open(PUBLIC + "/form");
    let text = await snap(mine);
    expect(/textbox "Password".* protected/.test(text) || text.includes('"Password" protected') || /Password.*protected/.test(text), "password field is not marked protected:\n" + text);
    failsWith(await tool("fill", { pageId: mine, uid: uidOf(text, null, "Password"), value: "hunter2" }), "CREDENTIALS_HUMAN_ONLY");
    failsWith(await tool("fill", { pageId: mine, uid: uidOf(text, "textbox", "Code"), value: "123456" }), "CREDENTIALS_HUMAN_ONLY");
    fine(await tool("click", { pageId: mine, uid: uidOf(text, null, "Password") }));
    failsWith(await tool("type_text", { pageId: mine, text: "hunter2" }), "CREDENTIALS_HUMAN_ONLY");
    expect((await evaluate(mine, "() => document.forms[0].password.value")) === "", "a refused password was typed");
    const own = await open(PUBLIC + "/form", { isolatedContext: "creds" });
    text = await snap(own);
    fine(await tool("fill", { pageId: own, uid: uidOf(text, null, "Password"), value: "test-password" }));
    const local = await open("/form");
    text = await snap(local);
    fine(await tool("fill", { pageId: local, uid: uidOf(text, null, "Password"), value: "local-password" }));
    expect(!(await snap(local)).includes("local-password"), "a password value shows in the snapshot");
    for (const pageId of [mine, own, local]) await tool("close_page", { pageId });
  });

  // ── dialogs ─────────────────────────────────────────────────────────────
  await check("dialogs: alert, confirm, prompt are reported and answered", async () => {
    const page = await open("/");
    const text = await snap(page);
    has(fine(await tool("click", { pageId: page, uid: uidOf(text, "button", "Alert") })), "An alert dialog is open");
    failsWith(await tool("take_snapshot", { pageId: page }), "DIALOG_OPEN");
    has(fine(await tool("handle_dialog", { pageId: page, action: "accept" })), "hello from alert");
    has(fine(await tool("wait_for", { pageId: page, text: ["alert closed"], timeout: 3000 })), "alert closed");
    fine(await tool("click", { pageId: page, uid: uidOf(text, "button", "Confirm") }));
    fine(await tool("handle_dialog", { pageId: page, action: "dismiss" }));
    has(fine(await tool("wait_for", { pageId: page, text: ["confirm false"], timeout: 3000 })), "confirm false");
    fine(await tool("click", { pageId: page, uid: uidOf(text, "button", "Prompt") }));
    fine(await tool("handle_dialog", { pageId: page, action: "accept", promptText: "Grace" }));
    has(fine(await tool("wait_for", { pageId: page, text: ["prompt Grace"], timeout: 3000 })), "prompt Grace");
    const scripted = fine(await tool("evaluate_script", { pageId: page, function: "() => confirm('from script')" }));
    expect(scripted.text.includes("true") && scripted.text.includes("Answered a confirm dialog"), scripted.text);
    await tool("close_page", { pageId: page });
  });

  // ── scripts, console, network ───────────────────────────────────────────
  await check("evaluate_script: values, promises, element arguments, errors, files", async () => {
    const page = await open("/");
    const text = await snap(page);
    expect((await evaluate(page, "async () => { await new Promise(r => setTimeout(r, 20)); return { title: document.title, n: 6 * 7 } }")).n === 42, "async value");
    expect((await evaluate(page, "(el) => el.textContent", [uidOf(text, "button", "Click me")])) === "Click me", "element argument");
    const script = fine(await tool("evaluate_script", { pageId: page, function: "var x = 20; x + 1", format: "script", waitForStableDom: false }));
    has(script, "21");
    failsWith(await tool("evaluate_script", { pageId: page, function: "() => { throw new Error('boom') }" }), "boom");
    fine(await tool("evaluate_script", { pageId: page, function: "() => [1, 2, 3]", filePath: "out/result.json", waitForStableDom: false }));
    expect(JSON.parse(readFileSync(join(work, "out", "result.json"), "utf8")).length === 3, "result file");
    await tool("close_page", { pageId: page });
  });
  await check("console: logs, warnings, errors and uncaught exceptions", async () => {
    const page = await open("/");
    const text = await snap(page);
    fine(await tool("click", { pageId: page, uid: uidOf(text, "button", "Log") }));
    fine(await tool("click", { pageId: page, uid: uidOf(text, "button", "Throw") }));
    await new Promise(resolve => setTimeout(resolve, 300));
    const list = fine(await tool("list_console_messages", { pageId: page }));
    expect(["[log] fixture log 1", "[warn] fixture warn", "[error] fixture error", "fixture uncaught"].every(part => list.text.includes(part)), list.text);
    const errors = fine(await tool("list_console_messages", { pageId: page, types: ["error"] }));
    expect(!errors.text.includes("fixture warn") && errors.text.includes("fixture error"), errors.text);
    const id = Number(/msgid=(\d+) \[error\] fixture error/.exec(list.text)[1]);
    has(fine(await tool("get_console_message", { pageId: page, msgid: id })), "fixture error");
    await tool("close_page", { pageId: page });
  });
  await check("network: requests, a JSON body, secret headers hidden in the person's identity and shown in the agent's own", async () => {
    for (const [extra, visible] of [[{}, false], [{ isolatedContext: "net" }, true]]) {
      const page = await open("/", extra);
      const text = await snap(page);
      fine(await tool("click", { pageId: page, uid: uidOf(text, "button", "Fetch") }));
      fine(await tool("wait_for", { pageId: page, text: ["api 42"], timeout: 5000 }));
      const list = fine(await tool("list_network_requests", { pageId: page }));
      expect(/reqid=\d+ GET \S+\/ \[200\]/.test(list.text) && list.text.includes("/api/data?x=1 [200]"), list.text);
      const fetches = fine(await tool("list_network_requests", { pageId: page, resourceTypes: ["fetch"] }));
      const id = Number(/reqid=(\d+) GET \S+\/api\/data/.exec(fetches.text)[1]);
      const detail = fine(await tool("get_network_request", { pageId: page, reqid: id }));
      expect(detail.text.includes('"answer":42') && detail.text.includes("application/json"), detail.text);
      expect(detail.text.includes("Bearer secret-token") === visible && detail.text.includes("[redacted]") === !visible, `authorization visibility wrong (expected visible=${visible}):\n${detail.text}`);
      await tool("close_page", { pageId: page });
    }
  });

  // ── screenshots ─────────────────────────────────────────────────────────
  await check("take_screenshot: viewport, full page, one element, to a file", async () => {
    const page = await open("/tall");
    const view = fine(await tool("take_screenshot", { pageId: page }));
    expect(view.images.length === 1 && view.images[0].mimeType === "image/png" && view.images[0].data.length > 500, "no png");
    const size = text => /\((\d+)×(\d+)\)/.exec(text).slice(1).map(Number);
    const [, viewHeight] = size(view.text);
    const full = fine(await tool("take_screenshot", { pageId: page, fullPage: true, format: "jpeg", quality: 60 }));
    expect(full.images[0].mimeType === "image/jpeg" && size(full.text)[1] >= 2700 && size(full.text)[1] > viewHeight, full.text);
    const text = await snap(page);
    const element = fine(await tool("take_screenshot", { pageId: page, uid: uidOf(text, "button", "Bottom") }));
    expect(size(element.text)[1] < 100, element.text);
    fine(await tool("take_screenshot", { pageId: page, filePath: "shots/tall.png" }));
    const bytes = readFileSync(join(work, "shots", "tall.png"));
    expect(bytes.subarray(1, 4).toString() === "PNG" && bytes.length > 500, "file is not a png");
    // The picture must show the page, not a blank surface: the first band is #fdd.
    const colour = await evaluate(page, "() => getComputedStyle(document.querySelector('div')).backgroundColor");
    expect(colour === "rgb(255, 221, 221)", colour);
    fine(await tool("click", { pageId: page, uid: uidOf(text, "button", "Bottom") }));
    has({ text: await snap(page) }, "Bottom clicked");
    await tool("close_page", { pageId: page });
    return { viewport: size(view.text), fullPage: size(full.text) };
  });

  // ── frames, popups, drag ────────────────────────────────────────────────
  await check("frames: same-origin and cross-origin frames are read and driven", async () => {
    const page = await open("/frames");
    await tool("wait_for", { pageId: page, text: ["inner text"], timeout: 5000 });
    let text = await snap(page);
    const buttons = text.split("\n").filter(line => line.includes('button "Inner button"'));
    expect(buttons.length === 2, "expected two inner buttons:\n" + text);
    const crossButton = /uid=(\S+)/.exec(buttons[1])[1];
    expect(!crossButton.startsWith("0_"), "frame uids must carry their frame");
    fine(await tool("click", { pageId: page, uid: crossButton }));
    const inputs = text.split("\n").filter(line => line.includes('textbox "Inner input"'));
    fine(await tool("fill", { pageId: page, uid: /uid=(\S+)/.exec(inputs[1])[1], value: "in frame" }));
    fine(await tool("type_text", { pageId: page, text: "!" }));
    text = await snap(page);
    expect(text.includes('button "Inner clicked"') && text.includes('value="in frame!"'), text);
    await tool("close_page", { pageId: page });
  });
  await check("a tab opened by an agent's page belongs to that agent", async () => {
    const page = await open("/");
    const text = await snap(page);
    fine(await tool("click", { pageId: page, uid: uidOf(text, "link", "Open popup") }));
    let pages;
    for (let attempt = 0; attempt < 30; attempt++) {
      pages = fine(await tool("list_pages")).text;
      if (pages.includes("/popup")) break;
      await new Promise(resolve => setTimeout(resolve, 100));
    }
    const popup = Number(/^(\d+): .*\/popup/m.exec(pages)?.[1]);
    expect(popup > 0, pages);
    has({ text: await snap(popup) }, 'heading "Popup page"');
    await tool("close_page", { pageId: popup });
    await tool("close_page", { pageId: page });
  });
  await check("drag and drop", async () => {
    const page = await open("/drag");
    const text = await snap(page);
    fine(await tool("drag", { pageId: page, from_uid: uidOf(text, "button", "Drag source"), to_uid: uidOf(text, "button", "Drop target") }));
    expect((await evaluate(page, "() => document.getElementById('dst').textContent")) === "dropped payload", "drop did not happen");
    await tool("close_page", { pageId: page });
  });

  // ── navigation ──────────────────────────────────────────────────────────
  await check("navigate_page: url, back, forward, reload, timeout, leave-page question", async () => {
    const page = await open("/");
    has(fine(await tool("navigate_page", { pageId: page, url: fixture.origin + "/form" })), "Fixture form");
    has(fine(await tool("navigate_page", { pageId: page, type: "back" })), "Fixture home");
    has(fine(await tool("navigate_page", { pageId: page, type: "forward" })), "Fixture form");
    has(fine(await tool("navigate_page", { pageId: page, type: "reload", ignoreCache: true })), "Fixture form");
    has(fine(await tool("navigate_page", { pageId: page, url: fixture.origin + "/slow?ms=1500", timeout: 300 })), "still loading");
    has(fine(await tool("wait_for", { pageId: page, text: ["slow done"], timeout: 5000 })), "slow done");
    fine(await tool("navigate_page", { pageId: page, url: fixture.origin + "/beforeunload" }));
    const text = await snap(page);
    fine(await tool("click", { pageId: page, uid: uidOf(text, "textbox", "Dirty") }));
    fine(await tool("type_text", { pageId: page, text: "unsaved" }));
    const stayed = fine(await tool("navigate_page", { pageId: page, url: fixture.origin + "/", handleBeforeUnload: "dismiss" }));
    expect(stayed.text.includes("/beforeunload") && stayed.text.includes("cancelled"), stayed.text);
    has(fine(await tool("navigate_page", { pageId: page, url: fixture.origin + "/" })), "Fixture home");
    failsWith(await tool("new_page", { url: "chrome://browser/content/browser.xhtml" }), "INVALID_URL");
    failsWith(await tool("navigate_page", { pageId: page, url: "about:config" }), "INVALID_URL");
    await tool("close_page", { pageId: page });
  });
  await check("navigate_page initScript runs before the page's own scripts", async () => {
    const page = await open("about:blank");
    fine(await tool("navigate_page", { pageId: page, url: fixture.origin + "/", initScript: "window.injected = 'early'" }));
    expect((await evaluate(page, "() => window.wrappedJSObject ? 'x' : window.injected")) === "early", "initScript did not run");
    await tool("close_page", { pageId: page });
  });

  // ── emulation ───────────────────────────────────────────────────────────
  await check("resize_page and emulate: viewport, user agent, headers, colour scheme, offline", async () => {
    const page = await open("/");
    has(fine(await tool("resize_page", { pageId: page, width: 500, height: 400 })), "500×400");
    let size = await evaluate(page, "() => [innerWidth, innerHeight]");
    expect(size[0] === 500 && size[1] === 400, JSON.stringify(size));
    fine(await tool("emulate", { pageId: page, viewport: "390x700x2", userAgent: "E2E-Agent/1.0", extraHttpHeaders: '{"X-Extra": "yes"}', colorScheme: "dark" }));
    fine(await tool("navigate_page", { pageId: page, url: fixture.origin + "/ua" }));
    const state = await evaluate(page, "() => ({ ua: document.getElementById('ua').textContent, extra: document.getElementById('extra').textContent, w: innerWidth, dpr: devicePixelRatio, dark: matchMedia('(prefers-color-scheme: dark)').matches, nav: navigator.userAgent })");
    expect(state.ua === "E2E-Agent/1.0" && state.nav === "E2E-Agent/1.0" && state.extra === "yes" && state.w === 390 && state.dpr === 2 && state.dark === true, JSON.stringify(state));
    fine(await tool("emulate", { pageId: page, networkConditions: "Offline" }));
    expect((await evaluate(page, "() => fetch('/api/data').then(() => 'online', () => 'offline')")) === "offline", "offline was not applied");
    const cleared = fine(await tool("emulate", { pageId: page, networkConditions: "No emulation", userAgent: "", extraHttpHeaders: "", colorScheme: "auto", viewport: "", cpuThrottlingRate: 4 }));
    has(cleared, "cpuThrottlingRate");
    has(fine(await tool("emulate", { pageId: page, geolocation: "52.37x4.9" })), "geolocation");
    const where = await evaluate(page, "() => new Promise(done => navigator.geolocation.getCurrentPosition(p => done([p.coords.latitude, p.coords.longitude]), e => done('error: ' + e.message), { timeout: 4000 }))");
    expect(Array.isArray(where) && where[0] === 52.37 && where[1] === 4.9, JSON.stringify(where));
    failsWith(await tool("emulate", { pageId: page, geolocation: "north" }), "INVALID_PARAMS");
    fine(await tool("emulate", { pageId: page, geolocation: "" }));
    expect((await evaluate(page, "() => fetch('/api/data').then(r => r.json()).then(j => j.echo)")) === null, "extra headers were not cleared");
    has(fine(await tool("get_css_styles", { pageId: page, uid: uidOf(await snap(page), null, "E2E-Agent") })), "display:");
    await tool("close_page", { pageId: page });
  });

  // ── a tab that is not selected still runs ───────────────────────────────
  await check("background tabs: timers and animation frames run at full speed while an agent uses the tab", async () => {
    const front = await open("/");
    const back = await open("/anim", { background: true });
    const first = await evaluate(back, "() => ({ frames: +document.getElementById('frames').textContent, timers: +document.getElementById('timers').textContent, visibility: document.visibilityState, at: performance.now() })");
    await new Promise(resolve => setTimeout(resolve, 1000));
    const second = await evaluate(back, "() => ({ frames: +document.getElementById('frames').textContent, timers: +document.getElementById('timers').textContent, at: performance.now() })");
    const seconds = (second.at - first.at) / 1000;
    const fps = (second.frames - first.frames) / seconds, ticks = (second.timers - first.timers) / seconds;
    const pages = fine(await tool("list_pages")).text;
    expect(new RegExp(`^${front}: .*\\[selected\\]`, "m").test(pages) && !new RegExp(`^${back}: .*\\[selected\\]`, "m").test(pages), "the animation page must not be the selected tab:\n" + pages);
    expect(first.visibility === "visible" && fps >= 20 && ticks >= 25, `fps ${fps.toFixed(1)}, timers/s ${ticks.toFixed(1)}, ${first.visibility}`);
    const shot = fine(await tool("take_screenshot", { pageId: back }));
    expect(shot.images.length === 1, "no screenshot of a background tab");
    await tool("close_page", { pageId: front });
    await tool("close_page", { pageId: back });
    return { fps: Math.round(fps), timersPerSecond: Math.round(ticks) };
  });
  await check("two pages of one session are driven at the same time", async () => {
    const a = await open("/"), b = await open("/", { background: true });
    const [ta, tb] = [await snap(a), await snap(b)];
    const clicks = [];
    for (let round = 0; round < 8; round++) {
      clicks.push(tool("click", { pageId: a, uid: uidOf(ta, "button", "Click me") }), tool("click", { pageId: b, uid: uidOf(tb, "button", "Click me") }));
    }
    for (const result of await Promise.all(clicks)) fine(result);
    const counts = [await evaluate(a, "() => window.n"), await evaluate(b, "() => window.n")];
    expect(counts[0] === 8 && counts[1] === 8, JSON.stringify(counts));
    await tool("close_page", { pageId: a });
    await tool("close_page", { pageId: b });
  });

  // ── identities and cookies ──────────────────────────────────────────────
  await check("identities: every jar has its own sign-in", async () => {
    const a = await open("/login?user=alice", { isolatedContext: "a" });
    const b = await open("/login?user=bob", { isolatedContext: "b" });
    const a2 = await open("/whoami", { isolatedContext: "a" });
    const b2 = await open("/whoami", { isolatedContext: "b" });
    const plain = await open("/whoami");
    has({ text: await snap(a2) }, "user:alice-secret");
    has({ text: await snap(b2) }, "user:bob-secret");
    has({ text: await snap(plain) }, "user:none");
    const list = fine(await tool("list_identities")).text;
    expect(list.includes("Default") && /^a — throwaway/m.test(list) && /^b — throwaway/m.test(list), list);
    for (const pageId of [a, b, b2, plain]) await tool("close_page", { pageId });
    return { page: a2 };
  });
  await check("cookies: list, set and delete per identity; values only where agents may read them", async () => {
    const page = await open("/whoami", { isolatedContext: "a" });
    const listed = fine(await tool("list_cookies", { pageId: page }));
    expect(listed.text.includes("session=alice-secret HttpOnly") && listed.text.includes("theme=dark"), listed.text);
    fine(await tool("set_cookie", { pageId: page, name: "theme", value: "light" }));
    fine(await tool("set_cookie", { pageId: page, name: "extra", value: "1", sameSite: "Strict", expires: Math.round(Date.now() / 1000) + 3600 }));
    fine(await tool("navigate_page", { pageId: page, type: "reload" }));
    has({ text: await snap(page) }, "theme:light");
    has(fine(await tool("delete_cookies", { pageId: page, name: "session" })), "Deleted 1");
    fine(await tool("navigate_page", { pageId: page, type: "reload" }));
    has({ text: await snap(page) }, "user:none");
    // The person's identity: names, never values; no writes.
    const mine = await open("/login?user=person");
    const hidden = fine(await tool("list_cookies", { pageId: mine }));
    expect(hidden.text.includes("values hidden") && hidden.text.includes(" session") && !hidden.text.includes("person-secret"), hidden.text);
    failsWith(await tool("set_cookie", { pageId: mine, name: "x", value: "y" }), "NOT_ALLOWED");
    failsWith(await tool("delete_cookies", { pageId: mine }), "NOT_ALLOWED");
    failsWith(await tool("clear_identity", { identity: "Default" }), "NOT_ALLOWED");
    const request = fine(await tool("list_network_requests", { pageId: mine, includePreservedRequests: true }));
    const id = Number(/reqid=(\d+) GET \S+\/login/.exec(request.text)[1]);
    const detail = fine(await tool("get_network_request", { pageId: mine, reqid: id }));
    expect(!detail.text.includes("person-secret") && /set-cookie: \[redacted\]/i.test(detail.text), detail.text);
    await tool("close_page", { pageId: page });
    await tool("close_page", { pageId: mine });
  });
  await check("a named identity persists; clear_identity signs it out", async () => {
    await admin.call("identities.remove", { identity: "e2e-named" }).catch(() => {});
    has(fine(await tool("create_identity", { name: "e2e-named" })), "e2e-named");
    const page = await open("/login?user=carol", { identity: "e2e-named" });
    fine(await tool("navigate_page", { pageId: page, url: fixture.origin + "/whoami" }));
    has({ text: await snap(page) }, "user:carol-secret");
    has(fine(await tool("list_cookies", { identity: "e2e-named", domain: "127.0.0.1" })), "session=carol-secret");
    fine(await tool("clear_identity", { identity: "e2e-named", site: "127.0.0.1" }));
    fine(await tool("navigate_page", { pageId: page, type: "reload" }));
    has({ text: await snap(page) }, "user:none");
    failsWith(await tool("new_page", { url: fixture.origin, identity: "does-not-exist" }), "UNKNOWN_IDENTITY");
    await tool("close_page", { pageId: page });
  });
  await check("the person decides per identity: cookie values, and whether agents may use it at all", async () => {
    await admin.call("identities.remove", { identity: "e2e-human" }).catch(() => {});
    await admin.call("identities.create", { name: "e2e-human" });
    const page = await open("/login?user=dave", { identity: "e2e-human" });
    has(fine(await tool("list_cookies", { pageId: page })), "values hidden");
    await admin.call("identities.update", { identity: "e2e-human", cookieAccess: true });
    has(fine(await tool("list_cookies", { pageId: page })), "session=dave-secret");
    await admin.call("identities.update", { identity: "e2e-human", agents: false });
    failsWith(await tool("new_page", { url: fixture.origin, identity: "e2e-human" }), "IDENTITY_NOT_ALLOWED");
    expect(!fine(await tool("list_identities")).text.includes("e2e-human"), "a closed identity is still listed");
    await admin.call("identities.remove", { identity: "e2e-human" });
    expect(!fine(await tool("list_pages")).text.includes(`${page}: `), "pages of a removed identity stay open");
  });

  // ── ownership ───────────────────────────────────────────────────────────
  let other;
  await check("ownership: a second agent cannot see, read or drive the first agent's tabs or throwaway jars", async () => {
    const mine = await open("/login?user=owner", { isolatedContext: "a" });
    other = await McpClient.start(["--home", home, "--no-start", "--agent", "e2e-two"], { cwd: work });
    const listed = fine(await other.tool("list_pages"));
    expect(listed.text.includes("(none"), listed.text);
    for (const [name, args] of [["take_snapshot", {}], ["click", { uid: "0_1" }], ["take_screenshot", {}], ["evaluate_script", { function: "() => 1" }], ["close_page", {}],
      ["list_cookies", {}], ["list_console_messages", {}], ["list_network_requests", {}], ["navigate_page", { url: fixture.origin }]]) {
      failsWith(await other.tool(name, { pageId: mine, ...args }), "NO_PAGE");
    }
    failsWith(await other.tool("take_snapshot", { pageId: 99999 }), "NO_PAGE");
    // The same throwaway name is a different jar for a different session.
    const theirs = Number(/Opened page (\d+)/.exec(fine(await other.tool("new_page", { url: fixture.origin + "/whoami", isolatedContext: "a" })).text)[1]);
    has(fine(await other.tool("take_snapshot", { pageId: theirs })), "user:none");
    failsWith(await tool("take_snapshot", { pageId: theirs }), "NO_PAGE");
    await tool("close_page", { pageId: mine });
    return { theirs };
  });
  await check("a session that ends is parked, then its tabs and throwaway jars go away", async () => {
    await other.close();
    let status = await admin.call("status");
    const parked = status.sessions.find(session => session.agent === "e2e-two");
    expect(parked && parked.connected === false && parked.pages.length === 1, JSON.stringify(status.sessions));
    await admin.call("sessions.disconnect", { session: parked.id });
    status = await admin.call("status");
    expect(!status.sessions.some(session => session.agent === "e2e-two"), "the session is still there");
    expect(!status.identities.some(identity => identity.kind === "scratch" && identity.owner === parked.id), "its throwaway jar is still there");
  });

  // ── the person ──────────────────────────────────────────────────────────
  await check("takeover: the agent is paused while a person has the tab, and continues after", async () => {
    const page = await open("/");
    const text = await snap(page);
    expect((await admin.call("pages.takeOver", { pageId: page })).taken === true, "takeover refused");
    failsWith(await tool("click", { pageId: page, uid: uidOf(text, "button", "Click me") }), "HUMAN_IN_CONTROL");
    failsWith(await tool("take_snapshot", { pageId: page }), "HUMAN_IN_CONTROL");
    expect(new RegExp(`taken over page [\\d, ]*\\b${page}\\b`).test(fine(await tool("list_pages")).text), "the taken page is not reported");
    expect((await admin.call("pages.giveBack", { pageId: page })).given === true, "give back refused");
    fine(await tool("click", { pageId: page, uid: uidOf(text, "button", "Click me") }));
    await tool("close_page", { pageId: page });
  });
  await check(mode === "headless" ? "sign-in: without a window the request says so at once and names the command for the person" : "sign-in: the person signs in in a tab agents cannot see, and the agent continues", async () => {
    const page = await open("/whoami");
    const asked = await tool("request_human_login", { pageId: page, reason: "e2e" });
    if (mode === "headless") { expect(asked.isError && asked.text.includes("without a window") && asked.text.includes("axiosozo-agent login"), asked.text); await tool("close_page", { pageId: page }); return; }
    const id = /request (l_\d+)/.exec(fine(asked).text)[1];
    has(fine(await tool("wait_for_login", { request_id: id, timeout: 200 })), "Still waiting");
    const status = await admin.call("status");
    const tab = status.humanPages.find(item => item.kind === "login");
    expect(tab, "no sign-in tab");
    failsWith(await tool("take_snapshot", { pageId: tab.pageId }), "NO_PAGE");
    await admin.call("login.resolve", { request_id: id });
    has(fine(await tool("wait_for_login", { request_id: id, timeout: 5000 })), "finished signing in");
    expect(!(await admin.call("status")).humanPages.some(item => item.kind === "login"), "the sign-in tab stayed open");
    await tool("close_page", { pageId: page });
  });

  // ── the proxy, and a restart under a working agent ──────────────────────
  await check("proxy: a site this machine cannot resolve loads through the configured proxy; local addresses do not use it", async () => {
    const page = await open(BLOCKED + "/via");
    has({ text: await snap(page) }, "proxy:yes");
    expect(proxy.seen.some(host => host.startsWith("blocked.example")), "the proxy saw no request");
    fine(await tool("navigate_page", { pageId: page, url: fixture.origin + "/via" }));
    has({ text: await snap(page) }, "proxy:no");
    await tool("close_page", { pageId: page });
  });
  await check("a browser restart reopens the agent's session: same page ids, addresses, throwaway jars and their cookies", async () => {
    const kept = await open("/whoami", { isolatedContext: "keep" });
    fine(await tool("set_cookie", { pageId: kept, name: "session", value: "kept-secret", expires: Math.round(Date.now() / 1000) + 3600 }));
    const plain = await open("/");
    const before = await snap(plain);
    fine(await tool("click", { pageId: plain, uid: uidOf(before, "button", "Click me") }));
    metricsBeforeRestart = (await admin.call("status")).metrics;
    admin.close();
    await restart(launchOptions);
    admin = await WorkspaceClient.connect({ home, hello: { role: "admin", client: { name: "cli" } } });
    const status = await admin.call("status");
    const session = status.sessions.find(item => item.agent === "e2e-one");
    expect(session && session.connected === false && session.pages.some(page => page.pageId === kept) && session.pages.some(page => page.pageId === plain), JSON.stringify(status.sessions));
    const listed = fine(await tool("list_pages"));
    expect(listed.text.includes(`${kept}: `) && listed.text.includes(`${plain}: `) && listed.text.includes("reloaded after a browser restart") && listed.text.includes("the agent browser was restarted"), listed.text);
    // What pointed into the old document is refused; the reloaded page is read and driven as before.
    const stale = await tool("click", { pageId: plain, uid: uidOf(before, "button", "Click me") });
    expect(stale.isError && /STALE_UID|PAGE_CHANGED/.test(stale.text), stale.text);
    const after = await snap(plain);
    has({ text: after }, 'button "Click me"');
    has(fine(await tool("click", { pageId: plain, uid: uidOf(after, "button", "Click me") })), "Clicked");
    fine(await tool("navigate_page", { pageId: kept, type: "reload" }));
    has({ text: await snap(kept) }, "user:kept-secret");
    const lines = fine(await tool("list_pages")).text.split("\n").filter(line => line.startsWith(`${kept}: `) || line.startsWith(`${plain}: `));
    expect(lines.length === 2 && !lines.some(line => line.includes("reloaded after")), `the reload note stayed after the page was read: ${lines.join(" | ")}`);
    const fresh = await open("/");
    expect(fresh > Math.max(kept, plain), `a new page reused an id: ${fresh}`);
    for (const page of [kept, plain, fresh]) await tool("close_page", { pageId: page });
  });

  // ── the end ─────────────────────────────────────────────────────────────
  await check("close_page closes; nothing is left behind", async () => {
    const pages = fine(await tool("list_pages")).text;
    for (const match of pages.matchAll(/^(\d+): /gm)) fine(await tool("close_page", { pageId: Number(match[1]) }));
    has(fine(await tool("list_pages")), "(none");
  });
} finally {
  const status = await admin.call("status").catch(() => null);
  admin.close();
  await agent.close().catch(() => {});
  if (!flags.keep) await stop({ home, force: true }).catch(error => console.log("stop failed:", error.message));
  await proxy.close();
  await fixture.close();
  const failed = results.filter(item => !item.ok);
  const summary = { ok: failed.length === 0 && results.length > 0, passed: results.length - failed.length, failed: failed.length, mode, startMs,
    browser: launch.endpoint.app, transport: launch.endpoint.transport, headless: launch.endpoint.headless,
    host: { platform: platform(), release: release(), cpus: cpus().length, memoryGiB: Math.round(totalmem() / 2 ** 30), node: process.version },
    metrics: metricsBeforeRestart ?? status?.metrics ?? null, results };
  if (flags.out) { mkdirSync(dirname(resolvePath(flags.out)), { recursive: true }); writeFileSync(flags.out, JSON.stringify(summary, null, 2) + "\n"); }
  if (summary.metrics) {
    console.log("\nmethod                     calls  errors   p50    p95    max (ms)");
    for (const row of summary.metrics.slice(0, 14)) console.log(`${row.method.padEnd(26)} ${String(row.calls).padStart(5)} ${String(row.errors).padStart(7)} ${String(row.p50).padStart(5)} ${String(row.p95).padStart(6)} ${String(row.max).padStart(6)}`);
  }
  console.log(`\n${summary.ok ? "PASS" : "FAIL"}: ${summary.passed} passed, ${summary.failed} failed (${mode}, ${launch.endpoint.transport}, ${platform()})`);
  if (!flags.keep && !flags.home) { try { rmSync(home, { recursive: true, force: true }); } catch {} }
  process.exit(summary.ok ? 0 : 1);
}
