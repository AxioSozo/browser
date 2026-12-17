/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

/**
 * gecko-host controller (AxioSozo Native M1, approach X3a: "desktop GeckoView").
 *
 * Runs in the Gecko parent process of an application that contains none of Firefox's
 * browser/ UI, started by the shell's supervisor (crates/native-engine) from a pin.
 *
 *   control   axio-control/1 on descriptor 3 (a socket): JSON command lines in, JSON event
 *             lines out. The first command is `init`, the first event `hello`.
 *   frames    engine-surface-v2 over Mach, spoken by the patched headless compositor
 *             widget (widget/headless/HeadlessSurfaceExport.mm). This file tells it which
 *             target, generation, configuration and committed document a window has, and
 *             handles the messages it passes on: TARGET_CONFIG, BEGIN_FRAME and input.
 *
 * Everything here uses existing privileged Gecko APIs:
 *   navigation   <browser remote> + nsIWebProgressListener (the generation advances at commit)
 *   first paint  a frame script reporting MozAfterPaint, validated in the parent; then the
 *                compositor's own word that a frame of that document went out
 *   dialogs      the "Prompt" window actor; beforeunload through nsIPromptCollection
 *   protections  RemoteSecuritySettings (OneCRL, CRLite, intermediates) and SafeBrowsing
 *   mouse        window.synthesizeMouseEvent({isAsyncEnabled}) -> widget -> APZ
 *   wheel        nsIDOMWindowUtils.sendWheelEvent(WHEEL_EVENT_ASYNC_ENABLED)
 *   keys, IME    nsITextInputProcessor (TextEventDispatcher of the widget)
 */

const lazy = {};
ChromeUtils.defineESModuleGetters(lazy, {
  E10SUtils: "resource://gre/modules/E10SUtils.sys.mjs",
  clearTimeout: "resource://gre/modules/Timer.sys.mjs",
  ctypes: "resource://gre/modules/ctypes.sys.mjs",
  setTimeout: "resource://gre/modules/Timer.sys.mjs",
});

const PROTOCOL = 1;
const CONTROL_FD = 3;
const HOST_XHTML = "chrome://gecko-host/content/host.xhtml";
// One line of the control channel, either way.
const MAX_LINE = 64 * 1024;
const MAX_TARGETS = 32;
// In 161.0.1 DocumentLoadListener reports this status when there is no
// replacement channel to deliver a document to. The name is not in Cr on
// that build. A full content process pool is only one possible cause.
const NO_PARENT_CHANNEL = Cr.NS_ERROR_DOCUMENT_LOAD_LISTENER_NO_PARENT_CHANNEL ?? 0x804b004f;
const MAX_PROMPTS_PER_TARGET = 4;
// Events one target may have waiting for the shell. A page decides how many events its tab
// makes, so a tab that passes its share ends alone, as after a crash (Channel.write,
// Target.endForFlood): never the host and its other tabs.
const MAX_QUEUED_TARGET_BYTES = 256 * 1024;
// The shell stopped reading: events queue up to this many bytes, then the host exits. No
// page gets there: every target's share is counted in, the rest (answers to commands, the
// heartbeat) is at the shell's own rate.
const MAX_QUEUED_BYTES = MAX_TARGETS * MAX_QUEUED_TARGET_BYTES + 1024 * 1024;
// A page can change its title or caret without limit: at most one event per interval
// and kind reaches the shell, always the newest value.
const COALESCE_MS = 20;
// Events that say what a document's state is now; an older one that still waits is dropped.
const LATEST_STATE = new Set(["title", "favicon", "url", "loading", "history_state", "nav_start", "security", "text_input", "first_paint", "load"]);
// A site icon reaches the shell as a square of straight BGRA, ICON_MIN to ICON_MAX pixels a
// side (its own size where that fits: 64 is 32 pt on a 2x display), decoded and scaled in the
// tab's own content process (FRAME_SCRIPT). The parent never decodes an image.
const ICON_MIN = 16;
const ICON_MAX = 64;
// Lines in the host's log about one document's icon candidates (FRAME_SCRIPT tries three).
const MAX_ICON_NOTES = 4;
// An address as committed or shown: at most this many UTF-16 units (contract §7.4 rule 7).
// A longer one is never loaded for the shell and never committed for a page; where a page
// has one anyway, the event carries one unit more than the bound, which the shell's schema
// turns into the fault of that tab (`url_too_long`).
const MAX_URL = 8192;
const MAX_TITLE = 1024;
// A dialog's message is never cut (the user decides on it): over the shell's bound of
// 1,024 units the shell refuses the dialog without UI. This only bounds the line.
const MAX_DIALOG_SENT = 2048;
// What the shell may load: the addresses it can show as committed.
const SHELL_SCHEMES = new Set(["http", "https"]);
// A navigation command is answered at the latest after this long.
const NAVIGATION_DEADLINE_MS = 60000;
// How often the host loads a command's address again when its load was lost (Target.reconsider).
const MAX_RELOADS = 3;
// How many of a tab's document loads the parent keeps a record of (Target.loads).
const MAX_LOADS = 64;
// A channel that ended without a failure of its own: stopped, replaced, or handed on.
const NOT_FAILURES = new Set([Cr.NS_BINDING_ABORTED, Cr.NS_BINDING_REDIRECTED, Cr.NS_BINDING_RETARGETED,
  Cr.NS_BINDING_CANCELLED_OLD_LOAD]);
// How long an active window may owe a paint or its first exported frame before
// the host asks it to paint again (Target.schedulePaintCheck).
const WINDOW_PAINT_NUDGE_MS = 250;
// A page with a beforeunload handler is left when the shell has not answered by then.
const BEFORE_UNLOAD_TIMEOUT_MS = 10000;
// GPU-process losses within the window after which the engine stops instead of restarting.
const GPU_LOSS_LIMIT = 3;
const GPU_LOSS_WINDOW_MS = 60000;
const PROTECTIONS_DEADLINE_MS = 15000;
// Firefox's telemetry library is started off the start path and away from the user's
// hands: once the shell has sent no command for TELEMETRY_QUIET_MS, at the latest
// TELEMETRY_LATEST_MS after `hello`. Until it runs, every metric call in this process is
// queued in memory (Glean keeps up to 1,000,000 tasks). Its start works on a thread of its
// own: a quit in the first moments after it waits TELEMETRY_SETTLE_MS.
const TELEMETRY_QUIET_MS = 5000;
const TELEMETRY_LATEST_MS = 60000;
// The shell allows two seconds for the entire shutdown. Leave one for
// closing targets, flushing the channel and shutting down XPCOM.
const TELEMETRY_SETTLE_MS = 1000;
// Prompter.sys.mjs prompt types the embedder answers. Everything else (HTTP auth, select)
// is refused, which is the fail-closed answer. beforeunload does not come this way: see
// PromptCollection below.
const DIALOG_TYPES = { alert: "alert", alertCheck: "alert", confirm: "confirm", confirmCheck: "confirm", prompt: "prompt" };
// Six revocations of Firefox's bundled OneCRL (security/manager/ssl/tests/unit/
// test_onecrl_loads_bundle.js): the startup gate requires cert_storage to enforce all of
// them before any content loads. Check them against that file on every Firefox rebase.
const ONECRL_ISSUER = "MFYxCzAJBgNVBAYTAklOMSUwIwYDVQQKDBxlTXVkaHJhIFRlY2hub2xvZ2llcyBMaW1pdGVkMSAwHgYDVQQDDBdlbVNpZ24gUm9vdCBUTFMgQ0EgLSBHMw==";
const ONECRL_SERIALS = [
  "00a4aee678f23362b4c0e460b772f214", "6cada367fb1c100088120ea202d568",
  "00c7c41efe92d825f05eae841a4a82c1", "588b2e3c2bb8cda13e1a1209254321",
  "296926c227a3a1526392b19482a504", "008009928a64107601af05fa2f19f109",
];

// engine-surface-v2 (contract §5): the kinds this file sees or sends, as the exporter
// passes them (hex of kind u16 + body, little-endian).
const KIND = {
  heartbeat: 0x0002, textInput: 0x0021, inputAck: 0x0022,
  beginFrame: 0x8011, targetConfig: 0x8012, pointer: 0x8020, wheel: 0x8021, key: 0x8022,
  gesture: 0x8023, imeSetComposition: 0x8030, imeCommit: 0x8031, imeFinish: 0x8032,
  imeCancel: 0x8033, drag: 0x8040,
};
// Capabilities offered in CONNECT: IME. No external begin-frame (the compositor paces
// itself at TARGET_CONFIG's rate), no popup surfaces, cursors, drag or fences.
const CAPABILITIES = 8;
const VERDICT = { notConsumed: 0, consumed: 1, dropped: 2 };
const CONFIG_VISIBLE = 1, CONFIG_FOCUSED = 2, CONFIG_OCCLUDED = 4;
// Same page-zoom steps as the native WebKit host. Chrome/backing scale
// remains independent of the remote browser's full layout zoom.
const PAGE_ZOOM = [25, 33, 50, 67, 75, 80, 90, 100, 110, 125, 150, 175, 200, 250, 300, 400, 500];
// Wire modifier bits -> nsIDOMWindowUtils MODIFIER_* and the key that carries each.
const MODIFIERS = [
  { bit: 1, dom: 0x0004, name: "shift", key: "Shift", code: "ShiftLeft" },
  { bit: 2, dom: 0x0002, name: "control", key: "Control", code: "ControlLeft" },
  { bit: 4, dom: 0x0001, name: "alt", key: "Alt", code: "AltLeft" },
  { bit: 8, dom: 0x0008, name: "command", key: "Meta", code: "MetaLeft" },
];
const TEXT_MODES = { none: 0, text: 1, password: 2, number: 3, email: 4, url: 5, tel: 6, search: 7 };
const INPUT_MODES = { numeric: "number", decimal: "number", number: "number", email: "email", url: "url", tel: "tel", search: "search" };

/**
 * A key as the wire names it (a USB HID usage of page 7, the W3C `code`) -> what Gecko's
 * text input processor wants: the DOM code, the DOM key and the legacy key code.
 * `plain` and `shifted` are the characters of a US layout, used only when the shell sent
 * no text with the key (a shortcut, a key held with Control or Command).
 */
const HID = new Map();
{
  const add = (usage, code, keyCode, plain, shifted) => HID.set(usage, { code, keyCode, plain, shifted });
  for (let i = 0; i < 26; i++) {
    const letter = String.fromCharCode(65 + i);
    add(0x04 + i, "Key" + letter, 65 + i, letter.toLowerCase(), letter);
  }
  ")!@#$%^&*(".split("").forEach((shifted, digit) => add(digit ? 0x1d + digit : 0x27, "Digit" + digit, 48 + digit, String(digit), shifted));
  for (let i = 1; i <= 12; i++) {
    add(0x39 + i, "F" + i, 111 + i);
  }
  const named = {
    0x28: ["Enter", 13], 0x29: ["Escape", 27], 0x2a: ["Backspace", 8], 0x2b: ["Tab", 9], 0x39: ["CapsLock", 20],
    0x49: ["Insert", 45], 0x4a: ["Home", 36], 0x4b: ["PageUp", 33], 0x4c: ["Delete", 46], 0x4d: ["End", 35],
    0x4e: ["PageDown", 34], 0x4f: ["ArrowRight", 39], 0x50: ["ArrowLeft", 37], 0x51: ["ArrowDown", 40],
    0x52: ["ArrowUp", 38],
  };
  for (const [usage, [code, keyCode]] of Object.entries(named)) {
    add(Number(usage), code, keyCode);
  }
  const printable = {
    0x2c: ["Space", 32, " ", " "], 0x2d: ["Minus", 173, "-", "_"], 0x2e: ["Equal", 61, "=", "+"],
    0x2f: ["BracketLeft", 219, "[", "{"], 0x30: ["BracketRight", 221, "]", "}"], 0x31: ["Backslash", 220, "\\", "|"],
    0x33: ["Semicolon", 59, ";", ":"], 0x34: ["Quote", 222, "'", '"'], 0x35: ["Backquote", 192, "`", "~"],
    0x36: ["Comma", 188, ",", "<"], 0x37: ["Period", 190, ".", ">"], 0x38: ["Slash", 191, "/", "?"],
  };
  for (const [usage, [code, keyCode, plain, shifted]] of Object.entries(printable)) {
    add(Number(usage), code, keyCode, plain, shifted);
  }
}

// Diagnostics go nowhere in a product run: a web page must not find a way to write into
// the stream the shell keeps as the host's log. GECKO_HOST_LOG=1 turns them on.
let logFd = null;
function log(...args) {
  if (logFd === null) {
    logFd = Services.env.get("GECKO_HOST_LOG") == "1" ? 2 : -1;
  }
  if (logFd >= 0 && GeckoHost.channel) {
    GeckoHost.channel.writeRaw(logFd, new TextEncoder().encode("gecko-host: " + args.join(" ").slice(0, 2000) + "\n"));
  }
}

/**
 * The control channel: one socket for both directions. Commands are newline-delimited
 * JSON, read on a worker (the first line, `init`, on the calling thread: see readFirst).
 * Events are JSON lines written from the main thread without ever blocking it: the
 * descriptor is non-blocking, what the socket does not take is queued, and a queue that
 * passes MAX_QUEUED_BYTES means the shell stopped reading (onClosed).
 *
 * A page chooses how often its tab makes events, so what waits of one tab is bounded
 * whatever the page does (contract §7.4: nothing a page drives is fatal by rate):
 *   - An event written with a `key` replaces a waiting one of the same key: the latest
 *     state of a document wins, and the queue holds at most one of each per document.
 *   - A `commit` drops what still waits of the tab's older documents. The shell drops
 *     those itself once the newer commit applies, and collapses a run of commits to the
 *     last (§7.4); events that carry a navigation id of the shell stay, they settle its
 *     commands.
 *   - A tab whose events still pass MAX_QUEUED_TARGET_BYTES is ended alone (onFlood).
 */
class Channel {
  constructor(fd, onLine, onClosed, onFlood) {
    this.fd = fd;
    this.onLine = onLine;
    this.onClosed = onClosed;
    this.onFlood = onFlood;
    this.queue = []; // { bytes, key, begun, target, gen, keep }
    this.queuedBytes = 0;
    this.queuedOf = new Map(); // target id → bytes of its events that wait
    this.encoder = new TextEncoder();
    this.decoder = new TextDecoder("utf-8", { fatal: true });
    this.pending = new Uint8Array(0);
    const { ctypes } = lazy;
    const linux = Services.appinfo.OS == "Linux";
    this.again = linux ? 11 : 35; // EAGAIN
    this.libc = ctypes.open(linux ? "libc.so.6" : ctypes.libraryName("System"));
    this.cWrite = this.libc.declare("write", ctypes.default_abi, ctypes.ssize_t,
      ctypes.int, ctypes.voidptr_t, ctypes.size_t);
    this.cRead = this.libc.declare("read", ctypes.default_abi, ctypes.ssize_t,
      ctypes.int, ctypes.voidptr_t, ctypes.size_t);
    this.pollfd = new ctypes.StructType("pollfd",
      [{ fd: ctypes.int }, { events: ctypes.short }, { revents: ctypes.short }]);
    this.cPoll = this.libc.declare("poll", ctypes.default_abi, ctypes.int,
      this.pollfd.ptr, ctypes.unsigned_int, ctypes.int);
    const fcntl = this.libc.declare("fcntl", ctypes.default_abi, ctypes.int, ctypes.int, ctypes.int, "...");
    // Gecko starts its children with POSIX_SPAWN_CLOEXEC_DEFAULT; close-on-exec also
    // covers anything else in this process that ever calls exec.
    if (fcntl(fd, 2 /* F_SETFD */, ctypes.int(1 /* FD_CLOEXEC */)) != 0) {
      throw new Error("cannot mark the control channel close-on-exec");
    }
    const flags = fcntl(fd, 3 /* F_GETFL */);
    if (flags < 0 || fcntl(fd, 4 /* F_SETFL */, ctypes.int(flags | (linux ? 0x800 : 4) /* O_NONBLOCK */)) != 0) {
      throw new Error("cannot make the control channel non-blocking");
    }
  }

  /**
   * The first line, read here and now. The supervisor writes `init` right after the spawn,
   * long before this code runs, so the read does not wait; `hello` can then leave without
   * a worker thread having started. Null when no whole line came within `timeoutMs`.
   */
  readFirst(timeoutMs) {
    const state = new this.pollfd({ fd: this.fd, events: 1 /* POLLIN */, revents: 0 });
    const deadline = Date.now() + timeoutMs;
    const buffer = new ArrayBuffer(MAX_LINE);
    for (;;) {
      const end = this.pending.indexOf(10);
      if (end >= 0) {
        const line = this.pending.subarray(0, end);
        this.pending = this.pending.slice(end + 1);
        return JSON.parse(this.decoder.decode(line));
      }
      const left = deadline - Date.now();
      if (left <= 0 || this.pending.length > MAX_LINE) {
        return null;
      }
      if (this.cPoll(state.address(), 1, Math.min(left, 100)) <= 0) {
        continue;
      }
      const count = Number(this.cRead(this.fd, buffer, buffer.byteLength));
      if (count == 0 || (count < 0 && lazy.ctypes.errno != this.again && lazy.ctypes.errno != 4 /* EINTR */)) {
        return null;
      }
      if (count > 0) {
        this.take(new Uint8Array(buffer, 0, count), false);
      }
    }
  }

  /** Appends bytes that were read; with `parse`, hands every whole line to onLine. */
  take(chunk, parse) {
    const joined = new Uint8Array(this.pending.length + chunk.length);
    joined.set(this.pending);
    joined.set(chunk, this.pending.length);
    this.pending = joined;
    if (!parse) {
      return;
    }
    let start = 0;
    for (let end = joined.indexOf(10, start); end >= 0; end = joined.indexOf(10, start)) {
      const line = joined.subarray(start, end);
      start = end + 1;
      if (line.length + 1 > MAX_LINE) {
        this.onLine(null, "line_too_long");
        return;
      }
      let message;
      try {
        message = JSON.parse(this.decoder.decode(line));
      } catch (error) {
        this.onLine(null, "malformed_json");
        return;
      }
      this.onLine(message, null);
    }
    this.pending = joined.slice(start);
    if (this.pending.length > MAX_LINE) {
      this.onLine(null, "line_too_long");
    }
  }

