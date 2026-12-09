# The agent browser

AxioSozo is its own agent browser. Coding agents (Claude Code, Codex, any MCP
client) open, read and drive real tabs in it; several agents work at the same
time without seeing each other's tabs; every tab has an identity with its own
cookies and sign-ins; and the person stays in charge of sign-ins and can look
at, take over or close anything.

It replaces a separate automation browser (Chrome for Testing with
`chrome-devtools-mcp`): the MCP tools have the same names and arguments, so
existing agent prompts and skills keep working.

Version 1 is deliberately small. What it does not do yet is listed at the end.

## How it is put together

```
agent ── MCP (stdio) ── axiosozo-agent mcp ── local socket ── AxioSozo (agent profile)
person ── axiosozo-agent <command> ───────────┘                 └─ tabs, identities, cookies
```

- **Browser side** (`apps/browser/chrome/workspace/`, six modules, no native
  code): a service in the browser's main process that owns the endpoint,
  sessions, tab ownership, identities and logs, and one page actor that reads
  the accessibility tree and sends input inside the page's own process. It
  starts only in a profile marked as the agent profile; in every other profile
  it does nothing.
- **Outside** (`packages/agent-workspace/`, Node 20+, no dependencies): the MCP
  server agents launch, and the `axiosozo-agent` command for the person.
- **Protocol**: `contracts/agent-workspace-v1.md`.

The agent browser has its own profile in the *agent home*
(`~/.axiosozo/agent`, or `AXIOSOZO_AGENT_HOME`). It never touches the profile
you browse with, and nothing is copied between the two.

## Use it

```sh
axiosozo-agent setup --app /Applications/AxioSozo.app   # once: where the browser is
axiosozo-agent mcp-config                               # prints the MCP configuration
```

Add the printed server to the agent (for Claude Code:
`claude mcp add -s user axiosozo-browser -- node …/axiosozo-agent.mjs mcp`). The
first tool call starts the browser if it is not running. With the service
installed, `mcp-config` points at the service's own copy of the tool, so the
entry keeps working when the checkout changes.

A development build is a tree of links into the build folder. To use one as
the agent browser, copy it to the machine's own disk first:

```sh
axiosozo-agent install-app <build>/AxioSozo\ Dev.app   # → ~/Applications/AxioSozo Agent.app, and setup --app
```

The copy follows the links and leaves out the build's test programs (about
430 MB on macOS). A running agent browser is stopped for the swap and started
again from the new copy; agents keep their sessions and tabs. Run it again
after a rebuild.

Useful `mcp` options: `--identity <name>` (default identity of this agent's
pages), `--isolated` (every page in a throwaway jar unless it names an
identity), `--screenshotFormat jpeg`, `--screenshotMaxWidth 1400`,
`--agent <name>`, `--no-start`. The launch flags of `chrome-devtools-mcp`
(`--browserUrl`, `--usageStatistics`, `--performanceCrux`, …) are accepted and
ignored, so an existing launch line can be reused.

### Two modes

| | `start` (default) | `start --window` |
| --- | --- | --- |
| What you see | nothing: no window, no Dock or taskbar entry | a normal browser window |
| For | agents working | signing in, watching, taking over |
| Works on | macOS, Linux, Windows, machines without a display or GPU | any machine with a display |

Both modes run the same code and the same tabs. Going from one to the other
restarts the browser; agents keep their sessions and tabs across it (see
"Restarts" below). There is no "minimized" mode
on purpose: a minimized or fully covered window gets no animation frames from
the system, so its pages stop updating. In window mode the browser therefore
turns off occlusion tracking, and a window you minimize is brought back (not
to the front) when an agent next uses it.

### Keeping it running

```sh
axiosozo-agent service install    # from sign-in on, without a window (macOS launchd, Linux systemd)
axiosozo-agent service status
axiosozo-agent service remove
axiosozo-agent run                # the same keeper in the foreground (any system; Windows: Task Scheduler)
```

The keeper starts the browser, and starts it again when it goes away: after a
crash agents have their sessions and tabs back in about four seconds. It
leaves the browser alone while you have it stopped (`axiosozo-agent stop`;
the next `start`, or an agent that needs it, brings it back) and while a
sign-in window is open. Every four hours it runs the sign-in check below.

The service runs its own copy of the tool (`~/.axiosozo/tool/`); run `service
install` again after updating. On macOS a background service cannot read
other volumes unless you allowed it: for a service, the browser and the agent
home must be on the startup disk (`install-app` above puts a build there).

### Sites behind a proxy

```sh
axiosozo-agent setup --proxy http://127.0.0.1:47380    # or: --proxy off
```

