// The MCP tools of the agent browser.
//
// Names and arguments of the page tools match chrome-devtools-mcp 1.12 (the
// pinned list is in tests/pinned-tools.json), so an agent or skill written
// for that server works here unchanged. The identity, cookie and sign-in
// tools are AxioSozo's own. Chromium-only tools (performance traces,
// Lighthouse, heap snapshots, screencasts) are not offered.
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { dirname, isAbsolute, resolve } from "node:path";

const S = { string: { type: "string" }, number: { type: "number" }, integer: { type: "integer" }, boolean: { type: "boolean" } };
const d = (schema, description) => ({ ...schema, description });
const PAGE = d(S.number, "The page to act on, from list_pages or new_page.");
const UID = d(S.string, "The uid of an element, from the page snapshot.");
const SNAP = d(S.boolean, "Also return a fresh snapshot of the page. Default false.");
const IDENTITY = d(S.string, "Name of an identity (a separate cookie jar and set of sign-ins). See list_identities.");

const text = (...lines) => lines.flat().filter(line => line !== null && line !== undefined && line !== false).join("\n");
const quote = value => JSON.stringify(String(value));

function parseViewport(spec) {
  if (!spec) return null;
  const [size, ...flags] = String(spec).split(",").map(part => part.trim());
  const match = /^(\d+)x(\d+)(?:x([\d.]+))?$/.exec(size);
  if (!match) throw Object.assign(new Error("viewport must look like 1280x720 or 390x844x3,mobile,touch"), { code: "INVALID_PARAMS" });
  let width = Number(match[1]), height = Number(match[2]);
  if (flags.includes("landscape") && height > width) [width, height] = [height, width];
  return { width, height, deviceScaleFactor: match[3] ? Number(match[3]) : undefined, isMobile: flags.includes("mobile"), hasTouch: flags.includes("touch") };
}

function dialogLine(dialog) {
  return dialog ? `${/^[aeiou]/.test(dialog.type) ? "An" : "A"} ${dialog.type} dialog is open: ${quote(dialog.message)}. Answer it with handle_dialog before doing anything else on this page.` : null;
}

function navigationLine(state, url) {
  if (!state) return null;
  if (state === "complete") return `The page navigated${url ? ` to ${url}` : ""}.`;
  if (state === "still_loading") return `A navigation started${url ? ` (${url})` : ""} and is still loading.`;
  if (state === "cancelled") return "The navigation was cancelled.";
  return null;
}

