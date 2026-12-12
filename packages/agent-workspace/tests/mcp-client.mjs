// A minimal MCP client over a child process's stdio, for tests.
import { spawn } from "node:child_process";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";

export const BIN = fileURLToPath(new URL("../bin/axiosozo-agent.mjs", import.meta.url));

export class McpClient {
  #child;
  #pending = new Map();
  #next = 1;
  stderr = "";

  static async start(args = [], { cwd = process.cwd(), env = process.env, name = "e2e" } = {}) {
    const client = new McpClient();
    client.#child = spawn(process.execPath, [BIN, "mcp", ...args], { cwd, env, stdio: ["pipe", "pipe", "pipe"] });
    client.#child.stderr.on("data", chunk => { client.stderr += chunk; });
    createInterface({ input: client.#child.stdout }).on("line", line => {
      let message;
      try { message = JSON.parse(line); } catch { return; }
      const waiter = client.#pending.get(message.id);
      if (!waiter) return;
      client.#pending.delete(message.id);
      if (message.error) waiter.reject(Object.assign(new Error(message.error.message), { rpc: message.error }));
      else waiter.resolve(message.result);
    });
    client.exited = new Promise(resolve => client.#child.once("exit", resolve));
    client.#child.once("exit", code => {
      for (const waiter of client.#pending.values()) waiter.reject(new Error(`the MCP server exited (${code}): ${client.stderr.slice(-400)}`));
      client.#pending.clear();
    });
    client.info = await client.request("initialize", { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name, version: "0" } });
    client.notify("notifications/initialized");
    return client;
  }

  request(method, params) {
    const id = this.#next++;
    return new Promise((resolve, reject) => {
      this.#pending.set(id, { resolve, reject });
      this.#child.stdin.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
    });
  }

  notify(method, params) { this.#child.stdin.write(JSON.stringify({ jsonrpc: "2.0", method, params }) + "\n"); }

  /** Calls a tool. → { text, images, isError, raw } */
  async tool(name, args = {}) {
    const raw = await this.request("tools/call", { name, arguments: args });
    return { raw, isError: raw.isError === true, text: raw.content.filter(item => item.type === "text").map(item => item.text).join("\n"),
      images: raw.content.filter(item => item.type === "image") };
  }

  async close() {
    this.#child.stdin.end();
    const timer = setTimeout(() => this.#child.kill(), 3000);
    await this.exited;
    clearTimeout(timer);
  }
}

/** The uid of the first snapshot line with this role and a name that contains `name`. */
export function uidOf(snapshot, role, name) {
  for (const line of snapshot.split("\n")) {
    const match = /^\s*uid=(\S+) (\S+)(?: "((?:[^"\\]|\\.)*)")?/.exec(line);
    if (match && (!role || match[2] === role) && (name === undefined || (match[3] ?? "").includes(name))) return match[1];
  }
  throw new Error(`no ${role ?? "element"} ${JSON.stringify(name)} in snapshot:\n${snapshot}`);
}
