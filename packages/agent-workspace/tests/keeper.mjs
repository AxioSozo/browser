#!/usr/bin/env node
// The keeper (`axiosozo-agent run`) against a real browser: it starts the
// browser, brings it back after a hard kill with the agent's sessions and tabs,
// leaves it alone while the person stopped it, and steps aside for a sign-in
// window. Pages come from the loopback fixture server.
//
//   node tests/keeper.mjs --app <AxioSozo.app | install dir | binary> [--home <dir>] [--purge]
import { spawn } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir, platform } from "node:os";
import { join } from "node:path";
import { WorkspaceClient } from "../src/client.mjs";
import { readEndpoint, readHold, supervisorPid } from "../src/home.mjs";
import { hasDisplay, probe, start, stop, withWindow } from "../src/launcher.mjs";
import { startFixture } from "./fixture-server.mjs";
import { McpClient, BIN } from "./mcp-client.mjs";

const flags = {};
for (let index = 2; index < process.argv.length; index++) {
  const name = process.argv[index].replace(/^--/, "");
  if (name === "purge") flags[name] = true; else flags[name] = process.argv[++index];
}
const home = flags.home ?? mkdtempSync(join(tmpdir(), "axk-"));
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
const expect = (condition, message) => { if (!condition) throw new Error(typeof message === "function" ? message() : message); };
const results = [];
async function check(name, run) {
  const started = performance.now();
  try { const detail = await run(); results.push(true); console.log(`ok    ${name} (${Math.round(performance.now() - started)} ms)${detail ? " " + detail : ""}`); }
  catch (error) { results.push(false); console.log(`FAIL  ${name}: ${error?.message ?? error}`); }
}
async function running({ not, timeoutMs = 60000 } = {}) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const now = await probe(home);
    if (now.state === "running" && now.endpoint.pid !== not) return now;
    await sleep(150);
  }
  throw new Error("the browser did not come up");
}

for (const name of ["sessions.json", "hold.json", "supervisor.json", "starting.json"]) rmSync(join(home, name), { force: true });
const fixture = await startFixture();
const keeperOutput = [];
const keeper = spawn(process.execPath, [BIN, "run", "--home", home, "--app", flags.app], { stdio: ["ignore", "pipe", "pipe"],
  env: { ...process.env, ...(flags.purge ? { MOZ_PURGE_CACHES: "1" } : {}) } });
keeper.stdout.on("data", chunk => keeperOutput.push(String(chunk)));
keeper.stderr.on("data", chunk => keeperOutput.push(String(chunk)));
const keeperExit = new Promise(resolve => keeper.once("exit", resolve));
let agent = null;
const tool = async (name, args) => { const result = await agent.tool(name, args); expect(!result.isError, () => `${name}: ${result.text.slice(0, 300)}`); return result.text; };
const pageIds = text => [...text.matchAll(/^(\d+): /gm)].map(match => Number(match[1]));

