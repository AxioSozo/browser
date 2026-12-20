# Agent workspace v2: outside references

Input for version 2 of the agent workspace (`docs/AGENT_WORKSPACE.md`,
`docs/design/agent-workspace.md`). It surveys Ardia, Dia, Ego Lite and other
open-source browsers and agent-browser tools, and picks the parts worth
building on for the items version 1 left out: a page that shows what agents
are doing, per-action grants, and more than Gecko tabs.

Research date: 20 December 2026. Read-only: public repositories through the
GitHub API and official product pages. No code was copied, nothing was
installed or run, and no product was reverse engineered.

**W** = what the source says. **I** = our interpretation.

Sources were read at these commits:

| Repository | Commit | Date |
|---|---|---|
| `ardia-browser/ardia` | `6048675a971b` | 2026-12-20 |
| `ardia-browser/plugins` | `e8872e36f0ca` | 2026-12-20 |
| `citrolabs/ego-lite` | `2240a0a7920f` | 2026-12-19 |
| `vercel-labs/agent-browser` | `bd5d91b1a0c5` | 2026-12-20 |

## 1. Ardia

**What it is (W).** A Chromium browser (ArdiaCore = Chromium + Helium patches
+ Ardia's own patches) with a desktop shell in Rust on GPUI (vendored in
`third_party/gpui`). macOS 14+, Windows, Linux, iOS and Android. Version
0.2.52 at the commit above. `.agents/guides/architecture.md` states the goal
as "full feature and visual parity with Dia … with Arc's sidebar layout".

**Licenses (W).**

- The distributed app is GPL-3.0, because the Helium patches are GPL-3.0
  (`NOTICE`).
- Ardia's own source files are Apache-2.0 (`LICENSE.Apache-2.0`).
- uBlock Origin is bundled under GPL-3.0.
- `CLA.md` lets the owner relicense contributions (I: pin the commit you rely
  on).
- The CLI repository `ardia-browser/plugins` is Apache-2.0 and embeds
  axe-core 4.10.3 (MPL-2.0, `ts/vendor/axe-core-LICENSE`).

**Multi-engine on macOS (W).**

- Two engines in one shell: Chromium through `crates/ardia-engine` (C bridge
  `src/macos/bridge.mm` → `ArdiaCore.h`), and native WKWebView tabs in
  `crates/ardia-webkit` with their own permissions, content rules, passkeys
  and page scripts (`assets/webkit/*.js`).
- `spec/engine/out-of-process-architecture.md` (RFC; phase 1 is in
  `crates/ardia-engine-ipc`) moves Chromium into its own process:
  - the shell draws its first frame within 80 ms, before Chromium starts;
  - frames are binary and length-prefixed, capped at 64 KiB;
  - the UI thread makes no synchronous call into the engine;
  - a crashed engine restarts under a new `EngineEpoch`, and messages from
    the old epoch never reach the UI.
- I: the closest public counterpart to our native multi-engine work
  (`docs/adr/003-native-multi-engine.md`, `docs/native-browser-brief.md`): an
  engine with no tabs has no processes and comes back quickly after a crash.

**CLI for agents (W, `plugins/cli/docs/cli.md`, about 4,000 lines).**

- Command groups:
  - `browse` drives pages and is command-compatible with agent-browser 0.35
    (no agent-browser code is used);
  - `tabs`, `groups`, `apply`, `windows` read and organize;
  - `run`, `commands`, `call`, `methods` call the app's control socket;
    `methods` lists every method and whether it reads or changes state;
  - `events` and `on` stream events; `hooks`, `scripts`, `config`, `theme`,
    `plugins`, `skills`, `computer`, `notes`, `history` and `pinned` cover the
    rest.
- Output: text with `✓`/`✗`; `--json` gives `{"success","data","error"}`.
- Errors carry a stable `code` and a `remedy` command, generated from
  `ts/src/browse/remedies.ts`. `tests/skill-registry.test.ts` runs every
  remedy and every example in the agent skill through the real parser, so CI
  fails when they drift. Mistyped commands get a "did you mean".