  /** Every later line: read on a worker, parsed here. */
  listen() {
    this.worker = new ChromeWorker("resource://gecko-host/pipe-worker.js");
    this.worker.onmessage = ({ data }) => {
      if (data.closed) {
        this.onClosed("control_closed");
      } else {
        this.take(new Uint8Array(data.bytes), true);
      }
    };
    this.worker.onerror = () => this.onClosed("control_failed");
    this.worker.postMessage({ fd: this.fd, linux: Services.appinfo.OS == "Linux" });
    this.take(new Uint8Array(0), true); // lines that came with the first one
  }

  /** Bytes the descriptor took now (0 when it is full), or -1 when the peer is gone. */
  writeRaw(fd, bytes) {
    const count = Number(this.cWrite(fd, bytes, bytes.length));
    if (count >= 0) {
      return count;
    }
    const errno = lazy.ctypes.errno;
    return errno == this.again || errno == 4 /* EINTR */ ? 0 : -1;
  }

  /** One event: a JSON object on a line of its own. `key`: see the class comment. */
  write(event, key = null) {
    const line = this.encoder.encode(JSON.stringify(event) + "\n");
    if (line.length > MAX_LINE) {
      throw new Error("event exceeds the line bound: " + event.event);
    }
    const target = Number.isSafeInteger(event.target) ? event.target : 0;
    const gen = Number.isSafeInteger(event.gen) ? event.gen : 0;
    if (key) {
      this.dropWaiting(item => item.key == key);
    }
    if (target && event.event == "commit") {
      this.dropWaiting(item => item.target == target && !item.keep && item.gen < gen);
    }
    // Never dropped: what answers the shell's own navigation, and the end of a tab.
    const keep = !target || !!event.nav || event.event == "content_crash";
    this.enqueue(line, { key, target, gen, keep });
  }

  /** A whole line joins the queue; `target` is the tab whose share it counts against. */
  enqueue(bytes, { key = null, target = 0, gen = 0, keep = true } = {}) {
    this.queue.push({ bytes, key, begun: false, target, gen, keep });
    this.count(target, bytes.length);
    this.drain();
    if (target && this.queuedOf.get(target) > MAX_QUEUED_TARGET_BYTES) {
      this.dropWaiting(item => item.target == target && !item.keep);
      this.onFlood(target);
    }
    if (this.queuedBytes > MAX_QUEUED_BYTES) {
      this.dropWaiting(() => true);
      this.onClosed("control_stalled");
    }
  }

  count(target, bytes) {
    this.queuedBytes += bytes;
    if (target) {
      const left = (this.queuedOf.get(target) || 0) + bytes;
      if (left > 0) {
        this.queuedOf.set(target, left);
      } else {
        this.queuedOf.delete(target);
      }
    }
  }

  /**
   * Takes the waiting lines that `match` out of the queue. Not a line that has begun to
   * leave: half of it is with the shell already, and it stays whole.
   */
  dropWaiting(match) {
    this.queue = this.queue.filter(item => {
      if (item.begun || !match(item)) {
        return true;
      }
      this.count(item.target, -item.bytes.length);
      return false;
    });
  }

  drain() {
    while (this.queue.length) {
      const item = this.queue[0];
      const count = this.writeRaw(this.fd, item.bytes);
      if (count < 0) {
        this.queue = [];
        this.queuedBytes = 0;
        this.queuedOf.clear();
        this.onClosed("control_closed");
        return;
      }
      this.count(item.target, -count);
      if (count < item.bytes.length) {
        if (count) {
          item.bytes = item.bytes.subarray(count);
          item.begun = true;
        }
        if (!this.timer) {
          this.timer = lazy.setTimeout(() => {
            this.timer = null;
            this.drain();
          }, 2);
        }
        return;
      }
      this.queue.shift();
    }
  }

  /** Before exit: gives queued events up to `budgetMs` to leave. */
  flush(budgetMs) {
    const deadline = Date.now() + budgetMs;
    while (this.queue.length && Date.now() < deadline) {
      this.drain();
    }
  }
}

/** Little-endian fields of one surface message body. */
class Body {
  constructor(bytes) {
    this.view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    this.at = 0;
  }
  u8() { return this.view.getUint8(this.at++); }
  u16() { return this.view.getUint16((this.at += 2) - 2, true); }
  u32() { return this.view.getUint32((this.at += 4) - 4, true); }
  i32() { return this.view.getInt32((this.at += 4) - 4, true); }
  /** Target ids, generations and sequences stay below 2^53 (the control schema's bound). */
  u64() { return Number(this.view.getBigUint64((this.at += 8) - 8, true)); }
  skip(count) { this.at += count; }
}

function toHex(bytes) {
  return Array.from(bytes, byte => byte.toString(16).padStart(2, "0")).join("");
}

/** An address for an event: whole, or cut to one unit over the bound (see MAX_URL). */
function address(url) {
  return url.length > MAX_URL ? url.slice(0, MAX_URL + 1) : url;
}

/**
 * Runs in the content process, next to the top document of a target, and reports the
 * first paint of each document that shows the document: MozAfterPaint fires after the
 * compositor has taken that paint. It is a frame script from a data: URL because the
 * content sandbox cannot read this application's directory (only Firefox's own bundle),
 * and it stays that way. The parent checks what it says (Target.onPainted).
 *
 * Which paint counts. Gecko paints a new document before it draws it: until its first
 * layout is done (or a timer ends) painting is "suppressed" and a paint has the background
 * only. While that lasts the window can still show the page that was left: when that page
 * went into the back-forward cache and the new one lives in another process, Gecko keeps
 * the old page's layers in the window until the new document's painting is unsuppressed
 * (nsSubDocumentFrame's retained paint data, PBrowser ReadyToReplaceRetainedPaint). A
 * suppressed paint is therefore no first paint. Gecko announces the end of suppression
 * with the observer notification "before-first-paint", before the paint that follows; a
 * document taken from the back-forward cache gets it again (PresShell::Thaw). So a paint
 * counts when it began after that notification for the current document.
 */
const FRAME_SCRIPT = "data:text/javascript;charset=utf-8," + encodeURIComponent(`"use strict";
let reported = 0; // the document whose first paint was reported
let ready = 0; // the document Gecko has begun to draw (its painting is unsuppressed)
// The last paint transaction that does not count for the current document: those of the
// documents before it (when one of them is composited late, Gecko fires MozAfterPaint in
// the document that is current by then) and its own from before it was drawn. A document's
// transactions are numbered after its predecessor's
// (WebRenderLayerManager::SetTransactionIdAllocator).
let before = 0;
const lastTransaction = () => {
  try {
    before = Math.max(before, content.windowUtils.lastTransactionId);
  } catch (error) {}
};
const drawn = {
  QueryInterface: ChromeUtils.generateQI(["nsIObserver", "nsISupportsWeakReference"]),
  observe(subject) {
    if (content && subject === content.document && content.windowGlobalChild) {
      // Also a document that comes back from the back-forward cache: the script instance
      // that reported it before it left shows it again (its frame loader was kept with the
      // history entry), and it has a first paint again.
      ready = content.windowGlobalChild.innerWindowId;
      reported = 0;
      lastTransaction();
    }
  },
};
Cc["@mozilla.org/observer-service;1"].getService(Ci.nsIObserverService).addObserver(drawn, "before-first-paint", true);
addEventListener("pagehide", event => {
  if (content && event.target === content.document) {
    ready = 0; // put away (Gecko suppresses its painting again) or gone
    lastTransaction();
  }
}, true);
addEventListener("MozAfterPaint", event => {
  const id = content && content.windowGlobalChild ? content.windowGlobalChild.innerWindowId : 0;
  if (event.target !== content || !id || id != ready || id == reported || !(event.transactionId > before)) {
    return;
  }
  reported = id;
  sendAsyncMessage("GeckoHost:Painted", { id });
}, true);
// A load of the tab's document from anything but http, https or about: is stopped where it
// starts: a page's blob: URL, a data: document Gecko allows as one (JSON, an image), a
// resource: file made accessible to content. The shell's record has no address for such a
// document and would close the tab at its commit; stopped here, the page stays as it is.
// A frame may load them. javascript: runs in the document and commits nothing of its own.
// Cancelling at the start of the request is the point Gecko's document channel checks
// before it asks the parent for anything.
const TAB_SCHEMES = ["http", "https", "about", "javascript"];
const refuseOtherSchemes = {
  QueryInterface: ChromeUtils.generateQI(["nsIWebProgressListener", "nsISupportsWeakReference"]),
  onStateChange(progress, request, flags) {
    try {
      if (progress.isTopLevel && (flags & Ci.nsIWebProgressListener.STATE_START)) {
        const uri = request.QueryInterface(Ci.nsIChannel).URI;
        if (!TAB_SCHEMES.some(scheme => uri.schemeIs(scheme))) {
          request.cancel(Components.results.NS_BINDING_ABORTED);
        }
      }
    } catch (error) {}
  },
  onLocationChange() {}, onProgressChange() {}, onStatusChange() {}, onSecurityChange() {}, onContentBlockingEvent() {},
};
docShell.QueryInterface(Ci.nsIInterfaceRequestor).getInterface(Ci.nsIWebProgress)
  .addProgressListener(refuseOtherSchemes, Ci.nsIWebProgress.NOTIFY_STATE_DOCUMENT);
// The site icon of the top document. Fetched here as Firefox fetches a tab icon (the
// document's principal, the favicon content policy, no script, no sign-in prompt), decoded
// and scaled here by Gecko's image tools, and sent as raw pixels: the parent checks the
// document and the size and decodes nothing. At most ICON_LOADS fetches per document and
// ICON_BYTES per file, so a page that keeps changing its icon costs a bounded amount.
const ICON_MIN = 16, ICON_MAX = 64, ICON_BYTES = 1024 * 1024, ICON_LOADS = 8, ICON_WAIT_MS = 400;
let iconDocument = 0, iconLoads = 0, iconTimer = null, iconChannel = null, iconSent = "";
const iconCandidates = doc => {
  const found = [];
  for (const link of doc.querySelectorAll("link[rel][href]")) {
    const rel = " " + String(link.getAttribute("rel")).toLowerCase().replace(/\\s+/g, " ") + " ";
    if (!rel.includes(" icon ") || rel.includes(" mask-icon ")) continue;
    const type = String(link.getAttribute("type") || "").toLowerCase();
    let size = 0;
    for (const part of String(link.getAttribute("sizes") || "").toLowerCase().split(/\\s+/)) {
      const side = parseInt(part, 10);
      if (side > 0) size = size && Math.abs(size - 64) <= Math.abs(side - 64) ? size : side;
    }
    // A raster from the same page is preferred to a vector icon, which has to be drawn first.
    const vector = type.includes("svg") || /\\.svg([?#]|$)/i.test(link.href);
    found.push({ href: link.href, rank: (vector ? 1000 : 0) + (size ? Math.abs(size - 64) : 200) });
  }
  found.sort((a, b) => a.rank - b.rank);
  const urls = found.map(entry => entry.href);
  try {
    if (/^https?:$/.test(doc.location.protocol)) urls.push(new content.URL("/favicon.ico", doc.location.href).href);
  } catch (error) {}
  return urls.filter((url, index) => /^(https?:|data:image\\/)/i.test(url) && urls.indexOf(url) == index).slice(0, 3);
};
const iconPixels = (buffer, channel) => {
  const tools = Cc["@mozilla.org/image/tools;1"].getService(Ci.imgITools);
  const bytes = new Uint8Array(buffer);
  let type = "";
  try {
    type = Cc["@mozilla.org/image/loader;1"].createInstance(Ci.nsIContentSniffer).getMIMETypeFromContent(channel, bytes, bytes.length);
  } catch (error) {}
  if (!/^image\\/(png|x-icon|vnd\\.microsoft\\.icon|jpeg|gif|webp|bmp|avif)$/.test(type)) return null;
  const image = tools.decodeImageFromArrayBuffer(buffer, type);
  if (!(image.width > 0 && image.height > 0)) return null;
  // The image's own size where that fits, so a small icon is not blown up and a large one stays sharp.
  // A picture that is not square keeps its proportions, centred on a transparent square.
  const longest = Math.max(image.width, image.height);
  const ICON_SIDE = Math.min(ICON_MAX, Math.max(ICON_MIN, longest));
  const wide = Math.max(1, Math.round(image.width * ICON_SIDE / longest));
  const high = Math.max(1, Math.round(image.height * ICON_SIDE / longest));
  const stream = tools.encodeScaledImage(image, "image/bmp", wide, high, "bpp=32;version=5");
  const reader = Cc["@mozilla.org/binaryinputstream;1"].createInstance(Ci.nsIBinaryInputStream);
  reader.setInputStream(stream);
  const bmp = new Uint8Array(reader.readByteArray(reader.available()));
  const view = new DataView(bmp.buffer);
  const offset = view.getUint32(10, true), width = view.getInt32(18, true), height = view.getInt32(22, true);
  const row = wide * 4;
  if (view.getUint16(28, true) != 32 || width != wide || Math.abs(height) != high || offset + row * high > bmp.length) return null;
  const out = new Uint8Array(ICON_SIDE * ICON_SIDE * 4);
  const left = (ICON_SIDE - wide) >> 1, top = (ICON_SIDE - high) >> 1;
  for (let y = 0; y < high; y++) {
    const from = offset + (height > 0 ? high - 1 - y : y) * row; // a positive height is stored bottom-up
    out.set(bmp.subarray(from, from + row), ((top + y) * ICON_SIDE + left) * 4);
  }
  return out;
};
// A vector icon. The bytes this host fetched itself are shown as an image, a mode in which Gecko
// runs no script and loads nothing else, and drawn on a canvas that is never put in the page.
const ICON_VECTOR_BYTES = 256 * 1024, ICON_VECTOR_MS = 3000;
// Held until each drawing ends: an unreferenced image or timer could be collected and never report.
const iconVectors = new Set();
const isVector = (bytes, channel) => {
  let type = "";
  try { type = String(channel.contentType || ""); } catch (error) {}
  let head = "";
  for (let i = 0; i < Math.min(bytes.length, 1024); i++) head += String.fromCharCode(bytes[i]);
  return bytes.length <= ICON_VECTOR_BYTES && (type == "image/svg+xml" || head.includes("<svg"));
};
const vectorPixels = (id, bytes, done) => {
  let finished = false;
  const job = { img: null, timer: null };
  const finish = pixels => {
    if (finished) return;
    finished = true;
    iconVectors.delete(job);
    if (job.timer) { try { job.timer.cancel(); } catch (error) {} }
    done(pixels);
  };
  try {
    const doc = content.document, HTML = "http://www.w3.org/1999/xhtml";
    const img = doc.createElementNS(HTML, "img");
    job.img = img;
    iconVectors.add(job);
    let text = "";
    for (let i = 0; i < bytes.length; i += 8192) text += String.fromCharCode.apply(null, bytes.subarray(i, i + 8192));
    img.addEventListener("load", () => {
      try {
        const w = img.naturalWidth || ICON_MAX, h = img.naturalHeight || ICON_MAX, longest = Math.max(w, h);
        const side = Math.min(ICON_MAX, Math.max(ICON_MIN, longest));
        const wide = Math.max(1, Math.round(w * side / longest)), high = Math.max(1, Math.round(h * side / longest));
        const canvas = doc.createElementNS(HTML, "canvas");
        canvas.width = side;
        canvas.height = side;
        const context = canvas.getContext("2d");
        context.drawImage(img, (side - wide) >> 1, (side - high) >> 1, wide, high);
        const rgba = context.getImageData(0, 0, side, side).data;
        const out = new Uint8Array(side * side * 4);
        for (let i = 0; i < out.length; i += 4) {
          out[i] = rgba[i + 2]; out[i + 1] = rgba[i + 1]; out[i + 2] = rgba[i]; out[i + 3] = rgba[i + 3];
        }
        finish(out);
      } catch (error) { iconNote(id, "vector draw", error); finish(null); }
    }, { once: true });
    img.addEventListener("error", () => { iconNote(id, "vector not shown"); finish(null); }, { once: true });
    const timer = Cc["@mozilla.org/timer;1"].createInstance(Ci.nsITimer);
    job.timer = timer;
    timer.initWithCallback({ notify() { iconNote(id, "vector timeout"); finish(null); } }, ICON_VECTOR_MS, Ci.nsITimer.TYPE_ONE_SHOT);
    img.src = "data:image/svg+xml;base64," + btoa(text);
  } catch (error) { iconNote(id, "vector", error); finish(null); }
};
// Why a candidate was not used, for the host's log: the parent bounds and cleans what it prints.
const iconNote = (id, stage, error) => {
  try { sendAsyncMessage("GeckoHost:IconNote", { id, note: stage + (error ? ": " + String(error.name || error) : "") }); } catch (e) {}
};
const loadIcon = (id, urls) => {
  const doc = content && content.document;
  if (!doc || !content.windowGlobalChild || content.windowGlobalChild.innerWindowId != id || !urls.length || iconLoads >= ICON_LOADS) return;
  iconLoads++;
  const next = () => loadIcon(id, urls.slice(1));
  let channel;
  try {
    const io = Cc["@mozilla.org/network/io-service;1"].getService(Ci.nsIIOService);
    channel = io.newChannelFromURI(io.newURI(urls[0]), doc, doc.nodePrincipal, doc.nodePrincipal,
      Ci.nsILoadInfo.SEC_ALLOW_CROSS_ORIGIN_INHERITS_SEC_CONTEXT | Ci.nsILoadInfo.SEC_DISALLOW_SCRIPT,
      Ci.nsIContentPolicy.TYPE_INTERNAL_IMAGE_FAVICON);
    if (channel instanceof Ci.nsIHttpChannel) {
      channel.QueryInterface(Ci.nsIHttpChannelInternal).blockAuthPrompt = true;
      const referrer = Cc["@mozilla.org/referrer-info;1"].createInstance(Ci.nsIReferrerInfo);
      referrer.initWithDocument(doc);
      channel.referrerInfo = referrer;
    }
    channel.loadFlags |= Ci.nsIRequest.LOAD_BACKGROUND;
    if (channel instanceof Ci.nsIPrivateBrowsingChannel && doc.nodePrincipal.privateBrowsingId > 0) channel.setPrivate(true);
  } catch (error) { iconNote(id, "channel", error); next(); return; }
  const chunks = [];
  let size = 0;
  iconChannel = channel;
  try {
    channel.asyncOpen({
      QueryInterface: ChromeUtils.generateQI(["nsIStreamListener", "nsIRequestObserver"]),
      onStartRequest() {},
      onDataAvailable(request, stream, at, count) {
        size += count;
        if (size > ICON_BYTES) { request.cancel(Components.results.NS_ERROR_FILE_TOO_BIG); return; }
        const reader = Cc["@mozilla.org/binaryinputstream;1"].createInstance(Ci.nsIBinaryInputStream);
        reader.setInputStream(stream);
        chunks.push(new Uint8Array(reader.readByteArray(count)));
      },
      onStopRequest(request, status) {
        if (iconChannel !== channel) return; // a newer load took over
        iconChannel = null;
        let pixels = null, vector = null;
        const deliver = found => {
          if (!content || !content.windowGlobalChild || content.windowGlobalChild.innerWindowId != id) return;
          if (!found) { next(); return; }
          const key = id + ":" + found.join(",");
          if (key != iconSent) {
            iconSent = key;
            sendAsyncMessage("GeckoHost:Icon", { id, bgra: found });
          }
        };
        try {
          const ok = Components.isSuccessCode(status) && size > 0 && size <= ICON_BYTES &&
            (!(channel instanceof Ci.nsIHttpChannel) || channel.requestSucceeded);
          if (ok) {
            const all = new Uint8Array(size);
            let at = 0;
            for (const chunk of chunks) { all.set(chunk, at); at += chunk.length; }
            pixels = iconPixels(all.buffer, channel);
            if (!pixels && isVector(all, channel)) vector = all;
            else if (!pixels) iconNote(id, "not an image this host reads");
          } else {
            iconNote(id, "load " + (status >>> 0).toString(16) + " bytes " + size);
          }
        } catch (error) { iconNote(id, "decode", error); }
        if (vector && content && content.windowGlobalChild && content.windowGlobalChild.innerWindowId == id) {
          vectorPixels(id, vector, deliver);
          return;
        }
        deliver(pixels);
      },
    });
  } catch (error) { iconChannel = null; iconNote(id, "open", error); next(); }
};
const scheduleIcon = resend => {
  const id = content && content.windowGlobalChild ? content.windowGlobalChild.innerWindowId : 0;
  if (!id) return;
  if (id != iconDocument) { iconDocument = id; iconLoads = 0; iconSent = ""; }
  if (resend) iconSent = "";
  if (iconTimer) return;
  // The host's own timer: a page's timers are slowed or stopped while its tab is hidden.
  iconTimer = Cc["@mozilla.org/timer;1"].createInstance(Ci.nsITimer);
  iconTimer.initWithCallback({ notify() {
    iconTimer = null;
    const now = content && content.windowGlobalChild ? content.windowGlobalChild.innerWindowId : 0;
    if (!now || now != iconDocument || !/^https?:$/.test(content.document.location.protocol)) return;
    if (iconChannel) { const old = iconChannel; iconChannel = null; try { old.cancel(Components.results.NS_BINDING_ABORTED); } catch (error) {} }
    let urls = [];
    try { urls = iconCandidates(content.document); } catch (error) { iconNote(now, "candidates", error); }
    loadIcon(now, urls);
  } }, ICON_WAIT_MS, Ci.nsITimer.TYPE_ONE_SHOT);
};
addEventListener("DOMContentLoaded", event => { if (content && event.target === content.document) scheduleIcon(false); }, true);
// Also a page that comes back from the back-forward cache: its icon is sent again.
addEventListener("pageshow", event => { if (content && event.target === content.document) scheduleIcon(event.persisted); }, true);
for (const name of ["DOMLinkAdded", "DOMLinkChanged", "DOMHeadElementParsed"]) {
  addEventListener(name, event => {
    if (content && event.target && event.target.ownerDocument === content.document && content.document.readyState != "loading") scheduleIcon(false);
  }, true);
}
`);

