// Second document after a cross-site remoteness change (Alice -> Carol in one tab).
// Runs the host's own Target.open() wiring and its own FRAME_SCRIPT against fakes:
// the window message manager with a delayed frame script, a <browser> whose frame
// loader, BrowsingContext and current WindowGlobal are replaced by the switch
// (bfcache-in-parent keeps Alice's loader alive), per-process frame-script instances,
// and the window's MozAfterPaint. No browser, profile, network or engine is started.
// GECKO_HOST_SOURCE overrides the module path (read only).
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

const SOURCE = process.env.GECKO_HOST_SOURCE ||
  new URL("../app/modules/GeckoHost.sys.mjs", import.meta.url);
const source = readFileSync(SOURCE, "utf8");

class Events {
  constructor() { this.listeners = new Map(); }
  addEventListener(name, fn, options) {
    const list = this.listeners.get(name) || [];
    list.push({ fn, once: !!options?.once });
    this.listeners.set(name, list);
  }
  dispatch(name, event = {}) {
    const list = this.listeners.get(name) || [];
    this.listeners.set(name, list.filter(l => !l.once));
    for (const l of list) l.fn(event);
  }
}

function harness() {
  const events = [], surfaces = [], timers = new Map();
  let serial = 0;
  const ChromeUtils = {
    defineESModuleGetters(lazy) {
      lazy.setTimeout = (cb, ms) => { timers.set(++serial, { cb, ms }); return serial; };
      lazy.clearTimeout = id => timers.delete(id);
      lazy.E10SUtils = { DEFAULT_REMOTE_TYPE: "web" };
    },
    generateQI: () => () => {},
  };
  const Ci = {
    nsIWebProgressListener: { LOCATION_CHANGE_SAME_DOCUMENT: 1, LOCATION_CHANGE_ERROR_PAGE: 4, STATE_START: 1 },
    nsIWebProgress: { NOTIFY_STATE_NETWORK: 1, NOTIFY_LOCATION: 2, NOTIFY_SECURITY: 4, NOTIFY_STATE_DOCUMENT: 8 },
  };

  // The chrome window: its message manager keeps delayed frame scripts for every
  // frame loader that attaches later (nsFrameMessageManager::LoadPendingScripts).
  const mm = { listeners: {}, delayed: [],
    addMessageListener(name, fn) { (this.listeners[name] ||= []).push(fn); },
    loadFrameScript(url, delayed) { assert.equal(delayed, true); this.delayed.push(url); },
  };
  let browser = null;
  const win = Object.assign(new Events(), {
    messageManager: mm,
    windowUtils: { lastTransactionId: 10, isMozAfterPaintPending: true, updates: 0, updateLayerTree() { this.updates++; } },
    resizeTo() {}, close() { this.closed = true; },
    document: {
      documentElement: { style: {}, appendChild(el) { attach(el); } },
      createXULElement(tag) {
        assert.equal(tag, "browser");
        browser = Object.assign(new Events(), {
          attrs: {}, docShellIsActive: true, canGoBack: false, canGoForward: false,
          setAttribute(k, v) { this.attrs[k] = v; }, getAttribute(k) { return this.attrs[k] ?? null; },
          // browser.webProgress is browsingContext.webProgress: a replaced context has its own.
          addProgressListener(l) { this.browsingContext.webProgress.listeners.add(l); },
          removeProgressListener(l) {
            if (!this.browsingContext.webProgress.listeners.delete(l)) throw new Error("not registered");
          },
        });
        return browser;
      },
    },
  });
  const Services = {
    env: { get: () => "" },
    ww: { openWindow() { queueMicrotask(() => win.dispatch("load")); return win; } },
    obs: { notifyObservers(w, topic, data) {
      assert.equal(topic, "gecko-host-surface-target");
      surfaces.push(data.split(" ").map(Number));
    } },
  };
  const { GeckoHost: host, Target, FRAME_SCRIPT, WINDOW_PAINT_NUDGE_MS } =
    vm.runInNewContext(source.replace("export const GeckoHost =", "const GeckoHost =") +
      "\n({GeckoHost, Target, FRAME_SCRIPT, WINDOW_PAINT_NUDGE_MS})",
      { ChromeUtils, Services, Cr: {}, Ci, Components: { isSuccessCode: s => s >= 0 } });
  host.emit = e => events.push({ ...e });
  host.setScale = () => {};
  host.closeDialogs = () => {};
  const script = decodeURIComponent(FRAME_SCRIPT.slice(FRAME_SCRIPT.indexOf(",") + 1));

  // One frame loader in one content process: its own frame-script instance.
  function attach() {
    const loader = { process: null };
    const bc = { webProgress: { listeners: new Set() }, currentWindowGlobal: null };
    const observers = [], listeners = {};
    const content = { document: null, windowGlobalChild: null, windowUtils: { lastTransactionId: 0 } };
    for (const url of mm.delayed) {
      assert.equal(url, FRAME_SCRIPT);
      vm.runInNewContext(script, {
        content, ChromeUtils, Ci, Components: { results: {} },
        Cc: { "@mozilla.org/observer-service;1": { getService: () => ({
          addObserver(o, topic) { assert.equal(topic, "before-first-paint"); observers.push(o); },
        }) } },
        docShell: { QueryInterface: () => ({ getInterface: () => ({ addProgressListener() {} }) }) },
        addEventListener(name, fn) { listeners[name] = fn; },
        sendAsyncMessage(name, data) {
          for (const fn of mm.listeners[name] || []) fn({ target: browser, targetFrameLoader: loader, data });
        },
      });
    }
    browser.frameLoader = loader;
    browser.browsingContext = bc;
    return loader.process = {
      loader, bc,
      // A document is created; the parent's WindowGlobalParent::Init makes it current.
      create(id) {
        content.document = { id };
        content.windowGlobalChild = { innerWindowId: id };
        bc.currentWindowGlobal = { innerWindowId: id };
      },
      drawn() { for (const o of observers) o.observe(content.document); },
      paint(tx) { content.windowUtils.lastTransactionId = tx; listeners.MozAfterPaint({ target: content, transactionId: tx }); },
      pagehide() { listeners.pagehide({ target: content.document }); },
    };
  }

  // CanonicalBrowsingContext::PendingRemotenessChange::FinishTopContent, as the
  // <browser> sees it: Will..., a new frame loader (and BrowsingContext), Did...
  function changeRemoteness() {
    browser.dispatch("WillChangeBrowserRemoteness");
    const p = attach();
    browser.dispatch("DidChangeBrowserRemoteness");
    return p;
  }
  function locationChange(spec) {
    const location = { spec, schemeIs: s => spec.startsWith(s + ":") };
    const listeners = browser.browsingContext.webProgress.listeners;
    assert.equal(listeners.size, 1, "the host listens to the current BrowsingContext's progress");
    for (const l of listeners) l.onLocationChange({ isTopLevel: true }, null, location, 0);
  }
  const windowPaint = tx => { win.windowUtils.lastTransactionId = tx; win.dispatch("MozAfterPaint", { target: win, transactionId: tx }); };
  function tick() {
    for (const [id, t] of [...timers]) if (timers.delete(id)) t.cb();
  }
  return { host, Target, win, mm, get browser() { return browser; }, attach, changeRemoteness, locationChange,
    windowPaint, tick, events, surfaces, WINDOW_PAINT_NUDGE_MS };
}