Pages of the agent browser then go through that HTTP proxy, which also
resolves their names; this machine, the local network and the tailnet stay
direct (`--proxy-bypass` changes that list). This is how the agent browser
reaches sites that the machine's hosts file blocks for everything else.
Nothing but the agent profile is affected.

### Signing in

Agents never type your passwords or codes. When a site needs your sign-in:

```sh
axiosozo-agent login github              # or: x, google, linkedin, chatgpt, any URL; several at once
axiosozo-agent login https://example.com --identity work
axiosozo-agent login                     # every site the last check found signed out
```

This opens a window with a tab that belongs to you (agents cannot see it),
waits until you press **Done** in the bar above the page, and goes back to
running without a window. The sign-in stays in that identity; agents use it
from then on. If the browser was running without a window it is restarted for
the sign-in and again afterwards. Agents keep their sessions and tabs through
both restarts and can go on working while the window is open.

An agent that hits a sign-in page calls `request_human_login`. With a window
open you get a tab and a notification; without one the agent is told the exact
`axiosozo-agent login …` command to pass on to you.

```sh
axiosozo-agent auth check [site …]       # visit each site and see whether it is signed in
axiosozo-agent auth status               # the last result per site
```

The check opens each site's own account page in a background tab, which also
keeps the session in use so that sites renew it, and reads only the address
(or a small script's answer) to tell signed in from signed out; it reads no
cookie. Run by the keeper, it notifies you when a sign-in that existed has
ended, once a day at most. `<agent home>/sites.json` adds sites or changes the
built-in ones: `{"name": {"login": url, "url": url to check, "in": pattern,
"out": pattern, "probe": optional JavaScript expression}}`.

### Restarts

The browser can be restarted under working agents: a sign-in, an update, a
crash. It writes agent sessions and their tabs to `<agent home>/sessions.json`
as they change, and the next start reopens them: the same session, the same
page ids, each page at its address, in its identity, throwaway jars included.
The agent's MCP server reconnects by itself and the agent is told once, with
its next tool result, that its pages were reloaded.

What does not come back: what was typed into a page, its scroll position and
script state, emulation settings other than the viewport, and pages from
`data:` and `blob:` addresses. Sessions are reopened if the browser returns
within ten minutes. After a hard kill, a jar or cookie made in the last few
seconds may be missing, because the browser writes those to disk with a short
delay; the page still comes back.

### Identities and cookies

An identity is a separate cookie jar (a Gecko container): its own cookies,
storage and cache.

| Kind | Made by | Lives | Agents read cookie values |
| --- | --- | --- | --- |
| Default | the profile | always | no, until you allow it |
| Named | you (`identities add`) or an agent (`create_identity`) | until removed | yours: no, until you allow it; an agent's: yes |
| Throwaway | an agent (`new_page({isolatedContext})`) | until that agent's session ends | yes (only that agent) |

```sh
axiosozo-agent identities                         # all jars, with cookie counts per site
axiosozo-agent identities add work
axiosozo-agent identities set work --cookies on   # agents may read and write its cookie values
axiosozo-agent identities set work --agents off   # agents may not open pages in it
axiosozo-agent identities clear work --site github.com
axiosozo-agent cookies work --domain github.com   # names only; values are never printed
```

Agents: `list_identities`, `create_identity`, `new_page({identity})`,
`list_cookies`, `set_cookie`, `delete_cookies`, `clear_identity`, each for a
page (its identity and site) or a named identity.

Where cookie values are closed to agents, cookie listings show names only and
the `Cookie`, `Set-Cookie` and `Authorization` headers in the network log read
`[redacted]`. This is a guard against leaking a session by accident, not a
wall: an agent that drives a signed-in page can act as that account. Give
agents their own accounts in their own identities where that matters.

### Looking and stepping in

```sh
axiosozo-agent status          # sessions, their tabs, identities, sign-ins waiting for you
axiosozo-agent shot 12 a.png   # a picture of an agent's tab (works without a window)
axiosozo-agent watch 12        # window mode: select that tab and bring the window forward
axiosozo-agent take 12         # the agent is paused on that tab (clicking or typing in it does the same)
axiosozo-agent give 12
axiosozo-agent disconnect s_3  # end a session and close its tabs
axiosozo-agent metrics         # calls, errors and latency per tool
```

## Rules the browser enforces

- An agent reaches only the tabs it opened. Any other tab id looks like one
  that never existed.
- A tab an agent's page opens belongs to that agent, in the same identity.
- In your identities, on public sites, agents cannot fill password or
  one-time-code fields. Local servers and the agents' own identities are
  exempt.
- While you have a tab (takeover, or a sign-in tab) agents get
  `HUMAN_IN_CONTROL` or cannot see it at all.
- Browser-internal pages (`about:config`, `chrome://…`) cannot be opened.
- Uploads come from the agent's working folder or `<agent home>/uploads`.
- When an agent's connection drops, its tabs wait ten minutes for it to come
  back, then close; its throwaway jars are deleted.

## Coming from the Chrome agent browser

| Before | Now |
| --- | --- |
| Chrome for Testing as a LaunchAgent, always running | `axiosozo-agent service install` (or let the first tool call start it) |
| Chrome's `--proxy-server` for hosts-blocked sites | `axiosozo-agent setup --proxy http://127.0.0.1:47380` |
| `chrome-devtools-mcp --browserUrl …` | `axiosozo-agent mcp` (same tool names and arguments) |
| `agent-browser-login <site>`; agents lose the browser until you quit it | `axiosozo-agent login <site>`; agents keep their tabs |
| `agent-browser-auth status` / `check`, every four hours | `axiosozo-agent auth status` / `auth check`; the keeper runs it every four hours |
| every agent sees every page | each agent sees its own pages |
| one cookie jar | identities; a throwaway jar per task with `isolatedContext` |

Tools that exist only in Chromium are not offered: `performance_*`,
`lighthouse_audit`, `take_heapsnapshot`, `screencast_*`. In `emulate`, only
`Offline` of the network conditions, and no CPU throttling.
Sign-ins are not carried over; sign in once per site with `login`.

What still needs Chrome: anything that talks to Chrome's debugging port
(port 9222) or is a Chrome extension. There is no such port here, on purpose:
it would give every local process every tab and cookie.

## Testing

```sh
cd packages/agent-workspace
npm test                                            # no browser needed
node tests/e2e.mjs --app <AxioSozo> [--mode window] [--transport tcp] [--out result.json]
node tests/keeper.mjs --app <AxioSozo>              # the keeper: crash, stop and start, sign-in window
```

The end-to-end run drives a real browser through the MCP server against a
loopback fixture server: 36 checks across pages, input, dialogs, frames,
scripts, logs, screenshots, emulation, background tabs, identities and
cookies, ownership between two agents, takeover, sign-in, a site reached
through a proxy, and a restart under a working agent. It prints the latency
of every method. The keeper run starts `axiosozo-agent run`, kills the
browser under an agent, stops and starts it, and opens a sign-in window.

On a system without an AxioSozo build, `axiosozo-agent overlay install --app
<stock Zen 1.24.2b>` loads the same workspace modules into a stock Zen through
the browser's enterprise configuration hook; `overlay remove` takes it out.
This is for testing and CI only. On a build that carries the workspace the
overlay does nothing; the build's own copy runs.

Changing the browser modules does not need a full rebuild: copy
`apps/browser/chrome/workspace/` over the packaged copy in a build
(`…/browser/chrome/browser/content/browser/axiosozo/workspace/`), or install
the overlay on a build without it, and run the end-to-end suite with `--purge`.
The browser caches chrome modules across starts; without `-purgecaches`
(which `--purge` passes) it keeps running the old ones.

Measured on 7 December 2026 (36 end-to-end checks, 6 keeper checks):

| System | Browser | Runs, all passing |
| --- | --- | --- |
| macOS 27 (Apple silicon) | AxioSozo Dev build + these modules | no window (socket, TCP), window; keeper 6 of 6; the service under launchd |
| Ubuntu 26.04, no display | stock Zen 1.24.2b + overlay | no window (socket, TCP); keeper 5 of 5 (no display: the sign-in window is skipped); the service under systemd |

On 6 December 2026 the 34 checks that existed then also passed on an Ubuntu
22.04 cloud VM without GPU (no window over socket and TCP, window under Xvfb)
and on a Windows Server 2022 cloud VM (no window over TCP, window), both with
stock Zen 1.24.2b/1.24.3b and the overlay.

CI (`.github/workflows/agent-workspace.yml`) runs the unit tests, the
end-to-end suite and the keeper on GitHub's Ubuntu 24.04 runner (no GPU, no
display; no window over socket and TCP, window and keeper under Xvfb) and on
Windows Server 2022 (no window over TCP, window, keeper), each with stock Zen
1.24.2b (checked by SHA-256, updates switched off by policy) and the overlay,
for every change to the workspace modules or this package.

The browser starts in 1 to 4 seconds and is back about 3 to 4 seconds after a
hard kill. Without a window a snapshot takes about 20 ms, a click about 90 ms
and a new page about 130 ms (median).

## Not in version 1

- Chromium and WebKit tabs: agents drive Gecko tabs.
- One page has keyboard focus at a time. Agents working at the same moment
  take turns for input; scripts that watch `blur`/`focus` can notice.
- A page in the browser that shows all of this (the command line does it for
  now), and agent tabs inside your own browsing window.
- Per-action grants and an outbound allow-list
  (`docs/design/agent-workspace.md` §6).
- Request bodies in the network log.
