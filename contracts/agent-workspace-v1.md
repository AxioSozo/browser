# Agent workspace endpoint, version 1

The protocol between the agent browser (`apps/browser/chrome/workspace/`) and
its clients (`packages/agent-workspace/`: the MCP server and the
`axiosozo-agent` command). It is a local protocol between two parts of the same
product; other programs should use the MCP server, not this.

## Where

The endpoint exists only in a profile whose role is `agent`
(`<profile>/axiosozo/profile-role.json` = `{"role": "agent", "home": "<agent home>"}`).
On start the browser writes `<agent home>/endpoint.json` (mode 0600) and removes
it when it quits:

```json
{ "version": 1, "transport": "unix", "path": "<agent home>/s",
  "token": "<64 hex>", "pid": 123, "profile": "…", "home": "…", "headless": true,
  "startedAt": "…", "app": { "name": "…", "version": "…", "gecko": "160.0", "os": "Darwin" } }
```

- `transport: "unix"`: a Unix socket, mode 0600, in the agent home (mode 0700).
  File permissions are the access check.
- `transport: "tcp"` (`host: "127.0.0.1"`, `port`): Windows, a socket path over
  100 bytes, or `AXIOSOZO_AGENT_TRANSPORT=tcp`. Loopback only; the client must
  send `token`. The token is new on every start.

## Framing

UTF-8 JSON, one object per line. A client line may be 8 MiB at most.

## Hello

The client speaks first, within 10 seconds:

```json
{ "v": 1, "type": "hello", "role": "agent", "token": "…",
  "client": { "name": "axiosozo-agent", "agent": "claude-code", "version": "0.1.0" },
  "title": "…", "cwd": "/abs/working/folder", "identity": "name", "resume": "<token>" }
```

- `role: "agent"`: an agent session. `resume` (from an earlier welcome) takes
  that session back with its pages; an unknown value starts a new session.
  `cwd` becomes an upload root. `identity` is the default identity of new pages.
- `role: "admin"`: the person's command line. No session; the admin methods.

The browser answers `{"v":1,"type":"welcome","role":…,"session":"s_1","resume":"…","browser":{…},"pages":0,"uploads":"…"}`
or `{"v":1,"type":"refused","code":…,"message":…}` and closes. The welcome
carries `"reopened": true` once when the session was brought back after a
browser restart (see Restarts).

Any process that can open the socket can ask for either role: the boundary is
the user account, as for every file in the agent home. Roles separate agents
from each other and from the person's controls by design, not by secrecy.

## Calls

```json
→ { "v": 1, "id": 7, "method": "page.click", "params": { "pageId": 3, "uid": "0_12" } }
← { "v": 1, "id": 7, "result": { … } }
← { "v": 1, "id": 7, "error": { "code": "STALE_UID", "message": "…", "data": { … } } }
```

Calls on one page run one at a time, in arrival order. Calls on different
pages run concurrently.

## Rules the browser enforces

- **Ownership.** Every page has one owner: an agent session, the person
  (`human`), or nobody the agents can see. A session reaches only its own
  pages; any other page id answers `NO_PAGE`, the same as an id that never
  existed. A tab opened by an agent's page (`window.open`, `target=_blank`)
  belongs to that agent, in the same identity.
- **Identities.** Every page belongs to one identity: a Gecko container with
  its own cookies, storage and cache. `default` is the profile's own jar.
  A *scratch* identity (`isolatedContext`) belongs to one session and is deleted
  with it. A *named* identity persists. Agents may use an identity when its
  `agents` flag is on (default on). Agents read and write cookie **values**
  only where `cookieAccess` is on: on for identities an agent created, off for
  the person's (`default` and those the person made) until the person turns it
  on. With it off, cookie listings carry names only, and the `Cookie`,
  `Set-Cookie`, `Authorization` and `Proxy-Authorization` headers in the
  network log read `[redacted]`.
- **Credentials.** In an identity of the person, on a public site, filling or
  typing into a password or one-time-code field answers
  `CREDENTIALS_HUMAN_ONLY`. Local and private hosts, and identities an agent
  created, are exempt (test accounts). Pref `axiosozo.workspace.credentials`:
  `protect-human` (default), `refuse`, `allow`.
- **Takeover.** Trusted mouse or key input from a person in an agent's tab, or
  the admin call `pages.takeOver`, makes the person the owner. The agent's
  calls answer `HUMAN_IN_CONTROL` (`data.retry_after` seconds) until the person
  gives the tab back or 15 minutes pass without input.
- **Sign-in.** `login.request` opens a tab owned by the person in the page's
  identity; agents cannot see it. Without a window it answers
  `state: "unavailable"` with the command the person can run.
- **Parking.** When a connection drops, the session and its pages stay for
  `axiosozo.workspace.parkSeconds` (600), then the pages close and the
  session's scratch identities are deleted.