/**
 * One browser target: a headless chrome window with a single remote <browser>.
 *
 * Its generation names the document in the tab: 1 is the blank document a new target
 * starts with, which is never reported; every commit adds one, so the first commit the
 * shell hears of is generation 2.
 */
class Target {
  constructor(host) {
    this.host = host;
    this.id = 0; // the shell's id; 0 for the spare window no target has taken yet
    this.gen = 1;
    this.visible = true; // the shell's `visible` (create, visibility)
    // The newest TARGET_CONFIG; `seq` 0 until the first arrives (no frame leaves before).
    this.config = { seq: 0, width: 1280, height: 800, scale120: 120, flags: CONFIG_VISIBLE, frameRate: 60 };
    this.buttons = 0;
    this.activeModifiers = new Set();
    this.navigation = null; // the newest command that is not answered yet (Target.navigate)
    this.settled = null; // { url, options, seq, reloads }: the command answered last, while its page is the newest load
    this.failed = null; // { nav, url, status }: the load that last failed (an error page may follow)
    this.failedLoad = null; // nsIURI: the document load the parent's own network stack saw fail last (Host.watchLoads)
    this.answeredLoad = null; // nsIURI: the document load the parent's network stack got a response for last
    this.loads = []; // the parent's own record of the tab's document loads, oldest first (Host.watchLoads)
    this.loadSeq = 0;
    this.frames = 0; // remoteness notifications, not a count of distinct processes
    this.errorOf = null; // { uri, byShell }: the load whose error document is committed
    this.loading = false;
    this.closing = false;
    this.painted = true; // the initial blank document has nothing to wait for
    this.documentPainted = true; // the committed document reported a paint that shows it
    this.presented = false; // a frame of the committed document went to the shell
    this.windowPaintAfter = 0; // the window's last paint transaction when that report came
    this.paintTimer = null;
    this.documentWindowId = 0; // inner window id of the committed document
    this.pendingSecurity = null;
    this.address = null; // the address last passed on for it (nsIURI)
    this.firstRetry = null; // uncommitted user request, only for explicit reload after a loss
    this.violated = false; // its content process broke the protocol: nothing more from it
    this.crashed = false; // its content process is gone; the next load gives it a new one
    this.lastInputSeq = 0;
    this.coalesced = new Map();
  }

  /**
   * The lifecycle rule (contract §21.9): this host never freezes ("background only"). A hidden
   * target's docShell is inactive and Gecko throttles it (background timer and budget
   * throttling); nothing freezes it. Gecko's own suspension (`dom.suspend_inactive.enabled`)
   * stops only timers, idle callbacks and workers, not message or network events, and it decides
   * by itself without seeing connections or an agent's hold; a real freeze needs a Gecko patch
   * (findings m2-hidden-tabs.md). So `freezable` is false, no awake reasons are reported (they
   * would change nothing), and the shell's `freeze` is refused as unsupported.
   */
  reportLife(refused) {
    if (!this.browser || !this.gen) {
      return;
    }
    const state = this.browser.docShellIsActive ? "running" : "background";
    if (!refused && state == this.lastLife) {
      return;
    }
    this.lastLife = state;
    const fields = { state, awake: [], freezable: false };
    if (refused) {
      fields.refused = refused;
    }
    this.emit("lifecycle", fields);
  }

  emit(event, fields = {}) {
    if (!this.id || (this.violated && event != "content_crash")) {
      return;
    }
    this.host.emit({ event, target: this.id, gen: this.gen, ...fields });
  }

  /** At most one `event` per COALESCE_MS reaches the shell: the first at once, then the newest. */
  emitLatest(event, fields) {
    let slot = this.coalesced.get(event);
    if (!slot) {
      this.coalesced.set(event, (slot = { timer: null, pending: null }));
    }
    if (slot.timer) {
      slot.pending = fields;
      return;
    }
    this.emit(event, fields);
    const tick = () => {
      slot.timer = null;
      if (slot.pending && !this.closing) {
        const pending = slot.pending;
        slot.pending = null;
        this.emit(event, pending);
        slot.timer = lazy.setTimeout(tick, COALESCE_MS);
      }
    };
    slot.timer = lazy.setTimeout(tick, COALESCE_MS);
  }

  /** Values of a document that is gone must not arrive after its successor's commit. */
  dropCoalesced() {
    for (const slot of this.coalesced.values()) {
      slot.pending = null;
    }
  }

  /**
   * Tells the compositor widget what this window's frames are: the target, its generation,
   * the configuration they answer, and the committed document. The widget sends a frame
   * only when the compositor rendered it from that document, and from a document's commit
   * until its first paint it keeps frames back (hold): what is composited in between can
   * still show the previous document.
   */
  publishSurfaceTarget() {
    if (!this.id || !this.win || this.closing) {
      return;
    }
    const config = this.config;
    Services.obs.notifyObservers(
      this.win,
      "gecko-host-surface-target",
      `${this.id} ${this.gen} ${config.seq} ${config.width} ${config.height} ${config.scale120} ` +
        `${config.frameRate} ${this.painted ? 0 : 1} ${this.documentWindowId}`
    );
  }

  // Do not publish a remote browser to dispatch while startup checks are
  // pending. A target may be closed or hidden while it waits for the host.
  async openWhenReady() {
    const protections = await this.host.protections;
    if (this.closing || this.host.exiting) {
      return "closed";
    }
    if (protections?.ok !== true) {
      return "protections_unavailable";
    }
    await this.open();
    return null;
  }

  /** The window and its browser. No page is loaded here: the target stays on a blank document. */
  async open() {
    const { width, height } = this.config;
    // `alwaysontop`: Gecko's headless widget makes every other new top-level window the
    // active one when it is shown, which takes the focus from the target the user types in.
    // Such a window becomes active only when it is focused (ensureFocus).
    this.win = Services.ww.openWindow(
      null, HOST_XHTML, "_blank",
      `chrome,dialog=no,alwaysontop,left=0,top=0,width=${width},height=${height},non-private`, null
    );
    await new Promise(resolve => this.win.addEventListener("load", resolve, { once: true }));
    const doc = this.win.document;
    const browser = doc.createXULElement("browser");
    // Gecko picks the content process for each navigation itself (Fission); the browser
    // only has to start remote and allow the switch (maychangeremoteness).
    const remoteType = lazy.E10SUtils.DEFAULT_REMOTE_TYPE;
    const attributes = {
      type: "content", primary: "true", flex: "1", maychangeremoteness: "true",
      messagemanagergroup: "browsers", nodefaultsrc: "true",
      style: "flex: 1; min-width: 0; min-height: 0;",
    };
    if (remoteType) {
      attributes.remote = "true";
      attributes.remoteType = remoteType;
    }
    for (const [name, value] of Object.entries(attributes)) {
      browser.setAttribute(name, value);
    }
    doc.documentElement.style.display = "flex";
    // Every frame loader this window gets (one per content process the tab moves
    // through) runs the paint reporter.
    this.win.messageManager.addMessageListener("GeckoHost:Painted", message => this.onPainted(message));
    this.win.messageManager.addMessageListener("GeckoHost:Icon", message => this.onIcon(message));
    this.win.messageManager.addMessageListener("GeckoHost:IconNote", message => this.onIconNote(message));
    this.win.messageManager.loadFrameScript(FRAME_SCRIPT, true);
    doc.documentElement.appendChild(browser);
    this.browser = browser;
    this.win.resizeTo(width, height);

    this.progress = {
      QueryInterface: ChromeUtils.generateQI(["nsIWebProgressListener", "nsISupportsWeakReference"]),
      onStateChange: (webProgress, request, flags, status) => this.onStateChange(webProgress, request, flags, status),
      onLocationChange: (webProgress, request, location, flags) => this.onLocationChange(webProgress, location, flags),
      onSecurityChange: webProgress => this.onSecurityChange(webProgress),
      onProgressChange() {}, onStatusChange() {}, onContentBlockingEvent() {},
    };
    this.addProgressListener();
    browser.addEventListener("DidChangeBrowserRemoteness", () => {
      this.addProgressListener();
      this.syncZoom();
      // The frame a load was sent to is gone, and with it a load that had not left it.
      this.frames++;
      this.reconsider(false);
    });
    browser.addEventListener("FullZoomChange", () => this.reportZoom());
    this.win.addEventListener("MozAfterPaint", event => this.onWindowPainted(event), true);
    browser.addEventListener("pagetitlechanged", () => this.reportTitle());
    // A content process that dies after Gecko's files changed on disk is reported as
    // `oop-browser-buildid-mismatch` instead (nsFrameLoader::MaybeNotifyCrashed); the
    // tab's process is gone all the same (Firefox's Tabbrowser handles both alike).
    const onCrashed = event => {
      if (event.isTopFrame && !this.closing && !this.crashed) {
        this.contentLost();
        this.finishNavigation("failure", "content_crash");
      }
    };
    browser.addEventListener("oop-browser-crashed", onCrashed);
    browser.addEventListener("oop-browser-buildid-mismatch", onCrashed);
  }

  contentLost() {
    this.pendingSecurity = null;
    // Keep the address for an explicit reload. A new frame loader may attach
    // well before the replacement document commits its first generation.
    this.crashed = true;
    this.firstRetry = !this.address && this.gen === 1 && this.navigation?.cause === "user"
      ? this.navigation.url?.spec ?? null : null;
    this.settled = null;
    this.presented = this.painted = this.documentPainted = false;
    this.documentWindowId = 0;
    this.cancelPaintTimer();
    this.dropCoalesced();
    lazy.clearTimeout(this.textInputTimer);
    this.textInputTimer = this.textInputPending = this.lastTextInput = null;
    this.buttons = 0;
    this.activeModifiers.clear();
    this.emit("content_crash");
  }

  /** The shell's `create` takes this window (a new one, or the spare made at startup). */
  adopt(id, visible) {
    this.id = id;
    this.visible = visible;
    this.applyConfig(null);
    // The input transaction starts with the target, not with the first key: the shell
    // learns that a password field has focus (TEXT_INPUT) before anything is typed. A new
    // target does not take the focus by itself (the user may be typing in another one): it
    // gets it from a TARGET_CONFIG that says focused, or from the first input sent to it.
    try {
      this.textInput(false);
    } catch (error) {
      log("input transaction failed at create:", error);
    }
  }

  /**
   * TARGET_CONFIG: the size the shell shows the target at, its scale, whether it is visible
   * and focused, and the frame rate the compositor may use. Frames answer the newest one.
   */
  applyConfig(config) {
    const old = this.config;
    if (config) {
      this.config = config;
    }
    if (!this.win || !this.browser) {
      return; // applied when the window is there (adopt)
    }
    const { width, height, scale120, flags } = this.config;
    this.host.setScale(scale120 / 120);
    if (!config || width != old.width || height != old.height || scale120 != old.scale120) {
      this.win.resizeTo(width, height);
    }
    const wasActive = this.browser.docShellIsActive;
    this.browser.docShellIsActive = this.visible && !!(flags & CONFIG_VISIBLE) && !(flags & CONFIG_OCCLUDED);
    this.reportLife(null);
    if (flags & CONFIG_FOCUSED) {
      // The control channel can hide this tab before the surface channel
      // clears its old focus flag. Never reactivate an inactive window.
      if (this.browser.docShellIsActive) {
        this.ensureFocus();
      }
    } else if (config && (old.flags & CONFIG_FOCUSED)) {
      this.browser.blur();
    }
    this.publishSurfaceTarget(); // the widget records the window's size with it
    // Visibility and TARGET_CONFIG arrive independently. Resume only once both
    // allow painting. A hidden window may have settled without a MozAfterPaint.
    if (!this.browser.docShellIsActive) {
      this.cancelPaintTimer();
    } else if (!wasActive || (!old.seq && this.config.seq)) {
      this.firstPaint();
      this.schedulePaintCheck();
    }
  }

  addProgressListener() {
    const mask = Ci.nsIWebProgress.NOTIFY_STATE_NETWORK | Ci.nsIWebProgress.NOTIFY_LOCATION |
      Ci.nsIWebProgress.NOTIFY_SECURITY;
    try {
      this.browser.removeProgressListener(this.progress);
    } catch (error) {}
    try {
      this.browser.addProgressListener(this.progress, mask);
    } catch (error) {
      log("addProgressListener failed", error);
    }
  }

  // Use only the origin of the document the parent has committed. Do not
  // carry URLs, user information or zoom values across host lifetimes.
  zoomOrigin() {
    if (!this.browser || this.closing || this.crashed || this.violated || this.errorOf ||
        !this.documentWindowId || this.gen < 2) {
      return null;
    }
    try {
      const { scheme, asciiHostPort } = this.address || {};
      if ((scheme == "https" || scheme == "http") && asciiHostPort &&
          this.browser.browsingContext?.currentWindowGlobal?.innerWindowId == this.documentWindowId) {
        return scheme + "://" + asciiHostPort;
      }
    } catch (error) {
      // The old frame loader can already be detached.
    }
    return null;
  }

  currentZoom() {
    if (!this.zoomOrigin()) {
      return null;
    }
    try {
      const percent = Math.round(this.browser.fullZoom * 100);
      if (percent >= 25 && percent <= 500) {
        return percent;
      }
    } catch (error) {}
    return null;
  }

  reportZoom() {
    const percent = this.currentZoom();
    if (percent != null) {
      this.emitLatest("zoom_state", { percent });
    }
    return percent;
  }

  syncZoom() {
    const origin = this.zoomOrigin();
    if (origin) {
      this.applyZoom(this.host.pageZoom.get(origin) ?? 100);
    }
  }

  applyZoom(percent) {
    try {
      if (Math.round(this.browser.fullZoom * 100) != percent) {
        this.browser.fullZoom = percent / 100;
      }
    } catch (error) {
      // Re-read the current value, including after a refused write.
    }
    return this.reportZoom();
  }

