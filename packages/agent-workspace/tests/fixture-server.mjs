// Pages for the end-to-end run. Served from loopback; nothing here leaves the machine.
import { createServer, request as httpRequest } from "node:http";

const PAGES = {
  "/": `<!doctype html><title>Fixture home</title><h1>Agent fixture</h1>
<p id="status">ready</p>
<a href="/form">Go to form</a> <a href="/popup" target="_blank">Open popup</a>
<button id="count" onclick="this.textContent = 'Clicked ' + (++window.n)">Click me</button>
<button id="dbl" ondblclick="this.textContent = 'Double'">Double click me</button>
<button id="later" onclick="setTimeout(() => document.getElementById('status').textContent = 'arrived later', 400)">Later</button>
<button id="hoverme" onmouseover="this.textContent = 'Hovered'">Hover me</button>
<button id="alert" onclick="alert('hello from alert'); document.getElementById('status').textContent = 'alert closed'">Alert</button>
<button id="confirm" onclick="document.getElementById('status').textContent = 'confirm ' + confirm('really?')">Confirm</button>
<button id="prompt" onclick="document.getElementById('status').textContent = 'prompt ' + prompt('name?', 'x')">Prompt</button>
<button id="log" onclick="console.log('fixture log', 1); console.warn('fixture warn'); console.error('fixture error')">Log</button>
<button id="throw" onclick="setTimeout(() => { throw new Error('fixture uncaught') })">Throw</button>
<button id="fetch" onclick="fetch('/api/data?x=1', {headers: {authorization: 'Bearer secret-token'}}).then(r => r.json()).then(j => document.getElementById('status').textContent = 'api ' + j.answer)">Fetch</button>
<div id="focus-state"></div>
<script>window.n = 0;
document.addEventListener('visibilitychange', () => window.vis = document.visibilityState);
setInterval(() => { document.getElementById('focus-state').textContent = 'focus:' + document.hasFocus() + ' vis:' + document.visibilityState }, 100);</script>`,

  "/form": `<!doctype html><title>Fixture form</title><h1>Form</h1>
<form action="/submitted" method="get">
<label>Name <input name="name" id="name"></label>
<label>Email <input name="email" type="email"></label>
<label>Password <input name="password" type="password" autocomplete="current-password"></label>
<label>Code <input name="otp" autocomplete="one-time-code"></label>
<label>Notes <textarea name="notes"></textarea></label>
<label>Colour <select name="colour"><option value="r">Red</option><option value="g">Green</option><option value="b">Blue</option></select></label>
<label><input type="checkbox" name="agree"> I agree</label>
<label><input type="radio" name="size" value="s"> Small</label>
<label><input type="radio" name="size" value="l"> Large</label>
<label>File <input type="file" name="file" id="file" onchange="document.getElementById('picked').textContent = [...this.files].map(f => f.name + ':' + f.size).join(',')"></label>
<span id="picked"></span>
<div contenteditable="true" role="textbox" aria-label="Rich" id="rich"></div>
<input id="keys" aria-label="Keys" onkeydown="document.getElementById('keylog').textContent += (event.ctrlKey ? 'C-' : '') + (event.shiftKey ? 'S-' : '') + event.key + (event.isTrusted ? '' : '!untrusted') + ' '">
<span id="keylog"></span>
<button type="submit">Send</button>
</form>`,

  "/frames": `<!doctype html><title>Fixture frames</title><h1>Outer</h1>
<iframe src="/inner" title="Inner frame" width="400" height="200"></iframe>
<iframe src="http://localhost:PORT/inner?cross=1" title="Cross frame" width="400" height="200"></iframe>`,
  "/inner": `<!doctype html><title>Inner</title><p>inner text</p><button onclick="this.textContent = 'Inner clicked'">Inner button</button><input aria-label="Inner input">`,

  "/popup": `<!doctype html><title>Fixture popup</title><h1>Popup page</h1>`,
  "/slow": null,
  "/drag": `<!doctype html><title>Fixture drag</title>
<div id="src" draggable="true" role="button" aria-label="Drag source" style="width:80px;height:40px;background:#ccd" ondragstart="event.dataTransfer.setData('text/plain', 'payload')">drag</div>
<div style="height:60px"></div>
<div id="dst" role="button" aria-label="Drop target" style="width:200px;height:80px;background:#dcc" ondragover="event.preventDefault()" ondrop="event.preventDefault(); this.textContent = 'dropped ' + event.dataTransfer.getData('text/plain')">drop here</div>`,
  "/tall": `<!doctype html><title>Fixture tall</title><style>body{margin:0}div{height:900px}</style><div style="background:#fdd">one</div><div style="background:#dfd">two</div><div style="background:#ddf">three</div><button id="bottom" onclick="this.textContent='Bottom clicked'">Bottom</button>`,
  "/anim": `<!doctype html><title>Fixture anim</title><p id="frames">0</p><p id="timers">0</p>
<script>let f = 0, t = 0; const loop = () => { document.getElementById('frames').textContent = ++f; requestAnimationFrame(loop) }; requestAnimationFrame(loop);
setInterval(() => document.getElementById('timers').textContent = ++t, 20);</script>`,
  "/beforeunload": `<!doctype html><title>Fixture beforeunload</title><input aria-label="Dirty"><script>addEventListener('beforeunload', event => { event.preventDefault(); event.returnValue = 'x' })</script>`,
  "/whoami": null,
  "/login": null,
};

