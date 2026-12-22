/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. https://mozilla.org/MPL/2.0/ */

// Content half of the agent workspace page actor. One instance per document
// (every frame) of an agent-owned tab. It reads the page as an accessibility
// tree with stable uids, and acts on it with trusted input events that are
// synthesized inside this content process, so a tab never has to be the
// visible one. Nothing here runs for tabs the workspace does not own.

const PAGES_KEY = "axiosozo:workspace:pages";
const EVENT_UTILS = "chrome://remote/content/external/EventUtils.js";

const lazy = {};
ChromeUtils.defineLazyGetter(lazy, "accessibility", () =>
  Cc["@mozilla.org/accessibilityService;1"].getService(Ci.nsIAccessibilityService));

class PageError extends Error {
  constructor(code, message) { super(message || code); this.code = code; }
}

// ── Console collection: one set of observers per content process ────────────
const consoleWindows = new Map(); // innerWindowId → actor
let consoleInstalled = false;

function preview(value, win) {
  const type = typeof value;
  if (value === null || type === "undefined" || type === "number" || type === "boolean" || type === "bigint") return String(value);
  if (type === "string") return value;
  if (type === "symbol") return value.toString();
  if (type === "function") return `function ${value.name || "(anonymous)"}()`;
  try {
    const raw = Cu.waiveXrays(value);
    if (raw instanceof win.Error || (raw && typeof raw.stack === "string" && typeof raw.message === "string")) {
      return `${raw.name || "Error"}: ${raw.message}`;
    }
    if (raw instanceof win.Element) return `<${raw.localName}${raw.id ? "#" + raw.id : ""}>`;
    const text = win.JSON.stringify(raw);
    if (typeof text === "string") return text.length > 2000 ? text.slice(0, 2000) + "…" : text;
  } catch {}
  try { return Object.prototype.toString.call(value); } catch { return "[object]"; }
}

// console.log and friends
function onConsoleCall(message) {
  try {
    const event = message.wrappedJSObject;
    const actor = consoleWindows.get(Number(event?.innerID));
    if (!actor) return;
    const win = actor.liveWindow();
    if (!win) return;
    let text = "";
    try { text = Array.from(event.arguments ?? [], item => preview(item, win)).join(" "); } catch {}
    actor.report({ type: String(event.level || "log"), text, url: event.filename || "", line: event.lineNumber || 0,
      stack: stackOf(event.stacktrace) });
  } catch {}
}

const consoleObserver = {
  QueryInterface: ChromeUtils.generateQI(["nsIObserver", "nsIConsoleListener"]),
  observe(subject, topic) {
    if (topic === "console-api-log-event") { onConsoleCall(subject); return; }
    // Script errors and warnings (nsIConsoleListener.observe has one argument).
    if (topic === undefined && subject instanceof Ci.nsIScriptError) {
      const actor = consoleWindows.get(subject.innerWindowID);
      if (!actor) return;
      if (/css/i.test(subject.category || "")) return;
      const warning = (subject.flags & Ci.nsIScriptError.warningFlag) !== 0;
      const info = (subject.flags & Ci.nsIScriptError.infoFlag) !== 0;
      actor.report({ type: info ? "info" : warning ? "warn" : "error", text: subject.errorMessage || "", url: subject.sourceName || "",
        line: subject.lineNumber || 0, stack: stackOf(subject.stack) });
    }
  },
};

function stackOf(stack) {
  try {
    if (Array.isArray(stack)) {
      return stack.slice(0, 20).map(frame => `${frame.functionName || "(anonymous)"}@${frame.filename}:${frame.lineNumber}`).join("\n");
    }
    const lines = [];
    for (let frame = stack; frame && lines.length < 20; frame = frame.parent) {
      lines.push(`${frame.functionDisplayName || "(anonymous)"}@${frame.source}:${frame.line}`);
    }
    return lines.join("\n");
  } catch { return ""; }
}

