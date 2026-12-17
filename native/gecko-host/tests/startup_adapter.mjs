// Real target creation and dispatcher, synthetic startup result and browser.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

const source = readFileSync(new URL("../app/modules/GeckoHost.sys.mjs", import.meta.url), "utf8");
test("a create buffered with init waits for the shared checks", async () => {
  const steps = [];
  class BufferedChannel {
    constructor(_, receive) { this.receive = receive; }
    readFirst() { return { cmd: "init" }; }
    listen() {
      steps.push("listen");
      this.receive({ cmd: "create", target: 7, id: 1, nav: 1, cause: "user", visible: true });
    }
  }
  const { host, Target } = vm.runInNewContext(
    source.replace("export const GeckoHost =", "const GeckoHost =")
      .replace("new Channel(CONTROL_FD,", "new BufferedChannel(CONTROL_FD,") +
      "\n({host: GeckoHost, Target})",
    { BufferedChannel, ChromeUtils: {
        defineESModuleGetters(lazy) { lazy.clearTimeout = () => {}; },
        registerWindowActor() {}, generateQI() { return () => {}; },
      }, Services: { env: { get: () => "" } }, Cr: {}, Ci: {} });
  host.hello = () => true;
  host.registerPromptCollection = host.watchGpuProcess = host.refuseLongAddresses = host.closeDialogs = () => {};
  host.watchLoads = () => steps.push("watch");
  host.startProtections = () => { steps.push("checks"); return Promise.resolve({ ok: true }); };
  host.usingGpuProcess = () => true;
  host.completed = (_, __, reason) => steps.push(reason);
  Target.prototype.open = async function () {
    steps.push("open");
    this.win = { windowUtils: {} };
  };
  Target.prototype.adopt = () => {};
  Target.prototype.load = () => { steps.push("load"); };
  host.start();
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(steps, ["checks", "watch", "listen", "open", "load"]);
});

function harness({ spare = false } = {}) {
  const calls = [];
  const { GeckoHost: host, Target } = vm.runInNewContext(
    source.replace("export const GeckoHost =", "const GeckoHost =") + "\n({GeckoHost, Target})",
    {
      ChromeUtils: {
        defineESModuleGetters(lazy) { lazy.clearTimeout = () => {}; },
        generateQI() { return () => {}; },
      },
      Services: { env: { get: () => "" } },
      Ci: {}, Cr: {},
    });
  let release;
  host.protections = new Promise(resolve => { release = resolve; });
  host.usingGpuProcess = () => true;
  host.closeDialogs = () => {};
  host.completed = (...args) => calls.push(["complete", ...args]);
  Target.prototype.open = async function () {
    calls.push(["open", this.id]);
    this.win = { windowUtils: {} };
    this.browser = {};
  };
  Target.prototype.adopt = function (id, visible) { calls.push(["adopt", id, visible]); };
  Target.prototype.load = function (cmd, url) { calls.push(["load", cmd.id, url]); };
  if (spare) {
    host.spare = new Target(host);
    host.spare.opened = host.spare.openWhenReady();
  }
  const create = id => host.create({ target: id, id, url: "http://alice.localhost:18080/", visible: true });
  return { host, calls, release, create };
}

for (const spare of [false, true]) {
  test(`defer remote browser and retain latest visibility, spare=${spare}`, async () => {
    const { host, calls, release, create } = harness({ spare });
    const pending = create(1);
    host.dispatch({ cmd: "visibility", target: 1, visible: false });
    await Promise.resolve();
    assert.deepEqual(calls, []);
    release({ ok: true });
    await pending;
    assert.deepEqual(calls, [
      ["open", 1], ["adopt", 1, false], ["load", 1, "http://alice.localhost:18080/"],
    ]);
  });

  test(`denied startup creates no browser, spare=${spare}`, async () => {
    const { host, calls, release, create } = harness({ spare });
    const pending = create(2);
    release({ ok: false });
    await pending;
    assert.equal(host.targets.size, 0);
    assert.deepEqual(calls, [["complete", 2, false, "protections_unavailable"]]);
  });

  test(`a closed target stays closed after startup, spare=${spare}`, async () => {
    const { host, calls, release, create } = harness({ spare });
    const pending = create(3);
    host.dispatch({ cmd: "close", target: 3 });
    release({ ok: true });
    await pending;
    assert.deepEqual(calls, [["complete", 3, false, "closed"]]);
    assert.equal(host.targets.size, 0);
  });
}

// The supervisor's two-second grace includes channel drain and XPCOM teardown.
// Run the real startup, command and shutdown paths with independent clocks.
function quitAt({ age, clockJump = 0, start = 123, initFails = false }) {
  const calls = [];
  let tick = start;
  let wall = 80000;
  const tasks = [];
  const host = vm.runInNewContext(source.replace("export const GeckoHost =", "const GeckoHost =") +
    "\nGeckoHost", {
    ChromeUtils: {
      now: () => tick,
      defineESModuleGetters(lazy) {
        lazy.setTimeout = (fn, delay) => tasks.push({ fn, delay });
        lazy.clearTimeout = () => {};
      },
      generateQI() { return () => {}; },
    },
    Date: { now: () => wall },
    Ci: { nsIAppStartup: { eForceQuit: 2 } }, Cr: {},
    Services: {
      env: { get: () => "" },
      fog: { initializeFOG() {
        calls.push("start");
        if (initFails) throw new Error("could not initialize");
      } },
      tm: { dispatchToMainThread: fn => tasks.push({ fn, delay: 0 }) },
      startup: { quit: (mode, code) => calls.push(["quit", mode, code]) },
    },
  });
  host.channel = {
    flush: ms => calls.push(["flush", ms]),
    worker: { terminate: () => calls.push("terminate") },
  };
  host.targets.set(1, { close: () => calls.push("close") });
  host.lastCommand = 0;
  host.telemetryLatest = wall;
  if (age !== undefined) {
    host.startTelemetryLibrary();
    tick += age;
    wall += age;
  }
  wall += clockJump;
  host.onLine({ cmd: "quit" });
  host.exit(74);
  host.startTelemetryLibrary(); // a late timer cannot start the library during exit
  assert.deepEqual(calls, age === undefined ? [] : ["start"]);
  assert.equal(tasks.length, 1);
  const { fn, delay } = tasks[0];
  fn();
  assert.equal(host.targets.size, 0);
  assert.deepEqual(calls.slice(age === undefined ? 0 : 1),
    ["close", ["flush", 250], "terminate", ["quit", 2, 0]]);
  return delay;
}

test("Quit reserves time for teardown if the local metrics library just started", () => {
  assert.equal(quitAt({ age: 0, start: 0 }), 1000);
  assert.equal(quitAt({ age: 500 }), 500);
  assert.equal(quitAt({ age: 1000 }), 0);
  assert.equal(quitAt({ age: 5000 }), 0);
});

test("wall clock changes cannot extend or skip the startup settling interval", () => {
  assert.equal(quitAt({ age: 200, clockJump: -60000 }), 800);
  assert.equal(quitAt({ age: 200, clockJump: 60000 }), 800);
});

test("Quit still defers teardown by one task without a successful library start", () => {
  assert.equal(quitAt({}), 0);
  assert.equal(quitAt({ age: 0, initFails: true }), 0);
});