/**
 * A forward proxy that sends every plain-HTTP request to the fixture server, whatever the host:
 * a name only the proxy can resolve, like a site the machine's hosts file blocks.
 */
export async function startProxy(fixturePort) {
  const seen = [];
  const server = createServer((request, response) => {
    let target;
    try { target = new URL(request.url); } catch { response.writeHead(400).end(); return; }
    seen.push(target.host);
    const upstream = httpRequest({ host: "127.0.0.1", port: fixturePort, method: request.method, path: target.pathname + target.search,
      headers: { ...request.headers, "x-via-proxy": "yes" } }, answer => { response.writeHead(answer.statusCode, answer.headers); answer.pipe(response); });
    upstream.on("error", () => { response.writeHead(502).end(); });
    request.pipe(upstream);
  });
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  return { port: server.address().port, seen, close: () => new Promise(resolve => { server.closeAllConnections?.(); server.close(resolve); }) };
}

export async function startFixture() {
  const state = { requests: [] };
  const server = createServer((request, response) => {
    const url = new URL(request.url, "http://x");
    state.requests.push({ path: url.pathname, headers: request.headers });
    const send = (status, body, headers = {}) => { response.writeHead(status, { "content-type": "text/html; charset=utf-8", "cache-control": "no-store", ...headers }); response.end(body); };
    const cookies = Object.fromEntries((request.headers.cookie ?? "").split(/;\s*/).filter(Boolean).map(pair => pair.split("=")));
    if (url.pathname === "/slow") { setTimeout(() => send(200, "<!doctype html><title>Slow</title><p>slow done"), Number(url.searchParams.get("ms") ?? 3000)); return; }
    if (url.pathname === "/api/data") { send(200, JSON.stringify({ answer: 42, echo: request.headers["x-extra"] ?? null }), { "content-type": "application/json" }); return; }
    if (url.pathname === "/login") {
      send(200, `<!doctype html><title>Signed in</title><p>signed in as ${url.searchParams.get("user") ?? "nobody"}`,
        { "set-cookie": [`session=${url.searchParams.get("user") ?? "nobody"}-secret; Path=/; HttpOnly`, "theme=dark; Path=/"] });
      return;
    }
    if (url.pathname === "/whoami") { send(200, `<!doctype html><title>Who</title><p id="who">user:${cookies.session ?? "none"}</p><p>theme:${cookies.theme ?? "none"}</p>`); return; }
    if (url.pathname === "/submitted") { send(200, `<!doctype html><title>Submitted</title><p id="q">${url.search.replace(/</g, "&lt;")}</p>`); return; }
    if (url.pathname === "/via") { send(200, `<!doctype html><title>Via</title><p id="via">proxy:${request.headers["x-via-proxy"] ?? "no"}</p>`); return; }
    if (url.pathname === "/ua") { send(200, `<!doctype html><title>UA</title><p id="ua">${request.headers["user-agent"]}</p><p id="extra">${request.headers["x-extra"] ?? "none"}</p>`); return; }
    const page = PAGES[url.pathname];
    if (typeof page === "string") { send(200, page.replaceAll("PORT", String(server.address().port))); return; }
    send(404, "<!doctype html><title>Not found</title>not found");
  });
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  return { port, origin: `http://127.0.0.1:${port}`, other: `http://localhost:${port}`, state, close: () => new Promise(resolve => { server.closeAllConnections?.(); server.close(resolve); }) };
}

if (process.argv[1] && import.meta.url.endsWith(process.argv[1].split(/[\\/]/).pop())) {
  const fixture = await startFixture();
  console.log(fixture.origin);
}
