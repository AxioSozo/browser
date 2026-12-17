# Native macOS transition

Main uses the [GPUI shell](../apps/native/shell-ui/src/main.rs) and [native build](../scripts/native_app.py).
The [previous Main](https://github.com/AxioSozo/browser/tree/12182482ad04bb498eabb9c7f5e227a24da3533d)
used a Zen window, integrated Gecko and a constrained CEF probe.
The [original status](SETUP_STATUS.md) describes that baseline. This change selects
a development build. It does not certify daily use or a distributable product.

## Implemented

| Area | Native behavior and evidence |
| --- | --- |
| Navigation | [Address handling](../crates/native-shell/src/omnibox.rs) selects open tabs, history, HTTP(S) or search. The blank start tab is local. Back, forward, reload and page zoom have [window actions](../apps/native/shell-ui/src/ui.rs). There is no system URL registration. |
| Engines | The full build uses [WebKit](../native/webkit-host/mac-remote/src/wk_host.m), [Chromium](../native/chromium-host/v2/main_mac.mm) and [Gecko](../native/gecko-host/app/modules/GeckoHost.sys.mjs) in one window. The [engine selector](../apps/native/shell-ui/src/engine.rs) starts with WebKit on a fresh profile. Changing the default affects future tabs. Reopening an existing tab sends its address to the selected engine. |
| Preferences | [General, Appearance and About](../apps/native/shell-ui/src/ui/settings.rs) expose engine choice, DuckDuckGo, Google or Startpage, history clearing, theme, sidebar, close button, reduced motion and build details. |
| Tabs | The [UI tests](../apps/native/shell-ui/tests/ui.rs) exercise vertical tabs, split pairing, cancellation, keyboard focus and the engine menu with test hosts. Each pane has its own input route. |
| Storage | The full app uses `nl.axiosozo.browser.main`, the system-only build `nl.axiosozo.browser.webkitdev`. Each has its own Application Support directory. Site data is separated by engine. Address history is shared within the active identity. No credentials, profiles or old tabs are migrated. |

## Missing or incomplete

- [Session serialization and restore](../crates/native-shell/src/browser.rs) exist in the core. The packaged window starts with one empty tab. It does not restore the previous tab set or split geometry after quit.
- The [Zen provider dialog](../apps/browser/chrome/ProviderSettings.sys.mjs) and [discovery code](../packages/provider-host/src/discovery.mjs) belong to the legacy application. Native has no local AI provider settings, account status or verified request path. Search choices are unrelated. Codex, Claude Code and Gemini integration remain separate work.
- Full download handling, external link routing, extension and developer-tool parity, site permission flows and complete page accessibility remain open. Project contexts, automated project setup, device emulation and custom error pages are proposals.
- The public sources use simple glyphs in place of third-party brand artwork. The full build reuses signed engine components. Rebuilding the entire pinned engine kit from a fresh checkout remains open.

## Verification and release limits

A local smoke run checks navigation, the engine observed by a loopback server and page JavaScript. It cannot certify visible rendering. Real mouse drag targets, spoken VoiceOver output, switching live engines inside split view, account persistence and the reported Firefox/Safari interaction still need reproduction. Improve the divider button separately.

Reject a mismatched package, shared profile, failed startup or untraceable source before promotion. Local AI support and visual polish are follow-up work. Public distribution requires separate approval, real macOS E1/E2 acceptance, signing, notarization and an update and rollback test.

## Rollback

Keep the Zen application, its build directory and its data in place. Use the previous commit in an isolated checkout for that exact build path. The historical [Zen launcher](../scripts/dev.py) expects its own verified build and a managed profile. Never point either browser at the other browser's data.