  stepZoom(op, gen) {
    const origin = this.zoomOrigin();
    if (!origin || this.gen !== gen || this.navigation || !this.presented ||
        !this.visible || !this.browser.docShellIsActive) {
      return;
    }
    const current = this.currentZoom();
    if (current == null) {
      return;
    }
    const next = op == "reset" ? 100 : op == "in"
      ? PAGE_ZOOM.find(v => v > current) ?? 500
      : PAGE_ZOOM.findLast(v => v < current) ?? 25;
    if (this.applyZoom(next) !== next) {
      return;
    }
    const sites = this.host.pageZoom;
    sites.delete(origin);
    if (next != 100) {
      if (sites.size >= 128) {
        sites.delete(sites.keys().next().value);
      }
      sites.set(origin, next);
    }
    for (const tab of this.host.targets.values()) {
      if (tab !== this && tab.zoomOrigin() === origin) {
        tab.applyZoom(next);
      }
    }
  }

  // Only the active browser's own session history determines the toolbar
  // bounds. A remote browser may briefly lose webNavigation on process swap.
  historyBounds() {
    if (!this.browser || this.gen < 2 || this.closing || this.crashed || this.violated) {
      return null;
    }
    try {
      const { canGoBack: back, canGoForward: forward } = this.browser;
      if (typeof back == "boolean" && typeof forward == "boolean") {
        return { back, forward };
      }
    } catch (error) {
      // Re-read on the next location or load-stop notification.
    }
    return null;
  }

  reportHistory() {
    const bounds = this.historyBounds();
    if (bounds) {
      this.emitLatest("history_state", bounds);
    }
  }

  stepHistory(op) {
    const bounds = this.historyBounds();
    // Use Gecko's default user-interaction rules. The existing progress
    // listener owns all resulting document and same-document changes.
    if (op == "back" && bounds?.back) {
      this.browser.goBack();
    } else if (op == "forward" && bounds?.forward) {
      this.browser.goForward();
    }
  }

  historyIndex() {
    const history = this.browser.browsingContext?.sessionHistory;
    return history ? history.index : -1;
  }

  /**
   * Answers the navigation command that owns the current load, once: `completed` with
   * `ok` when its document committed (or the address inside the document became the one
   * asked for), else with the reason.
   */
  finishNavigation(status, reason) {
    const navigation = this.navigation;
    if (!navigation) {
      return;
    }
    this.navigation = null;
    lazy.clearTimeout(navigation.timer);
    if (navigation.id) {
      this.host.completed(navigation.id, status == "success", reason);
    }
  }

  onStateChange(webProgress, request, flags, status) {
    if (this.crashed || this.violated || !webProgress.isTopLevel || !(flags & Ci.nsIWebProgressListener.STATE_IS_NETWORK)) {
      return;
    }
    const navigation = this.navigation;
    // The content process reports a load's start and end a hop behind the command, and
    // those of a load the command replaced can still be on their way. Whose they are is
    // decided from the parent's own record of the command's load (Target.loads), never
    // from their order: a start is the command's when it names the command's address, an
    // end when the parent's channel for the command has ended the same way.
    const uri = this.requestURI(request);
    if (flags & Ci.nsIWebProgressListener.STATE_START) {
      const mine = !!navigation && !navigation.started && !!uri && this.namesLoad(navigation, uri);
      if (mine) {
        navigation.started = true;
      }
      this.loading = true;
      if (uri) {
        this.emit("nav_start", { nav: mine ? navigation.nav : 0, url: address(uri.spec) });
      }
      this.emit("loading", { loading: true, progress: 0 });
    } else if (flags & Ci.nsIWebProgressListener.STATE_STOP) {
      this.loading = false;
      this.leaving = false;
      const succeeded = Components.isSuccessCode(status);
      this.emit("loading", { loading: false, progress: 1 });
      this.reportHistory();
      if (uri && this.answeredLoad?.equalsExceptRef(uri)) {
        this.answeredLoad = null; // that load is over: a response without a document (a 204, a download) vouches for nothing
      }
      const load = navigation?.load;
      const interrupted = NOT_FAILURES.has(status);
      // Without a channel of the parent's: a load the content process started for the
      // command's address and reports as failed was refused before it reached the parent.
      // An old load can stop after its replacement already started at the same
      // address. A cancellation or handoff cannot identify the new command.
      const mine = !!navigation && !!uri && this.namesLoad(navigation, uri) && (load
        ? this.loadOver(load) && succeeded == Components.isSuccessCode(load.tail.status)
        : navigation.started && !succeeded && !interrupted);
      if (succeeded && !mine) {
        this.emit("load");
      } else {
        // A failed load, or one of the command's that ended without a document (a download,
        // a 204). Gecko shows its own error document for most failures: that is a commit of
        // its own (commit), which names this load.
        const cancelled = succeeded || interrupted;
        const url = uri ? uri.spec : "";
        let certificate = false;
        try {
          const errors = Cc["@mozilla.org/nss_errors_service;1"].getService(Ci.nsINSSErrorsService);
          certificate = errors.getErrorClass(status) == Ci.nsINSSErrorsService.ERROR_CLASS_BAD_CERT;
        } catch (error) {}
        if (!cancelled) {
          this.failed = { nav: mine ? navigation.nav : 0, url, status, certificate, byShell: mine && navigation.cause != "restore" };
        }
        this.emit("nav_fail", { nav: mine ? navigation.nav : 0, url: address(url), certificate, cancelled });
      }
      if (mine) {
        // Its commit would have answered it (commit): this load made no document.
        this.finishNavigation("failure",
          succeeded ? "no_document" : interrupted ? "cancelled" : "load_error");
      }
    }
  }

  requestURI(request) {
    try {
      return request.QueryInterface(Ci.nsIChannel).URI;
    } catch (error) {
      return null;
    }
  }

  /** `uri` is the address the command asked for, or the one its load has reached (a redirect). */
  namesLoad(navigation, uri) {
    try {
      return !!navigation.url?.equalsExceptRef(uri) || !!navigation.load?.tail.URI.equalsExceptRef(uri);
    } catch (error) {
      return false;
    }
  }

  /** The parent's channel of a load has ended, or was told to (a cancelled channel reports its end later). */
  loadOver(load) {
    try {
      return !Components.isSuccessCode(load.tail.status) || !load.tail.isPending();
    } catch (error) {
      return true;
    }
  }

  /**
   * The parent's network stack opened a channel for a document of this tab (the first of a
   * load; a redirect continues it, loadContinues). The command's load is the first one
   * that asks for the command's address with the principal the host gave the load. For a
   * load the parent starts itself (Gecko does for http and https when the page has no
   * beforeunload handler) that is inside the command's own loadURI call.
   */
  loadOpened(channel) {
    const load = { seq: ++this.loadSeq, tail: channel, answered: false, committed: false };
    const navigation = this.navigation;
    // Kept: the command's load, and every load that can still commit a document.
    this.loads = this.loads.filter(one => {
      try {
        return one == navigation?.load || (!one.committed && Components.isSuccessCode(one.tail.status));
      } catch (error) {
        return false;
      }
    }).slice(1 - MAX_LOADS);
    this.loads.push(load);
    try {
      if (navigation && !navigation.load && navigation.url &&
          (channel.URI.equalsExceptRef(navigation.url) || channel.originalURI.equalsExceptRef(navigation.url)) &&
          (!navigation.principal || channel.loadInfo.triggeringPrincipal.equals(navigation.principal))) {
        navigation.load = load;
      }
    } catch (error) {}
  }

  /** A channel on its way to the network: a new load (one Gecko opens as a replacement, a reload of a redirected page) or the next step of a redirect. */
  loadContinues(channel) {
    if (this.loads.some(load => load.tail == channel)) {
      return;
    }
    try {
      if (channel.loadInfo.redirectChainIncludingInternalRedirects.length) {
        for (let i = this.loads.length - 1; i >= 0; i--) {
          const load = this.loads[i];
          if (load.tail.originalURI.equals(channel.originalURI)) {
            load.tail = channel;
            load.answered = false;
            return;
          }
        }
      }
    } catch (error) {}
    this.loadOpened(channel);
  }

  loadOf(channel) {
    return this.loads.find(load => load.tail == channel);
  }

  loadStopped(channel) {
    const status = channel.status;
    this.failedLoad = !Components.isSuccessCode(status) && !NOT_FAILURES.has(status) ? channel.URI : null;
    const load = this.navigation?.load;
    if (!load || load !== this.loadOf(channel)) {
      return;
    }
    // At a process switch Gecko has already disconnected the old listener.
    // When the replacement fails there is no new listener to send STATE_STOP.
    // Only the owning command may finish. Never issue another load here.
    if (status === NO_PARENT_CHANNEL && !load.committed && !this.closing &&
        !this.crashed && !this.violated) {
      this.leaving = false;
      this.loading = false;
      this.finishNavigation("failure", "no_parent_channel");
      return;
    }
    this.reconsider(false);
  }

  /**
   * The command in flight has lost its load: the host loads its address again, with the
   * same command and navigation id, at most MAX_RELOADS times. Gecko does not order loads
   * by when they were asked for: a load whose process switch is under way completes it
   * after a newer load was sent to the frame it replaces, and the newer load goes with
   * that frame. Decided from the parent's own record alone, when a channel ends, when the
   * frame is replaced, and when a document of another load commits (`afterCommit`):
   *
   *   no channel yet, the frame replaced since   the request went with the old frame (for
   *                                              about:blank: and another document commits)
   *   the channel cancelled, the frame replaced  the same, after the parent had opened it
   *   answered, and another document commits in  the response went to the frame before
   *   a newer frame
   *
   * A channel cancelled in its own frame was stopped by the page (window.stop(), a
   * navigation of its own): the content process reports that end, and the command is
   * answered `cancelled`. A failed channel is followed by its error document.
   */
  reconsider(afterCommit) {
    const navigation = this.navigation;
    if (!navigation || !navigation.url || navigation.starting || this.closing || this.violated || this.crashed) {
      return;
    }
    const load = navigation.load;
    const moved = navigation.frames != this.frames;
    let lost = "";
    if (!load) {
      // An http(s) load has a channel before it can replace the frame itself; a load of
      // about:blank never has one and does replace it (Gecko moves it out of a site's process).
      const web = navigation.url.schemeIs("http") || navigation.url.schemeIs("https");
      lost = moved && (web || afterCommit) ? "its frame was replaced before the load began" : "";
    } else {
      let status = Cr.NS_OK;
      try {
        status = load.tail.status;
      } catch (error) {}
      if (Components.isSuccessCode(status)) {
        lost = afterCommit && moved && load.answered ? "its response went to a frame that was replaced" : "";
      } else if (status == Cr.NS_BINDING_REDIRECTED || status == Cr.NS_BINDING_RETARGETED) {
        lost = "";
      } else if (!NOT_FAILURES.has(status)) {
        // Failed: Gecko shows its error document (in a new frame when the address is another site's).
        lost = moved && afterCommit ? "its load failed and another document took the frame" : "";
      } else if (moved || afterCommit) {
        if (this.loads.some(other => other.seq > load.seq)) {
          // A newer load of the page's own replaced it, and the frame that would report its end is gone.
          this.emit("nav_fail", { nav: navigation.nav, url: address(navigation.url.spec), certificate: false, cancelled: true });
          this.finishNavigation("failure", "cancelled");
          return;
        }
        lost = "its load was cancelled with the frame it was sent to";
      }
    }
    if (!lost) {
      return;
    }
    if (navigation.reloads >= MAX_RELOADS) {
      log("navigation", navigation.nav, "lost its load", MAX_RELOADS + 1, "times:", lost);
      this.emit("nav_fail", { nav: navigation.nav, url: address(navigation.url.spec), certificate: false, cancelled: true });
      this.finishNavigation("failure", "cancelled");
      return;
    }
    navigation.reloads++;
    navigation.load = null;
    navigation.started = false;
    navigation.principal = navigation.options.triggeringPrincipal;
    log("navigation", navigation.nav, "lost its load (" + lost + "): loading its address again");
    try {
      this.browser.loadURI(navigation.url, navigation.options);
      navigation.frames = this.frames;
    } catch (error) {
      log("navigation refused:", error);
      this.leaving = false;
      this.finishNavigation("failure", "navigation_refused");
    }
  }

  /**
   * A document committed after the command answered last, from a load the parent opened
   * before that command's (an older load whose process switch completed late). The page
   * the shell asked for last is loaded again, as the host's own load: the command was
   * answered when its page committed.
   */
  restoreSettled(load) {
    const settled = this.settled;
    if (!settled || this.navigation) {
      return;
    }
    if (!load || load.seq >= settled.seq || settled.reloads >= MAX_RELOADS) {
      this.settled = null; // a newer load (the page's own), or a document without one (history): the tab moved on
      return;
    }
    settled.reloads++;
    log("a load older than the last command committed after it: loading", settled.url.spec.slice(0, 200), "again");
    try {
      this.browser.loadURI(settled.url, settled.options);
      settled.seq = this.loadSeq;
    } catch (error) {
      this.settled = null;
    }
  }

  /**
   * The security state of the committed document, from the parent's own record
   * (nsISecureBrowserUI), never from the content process's account of itself.
   */
  security(isErrorPage) {
    const listener = Ci.nsIWebProgressListener;
    const result = { state: "insecure" };
    let ui = null;
    try {
      ui = this.browser.securityUI;
    } catch (error) {}
    const state = ui ? ui.state : 0;
    if (state & listener.STATE_IS_SECURE) {
      result.state = "secure";
    } else if (state & listener.STATE_IS_BROKEN) {
      result.state = "broken";
    }
    result.mixed_active_loaded = !!(state & listener.STATE_LOADED_MIXED_ACTIVE_CONTENT);
    result.mixed_active_blocked = !!(state & listener.STATE_BLOCKED_MIXED_ACTIVE_CONTENT);
    result.mixed_display_loaded = !!(state & listener.STATE_LOADED_MIXED_DISPLAY_CONTENT);
    result.certificate_overridden = !!(state & listener.STATE_CERT_USER_OVERRIDDEN);
    const info = ui?.secInfo;
    if (info && !isErrorPage) {
      try {
        result.tls_version = ["SSLv3", "TLSv1", "TLSv1.1", "TLSv1.2", "TLSv1.3"][info.protocolVersion] || "";
        result.cipher = String(info.cipherName).slice(0, 80);
        const certificate = info.serverCert;
        if (certificate) {
          result.certificate = {
            subject: String(certificate.commonName).slice(0, 200),
            issuer: String(certificate.issuerCommonName || certificate.issuerOrganization).slice(0, 200),
            not_after: Math.round(certificate.validity.notAfter / 1000),
            sha256: String(certificate.sha256Fingerprint),
          };
        }
      } catch (error) {}
    }
    if (isErrorPage) {
      // Gecko shows its own error document (about:neterror, about:certerror). Its address
      // names the error; the page that failed never ran.
      result.state = "error";
      let spec = "";
      try {
        spec = this.browser.browsingContext.currentWindowGlobal.documentURI.spec;
      } catch (error) {}
      const kind = /^about:(\w+)\?/.exec(spec);
      const name = /[?&]e=([A-Za-z0-9_]+)/.exec(spec);
      const code = /(?:SEC|SSL|MOZILLA_PKIX|PR|NS)_ERROR_[A-Z0-9_]+/.exec(decodeURIComponent(spec.slice(0, 6000)));
      result.error = {
        page: kind ? kind[1] : "", name: name ? name[1] : "", code: code ? code[0] : "",
        certificate_error: !!(kind && kind[1] == "certerror") || /Cert/.test(name ? name[1] : ""),
      };
    }
    return result;
  }

  /**
   * A new document committed in the tab. Only now does the generation advance (a load
   * that never commits changes nothing), and the frames of this target are held back
   * until this document has painted (`first_paint`).
   *
   * `nav` is the shell's id when the document comes from the shell's command (`mine`,
   * Target.ownsCommit), else 0. Gecko's own error document is a commit like any other,
   * with `error` set and the address that failed when the parent can pass it on
   * (onLocationChange; `reported` is the address the content process named for it): an
   * opaque document, whatever that address says.
   */
  commit(location, flags, mine = false, reported = location, secure = false) {
    const isErrorPage = !!(flags & Ci.nsIWebProgressListener.LOCATION_CHANGE_ERROR_PAGE);
    // The parent's load this document came from: the newest one that got a response for this address.
    let load = null;
    for (let i = this.loads.length - 1; i >= 0 && !load && !isErrorPage; i--) {
      try {
        const one = this.loads[i];
        // Not a cancelled one: a load its successor replaced commits nothing any more.
        if (!one.committed && one.answered && Components.isSuccessCode(one.tail.status) && one.tail.URI.equalsExceptRef(location)) {
          load = one;
        }
      } catch (error) {}
    }
    if (mine && this.navigation.load) {
      load = this.navigation.load;
    }
    if (load) {
      load.committed = true;
    }
    this.failedLoad = this.answeredLoad = null;
    this.leaving = false;
    this.host.closeDialogs(prompt => prompt.target == this, "navigation");
    this.dropCoalesced();
    this.lastTextInput = null;
    const global = this.browser.browsingContext?.currentWindowGlobal;
    this.documentWindowId = global ? global.innerWindowId : 0;
    this.address = location || null;
    this.firstRetry = null;
    this.gen++;
    this.painted = false;
    this.documentPainted = false;
    this.presented = false;
    this.cancelPaintTimer();
    this.publishSurfaceTarget();
    const url = location ? location.spec : "";
    const failed = isErrorPage && reported && this.failed?.url == reported.spec ? this.failed : null;
    this.failed = null;
    const navigation = mine ? this.navigation : null;
    if (navigation && isErrorPage && !navigation.started) {
      // The error document of a load of the command's that the content process never
      // reported as started (Gecko refuses a port on its block list before that): no end
      // of a load names the command, so this commit does, after the `nav_fail` such a load
      // would have had.
      this.emit("nav_fail", { nav: navigation.nav, url: address(reported ? reported.spec : url), certificate: false, cancelled: false });
    }
    // What a reload of an error document loads again (Target.reload): the address that
    // failed, and whether the shell's own command asked for it.
    this.errorOf = isErrorPage && reported
      ? { uri: reported, byShell: navigation ? navigation.cause != "restore" : !!failed?.byShell }
      : null;
    const fields = { nav: navigation ? navigation.nav : failed ? failed.nav : 0, url: address(url), secure_content: false };
    if (isErrorPage) {
      // A nonzero code that fits 32 bits: the nsresult of the load that failed.
      fields.error = (failed ? failed.status | 0 : 0) || -1;
      this.lastSecure = false;
    } else {
      fields.secure_content = secure;
      this.lastSecure = fields.secure_content;
    }
    this.emit("commit", fields);
    // A history traversal can restore a WindowGlobal whose title was
    // already set, without a new pagetitlechanged event after the commit.
    this.reportedTitle = "";
    this.reportedIcon = ""; // the shell drops the icon at a commit; the new document sends its own
    this.reportTitle();
    this.syncZoom();
    this.reportHistory();
    this.lastLife = null;
    this.reportLife(null);
    if (isErrorPage && (failed?.certificate || /^about:certerror/.test(global?.documentURI?.spec || ""))) {
      this.emit("nav_fail", { nav: 0, url: address(url), certificate: true, cancelled: false });
    }
    if (navigation) {
      if (!isErrorPage && navigation.url && navigation.options) {
        this.settled = { url: navigation.url, options: navigation.options, seq: load ? load.seq : this.loadSeq, reloads: 0 };
      }
      this.finishNavigation(isErrorPage ? "failure" : "success", isErrorPage ? "load_error" : undefined);
    } else if (this.navigation) {
      this.reconsider(true); // another load's document: is the command's own load still on its way?
    } else {
      this.restoreSettled(load);
    }
  }

