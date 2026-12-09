// MCP server on stdio. One process serves one agent session; the browser
// keeps the session's tabs and brings them back if this process reconnects.
import { createInterface } from "node:readline";
import { WorkspaceClient, WorkspaceCallError } from "./client.mjs";
import { agentHome } from "./home.mjs";
import { start } from "./launcher.mjs";
import { createTools } from "./tools.mjs";

export const VERSION = "0.1.0";
const MCP_VERSIONS = ["2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS = `This is the AxioSozo agent browser: a real browser shared by several agents and a person.
- You see and drive only the pages you opened (new_page). Read pages with take_snapshot; act on elements by uid.
- Every page belongs to an identity, a separate cookie jar with its own sign-ins. list_identities shows the ones you may use; new_page({identity}) picks one, new_page({isolatedContext}) gives a throwaway jar.
- When a site needs the person's own sign-in (password, passkey, one-time code), do not type it. Call request_human_login, then wait_for_login, then reload.
- A page can answer HUMAN_IN_CONTROL: the person took the tab over. Wait and retry later, or work on another page.
- The browser can restart under you (the person signs in, an update). Your pages come back with the same ids, reloaded; take a new snapshot and go on.
- Close pages you no longer need.`;

/** Keeps one browser session: connects on first use, starts the browser when needed, reconnects and resumes after a drop. */
export class Session {
  #client = null;
  #connecting = null;
  #resume = null;
  #options;
  #notice = null;

  /** Something the agent must know before it goes on, said once with its next tool result. */
  takeNotice() { const notice = this.#notice; this.#notice = null; return notice; }

  constructor(options) { this.#options = options; }

  async #connect() {
    const { home, agent, title, cwd, identity, autoStart, app, mode } = this.#options;
    const hello = { role: "agent", client: { name: "axiosozo-agent", agent, version: VERSION }, title, cwd, identity, resume: this.#resume ?? undefined, pid: process.pid };
    let client;
    try { client = await WorkspaceClient.connect({ home, hello }); }
    catch (error) {
      if (error.code !== "NOT_RUNNING" || autoStart === false) throw error;
      await start({ home, app, mode });
      client = await WorkspaceClient.connect({ home, hello });
    }
    this.#resume = client.welcome.resume;
    if (client.welcome.reopened && client.welcome.pages) {
      this.#notice = "Note: the agent browser was restarted. Your pages were reopened with the same ids and reloaded; what was typed into them is gone. Take a new snapshot before acting.";
    }
    client.onClose = () => { if (this.#client === client) this.#client = null; };
    this.#client = client;
    return client;
  }

  async client() {
    if (this.#client && !this.#client.closed) return this.#client;
    this.#connecting ??= this.#connect().finally(() => { this.#connecting = null; });
    return this.#connecting;
  }

  async call(method, params) {
    const client = await this.client();
    try { return await client.call(method, params); }
    catch (error) {
      // The browser went away before it answered. Reading is safe to ask again; acting is not.
      if (error.code === "DISCONNECTED" && /^(pages\.list|page\.(snapshot|screenshot|console|network|styles)|identities\.list|cookies\.list|login\.(wait|status))/.test(method)) {
        return (await this.client()).call(method, params);
      }
      if (error.code === "DISCONNECTED") error.message = "the agent browser went away before it answered, so this action may or may not have happened. It comes back with your pages reopened; call list_pages, take a new snapshot and check before repeating.";
      throw error;
    }
  }

  close() { this.#client?.close(); }
}

export function parseMcpOptions(argv, env = process.env) {
  const options = { home: agentHome(env), agent: env.AXIOSOZO_AGENT_NAME || "agent", cwd: process.cwd(), autoStart: true, screenshotFormat: "png" };
  for (let index = 0; index < argv.length; index++) {
    const [flag, inline] = argv[index].split(/=(.*)/s, 2);
    const value = () => inline ?? argv[++index];
    if (flag === "--home") options.home = value();
    else if (flag === "--agent") options.agent = value();
    else if (flag === "--title") options.title = value();
    else if (flag === "--identity") options.identity = value();
    else if (flag === "--isolated") options.isolated = inline === undefined ? true : inline !== "false";
    else if (flag === "--no-start") options.autoStart = false;
    else if (flag === "--app") options.app = value();
    else if (flag === "--window") options.mode = "window";
    else if (flag === "--headless") options.mode = "headless";
    else if (flag === "--screenshotFormat" || flag === "--screenshot-format") options.screenshotFormat = value();
    else if (flag === "--screenshotMaxWidth" || flag === "--screenshot-max-width") options.screenshotMaxWidth = Number(value());
    // Flags of chrome-devtools-mcp that have no meaning here are accepted, so its launch lines keep working.
    else if (["--browserUrl", "--browser-url", "--usageStatistics", "--performanceCrux", "--channel", "--logFile", "--viewport", "--wsEndpoint", "--executablePath", "--userDataDir"].includes(flag)) value();
    else if (["--headless=new", "--isolated=true"].includes(argv[index])) continue;
    else throw new Error(`unknown option ${argv[index]}`);
  }
  if (!["png", "jpeg", "webp"].includes(options.screenshotFormat)) throw new Error("--screenshotFormat must be png, jpeg or webp");
  return options;
}

export function serveMcp({ input = process.stdin, output = process.stdout, options, session = new Session(options) }) {
  const tools = createTools({ call: (method, params) => session.call(method, params), cwd: options.cwd, options });
  const send = message => output.write(JSON.stringify(message) + "\n");
  const reply = (id, result) => send({ jsonrpc: "2.0", id, result });
  const error = (id, code, message) => send({ jsonrpc: "2.0", id, error: { code, message } });
  let agentSet = false;

  const handle = async message => {
    if (!message || message.jsonrpc !== "2.0" || typeof message.method !== "string") {
      if (message?.id !== undefined && message?.method === undefined) return; // a response to us; we send no requests
      return error(message?.id ?? null, -32600, "invalid request");
    }
    const { id, method, params } = message;
    const notification = id === undefined;
    if (method === "initialize") {
      const wanted = params?.protocolVersion;
      // The client's own name labels the session for the person, unless --agent named it.
      if (!agentSet && params?.clientInfo?.name && options.agent === "agent") { options.agent = String(params.clientInfo.name).slice(0, 40); agentSet = true; }
      return reply(id, { protocolVersion: MCP_VERSIONS.includes(wanted) ? wanted : MCP_VERSIONS[0], capabilities: { tools: {} },
        serverInfo: { name: "axiosozo-agent", title: "AxioSozo agent browser", version: VERSION }, instructions: INSTRUCTIONS });
    }
    if (method === "ping") return reply(id, {});
    if (method === "tools/list") return reply(id, { tools: tools.list });
    if (method === "tools/call") {
      const name = params?.name;
      if (typeof name !== "string") return error(id, -32602, "tool name is required");
      let result;
      try { result = await tools.run(name, params.arguments ?? {}); }
      catch (failure) {
        const code = failure instanceof WorkspaceCallError ? failure.code : "ERROR";
        result = { isError: true, content: [{ type: "text", text: `${code}: ${failure.message}` }] };
      }
      const notice = session.takeNotice?.();
      if (notice && Array.isArray(result?.content)) result.content.push({ type: "text", text: notice });
      return reply(id, result);
    }
    if (method === "resources/list") return reply(id, { resources: [] });
    if (method === "prompts/list") return reply(id, { prompts: [] });
    if (notification) return undefined;
    return error(id, -32601, `method not found: ${method}`);
  };

  const lines = createInterface({ input, crlfDelay: Infinity });
  let active = 0, ended = false;
  const finished = new Promise(resolve => {
    const maybeDone = () => { if (ended && active === 0) { session.close(); resolve(); } };
    lines.on("line", line => {
      if (!line.trim()) return;
      let message;
      try { message = JSON.parse(line); } catch { error(null, -32700, "parse error"); return; }
      active++;
      handle(message).catch(failure => { if (message?.id !== undefined) error(message.id, -32603, String(failure?.message ?? failure)); })
        .finally(() => { active--; maybeDone(); });
    });
    lines.on("close", () => { ended = true; maybeDone(); });
  });
  return { finished, session };
}