async function openTarget(h) {
  const t = new h.Target(h.host);
  await t.open();
  t.id = 1;
  h.host.targets.set(1, t);
  t.config.seq = 1;
  // Address and security checks are outside this test: every commit is the tab's own.
  t.addressOwner = () => "own";
  t.hasWebOrigin = () => true;
  t.security = () => ({ state: "insecure" });
  return t;
}

// Inner window ids carry the content process in their high bits (GenerateProcessSpecificId).
const ALICE = 2 ** 33 + 7, CAROL = 2 ** 34 + 3;

for (const order of ["window-paint-after-report", "window-paint-before-report"]) {
  test(`second site in the same tab reaches first_paint after a remoteness change (${order})`, async () => {
    const h = harness();
    const t = await openTarget(h);
    const blank = h.browser.frameLoader.process;
    blank.create(1);

    // Alice: process switch from the initial "web" process.
    const alice = h.changeRemoteness();
    alice.create(ALICE);
    h.locationChange("https://alice.test/");
    assert.equal(t.gen, 2);
    alice.drawn(); alice.paint(4);
    assert.equal(t.documentPainted, true);
    h.windowPaint(11);
    assert.equal(t.painted, true);
    t.onPresented(2);

    // Carol: Alice goes to the bfcache (its loader and frame script stay alive in its
    // process), a new loader + BrowsingContext in Carol's process takes the browser.
    alice.pagehide();
    const carol = h.changeRemoteness();
    assert.notEqual(carol.loader, alice.loader);
    assert.notEqual(carol.bc, alice.bc);
    carol.create(CAROL);
    h.locationChange("https://carol.test/");
    assert.equal(t.gen, 3);
    assert.deepEqual(h.surfaces.at(-1).slice(0, 2).concat(h.surfaces.at(-1).slice(7)), [1, 3, 1, CAROL]);

    alice.paint(5); // late composite in Alice's process: not Carol's paint
    assert.equal(t.documentPainted, false);
    carol.paint(1); // suppressed paint before Carol is drawn
    assert.equal(t.documentPainted, false);

    if (order === "window-paint-before-report") {
      // ReadyToReplaceRetainedPaint dropped Alice's retained layers already.
      h.windowPaint(12);
      h.win.windowUtils.isMozAfterPaintPending = false;
    }
    carol.drawn(); carol.paint(2);
    assert.equal(t.documentPainted, true, "Carol's report reached the parent through the window message manager");
    if (order === "window-paint-after-report") {
      assert.equal(t.painted, false);
      h.windowPaint(13);
    }
    assert.equal(t.painted, true);
    assert.deepEqual(h.surfaces.at(-1).slice(0, 2).concat(h.surfaces.at(-1).slice(7)), [1, 3, 0, CAROL]);
    t.onPresented(3);
    assert.deepEqual(h.events.filter(e => ["commit", "first_paint"].includes(e.event)).map(e => [e.event, e.gen]),
      [["commit", 2], ["first_paint", 2], ["commit", 3], ["first_paint", 3]]);
    t.cancelPaintTimer();
  });
}
