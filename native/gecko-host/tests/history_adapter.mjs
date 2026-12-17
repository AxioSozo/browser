// Offline tests of the shipped dispatcher and Target methods. No Gecko process.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

const source = readFileSync(new URL("../app/modules/GeckoHost.sys.mjs", import.meta.url), "utf8");
function makeHost() {
  const events = [], errors = [], timers = [];
  const { GeckoHost: host, Target } = vm.runInNewContext(
    source.replace("export const GeckoHost =", "const GeckoHost =") + "\n({GeckoHost, Target})",
    {
      ChromeUtils: {
        defineESModuleGetters(lazy) {
          lazy.setTimeout = cb => timers.push(cb);
          lazy.clearTimeout = () => {};
        },
        generateQI() { return () => {}; },
      },
      Cr: {},
      Ci: { nsIWebProgressListener: { LOCATION_CHANGE_SAME_DOCUMENT: 1, STATE_STOP: 2, STATE_IS_NETWORK: 4 } },
      Components: { isSuccessCode: code => code === 0 },
    });
  host.emit = e => events.push({ ...e });
  host.protocolError = e => errors.push(e);
  function tab(id) {
    const t = new Target(host);
    t.id = id;
    t.gen = 2;
    t.browser = {
      index: 1, calls: [],
      get canGoBack() { return this.index > 0; },
      get canGoForward() { return this.index < 2; },
      goBack(...args) { assert.equal(args.length, 0); this.calls.push("back"); this.index--; },
      goForward(...args) { assert.equal(args.length, 0); this.calls.push("forward"); this.index++; },
    };
    host.targets.set(id, t);
    return t;
  }
  const go = (target, op) => host.dispatch({ cmd: "history", target, op });
  const flush = () => { while (timers.length) timers.shift()(); };
  return { tab, go, events, errors, flush };
}

test("history uses only the addressed browser, respects ends, and leaves commits to Gecko", () => {
  const { tab, go, events, errors } = makeHost();
  const a = tab(1), b = tab(2);
  go(1, "back"); go(1, "back"); go(2, "forward"); go(2, "forward"); go(1, "forward");
  assert.deepEqual(a.browser.calls, ["back", "forward"]);
  assert.deepEqual(b.browser.calls, ["forward"]);
  assert.equal(a.gen, 2);
  assert.equal(events.some(e => e.event === "commit" || e.event === "completed"), false);
  assert.deepEqual(errors, []);
});

test("refuses unknown operations and ignores closed, initial or failed targets", () => {
  const { tab, go, errors } = makeHost();
  const a = tab(1);
  go(1, "typo");
  assert.equal(errors.length, 1);
  for (const key of ["crashed", "closing", "violated"]) {
    a[key] = true; go(1, "forward"); a[key] = false;
  }
  a.gen = 1; go(1, "back"); go(99, "forward");
  assert.deepEqual(a.browser.calls, []);
});

test("same-document bounds stay on the committed generation and cannot leak across commits", () => {
  const { tab, events, flush } = makeHost();
  const a = tab(4);
  a.addressOwner = () => "own";
  a.arrivedInDocument = () => {};
  const change = isTopLevel => a.onLocationChange({ isTopLevel }, {spec:"http://alice.localhost:18080/#a"}, 1);
  change(false);
  assert.deepEqual(events, []);
  change(true);
  assert.deepEqual(events.find(e => e.event === "history_state"),
    {event:"history_state", target:4, gen:2, back:true, forward:true});
  a.browser.index = 0;
  change(true);
  a.dropCoalesced();
  a.gen++;
  a.browser.index = 2;
  a.onStateChange({isTopLevel:true}, null, 6, 0);
  flush();
  assert.deepEqual(events.filter(e => e.event === "history_state").map(e => [e.gen,e.back,e.forward]),
    [[2,true,true],[3,true,false]]);
});

test("no fabricated bounds during a remoteness transition, then reads the new document", () => {
  const { tab, go, events } = makeHost();
  const a = tab(9);
  const old = a.browser;
  a.browser = { get canGoBack() { throw Error("not attached"); } };
  go(9, "forward");
  a.reportHistory();
  assert.deepEqual(events, []);
  a.browser = old;
  a.reportHistory();
  assert.deepEqual(events, [{event:"history_state", target:9, gen:2, back:true, forward:true}]);
});

// Share the actual dispatcher, bounds and coalescing clocks with history.
function zoomHarness() {
  const { tab, events, errors, flush } = makeHost();
  function page(id, site = "a.test") {
    const t = tab(id);
    t.browser.browsingContext = { currentWindowGlobal: { innerWindowId: id * 3 } };
    t.documentWindowId = id * 3;
    t.browser.fullZoom = 1;
    t.browser.docShellIsActive = true;
    t.presented = true;
    t.address = { scheme: "https", asciiHostPort: site };
    return t;
  }
  const zoom = (t, op, gen = t.gen) => {
    t.host.dispatch({ cmd: "page_zoom", target: t.id, gen, op });
    flush();
  };
  return { page, zoom, events, errors, flush };
}

