// Regression test: how the Target adapter handles the loss of its tab's content
// process (idle after a load, during a navigation, around back/forward) and the swap of
// the remote browser that follows. Runs the real GeckoHost.sys.mjs in a vm context with a
// synthetic window/<browser>; no Gecko, no process is started or ended.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

const source = readFileSync(new URL("../app/modules/GeckoHost.sys.mjs", import.meta.url), "utf8");

const aborted = 0x804b0002;
// xpcom/base/ErrorList.h from the pinned 161.0.1 build. The last status is
// in the URILOADER module, not NETWORK like the first three.
const redirect = 0x804b0003, retarget = 0x804b0004, cancelledOld = 0x805d0027;
const progress = { STATE_START: 1, STATE_STOP: 16, STATE_IS_NETWORK: 0x40000, LOCATION_CHANGE_SAME_DOCUMENT: 1 };
const uri = spec => ({
  spec, scheme: spec.split(":")[0],
  schemeIs(s) { return this.scheme === s; },
  equalsExceptRef(other) { return !!other && other.spec.split("#")[0] == spec.split("#")[0]; },
  equals(other) { return !!other && other.spec == spec; },
});

async function harness() {
  const events = [], completed = [], timers = [];
  const listeners = new Map();
  const browser = {
    attrs: {}, calls: [], canGoBack: true, canGoForward: true, docShellIsActive: true,
    refuseRemoteness: false,
    browsingContext: { originAttributes: {}, sessionHistory: null },
    setAttribute(k, v) { this.attrs[k] = v; },
    getAttribute(k) { return this.attrs[k] ?? null; },
    addEventListener(type, fn) { (listeners.get(type) || listeners.set(type, []).get(type)).push(fn); },
    addProgressListener() {}, removeProgressListener() {},
    loadURI(u) { this.calls.push(["loadURI", u.spec]); },
    reload() { this.calls.push(["reload"]); },
    goBack() { this.calls.push(["goBack"]); },
    goForward() { this.calls.push(["goForward"]); },
    changeRemoteness(opts) {
      this.calls.push(["changeRemoteness", opts.remoteType]);
      if (this.refuseRemoteness) {
        throw new Error("NS_ERROR_FAILURE"); // the new content process could not be set up
      }
      fire("DidChangeBrowserRemoteness", {});
    },
    blur() {}, focus() {},
  };
  function fire(type, event) {
    for (const fn of listeners.get(type) || []) fn({ type, ...event });
  }
  const win = {
    closed: false,
    addEventListener(type, fn) { if (type == "load") queueMicrotask(fn); },
    document: {
      createXULElement: () => browser,
      documentElement: { style: {}, appendChild() {} },
    },
    messageManager: { addMessageListener() {}, loadFrameScript() {} },
    resizeTo() {}, focus() {},
    windowUtils: { updateLayerTree() {} },
  };
  const Services = {
    env: { get: () => "" },
    ww: { openWindow: () => win },
    obs: { notifyObservers() {} },
    io: { newURI: uri },
    scriptSecurityManager: { getSystemPrincipal: () => "system", createNullPrincipal: () => "null" },
    appinfo: { processID: 1 },
  };
  const ChromeUtils = {
    defineESModuleGetters(lazy) {
      lazy.setTimeout = cb => (timers.push(cb), timers.length);
      lazy.clearTimeout = () => {};
      lazy.E10SUtils = { DEFAULT_REMOTE_TYPE: "web" };
    },
    generateQI: () => () => {},
  };
  const { GeckoHost: host, Target } = vm.runInNewContext(
    source.replace("export const GeckoHost =", "const GeckoHost =") + "\n({GeckoHost, Target})",
    { ChromeUtils, Services,
      Cr: { NS_OK: 0, NS_BINDING_ABORTED: aborted, NS_BINDING_REDIRECTED: redirect,
        NS_BINDING_RETARGETED: retarget, NS_BINDING_CANCELLED_OLD_LOAD: cancelledOld },
      Ci: { nsIWebProgress: {}, nsIWebProgressListener: progress, nsIChannel: {} },
      Components: { isSuccessCode: c => c === 0 }, queueMicrotask });
  host.emit = e => events.push({ ...e });
  host.completed = (id, ok, reason) => completed.push([id, ok, reason]);
  host.closeDialogs = () => {};
  host.setScale = () => {};
  const t = new Target(host);
  await t.open();
  t.id = 5;
  t.gen = 3; // a committed document
  host.targets.set(5, t);
  t.address = uri("https://example.test/page");
  return { t, browser, fire, events, completed, timers };
}