- **Restarts.** The browser writes agent sessions and their pages to
  `<agent home>/sessions.json` (private to the user; it holds the resume
  tokens) as they change and when it quits. A start within `parkSeconds` of
  that file's last write reopens them, parked: the same session ids and resume
  tokens, the same page ids, each page loading its last address in its
  identity, scratch identities kept. A reopened page reports `reopened: true`
  in its page info until it is read (`page.snapshot`) or navigated; uids from
  before the restart are refused. Page state, and emulation other than the
  viewport and `initScript`, is not restored.
- **URLs.** `http`, `https`, `file`, `data`, `blob`, `view-source` and
  `about:blank`. Browser-internal pages are refused (`INVALID_URL`).
- **Uploads.** Files under the session's `cwd` or `<agent home>/uploads`.
- **Dialogs.** While `alert`/`confirm`/`prompt`/leave-page is open, calls on
  that page answer `DIALOG_OPEN` (`data.dialog`), except `page.dialog`,
  screenshots, logs, select and close.

## Agent methods

| Method | Params | Result |
| --- | --- | --- |
| `pages.list` | | `pages[]`, `taken[]` |
| `pages.new` | `url`, `background`, `identity` or `isolatedContext`, `timeout`, `initScript` | page info + `state` |
| `pages.close`, `pages.select` | `pageId` (`bringToFront`) | |
| `pages.navigate` | `pageId`, `type` (`url`/`back`/`forward`/`reload`), `url`, `ignoreCache`, `handleBeforeUnload` (`accept`/`decline`), `initScript`, `timeout` | page info + `state` (`complete`, `still_loading`, `cancelled`) |
| `page.snapshot` | `pageId`, `verbose` | `url`, `title`, `snapshot` (text, one element per line, `uid=<frame>_<n>`) |
| `page.screenshot` | `pageId`, `format`, `quality`, `uid`, `fullPage`, `maxWidth` | `mime`, `width`, `height`, `data` (base64) |
| `page.waitFor` | `pageId`, `text[]`, `timeout` | `found` |
| `page.click`, `page.hover` | `pageId`, `uid`, `dblClick` | `target`, `navigation`, `dialog`, `hint` |
| `page.drag` | `pageId`, `from_uid`, `to_uid` | |
| `page.fill` | `pageId`, `uid` + `value`, or `elements[]` | `filled[]` |
| `page.type`, `page.pressKey` | `pageId`, `text` (+`submitKey`) / `key` | |
| `page.upload` | `pageId`, `uid`, `filePaths[]` | |
| `page.evaluate` | `pageId`, `function`, `args[]` (uids), `dialogAction`, `settle` | `json`, `dialogs[]` |
| `page.dialog` | `pageId`, `action`, `promptText` | `handled` |
| `page.styles` | `pageId`, `uid` | `styles` |
| `page.resize`, `page.emulate` | `pageId`, … | |
| `page.console.list` / `.get` | `pageId`, paging, `types`, … / `msgid` | |
| `page.network.list` / `.get` | `pageId`, paging, `resourceTypes`, … / `reqid` | |
| `identities.list` / `.create` / `.clear` / `.remove` | `name` / `identity`, `site` | |
| `cookies.list` / `.set` / `.delete` | `pageId` or `identity`, `domain`, `name`, `cookies[]` | |
| `login.request` / `.wait` / `.status` | `pageId` or `site`+`identity`, `reason` / `request_id`, `timeout` | `request_id`, `state` |
| `session.info` | `title` | |
| `session.end` | | `ended`; the session's pages and scratch identities go at once |

## Admin methods

`status`, `metrics`, `window.show`, `sessions.disconnect`, `pages.close`,
`pages.watch`, `pages.takeOver`, `pages.giveBack`, `pages.screenshot`,
`pages.inspect`, `identities.list|create|update|clear|remove`, `cookies.list`
(names only, always), `login.open|list|resolve`, `open`, `quit`.

## Error codes

`NO_PAGE`, `HUMAN_IN_CONTROL`, `DIALOG_OPEN`, `NO_DIALOG`, `STALE_UID`,
`NOT_VISIBLE`, `NOT_EDITABLE`, `NO_SUCH_OPTION`, `CREDENTIALS_HUMAN_ONLY`,
`SCRIPT_ERROR`, `PAGE_CHANGED`, `PAGE_UNAVAILABLE`, `INVALID_URL`,
`INVALID_PARAMS`, `NO_HISTORY`, `UNKNOWN_IDENTITY`, `IDENTITY_NOT_ALLOWED`,
`NOT_ALLOWED`, `NOT_FOUND`, `TOO_LARGE`, `BUSY`, `UNAVAILABLE`,
`UNKNOWN_METHOD`, `INVALID_REQUEST`, `INTERNAL`. Hello only: `VERSION`,
`NOT_AUTHORIZED`.

## Not in version 1

Chromium and WebKit tabs (Gecko tabs only). Request bodies in the network log.
CPU and network-speed throttling. Performance traces. Per-action grants and an
egress rule (`docs/design/agent-workspace.md` §6). Agent tabs in the person's
own window.
