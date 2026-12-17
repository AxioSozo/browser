/* gecko-host application defaults. Every pref here is listed with its effect in
   docs/native/findings/gecko-offscreen.md ("Knobs"). None weakens TLS, the content
   sandbox or site isolation. */

// The controller lives in a small chrome window that toolkit's default command line
// handler opens at startup. (nsAppStartup::Run exits at once when no window exists.)
pref("toolkit.defaultChromeURI", "chrome://gecko-host/content/controller.xhtml");
pref("toolkit.defaultChromeFeatures", "chrome,dialog=no,left=0,top=0,width=16,height=16");

// Security defaults that Firefox desktop sets in browser/app/profile/firefox.js, which
// this application does not load. Without them Gecko falls back to weaker values
// (content sandbox level 1 on macOS). Keep in sync with firefox.js on every rebase.
pref("browser.tabs.remote.autostart", true);
pref("fission.autostart", true);
pref("security.sandbox.content.level", 3);
pref("security.sandbox.content.mac.disconnect-windowserver", true);
pref("security.sandbox.logging.enabled", false);

// The rest of Firefox desktop's security and privacy defaults (firefox.js). Gecko's own
// defaults are weaker: mixed active content is allowed, every cookie is accepted, the
// parent may load unprivileged script, extensions run in the parent. tools/prefs_audit.py
// fails when a Firefox release adds or changes one of these and this list does not follow.
pref("browser.tabs.remote.separatePrivilegedContentProcess", true);
pref("browser.tabs.remote.separatePrivilegedMozillaWebContentProcess", true);
pref("dom.ipc.processPrelaunch.enabled", true);
pref("extensions.webextensions.remote", true);
pref("network.cookie.cookieBehavior", 5);
pref("network.cookie.cookieBehavior.pbmode", 5);
pref("permissions.default.camera", 0);
pref("permissions.default.desktop-notification", 0);
pref("permissions.default.geo", 0);
pref("permissions.default.local-network", 0);
pref("permissions.default.loopback-network", 0);
pref("permissions.default.microphone", 0);
pref("permissions.default.register-protocol-handler", 0);
pref("permissions.default.shortcuts", 0);
pref("permissions.default.xr", 0);
pref("permissions.fullscreen.allowed", false);
pref("privacy.authPromptSpoofingProtection", true);
pref("privacy.globalprivacycontrol.pbmode.enabled", true);
pref("privacy.temporary_permission_expire_time_ms", 3600000);
pref("privacy.trackingprotection.cryptomining.enabled", true);
pref("privacy.trackingprotection.fingerprinting.enabled", true);
pref("privacy.trackingprotection.harmfuladdon.enabled", true);
pref("security.allow_parent_unrestricted_js_loads", false);
pref("security.mixed_content.block_active_content", true);

// One full-window surface per composite (engine-surface frames) instead of one
// CoreAnimation layer per WebRender tile.
pref("gfx.webrender.compositor", false);

// Compositing and WebGL run in Gecko's sandboxed GPU process, as in windowed Firefox.
// Stock headless mode has no GPU process and runs WebGL in the parent process instead.
pref("layers.gpu-process.allow-headless", true);
// Never composite (or run WebGL) in the parent after GPU-process crashes: Gecko then
// stops with "Fallback to parent process not allowed". The controller stops earlier,
// with a reason, after 3 losses in 60 s (GeckoHost.sys.mjs, watchGpuProcess).
pref("layers.gpu-process.allow-fallback-to-parent", false);
// Exported windows composite on the GPU (this pref comes with the gecko-host patch;
// false means software WebRender, in whichever process composites).
pref("gfx.headless.accelerated", true);

// No browser UI: nothing here may phone home on its own. The shell owns these policies.
pref("datareporting.healthreport.uploadEnabled", false);
pref("datareporting.policy.dataSubmissionEnabled", false);
pref("toolkit.telemetry.enabled", false);
pref("toolkit.telemetry.unified", false);
pref("toolkit.telemetry.archive.enabled", false);
pref("datareporting.usage.uploadEnabled", false);
// Firefox starts its telemetry library (FOG/Glean) from front-end code. Where nothing has
// started it, Firefox starts it during shutdown and tears it down in the same breath, and
// that start can lose the race: the exiting engine crashed twice under load. The controller
// starts the library itself (it runs empty: upload is off above), never during shutdown.
pref("telemetry.fog.init_on_shutdown", false);
pref("app.update.auto", false);
pref("extensions.update.enabled", false);
pref("extensions.getAddons.cache.enabled", false);
pref("network.captive-portal-service.enabled", false);
pref("network.connectivity-service.enabled", false);
// Not here: services.settings.server. Remote settings carry Firefox's revocation data
// (OneCRL, CRLite, intermediates) and block lists; they update from Mozilla's server as
// in Firefox. Tests point the engine at a local server instead (tests/hostlib.py).
pref("browser.region.network.url", "");
pref("browser.region.update.enabled", false);

// The engine keeps no browsing history of its own (Places); the shell owns history.
pref("places.history.enabled", false);

// A page may not take over the screen or the window: the shell owns both. (Firefox's
// front-end answers these requests; without one they would go unanswered or resize the
// frames behind the shell's back.)
pref("full-screen-api.enabled", false);
// A web page must not write into the host's stderr. Official Firefox builds ship both
// false; a local build defaults to true, so they are set here and not left to the build.
pref("browser.dom.window.dump.enabled", false);
pref("devtools.console.stdout.chrome", false);
pref("devtools.console.stdout.content", false);
pref("dom.disable_window_flip", true);
pref("dom.disable_window_move_resize", true);