  /**
   * Whether the document that commits under `location` is the one the command in flight
   * asked for. Decided on every commit from the parent's own record: the channel the
   * parent opened for the command got a response for exactly this address (after its
   * redirects), or, for an error document, failed for it. A document of an older load
   * that commits late is not the command's, whatever the order of the content process's
   * reports. `about:blank` has no channel: there the address alone decides.
   */
  ownsCommit(location, isErrorPage) {
    const navigation = this.navigation;
    try {
      if (!navigation || !location) {
        return false;
      }
      const load = navigation.load;
      if (!load) {
        return !isErrorPage && location.spec == "about:blank" && navigation.url?.spec == "about:blank";
      }
      if (!load.tail.URI.equalsExceptRef(location)) {
        return false;
      }
      const status = load.tail.status;
      return isErrorPage ? !Components.isSuccessCode(status) && !NOT_FAILURES.has(status) : load.answered;
    } catch (error) {
      return false;
    }
  }

  onLocationChange(webProgress, location, flags) {
    if (this.closing || this.crashed || this.violated || !webProgress.isTopLevel) {
      return;
    }
    this.pendingSecurity = null;
    if (flags & Ci.nsIWebProgressListener.LOCATION_CHANGE_SAME_DOCUMENT) {
      // A fragment or a history entry of the same document (pushState): no commit. There
      // is no new document, so nothing but the address says where the tab is: it must be
      // one this document can have.
      const owner = this.addressOwner(location);
      if (owner != "own") {
        this.refuseAddress(location, owner, "same_document");
        return;
      }
      this.address = location;
      // A page can change it 200 times in a task: at most one per COALESCE_MS, the newest.
      this.emitLatest("url", { url: address(location.spec) });
      this.arrivedInDocument(location);
      this.reportHistory();
      return;
    }
    // A new document. Its address is the content process's word; the parent passes on
    // only what it can hold against something it knows by itself.
    const owner = this.addressOwner(location);
    const global = this.browser.browsingContext?.currentWindowGlobal;
    const web = !!location && (location.schemeIs("http") || location.schemeIs("https"));
    if (owner == "foreign") {
      this.refuseAddress(location, "foreign", "commit");
    } else if (global && this.documentWindowId && global.innerWindowId == this.documentWindowId) {
      // The tab has no other document than the one committed last.
      this.refuseAddress(location, "no_new_document", "commit");
    } else if (!web || (owner == "own" && this.hasWebOrigin()) || this.isViewerOf(location)) {
      // BrowserParent::RecvOnLocationChange calls UpdateSecurityState *after*
      // this listener returns. At this point securityUI.state still belongs
      // to the previous document, even though secInfo already changed.
      if (global && location?.schemeIs("https") &&
          !(flags & Ci.nsIWebProgressListener.LOCATION_CHANGE_ERROR_PAGE) &&
          this.hasSecureTransport()) {
        const pending = { webProgress, global, location, flags };
        this.pendingSecurity = pending;
        // Gecko normally notifies us synchronously in the same IPC handler.
        // Missing notification must neither strand the tab nor imply trust.
        Services.tm.dispatchToMainThread(() => this.finishSecurityCommit(pending, false));
      } else {
        this.commit(location, flags, this.ownsCommit(location, false));
      }
    } else {
      // An http(s) address for a document that has no http(s) origin of its own: Gecko's
      // error document. It is an error commit (an opaque document for the shell) whatever
      // the report's flag says, and it carries the address only when the parent can vouch
      // for it by itself (vouched). Otherwise the error document is committed without an
      // address of any site.
      const vouched = this.vouched(location);
      if (!vouched.address) {
        this.refuseAddress(location, "unknown", "commit: committed as an error document without that address");
      }
      this.commit(vouched.address ? location : Services.io.newURI("about:blank"),
        flags | Ci.nsIWebProgressListener.LOCATION_CHANGE_ERROR_PAGE, vouched.command, location);
    }
  }

  /** The document in the tab has an http(s) origin of its own (Gecko holds it against its process by site). */
  hasWebOrigin() {
    let principal = this.browser.browsingContext?.currentWindowGlobal?.documentPrincipal;
    if (principal?.isNullPrincipal) {
      principal = principal.precursorPrincipal;
    }
    return !!principal?.isContentPrincipal && (principal.schemeIs("http") || principal.schemeIs("https"));
  }

  /**
   * Gecko shows a PDF in a document of its own viewer (principal resource://pdf.js) under
   * the PDF's address. That address is passed on when the parent's own network stack got
   * a response for exactly it as this tab's document load, the last one it made.
   */
  isViewerOf(location) {
    try {
      const principal = this.browser.browsingContext?.currentWindowGlobal?.documentPrincipal;
      return !!principal?.isContentPrincipal && principal.origin == "resource://pdf.js" &&
        !!this.answeredLoad?.equalsExceptRef(location);
    } catch (error) {
      return false;
    }
  }

  /**
   * What the parent can say by itself about an error document the content process reports
   * under `location`.
   *
   * `address`: the address may be passed on. Either the parent's own network stack failed
   * to load exactly it as this tab's document a moment ago (Host.watchLoads), or it is the
   * address already committed (a reload of it failed), AND the error document lives in a
   * content process of that address's site. Gecko puts the error document of a load its
   * parent saw fail there (a refused or reset connection, a name that does not resolve, a
   * TLS or certificate error, a redirect loop), so an honest one always fits. The failure
   * alone is not the parent's word: a content process can end the parent's channel of a
   * working page of another site with a status of its choice, and would then draw under
   * that page's address.
   * One exception: the address the shell's command asked for when the parent itself
   * refuses its port (nsIIOService.allowPort). Gecko refuses such a load before any
   * channel or process is picked, so its error document stays in the process of the page
   * that was left. The content process chooses neither the address nor the failure there,
   * and no page can ever be served from that address. It does not hold for a load made
   * like a `restore`: a page may have chosen that address.
   *
   * `command`: the error document is the one of the command in flight: its channel failed
   * for this address, or the parent's stack never opened one for it (refused before).
   */
  vouched(location) {
    const result = { address: false, command: false };
    try {
      const navigation = this.navigation;
      if (navigation?.load) {
        result.command = this.ownsCommit(location, true);
      } else if (navigation?.url?.equalsExceptRef(location)) {
        result.command = true;
        // Not for an address a page may have chosen (a `restore`, a reload of a page's own failed link).
        result.address = navigation.cause != "restore" && !Services.io.allowPort(location.port, location.scheme);
      }
      if (!result.address && (this.failedLoad?.equalsExceptRef(location) || this.address?.equalsExceptRef(location))) {
        result.address = this.inProcessOf(location);
      }
    } catch (error) {
      log("an error document's address could not be checked:", error);
    }
    return result;
  }

  /** The tab's document lives in a content process locked to the site of `location`. */
  inProcessOf(location) {
    const type = this.browser.browsingContext?.currentWindowGlobal?.domProcess?.remoteType || "";
    const at = type.indexOf("=");
    return at > 0 && type.slice(at + 1).split("^")[0] ==
      Services.scriptSecurityManager.createContentPrincipal(location, {}).siteOriginNoSuffix;
  }

  /**
   * Whose address a content process reports. The address is its word alone: Gecko's parent
   * passes it on unchecked (BrowserParent::RecvOnLocationChange). What the parent knows by
   * itself is the principal of the document that is current in the tab, so the address is
   * held against that.
   *
   *   "own"      It has the document's origin, or differs only in its fragment from the
   *              address last passed on. That is what a page can give itself without a new
   *              document: a fragment, pushState, the Navigation API, document.open()
   *              (Document::CanRewriteURL).
   *   "foreign"  An http(s) address of another origin than the http(s) document. No page
   *              gets there without a new document, so the content process lies. It is the
   *              rule by which Gecko's parent ends a content process that reports such an
   *              address for its document (WindowGlobalParent::RecvUpdateDocumentURI).
   *   "unknown"  Neither: the document has no http(s) origin (Gecko's error document, a
   *              blank document), so there is nothing to hold the address against here
   *              (see onLocationChange and vouched). A page can also cause one: a blank
   *              frame of its own origin that calls document.open() on it gives it the
   *              frame's address, about:blank.
   */
  addressOwner(location) {
    try {
      let principal = this.browser.browsingContext?.currentWindowGlobal?.documentPrincipal;
      if (principal?.isNullPrincipal) {
        principal = principal.precursorPrincipal; // a sandboxed document: the origin it was loaded from
      }
      if (!location) {
        return "unknown";
      }
      const web = one => one.schemeIs("http") || one.schemeIs("https");
      if (principal?.isContentPrincipal) {
        if (principal.isSameOrigin(location)) {
          return "own";
        }
        if (web(principal) && web(location)) {
          return "foreign";
        }
      }
      if (this.address?.equalsExceptRef(location)) {
        return "own";
      }
    } catch (error) {
      log("the address could not be checked:", error);
    }
    return "unknown";
  }

  /**
   * An address the current document cannot be shown to have is not passed on: no `url`,
   * no `commit`, and no command is answered by it. A foreign one is a content process
   * breaking the protocol, and nothing it reports can be relied on from then on: that
   * process ends (endContentProcess), the engine and its other tabs go on.
   */
  refuseAddress(location, owner, change) {
    let origin = "";
    try {
      origin = this.browser.browsingContext.currentWindowGlobal.documentPrincipal.origin.slice(0, 600);
    } catch (error) {}
    const reported = location ? location.spec.slice(0, 600) : "";
    log("refused an address reported for the document of", origin + ":", reported, `(${owner}, ${change})`);
    if (owner == "foreign") {
      this.endContentProcess("address_of_another_origin");
    }
  }

  /**
   * A content process of this target broke the protocol. Gecko's own parent ends a content
   * process that reports such an address for its document
   * (WindowGlobalParent::RecvUpdateDocumentURI), and so does the engine: the shell gets
   * nothing more of this target until the process is gone, then `content_crash`. A command
   * waiting on the target is answered as failed. The engine and its other targets go on
   * (documents of the same site that share the process end with it, as in Firefox). The
   * engine stops only when it cannot end the process.
   */
  endContentProcess(violation, reason = "content_protocol_violation", required = true) {
    if (this.violated) {
      return;
    }
    let pid = 0;
    try {
      pid = this.browser.browsingContext.currentWindowGlobal.osPid;
    } catch (error) {}
    this.finishNavigation("failure", reason);
    this.violated = true;
    this.cancelPaintTimer();
    try {
      if (!(pid > 0) || pid == Services.appinfo.processID) {
        throw new Error(`no content process to end (${pid})`);
      }
      Cc["@mozilla.org/processtools-service;1"].getService(Ci.nsIProcessToolsService).kill(pid);
      log("ended content process", pid + ":", violation);
    } catch (error) {
      log("the content process could not be ended:", error);
      if (required) {
        this.host.fatal("content_protocol_violation", 64);
      } else if (!this.crashed) {
        this.contentLost();
      }
    }
  }

  /**
   * More of this tab's events wait for the shell than its share of the queue
   * (MAX_QUEUED_TARGET_BYTES), after everything a newer event replaces was dropped. The
   * tab ends as after a crash: `content_crash`, and the shell can load it again. The host
   * and its other tabs go on, whatever the rate (contract §7.4).
   */
  endForFlood() {
    if (!this.crashed) {
      this.endContentProcess("its events passed the tab's share of the queue", "event_flood", false);
    }
  }

  /**
   * A navigation that stays inside the document has no load to wait for. The command that
   * asked for it is answered when the address becomes what it asked for.
   */
  arrivedInDocument(location) {
    const navigation = this.navigation;
    if (!navigation || navigation.load || !navigation.arrived) {
      return;
    }
    let arrived = false;
    try {
      arrived = !!navigation.arrived(location);
    } catch (error) {}
    if (arrived) {
      this.leaving = false;
      this.finishNavigation("success");
    }
  }

  reportTitle() {
    const global = this.browser.browsingContext?.currentWindowGlobal;
    if (!this.documentWindowId || global?.innerWindowId !== this.documentWindowId ||
        this.closing || this.crashed || this.violated) {
      return;
    }
    const title = String(global.documentTitle || "").slice(0, MAX_TITLE);
    if (title !== this.reportedTitle) {
      this.reportedTitle = title;
      this.emitLatest("title", { title });
    }
  }

  hasSecureTransport() {
    try {
      const info = this.browser.securityUI?.secInfo;
      return !!info && info.errorCode === 0 && !!info.serverCert &&
        !!(info.securityState & Ci.nsIWebProgressListener.STATE_IS_SECURE);
    } catch (error) {
      return false;
    }
  }

  secureDocument() {
    const security = this.security(false);
    return this.hasSecureTransport() && security.state == "secure" &&
      !security.certificate_overridden && !security.mixed_active_loaded && !security.mixed_display_loaded;
  }

  finishSecurityCommit(pending, notified) {
    if (this.pendingSecurity !== pending) {
      return;
    }
    this.pendingSecurity = null;
    const { global, location, flags } = pending;
    if (this.closing || this.crashed || this.violated ||
        global !== this.browser.browsingContext?.currentWindowGlobal) {
      return;
    }
    this.commit(location, flags, this.ownsCommit(location, false), location, notified && this.secureDocument());
  }

  onSecurityChange(webProgress) {
    if (!webProgress.isTopLevel || this.closing) {
      return;
    }
    if (this.pendingSecurity) {
      if (this.pendingSecurity.webProgress === webProgress) {
        this.finishSecurityCommit(this.pendingSecurity, true);
      }
      return;
    }
    // After the commit: mixed content that loads later, for example. A document only
    // ever gets less secure.
    if (this.lastSecure && !this.secureDocument()) {
      this.lastSecure = false;
      this.emit("security", { secure_content: false });
    }
  }

  /**
   * A content process says a document has painted. It counts only when it comes from the
   * process that holds the tab now and names the document the parent committed: the
   * process of a previous document cannot end the hold of the next one.
   */
  /** Why a site icon was not used, in the host's log: a few per document, short, plain ASCII. */
  onIconNote(message) {
    if (message.target !== this.browser || this.closing || !this.documentWindowId ||
        Number(message.data?.id) !== this.documentWindowId) {
      return;
    }
    if (this.iconNotesFor !== this.documentWindowId) {
      this.iconNotesFor = this.documentWindowId;
      this.iconNotes = 0;
    }
    if (++this.iconNotes <= MAX_ICON_NOTES) {
      log("site icon not used:", String(message.data?.note ?? "").slice(0, 80).replace(/[^ -~]/g, "?"));
    }
  }

  /**
   * A site icon from the tab's content process: a square of BGRA bytes, ICON_MIN to ICON_MAX
   * pixels a side, for the document that is committed now, from the frame that shows it. Anything else is
   * dropped: the sender is a content process, so nothing it says is taken on trust.
   */
  onIcon(message) {
    if (this.closing || this.crashed || this.violated || !this.browser) {
      return;
    }
    const global = this.browser.browsingContext?.currentWindowGlobal;
    const pixels = message.data?.bgra;
    if (message.target !== this.browser || message.targetFrameLoader !== this.browser.frameLoader ||
        !global || !this.documentWindowId || global.innerWindowId !== this.documentWindowId ||
        Number(message.data?.id) !== this.documentWindowId ||
        // No `instanceof`: the array was made in another realm.
        !ArrayBuffer.isView(pixels) || pixels.BYTES_PER_ELEMENT !== 1) {
      return;
    }
    const side = Math.sqrt(pixels.length / 4);
    if (!Number.isInteger(side) || side < ICON_MIN || side > ICON_MAX) {
      return;
    }
    const bgra = toHex(pixels);
    if (bgra.length !== side * side * 8 || /[^0-9a-f]/.test(bgra)) {
      return;
    }
    if (bgra !== this.reportedIcon) {
      this.reportedIcon = bgra;
      this.emitLatest("favicon", { bgra });
    }
  }

  onPainted(message) {
    if (this.painted || this.documentPainted || this.closing || !this.browser) {
      return;
    }
    const global = this.browser.browsingContext?.currentWindowGlobal;
    if (message.target !== this.browser || message.targetFrameLoader !== this.browser.frameLoader ||
        !global || global.innerWindowId !== this.documentWindowId ||
        Number(message.data?.id) !== this.documentWindowId) {
      return;
    }
    this.documentPainted = true;
    this.windowPaintAfter = this.win.windowUtils.lastTransactionId;
    this.firstPaint();
    if (!this.painted) {
      this.schedulePaintCheck();
      log("its document has painted; held until the window has");
    }
  }