- Exit codes: 0 done, 1 refused, 2 unreachable or usage error.
- Process model: one daemon per session on a 0600 Unix socket, checked with
  `LOCAL_PEERCRED` and held with `flock`. Every command has a time limit; a
  change that times out returns `outcome_unknown`. At most 8 automatic
  sessions, keyed on agent process ancestry plus
  `CLAUDE_CODE_SESSION_ID`/`CODEX_THREAD_ID`.
- Untrusted output:
  - page text sits between `<<<UNTRUSTED_PAGE_CONTENT nonce=…>>>` markers;
  - fake markers and chat-template tokens are removed after folding
    lookalike characters;
  - C0/C1 control characters print as `\u00NN`, so a page cannot inject
    OSC 52 or other escapes into the terminal;
  - password, one-time-code and card fields show as `••••`, including where
    their value is echoed elsewhere on the page;
  - site notes start quarantined.
- Who is in control:
  - a pill shows "Claude Code is controlling Ardia · Stop"; the caller's name
    comes from the process tree; the pill lingers 3 s, has a compact mode,
    and Stop switches automation off;
  - sessions work in their own background tabs;
  - `tab active` borrows the user's tab: it cannot be navigated, its history
    and site data cannot be changed (`borrowed_tab`), and close only affects
    the session's own tabs;
  - `tab clone` forks the user's tab into a background copy.
- Approvals: automation rules wait for the user's approval in Settings ›
  Advanced › Automation, announced with a toast
  (`crates/ardia-app/src/approval_notices.rs`).
- I, not for us: `ardia star` stars the repository on the user's behalf, a
  feedback/star nudge, extensive telemetry, and `computer` (native app
  control).

## 2. Dia (product reference only)

- **Source (W).** Chromium-based, macOS and Windows, part of Atlassian. No
  public source found: the `thebrowsercompany` GitHub organization holds only
  Swift/WinRT tooling (BSD-3-Clause, e.g. `swift-winrt`, `swift-build`).
- **Consent model (W, diabrowser.com/security).**
  - Chat starts "with no access to other tabs or ability to take write
    actions"; access needs the user's review.
  - Form fills and drafts are first shown "in a Dia-controlled view";
    calendar items stay drafts until the user clicks Create.
  - Password fields are "invisible to the agentic system".
  - It "won't automatically open or follow LLM-generated URLs".
- **Features (W).** Autopilot and scheduled routines (release notes,
  2026-12-15), Skills, Memory, Splits.
