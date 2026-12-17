// Offline tests of the site icon path: the parent's check of what a content process sends
// (Target.onIcon) and the content side's choice and conversion (FRAME_SCRIPT). No Gecko process.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

const source = readFileSync(new URL("../app/modules/GeckoHost.sys.mjs", import.meta.url), "utf8");
const SIDE = 32, BYTES = SIDE * SIDE * 4;

function makeHost() {
  const events = [], timers = [];
  const { GeckoHost: host, Target, FRAME_SCRIPT } = vm.runInNewContext(
    source.replace("export const GeckoHost =", "const GeckoHost =") + "\n({GeckoHost, Target, FRAME_SCRIPT})",
    {
      ChromeUtils: {
        defineESModuleGetters(lazy) {
          lazy.setTimeout = cb => timers.push(cb);
          lazy.clearTimeout = () => {};
        },
        generateQI() { return () => {}; },
      },
      Cr: {},
      Ci: { nsIWebProgressListener: {} },
      Components: { isSuccessCode: code => code === 0 },
    });
  host.emit = e => events.push({ ...e });
  const t = new Target(host);
  t.id = 7;
  t.gen = 3;
  t.documentWindowId = 41;
  const frameLoader = {};
  t.browser = { frameLoader, browsingContext: { currentWindowGlobal: { innerWindowId: 41 } } };
  const message = (bgra, extra = {}) => ({ target: t.browser, targetFrameLoader: frameLoader, data: { id: 41, bgra }, ...extra });
  const flush = () => { while (timers.length) timers.shift()(); };
  return { t, events, message, flush, FRAME_SCRIPT };
}

const pixels = fill => new Uint8Array(BYTES).fill(fill);

test("an icon of the committed document reaches the shell once, as square BGRA of its generation", () => {
  const { t, events, message, flush } = makeHost();
  t.onIcon(message(pixels(0xab)));
  assert.equal(events.length, 1);
  assert.deepEqual({ ...events[0], bgra: undefined }, { event: "favicon", target: 7, gen: 3, bgra: undefined });
  assert.equal(events[0].bgra, "ab".repeat(BYTES));
  flush();
  t.onIcon(message(pixels(0xab))); // the same pixels again: nothing new to say
  assert.equal(events.length, 1);
  flush();
  t.onIcon(message(pixels(0x01)));
  assert.equal(events.length, 2);
  assert.equal(events[1].bgra.length, BYTES * 2);
  for (const side of [16, 48, 64]) { // the sizes the content side may send
    flush();
    t.onIcon(message(new Uint8Array(side * side * 4).fill(side)));
    assert.equal(events.at(-1).bgra.length, side * side * 8);
  }
  assert.equal(events.length, 5);
});

test("anything a content process could get wrong or forge is dropped", () => {
  const { t, events, message } = makeHost();
  const good = pixels(9);
  for (const bad of [
    message(new Uint8Array(BYTES - 4)), message(new Uint8Array(15 * 15 * 4)), message(new Uint8Array(BYTES + 4)),
    message(new Uint8Array(65 * 65 * 4)), message(new Uint8Array(0)), message(new Uint8Array(32 * 16 * 4)),
    message(new Int8Array(BYTES).fill(-1)),
    message(new Uint16Array(BYTES)), message(new Int32Array(BYTES)), message("ab".repeat(BYTES)),
    message(Array(BYTES).fill(1)), message(null), message(undefined),
    { ...message(good), data: { id: 40, bgra: good } },      // another document
    { ...message(good), data: null },
    { ...message(good), target: {} },                         // another browser
    { ...message(good), targetFrameLoader: {} },              // a frame loader that is gone
  ]) {
    t.onIcon(bad);
  }
  assert.deepEqual(events, []);
  for (const key of ["closing", "crashed", "violated"]) {
    t[key] = true; t.onIcon(message(good)); t[key] = false;
  }
  t.documentWindowId = 0; t.onIcon({ ...message(good), data: { id: 0, bgra: good } }); t.documentWindowId = 41;
  t.browser.browsingContext.currentWindowGlobal.innerWindowId = 42; t.onIcon(message(good));
  assert.deepEqual(events, []);
});