function installConsole() {
  if (consoleInstalled) return;
  consoleInstalled = true;
  try {
    Cc["@mozilla.org/consoleAPI-storage;1"].getService(Ci.nsIConsoleAPIStorage)
      .addLogEventListener(onConsoleCall, Cc["@mozilla.org/systemprincipal;1"].createInstance(Ci.nsIPrincipal));
  } catch { Services.obs.addObserver(consoleObserver, "console-api-log-event"); } // Gecko before 105
  Services.console.registerListener(consoleObserver);
}

// ── Accessibility tree → compact lines ──────────────────────────────────────
const GENERIC = new Set(["", "generic", "none", "presentation", "paragraph", "section", "text container", "group", "div",
  "blockquote", "figure", "caption", "term", "definition", "mark", "strong", "emphasis", "subscript", "superscript",
  "code", "time", "insertion", "deletion", "landmark", "grouping", "nothing", "pane", "panel", "label", "form"]);
const SKIP = new Set(["list item marker", "listmarker", "whitespace", "statictext-marker"]);
const GECKO_ROLE = { "text leaf": "StaticText", "statictext": "StaticText", "password text": "textbox", "entry": "textbox",
  "pushbutton": "button", "checkbutton": "checkbox", "radiobutton": "radio", "internal frame": "Iframe", "graphic": "img",
  "combobox list": "listbox", "combobox option": "option", "text": "generic", "html container": "generic", "app root": "document",
  "toggle button": "button", "menuitem": "menuitem", "page tab": "tab", "page tab list": "tablist", "property page": "tabpanel",
  "outline": "tree", "outlineitem": "treeitem", "editcombobox": "combobox", "listbox option": "option", "richoption": "option" };
const VALUE_ROLES = new Set(["textbox", "searchbox", "combobox", "spinbutton", "slider", "progressbar", "scrollbar", "meter"]);

function quote(text) {
  return JSON.stringify(String(text).replace(/\s+/g, " ").trim());
}

export class AxioSozoWorkspacePageChild extends JSWindowActorChild {
  #uids = new Map();        // number → WeakRef<Node>
  #ids = new WeakMap();     // Node → number
  #next = 1;
  #eventUtils = null;
  #tracked = false;
  #windowId = 0;
  #initRan = false;

  liveWindow() {
    try { return this.contentWindow; } catch { return null; }
  }