- **Not found.** No CLI, no developer API, no takeover wording.
- **I.** The per-action preview ("show exactly what will be written, then
  Create") is the strongest idea, and fills our gap of per-action grants.

## 3. Ego Lite

- **Open and closed parts (W).** README: "The contents of this repository are
  released under the MIT License. The ego lite browser is a separate, free
  download."
  - The browser (Chromium-based) is closed and ships as a binary.
  - Open under MIT: the JavaScript runtime `package/ego-browser/src/*`, the
    agent skill, the agent-host plugins and the docs.
  - macOS and Windows; Linux is on the roadmap.
- **Architecture (W, project wiki "Ego Browser CLI Architecture",
  `docs/native-bindings-api.md`).**
  - `ego-browser nodejs <<'EOF' … EOF` runs agent JavaScript in a Node
    service that the browser starts on demand ("code mode": many steps in one
    snippet).
  - The browser injects `globalThis.ego`; that binding is closed.
  - All work happens in task spaces, each with its own window, tabs and
    profile. Ownership is `agent`, `user` or `agentDelegatedToUser`, changed
    with `handOffTaskSpace()` and `takeOverTaskSpace()`.
  - While the user is in control, mutating calls fail with
    `EGO_TASK_SPACE_USER_IN_CONTROL`.
  - `setAgentTaskState(text)` sets progress text the user sees.
  - Raw CDP is filtered per task space (`Target.createTarget` is blocked).
  - Every browser-side error has a stable `error_code`.
- **Tests (W).** `package/ego-browser/scripts/real-browser-e2e/` has about 45
  cases against a loopback fixture server (`fixture.mjs`) in a fresh
  temporary task space.
- **Weaknesses (W, their own docs).**
  - All `nodejs` calls share one long-lived Node process, including
    `process.env`: "Do not run other agents alongside it."
  - New agent tabs open in the foreground.
  - The fixtures include a third-party PDF.
  - Onboarding offers to migrate Chrome sign-ins.
- **I.** The ownership model is nearly the same as our `take`/`give` and
  `HUMAN_IN_CONTROL`, which supports our design. Code mode is a real token
  saving. Their benchmark (47–63% faster) is self-reported and not
  reproduced.

## 4. Other open-source references

| Project | License (W) | Useful for | Category |
|---|---|---|---|
| `zen-browser/desktop` | MPL-2.0 | Our base | — |
| `Floorp-Projects/Floorp` | MPL-2.0 | Gecko workspaces and UX in TypeScript, same license as ours | Inspiration; small parts possible |
| `atlas-engineer/nyxt` | BSD-3-Clause (SPDX headers; GitHub detects none) | Renderer abstraction `source/renderer/{gtk,cef}.lisp`: one browser model over WebKitGTK and CEF | Multi-engine architecture inspiration |
| `imputnet/helium` | GPL-3.0 | Ardia's Chromium base | Do not copy |
| `vercel-labs/agent-browser` | Apache-2.0 | The CLI dialect Ardia follows (`@eN` refs, `--json` envelope, session config) | CLI shape inspiration |
| `ChromeDevTools/chrome-devtools-mcp` | BSD-3-Clause | Our MCP tool names already match it | In use |
| `microsoft/playwright-mcp` | Apache-2.0 | Snapshot and ref model | Inspiration |
| `servo/servo` | MPL-2.0 | Embedding API, lightweight engine | Watch for native |
| `LadybirdBrowser/ladybird` | BSD-2-Clause | Independent engine | Watch, not now |
| `qutebrowser/qutebrowser` | GPL-3.0 | Keyboard and command-mode UX | Inspiration only |
| `minbrowser/min` | Apache-2.0 | Calm, minimal UX | Inspiration |
| `browseros-ai/BrowserOS` | AGPL-3.0 | Agent-oriented Chromium fork | Do not copy |
| `versotile-org/verso` | Apache-2.0, archived | Servo shell | Historical only |

## 5. Ideas, reusable parts, and what not to copy

- **Ideas only.**
  - Dia: per-action preview, and no access until the user reviews.
  - Ego: task spaces, ownership states, progress text.
  - Ardia: out-of-process engine supervisor with epoch fencing; the control
    pill with Stop.
  - Nyxt: renderer abstraction over several engines.
- **Small parts, reusable under conditions.** Ardia CLI code (Apache-2.0: fine
  in our MPL-2.0 repository if the license and NOTICE stay with the file) and
  Ego runtime helpers (MIT: keep the copyright line). We still recommend
  reimplementing from the documented behaviour: Ardia's code is Bun-specific
  and Ego's depends on closed bindings.
- **Do not copy.**
  - Anything from `ardia/engine/patches` or Helium (GPL-3.0).
  - Ardia's Dia/Arc visual parity, and Dia's look (trade dress).
  - Dia itself (closed).
  - Ego's closed `globalThis.ego` and its third-party PDF fixture.
  - Sign-in migration from another browser (against §6.1: sign-ins are never
    copied).
  - Star and feedback nudges.

## 6. Compared with AxioSozo agent workspace v1

| Goal | v1 (`docs/AGENT_WORKSPACE.md`) | Strongest outside reference |
|---|---|---|
| Calm UX | Windowless by default; no UI that shows agents yet | Ardia's pill with caller name and Stop (lingers 3 s, compact mode); Ego's progress text per task space |
| CLI for our own agents | MCP compatible with chrome-devtools-mcp, plus the `axiosozo-agent` admin CLI | Ardia: `methods`/`call` discovery, `code` + `remedy`, skill generated from help and checked in CI. Ego: code mode |
| Consent and takeover | Own tabs only; `take`/`give`, `HUMAN_IN_CONTROL`, password fields blocked, `request_human_login` | Ego's handoff/takeover (same model); Dia's per-action preview for the missing per-action grants |
| Multi-engine on macOS | Gecko and CEF in the browser; agents drive Gecko tabs only | Ardia: Chromium + WKWebView in one shell, and its out-of-process RFC |

## 7. Proposed for v2

1. **Untrusted-content boundaries and terminal hygiene** (Ardia `cli.md`,
   sections "Untrusted output, secrets and sessions" and "Terminal output"):
   nonce markers around page text with fake markers and chat tokens
   neutralized, `\u00NN` for C0/C1 characters, and secret fields masked
   including their echoes. Small, entirely in `packages/agent-workspace`, no
   browser change, and it directly reduces prompt injection through page
   text.
2. **Stable error codes with a remedy, generated into the agent skill and
   checked in CI** (Ardia `remedies.ts` + `skill-registry.test.ts`; Ego's
   `error_code` table). We already have codes such as `STALE_UID` and
   `HUMAN_IN_CONTROL`; the remedy line and the drift test are missing.
3. **Visible control plus per-action preview**: Ardia's "*agent* is
   controlling · Stop" pill, Ego's progress text, and Dia's "show exactly
   what will be written before Create". The starting point for the v1 gaps
   "a page in the browser that shows all of this" and per-action grants
   (`docs/design/agent-workspace.md` §6.2).

For native: Ardia's engine supervisor with `EngineEpoch` fencing, as a
reference for crash isolation and fast engine restart.

## 8. First trial: content boundaries against a fictional fixture

Proposal; not started.

- **Fixture.** One fictional page, "Bakkerij De Vlinder – Bestelportaal",
  served on loopback by `packages/agent-workspace/tests/fixture-server.mjs`.
  It contains:
  - a paragraph with a fake end marker;
  - `<|im_start|>` and `[INST]` tokens;
  - an OSC 52 escape in the title;
  - a password field holding `geheim-1234`, whose value also appears in a
    hidden span;
  - a one-time-code field.
- **Step 1 (no browser).** Pure functions `wrapUntrusted(text)` and
  `scrub(text)` with unit tests on the fixture text.
- **Step 2.** One new end-to-end check that `take_snapshot` and
  `evaluate_script` output arrive wrapped.
- **Done when:**
  - no unescaped C0/C1 characters remain;
  - the fake marker is neutralized;
  - `geheim-1234` appears nowhere in tool output;
  - overhead stays under 1 ms per 12,000 characters;
  - the existing 36 end-to-end checks still pass.
- **Opt-out.** `--no-content-boundaries`, because wrapping changes the text of
  tools that are drop-in compatible with chrome-devtools-mcp.
- **Owner.** The integration workstream, which owns `packages/agent-workspace`.

## 9. Open questions

- **ardia.dev/docs/cli** was not read separately; the CLI manual in the
  repository (presumably its source) was used.
- **Ardia:** how users choose WebKit or Chromium per tab or site, and whether
  the CLI can drive WebKit tabs (CDP does not apply there).
- **Ego Lite:** the Chromium version, patches, the transport between CLI and
  browser, and where state lives are not public. The documentation site
  `lite.ego.app/document` was not read.
- **Dia:** the Skills page was not readable; the Trust Center and the rest of
  the organization's repository list were not read; no engineering posts
  found.
- **Nyxt:** the text of `licenses/SOURCE-LICENSE` was not read; BSD-3-Clause
  rests on the SPDX header in `source/renderer/cef.lisp`.
- **Benchmarks:** Ego's and Ardia's figures are self-reported and not
  reproduced.