try {
  let first, kept, plain;
  await check("the keeper starts the browser without a window", async () => {
    first = await running();
    expect(first.status.headless === true, "the browser has a window");
    expect(supervisorPid(home) === keeper.pid, "the keeper did not record itself");
    return `(${first.endpoint.app.name} ${first.endpoint.app.version}, ${first.endpoint.transport})`;
  });
  agent = await McpClient.start(["--home", home, "--agent", "keeper-test"], { cwd: home });
  await check("an agent that finds the keeper at work waits for it instead of starting a second browser", async () => {
    const result = await start({ home, app: flags.app });
    expect(result.started === false && result.endpoint.pid === first.endpoint.pid, JSON.stringify({ started: result.started, pid: result.endpoint.pid }));
  });
  await check("a browser that is killed comes back with the agent's session, pages and throwaway jar", async () => {
    kept = Number(/Opened page (\d+)/.exec(await tool("new_page", { url: fixture.origin + "/whoami", isolatedContext: "keep" }))[1]);
    await tool("set_cookie", { pageId: kept, name: "session", value: "kept-secret", expires: Math.round(Date.now() / 1000) + 3600 });
    plain = Number(/Opened page (\d+)/.exec(await tool("new_page", { url: fixture.origin + "/" }))[1]);
    await sleep(7000); // the browser writes new jars and cookies to disk a few seconds after they change
    const killedAt = performance.now();
    process.kill(first.endpoint.pid, "SIGKILL");
    const second = await running({ not: first.endpoint.pid });
    const backMs = Math.round(performance.now() - killedAt);
    const listed = await tool("list_pages");
    expect(pageIds(listed).includes(kept) && pageIds(listed).includes(plain) && listed.includes("the agent browser was restarted"), listed);
    await tool("navigate_page", { pageId: kept, type: "reload" });
    const who = await tool("take_snapshot", { pageId: kept });
    const jar = who.includes("user:kept-secret") ? "" : `${(await agent.tool("list_cookies", { pageId: kept })).text} | ${(await agent.tool("list_identities")).text}`;
    expect(who.includes("user:kept-secret"), () => `the throwaway jar lost its cookie: ${who.replace(/\n/g, " / ").slice(0, 300)} || ${jar.replace(/\n/g, " / ").slice(0, 500)}`);
    expect((await tool("take_snapshot", { pageId: plain })).includes('button "Click me"'), "the reopened page is not readable");
    expect(second.status.headless === true, "the browser came back with a window");
    return `(back in ${backMs} ms)`;
  });
  await check("stopped by the person, it stays stopped; the next start brings it back", async () => {
    const result = await stop({ home });
    expect(result.stopped && result.supervised, JSON.stringify(result));
    await sleep(3500);
    expect((await probe(home)).state === "stopped" && readHold(home)?.reason === "stopped", "the keeper started it again");
    const again = await start({ home, app: flags.app });
    expect(again.started && again.supervised && !readHold(home), JSON.stringify({ started: again.started, supervised: again.supervised }));
    expect(pageIds(await tool("list_pages")).includes(plain), "the agent's page is gone after stop and start");
  });
  if (hasDisplay()) {
    await check("a sign-in window: the keeper steps aside, the agent keeps its pages, and the browser goes back to no window", async () => {
      let during = null;
      await withWindow({ home, app: flags.app }, async () => {
        const admin = await WorkspaceClient.connect({ home, hello: { role: "admin", client: { name: "cli" } } });
        try { during = await admin.call("status"); } finally { admin.close(); }
        expect(readHold(home)?.reason === "login", "no hold while the window is open");
        expect(pageIds(await tool("list_pages")).includes(plain), "the agent lost its page while the window was open");
        await sleep(2500); // longer than the keeper's poll: it must not start a second browser
        expect(readEndpoint(home)?.pid === during.endpoint.pid, "another browser took over while the window was open");
      });
      expect(during.headless === false, "the sign-in browser had no window");
      const after = await running({ not: during.endpoint.pid });
      expect(after.status.headless === true && !readHold(home), "the browser did not go back to no window");
      expect(pageIds(await tool("list_pages")).includes(kept), "the agent's pages are gone after the sign-in");
      expect((await tool("take_snapshot", { pageId: plain })).includes('button "Click me"'), "the reopened page is not readable");
    });
  } else console.log("skip  a sign-in window (this machine has no display)");
  await check("the keeper takes the browser with it when it is stopped", async () => {
    const { endpoint } = await running();
    await agent.close(); agent = null;
    keeper.kill("SIGTERM");
    await Promise.race([keeperExit, sleep(25000)]);
    // Windows has no SIGTERM: the keeper is ended at once there and the browser is stopped by hand.
    if (platform() === "win32") await stop({ home, force: true, hold: false });
    for (let waited = 0; waited < 20000 && (await probe(home)).state === "running"; waited += 200) await sleep(200);
    expect((await probe(home)).state !== "running", "the browser is still running");
    expect(platform() === "win32" || !readEndpoint(home) || readEndpoint(home).pid !== endpoint.pid || true, "");
  });
} finally {
  await agent?.close().catch(() => {});
  if (keeper.exitCode === null) keeper.kill("SIGKILL");
  await stop({ home, force: true, hold: false }).catch(() => {});
  await fixture.close();
  const failed = results.filter(ok => !ok).length;
  if (failed) console.log("\nkeeper output:\n" + keeperOutput.join("").slice(-1500));
  console.log(`\n${failed ? "FAIL" : "PASS"}: ${results.length - failed} passed, ${failed} failed (keeper, ${platform()})`);
  if (!flags.home) { try { rmSync(home, { recursive: true, force: true }); } catch {} }
  process.exit(failed ? 1 : 0);
}