const crashes = events => events.filter(e => e.event == "content_crash").length;
const cmd = (id, nav) => ({ id, nav, cause: "user" });

test("first document loss keeps only the user's original URL for a manual reload", async () => {
  for (const cause of ["user", "restore", "agent"]) {
    const { t, browser, fire, completed } = await harness();
    t.address = null;
    t.gen = 1;
    const url = "https://first.test/start";
    t.load({ id: 8, nav: 1, cause }, url);
    fire("oop-browser-crashed", { isTopFrame: true });
    assert.deepEqual(completed, [[8, false, "content_crash"]]);
    assert.deepEqual(browser.calls, [["loadURI", url]]);
    assert.equal(t.address, null);
    t.reload(cmd(9, 2));
    assert.deepEqual(browser.calls.at(-1), ["loadURI", cause === "user" ? url : "about:blank"]);
  }
});

test("missing initial loader and a refused replacement leave one recoverable, uncommitted tab", async () => {
  const { t, browser, fire, events, completed } = await harness();
  t.address = null;
  t.gen = 1;
  browser.isCrashed = true;
  const url = "https://first.test/";
  t.load(cmd(24, 1), url);
  assert.deepEqual(completed, [[24, false, "no_parent_channel"]]);
  assert.deepEqual(browser.calls, []);
  assert.equal(t.crashed, true);
  assert.equal(t.firstRetry, url);
  fire("oop-browser-crashed", { isTopFrame: true });
  t.reload(cmd(25, 2));
  assert.equal(t.crashed, true);
  assert.deepEqual(completed.at(-1), [25, false, "no_parent_channel"]);
  browser.refuseRemoteness = true;
  const updated = "https://next.test/";
  t.load(cmd(26, 3), updated);
  assert.deepEqual(completed.at(-1), [26, false, "no_parent_channel"]);
  assert.equal(t.firstRetry, updated);
  assert.equal(t.address, null);
  assert.equal(t.gen, 1);
  assert.equal(t.loading, false);
  assert.equal(crashes(events), 1);
  assert.equal(browser.calls.filter(([op]) => op === "loadURI").length, 0);
  browser.refuseRemoteness = browser.isCrashed = false;
  t.reload(cmd(27, 4));
  assert.equal(t.crashed, false);
  assert.deepEqual(browser.calls.filter(([op]) => op === "loadURI"), [["loadURI", updated]]);
  assert.equal(t.navigation.id, 27);
  assert.equal(completed.length, 3);
});

test("missing initial loader never offers an automatic or agent load as the user's retry", async () => {
  for (const cause of ["restore", "agent"]) {
    const { t, browser, completed } = await harness();
    t.address = null;
    t.gen = 1;
    browser.isCrashed = true;
    t.load({ id: 33, nav: 1, cause }, "https://other.test/");
    assert.deepEqual(completed, [[33, false, "no_parent_channel"]]);
    assert.equal(t.firstRetry, null);
    assert.deepEqual(browser.calls, []);
  }
});

test("after a loss neither an old frame nor queued input can activate a replacement", async () => {
  const { t, fire, events } = await harness();
  const acks = [];
  t.host.surfaceSend = (_, bytes) => acks.push(bytes[16]);
  t.deliver = () => 1;
  t.documentWindowId = 99;
  t.presented = true;
  function key(seq) {
    const words = [seq, t.gen];
    t.input(0, { u64: () => words.shift() });
  }
  key(1);
  fire("oop-browser-crashed", { isTopFrame: true });
  fire("oop-browser-buildid-mismatch", { isTopFrame: true });
  key(2);
  t.reload(cmd(33, 6));
  t.onPresented(t.gen);
  key(3);
  assert.deepEqual(acks, [1, 2, 2]);
  assert.equal(crashes(events), 1);
  assert.equal(events.some(e => e.event === "first_paint"), false);
  assert.equal(t.address.spec, "https://example.test/page");
});

