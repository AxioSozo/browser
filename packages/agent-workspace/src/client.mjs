// Client of the agent workspace endpoint (contracts/agent-workspace-v1.md):
// newline-delimited JSON over a Unix socket, or loopback TCP with a token.
import { connect } from "node:net";
import { readEndpoint } from "./home.mjs";

export const PROTOCOL_VERSION = 1;
const MAX_LINE = 64 * 1024 * 1024;

export class WorkspaceCallError extends Error {
  constructor(code, message, data) { super(message || code); this.code = code; this.data = data; }
}

export class WorkspaceClient {
  #socket = null;
  #buffer = "";
  #pending = new Map();
  #nextId = 1;
  #welcome = null;
  #onWelcome = null;
  #closed = false;
  onClose = null;

  get welcome() { return this.#welcome; }
  get closed() { return this.#closed; }

  /** Connects and says hello. `hello` carries role ("agent" | "admin"), client, resume, title, cwd, identity. */
  static async connect({ home, endpoint = readEndpoint(home), hello, timeoutMs = 10000 } = {}) {
    if (!endpoint) throw new WorkspaceCallError("NOT_RUNNING", "the agent browser is not running (no endpoint file); start it with: axiosozo-agent start");
    const client = new WorkspaceClient();
    await client.#open(endpoint, hello ?? {}, timeoutMs);
    return client;
  }

  #open(endpoint, hello, timeoutMs) {
    return new Promise((resolve, reject) => {
      const socket = endpoint.transport === "unix" ? connect({ path: endpoint.path }) : connect({ host: endpoint.host, port: endpoint.port });
      this.#socket = socket;
      const timer = setTimeout(() => { socket.destroy(); reject(new WorkspaceCallError("NOT_RUNNING", "the agent browser did not answer")); }, timeoutMs);
      socket.setEncoding("utf8");
      socket.setNoDelay?.(true);
      // Also after the hello: a browser that is killed resets the connection, and "close" then does the rest.
      socket.on("error", error => {
        clearTimeout(timer);
        reject(new WorkspaceCallError("NOT_RUNNING", `cannot reach the agent browser (${error.code ?? error.message}); start it with: axiosozo-agent start`));
      });
      socket.once("connect", () => {
        socket.write(JSON.stringify({ v: PROTOCOL_VERSION, type: "hello", token: endpoint.token, ...hello }) + "\n");
      });
      this.#onWelcome = message => {
        clearTimeout(timer);
        if (message.type === "welcome") { this.#welcome = message; resolve(this); }
        else { socket.destroy(); reject(new WorkspaceCallError(message.code ?? "REFUSED", message.message ?? "the agent browser refused the connection")); }
      };
      socket.on("data", chunk => this.#data(chunk));
      socket.on("close", () => {
        this.#closed = true;
        clearTimeout(timer);
        // Closed before the welcome (a browser that is going away accepts and drops): the connect must not wait forever.
        if (this.#onWelcome) { this.#onWelcome = null; reject(new WorkspaceCallError("NOT_RUNNING", "the agent browser closed the connection")); }
        for (const { reject: fail } of this.#pending.values()) fail(new WorkspaceCallError("DISCONNECTED", "the connection to the agent browser closed"));
        this.#pending.clear();
        this.onClose?.();
      });
    });
  }

  #data(chunk) {
    this.#buffer += chunk;
    if (this.#buffer.length > MAX_LINE) { this.#socket.destroy(); return; }
    let end;
    while ((end = this.#buffer.indexOf("\n")) >= 0) {
      const line = this.#buffer.slice(0, end);
      this.#buffer = this.#buffer.slice(end + 1);
      if (!line.trim()) continue;
      let message;
      try { message = JSON.parse(line); } catch { this.#socket.destroy(); return; }
      if (this.#onWelcome && (message.type === "welcome" || message.type === "refused")) {
        const done = this.#onWelcome;
        this.#onWelcome = null;
        done(message);
        continue;
      }
      const waiter = this.#pending.get(message.id);
      if (!waiter) continue;
      this.#pending.delete(message.id);
      if (message.error) waiter.reject(new WorkspaceCallError(message.error.code, message.error.message, message.error.data));
      else waiter.resolve(message.result);
    }
  }

  call(method, params = {}) {
    if (this.#closed) return Promise.reject(new WorkspaceCallError("DISCONNECTED", "the connection to the agent browser closed"));
    const id = this.#nextId++;
    return new Promise((resolve, reject) => {
      this.#pending.set(id, { resolve, reject });
      this.#socket.write(JSON.stringify({ v: PROTOCOL_VERSION, id, method, params }) + "\n");
    });
  }

  close() {
    this.#closed = true;
    this.#socket?.end();
    this.#socket?.destroy();
  }
}
