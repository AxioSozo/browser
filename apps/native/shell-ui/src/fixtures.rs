//! Local fixture pages: a loopback HTTP server for names under `.localhost`, so the window
//! never loads a live site. The address bar's search provider points here too
//! (`search.localhost`), and on macOS the WebKit host runs its strict sandbox with only this
//! port open, so a typed outside address fails closed instead of reaching the network.
//!
//! `whoami.localhost` is the engine diagnostic: the server names the engine from the request's
//! own headers (User-Agent, Sec-CH-UA), the page adds what its script sees, and every request
//! is kept (`requests()`, and a log file when one is set) for checks that do not trust the
//! shell's own record of which engine a tab runs in.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Mutex;
use std::thread;

/// One request the server answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub host: String,
    pub path: String,
    pub user_agent: String,
    /// `Sec-CH-UA` (Chromium sends it; WebKit does not).
    pub ch_ua: String,
}

static REQUESTS: Mutex<Vec<Request>> = Mutex::new(Vec::new());
static LOG: Mutex<Option<PathBuf>> = Mutex::new(None);

// The Mac lab must be able to cancel a real, outstanding navigation. Arm a
// single response after starting the in-process loopback fixture server.
#[cfg(test)]
pub mod delayed {
    use std::sync::{Mutex, mpsc};
    use std::time::Duration;

    pub const URL: &str = "http://wait.localhost:18080/fixture.html";
    static NEXT: Mutex<Option<(mpsc::Receiver<()>, mpsc::Sender<()>)>> = Mutex::new(None);

    pub fn hold() -> (mpsc::Sender<()>, mpsc::Receiver<()>) {
        let (release, wait) = mpsc::channel();
        let (finish, done) = mpsc::channel();
        let mut next = NEXT.lock().unwrap();
        assert!(next.is_none());
        *next = Some((wait, finish));
        (release, done)
    }

    pub(super) fn take() -> Option<impl FnOnce() -> Option<mpsc::Sender<()>>> {
        let (wait, finish) = NEXT.lock().unwrap().take()?;
        Some(move || {
            wait.recv_timeout(Duration::from_secs(30)).ok()?;
            Some(finish)
        })
    }
}

/// Every request answered so far (the newest last; at most 1000 kept).
pub fn requests() -> Vec<Request> {
    REQUESTS.lock().unwrap().clone()
}

/// Also append each request to `path` (one JSON object per line).
pub fn log_to(path: PathBuf) {
    *LOG.lock().unwrap() = Some(path);
}

/// The engine a request came from, by its own headers: Chromium sends `Chrome/` in its
/// User-Agent and a Sec-CH-UA header; WebKit (Safari's) has `AppleWebKit/` and neither.
pub fn engine_of(user_agent: &str, ch_ua: &str) -> &'static str {
    if user_agent.contains("Chrome/") || ch_ua.contains("Chromium") {
        "chromium"
    } else if user_agent.contains("AppleWebKit/") {
        "webkit"
    } else if user_agent.contains("Gecko/") {
        "gecko"
    } else {
        "unknown"
    }
}

fn record(r: Request) {
    if let Some(path) = LOG.lock().unwrap().as_ref() {
        let line = format!(
            "{{\"host\":{:?},\"path\":{:?},\"engine\":{:?},\"user_agent\":{:?},\"sec_ch_ua\":{:?}}}\n",
            r.host,
            r.path,
            engine_of(&r.user_agent, &r.ch_ua),
            r.user_agent,
            r.ch_ua
        );
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = f.write_all(line.as_bytes());
        }
    }
    let mut all = REQUESTS.lock().unwrap();
    if all.len() >= 1000 {
        all.remove(0);
    }
    all.push(r);
}

/// (host label, title, accent colour, body)
pub const PAGES: &[(&str, &str, &str, &str)] = &[
    ("alice", "Garden notes", "#5b8a72", "Tomatoes went in on Tuesday. The basil needs more sun; move it to the south bed."),
    ("bob", "Recipe: lemon pasta", "#c2954a", "Zest two lemons, warm the butter slowly, keep a cup of pasta water. Pepper at the end."),
    ("carol", "Trail map", "#4a73a8", "The ridge loop is 11 km. Water at the second hut. Start before nine to avoid the heat."),
    ("dave", "Reading list", "#8a5b8a", "Three books for winter, one of them short. Notes go in the margin, never on the phone."),
    ("erin", "Weather fixture", "#6b7a8f", "A recorded forecast: 7 degrees, light wind from the west, clearing by the afternoon."),
];