test("idle after load: the tab reports the loss once, keeps its address, starts nothing by itself", async () => {
  const { t, browser, fire, events, completed } = await harness();
  fire("oop-browser-crashed", { isTopFrame: true });
  assert.equal(crashes(events), 1);
  assert.equal(t.crashed, true);
  assert.equal(t.address.spec, "https://example.test/page");
  assert.deepEqual(browser.calls, []); // no silent retry
  assert.deepEqual(completed, []);
  // The shell's reload: a new content process, then the kept address, exactly once.
  t.reload(cmd(11, 1));
  assert.deepEqual(browser.calls, [["changeRemoteness", "web"], ["loadURI", "https://example.test/page"]]);
  assert.equal(t.crashed, false);
});

test("a subframe's process loss is not the tab's", async () => {
  const { t, fire, events } = await harness();
  fire("oop-browser-crashed", { isTopFrame: false });
  assert.equal(crashes(events), 0);
  assert.equal(t.crashed, false);
});

test("during a navigation: the command is answered content_crash once, nothing is reloaded", async () => {
  const { t, browser, fire, events, completed } = await harness();
  t.load(cmd(21, 2), "https://other.test/");
  assert.deepEqual(browser.calls, [["loadURI", "https://other.test/"]]);
  fire("oop-browser-crashed", { isTopFrame: true });
  assert.deepEqual(completed, [[21, false, "content_crash"]]);
  assert.equal(crashes(events), 1);
  assert.equal(t.address.spec, "https://example.test/page"); // the committed address, not the asked one
  assert.equal(browser.calls.length, 1);
});

test("a content process lost after Gecko's files changed (buildid mismatch) is a crash too", async () => {
  // nsFrameLoader::MaybeNotifyCrashed names the event oop-browser-buildid-mismatch then;
  // Firefox's Tabbrowser and SessionStore handle it exactly like oop-browser-crashed.
  const { t, browser, fire, events, completed } = await harness();
  t.load(cmd(31, 3), "https://other.test/");
  fire("oop-browser-buildid-mismatch", { isTopFrame: true });
  assert.equal(crashes(events), 1, "the shell is told the tab's process is gone");
  assert.deepEqual(completed, [[31, false, "content_crash"]], "the command is not left to its deadline");
  assert.equal(t.crashed, true);
  // Back/forward and reload must not drive a browser without a content process.
  t.stepHistory("back");
  t.reload(cmd(32, 4));
  assert.deepEqual(browser.calls.slice(1),
    [["changeRemoteness", "web"], ["loadURI", "https://example.test/page"]]);
});

test("back/forward after a loss do nothing until the tab has a process again", async () => {
  const { t, browser, fire } = await harness();
  fire("oop-browser-crashed", { isTopFrame: true });
  t.stepHistory("back");
  t.stepHistory("forward");
  assert.deepEqual(browser.calls, []);
});

test("a refused remote-browser swap keeps the tab lost: the next reload loads its address again", async () => {
  const { t, browser, fire, events, completed } = await harness();
  fire("oop-browser-crashed", { isTopFrame: true });
  browser.refuseRemoteness = true;
  t.reload(cmd(41, 5));
  assert.deepEqual(completed, [[41, false, "navigation_refused"]]);
  assert.equal(t.crashed, true, "no content process was set up");
  assert.equal(t.historyBounds(), null, "no history bounds of a browser without a process");
  browser.refuseRemoteness = false;
  browser.calls.length = 0;
  t.reload(cmd(42, 6));
  assert.deepEqual(browser.calls, [["changeRemoteness", "web"], ["loadURI", "https://example.test/page"]],
    "not browser.reload() on a browser without a process");
  assert.equal(crashes(events), 1);
});

