// Run the host's actual frame script and parent adapter in separate JS contexts.
// The window, events, transport and clock are synthetic. No browser is started.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

const source = readFileSync(new URL("../app/modules/GeckoHost.sys.mjs", import.meta.url), "utf8");

function harness() {
  const events = [], surfaces = [], timers = new Map(), keys = [], acks = [];
  let serial = 0;
  const ChromeUtils = {
    defineESModuleGetters(lazy) {
      lazy.setTimeout = (cb, ms) => { timers.set(++serial, { cb, ms }); return serial; };
      lazy.clearTimeout = id => timers.delete(id);
    },
    generateQI: () => () => {},
  };
  const Services = {
    env: { get: () => "" },
    obs: { notifyObservers(win, topic, data) {
      assert.equal(topic, "gecko-host-surface-target");
      surfaces.push(data ? data.split(" ").map(Number) : []);
    } },
  };
  const { GeckoHost: host, Target, FRAME_SCRIPT, WINDOW_PAINT_NUDGE_MS: delay } =
    vm.runInNewContext(source.replace("export const GeckoHost =", "const GeckoHost =") +
      "\n({GeckoHost, Target, FRAME_SCRIPT, WINDOW_PAINT_NUDGE_MS})",
      { ChromeUtils, Services, Cr: {}, Ci: { nsIWebProgressListener: { LOCATION_CHANGE_ERROR_PAGE: 4 } } });
  host.emit = e => events.push({ ...e });
  host.setScale = () => {};
  host.surfaceSend = (kind, bytes) => {
    assert.equal(kind, 0x22);
    acks.push(bytes[16]);
  };
  function tick() {
    let count = 0;
    for (const [id, timer] of [...timers]) {
      if (timers.delete(id)) {
        if (timer.ms === delay) count++;
        timer.cb();
      }
    }
    return count;
  }
  function tab(id) {
    const t = new Target(host);
    t.id = id;
    host.targets.set(id, t);
    t.win = {
      windowUtils: { lastTransactionId: 7, isMozAfterPaintPending: true, updates: 0,
        updateLayerTree() { this.updates++; } },
      KeyboardEvent: class { constructor(_, props) { Object.assign(this, props); } },
      close() { this.closed = true; }, resizeTo() {},
    };
    t.browser = { frameLoader: {}, browsingContext: {}, docShellIsActive: true };
    t.security = () => ({ state: "insecure" });
    t.textInput = () => ({ keydown(e) { keys.push([id, e.key]); } });
    t.config.seq = 1;
    return t;
  }
  function load(t, id) {
    const listeners = {};
    let before;
    const loader = {};
    const content = { document: {}, windowGlobalChild: { innerWindowId: id }, windowUtils: { lastTransactionId: 2 } };
    vm.runInNewContext(decodeURIComponent(FRAME_SCRIPT.slice(FRAME_SCRIPT.indexOf(",") + 1)), {
      content, ChromeUtils, Ci: { nsIWebProgress: {} },
      Cc: { "@mozilla.org/observer-service;1": { getService: () => ({
        addObserver(observer, name) { assert.equal(name, "before-first-paint"); before = observer; },
      }) } },
      docShell: { QueryInterface: () => ({ getInterface: () => ({ addProgressListener() {} }) }) },
      addEventListener(name, callback) { listeners[name] = callback; },
      sendAsyncMessage(name, data) {
        assert.equal(name, "GeckoHost:Painted");
        t.onPainted({ target: t.browser, targetFrameLoader: loader, data });
      },
    });
    function commit() {
      t.browser.frameLoader = loader;
      t.browser.browsingContext.currentWindowGlobal = content.windowGlobalChild;
      t.commit({ spec: "http://alice.localhost/" + id }, 0);
    }
    commit();
    return {
      commit,
      ready: () => before.observe(content.document),
      hide: () => listeners.pagehide({ target: content.document }),
      paint(transactionId = 3) {
        content.windowUtils.lastTransactionId = transactionId;
        listeners.MozAfterPaint({ target: content, transactionId });
      },
    };
  }
  function key(t, gen) {
    const data = Buffer.alloc(58);
    data.writeUInt16LE(0x8022);
    data.writeBigUInt64LE(BigInt(t.id), 2);
    data.writeBigUInt64LE(BigInt(t.lastInputSeq + 1), 10);
    data.writeBigUInt64LE(BigInt(gen), 18);
    data.writeUInt32LE(0x70004, 38);
    data[46] = data[47] = 1;
    data.writeUInt16LE(97, 50);
    host.onSurfaceMessage(data.toString("hex"));
  }
  const visible = (t, value) => host.dispatch({ cmd: "visibility", target: t.id, visible: value });
  return { tab, load, tick, events, surfaces, visible, key, keys, acks, host };
}