  onWindowPainted(event) {
    if (!this.painted && this.documentPainted && event.target === this.win) {
      this.firstPaint(event.transactionId);
    }
  }

  /**
   * Ends the hold once the committed document has painted and the window shows that paint.
   *
   * The document's paint alone does not say what is on the screen. The screen shows the
   * tab through the window's own paint, which names the layers to draw in the tab's place,
   * and the window paints again when those change: when the tab got another frame loader
   * (another content process, or a document taken from the back-forward cache, whose
   * frame loader was kept with its history entry), and when Gecko drops the layers of the
   * page that was left, which it keeps in the window until the new document is drawn (see
   * FRAME_SCRIPT). So the hold ends when the window owes no paint (none waits to be made or
   * to be composited), or when a paint of the window that began after the document's report
   * has been composited. `transactionId` is the window paint just reported, if any.
   *
   * This is the parent's own account and it decides only when frames may flow again.
   * Which frame is the document's is the compositor's word: the widget sends a frame only
   * when it was rendered from the committed document, in the browser the window draws
   * (HeadlessSurfaceExport), and `first_paint` follows the first such frame (onPresented).
   */
  firstPaint(transactionId = 0) {
    if (this.painted || this.closing || !this.documentPainted) {
      return;
    }
    if (!(transactionId > this.windowPaintAfter)) {
      let owed = true;
      try {
        // Asking also makes Gecko report the paint it owes, should that paint change nothing.
        owed = this.win.windowUtils.isMozAfterPaintPending;
      } catch (error) {
        log("the window could not be asked for its paint:", error);
      }
      if (owed) {
        return;
      }
    }
    this.painted = true;
    this.publishSurfaceTarget();
    this.schedulePaintCheck();
  }

  cancelPaintTimer() {
    lazy.clearTimeout(this.paintTimer);
    this.paintTimer = null;
  }

  needsPaintCheck() {
    return this.documentWindowId && this.documentPainted && !this.presented &&
      !this.closing && !this.crashed && !this.violated && this.win && !this.win.closed &&
      this.config.seq && this.browser?.docShellIsActive;
  }

  // Both waits need the same nudge: paint the window again. A hidden tab
  // keeps its document and hold, with no polling until it becomes active.
  schedulePaintCheck() {
    if (this.paintTimer !== null || !this.needsPaintCheck()) {
      return;
    }
    const gen = this.gen;
    this.paintTimer = lazy.setTimeout(() => {
      this.paintTimer = null;
      if (gen != this.gen || !this.needsPaintCheck()) {
        return;
      }
      this.repaint();
      this.firstPaint();
      this.schedulePaintCheck();
    }, WINDOW_PAINT_NUDGE_MS);
  }

  /**
   * The compositor's word: the first frame rendered from the document of `gen` went to the
   * shell. Only now is that document's `first_paint` reported, so the shell never lifts
   * its cover over a frame of another document.
   */
  onPresented(gen) {
    if (gen != this.gen || !this.painted || !this.documentWindowId || this.presented ||
        this.closing || this.crashed || this.violated) {
      return;
    }
    this.presented = true;
    this.cancelPaintTimer();
    this.emit("first_paint");
    this.reportTitle();
    this.syncZoom();
  }

  /** Makes the compositor produce a frame of what the window shows now. */
  repaint() {
    try {
      this.win.windowUtils.updateLayerTree();
    } catch (error) {
      log("paint of the window failed:", error);
    }
  }

  /**
   * Starts a load for a navigation command (`command`: its id, the shell's navigation id
   * and cause). The command is answered when its document commits, when the load fails or
   * ends without a document, when a newer navigation replaces it, when the page keeps the
   * user (beforeunload), or at its deadline: never not at all. `arrived(location)` says
   * whether a change of address inside the document is what the command asked for
   * (Target.arrivedInDocument). `url` and `options` are what the host loads again when the
   * load is lost (Target.reconsider); `principal` is the triggering principal the load the
   * parent opens for the command must have (null: any, a reload keeps the document's).
   */
  navigate(command, action, arrived, url, options, principal) {
    if (this.navigation) {
      this.finishNavigation("failure", "superseded");
    }
    this.settled = null;
    // The embedder is leaving this document: until the next one commits, the old
    // document's dialogs are refused (its script may call alert() again at once).
    this.leaving = true;
    this.host.closeDialogs(prompt => prompt.target == this && prompt.kind != "beforeunload", "navigation");
    const navigation = {
      id: command.id, nav: command.nav, cause: command.cause, started: false, timer: null, arrived,
      url, options, principal,
      load: null, // the parent's record of its load, once the parent's network stack has opened it (loadOpened)
      frames: this.frames, reloads: 0,
      starting: true, // until its load was asked for (a crashed tab gets a new frame first)
    };
    navigation.timer = lazy.setTimeout(() => {
      if (this.navigation == navigation) {
        this.leaving = false;
        this.finishNavigation("failure", "deadline");
      }
    }, NAVIGATION_DEADLINE_MS);
    this.navigation = navigation;
    const initial = this.gen === 1 && !this.address;
    const noBrowser = () => {
      // The first remote loader can fail synchronously in appendChild,
      // before progress/crash listeners exist. Leave the target in place,
      // with no committed address. Only a later command may replace it.
      if (!this.crashed) {
        this.contentLost();
      } else if (initial) {
        this.firstRetry = navigation.cause === "user" ? navigation.url?.spec ?? null : null;
      }
      this.leaving = this.loading = false;
      this.finishNavigation("failure", initial ? "no_parent_channel" : "content_crash");
    };
    try {
      if (initial && !this.crashed && this.browser.isCrashed === true) {
        noBrowser();
        return;
      }
      if (this.crashed) {
        // After `content_crash` the <browser> has no content process: it gets a new one
        // before the load, as a crashed tab does in Firefox. Until it has one the tab stays
        // crashed: a refused swap leaves its next reload a load of the kept address.
        this.browser.changeRemoteness({ remoteType: this.browser.getAttribute("remoteType") || lazy.E10SUtils.DEFAULT_REMOTE_TYPE });
        // A non-throwing changeRemoteness can still have no remoteTab.
        // Never send a load to it or clear the previous loss prematurely.
        if (this.browser.isCrashed === true) {
          noBrowser();
          return;
        }
        this.crashed = this.violated = false;
      }
      action();
      navigation.frames = this.frames;
      navigation.starting = false;
    } catch (error) {
      log("navigation refused:", error);
      if (initial && this.crashed) {
        noBrowser();
        return;
      }
      this.leaving = false;
      this.finishNavigation("failure", "navigation_refused"); // answers the command, once
    }
  }

  /**
   * Loads `url` for the shell. Only addresses the shell can show as committed are loaded
   * (http, https, about:blank): no privileged page, local file or javascript: URL, whoever
   * asked. `user` and `agent` are browser-initiated loads (system triggering principal);
   * neither is recorded as typed. A `restore` is the shell's automatic reload after an
   * engine restart, of an address a page may have chosen: it loads with a null triggering
   * principal and without user activation, so it is cross-site for SameSite cookies and
   * Fetch Metadata (contract §15.5). Returns the reason when the load is refused.
   */
  load(command, url) {
    if (typeof url != "string" || !url) {
      return "bad_url";
    }
    if (url.length > MAX_URL) {
      return "url_too_long";
    }
    let uri;
    try {
      uri = Services.io.newURI(url);
    } catch (error) {
      return "bad_url";
    }
    if (!SHELL_SCHEMES.has(uri.scheme) && uri.spec != "about:blank") {
      return "bad_url";
    }
    if (uri.spec.length > MAX_URL) {
      return "url_too_long";
    }
    const options = this.loadOptions(command.cause);
    this.navigate(command, () => this.browser.loadURI(uri, options),
      location => !!location && location.spec == uri.spec, uri, options, options.triggeringPrincipal);
    return null;
  }

  loadOptions(cause) {
    const manager = Services.scriptSecurityManager;
    return cause == "restore"
      ? { triggeringPrincipal: manager.createNullPrincipal(this.browser.browsingContext.originAttributes),
          hasValidUserGestureActivation: false }
      : { triggeringPrincipal: manager.getSystemPrincipal() };
  }

  /**
   * The shell's `reload`. As a `restore` it is a load of the committed address (see load).
   * On Gecko's error document it loads the address that failed again. Gecko itself reloads
   * the tab's history entry, and a load it refused before it began (a port on its block
   * list) has none: the page before it would load. That address is loaded as the shell's
   * own when the shell's command asked for it, else like a `restore` (a page chose it).
   */
  reload(command) {
    if (command.cause == "restore" || this.crashed) {
      // Also after `content_crash`: there is no document to reload, only its address.
      const retry = this.crashed && command.cause === "user" ? this.firstRetry : null;
      return this.load(command, this.address?.spec || retry || "about:blank");
    }
    const failed = this.errorOf;
    if (failed) {
      let entry = null;
      try {
        entry = this.browser.browsingContext.sessionHistory.getEntryAtIndex(this.historyIndex()).URI;
      } catch (error) {}
      if (!entry?.equalsExceptRef(failed.uri)) {
        return this.load(failed.byShell ? command : { ...command, cause: "restore" }, failed.uri.spec);
      }
    }
    this.navigate(command, () => this.browser.reload(), null, this.address, this.loadOptions(command.cause), null);
    return null;
  }

  /**
   * Keyboard and composition events go to the focused element of the active window. A
   * headless window is never activated by a window server, so the target that receives a
   * click, a key or a composition is made the active window here (several targets share
   * one process), with its <browser> focused.
   */
  ensureFocus() {
    if (Services.focus.activeWindow != this.win) {
      this.win.focus();
    }
    if (this.win.document.activeElement != this.browser) {
      this.browser.focus();
    }
  }

  modifiers(flags) {
    let result = 0;
    for (const modifier of MODIFIERS) {
      if (flags & modifier.bit) {
        result |= modifier.dom;
      }
    }
    return result;
  }

  /**
   * One input message of the surface channel, for the document the user saw. Input aimed
   * at another document than the committed one, or at one whose first frame has not gone
   * out, never reaches a page: it is answered `dropped` (contract §11). Every message is
   * answered with INPUT_ACK, in order.
   */
  input(kind, body) {
    const seq = body.u64();
    const generation = body.u64();
    if (seq <= this.lastInputSeq) {
      this.host.fatal("input_seq_order", 64);
      return;
    }
    this.lastInputSeq = seq;
    let verdict = VERDICT.dropped;
    if (generation == this.gen && this.presented && !this.violated && !this.closing) {
      try {
        verdict = this.deliver(kind, body);
      } catch (error) {
        log("input failed:", error);
        verdict = VERDICT.notConsumed;
      }
    }
    const ack = new DataView(new ArrayBuffer(24));
    ack.setBigUint64(0, BigInt(this.id), true);
    ack.setBigUint64(8, BigInt(seq), true);
    ack.setUint8(16, verdict);
    this.host.surfaceSend(KIND.inputAck, new Uint8Array(ack.buffer));
  }

  deliver(kind, body) {
    // The control channel can hide a tab before its last surface messages
    // arrive. Settle held input on that widget only. Never focus it again
    // or start a fresh transaction after it has become inactive.
    const active = this.visible && this.browser?.docShellIsActive;
    if (!active && kind != KIND.pointer && kind != KIND.key &&
        kind != KIND.imeFinish && kind != KIND.imeCancel &&
        !(kind == KIND.imeCommit && this.tip?.hasComposition)) {
      return VERDICT.dropped;
    }
    switch (kind) {
      case KIND.pointer: {
        body.skip(8); // timestamp
        const x = body.i32() / 256, y = body.i32() / 256;
        const modifiers = body.u32(), buttons = body.u16();
        body.skip(4); // pointer id, pressure
        const pointerKind = body.u8(), button = body.u8();
        if (!active && pointerKind != 3) { // only mouseup can release a held button
          return VERDICT.dropped;
        }
        body.skip(1); // pointer type
        return this.pointer(pointerKind, x, y, modifiers, buttons, button, body.u8());
      }
      case KIND.wheel: {
        body.skip(8);
        const x = body.i32() / 256, y = body.i32() / 256;
        const deltaX = body.i32() / 256, deltaY = body.i32() / 256;
        const modifiers = body.u32(), deltaMode = body.u8();
        body.skip(1); // phase
        return this.wheel(x, y, deltaX, deltaY, modifiers, deltaMode, body.u8());
      }
      case KIND.key: {
        body.skip(8);
        const modifiers = body.u32(), code = body.u32();
        body.skip(4); // native code
        const keyKind = body.u8(), length = body.u8();
        if (!active && (keyKind != 2 || !this.tip)) {
          return VERDICT.dropped;
        }
        body.skip(2);
        let text = "";
        for (let index = 0; index < 4; index++) {
          const unit = body.u16();
          if (index < length) {
            text += String.fromCharCode(unit);
          }
        }
        return this.key(keyKind, code, modifiers, text, active);
      }
      case KIND.imeSetComposition: {
        body.skip(8); // replacement range: not offered by nsITextInputProcessor
        const length = body.u16();
        body.skip(2); // selection start
        const caret = body.u16();
        body.skip(2); // underline count: one raw clause is drawn
        let text = "";
        for (let index = 0; index < length; index++) {
          text += String.fromCharCode(body.u16());
        }
        const tip = this.textInput();
        tip.setPendingCompositionString(text);
        if (text.length) {
          tip.appendClauseToPendingComposition(text.length, tip.ATTR_RAW_CLAUSE);
        }
        tip.setCaretInPendingComposition(Math.min(caret, text.length));
        tip.flushPendingComposition();
        return VERDICT.consumed;
      }
      case KIND.imeCommit: {
        body.skip(12); // replacement range, relative cursor
        const length = body.u16();
        body.skip(2);
        let text = "";
        for (let index = 0; index < length; index++) {
          text += String.fromCharCode(body.u16());
        }
        const tip = active ? this.textInput() : this.tip;
        tip.commitCompositionWith(text);
        return VERDICT.consumed;
      }
      case KIND.imeFinish:
      case KIND.imeCancel: {
        const tip = active ? this.textInput() : this.tip;
        if (tip?.hasComposition) {
          if (kind == KIND.imeFinish) {
            tip.commitComposition();
          } else {
            tip.cancelComposition();
          }
        }
        return VERDICT.consumed;
      }
    }
    return VERDICT.notConsumed; // GESTURE (the shell's zoom) and DRAG (not offered)
  }

  pointer(kind, x, y, modifiers, buttons, button, clickCount) {
    const data = { button: 0, buttons, modifiers: this.modifiers(modifiers), clickCount: 0 };
    // isAsyncEnabled: through nsIWidget::DispatchInputEvent, i.e. the same APZ-aware
    // path a native widget uses, not straight into the parent's PresShell.
    const send = type => this.win.synthesizeMouseEvent(type, x, y, data, { isAsyncEnabled: true });
    if (kind == 1 || kind == 4) {
      send("mousemove");
    } else if (kind == 5 || kind == 6) {
      send("mouseout");
    } else {
      const index = [-1, 0, 1, 2][button] ?? -1; // left, middle, right
      if (index < 0) {
        return VERDICT.notConsumed; // back and forward are the shell's
      }
      data.button = index;
      data.clickCount = Math.max(1, clickCount);
      if (kind == 2) {
        this.ensureFocus();
        send("mousedown");
        if (index == 2) {
          send("contextmenu");
        }
      } else {
        send("mouseup");
      }
    }
    return VERDICT.consumed;
  }

  wheel(x, y, deltaX, deltaY, modifiers, deltaMode, momentumPhase) {
    if (!deltaX && !deltaY) {
      return VERDICT.notConsumed;
    }
    const utils = this.win.windowUtils;
    let options = utils.WHEEL_EVENT_ASYNC_ENABLED;
    if (deltaMode == 0) {
      options |= utils.WHEEL_EVENT_CAUSED_BY_NO_LINE_OR_PAGE_DELTA_DEVICE;
    }
    if (momentumPhase) {
      options |= utils.WHEEL_EVENT_CAUSED_BY_MOMENTUM;
    }
    // SendWheelEvent maps the CSS position to the widget, but passes its
    // pixel deltas straight to WidgetWheelEvent. Match nsCocoaWindow's
    // conversion of window points to backing pixels, once on both axes.
    // Line and page counts stay in their original units.
    const scale = deltaMode == 0 ? this.config.scale120 / 120 : 1;
    const whole = value => (deltaMode == 0 ? 0 : Math.trunc(value));
    utils.sendWheelEvent(x, y, deltaX * scale, deltaY * scale, 0, deltaMode, this.modifiers(modifiers),
                         whole(deltaX), whole(deltaY), options);
    return VERDICT.consumed;
  }

  /** The widget's text input processor: the path a native IME and keyboard use. */
  textInput(focus = true) {
    if (!this.tip) {
      this.tip = Cc["@mozilla.org/text-input-processor;1"].createInstance(Ci.nsITextInputProcessor);
      this.tipCallback = (tip, notification) => this.onTextInputNotification(tip, notification);
    }
    if (focus) {
      this.ensureFocus();
    }
    if (!this.tip.beginInputTransaction(this.win, this.tipCallback)) {
      throw new Error("text input processor is owned by another transaction");
    }
    return this.tip;
  }

  onTextInputNotification(tip, notification) {
    switch (notification.type) {
      case "request-to-commit":
        tip.commitComposition();
        break;
      case "request-to-cancel":
        tip.cancelComposition();
        break;
      case "notify-focus":
      case "notify-blur":
      case "notify-selection-change":
      case "notify-position-change":
        this.emitTextInput(notification.type);
        break;
    }
    return true;
  }