pub struct Fixtures {
    pub port: u16,
}

impl Fixtures {
    /// Starts the server on 127.0.0.1 (a free port) for the life of the process.
    pub fn start() -> std::io::Result<Fixtures> {
        Self::start_on(0)
    }

    /// The same on `port` (0: a free one).
    pub fn start_on(port: u16) -> std::io::Result<Fixtures> {
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        let port = listener.local_addr()?.port();
        thread::Builder::new().name("fixtures".into()).spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = thread::Builder::new().name("fixture".into()).spawn(move || serve(stream));
            }
        })?;
        Ok(Fixtures { port })
    }

    pub fn url(&self, label: &str) -> String {
        format!("http://{label}.localhost:{}/", self.port)
    }

    /// The search template for the address bar (`{query}` filled in by native-shell).
    pub fn search_template(&self) -> String {
        format!("http://search.localhost:{}/?q={{query}}", self.port)
    }
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn decode_query(q: &str) -> String {
    let mut out = Vec::new();
    let bytes = q.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                if let Ok(v) = u8::from_str_radix(&q[i + 1..i + 3], 16) {
                    out.push(v);
                    i += 2;
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `whoami.localhost`: which engine asked, from its headers (the title starts
/// `whoami <engine>`), and what the page's script sees (`· js <engine>` added to the title):
/// Client hints may be absent. Match Chrome before AppleWebKit and distinguish
/// the Gecko/ product token from the compatibility phrase "like Gecko".
fn whoami(user_agent: &str, ch_ua: &str) -> (u16, String, String) {
    let engine = engine_of(user_agent, ch_ua);
    let title = format!("whoami {engine}");
    let html = format!(
        "<!doctype html><meta charset=utf-8><title>{t}</title>\
         <style>body{{font:15px/1.6 -apple-system,system-ui,sans-serif;margin:32px;color:#24292f;background:#fbfbfa}}\
         code{{font:13px ui-monospace,monospace;word-break:break-all}}</style>\
         <h1>Engine: {engine}</h1><p>From this request's headers.</p>\
         <p>User-Agent: <code>{ua}</code></p><p>Sec-CH-UA: <code>{ch}</code></p><p id=js></p>\
         <script>const ua=navigator.userAgent;\
         const k=navigator.userAgentData||ua.includes('Chrome/')?'chromium':\
         ua.includes('AppleWebKit/')?'webkit':ua.includes('Gecko/')?'gecko':'unknown';\
         document.getElementById('js').textContent='The page script sees: '+k;document.title+=' · js '+k</script>",
        t = escape(&title),
        ua = escape(user_agent),
        ch = if ch_ua.is_empty() { "(none)".to_owned() } else { escape(ch_ua) },
    );
    (200, title, html)
}

/// The page for `host` and `path`: (status, title, html).
pub fn page(host: &str, path: &str, port: u16) -> (u16, String, String) {
    let label = host.split('.').next().unwrap_or("");
    #[cfg(all(test, feature = "offline-gecko-reopen", target_os = "macos", debug_assertions))]
    if port == 18080 && host == "127.0.0.1:18080" && path == "/engine-storage.html" {
        return (200, String::new(), include_str!("../../../../tools/gecko-live-fixture/engine-storage.html").into());
    }
    #[cfg(test)]
    if port == 18080 && matches!(host, "one.localhost:18080" | "two.localhost:18080") {
        let body = match path {
            "/zoom.html" => Some(include_str!("../../../../tools/gecko-live-fixture/zoom.html")),
            "/ime.html" => Some(include_str!("../../../../tools/gecko-live-fixture/ime.html")),
            _ => None,
        };
        if let Some(body) = body {
            return (200, String::new(), body.into());
        }
    }
    #[cfg(test)]
    if port == 18080 && host == "one.localhost:18080" && path == "/nested.html" {
        return (200, String::new(), include_str!("../../../../tools/gecko-live-fixture/nested.html").into());
    }
    #[cfg(test)]
    if (label == "motion" && matches!(path, "/fixture.html" | "/fixture.html?p=B"))
        || (host == "127.0.0.1:18080" && path == "/engine-switch.html")
        || (port == 18080 && host == "one.localhost:18080" && path == "/fixture.html?p=B")
        || (path == "/fixture.html" && port == 18080 && matches!(host,
            "one.localhost:18080" | "two.localhost:18080" | "three.localhost:18080" |
            "four.localhost:18080" | "five.localhost:18080" | "six.localhost:18080" | "wait.localhost:18080")) {
        return (200, String::new(), include_str!("../../../../tools/gecko-live-fixture/fixture.html").into());
    }
    let links: String = PAGES
        .iter()
        .map(|(l, t, _, _)| format!("<a href=\"http://{l}.localhost:{port}/\">{}</a>", escape(t)))
        .collect::<Vec<_>>()
        .join(" · ");
    let (status, title, accent, body) = if label == "search" {
        let q = path.split_once("q=").map(|(_, q)| decode_query(q.split('&').next().unwrap_or(""))).unwrap_or_default();
        (200, format!("Search: {q}"), "#6b7a8f".to_owned(), format!("Local search fixture. No results leave this machine for “{}”.", escape(&q)))
    } else if let Some((_, t, a, b)) = PAGES.iter().find(|(l, ..)| *l == label) {
        (200, t.to_string(), a.to_string(), escape(b))
    } else {
        (404, "Not a fixture".to_owned(), "#999999".to_owned(), "Only fixture pages are served here.".to_owned())
    };
    let html = format!(
        "<!doctype html><meta charset=utf-8><title>{t}</title>\
         <style>body{{font:16px/1.6 -apple-system,system-ui,sans-serif;margin:0;color:#24292f;background:#fbfbfa}}\
         header{{background:{accent};height:96px}}main{{max-width:640px;margin:32px auto;padding:0 24px}}\
         h1{{font-weight:600;font-size:28px;margin:0 0 16px}}nav{{margin-top:40px;font-size:14px;color:#57606a}}\
         a{{color:{accent}}}input{{font:inherit;padding:8px;width:100%;box-sizing:border-box;margin-top:24px}}</style>\
         <header></header><main><h1>{t}</h1><p>{body}</p>\
         <input id=probe placeholder='A field on the page (keys typed here are the page’s)'>\
         <nav>{links}</nav></main>\
         <input id=t aria-label='Typed' style='position:absolute;left:24px;top:24px;width:220px;margin:0'>\
         <input id=pw type=password aria-label='Password (made-up)' style='position:absolute;left:264px;top:24px;width:220px;margin:0'>\
         <div id=drag aria-label='Drag from here' style='position:absolute;left:24px;top:70px;width:220px;height:60px;background:#ddd'></div>\
         <div style='height:1600px'></div>\
         <script>const T=document.getElementById('t');let D=0,R=0;\
         const S=()=>{{if(T.value||scrollY>0||R)document.title='typed: '+T.value+(scrollY>0?' · scrolled':'')+(R?' · released':'')}};\
         T.oninput=S;addEventListener('scroll',S,{{passive:true}});\
         document.getElementById('drag').onmousedown=()=>{{D=1}};addEventListener('mouseup',()=>{{if(D){{D=0;R=1;S()}}}})</script>",
        t = escape(&title),
    );
    let mut html = html;
    if path.contains("probe=1") {
        html.push_str(PROBE);
    }
    (status, title, html)
}

/// With `?probe=1` (the on-screen repro, `tests/onscreen_tabs_mac.sh`): the page puts in its
/// title how long the selection is, where the page field and the first paragraph are, the
/// scroll position, the viewport height and whether the field has focus, on every change.
/// Off by default, so the ordinary checks read their own titles.
const PROBE: &str = "<script>{const P=document.querySelector('main p'),F=document.getElementById('probe');\
const Q=()=>{const s=getSelection().toString().length,f=F.getBoundingClientRect(),p=P.getBoundingClientRect();\
document.title=`probe sel:${s} field:${Math.round(f.top)},${Math.round(f.height)} p:${Math.round(p.left)},${Math.round(p.top)},${Math.round(p.width)} y:${Math.round(scrollY)} vh:${innerHeight} ff:${document.activeElement===F?1:0}`};\
document.addEventListener('selectionchange',Q);addEventListener('scroll',Q,{passive:true});addEventListener('resize',Q);\
F.addEventListener('focus',Q);F.addEventListener('blur',Q);Q()}</script>";

fn serve(stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let mut request = String::new();
    if reader.read_line(&mut request).is_err() {
        return;
    }
    let path = request.split_whitespace().nth(1).unwrap_or("/").to_owned();
    let mut host = String::new();
    let mut user_agent = String::new();
    let mut ch_ua = String::new();
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) if line == "\r\n" || line == "\n" => break,
            Ok(_) => {
                if let Some((k, v)) = line.split_once(':') {
                    let v = v.trim().chars().take(512).collect::<String>();
                    if k.eq_ignore_ascii_case("host") {
                        host = v;
                    } else if k.eq_ignore_ascii_case("user-agent") {
                        user_agent = v;
                    } else if k.eq_ignore_ascii_case("sec-ch-ua") {
                        ch_ua = v;
                    }
                }
            }
        }
    }
    let port = host.rsplit_once(':').and_then(|(_, p)| p.parse().ok()).unwrap_or(0);
    let label = host.split('.').next().unwrap_or("").to_owned();
    // Deliberately delayed local reply or a closed connection for the packaged UI lab.
    if host == "whoami.localhost:18080" && matches!(path.as_str(), "/lab-wait" | "/lab-offline") {
        if path == "/lab-offline" { return; }
        thread::sleep(std::time::Duration::from_secs(2));
    }
    if label == "whoami" && matches!(path.as_str(), "/icons/tide.png" | "/icons/tide.svg" | "/icons/wide.png" | "/icons/wide.svg" | "/icons/clear.svg") {
        let (mime, bytes): (&str, &[u8]) = if path == "/icons/wide.png" {
            ("image/png", include_bytes!("../../../../tools/tab-icon-lab/wide.png"))
        } else if path == "/icons/wide.svg" {
            ("image/svg+xml", br##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="10"><rect width="16" height="10" fill="#008878"/></svg>"##)
        } else if path == "/icons/clear.svg" {
            ("image/svg+xml", br##"<svg xmlns="http://www.w3.org/2000/svg" width="48" height="48"><circle cx="24" cy="24" r="20" fill="#008878"/></svg>"##)
        } else if path.ends_with(".svg") {
            ("image/svg+xml", include_bytes!("../../../../tools/tab-icon-lab/tide.svg"))
        } else {
            ("image/png", include_bytes!("../../../../tools/tab-icon-lab/tide.png"))
        };
        record(Request { host, path, user_agent, ch_ua });
        let mut stream = stream;
        let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len());
        let _ = stream.write_all(bytes);
        return;
    }
    if path == "/lab-icon.png" || path == "/tide.png" {
        let tide = path == "/tide.png";
        record(Request { host, path, user_agent, ch_ua });
        let bytes: &[u8] = if tide { include_bytes!("../../../../tools/tab-pixel-proof/tide.png") }
            else { include_bytes!("../../../../tools/native-pointer-lab/lab-icon.png") };
        let mut stream = stream;
        let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len());
        let _ = stream.write_all(bytes);
        return;
    }
    let (status, _, html) = if label == "whoami" && path.starts_with("/icons/") {
        let html = match path.as_str() {
            "/icons/png" => include_str!("../../../../tools/tab-icon-lab/png.html"),
            "/icons/svg" => include_str!("../../../../tools/tab-icon-lab/svg.html"),
            "/icons/multiple" => include_str!("../../../../tools/tab-icon-lab/multiple.html"),
            "/icons/size" => "<!doctype html><link rel=icon sizes=16x16 href='/icons/wide.png'><link rel=icon sizes=48x48 href='/icons/tide.png'><title>Small first</title>",
            "/icons/reverse" => "<!doctype html><link rel=icon sizes=48x48 href='/icons/tide.png'><link rel=icon sizes=16x16 href='/icons/wide.png'><title>Large first</title>",
            "/icons/broken" => "<!doctype html><link rel=icon sizes=48x48 href='/icons/missing.png'><link rel=icon sizes=32x32 href='/icons/tide.png'><title>Second source</title>",
            "/icons/raster" => "<!doctype html><link rel=icon type='image/png' href='/icons/wide.png'><title>Wide raster</title>",
            "/icons/wide" => "<!doctype html><link rel=icon type='image/svg+xml' href='/icons/wide.svg'><title>Wide mark</title>",
            "/icons/clear" => "<!doctype html><link rel=icon type='image/svg+xml' href='/icons/clear.svg'><title>Transparent mark</title>",
            "/icons/slow" => "<!doctype html><link rel=icon href='/tide.png'><title>Waiting for image</title><p>Waiting for image</p><img src='/lab-wait'>",
            _ => include_str!("../../../../tools/tab-icon-lab/none.html"),
        };
        (200, String::new(), html.replace("href=\"/tide.", "href=\"/icons/tide."))
    } else if label == "whoami" && path == "/split" {
        let html = include_str!("../../../../tools/preview-cold/split.html");
        (200, String::new(), html.replace("REQUEST_ENGINE", engine_of(&user_agent, &ch_ua)))
    } else if label == "whoami" && path == "/zoom" {
        (200, String::new(), r#"<!doctype html><meta charset=utf-8><title>Zoom</title>
<style>body{margin:64px;font:24px system-ui}div{background:#0050ff;width:240px;height:80px}input{font:inherit}</style>
<div></div><p>Harbour view</p><input autofocus value="seaside">
<script>
const field = document.querySelector("input");
let keys = 0;
function report() {
  document.title = [innerWidth, innerHeight, devicePixelRatio.toFixed(2),field.value,keys].join(" ");
}
onresize = report;
onkeydown = onkeyup = () => { keys++; report(); };
field.oninput = report;
report();
</script>"#.to_owned())
    } else if label == "whoami" && path == "/context" {
        (200, String::new(), include_str!("../../../../tools/preview-cold/context.html").to_owned())
    } else if path == "/pointer" {
        (200, String::new(), include_str!("../../../../tools/native-pointer-lab/pointer.html").to_owned())
    } else if label == "whoami" && matches!(path.as_str(), "/tide" | "/multiple" | "/none" | "/edit") {
        let mut html = format!("<!doctype html><meta charset=utf-8><title>Tide {path}</title>");
        if path == "/multiple" { html.push_str("<link rel=icon href='http://other.localhost:18080/missing.png'>"); }
        if path != "/none" { html.push_str("<link rel=icon type=image/png sizes=48x48 href='/tide.png'>"); }
        html.push_str(&format!("<body style='margin:10%;font:24px system-ui'><h1>Tide {path}</h1>"));
        if path == "/edit" {
            html.push_str("<input id=field autofocus value=seaside><script>const f=document.querySelector('input');function report(){document.title='Caret '+f.selectionStart+'-'+f.selectionEnd+' '+(document.activeElement===f)}f.onfocus=report;document.onselectionchange=report;f.onkeyup=report;f.setSelectionRange(3,3);report()</script>");
        }
        (200, String::new(), html)
    } else if label == "whoami" { whoami(&user_agent, &ch_ua) } else { page(&host, &path, port) };
    #[cfg(test)]
    if host == "wait.localhost:18080" && path == "/fixture.html" && let Some(wait) = delayed::take() {
        record(Request { host, path, user_agent, ch_ua });
        if let Some(done) = wait() {
            // Distinct from the moving second document. The client may
            // already have closed this request, which is an expected outcome.
            let mut stream = stream;
            let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(1)));
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n<title>Old response</title>");
            drop(stream);
            let _ = done.send(());
        }
        return;
    }
    record(Request { host, path, user_agent, ch_ua });
    let reason = if status == 200 { "OK" } else { "Not Found" };
    let mut stream = stream;
    let _ = write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serves_fixture_pages_and_a_local_search_only() {
        let (s, t, html) = page("bob.localhost:9", "/", 9);
        assert_eq!((s, t.as_str()), (200, "Recipe: lemon pasta"));
        assert!(html.contains("http://alice.localhost:9/"));
        let (s, t, _) = page("search.localhost:9", "/?q=lemon+%3Cb%3E", 9);
        assert_eq!((s, t.as_str()), (200, "Search: lemon <b>"));
        let (_, _, probed) = page("alice.localhost:9", "/?probe=1", 9);
        assert!(probed.contains("probe sel:") && !html.contains("probe sel:"), "the probe only with ?probe=1");
        let (s, ..) = page("example.com", "/", 9);
        assert_eq!(s, 404);
    }

    #[test]
    fn whoami_names_the_engine_from_the_request_and_records_it() {
        let wk = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)";
        let cr = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/156.0.0.0 Safari/537.36";
        assert_eq!(engine_of(wk, ""), "webkit");
        assert_eq!(engine_of(cr, "\"Chromium\";v=\"156\""), "chromium");
        assert_eq!(engine_of(cr, ""), "chromium");
        assert_eq!(engine_of("Mozilla/5.0 (Macintosh; rv:161.0) Gecko/20100101 Firefox/161.0", ""), "gecko");
        assert_eq!(engine_of("Test/1 like Gecko", ""), "unknown");
        assert_eq!(engine_of("curl/8", ""), "unknown");
        assert_eq!(whoami(cr, "").1, "whoami chromium");
        let f = Fixtures::start().unwrap();
        let mut c = TcpStream::connect(("127.0.0.1", f.port)).unwrap();
        write!(c, "GET /x HTTP/1.1\r\nHost: whoami.localhost:{}\r\nUser-Agent: {wk}\r\n\r\n", f.port).unwrap();
        let mut body = String::new();
        std::io::Read::read_to_string(&mut c, &mut body).unwrap();
        assert!(body.contains("<title>whoami webkit</title>"), "{body}");
        assert!(requests().iter().any(|r| r.path == "/x" && r.user_agent == wk));
    }

    #[test]
    fn motion_fixture_is_local_and_distinguishes_gecko() {
        let ua = "Mozilla/5.0 (Macintosh; rv:161.0) Gecko/20100101 Firefox/161.0";
        assert_eq!(engine_of(ua, ""), "gecko");
        let f = Fixtures::start().unwrap();
        for path in ["/fixture.html", "/fixture.html?p=B"] {
            let mut socket = TcpStream::connect(("127.0.0.1", f.port)).unwrap();
            write!(socket, "GET {path} HTTP/1.1\r\nHost: motion.localhost:{}\r\nUser-Agent: {ua}\r\n\r\n", f.port).unwrap();
            let mut body = String::new();
            std::io::Read::read_to_string(&mut socket, &mut body).unwrap();
            assert!(body.starts_with("HTTP/1.1 200"));
            assert!(body.contains("AXF1") && body.contains("axf-anchors"));
        }
        assert_eq!(page("motion.localhost:9", "/unrelated", 9).0, 404);
        assert_eq!(page("one.localhost:18080", "/fixture.html", 18080).0, 200);
        assert_eq!(page("one.localhost:18080", "/fixture.html", 9).0, 404);
        assert_eq!(page("one.invalid:18080", "/fixture.html", 18080).0, 404);
        assert_eq!(page("one.localhost:18080", "/nested.html", 18080).0, 200);
        assert_eq!(page("two.localhost:18080", "/nested.html", 18080).0, 404);
        assert_eq!(page("one.localhost:18080", "/nested.html", 9).0, 404);
        for path in ["/zoom.html", "/ime.html"] {
            assert_eq!(page("one.localhost:18080", path, 18080).0, 200);
            assert_eq!(page("two.localhost:18080", path, 18080).0, 200);
            assert_eq!(page("three.localhost:18080", path, 18080).0, 404);
            assert_eq!(page("one.localhost:18080", path, 9).0, 404);
        }
        assert_eq!(page("one.localhost:18080", "/fixture.html?p=B", 18080).0, 200);
        assert_eq!(page("two.localhost:18080", "/fixture.html?p=B", 18080).0, 404);
    }

    #[test]
    fn answers_over_loopback() {
        let f = Fixtures::start().unwrap();
        let mut c = TcpStream::connect(("127.0.0.1", f.port)).unwrap();
        write!(c, "GET / HTTP/1.1\r\nHost: carol.localhost:{}\r\n\r\n", f.port).unwrap();
        let mut body = String::new();
        std::io::Read::read_to_string(&mut c, &mut body).unwrap();
        assert!(body.starts_with("HTTP/1.1 200"), "{body}");
        assert!(body.contains("<title>Trail map</title>"));
    }
}