for (const stage of ["window", "presentation"]) {
  test("hide during " + stage + " wait pauses retries and resumes the same document", () => {
    const { tab, load, tick, visible, surfaces, events } = harness();
    const t = tab(1), doc = load(t, 91);
    const utils = t.win.windowUtils;
    utils.isMozAfterPaintPending = stage === "window";
    doc.ready(); doc.paint();
    assert.equal(t.painted, stage === "presentation");
    assert.equal(tick(), 1);
    assert.equal(utils.updates, 1);
    visible(t, false);
    const hiddenTicks = Array.from({ length: 40 }, tick).reduce((a, b) => a + b, 0);
    assert.deepEqual({ hiddenTicks, forcedPaints: utils.updates - 1 }, { hiddenTicks: 0, forcedPaints: 0 });
    utils.isMozAfterPaintPending = false;
    visible(t, true);
    assert.equal(t.painted, true);
    assert.deepEqual(surfaces.at(-1), [1, 2, 1, 1280, 800, 120, 60, 0, 91]);
    assert.equal(tick(), 1);
    t.onPresented(2);
    assert.equal(tick(), 0);
    assert.deepEqual(events.filter(e => ["commit", "first_paint"].includes(e.event)).map(e => e.event),
      ["commit", "first_paint"]);
  });
}

// Control visibility and the surface-channel end of input have no common
// delivery order. The latter must not take focus back from another page.
for (const hide of ["visibility", "config", "occlusion"]) {
  test("late input cannot reactivate a tab hidden by " + hide, () => {
    const { tab, load, host, visible, key, keys, acks } = harness();
    const a = tab(1), other = tab(2);
    const doc = load(a, 91);
    a.win.windowUtils.isMozAfterPaintPending = false;
    doc.ready(); doc.paint(); a.onPresented(2);
    assert.equal(a.presented, true);
    let active = other;
    const calls = [];
    a.tip = {
      hasComposition: false,
      commitCompositionWith(value) { calls.push("commit-" + value); this.hasComposition = false; },
      commitComposition() { calls.push("finish"); this.hasComposition = false; },
      cancelComposition() { calls.push("cancel"); this.hasComposition = false; },
      keydown() { calls.push("keydown"); },
      keyup() { calls.push("keyup"); },
    };
    a.ensureFocus = () => {active = a;};
    a.textInput = (focus = true) => {
      if (focus) a.ensureFocus();
      return a.tip;
    };
    if (hide == "visibility") visible(a, false);
    else a.applyConfig({ ...a.config, flags: hide == "config" ? 0 : 5 });
    assert.equal(a.browser.docShellIsActive, false);
    const send = (kind, body) => {
      const data = Buffer.alloc(26 + body.length);
      data.writeUInt16LE(kind);
      data.writeBigUInt64LE(1n, 2);
      data.writeBigUInt64LE(BigInt(a.lastInputSeq + 1), 10);
      data.writeBigUInt64LE(2n, 18);
      body.copy(data, 26);
      host.onSurfaceMessage(data.toString("hex"));
    };
    key(a, 2);
    const down = Buffer.alloc(32);
    down[26] = 2; down[27] = 1; down[29] = 1;
    a.win.synthesizeMouseEvent = name => calls.push(name);
    send(0x8020, down);
    for (const kind of [0x8030, 0x8031]) {
      const body = Buffer.alloc(18);
      body.fill(255, 0, 8);
      body.writeUInt16LE(1, kind == 0x8030 ? 8 : 12);
      body.writeUInt16LE(101, 16);
      send(kind, body);
    }
    a.tip.hasComposition = true;
    const commit = Buffer.alloc(18);
    commit.fill(255, 0, 8);
    commit.writeUInt16LE(1, 12);
    commit.writeUInt16LE(233, 16);
    send(0x8031, commit);
    a.tip.hasComposition = true;
    send(0x8032, Buffer.alloc(4));
    a.tip.hasComposition = true;
    send(0x8033, Buffer.alloc(0));
    const up = Buffer.alloc(32);
    up.writeUInt32LE(0x70004, 12); up[20] = 2;
    send(0x8022, up);
    assert.equal(active === other, true, "old page asked for focus");
    assert.deepEqual(calls, ["commit-é", "finish", "cancel", "keyup"]);
    assert.deepEqual(acks, [2,2,2,2,1,1,1,1]);
    assert.deepEqual(keys, []);
  });
}