// The content side, with Gecko's services replaced by recorders.
function frame(FRAME_SCRIPT, { bmp, sniffed = "image/png", size = SIDE, height, asked = [] } = {}) {
  const script = decodeURIComponent(FRAME_SCRIPT.slice(FRAME_SCRIPT.indexOf(",") + 1));
  const listeners = {}, sent = [];
  const stub = new Proxy(function () {}, { get: (_, key) => key === Symbol.toPrimitive ? () => "" : stub, apply: () => stub });
  const services = {
    "@mozilla.org/image/tools;1": {
      decodeImageFromArrayBuffer: () => ({ width: size, height: height ?? size }),
      encodeScaledImage: (image, type, w, h, options) => { asked.push([type, w, h, options]); return {}; },
    },
    "@mozilla.org/image/loader;1": { getMIMETypeFromContent: () => sniffed },
    "@mozilla.org/binaryinputstream;1": { setInputStream() {}, available: () => bmp.length, readByteArray: () => Array.from(bmp) },
  };
  const Cc = new Proxy({}, { get: (_, id) => ({ getService: () => services[id] ?? stub, createInstance: () => services[id] ?? stub }) });
  const context = {
    Cc, Ci: new Proxy({}, { get: () => stub }), Components: { results: {}, isSuccessCode: c => c === 0 },
    ChromeUtils: { generateQI: () => () => {} },
    addEventListener: (name, fn) => { listeners[name] = fn; },
    sendAsyncMessage: (name, data) => sent.push({ name, data }),
    docShell: stub, content: null,
    btoa: text => Buffer.from(text, "latin1").toString("base64"),
  };
  const api = vm.runInNewContext(script + "\n({ iconCandidates, iconPixels, isVector, vectorPixels, iconVectors })", context);
  return { ...api, listeners, sent, context };
}

function doc(href, links) {
  const page = new URL(href);
  return {
    location: { protocol: page.protocol, href },
    querySelectorAll: () => links.map(l => ({
      href: new URL(l.href, href).href,
      getAttribute: name => l[name] ?? null,
    })),
  };
}

test("the content side prefers a raster near 64 px, then other links, then /favicon.ico; only http, https and data images", () => {
  const { FRAME_SCRIPT } = makeHost();
  const f = frame(FRAME_SCRIPT);
  f.context.content = { URL };
  const urls = f.iconCandidates(doc("https://alice.test/a/b", [
    { rel: "stylesheet", href: "/style.css" },
    { rel: "icon", href: "/vector.svg", type: "image/svg+xml" },
    { rel: "shortcut icon", href: "/16.png", sizes: "16x16" },
    { rel: "ICON", href: "/48.png", sizes: "48x48" },
    { rel: "mask-icon", href: "/mask.svg" },
    { rel: "apple-touch-icon", href: "/touch.png" },
  ]));
  assert.deepEqual(Array.from(urls), ["https://alice.test/48.png", "https://alice.test/16.png", "https://alice.test/vector.svg"]);
  assert.deepEqual(Array.from(f.iconCandidates(doc("https://alice.test/", []))), ["https://alice.test/favicon.ico"]);
  assert.deepEqual(Array.from(f.iconCandidates(doc("https://alice.test/", [
    { rel: "icon", href: "javascript:alert(1)" }, { rel: "icon", href: "file:///etc/passwd" },
    { rel: "icon", href: "blob:https://alice.test/1" }, { rel: "icon", href: "data:text/html,x" },
    { rel: "icon", href: "data:image/png;base64,AAAA" },
  ]))), ["data:image/png;base64,AAAA", "https://alice.test/favicon.ico"]);
});

function bmp(height, rowValue) {
  const offset = 138, out = new Uint8Array(offset + BYTES);
  const view = new DataView(out.buffer);
  view.setUint32(10, offset, true); view.setInt32(18, SIDE, true); view.setInt32(22, height, true); view.setUint16(28, 32, true);
  for (let y = 0; y < SIDE; y++) out.fill(rowValue(y), offset + y * SIDE * 4, offset + (y + 1) * SIDE * 4);
  return out;
}