const noParent = 0x804b004f;
function requested(t, url, status = noParent) {
  const request = {
    URI: uri(url), originalURI: uri(url), status,
    pending: status === 0,
    isPending() { return this.pending; },
    QueryInterface() { return this; },
    loadInfo: { triggeringPrincipal: { equals: other => other === "system" } },
  };
  t.loadOpened(request);
  return request;
}

test("a missing replacement channel answers only its own load, once, without reloading", async () => {
  const { t, browser, completed, events } = await harness();
  const url = "https://new.test/switch";
  t.load(cmd(50, 5), url);
  const old = requested(t, url);
  t.load(cmd(51, 6), url);
  const current = requested(t, url);
  t.loadStopped(old);
  assert.equal(t.navigation.id, 51);
  t.loadStopped(current);
  t.loadStopped(current);
  assert.deepEqual(completed, [[50, false, "superseded"], [51, false, "no_parent_channel"]]);
  assert.equal(t.navigation, null);
  assert.equal(t.address.spec, "https://example.test/page");
  assert.equal(t.crashed, false);
  assert.equal(t.leaving, false);
  assert.equal(t.loading, false);
  assert.equal(crashes(events), 0);
  assert.deepEqual(browser.calls, [["loadURI", url], ["loadURI", url]]);
});

test("successful, ordinary failed, redirected and committed channels keep their normal completion path", async () => {
  for (const [status, committed] of [[0, false], [0x80004005, false], [0x804b0003, false], [noParent, true]]) {
    const { t, completed } = await harness();
    const url = "https://fresh.test/";
    t.load(cmd(55, 9), url);
    const channel = requested(t, url, status);
    t.navigation.load.committed = committed;
    t.loadStopped(channel);
    assert.deepEqual(completed, []);
    assert.equal(t.navigation.id, 55);
  }
});

const stop = (t, ch, status) => t.onStateChange({ isTopLevel: true }, ch, progress.STATE_STOP | progress.STATE_IS_NETWORK, status);
const start = (t, ch) => t.onStateChange({ isTopLevel: true }, ch, progress.STATE_START | progress.STATE_IS_NETWORK, 0);

for (const opened of [false, true]) {
  test(`late cancellation at the same address keeps the replacement alive, parent channel open=${opened}`, async () => {
    for (const status of [cancelledOld, aborted, redirect, retarget]) {
      const { t, browser, events, completed } = await harness();
      const url = "https://same.test/again";
      t.load(cmd(81, 8), url);
      const old = requested(t, url, 0);
      start(t, old);
      t.load(cmd(82, 9), url);
      let next = opened ? requested(t, url, 0) : null;
      // The content-side START can name either load. Its URI is not an identity.
      start(t, old);
      old.pending = false;
      old.status = status;
      t.loadStopped(old);
      stop(t, old, status);
      assert.deepEqual(completed, [[81, false, "superseded"]]);
      assert.equal(t.navigation?.id, 82);
      assert.equal(t.failedLoad, null);
      assert.equal(t.failed, null);
      assert.deepEqual(events.filter(e => e.event === "nav_fail").map(e => [e.nav, e.cancelled]), [[0, true]]);
      next ??= requested(t, url, 0);
      assert.equal(t.navigation.load.tail, next);
      next.pending = false;
      next.status = noParent;
      t.loadStopped(next);
      assert.deepEqual(completed, [[81, false, "superseded"], [82, false, "no_parent_channel"]]);
      assert.deepEqual(browser.calls, [["loadURI", url], ["loadURI", url]]);
    }
  });
}

test("a real failure before the parent channel opens still ends its own command", async () => {
  const { t, events, completed } = await harness();
  const url = "https://same.test/refused";
  t.load(cmd(83, 10), url);
  const request = { URI: uri(url), QueryInterface() { return this; } };
  start(t, request);
  stop(t, request, 0x804b000d);
  assert.deepEqual(completed, [[83, false, "load_error"]]);
  assert.deepEqual(events.filter(e => e.event === "nav_fail").map(e => [e.nav, e.cancelled]), [[10, false]]);
});