test("wheel position is logical and only pixel deltas follow the current backing scale", () => {
  const t = harness().tab(1);
  const sent = [];
  Object.assign(t.win.windowUtils, {
    WHEEL_EVENT_ASYNC_ENABLED: 8,
    WHEEL_EVENT_CAUSED_BY_NO_LINE_OR_PAGE_DELTA_DEVICE: 1,
    WHEEL_EVENT_CAUSED_BY_MOMENTUM: 2,
    sendWheelEvent(...args) { sent.push(args); },
  });
  for (const scale of [120, 240, 180, 120]) {
    t.config.scale120 = scale;
    t.wheel(302, 151, -3.25, 140, 1, 0, 0);
    t.wheel(302, 151, -1.5, 2, 0, 1, 0);
    t.wheel(302, 151, 0, -1, 0, 2, 1);
    t.wheel(302, 151, 0, 0, 0, 0, 0);
    assert.deepEqual(sent.splice(0), [
      [302, 151, -3.25 * scale / 120, 140 * scale / 120, 0, 0, 4, 0, 0, 9],
      [302, 151, -1.5, 2, 0, 1, 0, -1, 2, 8],
      [302, 151, 0, -1, 0, 2, 0, 0, -1, 10],
    ]);
  }
});

test("late paints, pre-presentation input and a history return with the same inner window", () => {
  const { tab, load, tick, events, surfaces, key, keys, acks, host } = harness();
  const t = tab(4);
  t.onPresented(1);
  assert.equal(t.presented, false);
  const a = load(t, 51);
  a.paint(3); // suppressed
  a.ready(); a.paint(3); // late transaction
  t.onPresented(2);
  assert.equal(t.documentPainted, false);
  assert.equal(t.presented, false);
  a.paint(4);
  t.onWindowPainted({ target: t.win, transactionId: 7 });
  t.onWindowPainted({ target: {}, transactionId: 8 });
  assert.equal(t.painted, false);
  t.onWindowPainted({ target: t.win, transactionId: 8 });
  key(t, 2);
  t.onPresented(2); t.onPresented(2);
  key(t, 2);
  a.hide();
  const b = load(t, 52);
  a.ready(); a.paint(5); // a previous loader sends a late report
  t.onPresented(2);
  assert.equal(t.documentPainted, false);
  assert.equal(t.presented, false);
  key(t, 2);
  t.win.windowUtils.isMozAfterPaintPending = false;
  b.ready(); b.paint();
  t.onPresented(3);
  key(t, 3);
  b.hide();
  // Simulate the original frame loader returning from the back-forward cache.
  a.commit(); a.ready(); a.paint(5);
  assert.equal(t.painted, false);
  a.paint(6);
  t.onPresented(2); t.onPresented(3);
  key(t, 4);
  t.onPresented(4);
  key(t, 4);
  assert.deepEqual(acks, [2, 1, 2, 1, 2, 1]);
  assert.deepEqual(keys, [[4, "a"], [4, "a"], [4, "a"]]);
  assert.deepEqual(surfaces.map(([id, gen, , , , , , hold, doc]) => [id, gen, hold, doc]), [
    [4, 2, 1, 51], [4, 2, 0, 51], [4, 3, 1, 52], [4, 3, 0, 52], [4, 4, 1, 51], [4, 4, 0, 51],
  ]);
  assert.deepEqual(events.filter(e => e.event === "first_paint").map(e => e.gen), [2, 3, 4]);
  assert.equal(tick(), 0);
  host.dispatch({ cmd: "close", target: 4 });
  assert.deepEqual(surfaces.at(-1), []);
});