test("the content side sends rows top first whatever the bitmap's row order, and refuses what is no raster", () => {
  const { FRAME_SCRIPT } = makeHost();
  // Stored bottom-up (positive height): stored row 0 is the image's last row.
  let f = frame(FRAME_SCRIPT, { bmp: bmp(SIDE, y => SIDE - 1 - y) });
  let out = f.iconPixels(new ArrayBuffer(8), {});
  assert.equal(out.length, BYTES);
  for (let y = 0; y < SIDE; y++) assert.equal(out[y * SIDE * 4], y);
  f = frame(FRAME_SCRIPT, { bmp: bmp(-SIDE, y => y) });
  out = f.iconPixels(new ArrayBuffer(8), {});
  for (let y = 0; y < SIDE; y++) assert.equal(out[y * SIDE * 4 + 3], y);
  for (const sniffed of ["image/svg+xml", "text/html", ""]) {
    assert.equal(frame(FRAME_SCRIPT, { bmp: bmp(SIDE, () => 1), sniffed }).iconPixels(new ArrayBuffer(8), {}), null);
  }
  // The image's own size, between 16 and 64 pixels: asked of Gecko's scaler, checked on the way back.
  for (const [size, side] of [[8, 16], [32, 32], [48, 48], [512, 64]]) {
    const asked = [];
    assert.equal(frame(FRAME_SCRIPT, { bmp: bmp(SIDE, () => 1), size, asked }).iconPixels(new ArrayBuffer(8), {})?.length ?? null,
      side === SIDE ? BYTES : null, String(size));
    assert.deepEqual(asked, [["image/bmp", side, side, "bpp=32;version=5"]]);
  }
  // A wide picture keeps its proportions: asked for at 16 by 10, then centred on a clear 16 by 16 square.
  const flat = new Uint8Array(138 + 16 * 10 * 4), head = new DataView(flat.buffer), asked = [];
  head.setUint32(10, 138, true); head.setInt32(18, 16, true); head.setInt32(22, -10, true); head.setUint16(28, 32, true);
  flat.fill(9, 138);
  out = frame(FRAME_SCRIPT, { bmp: flat, size: 16, height: 10, asked }).iconPixels(new ArrayBuffer(8), {});
  assert.deepEqual(asked, [["image/bmp", 16, 10, "bpp=32;version=5"]]);
  assert.equal(out.length, 16 * 16 * 4);
  for (let y = 0; y < 16; y++) for (let x = 0; x < 16; x++) assert.equal(out[(y * 16 + x) * 4 + 3], y >= 3 && y < 13 ? 9 : 0, y + "," + x);
  const short = bmp(SIDE, () => 1).subarray(0, 138 + BYTES - 4);
  assert.equal(frame(FRAME_SCRIPT, { bmp: short }).iconPixels(new ArrayBuffer(8), {}), null);
  const other = bmp(SIDE, () => 1); new DataView(other.buffer).setInt32(18, 16, true);
  assert.equal(frame(FRAME_SCRIPT, { bmp: other }).iconPixels(new ArrayBuffer(8), {}), null);
});

// A page document that records what the vector path makes: one image, one canvas.
function vectorDoc({ width, height }) {
  const made = { drawn: [], img: null };
  const document = {
    createElementNS(ns, tag) {
      assert.equal(ns, "http://www.w3.org/1999/xhtml");
      if (tag == "img") {
        const listeners = {};
        made.img = { naturalWidth: width, naturalHeight: height, src: "", listeners,
          addEventListener: (name, fn) => { listeners[name] = fn; } };
        return made.img;
      }
      assert.equal(tag, "canvas");
      const canvas = { width: 0, height: 0, getContext: () => ({
        drawImage: (image, x, y, w, h) => made.drawn.push([x, y, w, h, canvas.width, canvas.height]),
        // RGBA 1,2,3,4 in every pixel.
        getImageData: (x, y, w, h) => ({ data: Uint8ClampedArray.from({ length: w * h * 4 }, (_, i) => i % 4 + 1) }),
      }) };
      return canvas;
    },
  };
  return { document, made };
}

test("a vector icon is drawn off the page at its own proportions and sent as BGRA, once", () => {
  const { FRAME_SCRIPT } = makeHost();
  const f = frame(FRAME_SCRIPT, { bmp: new Uint8Array(0) });
  const svg = new TextEncoder().encode("<?xml version='1.0'?><svg xmlns='http://www.w3.org/2000/svg' width='16' height='10'/>");
  assert.equal(f.isVector(svg, { contentType: "application/octet-stream" }), true);
  assert.equal(f.isVector(new TextEncoder().encode("<html></html>"), { contentType: "text/html" }), false);
  assert.equal(f.isVector(new Uint8Array(256 * 1024 + 1), { contentType: "image/svg+xml" }), false);

  const { document, made } = vectorDoc({ width: 16, height: 10 });
  f.context.content = { document };
  const results = [];
  f.vectorPixels(7, svg, pixels => results.push(pixels));
  assert.equal(f.iconVectors.size, 1);
  assert.match(made.img.src, /^data:image\/svg\+xml;base64,/);
  assert.equal(Buffer.from(made.img.src.split(",")[1], "base64").toString("latin1"), Buffer.from(svg).toString("latin1"));
  made.img.listeners.load();
  made.img.listeners.error(); // a late error after the drawing changes nothing
  assert.equal(results.length, 1);
  assert.equal(f.iconVectors.size, 0);
  assert.deepEqual(made.drawn, [[0, 3, 16, 10, 16, 16]]);
  const out = results[0];
  assert.equal(out.length, 16 * 16 * 4);
  assert.deepEqual(Array.from(out.subarray(0, 4)), [3, 2, 1, 4]);

  // An image Gecko refuses to show (a page policy, say) gives no pixels, so the next candidate is tried.
  const refused = vectorDoc({ width: 0, height: 0 });
  f.context.content = { document: refused.document };
  f.vectorPixels(7, svg, pixels => results.push(pixels));
  refused.made.img.listeners.error();
  assert.equal(results.length, 2);
  assert.equal(results[1], null);
  assert.equal(f.iconVectors.size, 0);
});