  /**
   * TEXT_INPUT: whether an editable element has focus, of which kind, and where its caret
   * is. The shell turns secure keyboard entry on for a password field. It names the
   * document (so the shell never applies it to another) and the last input it follows.
   */
  emitTextInput(reason) {
    const utils = this.win.windowUtils;
    let mode = "none";
    let caret = [0, 0, 0, 0];
    try {
      if (reason != "notify-blur" && utils.IMEStatus != utils.IME_STATUS_DISABLED) {
        const hint = utils.focusedInputMode || utils.focusedInputType || "text";
        mode = utils.IMEStatus == utils.IME_STATUS_PASSWORD ? "password" : INPUT_MODES[hint] || "text";
        const selection = utils.sendQueryContentEvent(utils.QUERY_SELECTED_TEXT, 0, 0, 0, 0);
        if (selection.succeeded) {
          const rect = utils.sendQueryContentEvent(utils.QUERY_CARET_RECT, selection.offset + selection.text.length, 0, 0, 0);
          if (rect.succeeded) {
            const scale = this.win.devicePixelRatio || 1;
            caret = [rect.left, rect.top, rect.width, rect.height].map(value => Math.round(value / scale));
          }
        }
      }
    } catch (error) {}
    const composing = !!this.tip?.hasComposition;
    const text = JSON.stringify([mode, caret, composing]);
    if (text == this.lastTextInput || !this.id) {
      return;
    }
    this.lastTextInput = text;
    // At most one per COALESCE_MS, the newest; a password field at once (fail closed).
    this.textInputPending = { gen: this.gen, mode, caret, composing };
    if (mode == "password" || !this.textInputTimer) {
      this.sendTextInput();
    }
  }

  sendTextInput() {
    lazy.clearTimeout(this.textInputTimer);
    this.textInputTimer = null;
    const pending = this.textInputPending;
    if (!pending || this.closing) {
      return;
    }
    this.textInputPending = null;
    const view = new DataView(new ArrayBuffer(48));
    view.setBigUint64(0, BigInt(this.id), true);
    view.setBigUint64(8, BigInt(pending.gen), true);
    view.setBigUint64(16, BigInt(this.lastInputSeq), true);
    pending.caret.forEach((value, index) => view.setInt32(24 + 4 * index, Math.max(-1e6, Math.min(1e6, value)), true));
    view.setUint8(40, TEXT_MODES[pending.mode]);
    view.setUint8(41, pending.composing ? 1 : 0);
    this.host.surfaceSend(KIND.textInput, new Uint8Array(view.buffer));
    // The same state on the control channel, where the shell keeps it per document.
    const [x, y, w, h] = pending.caret.map(value => Math.max(-1e6, Math.min(1e6, value)));
    if (!this.violated) {
      this.host.emit({ event: "text_input", target: this.id, gen: pending.gen, mode: pending.mode, x, y, w: Math.max(0, w), h: Math.max(0, h) });
    }
    this.textInputTimer = lazy.setTimeout(() => this.sendTextInput(), COALESCE_MS);
  }

  syncModifiers(tip, flags) {
    for (const modifier of MODIFIERS) {
      const wanted = !!(flags & modifier.bit);
      if (wanted == this.activeModifiers.has(modifier.name)) {
        continue;
      }
      const event = new this.win.KeyboardEvent("", { key: modifier.key, code: modifier.code });
      if (wanted) {
        tip.keydown(event);
        this.activeModifiers.add(modifier.name);
      } else {
        tip.keyup(event);
        this.activeModifiers.delete(modifier.name);
      }
    }
  }

  /**
   * A key, named by its position (`code`: a USB HID usage of page 7) with the text the
   * shell's keyboard layout produced for it. A key-down also dispatches keypress, which
   * inserts the text of a printable key. Modifier keys arrive as modifier state.
   */
  key(kind, code, modifiers, text, active = true) {
    const tip = active ? this.textInput() : this.tip;
    this.syncModifiers(tip, active ? modifiers : 0);
    const usage = code >>> 16 == 7 ? code & 0xffff : 0;
    if (usage >= 0xe0 && usage <= 0xe7) {
      return VERDICT.consumed; // Shift, Control, Alt, Command themselves
    }
    const known = HID.get(usage);
    let key = text;
    if (known && known.plain === undefined) {
      key = known.code; // Enter, ArrowLeft, F5: the key's name, whatever text came with it
    } else if (!key && known) {
      key = modifiers & 1 ? known.shifted : known.plain;
    }
    const event = new this.win.KeyboardEvent("", {
      key: key || "Unidentified", code: known ? known.code : "", keyCode: known ? known.keyCode : 0,
      repeat: kind == 3,
    });
    if (kind == 2) {
      tip.keyup(event);
    } else {
      tip.keydown(event, known ? tip.KEY_KEEP_KEY_LOCATION_STANDARD : 0);
    }
    return VERDICT.consumed;
  }

  close() {
    this.closing = true;
    this.pendingSecurity = null;
    this.cancelPaintTimer();
    lazy.clearTimeout(this.textInputTimer);
    this.finishNavigation("failure", "closed");
    this.host.closeDialogs(prompt => prompt.target == this, "target_closed");
    this.dropCoalesced();
    try {
      this.browser?.removeProgressListener(this.progress);
    } catch (error) {}
    if (this.win) {
      // Empty data: the compositor stops exporting this window. Frames the shell still
      // holds stay valid until it releases each of them.
      Services.obs.notifyObservers(this.win, "gecko-host-surface-target", "");
      this.win.close();
    }
  }
}

function base64Bytes(text) {
  return Array.from(atob(text), character => character.charCodeAt(0));
}

function hexBytes(text) {
  return text.match(/../g).map(pair => parseInt(pair, 16));
}