test("occlusion, visibility and target config can arrive in either order, independently per tab", () => {
  const { tab, load, tick, visible, host } = harness();
  const a = tab(1), b = tab(2);
  const config = flags => {
    const data = Buffer.alloc(34);
    data.writeUInt16LE(0x8012);
    data.writeBigUInt64LE(1n, 2);
    data.writeUInt32LE(a.config.seq + 1, 10);
    data.writeUInt32LE(1280, 14); data.writeUInt32LE(800, 18);
    data.writeUInt32LE(120, 22); data[28] = flags; data.writeUInt16LE(60, 30);
    host.onSurfaceMessage(data.toString("hex"));
  };
  config(5); // visible but occluded
  for (const t of [a, b]) {
    const doc = load(t, t.id + 100);
    doc.ready(); doc.paint();
  }
  assert.equal(tick(), 1);
  assert.equal(a.win.windowUtils.updates, 0);
  assert.equal(b.win.windowUtils.updates, 1);
  visible(a, false);
  config(1); // visible flag arrives first
  assert.equal(tick(), 1);
  visible(a, true);
  config(1);
  assert.equal(tick(), 2);
  config(0);
  visible(a, false); visible(a, true); // visibility arrives first
  assert.equal(tick(), 1);
  config(1);
  assert.equal(tick(), 2);
  host.dispatch({ cmd: "close", target: 1 });
  assert.equal(tick(), 1);
  b.win.windowUtils.isMozAfterPaintPending = false;
  assert.equal(tick(), 1);
  b.onPresented(2);
  assert.equal(tick(), 0);
  assert.equal(a.win.windowUtils.updates, 2);
  assert.equal(b.win.windowUtils.updates, 7);
});

// flush_mac.py supplies a freshly built probe. Use the same records emitted by
// commit/firstPaint, including the restored inner window on back and forward.
if (process.argv[2] === "--exporter") {
  test("Mac exporter matches only rendered lists for A → B → back → forward", () => {
    const { tab, load, surfaces, host } = harness();
    const t = tab(4);
    t.win.windowUtils.isMozAfterPaintPending = false;
    const a = load(t, 51);
    a.ready(); a.paint(); a.hide();
    const b = load(t, 52);
    b.ready(); b.paint();
    Object.assign(t.browser, {
      canGoBack: true, canGoForward: false,
      goBack() {
        this.canGoBack = false; this.canGoForward = true;
        b.hide(); a.commit(); a.ready(); a.paint(4);
      },
      goForward() {
        this.canGoBack = true; this.canGoForward = false;
        a.hide(); b.commit(); b.ready(); b.paint(4);
      },
    });
    for (const op of ["back", "forward"]) host.dispatch({ cmd: "history", op, target: t.id });
    assert.equal(surfaces.length, 8);
    const input = surfaces.map(fields => fields.join(" ")).join("\n") + "\n";
    const output = execFileSync(process.argv[3], ["documents"], { input, encoding: "utf8", timeout: 10000 });
    assert.equal(output, "4 2 51\n4 3 52\n4 4 51\n4 5 52\n");
  });
}

test("late focus flag cannot reactivate a tab hidden via the control channel", () => {
  const { tab, visible } = harness();
  const a = tab(1), b = tab(2);
  const focus = [];
  for (const t of [a, b]) {
    t.ensureFocus = () => focus.push(t.id);
    t.browser.blur = () => {};
  }
  const configure = (t, flags) => t.applyConfig({ ...t.config, seq: t.config.seq + 1, flags });
  configure(a, 3);
  configure(b, 3);
  visible(a, false); // a's previous TARGET_CONFIG still says focused
  configure(a, 3); // delayed resize for the old pane
  configure(a, 7); // occluded, with the old focus flag
  visible(a, true);
  assert.deepEqual(focus, [1, 2]);
  configure(a, 3);
  assert.deepEqual(focus, [1, 2, 1]);
});
