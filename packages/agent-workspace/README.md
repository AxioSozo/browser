# @axiosozo/agent-workspace

The outside half of the AxioSozo agent browser: the MCP server agents launch,
the launcher, and the `axiosozo-agent` command. Node 20 or later, no
dependencies. The inside half lives in `apps/browser/chrome/workspace/`.

- What it is and how to use it: `docs/AGENT_WORKSPACE.md`
- The protocol between the two halves: `contracts/agent-workspace-v1.md`

```sh
node bin/axiosozo-agent.mjs help
node bin/axiosozo-agent.mjs setup --app /path/to/AxioSozo.app
node bin/axiosozo-agent.mjs mcp-config
```

| File | What it does |
| --- | --- |
| `src/home.mjs` | the agent home: profile, role file, preferences written on every start (proxy included), holds |
| `src/launcher.mjs` | finds the browser, starts it (no window by default), stops it; one starter at a time; the sign-in window |
| `src/service.mjs` | the keeper (`run`) that keeps the browser running, and its launchd / systemd registration |
| `src/sites.mjs` | the sites the person signs in to, and the check that says whether a sign-in still holds |
| `src/client.mjs` | client of the browser's local endpoint (Unix socket, or loopback TCP with a token) |
| `src/tools.mjs` | the MCP tools: names and arguments of chrome-devtools-mcp 1.12, plus identities, cookies and sign-in |
| `src/mcp.mjs` | MCP over stdio; one process is one agent session, reconnects and resumes |
| `src/cli.mjs` | the person's commands |
| `src/install.mjs` | `install-app`: a self-contained copy of a build on the machine's own disk, swapped in while agents keep their tabs |
| `src/overlay.mjs` | loads the workspace into a stock Zen/Gecko 160 for testing and CI |

## Tests

```sh
npm test                                   # no browser: tools, MCP server over a fake endpoint, home, proxy, holds, sign-in check, overlay, install-app
node tests/e2e.mjs --app <browser>         # 36 checks against a real browser and a loopback fixture server
node tests/keeper.mjs --app <browser>      # the keeper: a killed browser, stop and start, the sign-in window
node tests/e2e.mjs --app <browser> --mode window --transport tcp --out result.json
```

`tests/pinned-tools.json` is the tool list of chrome-devtools-mcp 1.12.0 (names,
argument names, required arguments). Both suites fail when a pinned tool or
argument is missing here. CI runs all three on Linux and Windows with stock Zen:
`.github/workflows/agent-workspace.yml`.
