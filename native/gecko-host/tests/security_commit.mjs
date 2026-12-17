// BrowserParent notifies LocationChange before it recomputes the window's
// security state. Execute the shipped Target against that callback order.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

const source = readFileSync(new URL("../app/modules/GeckoHost.sys.mjs", import.meta.url), "utf8");
const L = {
  LOCATION_CHANGE_ERROR_PAGE: 1, LOCATION_CHANGE_SAME_DOCUMENT: 2,
  STATE_IS_SECURE: 2, STATE_IS_INSECURE: 4, STATE_IS_BROKEN: 1,
  STATE_LOADED_MIXED_ACTIVE_CONTENT: 8, STATE_LOADED_MIXED_DISPLAY_CONTENT: 16,
  STATE_CERT_USER_OVERRIDDEN: 32,
};
const tls = () => ({ errorCode: 0, securityState: L.STATE_IS_SECURE, serverCert: {} });

function setup() {
  const queue = [], events = [];
  const Target = vm.runInNewContext(
    source.replace("export const GeckoHost =", "const GeckoHost =") + "\nTarget",
    {
      ChromeUtils: {
        defineESModuleGetters(lazy) { lazy.clearTimeout = () => {}; },
        generateQI() { return () => {}; },
      },
      Cr: {}, Ci: { nsIWebProgressListener: L },
      Services: { tm: { dispatchToMainThread(fn) { queue.push(fn); } } },
      Components: { isSuccessCode: code => code === 0 },
    });
  const t = new Target({ closeDialogs() {} });
  const ui = { state: L.STATE_IS_INSECURE, secInfo: null };
  const ctx = { currentWindowGlobal: null };
  const progress = { isTopLevel: true };
  t.browser = { browsingContext: ctx, securityUI: ui };
  t.id = 1;
  t.addressOwner = () => "own";
  t.hasWebOrigin = () => true;
  t.emit = (kind, fields) => events.push([kind, t.gen, fields.secure_content]);
  for (const name of ["reportLife", "reportHistory", "publishSurfaceTarget", "syncZoom", "restoreSettled"]) {
    t[name] = () => {};
  }
  let id = 100;
  function location(scheme = "https", info = tls(), flags = 0) {
    ctx.currentWindowGlobal = { innerWindowId: ++id };
    ui.secInfo = info;
    t.onLocationChange(progress, { spec: scheme + "://example.test/", schemeIs: s => s === scheme }, flags);
  }
  function notify(state, from = progress) {
    ui.state = state;
    t.onSecurityChange(from);
  }
  return { t, ctx, ui, location, notify, events, drain() { while (queue.length) queue.shift()(); } };
}

test("HTTP → HTTPS → HTTP uses the new document at each commit", () => {
  const h = setup();
  h.location("http", null);
  h.location();
  assert.deepEqual(h.events, [["commit", 2, false]]);
  h.notify(2, { isTopLevel: false });
  h.notify(2, { isTopLevel: true }); // a different progress listener
  assert.equal(h.events.length, 1);
  h.notify(2);
  h.drain();
  h.location("http", null); // securityUI.state still says secure
  h.notify(4);
  assert.deepEqual(h.events, [["commit", 2, false], ["commit", 3, true], ["commit", 4, false]]);
});

test("old secure state cannot survive a missing or untrusted transport", () => {
  for (const info of [null, { ...tls(), serverCert: null }, { ...tls(), errorCode: -1 }, { ...tls(), securityState: 4 }]) {
    const h = setup();
    h.ui.state = 2;
    h.location("https", info);
    h.notify(2);
    h.drain();
    assert.deepEqual(h.events, [["commit", 2, false]]);
  }
});

test("mixed content, broken transport, override or error page is never secure", () => {
  for (const state of [1, 4, 2 | 8, 2 | 16, 2 | 32]) {
    const h = setup();
    h.ui.state = 2;
    h.location();
    h.notify(state);
    h.drain();
    assert.deepEqual(h.events, [["commit", 2, false]]);
  }
  const h = setup();
  h.location("https", tls(), L.LOCATION_CHANGE_ERROR_PAGE);
  h.notify(2);
  assert.deepEqual(h.events, [["commit", 2, false]]);
});

test("missing notification commits once, insecure, and cannot be upgraded later", () => {
  const h = setup();
  h.ui.state = 2;
  h.location();
  h.drain();
  h.notify(2);
  assert.deepEqual(h.events, [["commit", 2, false]]);
});

test("a later downgrade is emitted only once and is final for this generation", () => {
  const h = setup();
  h.location();
  h.notify(2);
  h.notify(1);
  h.notify(1);
  h.notify(2);
  h.drain();
  assert.deepEqual(h.events, [["commit", 2, true], ["security", 2, false]]);
});

test("a restored window reports its existing title once under its new generation", () => {
  const h = setup();
  const titles = [];
  h.t.emitLatest = (kind, fields) => titles.push([kind, h.t.gen, fields.title]);
  h.location();
  const restored = h.ctx.currentWindowGlobal;
  restored.documentTitle = "Example";
  h.t.reportTitle(); // event before the commit belongs to no committed title
  assert.deepEqual(titles, []);
  h.notify(2);
  h.t.reportTitle();
  assert.deepEqual(titles, [["title", 2, "Example"]]);
  restored.documentTitle = "";
  h.t.reportTitle();
  h.ctx.currentWindowGlobal = { innerWindowId: 900, documentTitle: "Next document" };
  h.t.reportTitle();
  assert.deepEqual(titles, [["title", 2, "Example"], ["title", 2, ""]]);
});

test("a replaced global, closed tab or lost content cannot commit via a late callback", () => {
  for (const lose of [h => h.ctx.currentWindowGlobal = {}, h => h.t.closing = true, h => h.t.crashed = true]) {
    const h = setup();
    h.location();
    lose(h);
    h.notify(2);
    h.drain();
    assert.deepEqual(h.events, []);
  }
  const h = setup();
  h.location();
  h.location("http", null);
  h.notify(2);
  h.drain();
  assert.deepEqual(h.events, [["commit", 2, false]]);
});
