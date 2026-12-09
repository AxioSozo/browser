/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. https://mozilla.org/MPL/2.0/ */

// Agent workspace transport (contracts/agent-workspace-v1.md §1).
//
// One local listener: a Unix domain socket (mode 0600) where the platform has
// them, otherwise a loopback TCP port that only answers clients presenting the
// token from endpoint.json (written 0600 next to the profile). Framing is one
// UTF-8 JSON object per line in both directions.

const MAX_CLIENT_LINE = 8 * 1024 * 1024;
const WRITE_CHUNK = 32768;
const ABORTED = 0x804b0002; // NS_BINDING_ABORTED
const WOULD_BLOCK = 0x80470007; // NS_BASE_STREAM_WOULD_BLOCK

const encoder = new TextEncoder();

function binaryString(bytes) {
  let out = "";
  for (let at = 0; at < bytes.length; at += 8192) {
    out += String.fromCharCode.apply(null, bytes.subarray(at, at + 8192));
  }
  return out;
}

export class WorkspaceConnection {
  #socket;
  #input;
  #output;
  #pump;
  #decoder = new TextDecoder("utf-8", { fatal: true });
  #pending = "";
  #queue = Promise.resolve();
  #closed = false;
  onMessage = null;
  onClose = null;

  constructor(socket) {
    this.#socket = socket;
    this.#input = socket.openInputStream(0, 0, 0);
    this.#output = socket.openOutputStream(Ci.nsITransport.OPEN_UNBUFFERED, 0, 0)
      .QueryInterface(Ci.nsIAsyncOutputStream);
    this.#pump = Cc["@mozilla.org/network/input-stream-pump;1"].createInstance(Ci.nsIInputStreamPump);
  }

  get closed() { return this.#closed; }

  start() {
    this.#pump.init(this.#input, 0, 0, false);
    this.#pump.asyncRead({
      QueryInterface: ChromeUtils.generateQI(["nsIStreamListener", "nsIRequestObserver"]),
      onStartRequest() {},
      onDataAvailable: (_request, stream, _offset, count) => {
        try {
          const binary = Cc["@mozilla.org/binaryinputstream;1"].createInstance(Ci.nsIBinaryInputStream);
          binary.setInputStream(stream);
          this.#receive(new Uint8Array(binary.readByteArray(count)));
        } catch (error) {
          this.close();
        }
      },
      onStopRequest: () => this.close(),
    });
  }

  #receive(bytes) {
    this.#pending += this.#decoder.decode(bytes, { stream: true });
    for (;;) {
      const end = this.#pending.indexOf("\n");
      if (end < 0) break;
      const line = this.#pending.slice(0, end);
      this.#pending = this.#pending.slice(end + 1);
      if (!line.trim()) continue;
      let message;
      try { message = JSON.parse(line); } catch { this.close(); return; }
      try { this.onMessage?.(message); } catch (error) { console.error("AxioSozo workspace: message handler", error); }
      if (this.#closed) return;
    }
    if (this.#pending.length > MAX_CLIENT_LINE) this.close();
  }

  #writable() {
    return new Promise((resolve, reject) => {
      if (this.#closed) { reject(new Error("closed")); return; }
      this.#output.asyncWait({
        QueryInterface: ChromeUtils.generateQI(["nsIOutputStreamCallback"]),
        onOutputStreamReady: () => resolve(),
      }, 0, 0, Services.tm.currentThread);
    });
  }

  async #write(text) {
    const bytes = encoder.encode(text);
    for (let offset = 0; offset < bytes.length;) {
      if (this.#closed) throw new Error("closed");
      const chunk = bytes.subarray(offset, offset + WRITE_CHUNK);
      try {
        const written = this.#output.write(binaryString(chunk), chunk.length);
        if (written > 0) offset += written; else await this.#writable();
      } catch (error) {
        if (error?.result !== WOULD_BLOCK) throw error;
        await this.#writable();
      }
    }
  }

  // Messages are written in order; a failed write closes the connection.
  send(message) {
    if (this.#closed) return Promise.resolve(false);
    const text = JSON.stringify(message) + "\n";
    this.#queue = this.#queue.then(() => this.#write(text)).then(() => true, () => { this.close(); return false; });
    return this.#queue;
  }

  close() {
    if (this.#closed) return;
    this.#closed = true;
    try { this.#pump.cancel(ABORTED); } catch {}
    try { this.#input.close(); } catch {}
    try { this.#output.close(); } catch {}
    try { this.#socket.close(ABORTED); } catch {}
    const handler = this.onClose;
    this.onClose = null;
    try { handler?.(); } catch (error) { console.error("AxioSozo workspace: close handler", error); }
  }
}

function localFile(path) {
  const file = Cc["@mozilla.org/file/local;1"].createInstance(Ci.nsIFile);
  file.initWithPath(path);
  return file;
}

export const UNIX_PATH_LIMIT = 100; // sun_path is 104 bytes on macOS, 108 on Linux.

export function unixSocketsAvailable() {
  return Services.appinfo.OS !== "WINNT";
}

/**
 * Listener for the workspace endpoint.
 *   new WorkspaceListener({ onConnection(connection) })
 *   listenUnix(path)  → { transport: "unix", path }
 *   listenTcp()       → { transport: "tcp", host: "127.0.0.1", port }
 */
export class WorkspaceListener {
  #server = null;
  #onConnection;
  #connections = new Set();
  #unixPath = null;

  constructor({ onConnection }) { this.#onConnection = onConnection; }

  get listening() { return !!this.#server; }

  #listen(server) {
    server.asyncListen({
      QueryInterface: ChromeUtils.generateQI(["nsIServerSocketListener"]),
      onSocketAccepted: (_server, socket) => {
        let connection;
        try { connection = new WorkspaceConnection(socket); } catch (error) { try { socket.close(ABORTED); } catch {} return; }
        this.#connections.add(connection);
        const closed = () => this.#connections.delete(connection);
        try { this.#onConnection(connection, closed); connection.start(); }
        catch (error) { console.error("AxioSozo workspace: connection", error); connection.close(); closed(); }
      },
      onStopListening: () => { if (this.#server === server) this.#server = null; },
    });
    this.#server = server;
  }

  listenUnix(path) {
    if (this.#server) throw new Error("already listening");
    if (encoder.encode(path).length > UNIX_PATH_LIMIT) throw new Error("socket path too long");
    const file = localFile(path);
    // A stale socket from a previous run of this profile. The profile lock
    // guarantees no other instance of this profile is alive.
    try { if (file.exists()) file.remove(false); } catch {}
    const server = Cc["@mozilla.org/network/server-socket;1"].createInstance(Ci.nsIServerSocket);
    server.initWithFilename(file, 0o600, 16);
    this.#unixPath = path;
    this.#listen(server);
    return { transport: "unix", path };
  }

  listenTcp() {
    if (this.#server) throw new Error("already listening");
    const server = Cc["@mozilla.org/network/server-socket;1"].createInstance(Ci.nsIServerSocket);
    server.init(-1, true, 16); // any free port, loopback only
    this.#listen(server);
    return { transport: "tcp", host: "127.0.0.1", port: server.port };
  }

  close() {
    const server = this.#server;
    this.#server = null;
    try { server?.close(); } catch {}
    for (const connection of [...this.#connections]) connection.close();
    this.#connections.clear();
    if (this.#unixPath) {
      try { const file = localFile(this.#unixPath); if (file.exists()) file.remove(false); } catch {}
      this.#unixPath = null;
    }
  }
}