export const GeckoHost = {
  started: false,
  token: null,
  targets: new Map(), // the shell's target id -> Target
  pageZoom: new Map(), // committed HTTP(S) origin -> percent, in memory only
  spare: null, // a window made at startup for the first `create`
  earlyConfigs: new Map(), // target id -> a TARGET_CONFIG that came before its `create`
  prompts: new Map(), // request id -> { kind, target, actor, args, resolve, timer }
  nextRequest: 1,
  heartbeat: 0,
  scale: 1,
  gpuLosses: [],
  protections: null, // resolved once: { ok, ... }
  testHooks: null, // set by tests/hooks/TestHooks.sys.mjs in a test application only

  /**
   * Runs when the controller window has loaded. `init` is waiting on the control channel
   * by then (the supervisor wrote it right after the spawn), so `hello` leaves here, before
   * anything else starts.
   */
  start() {
    if (this.started) {
      return;
    }
    this.started = true;
    this.controllerStarted = Date.now();
    let init = null;
    try {
      this.channel = new Channel(CONTROL_FD,
        (message, error) => this.onLine(message, error),
        reason => {
          log("channel:", reason);
          this.exit(reason == "control_closed" ? 0 : 74);
        },
        id => this.targets.get(id)?.endForFlood());
      init = this.channel.readFirst(5000);
    } catch (error) {
      this.exit(70);
      return;
    }
    if (!this.hello(init)) {
      return;
    }
    // Page dialogs: Gecko's prompt service looks for a window actor with this name.
    // Web content processes only get actors that declare themselves safe for them: the
    // parent side below treats every field it receives as untrusted.
    ChromeUtils.registerWindowActor("Prompt", {
      parent: { esModuleURI: "resource://gecko-host/PromptParent.sys.mjs" },
      allFrames: true,
      safeForUntrustedWebProcess: true,
    });
    this.registerPromptCollection();
    this.protections = this.startProtections();
    this.watchGpuProcess();
    this.refuseLongAddresses();
    this.watchLoads();
    if (this.surface && Services.env.get("GECKO_HOST_SPARE") != "0") {
      // Prepare the spare as soon as the shared startup checks succeed.
      const spare = new Target(this);
      this.spare = spare;
      spare.opened = spare.openWhenReady().catch(error => {
        log("the spare window failed:", error);
        if (this.spare == spare) {
          this.spare = null;
        }
        throw error;
      });
      spare.opened.catch(() => {});
    }
    // listen() immediately dispatches commands buffered with init. Install
    // the shared promise and load observers before that synchronous drain.
    this.channel.listen();
  },

  /**
   * A page's own navigation to an address over the bound is stopped before it can commit:
   * the tab stays on its document, and the shell is told with a `nav_fail` whose address is
   * one unit over the bound, which its schema turns into the fault of that tab. A redirect
   * is a channel of its own and is stopped the same way.
   */
  refuseLongAddresses() {
    Services.obs.addObserver(subject => {
      try {
        const channel = subject.QueryInterface(Ci.nsIChannel);
        const info = channel.loadInfo;
        if (info.externalContentPolicyType != Ci.nsIContentPolicy.TYPE_DOCUMENT || channel.URI.spec.length <= MAX_URL) {
          return;
        }
        const target = this.targetOf(info.targetBrowsingContext || info.browsingContext);
        channel.cancel(Cr.NS_BINDING_ABORTED);
        if (target) {
          log("refused an address of", channel.URI.spec.length, "units");
          target.emit("nav_fail", { nav: 0, url: address(channel.URI.spec), certificate: false, cancelled: false });
        }
      } catch (error) {
        log("the address of a load could not be checked:", error);
      }
    }, "http-on-modify-request");
  },

  /**
   * The parent's own record of a tab's document loads, from its network stack: the address
   * of the load that failed last (a refused connection, a name that does not resolve, a
   * certificate) and of the load that got a response last, each kept until the tab's next
   * load starts or its next document commits. They are what the address of a document
   * without an http(s) origin is held against: Gecko's error document (Target.vouched) and
   * its PDF viewer (Target.isViewerOf). The content process only says which address such a
   * document has; the parent's channel did fail or answer.
   */
  watchLoads() {
    const watch = (topic, record) => Services.obs.addObserver(subject => {
      try {
        const channel = subject.QueryInterface(Ci.nsIChannel);
        const info = channel.loadInfo;
        if (info.externalContentPolicyType != Ci.nsIContentPolicy.TYPE_DOCUMENT) {
          return;
        }
        const target = this.targetOf(info.targetBrowsingContext || info.browsingContext);
        if (target) {
          record(target, channel);
        }
      } catch (error) {}
    }, topic);
    // Inside the call that opens the channel: for a load the parent starts itself, inside loadURI.
    watch("http-on-opening-request", (target, channel) => target.loadOpened(channel));
    watch("http-on-modify-request", (target, channel) => {
      target.failedLoad = target.answeredLoad = null;
      target.loadContinues(channel);
    });
    for (const topic of ["http-on-examine-response", "http-on-examine-cached-response", "http-on-examine-merged-response"]) {
      watch(topic, (target, channel) => {
        target.answeredLoad = channel.URI;
        const load = target.loadOf(channel);
        if (load) {
          load.answered = true;
        }
      });
    }
    watch("http-on-stop-request", (target, channel) => target.loadStopped(channel));
  },

  /**
   * beforeunload is asked in the parent through nsIPromptCollection. Firefox's
   * implementation lives in browser/ and opens a tab dialog; without an answer Gecko
   * cancels the navigation, so a page with a beforeunload handler could keep the shell
   * out of its own tab. This one asks the shell and leaves when no answer comes.
   */
  registerPromptCollection() {
    const collection = {
      QueryInterface: ChromeUtils.generateQI(["nsIPromptCollection"]),
      asyncBeforeUnloadCheck: browsingContext => this.beforeUnload(browsingContext),
      // Re-sending a form and uploading a folder need a person's yes: refused until the
      // shell has delegates for them.
      confirmRepost: () => false,
      confirmFolderUpload: () => false,
    };
    const factory = {
      QueryInterface: ChromeUtils.generateQI(["nsIFactory"]),
      createInstance: iid => collection.QueryInterface(iid),
    };
    Components.manager.QueryInterface(Ci.nsIComponentRegistrar).registerFactory(
      Components.ID("{0f6f6f0a-5c0b-4f4e-9f57-6f0f1c1c7a11}"), "gecko-host prompt collection",
      "@mozilla.org/embedcomp/prompt-collection;1", factory);
  },

  /**
   * Firefox's front-end (BrowserGlue) starts the services that keep revocation data and
   * block lists alive; an application without browser/ has to do it itself, or it runs
   * with OneCRL, CRLite, intermediate preloading and Safe Browsing silently off. The
   * result is judged by effect: cert_storage must enforce the six known OneCRL entries.
   */
  async startProtections() {
    const result = { ok: false, onecrl_enforced: 0, onecrl_expected: ONECRL_SERIALS.length, errors: [] };
    const loaded = new Promise(resolve => {
      const observer = () => {
        Services.obs.removeObserver(observer, "remote-security-settings:onecrl-bundle-loaded");
        resolve(true);
      };
      Services.obs.addObserver(observer, "remote-security-settings:onecrl-bundle-loaded");
      lazy.setTimeout(() => resolve(false), PROTECTIONS_DEADLINE_MS);
    });
    try {
      ChromeUtils.importESModule("moz-src:///security/manager/ssl/RemoteSecuritySettings.sys.mjs")
        .RemoteSecuritySettings.init();
    } catch (error) {
      result.errors.push("remote_security_settings: " + String(error).slice(0, 200));
    }
    try {
      ChromeUtils.importESModule("resource://gre/modules/SafeBrowsing.sys.mjs").SafeBrowsing.init();
      result.safe_browsing = true;
    } catch (error) {
      result.errors.push("safe_browsing: " + String(error).slice(0, 200));
    }
    result.onecrl_loaded = await loaded;
    try {
      const storage = Cc["@mozilla.org/security/certstorage;1"].getService(Ci.nsICertStorage);
      const issuer = base64Bytes(ONECRL_ISSUER);
      for (const serial of ONECRL_SERIALS) {
        if (storage.getRevocationState(issuer, hexBytes(serial), [], []) == Ci.nsICertStorage.STATE_ENFORCE) {
          result.onecrl_enforced++;
        }
      }
    } catch (error) {
      result.errors.push("cert_storage: " + String(error).slice(0, 200));
    }
    try {
      const lists = Cc["@mozilla.org/url-classifier/listmanager;1"].getService(Ci.nsIUrlListManager);
      const tables = (Services.prefs.getStringPref("urlclassifier.trackingTable", "") + "," +
        Services.prefs.getStringPref("urlclassifier.phishTable", "") + "," +
        Services.prefs.getStringPref("urlclassifier.malwareTable", "")).split(",").filter(Boolean);
      result.lists_with_update_source = tables.filter(table => lists.getUpdateUrl(table)).slice(0, 24);
    } catch (error) {
      result.errors.push("list_manager: " + String(error).slice(0, 200));
    }
    result.ok = result.onecrl_enforced == result.onecrl_expected && result.safe_browsing === true;
    result.ready_ms = Date.now() - this.controllerStarted;
    log("protections", JSON.stringify(result));
    return result;
  },

  /**
   * Compositing and WebGL belong in the sandboxed GPU process. Gecko restarts a lost GPU
   * process and, after enough losses, would move both into this unsandboxed process (or
   * crash). A page that can crash the GPU process can do it every time, so the engine
   * stops with a reason instead: the shell decides about a restart.
   */
  watchGpuProcess() {
    Services.obs.addObserver(() => {
      const now = Date.now();
      this.gpuLosses = this.gpuLosses.filter(time => now - time < GPU_LOSS_WINDOW_MS);
      this.gpuLosses.push(now);
      if (this.gpuLosses.length >= (this.gpuLossLimit || GPU_LOSS_LIMIT)) {
        this.fatal("gpu_process_unstable", 71);
      }
    }, "compositor:process-aborted");
    // After the GPU process is lost and restarted, the new compositor has no display list
    // of our windows until the parent paints them again. A Cocoa window asks for that paint
    // itself (nsCocoaWindow::NotifyCompositorSessionLost); a headless one does not, so the
    // frames would stay empty until something else painted. Paint at once, and once more
    // when the content processes have reconnected.
    Services.obs.addObserver(() => {
      if (this.exiting) {
        return;
      }
      const repaint = () => {
        for (const target of this.targets.values()) {
          if (target.win) {
            target.repaint();
          }
        }
      };
      repaint();
      if (this.targets.size && !this.usingGpuProcess()) {
        this.fatal("gpu_process_unavailable", 71);
        return;
      }
      lazy.setTimeout(repaint, 400);
      log("compositor restarted, gpu process:", this.usingGpuProcess());
    }, "compositor-reinitialized");
  },

  usingGpuProcess() {
    return Cc["@mozilla.org/gfx/info;1"].getService(Ci.nsIGfxInfo).usingGPUProcess;
  },

  emit(event) {
    try {
      // Latest state of one document (contract §7.4): only the newest waits for the shell.
      // So does the newest end of a load the page itself started (a page replaces its own
      // navigation as often as it likes), and the newest heartbeat.
      let key = null;
      if (LATEST_STATE.has(event.event)) {
        key = `${event.event}:${event.target}:${event.gen}`;
      } else if (event.event == "nav_fail" && !event.nav) {
        key = `nav_fail:${event.target}:${event.gen}:${event.certificate}`;
      } else if (event.event == "heartbeat") {
        key = "heartbeat";
      }
      this.channel.write(event, key);
    } catch (error) {
      log("emit failed:", error);
    }
  },

  /** The answer to `create`, `navigate` or `reload`, once per command. */
  completed(id, ok, error) {
    const event = { event: "completed", id, ok };
    if (!ok) {
      event.error = String(error || "failed").slice(0, 64);
    }
    this.emit(event);
  },

  /** The engine cannot go on safely: say why, then stop every Gecko process. */
  fatal(reason, exitCode) {
    if (this.exiting) {
      return;
    }
    log("fatal:", reason);
    if (this.token) {
      this.emit({ event: "fatal", reason: String(reason).slice(0, 256) });
    }
    this.exit(exitCode);
  },

  /**
   * Stops every Gecko process. The teardown runs in a task of its own: the caller can be
   * inside a Gecko notification (a lost GPU process, a load event), and closing windows or
   * quitting in there re-enters the code that sent it. Seen: stopping inside
   * "compositor:process-aborted" made GPUProcessManager shut the same process host down
   * twice, and the parent crashed instead of exiting with its reason.
   */
  exit(code) {
    if (this.exiting) {
      return;
    }
    this.exiting = true;
    lazy.clearTimeout(this.telemetryTimer);
    const quit = () => {
      for (const target of [...this.targets.values(), this.spare]) {
        target?.close();
      }
      this.targets.clear();
      this.channel?.flush(250);
      this.channel?.worker?.terminate();
      Services.startup.quit(Ci.nsIAppStartup.eForceQuit, code);
    };
    const settle = this.telemetryStarted === undefined ? 0
      : TELEMETRY_SETTLE_MS - (ChromeUtils.now() - this.telemetryStarted);
    if (settle > 0) {
      lazy.setTimeout(quit, settle); // the telemetry library is still starting (see above)
    } else {
      Services.tm.dispatchToMainThread(quit);
    }
  },

  /**
   * Firefox's front-end starts the telemetry library (StartupTelemetry); an application
   * without browser/ has to. Upload and recording are off by pref, so it runs empty and
   * sends nothing. Left unstarted it queues every metric call in memory, and Firefox would
   * start it during shutdown (telemetry.fog.init_on_shutdown), which is a race it can lose.
   */
  startTelemetryLibrary() {
    this.telemetryTimer = null;
    if (this.exiting) {
      return;
    }
    const now = Date.now();
    const quietAt = Math.min(this.lastCommand + TELEMETRY_QUIET_MS, this.telemetryLatest);
    if (now < quietAt) { // the shell is busy with this engine: not now
      this.telemetryTimer = lazy.setTimeout(() => this.startTelemetryLibrary(), quietAt - now);
      return;
    }
    try {
      const begin = ChromeUtils.now();
      Services.fog.initializeFOG();
      this.telemetryStarted = ChromeUtils.now();
      log("telemetry library started, main thread held for", (ChromeUtils.now() - begin).toFixed(1), "ms");
    } catch (error) {
      log("telemetry library:", String(error).slice(0, 200));
    }
  },

  targetOf(browsingContext) {
    const browser = browsingContext?.top?.embedderElement;
    return browser ? [...this.targets.values()].find(candidate => candidate.browser == browser) : undefined;
  },

  /** Asks the shell (`dialog`); resolved by its `answer`, or by closePrompt with the safe default. */
  openPrompt(target, kind, timeoutMs, message, entry) {
    const req = this.nextRequest++;
    return new Promise(resolve => {
      const prompt = { kind, target, resolve, ...entry };
      if (timeoutMs) {
        prompt.timer = lazy.setTimeout(() => this.closePrompt(req, "timeout"), timeoutMs);
      }
      this.prompts.set(req, prompt);
      target.emit("dialog", { req, kind, message: String(message).slice(0, MAX_DIALOG_SENT) });
    });
  },

  /** Answers a prompt with its safe default: a dialog is dismissed, beforeunload leaves. */
  closePrompt(req, reason) {
    const prompt = this.prompts.get(req);
    if (!prompt) {
      return;
    }
    this.prompts.delete(req);
    lazy.clearTimeout(prompt.timer);
    log("request", req, "closed:", reason);
    prompt.resolve(prompt.kind == "beforeunload" ? true : { promptAborted: true });
  },

  /**
   * A page called alert(), confirm() or prompt(): ask the shell and resolve when its
   * `answer` arrives. The page's content process waits in the meantime, as it does behind
   * Firefox's own dialog. The shell shows it under the origin it knows for the target's
   * committed document, and refuses it without UI when it has none.
   *
   * `args` comes from a web content process: nothing in it is trusted. Who is asking is
   * taken from the actor's window global, which the parent process keeps itself.
   */
  openDialog(actor, args) {
    const target = this.targetOf(actor.browsingContext);
    const type = args && typeof args.promptType == "string" && Object.hasOwn(DIALOG_TYPES, args.promptType)
      ? DIALOG_TYPES[args.promptType] : null;
    const open = [...this.prompts.values()].filter(prompt => prompt.target == target).length;
    if (!target || target.closing || target.leaving || target.violated || !type || open >= MAX_PROMPTS_PER_TARGET) {
      return Promise.resolve({ promptAborted: true });
    }
    // The shell shows a dialog under the origin of the tab's committed document and the
    // event has no field for another one. So only a document of that origin may ask: the
    // top document, or a frame that is same-origin with it. A frame of another origin
    // (or a sandboxed one) gets its dialog dismissed, unasked.
    let sameOrigin = false;
    try {
      const asking = actor.manager;
      const top = actor.browsingContext.top.currentWindowGlobal;
      sameOrigin = asking === top || asking.documentPrincipal.equals(top.documentPrincipal);
    } catch (error) {}
    if (!sameOrigin) {
      log("dismissed a dialog of a frame of another origin than its tab's document");
      return Promise.resolve({ promptAborted: true });
    }
    return this.openPrompt(target, type, 0, args.text ?? "", { actor, args });
  },

  /** nsIPromptCollection.asyncBeforeUnloadCheck: true lets the navigation go on. */
  beforeUnload(browsingContext) {
    const target = this.targetOf(browsingContext);
    if (!target || target.closing || target.violated) {
      return Promise.resolve(true);
    }
    return this.openPrompt(target, "beforeunload", BEFORE_UNLOAD_TIMEOUT_MS, "", {});
  },

  /** The shell's `answer`: `allow` accepts a dialog, or leaves the page (beforeunload). */
  answer(target, req, allow) {
    const prompt = this.prompts.get(req);
    if (!prompt || prompt.target != target) {
      return; // closed meanwhile (a commit, a timeout): the shell's answer came late
    }
    this.prompts.delete(req);
    lazy.clearTimeout(prompt.timer);
    if (prompt.kind == "beforeunload") {
      prompt.resolve(allow);
      if (!allow) {
        target.leaving = false;
        const navigation = target.navigation;
        if (navigation) {
          target.emit("nav_fail", { nav: navigation.nav, url: "", certificate: false, cancelled: true });
        }
        target.finishNavigation("failure", "unload_refused");
      }
    } else {
      prompt.resolve({
        ok: allow, buttonNumClicked: allow ? 0 : 1, checked: !!prompt.args.checked, value: prompt.args.value,
      });
    }
  },

  closeDialogs(matches, reason) {
    for (const [req, prompt] of this.prompts) {
      if (matches(prompt)) {
        this.closePrompt(req, reason);
      }
    }
  },

  setScale(scale) {
    if (scale && scale != this.scale) {
      this.scale = scale;
      // Headless widgets have no screen to take a backing scale from. One scale for the
      // whole host: the shell's windows of one identity share a display in M1.
      Services.prefs.setStringPref("layout.css.devPixelsPerPx", String(scale));
    }
  },

  /** Milliseconds from process creation to each startup milestone Gecko recorded. */
  startupTimes() {
    const info = Services.startup.getStartupInfo();
    const times = {};
    for (const [name, value] of Object.entries(info)) {
      if (value instanceof Date && info.process instanceof Date) {
        times[name] = value - info.process;
      }
    }
    // controller: this module started (the controller window exists). hello: `hello` is
    // written.
    times.controller = this.controllerStarted - info.process;
    times.hello = Date.now() - info.process;
    return times;
  },

  /** One of this file's own messages for the shell's receiver (HEARTBEAT, INPUT_ACK, TEXT_INPUT). */
  surfaceSend(kind, body) {
    if (this.surface && !this.exiting) {
      Services.obs.notifyObservers(null, "gecko-host-surface-send",
        toHex([kind & 0xff, kind >> 8]) + toHex(body));
    }
  },

  /** A message of the shell's receiver that the compositor widget passed on. */
  onSurfaceMessage(hex) {
    if (this.exiting) {
      return;
    }
    const bytes = new Uint8Array(hex.match(/../g).map(pair => parseInt(pair, 16)));
    const kind = bytes[0] | (bytes[1] << 8);
    const body = new Body(bytes.subarray(2));
    const id = body.u64();
    const target = this.targets.get(id);
    if (kind == KIND.targetConfig) {
      const config = { seq: body.u32(), width: body.u32(), height: body.u32(), scale120: body.u32() };
      body.skip(2); // colour space: sRGB frames either way
      config.flags = body.u8();
      body.skip(1);
      config.frameRate = body.u16();
      if (!config.seq || !config.width || !config.height || config.width > 8192 || config.height > 8192 ||
          config.scale120 < 120 || config.scale120 > 960 || !config.frameRate ||
          (target && config.seq <= target.config.seq)) {
        this.fatal("surface_bad_config", 64);
        return;
      }
      if (target) {
        if (!target.closing) {
          target.applyConfig(config);
        }
        return;
      }
      // The two channels are not ordered against each other: a new target's first config
      // can be here before its `create`. Kept for it (the newest one, for a bounded number
      // of targets; ids are never reused, so one for a closed target is only forgotten).
      this.earlyConfigs.delete(id);
      this.earlyConfigs.set(id, config);
      if (this.earlyConfigs.size > MAX_TARGETS) {
        this.earlyConfigs.delete(this.earlyConfigs.keys().next().value);
      }
      return;
    }
    if (!target || target.closing) {
      return; // closed meanwhile: the shell closes it too
    }
    switch (kind) {
      case KIND.beginFrame:
        // Self-paced: the only tick the shell sends is a request to repaint.
        if (target.win) {
          target.repaint();
        }
        return;
      case KIND.pointer: case KIND.wheel: case KIND.key: case KIND.gesture: case KIND.drag:
      case KIND.imeSetComposition: case KIND.imeCommit: case KIND.imeFinish: case KIND.imeCancel:
        if (target.win) {
          target.input(kind, body);
        }
        return;
    }
    this.fatal("surface_unknown_kind", 64);
  },

  /** Connects the compositor widget to the shell's receiver (`init.surface`). */
  connectSurface(surface, identity) {
    if (!surface || typeof surface != "object" || !/^[A-Za-z0-9._-]{8,127}$/.test(surface.service || "") ||
        !/^[0-9a-f]{64}$/.test(surface.token || "")) {
      return "bad_surface";
    }
    const connected = Cc["@mozilla.org/supports-PRBool;1"].createInstance(Ci.nsISupportsPRBool);
    Services.obs.notifyObservers(connected, "gecko-host-surface-connect",
      `${surface.service} ${surface.token} ${identity} ${CAPABILITIES}`);
    if (!connected.data) {
      log("surface connect failed (is this Gecko build patched with patches/gecko-host?)");
      return "surface_connect_failed";
    }
    this.surface = true;
    // The transport failed (receiver gone, queue full, wrong sender, a release of a frame
    // that is not outstanding): frames have stopped, so the host is useless.
    Services.obs.addObserver((subject, topic, reason) => this.fatal(reason, 70), "gecko-host-surface-failed");
    Services.obs.addObserver((subject, topic, data) => {
      try {
        this.onSurfaceMessage(data);
      } catch (error) {
        log("surface message failed:", error);
        this.fatal("surface_bad_message", 64);
      }
    }, "gecko-host-surface-message");
    Services.obs.addObserver((subject, topic, data) => {
      const [id, gen] = data.split(" ").map(Number);
      this.targets.get(id)?.onPresented(gen);
    }, "gecko-host-surface-presented");
    return null;
  },

  /**
   * `init`, the supervisor's first line, and the answer to it. The token proves this is
   * the process the shell started; nothing else in `hello` is trusted by the shell (the
   * sandbox verdict is the kernel's, the build is the pin's).
   */
  hello(init) {
    if (!init || typeof init != "object" || init.cmd !== "init" || init.protocol !== PROTOCOL ||
        !/^[0-9a-f]{32}$/.test(init.token || "") || !Number.isSafeInteger(init.identity) || init.identity < 0) {
      log("no valid init on the control channel");
      this.exit(64);
      return false;
    }
    this.token = init.token;
    // The Gecko build and this application: what the pin names (tools/make_pin.py).
    const build = `${Services.appinfo.platformBuildID}-${Services.appinfo.appBuildID}`;
    this.emit({
      event: "hello", token: init.token, pid: Services.appinfo.processID, protocol: PROTOCOL, engine: "gecko",
      build_id: build, test_hooks: !!this.testHooks, restore_full: true, presentation: "frames",
    });
    log("hello", build, "startup", JSON.stringify(this.startupTimes()));
    if (init.surface !== undefined) {
      const failure = this.connectSurface(init.surface, init.identity);
      if (failure) {
        this.fatal(failure, 64);
        return false;
      }
    }
    this.lastCommand = Date.now();
    this.telemetryLatest = this.lastCommand + TELEMETRY_LATEST_MS;
    this.telemetryTimer = lazy.setTimeout(() => this.startTelemetryLibrary(), TELEMETRY_QUIET_MS);
    // Both from this thread: a main thread that hangs stops them, and the shell notices.
    const beat = () => {
      if (this.exiting) {
        return;
      }
      this.emit({ event: "heartbeat", n: ++this.heartbeat });
      const body = new DataView(new ArrayBuffer(16));
      body.setBigUint64(0, BigInt(this.heartbeat), true);
      body.setBigUint64(8, BigInt(Math.round(ChromeUtils.now() * 1e6)), true);
      this.surfaceSend(KIND.heartbeat, new Uint8Array(body.buffer));
    };
    const timer = Cc["@mozilla.org/timer;1"].createInstance(Ci.nsITimer);
    timer.initWithCallback(beat, 1000, Ci.nsITimer.TYPE_REPEATING_SLACK);
    this.heartbeatTimer = timer;
    beat();
    return true;
  },

  /** The shell sent something no shell sends: say so and stop. */
  protocolError(reason) {
    this.fatal("bad_command:" + reason, 64);
  },

  onLine(message, error) {
    if (this.exiting) {
      return;
    }
    if (error || !message || typeof message != "object" || typeof message.cmd != "string") {
      this.protocolError(error || "malformed_json");
      return;
    }
    this.lastCommand = Date.now();
    try {
      this.dispatch(message);
    } catch (failure) {
      log(`command ${message.cmd} failed:`, failure, failure?.stack || "");
      if (Number.isSafeInteger(message.id) && ["create", "navigate", "reload"].includes(message.cmd)) {
        this.completed(message.id, false, "command_failed");
      }
    }
  },

  async create(command) {
    const { target: id, url, visible } = command;
    if (this.targets.has(id) || this.targets.size >= MAX_TARGETS || typeof visible != "boolean") {
      this.completed(command.id, false, "bad_target");
      return;
    }
    const target = this.spare || new Target(this);
    const opened = target.opened || target.openWhenReady();
    this.spare = null;
    this.targets.set(id, target);
    target.id = id; // TARGET_CONFIG can arrive before the window is there
    target.visible = visible;
    const early = this.earlyConfigs.get(id);
    if (early) {
      this.earlyConfigs.delete(id);
      target.config = early;
    }
    const abandon = reason => {
      if (!target.closing) {
        target.close();
        this.targets.delete(id);
      }
      this.completed(command.id, false, reason);
    };
    let refused;
    try {
      refused = await opened;
    } catch (error) {
      abandon("create_failed");
      return;
    }
    if (target.closing) {
      this.completed(command.id, false, "closed");
      return;
    }
    if (refused) {
      abandon(refused);
      return;
    }
    target.adopt(id, target.visible);
    if (!this.usingGpuProcess()) {
      // Compositing (and WebGL) would run in this unsandboxed process.
      abandon("gpu_process_unavailable");
      this.fatal("gpu_process_unavailable", 71);
      return;
    }
    log("created", id, "compositor:", target.win.windowUtils.layerManagerType);
    const refusal = target.load(command, url);
    if (refusal) {
      this.completed(command.id, false, refusal); // the target stays, on its blank document
    }
  },

  dispatch(message) {
    const { cmd, id, target: targetId } = message;
    if (cmd == "quit") {
      this.exit(0);
      return;
    }
    if (cmd == "test") {
      if (!this.testHooks) {
        this.protocolError("test_in_product");
        return;
      }
      Promise.resolve().then(() => this.testHooks(message.do)).catch(error => log("test hook failed:", error));
      return;
    }
    const answered = cmd == "create" || cmd == "navigate" || cmd == "reload";
    if (!Number.isSafeInteger(targetId) || targetId < 1 || (answered && (!Number.isSafeInteger(id) || id < 1))) {
      this.protocolError("bad_" + (answered ? "id" : "target"));
      return;
    }
    if (answered && (!Number.isSafeInteger(message.nav) || message.nav < 0 ||
        !["user", "agent", "restore"].includes(message.cause))) {
      this.protocolError("bad_navigation");
      return;
    }
    if (cmd == "create") {
      this.create(message).catch(failure => {
        log("create failed:", failure, failure?.stack || "");
        this.completed(id, false, "command_failed");
      });
      return;
    }
    const target = this.targets.get(targetId);
    if (!target || target.closing || !target.browser) {
      // Closed or not there yet: a command is answered, anything else has nothing to do.
      if (cmd == "close" && target && !target.closing) {
        target.close();
        this.targets.delete(targetId);
      } else if (cmd == "visibility" && target && !target.closing) {
        target.visible = message.visible === true;
      } else if (answered) {
        this.completed(id, false, "closed");
      }
      return;
    }
    switch (cmd) {
      case "navigate":
      case "reload": {
        const refusal = cmd == "navigate" ? target.load(message, message.url) : target.reload(message);
        if (refusal) {
          this.completed(id, false, refusal);
        }
        return;
      }
      case "page_zoom":
        if (!Number.isSafeInteger(message.gen) || message.gen < 1 ||
            !["in", "out", "reset"].includes(message.op)) {
          this.protocolError("bad_page_zoom");
          return;
        }
        target.stepZoom(message.op, message.gen);
        return;
      case "history":
        if (message.op !== "back" && message.op !== "forward") {
          this.protocolError("bad_history_op");
          return;
        }
        target.stepHistory(message.op);
        return;
      case "close":
        target.close();
        this.targets.delete(targetId);
        return;
      case "visibility":
        target.visible = message.visible === true;
        target.applyConfig(null);
        return;
      case "freeze":
        if (typeof message.frozen != "boolean") {
          break;
        }
        target.reportLife(message.frozen ? "unsupported" : null);
        return;
      case "answer":
        this.answer(target, message.req, message.allow === true);
        return;
      case "commit_ack":
      case "cover":
        return; // remote-layer presentation only; this host presents frames
    }
    this.protocolError("unknown_command");
  },
};