test("page zoom reads actual values and restores only the same origin in this host", () => {
  const { page, zoom, events, errors, flush } = zoomHarness();
  const a = page(1), sibling = page(2), other = page(3, "b.test"), port = page(4, "a.test:8080");
  zoom(a, "in"); zoom(a, "in");
  assert.deepEqual(errors, []);
  assert.deepEqual([a, sibling, other, port].map(t => t.browser.fullZoom), [1.25, 1.25, 1, 1]);
  assert.deepEqual(events.filter(e => e.target == 1).at(-1),
    { event: "zoom_state", target: 1, gen: 2, percent: 125 });
  a.address = { scheme: "http", asciiHostPort: "a.test" };
  a.syncZoom();
  assert.equal(a.browser.fullZoom, 1);
  a.address = { scheme: "https", asciiHostPort: "a.test" };
  a.syncZoom();
  assert.equal(a.browser.fullZoom, 1.25);
  const secondHost = zoomHarness().page(1);
  secondHost.syncZoom();
  assert.equal(secondHost.browser.fullZoom, 1);
  assert.equal(a.browser.fullZoom, 1.25);
  zoom(sibling, "reset");
  assert.equal(a.browser.fullZoom, 1);
  const old = page(5);
  old.browser.fullZoom = 1.25;
  old.syncZoom();
  flush();
  assert.equal(old.browser.fullZoom, 1);
});

test("zoom never accepts a malformed operation or generation", () => {
  const { page, zoom, events, errors } = zoomHarness();
  const a = page(1);
  for (const [op, gen] of [["in", 0], ["reset", 1.5], ["in", "2"], ["set", 2], [null, 2]]) {
    zoom(a, op, gen);
  }
  assert.deepEqual(errors, Array(5).fill("bad_page_zoom"));
  assert.deepEqual(events, []);
  assert.equal(a.browser.fullZoom, 1);
  assert.equal(a.host.pageZoom.size, 0);
});

test("a deferred zoom readback cannot cross a document commit", () => {
  const { page, flush, events } = zoomHarness();
  const a = page(1);
  a.syncZoom();
  a.stepZoom("in", 2);
  a.stepZoom("in", 2);
  assert.equal(a.browser.fullZoom, 1.25);
  a.dropCoalesced();
  a.gen++;
  a.documentWindowId = a.browser.browsingContext.currentWindowGlobal.innerWindowId = 19;
  a.address = { scheme: "https", asciiHostPort: "other.test" };
  a.syncZoom();
  flush();
  assert.deepEqual(events.filter(e => e.event == "zoom_state").map(e => [e.gen, e.percent]),
    [[2,100], [3,100]]);
  assert.equal(a.browser.fullZoom, 1);
});

test("zoom memory keeps 128 modified origins, including recently edited ones", () => {
  const { page, zoom } = zoomHarness();
  const first = page(1, "site0.test");
  zoom(first, "in");
  for (let i = 1; i < 128; i++) {
    const t = page(2, "site" + i + ".test");
    zoom(t, "out");
  }
  zoom(first, "in");
  zoom(page(2, "new.test"), "in");
  const remembered = first.host.pageZoom;
  assert.equal(remembered.size, 128);
  assert.equal(remembered.get("https://site0.test"), 125);
  assert.equal(remembered.get("https://new.test"), 110);
  assert.equal(remembered.has("https://site1.test"), false);
  zoom(first, "reset");
  assert.equal(remembered.size, 127);
  assert.equal(remembered.has("https://site0.test"), false);
});

test("only a presented, live, visible and current document accepts zoom", () => {
  const { page, zoom, errors } = zoomHarness();
  for (const [field, value] of Object.entries({
    closing: true, crashed: true, violated: true, presented: false, visible: false,
    documentWindowId: 99, navigation: {}, errorOf: {}, address: null,
  })) {
    const t = page(1);
    t[field] = value;
    zoom(t, "in");
    assert.equal(t.browser.fullZoom, 1, field);
  }
  const a = page(1);
  zoom(a, "in", 1);
  a.browser.docShellIsActive = false;
  zoom(a, "in");
  assert.deepEqual(errors, []);
  assert.equal(a.browser.fullZoom, 1);
});

test("zoom bounds, reset and readback after a refused browser write", () => {
  const { page, zoom, events } = zoomHarness();
  const a = page(1);
  for (let n = 0; n < 20; n++) zoom(a, "out");
  assert.equal(a.browser.fullZoom, 0.25);
  for (let n = 0; n < 30; n++) zoom(a, "in");
  assert.equal(a.browser.fullZoom, 5);
  zoom(a, "reset");
  Object.defineProperty(a.browser, "fullZoom", {get: () => 1, set() {}});
  zoom(a, "in");
  assert.equal(events.at(-1).percent, 100);
  const sibling = page(2);
  sibling.syncZoom();
  assert.equal(sibling.browser.fullZoom, 1);
});

test("Mac navigation keys keep Gecko key names while printable keys use the keyboard layout", () => {
  const { tab } = makeHost();
  const a = tab(1);
  const keys = [];
  a.win = { KeyboardEvent: class { constructor(_, fields) { Object.assign(this, fields); } } };
  a.textInput = () => ({ keydown(e) { keys.push([e.key, e.code]); } });
  for (const [usage, text] of [[0x4a, "\uf729"], [0x4e, "\uf72d"], [0x3e, "\uf708"], [0x33, "é"]]) {
    a.key(1, 0x70000 | usage, 0, text);
  }
  assert.deepEqual(keys, [["Home", "Home"], ["PageDown", "PageDown"], ["F5", "F5"], ["é", "Semicolon"]]);
});