export function createTools({ call, cwd = process.cwd(), options = {} }) {
  const tools = [];
  const add = (name, description, properties, required, run, annotations) =>
    tools.push({ name, description, inputSchema: { type: "object", properties, required, additionalProperties: false }, run, annotations });
  const filePath = path => isAbsolute(path) ? path : resolve(cwd, path);
  const save = async (path, data) => { const target = filePath(path); await mkdir(dirname(target), { recursive: true }); await writeFile(target, data); return target; };
  const snapshotText = async (pageId, verbose = false) => {
    const result = await call("page.snapshot", { pageId, verbose });
    return text(`## Page ${pageId}: ${result.title || "(no title)"}`, result.url, "", result.snapshot || "(the page has no readable content yet)");
  };
  const withSnapshot = async (args, lines) => {
    if (!args.includeSnapshot) return text(lines);
    let snapshot;
    try { snapshot = await snapshotText(args.pageId); } catch (error) { snapshot = `(no snapshot: ${error.message})`; }
    return text(lines, "", snapshot);
  };
  const acted = (verb, result) => [
    `${verb}${result?.target ? " " + result.target : ""}.`,
    result?.hint ? `Note: ${result.hint}` : null,
    result?.obscuredBy ? `Note: the element is covered by ${result.obscuredBy}; the click went to what is on top.` : null,
    navigationLine(result?.navigation, result?.url),
    dialogLine(result?.dialog),
  ];
  const pageLine = page => `${page.pageId}: ${page.title || "(no title)"} — ${page.url}${page.loading ? " [loading]" : ""}${page.selected ? " [selected]" : ""}${page.reopened ? " [reloaded after a browser restart]" : ""}`
    + ` (identity: ${page.identity.name})${page.dialog ? ` [${page.dialog.type} dialog open]` : ""}`;

  // ── pages ─────────────────────────────────────────────────────────────────
  add("list_pages", "List the pages (tabs) this session owns. Other agents' tabs and the person's tabs are not listed and cannot be reached.", {}, [],
    async () => {
      const { pages, taken } = await call("pages.list");
      return text("## Pages", pages.length ? pages.map(pageLine) : "(none; open one with new_page)",
        taken.length ? `A person has taken over page ${taken.join(", ")}; it returns when they give it back.` : null);
    }, { readOnlyHint: true });

  add("new_page", "Open a new page (tab) owned by this session and load a URL.",
    { url: d(S.string, "URL to load."), background: d(S.boolean, "Open without selecting the tab. Default false."),
      isolatedContext: d(S.string, "Name of a throwaway cookie jar that only this session can use and that is deleted when the session ends. Pages with the same name share cookies."),
      identity: IDENTITY, timeout: d(S.integer, "Maximum wait for the load in milliseconds. Default 15000.") }, ["url"],
    async args => {
      const defaults = !args.identity && !args.isolatedContext && options.isolated ? { isolatedContext: "session" } : {};
      const page = await call("pages.new", { ...defaults, ...args });
      return text(`Opened page ${page.pageId} (identity: ${page.identity.name}).`, `${page.title || "(no title)"} — ${page.url}`,
        page.state === "still_loading" ? "The page is still loading; use wait_for or take_snapshot." : null, dialogLine(page.dialog));
    });

  add("close_page", "Close a page this session owns.", { pageId: PAGE }, ["pageId"],
    async args => { await call("pages.close", args); return `Closed page ${args.pageId}.`; });

  add("select_page", "Select a page, bringing its tab to the front of the agent browser's window.",
    { pageId: PAGE, bringToFront: d(S.boolean, "Default true.") }, ["pageId"],
    async args => pageLine(await call("pages.select", args)));

  add("navigate_page", "Navigate a page: to a URL, back, forward, or reload.",
    { pageId: PAGE, type: d({ type: "string", enum: ["url", "back", "forward", "reload"] }, "Default url when url is given, else reload."), url: d(S.string, "Target URL (type url)."),
      ignoreCache: d(S.boolean, "Bypass the cache."), handleBeforeUnload: d({ type: "string", enum: ["accept", "dismiss"] }, "What to answer if the page asks before leaving. Default accept."),
      initScript: d(S.string, "JavaScript run in every new document of this page before its own scripts. Empty string clears it."),
      timeout: d(S.integer, "Maximum wait in milliseconds. Default 15000.") }, ["pageId"],
    async args => {
      const page = await call("pages.navigate", { ...args, handleBeforeUnload: args.handleBeforeUnload === "dismiss" ? "decline" : "accept" });
      return text(`Page ${page.pageId} is at ${page.url}`, page.title ? `Title: ${page.title}` : null,
        page.state === "still_loading" ? "The page is still loading; use wait_for or take_snapshot." : null,
        page.state === "cancelled" ? "The page asked to stay and the navigation was cancelled." : null, dialogLine(page.dialog));
    });

  add("resize_page", "Resize a page's viewport.", { pageId: PAGE, width: S.integer, height: S.integer }, ["pageId", "width", "height"],
    async args => { const size = await call("page.resize", args); return `Page ${args.pageId} is ${size.width}×${size.height}.`; });

  // ── reading ───────────────────────────────────────────────────────────────
  add("take_snapshot", "Read a page as text: its accessibility tree, one element per line, each with a uid for the action tools. Prefer this over screenshots.",
    { pageId: PAGE, verbose: d(S.boolean, "Include layout containers and off-screen flags. Default false."), filePath: d(S.string, "Save to this file instead of returning the text.") }, ["pageId"],
    async args => {
      const snapshot = await snapshotText(args.pageId, args.verbose);
      if (args.filePath) return `Saved the snapshot to ${await save(args.filePath, snapshot + "\n")}.`;
      return snapshot;
    }, { readOnlyHint: true });

  add("take_screenshot", "Take a picture of a page, a full page or one element.",
    { pageId: PAGE, format: { type: "string", enum: ["png", "jpeg", "webp"] }, quality: d(S.number, "1–100, for jpeg and webp."), uid: d(S.string, "Capture only this element."),
      fullPage: d(S.boolean, "Capture the whole scrollable page."), filePath: d(S.string, "Save to this file instead of returning the image.") }, ["pageId"],
    async args => {
      const shot = await call("page.screenshot", { pageId: args.pageId, uid: args.uid, fullPage: args.fullPage, quality: args.quality,
        format: args.format ?? options.screenshotFormat ?? "png", maxWidth: options.screenshotMaxWidth });
      if (args.filePath) return `Saved a ${shot.width}×${shot.height} screenshot to ${await save(args.filePath, Buffer.from(shot.data, "base64"))}.`;
      return [{ type: "text", text: `Screenshot of page ${args.pageId} (${shot.width}×${shot.height}).` }, { type: "image", data: shot.data, mimeType: shot.mime }];
    }, { readOnlyHint: true });

  add("wait_for", "Wait until any of the given texts appears on the page.",
    { pageId: PAGE, text: d({ type: "array", items: S.string, minItems: 1 }, "Texts to wait for; the first one found ends the wait."),
      timeout: d(S.integer, "Maximum wait in milliseconds. Default 10000."), visible: d(S.boolean, "Accepted for compatibility; text is matched in the rendered page.") }, ["pageId", "text"],
    async args => {
      const result = await call("page.waitFor", { pageId: args.pageId, text: args.text, timeout: args.timeout });
      if (!result.found) {
        return { isError: true, text: text(result.dialog ? dialogLine(result.dialog) : `None of ${args.text.map(quote).join(", ")} appeared within ${result.timeout} ms.`) };
      }
      return text(`Found ${quote(result.found)}.`, "", await snapshotText(args.pageId));
    }, { readOnlyHint: true });

  // ── acting ────────────────────────────────────────────────────────────────
  add("click", "Click an element.", { pageId: PAGE, uid: UID, dblClick: d(S.boolean, "Double click. Default false."), includeSnapshot: SNAP }, ["pageId", "uid"],
    async args => withSnapshot(args, acted(args.dblClick ? "Double-clicked" : "Clicked", await call("page.click", args))));

  add("hover", "Move the pointer over an element.", { pageId: PAGE, uid: UID, includeSnapshot: SNAP }, ["pageId", "uid"],
    async args => withSnapshot(args, acted("Hovered over", await call("page.hover", args))));

  add("drag", "Drag one element onto another.", { pageId: PAGE, from_uid: UID, to_uid: UID, includeSnapshot: SNAP }, ["pageId", "from_uid", "to_uid"],
    async args => { const result = await call("page.drag", args); return withSnapshot(args, [`Dragged ${result.target} onto ${result.to}.`, dialogLine(result.dialog)]); });

  const filledLine = item => item?.dialog ? dialogLine(item.dialog)
    : `Filled ${item.target}${item.value !== undefined ? ` with ${quote(item.value)}` : ""}${item.checked !== undefined ? ` (checked: ${item.checked})` : ""}.`;
  add("fill", "Set the value of a text field, text area, dropdown (by option text or value), checkbox or radio button (\"true\"/\"false\").",
    { pageId: PAGE, uid: UID, value: S.string, includeSnapshot: SNAP }, ["pageId", "uid", "value"],
    async args => { const result = await call("page.fill", args); return withSnapshot(args, [...result.filled.map(filledLine), navigationLine(result.navigation)]); });

  add("fill_form", "Fill several form elements in one call.",
    { pageId: PAGE, elements: { type: "array", items: { type: "object", properties: { uid: UID, value: S.string }, required: ["uid", "value"] } }, includeSnapshot: SNAP }, ["pageId", "elements"],
    async args => { const result = await call("page.fill", args); return withSnapshot(args, [...result.filled.map(filledLine), navigationLine(result.navigation)]); });

  add("type_text", "Type text into the focused element, as key presses. Click or fill the element first to focus it.",
    { pageId: PAGE, text: S.string, submitKey: d(S.string, "Key to press after typing, e.g. Enter or Tab.") }, ["pageId", "text"],
    async args => { const result = await call("page.type", args); return text(`Typed ${args.text.length} characters${result.focused ? ` into ${result.focused}` : ""}.`, navigationLine(result.navigation, result.url), dialogLine(result.dialog)); });

  add("press_key", "Press a key or combination, e.g. Enter, Escape, ArrowDown, Control+A, Control+Shift+R. Modifiers: Control, Shift, Alt, Meta.",
    { pageId: PAGE, key: S.string, includeSnapshot: SNAP }, ["pageId", "key"],
    async args => { const result = await call("page.pressKey", args); return withSnapshot(args, [`Pressed ${args.key}.`, navigationLine(result.navigation, result.url), dialogLine(result.dialog)]); });

  add("upload_file", "Choose files in a file input. Files must be inside this session's working folder or the agent browser's uploads folder.",
    { pageId: PAGE, uid: UID, filePaths: { type: "array", items: S.string, minItems: 1 }, includeSnapshot: SNAP }, ["pageId", "uid", "filePaths"],
    async args => {
      const result = await call("page.upload", { pageId: args.pageId, uid: args.uid, filePaths: args.filePaths.map(filePath) });
      return withSnapshot(args, [`Chose ${result.count} file(s) in ${result.target}.`]);
    });

  add("handle_dialog", "Answer an open alert, confirm, prompt or leave-page dialog.",
    { pageId: PAGE, action: { type: "string", enum: ["accept", "dismiss"] }, promptText: d(S.string, "Text for a prompt dialog.") }, ["pageId", "action"],
    async args => { const { handled } = await call("page.dialog", args); return `${handled.action === "accept" ? "Accepted" : "Dismissed"} the ${handled.type} dialog ${quote(handled.message)}.`; });

  add("evaluate_script", "Run JavaScript in a page and return its JSON-serialisable result. A function such as `() => document.title` or `async (el) => el.innerText`; args are element uids.",
    { pageId: PAGE, function: d(S.string, "JavaScript source. Give this or sourcePath."), sourcePath: d(S.string, "File with the JavaScript source."),
      format: d({ type: "string", enum: ["function", "script"] }, "function (default, supports args) or script (classic script; the value of its last expression is returned)."),
      args: d({ type: "array", items: S.string }, "Element uids passed to the function."), filePath: d(S.string, "Save the result to this file instead of returning it."),
      dialogAction: d(S.string, "What to answer if the script opens a dialog: accept (default), dismiss, or the text for a prompt."),
      waitForStableDom: d(S.boolean, "Wait for a navigation the script may start. Pass false for scripts that only read. Default true.") }, ["pageId"],
    async args => {
      let source = args.function;
      if (!source && args.sourcePath) source = await readFile(filePath(args.sourcePath), "utf8");
      if (!source) throw Object.assign(new Error("give function or sourcePath"), { code: "INVALID_PARAMS" });
      if (args.format === "script") source = `() => (0, eval)(${JSON.stringify(source)})`;
      const result = await call("page.evaluate", { pageId: args.pageId, function: source, args: args.format === "script" ? [] : args.args,
        dialogAction: args.dialogAction, settle: args.waitForStableDom !== false });
      const notes = [(result.dialogs ?? []).map(item => `Answered a ${item.type} dialog ${quote(item.message)} (${item.action}).`), navigationLine(result.navigation), dialogLine(result.dialog)];
      if (result.json === undefined) return text("The script did not finish.", notes);
      if (args.filePath) return text(`Saved the result to ${await save(args.filePath, result.json + "\n")}.`, notes);
      return text("Script ran on page and returned:", "```json", result.json, "```", notes);
    });

  add("get_css_styles", "Computed CSS of an element.", { pageId: PAGE, uid: UID, pageSize: S.integer, pageIdx: S.integer }, ["pageId", "uid"],
    async args => {
      const result = await call("page.styles", args);
      const entries = Object.entries(result.styles);
      const size = Math.max(1, Math.min(1000, args.pageSize ?? 200)), index = Math.max(0, args.pageIdx ?? 0);
      const shown = entries.slice(index * size, index * size + size);
      return text(`Computed styles of ${result.target} (${index * size + 1}–${index * size + shown.length} of ${entries.length}):`, shown.map(([name, value]) => `${name}: ${value}`));
    }, { readOnlyHint: true });

  add("emulate", "Emulate conditions on a page: user agent, colour scheme, viewport, offline, geolocation, extra request headers.",
    { pageId: PAGE, networkConditions: d({ type: "string", enum: ["Offline", "Slow 3G", "Fast 3G", "Slow 4G", "Fast 4G", "No emulation"] }, "Only Offline is supported in this browser."),
      cpuThrottlingRate: d(S.number, "Not supported in this browser."), geolocation: d(S.string, "'<latitude>x<longitude>', e.g. 52.37x4.90; the site may then read the position without a prompt. Empty string clears it."),
      userAgent: d(S.string, "User agent string; empty clears it."), colorScheme: { type: "string", enum: ["dark", "light", "auto"] }, forcedColors: { type: "string", enum: ["active", "none", "auto"] },
      prefersContrast: d(S.string, "Not supported in this browser."), prefersReducedMotion: d(S.string, "Not supported in this browser."),
      viewport: d(S.string, "'<width>x<height>[x<devicePixelRatio>]', e.g. 390x844x3. Empty string clears it."),
      extraHttpHeaders: d(S.string, "JSON object of headers added to every request of this page; empty string clears them.") }, ["pageId"],
    async args => {
      const params = { pageId: args.pageId };
      for (const key of ["networkConditions", "cpuThrottlingRate", "geolocation", "userAgent", "colorScheme", "forcedColors", "prefersContrast", "prefersReducedMotion"]) {
        if (args[key] !== undefined) params[key] = args[key];
      }
      for (const key of ["prefersContrast", "prefersReducedMotion"]) if (params[key] === "auto" || params[key] === "no-preference") delete params[key];
      if (args.viewport !== undefined) params.viewport = parseViewport(args.viewport);
      if (args.extraHttpHeaders !== undefined) {
        try { params.extraHttpHeaders = args.extraHttpHeaders ? JSON.parse(args.extraHttpHeaders) : null; }
        catch { throw Object.assign(new Error("extraHttpHeaders must be a JSON object"), { code: "INVALID_PARAMS" }); }
      }
      const result = await call("page.emulate", params);
      return text(result.applied.length ? `Applied: ${result.applied.join(", ")}.` : "Nothing to apply.",
        result.unsupported.length ? `Not supported in this browser: ${result.unsupported.join(", ")}.` : null);
    });

  // ── console and network ───────────────────────────────────────────────────
  add("list_console_messages", "List console messages and uncaught errors of a page since its last navigation.",
    { pageId: PAGE, pageSize: S.integer, pageIdx: S.integer, types: d({ type: "array", items: S.string }, "Only these types: log, debug, info, warn, error, …"),
      includePreservedMessages: d(S.boolean, "Include messages from before the last navigation."), includeStackTraces: S.boolean,
      serviceWorkerId: d(S.string, "Not supported in this browser.") }, ["pageId"],
    async args => {
      const result = await call("page.console.list", args);
      return text(`## Console messages (${result.items.length} of ${result.total})`,
        result.items.length ? result.items.map(item => text(`msgid=${item.msgid} [${item.type}] ${item.text}${item.url ? ` (${item.url}:${item.line})` : ""}`, item.stack ? item.stack.replace(/^/gm, "    ") : null))
          : "(none)");
    }, { readOnlyHint: true });

  add("get_console_message", "One console message in full, with its stack.", { pageId: PAGE, msgid: S.number }, ["pageId", "msgid"],
    async args => {
      const item = await call("page.console.get", args);
      return text(`msgid=${item.msgid} [${item.type}] ${item.time}`, item.url ? `${item.url}:${item.line}` : null, "", item.text, item.stack ? "\nStack:\n" + item.stack : null);
    }, { readOnlyHint: true });

  add("list_network_requests", "List the network requests of a page since its last navigation.",
    { pageId: PAGE, pageSize: S.integer, pageIdx: S.integer, resourceTypes: d({ type: "array", items: S.string }, "Only these types: document, script, stylesheet, image, font, xhr, fetch, media, websocket, other."),
      includePreservedRequests: d(S.boolean, "Include requests from before the last navigation.") }, ["pageId"],
    async args => {
      const result = await call("page.network.list", args);
      return text(`## Network requests (${result.items.length} of ${result.total})`,
        result.items.length ? result.items.map(item => `reqid=${item.reqid} ${item.method} ${item.url} [${item.failed ? "failed: " + item.failed : item.status ?? "pending"}]`
          + `${item.ms !== null ? ` ${item.ms}ms` : ""} ${item.type}${item.fromCache ? " (cache)" : ""}`) : "(none)");
    }, { readOnlyHint: true });

  add("get_network_request", "One network request in full: headers and, for text responses, the body.",
    { pageId: PAGE, reqid: d(S.number, "From list_network_requests; the latest request when omitted."), requestFilePath: d(S.string, "Accepted for compatibility; request bodies are not recorded."),
      responseFilePath: d(S.string, "Save the response body to this file instead of returning it.") }, ["pageId"],
    async args => {
      const item = await call("page.network.get", args);
      const headers = list => list.map(([name, value]) => `  ${name}: ${value}`);
      let body = null;
      if (item.responseBody !== null && item.responseBody !== undefined) {
        if (args.responseFilePath) body = `Response body saved to ${await save(args.responseFilePath, item.responseBody)}.`;
        else body = text("### Response body" + (item.responseBodyTruncated ? " (truncated)" : ""), item.responseBody.length > 20000 ? item.responseBody.slice(0, 20000) + "\n… (cut; use responseFilePath for all of it)" : item.responseBody);
      }
      return text(`## reqid=${item.reqid} ${item.method} ${item.url}`, `Status: ${item.failed ? "failed: " + item.failed : `${item.status ?? "pending"} ${item.statusText ?? ""}`}`,
        `Type: ${item.type}${item.mime ? ` (${item.mime})` : ""}${item.ms !== null ? `, ${item.ms} ms` : ""}${item.size ? `, ${item.size} bytes` : ""}${item.fromCache ? ", from cache" : ""}`,
        "### Request headers", headers(item.requestHeaders), "### Response headers", headers(item.responseHeaders), body);
    }, { readOnlyHint: true });

  // ── identities, cookies, sign-in ──────────────────────────────────────────
  const where = args => ({ pageId: args.pageId, identity: args.identity });
  const identityLine = item => `${item.name} — ${item.kind === "scratch" ? "throwaway, this session only" : item.createdBy === "agent" ? "made by an agent" : "the person's"}`
    + `; cookies: ${item.cookieAccess ? "readable and writable" : "names only"}; ${item.pages} page(s) open`;

  add("list_identities", "List the identities this session may use. An identity is a separate cookie jar: its own sign-ins, storage and cache. Pass one to new_page.", {}, [],
    async () => { const { identities } = await call("identities.list"); return text("## Identities", identities.map(identityLine)); }, { readOnlyHint: true });

  add("create_identity", "Create a named identity that persists across sessions, e.g. one per account or per customer.", { name: d(S.string, "Short name, e.g. \"shop-admin\".") }, ["name"],
    async args => `Created identity ${quote((await call("identities.create", args)).name)}. Open pages in it with new_page({identity}).`);

  add("clear_identity", "Sign an identity out: delete its cookies and site data, for all sites or one.",
    { identity: IDENTITY, site: d(S.string, "Only this site, e.g. example.com.") }, ["identity"],
    async args => { const result = await call("identities.clear", args); return `Cleared ${result.site ? result.site + " in " : ""}identity ${quote(result.cleared)}.`; });

  add("list_cookies", "List cookies of a page's identity (default: for that page's site) or of a named identity. Values are shown only for identities whose cookies agents may read.",
    { pageId: d(S.number, "Use this page's identity and site."), identity: IDENTITY, domain: d(S.string, "Only cookies of this domain.") }, [],
    async args => {
      const result = await call("cookies.list", { ...where(args), domain: args.domain });
      return text(`## Cookies in identity ${quote(result.identity)} (${result.cookies.length})${result.values ? "" : " — values hidden"}`,
        result.cookies.map(cookie => `${cookie.domain}${cookie.path} ${cookie.name}${result.values ? "=" + cookie.value : ""}`
          + `${cookie.secure ? " Secure" : ""}${cookie.httpOnly ? " HttpOnly" : ""}${cookie.sameSite ? " SameSite=" + cookie.sameSite : ""}${cookie.session ? " (session)" : cookie.expires ? ` (until ${cookie.expires})` : ""}`));
    }, { readOnlyHint: true });

  add("set_cookie", "Set a cookie in a page's identity or a named identity.",
    { pageId: d(S.number, "Use this page's identity; the page URL is the default scope."), identity: IDENTITY, name: S.string, value: S.string, domain: S.string, url: d(S.string, "Alternative to domain."),
      path: S.string, secure: S.boolean, httpOnly: S.boolean, sameSite: { type: "string", enum: ["Strict", "Lax", "None"] }, expires: d(S.number, "Unix time in seconds; a session cookie when omitted.") }, ["name", "value"],
    async args => {
      const { pageId, identity, ...cookie } = args;
      const result = await call("cookies.set", { pageId, identity, cookies: [cookie] });
      return `Set cookie ${args.name} in identity ${quote(result.identity)}.`;
    });

  add("delete_cookies", "Delete cookies of a page's identity or a named identity, by name and/or domain.",
    { pageId: S.number, identity: IDENTITY, name: S.string, domain: S.string }, [],
    async args => { const result = await call("cookies.delete", { ...where(args), name: args.name, domain: args.domain }); return `Deleted ${result.deleted} cookie(s) in identity ${quote(result.identity)}.`; });

  add("request_human_login", "Ask the person to sign in on a site, in the identity of a page or a named identity. Use this when a site shows a sign-in page for the person's account: never type their passwords or codes yourself. Returns at once; call wait_for_login next.",
    { pageId: d(S.number, "The page that needs the sign-in."), site: d(S.string, "Site or sign-in URL when no page is given."), identity: IDENTITY, reason: d(S.string, "One line the person sees: what you need the sign-in for.") }, [],
    async args => {
      const result = await call("login.request", { pageId: args.pageId, site: args.site, url: /^https?:/.test(args.site ?? "") ? args.site : undefined, identity: args.identity, reason: args.reason });
      if (result.state === "unavailable") return { isError: true, text: `Nobody can sign in right now: ${result.message}` };
      return text(`Asked the person to sign in to ${result.site} as ${quote(result.identity.name)} (request ${result.request_id}).`,
        `Call wait_for_login({request_id: "${result.request_id}"}), then reload the page.`);
    });

  add("wait_for_login", "Wait for the person to finish (or decline) a sign-in requested with request_human_login.",
    { request_id: S.string, timeout: d(S.integer, "Maximum wait in milliseconds. Default 300000.") }, ["request_id"],
    async args => {
      const result = await call("login.wait", args);
      if (result.state === "signed_in") return `The person finished signing in to ${result.site}. Reload your page to continue.`;
      if (result.state === "waiting") return `Still waiting for the person to sign in to ${result.site}. Call wait_for_login again, or do other work first.`;
      return { isError: true, text: `The sign-in to ${result.site} ended: ${result.state}.` };
    }, { readOnlyHint: true });

  const byName = new Map(tools.map(tool => [tool.name, tool]));
  return {
    list: tools.map(({ name, description, inputSchema, annotations }) => ({ name, description, inputSchema, ...(annotations ? { annotations } : {}) })),
    async run(name, args) {
      const tool = byName.get(name);
      if (!tool) return { isError: true, content: [{ type: "text", text: `Unknown tool ${name}.` }] };
      try {
        for (const key of tool.inputSchema.required ?? []) {
          if (args?.[key] === undefined || args?.[key] === null) throw Object.assign(new Error(`${key} is required`), { code: "INVALID_PARAMS" });
        }
        const result = await tool.run(args ?? {});
        if (typeof result === "string") return { content: [{ type: "text", text: result }] };
        if (Array.isArray(result)) return { content: result };
        return { isError: !!result.isError, content: [{ type: "text", text: result.text }] };
      } catch (error) {
        const hint = error.code === "STALE_UID" ? " Take a new snapshot and use the uid from it." : "";
        return { isError: true, content: [{ type: "text", text: `${error.code ?? "ERROR"}: ${error.message}${hint}` }] };
      }
    },
  };
}