  #config() {
    try {
      const pages = Services.cpmm.sharedData.get(PAGES_KEY);
      return pages?.get?.(this.browsingContext.browserId) ?? null;
    } catch { return null; }
  }

  #track() {
    if (this.#tracked) return;
    const win = this.liveWindow();
    if (!win) return;
    this.#tracked = true;
    this.#windowId = win.windowGlobalChild?.innerWindowId ?? 0;
    installConsole();
    if (this.#windowId) consoleWindows.set(this.#windowId, this);
  }

  didDestroy() {
    if (this.#windowId) consoleWindows.delete(this.#windowId);
  }

  report(entry) {
    try { this.sendAsyncMessage("console", { ...entry, time: Date.now(), top: this.browsingContext.parent === null }); } catch {}
  }

  handleEvent(event) {
    if (event.type !== "DOMWindowCreated") return;
    const config = this.#config();
    if (!config) return;
    this.#track();
    if (config.initScript && !this.#initRan && this.browsingContext.parent === null) {
      this.#initRan = true;
      try { this.#sandbox().eval(config.initScript); }
      catch (error) { this.report({ type: "error", text: `initScript: ${error}`, url: "", line: 0 }); }
    }
  }

  async receiveMessage({ name, data }) {
    this.#track();
    try {
      switch (name) {
        case "snapshot": return { ok: await this.#snapshot(data) };
        case "act": return { ok: await this.#act(data) };
        case "fill": return { ok: await this.#fill(data) };
        case "keys": return { ok: await this.#keys(data) };
        case "evaluate": return { ok: await this.#evaluate(data) };
        case "waitFor": return { ok: await this.#waitFor(data) };
        case "rect": return { ok: this.#rect(data) };
        case "styles": return { ok: this.#styles(data) };
        case "setFiles": return { ok: this.#setFiles(data) };
        case "info": return { ok: this.#info() };
        case "geolocation": {
          // The override lives on the page's browsing context in this process (as WebDriver BiDi sets it).
          const { coords } = data;
          if (!coords) this.browsingContext.top.setGeolocationServiceOverride();
          else this.browsingContext.top.setGeolocationServiceOverride({ coords: { latitude: coords.latitude, longitude: coords.longitude, accuracy: coords.accuracy,
            altitude: null, altitudeAccuracy: null, heading: null, speed: null }, timestamp: Date.now() });
          return { ok: true };
        }
      }
      throw new PageError("UNKNOWN_METHOD", name);
    } catch (error) {
      return { error: { code: error?.code || "PAGE_ERROR", message: String(error?.message ?? error) } };
    }
  }

  // ── helpers ───────────────────────────────────────────────────────────────
  get #win() {
    const win = this.liveWindow();
    if (!win) throw new PageError("PAGE_GONE", "the document went away");
    return win;
  }

  #sleep(ms) { return new Promise(resolve => this.#win.setTimeout(resolve, ms)); }

  // One refresh tick (accessibility and layout settle on it), or 120 ms when the tab is not being rendered.
  #tick() {
    const win = this.#win;
    return new Promise(resolve => {
      let done = false;
      const finish = () => { if (!done) { done = true; resolve(); } };
      try { win.requestAnimationFrame(() => win.setTimeout(finish, 0)); } catch {}
      win.setTimeout(finish, 120);
    });
  }

  #events() {
    if (!this.#eventUtils) {
      const win = this.#win;
      const scope = { window: win, parent: win, _EU_Ci: Ci, _EU_Cc: Cc,
        setTimeout: (callback, ms) => win.setTimeout(callback, ms), clearTimeout: id => win.clearTimeout(id) };
      Services.scriptloader.loadSubScript(EVENT_UTILS, scope);
      this.#eventUtils = scope;
    }
    return this.#eventUtils;
  }

  #sandbox() {
    const win = this.#win;
    const sandbox = Cu.Sandbox(win, { sandboxPrototype: win, wantXrays: false, sameZoneAs: win, sandboxName: "axiosozo-agent" });
    return { eval: source => Cu.evalInSandbox(source, sandbox, "latest", "agent-script", 1), sandbox };
  }

  #uidFor(node, frame) {
    let id = this.#ids.get(node);
    if (!id) {
      id = this.#next++;
      this.#ids.set(node, id);
      this.#uids.set(id, Cu.getWeakReference(node));
      if (this.#uids.size > 50000) {
        for (const [key, ref] of this.#uids) { if (!ref.get()) this.#uids.delete(key); }
      }
    }
    return `${frame}_${id}`;
  }

  #node(uid) {
    const id = Number(String(uid).split("_").pop());
    const node = this.#uids.get(id)?.get();
    if (!node || !node.isConnected || node.ownerDocument !== this.liveWindow()?.document) {
      throw new PageError("STALE_UID", `uid ${uid} is no longer on the page; take a new snapshot`);
    }
    return node;
  }

  #element(uid) {
    const node = this.#node(uid);
    const element = node.nodeType === 1 ? node : node.parentElement;
    if (!element) throw new PageError("STALE_UID", `uid ${uid} has no element`);
    return element;
  }

  #isCredential(element) {
    if (!element || element.localName !== "input") return false;
    if (element.type === "password" || element.hasBeenTypePassword) return true;
    const tokens = (element.getAttribute("autocomplete") || "").toLowerCase().split(/\s+/);
    return tokens.includes("current-password") || tokens.includes("new-password") || tokens.includes("one-time-code");
  }

  #guardCredential(element, refuse) {
    if (refuse && this.#isCredential(element)) {
      throw new PageError("CREDENTIALS_HUMAN_ONLY", "this is a password or one-time-code field of a real account; ask the human to sign in (request_human_login)");
    }
  }

  // Scrolls the element into view and returns a point inside it, in this frame's viewport.
  #point(element) {
    const win = this.#win;
    try { element.scrollIntoView({ block: "center", inline: "center", behavior: "instant" }); } catch {}
    const rects = element.getClientRects();
    let rect = null;
    for (const candidate of rects) { if (candidate.width > 0 && candidate.height > 0) { rect = candidate; break; } }
    rect ??= element.getBoundingClientRect();
    if (!rect || (rect.width === 0 && rect.height === 0)) throw new PageError("NOT_VISIBLE", "the element has no visible box");
    const left = Math.max(rect.left, 0), top = Math.max(rect.top, 0);
    const right = Math.min(rect.right, win.innerWidth), bottom = Math.min(rect.bottom, win.innerHeight);
    if (right <= left || bottom <= top) throw new PageError("NOT_VISIBLE", "the element is outside the viewport and cannot be scrolled into view");
    return { x: (left + right) / 2, y: (top + bottom) / 2 };
  }

  #describe(element) {
    const name = element.getAttribute?.("aria-label") || element.innerText || element.value || element.getAttribute?.("title") || "";
    return `<${element.localName}> ${quote(String(name).slice(0, 60))}`;
  }

  #info() {
    const win = this.#win;
    const doc = win.document;
    const active = doc.activeElement;
    return { url: doc.documentURI, title: doc.title, readyState: doc.readyState, hasFocus: doc.hasFocus(), visibility: doc.visibilityState,
      width: win.innerWidth, height: win.innerHeight, scrollX: win.scrollX, scrollY: win.scrollY,
      scrollWidth: doc.documentElement?.scrollWidth ?? 0, scrollHeight: doc.documentElement?.scrollHeight ?? 0,
      dpr: win.devicePixelRatio, focusedFrame: active && (active.localName === "iframe" || active.localName === "frame") ? active.browsingContext?.id ?? null : null };
  }

  // ── snapshot ──────────────────────────────────────────────────────────────
  async #snapshot({ frame = "0", verbose = false }) {
    const win = this.#win;
    const doc = win.document;
    await this.#tick();
    // The tree is built on a refresh tick after the accessibility service first sees the document.
    let root = null;
    for (let waited = 0; waited <= 3000; waited += 20) {
      root = lazy.accessibility.getAccessibleFor(doc);
      if (root) {
        const state = {}, extra = {};
        root.getState(state, extra);
        const busy = (state.value & Ci.nsIAccessibleStates.STATE_BUSY) !== 0;
        let built = false;
        try { built = root.childCount > 0 || !doc.body?.firstChild; } catch {}
        if (built && (!busy || doc.readyState === "complete")) break;
        if (waited >= 1000 && doc.readyState === "complete") break;
      }
      await this.#sleep(20);
    }
    const lines = [];   // [depth, text] | [depth, null, browsingContextId]
    if (!root) return { lines, url: doc.documentURI, title: doc.title, empty: true };
    this.#walk(root, 0, lines, { frame, verbose, parentKept: null });
    return { lines, url: doc.documentURI, title: doc.title };
  }

  #role(acc) {
    let role = "";
    try { role = acc.computedARIARole || ""; } catch {}
    if (!role) {
      let gecko = "";
      try { gecko = lazy.accessibility.getStringRole(acc.role); } catch {}
      role = GECKO_ROLE[gecko] ?? gecko;
    }
    return role;
  }

  #walk(acc, depth, lines, context) {
    let role = this.#role(acc);
    if (SKIP.has(role)) return;
    const node = acc.DOMNode;
    const isText = role === "StaticText";
    let name = "";
    try { name = acc.name || ""; } catch {}
    if (isText && !name.trim()) return;

    const state = {}, extra = {};
    try { acc.getState(state, extra); } catch { state.value = 0; extra.value = 0; }
    const S = Ci.nsIAccessibleStates;
    const has = flag => (state.value & flag) !== 0;
    const hasExtra = flag => (extra.value & flag) !== 0;
    if (has(S.STATE_INVISIBLE) && !has(S.STATE_OFFSCREEN) && role !== "document") return;

    const isFrame = role === "Iframe" || node?.localName === "iframe" || node?.localName === "frame";
    const isRoot = depth === 0;
    const interactive = has(S.STATE_FOCUSABLE) || hasExtra(S.EXT_STATE_EDITABLE);
    let keep = context.verbose || isRoot || isFrame || isText || !GENERIC.has(role) || interactive || (name && role !== "paragraph" && role !== "section" && role !== "generic" && role !== "label" && role !== "text container");
    // A control's own label text is already its name.
    if (isText && context.parentKept && context.parentKept.name.replace(/\s+/g, " ").trim() === name.replace(/\s+/g, " ").trim()) keep = false;
    if (isText && keep && !context.verbose) {
      try {
        const control = node?.parentElement?.closest?.("label")?.control;
        const labelled = control && lazy.accessibility.getAccessibleFor(control)?.name;
        if (labelled && labelled.replace(/\s+/g, " ").includes(name.replace(/\s+/g, " ").trim())) keep = false;
      } catch {}
    }

    let childDepth = depth;
    let kept = context.parentKept;
    if (keep) {
      const parts = [];
      if (node) parts.push(`uid=${this.#uidFor(node, context.frame)}`);
      parts.push(isRoot ? "RootWebArea" : role || "generic");
      if (name) parts.push(quote(name));
      if (isRoot) {
        try { parts.push(`url=${quote(node?.documentURI ?? "")}`); } catch {}
      }
      const protectedField = has(S.STATE_PROTECTED);
      if (!isText && !isRoot) {
        let value = "";
        try { value = acc.value || ""; } catch {}
        if (value && !protectedField && VALUE_ROLES.has(role) && value !== name) parts.push(`value=${quote(value.slice(0, 500))}`);
        if (role === "link" && node?.href) parts.push(`url=${quote(String(node.href).slice(0, 300))}`);
        if (role === "heading") {
          const level = node?.getAttribute?.("aria-level") || (/^h([1-6])$/.exec(node?.localName ?? "") ?? [])[1];
          if (level) parts.push(`level="${level}"`);
        }
        let description = "";
        try { description = acc.description || ""; } catch {}
        if (description && description !== name) parts.push(`description=${quote(description.slice(0, 200))}`);
        if (protectedField) parts.push("protected");
        if (has(S.STATE_FOCUSED)) parts.push("focused");
        if (has(S.STATE_UNAVAILABLE)) parts.push("disabled");
        if (has(S.STATE_CHECKED)) parts.push("checked");
        else if (has(S.STATE_MIXED)) parts.push('checked="mixed"');
        if (has(S.STATE_PRESSED)) parts.push("pressed");
        if (has(S.STATE_EXPANDED)) parts.push("expanded");
        else if (has(S.STATE_COLLAPSED)) parts.push("expandable");
        if (has(S.STATE_SELECTED)) parts.push("selected");
        if (has(S.STATE_REQUIRED)) parts.push("required");
        if (has(S.STATE_READONLY) && VALUE_ROLES.has(role)) parts.push("readonly");
        if (has(S.STATE_INVALID)) parts.push("invalid");
        if (has(S.STATE_HASPOPUP)) parts.push("haspopup");
        if (hasExtra(S.EXT_STATE_MULTI_LINE)) parts.push("multiline");
        if (has(S.STATE_OFFSCREEN) && context.verbose) parts.push("offscreen");
      }
      lines.push([depth, parts.join(" ")]);
      childDepth = depth + 1;
      kept = { name };
    }

    if (isFrame && !isRoot) {
      const id = node?.browsingContext?.id;
      if (id) lines.push([childDepth, null, id]);
      return;
    }
    let count = 0;
    try { count = acc.childCount; } catch {}
    const next = keep ? { ...context, parentKept: kept } : context;
    for (let index = 0; index < count; index++) {
      let child = null;
      try { child = acc.getChildAt(index); } catch {}
      if (child) this.#walk(child, childDepth, lines, next);
    }
  }

  // ── pointer actions ───────────────────────────────────────────────────────
  async #act({ action, uid, toUid, dblClick = false, refuseCredentials = false }) {
    const win = this.#win;
    const element = this.#element(uid);
    const events = this.#events();
    if (action === "hover") {
      const { x, y } = this.#point(element);
      events.synthesizeMouseAtPoint(x, y, { type: "mousemove" }, win);
      return { target: this.#describe(element) };
    }
    if (action === "drag") {
      const target = this.#element(toUid);
      this.#point(element);
      await events.synthesizePlainDragAndDrop({ srcElement: element, destElement: target, srcWindow: win, destWindow: win, stepX: 12, stepY: 12 });
      return { target: this.#describe(element), to: this.#describe(target) };
    }
    if (action !== "click") throw new PageError("INVALID_PARAMS", `unknown action ${action}`);

    // Native dropdowns open in browser chrome, where a page cannot be driven: choose by value instead.
    if (element.localName === "option" || element.localName === "optgroup") {
      const select = element.closest("select");
      if (select && element.localName === "option") {
        this.#chooseOption(select, element);
        return { target: this.#describe(element), selected: true };
      }
    }
    if (element.localName === "select" && !element.multiple && element.size <= 1) {
      element.focus();
      return { target: this.#describe(element), hint: "this is a native dropdown; use fill with the option's text to choose" };
    }
    const { x, y } = this.#point(element);
    let obscuredBy = null;
    try {
      const hit = win.document.elementFromPoint(x, y);
      if (hit && hit !== element && !element.contains(hit) && !hit.contains(element)) obscuredBy = this.#describe(hit);
    } catch {}
    events.synthesizeMouseAtPoint(x, y, { type: "mousemove" }, win);
    events.synthesizeMouseAtPoint(x, y, { clickCount: 1 }, win);
    if (dblClick) events.synthesizeMouseAtPoint(x, y, { clickCount: 2 }, win);
    const result = { target: this.#describe(element) };
    if (obscuredBy) result.obscuredBy = obscuredBy;
    return result;
  }

  #chooseOption(select, option) {
    const win = this.#win;
    if (select.multiple) option.selected = !option.selected;
    else select.selectedIndex = option.index;
    select.dispatchEvent(new win.Event("input", { bubbles: true }));
    select.dispatchEvent(new win.Event("change", { bubbles: true }));
  }

  // ── form filling ──────────────────────────────────────────────────────────
  async #fill({ uid, value, refuseCredentials = false }) {
    const win = this.#win;
    const element = this.#element(uid);
    const text = String(value ?? "");
    this.#guardCredential(element, refuseCredentials);
    const tag = element.localName;
    if (tag === "select") {
      const wanted = text.trim().toLowerCase();
      const options = Array.from(element.options);
      const option = options.find(item => item.value === text) ?? options.find(item => item.label.trim() === text.trim())
        ?? options.find(item => item.label.trim().toLowerCase() === wanted || item.text.trim().toLowerCase() === wanted);
      if (!option) throw new PageError("NO_SUCH_OPTION", `no option ${quote(text)}; options: ${options.slice(0, 30).map(item => quote(item.label)).join(", ")}`);
      this.#chooseOption(element, option);
      return { target: this.#describe(element), value: option.label };
    }
    if (tag === "input" && (element.type === "checkbox" || element.type === "radio")) {
      const wanted = /^(true|on|checked|1|yes)$/i.test(text.trim());
      if (element.checked !== wanted) {
        const { x, y } = this.#point(element);
        this.#events().synthesizeMouseAtPoint(x, y, { clickCount: 1 }, win);
        if (element.checked !== wanted) element.click();
      }
      return { target: this.#describe(element), checked: element.checked };
    }
    if (tag === "input" && element.type === "file") throw new PageError("INVALID_PARAMS", "this is a file input; use upload_file");
    if (tag === "input" || tag === "textarea") {
      if (element.disabled || element.readOnly) throw new PageError("NOT_EDITABLE", "the field is disabled or read-only");
      try { this.#point(element); } catch {}
      element.focus();
      try { element.select(); } catch {}
      element.setUserInput(text);
      return { target: this.#describe(element), value: this.#isCredential(element) ? undefined : element.value };
    }
    if (element.isContentEditable) {
      element.focus();
      const selection = win.getSelection();
      selection.selectAllChildren(element);
      win.document.execCommand("insertText", false, text);
      return { target: this.#describe(element) };
    }
    // Custom widgets (ARIA comboboxes and the like): focus by clicking, replace by typing.
    const { x, y } = this.#point(element);
    const events = this.#events();
    events.synthesizeMouseAtPoint(x, y, { clickCount: 1 }, win);
    await this.#tick();
    const active = win.document.activeElement;
    this.#guardCredential(active, refuseCredentials);
    if (active && (active.localName === "input" || active.localName === "textarea")) {
      try { active.select(); } catch {}
      active.setUserInput(text);
      return { target: this.#describe(active), value: active.value };
    }
    events.sendString(text, win);
    return { target: this.#describe(element), typed: true };
  }

  // ── keyboard ──────────────────────────────────────────────────────────────
  async #keys({ text, key, submitKey, refuseCredentials = false }) {
    const win = this.#win;
    const events = this.#events();
    const active = win.document.activeElement;
    if (text !== undefined || key !== undefined) this.#guardCredential(active, refuseCredentials);
    if (text !== undefined) events.sendString(String(text), win);
    for (const combo of [key, submitKey]) {
      if (combo === undefined || combo === null || combo === "") continue;
      const { name, modifiers } = parseKey(String(combo), win);
      events.synthesizeKey(name, modifiers, win);
    }
    return { focused: active ? this.#describe(active) : null };
  }

  // ── script ────────────────────────────────────────────────────────────────
  async #evaluate({ source, args = [] }) {
    const win = this.#win;
    const { eval: run, sandbox } = this.#sandbox();
    sandbox.__axiosozoArgs = Cu.cloneInto([], sandbox);
    const list = Cu.waiveXrays(sandbox.__axiosozoArgs);
    for (const uid of args) list.push(Cu.waiveXrays(this.#element(uid)));
    try { win.document.notifyUserGestureActivation(); } catch {}
    const wrapped = `(async () => { const fn = (${source}\n); const value = await (typeof fn === "function" ? fn(...__axiosozoArgs) : fn);
      if (value === undefined) return "undefined";
      const seen = new WeakSet();
      const text = JSON.stringify(value, (key, item) => {
        if (typeof item === "bigint") return item.toString() + "n";
        if (typeof item === "function") return "[function]";
        if (item instanceof Node) return item.nodeType === 1 ? "<" + item.localName + (item.id ? "#" + item.id : "") + ">" : item.nodeName;
        if (item instanceof Error) return { name: item.name, message: item.message, stack: item.stack };
        if (item && typeof item === "object") { if (seen.has(item)) return "[circular]"; seen.add(item); }
        return item;
      });
      return text === undefined ? "undefined" : text; })()`;
    let text;
    try { text = await run(wrapped); }
    catch (error) {
      let message = "";
      try { message = `${error?.name || "Error"}: ${error?.message ?? error}`; } catch { message = "script failed"; }
      throw new PageError("SCRIPT_ERROR", message);
    }
    return { json: String(text) };
  }

  // ── waiting ───────────────────────────────────────────────────────────────
  async #waitFor({ texts, timeout = 0 }) {
    const win = this.#win;
    const wanted = (Array.isArray(texts) ? texts : [texts]).map(String).filter(Boolean);
    const find = () => {
      let body = "";
      try { body = win.document.body?.innerText ?? ""; } catch {}
      if (!body) { try { body = win.document.documentElement?.textContent ?? ""; } catch {} }
      return wanted.find(text => body.includes(text)) ?? null;
    };
    const deadline = Date.now() + Math.max(0, timeout);
    for (;;) {
      const found = find();
      if (found !== null) return { found };
      if (Date.now() >= deadline) return { found: null };
      await this.#sleep(100);
    }
  }

  // ── geometry and style ────────────────────────────────────────────────────
  #rect({ uid }) {
    const win = this.#win;
    const element = this.#element(uid);
    try { element.scrollIntoView({ block: "center", inline: "center", behavior: "instant" }); } catch {}
    const rect = element.getBoundingClientRect();
    return { x: rect.x + win.scrollX, y: rect.y + win.scrollY, width: rect.width, height: rect.height, top: this.browsingContext.parent === null };
  }

  #styles({ uid }) {
    const win = this.#win;
    const element = this.#element(uid);
    const computed = win.getComputedStyle(element);
    const out = {};
    for (const property of computed) out[property] = computed.getPropertyValue(property);
    return { target: this.#describe(element), styles: out };
  }

  #setFiles({ uid, files }) {
    const win = this.#win;
    const element = this.#element(uid);
    if (element.localName !== "input" || element.type !== "file") throw new PageError("INVALID_PARAMS", "uid is not a file input");
    if (files.length > 1 && !element.multiple) throw new PageError("INVALID_PARAMS", "this input takes one file");
    element.mozSetFileArray(files);
    element.dispatchEvent(new win.Event("input", { bubbles: true }));
    element.dispatchEvent(new win.Event("change", { bubbles: true }));
    return { target: this.#describe(element), count: files.length };
  }
}

const KEY_ALIASES = { enter: "Enter", return: "Enter", tab: "Tab", escape: "Escape", esc: "Escape", backspace: "Backspace", delete: "Delete",
  del: "Delete", space: " ", spacebar: " ", up: "ArrowUp", down: "ArrowDown", left: "ArrowLeft", right: "ArrowRight",
  arrowup: "ArrowUp", arrowdown: "ArrowDown", arrowleft: "ArrowLeft", arrowright: "ArrowRight", pageup: "PageUp", pagedown: "PageDown",
  home: "Home", end: "End", insert: "Insert", capslock: "CapsLock", contextmenu: "ContextMenu" };
const MODIFIERS = { control: "ctrlKey", ctrl: "ctrlKey", shift: "shiftKey", alt: "altKey", option: "altKey", meta: "metaKey",
  cmd: "metaKey", command: "metaKey", super: "metaKey", controlormeta: "accelKey", cmdorctrl: "accelKey", mod: "accelKey" };

export function parseKey(combo) {
  // "Control+Shift+R", "Enter", "a", "Control++" (the plus key itself)
  const parts = combo === "+" ? ["+"] : combo.endsWith("++") ? [...combo.slice(0, -2).split("+"), "+"] : combo.split("+");
  const key = parts.pop();
  const modifiers = {};
  for (const part of parts) {
    const flag = MODIFIERS[part.trim().toLowerCase()];
    if (!flag) throw new PageError("INVALID_PARAMS", `unknown modifier ${part}`);
    modifiers[flag] = true;
  }
  let name;
  if ([...key].length === 1) name = key;
  else {
    const alias = KEY_ALIASES[key.toLowerCase()];
    if (alias === " ") name = " ";
    else if (alias) name = "KEY_" + alias;
    else if (/^F([1-9]|1[0-9]|2[0-4])$/i.test(key)) name = "KEY_" + key.toUpperCase();
    else if (/^[A-Z][A-Za-z0-9]+$/.test(key)) name = "KEY_" + key;
    else throw new PageError("INVALID_PARAMS", `unknown key ${key}`);
  }
  return { name, modifiers };
}