async function failedFromLoaded() {
  const h = await harness();
  const { t, fire, browser } = h;
  browser.canGoForward = false;
  t.load(cmd(70, 4), "https://other.test/x");
  assert.equal(t.leaving, true);
  const ch = requested(t, "https://other.test/x", 0);
  t.loading = true; // the old document's network STATE_START
  fire("DidChangeBrowserRemoteness"); // process switch: old listener disconnected
  ch.status = noParent; ch.pending = false;
  t.loadStopped(ch);
  return { ...h, ch };
}

test("loadStopped answers only the owning command with no_parent_channel; the old document stays", async () => {
  const { t, browser, events, completed, ch } = await failedFromLoaded();
  assert.deepEqual(completed, [[70, false, "no_parent_channel"]]);
  assert.equal(t.navigation, null);
  assert.equal(t.gen, 3, "old generation kept: nothing committed");
  assert.equal(t.address.spec, "https://example.test/page", "committed address kept, not the asked one");
  assert.equal(t.loading, false, "busy cleared");
  assert.equal(t.leaving, false, "dialogs of the kept document are allowed again");
  assert.equal(t.crashed, false);
  assert.equal(t.errorOf, null);
  assert.equal(t.firstRetry, null, "no first-page recovery from a loaded tab");
  assert.equal(t.failedLoad?.spec, "https://other.test/x");
  assert.equal(events.some(e => e.event == "commit" || e.event == "content_crash"), false);
  // Repeat/late stop of the same channel does nothing more.
  t.loadStopped(ch);
  t.reconsider(true);
  assert.equal(completed.length, 1);
  assert.deepEqual(browser.calls, [["loadURI", "https://other.test/x"]], "no auto-refresh, no retry");
});

test("back/forward still follow the kept document's session history", async () => {
  const { t, browser } = await failedFromLoaded();
  assert.deepEqual({ ...t.historyBounds() }, { back: true, forward: false });
  t.stepHistory("forward");
  t.stepHistory("back");
  assert.deepEqual(browser.calls.slice(1), [["goBack"]]);
});

test("a user reload reloads the kept document, not the failed other site", async () => {
  const { t, browser } = await failedFromLoaded();
  t.reload(cmd(71, 5));
  assert.deepEqual(browser.calls.slice(1), [["reload"]]);
  assert.equal(t.navigation.id, 71);
});

test("no old callback (stop-request, STATE_STOP, deadline, remoteness) fails the next user navigation", async () => {
  const { t, browser, fire, events, completed, timers, ch } = await failedFromLoaded();
  const oldDeadline = timers.at(-1);
  t.load(cmd(72, 6), "https://third.test/y");
  const next = requested(t, "https://third.test/y", 0);
  assert.equal(t.navigation.load.tail, next);
  t.loadStopped(ch);                 // late stop-request of the failed channel
  stop(t, ch, noParent);            // late content-side STATE_STOP of the failed load
  stop(t, ch, aborted);
  oldDeadline();                     // the failed command's deadline timer
  fire("DidChangeBrowserRemoteness"); // late frame swap: new channel still pending → nothing lost
  assert.deepEqual(completed, [[70, false, "no_parent_channel"]]);
  assert.equal(t.navigation?.id, 72);
  assert.equal(t.navigation.load.tail, next);
  assert.deepEqual(events.filter(e => e.event == "nav_fail").map(e => e.nav), [0, 0],
    "stale failures are reported as the page's (nav 0), never as the new command's");
  assert.deepEqual(browser.calls, [["loadURI", "https://other.test/x"], ["loadURI", "https://third.test/y"]]);
  // The new navigation still completes through its own channel only.
  next.status = noParent; next.pending = false;
  t.loadStopped(next);
  assert.deepEqual(completed.at(-1), [72, false, "no_parent_channel"]);
});

test("a cancelled (aborted) channel from a loaded page is not treated as no_parent_channel", async () => {
  const { t, completed } = await harness();
  t.load(cmd(80, 7), "https://other.test/z");
  const ch = requested(t, "https://other.test/z", 0);
  ch.status = aborted; ch.pending = false;
  t.loadStopped(ch);
  assert.deepEqual(completed, []);
  assert.equal(t.navigation.id, 80);
  assert.equal(t.failedLoad, null);
});
