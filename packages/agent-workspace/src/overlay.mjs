// Loads the agent workspace into a Gecko 160 browser that was built without it
// (stock Zen, or an older AxioSozo build). The workspace modules use only Gecko
// and tabbrowser APIs, so the same files run there unchanged.
//
// It uses the browser's own enterprise hook (autoconfig): a preference file
// names a script next to the binary, and that script maps the module folder to
// resource://axiosozo-workspace/ and attaches every browser window. Nothing in
// the browser's own files is changed; `remove` deletes what `install` added.
//
// For testing on systems that have no AxioSozo build yet (Windows), and for CI.
// An AxioSozo build carries the workspace itself and needs none of this.
import { cpSync, existsSync, mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { resolveBinary } from "./launcher.mjs";

const PREF_FILE = "axiosozo-workspace-autoconfig.js";
const CFG_FILE = "axiosozo-workspace.cfg";
const MODULES_DIR = "axiosozo-workspace";

const PREFS = `// AxioSozo agent workspace overlay (axiosozo-agent overlay remove deletes it)
pref("general.config.filename", "${CFG_FILE}");
pref("general.config.obscure_value", 0);
pref("general.config.sandbox_enabled", false);
`;

// The first line of an autoconfig file is skipped by the browser.
const CFG = `// AxioSozo agent workspace overlay
try {
  const { interfaces: Ci, utils: Cu } = Components;
  const dir = Services.dirsvc.get("GreD", Ci.nsIFile);
  dir.append("${MODULES_DIR}");
  Services.io.getProtocolHandler("resource").QueryInterface(Ci.nsIResProtocolHandler)
    .setSubstitution("axiosozo-workspace", Services.io.newFileURI(dir));
  // A build that carries the workspace attaches its own copy; the overlay then stays out of the way.
  let builtIn = null;
  Services.obs.addObserver({
    observe(window) {
      try {
        if (builtIn === null) {
          try { ChromeUtils.importESModule("chrome://browser/content/axiosozo/workspace/Workspace.sys.mjs"); builtIn = true; } catch { builtIn = false; }
        }
        if (builtIn) return;
        if (!window.toolbar?.visible || window.PrivateBrowsingUtils?.isWindowPrivate(window)) return;
        ChromeUtils.importESModule("resource://axiosozo-workspace/Workspace.sys.mjs").Workspace.attachWindow(window);
      } catch (error) { Cu.reportError(error); }
    },
  }, "browser-delayed-startup-finished");
} catch (error) { Components.utils.reportError(error); }
`;

/** The folder that holds the browser's own files: Contents/Resources in a macOS bundle, the install folder elsewhere. */
export function resourceDir(app) {
  const binary = resolveBinary(app);
  if (!binary) throw new Error(`no browser found at ${app}`);
  const folder = dirname(binary);
  return /\.app\/Contents\/MacOS$/.test(folder) ? join(dirname(folder), "Resources") : folder;
}

export function defaultModules() {
  // In the repository the modules live in apps/browser/chrome/workspace; a packed copy sits next to this package.
  const here = dirname(fileURLToPath(import.meta.url));
  for (const candidate of [join(here, "..", "browser-modules"), join(here, "..", "..", "..", "apps", "browser", "chrome", "workspace")]) {
    if (existsSync(join(candidate, "Workspace.sys.mjs"))) return candidate;
  }
  throw new Error("the workspace modules were not found; pass --modules <folder>");
}

export function installOverlay({ app, modules = defaultModules() }) {
  const root = resourceDir(app);
  const prefDir = join(root, "defaults", "pref");
  if (existsSync(prefDir)) {
    for (const name of readdirSync(prefDir)) {
      if (name !== PREF_FILE && /general\.config\.filename/.test(readFileSync(join(prefDir, name), "utf8"))) {
        throw new Error(`${join(prefDir, name)} already configures an autoconfig file; the overlay would replace it`);
      }
    }
  }
  mkdirSync(prefDir, { recursive: true });
  rmSync(join(root, MODULES_DIR), { recursive: true, force: true });
  mkdirSync(join(root, MODULES_DIR));
  const copied = [];
  for (const name of readdirSync(modules)) {
    if (name.startsWith(".") || !/\.(mjs|js|html|css|svg)$/.test(name)) continue;
    cpSync(join(modules, name), join(root, MODULES_DIR, name));
    copied.push(name);
  }
  writeFileSync(join(prefDir, PREF_FILE), PREFS);
  writeFileSync(join(root, CFG_FILE), CFG);
  return { root, modules: copied };
}

export function removeOverlay({ app }) {
  const root = resourceDir(app);
  rmSync(join(root, "defaults", "pref", PREF_FILE), { force: true });
  rmSync(join(root, CFG_FILE), { force: true });
  rmSync(join(root, MODULES_DIR), { recursive: true, force: true });
  return { root };
}
