//! Local Mac Gecko text input, with real remote documents and compositor routes.
//! No input source on the user's system is selected or sent a key.
use super::*;
use std::sync::atomic::Ordering;

const A: &str = "http://one.localhost:18080/ime.html";
const B: &str = "http://two.localhost:18080/ime.html";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct State {
    pub doc: u32,
    pub value: u32,
    pub focus: u32,
    pub starts: u32,
    pub ends: u32,
    pub hidden: u32,
    pub tick: u32,
}

fn bit(n: u32) -> u32 {
    if n & 1 == 0 { 0 } else { 0xffffff }
}

pub fn read(title: &str, p: &[u32; 19]) -> Option<State> {
    let fields = title.split_ascii_whitespace().collect::<Vec<_>>();
    let ["AXI1", doc, value, focus, starts, ends, hidden, tick] = fields.as_slice() else {
        return None;
    };
    if doc.len() != 8 || !doc.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let s = State {
        doc: u32::from_str_radix(doc, 16).ok()?,
        value: value.parse().ok()?,
        focus: focus.parse().ok()?,
        starts: starts.parse().ok()?,
        ends: ends.parse().ok()?,
        hidden: hidden.parse().ok()?,
        tick: tick.parse().ok()?,
    };
    let colors = [
        0x202020, 0x00cc66, 0x0066cc, 0xcc00cc, 0xcc6600, 0x00cccc, 0xcccc00, 0x6600cc,
    ];
    if s.tick == 0
        || s.focus > 1
        || s.ends > s.starts
        || s.starts - s.ends > 1
        || p[4..9]
            != [
                *colors.get(s.value as usize)?,
                if s.focus == 1 { 0xffff00 } else { 0x404040 },
                if s.starts == s.ends {
                    0x0000ff
                } else {
                    0x00ff00
                },
                bit(s.starts),
                bit(s.ends),
            ]
        || !(0..8).all(|n| p[9 + n] == bit(s.tick >> n))
    {
        return None;
    }
    Some(s)
}

#[test]
fn composition_needs_matching_state_and_painted_clock() {
    let mut p = [0; 19];
    let title = "AXI1 1234abcd 1 1 1 0 0 55";
    p[4..9].copy_from_slice(&[0x00cc66, 0xffff00, 0x00ff00, 0xffffff, 0]);
    for n in 0..8 {
        p[n + 9] = bit(55 >> n);
    }
    assert_eq!(read(title, &p).unwrap().value, 1);
    for index in 4..17 {
        let mut stale = p;
        stale[index] ^= 0xffffff;
        assert!(read(title, &stale).is_none());
    }
    assert!(read("AXI1 1234abcd -1 1 1 0 0 55", &p).is_none());
    assert!(read("AXI1 1234abcd 1 1 1 0 0 54", &p).is_none());
    for (class, color) in [(6, 0xcccc00), (7, 0x6600cc)] {
        let boundary = format!("AXI1 1234abcd {class} 1 1 0 0 55");
        assert!(read(&boundary, &p).is_none());
        p[4] = color;
        assert_eq!(read(&boundary, &p).unwrap().value, class);
    }
}

struct Page {
    id: TabId,
    url: &'static str,
    last: Option<State>,
    frame: u64,
}

impl Page {
    fn open(e: &mut Engine, url: &'static str) -> Self {
        let id = e.open_in("gecko", url, true).unwrap();
        e.set_page_focus(true);
        let mut page = Self {
            id,
            url,
            last: None,
            frame: 0,
        };
        page.see(e, 0, 0, 0, Some(false));
        page
    }

    fn see(
        &mut self,
        e: &mut Engine,
        value: u32,
        starts: u32,
        ends: u32,
        focus: Option<bool>,
    ) -> State {
        let end = Instant::now() + Duration::from_secs(8);
        let mut matched = 0;
        loop {
            e.tick();
            assert!(e.errors().is_empty(), "engine or protocol error");
            let row = e.tabs().into_iter().find(|r| r.id == self.id).unwrap();
            assert!(row.selected && row.engine == "gecko");
            let Content::Image(shared) = e.content() else {
                panic!("expect software compositor")
            };
            if let Some((txn, _)) = shared.latest.lock().unwrap().as_ref() {
                shared.painted.fetch_max(*txn, Ordering::AcqRel);
            }
            let tab = e.browser().tab(self.id).unwrap();
            let sample = *shared.sample.lock().unwrap();
            if !row.covered
                && tab.panel.is_none()
                && tab.nav.url() == self.url
                && let Some(r) = e.compositor().last_report()
                && r.selected == Some(self.id)
                && !r.covered
                && r.address == self.url
                && let Some((target, frame, (doc, nav))) = r.content
                && tab.binding.is_some_and(|b| b.target == target)
                && doc == nav
                && doc == tab.nav.host_generation()
                && frame > self.frame
                && let Some(p) = sample
                && let Some(s) = read(&row.title, &p)
                && self.last.is_none_or(|last| s.tick > last.tick)
            {
                if let Some(last) = self.last {
                    assert_eq!(s.doc, last.doc, "document reloaded");
                }
                self.last = Some(s);
                self.frame = frame;
                if (s.value, s.starts, s.ends) == (value, starts, ends)
                    && focus.is_none_or(|v| s.focus == u32::from(v))
                {
                    matched += 1;
                    if matched == 3 {
                        return s;
                    }
                } else {
                    matched = 0;
                }
            }
            assert!(
                Instant::now() < end,
                "expected IME classes {value}/{starts}/{ends}, focus={focus:?}, last={:?} accepted={matched} routed={:?}",
                self.last,
                e.page_inputs.last().map(|p| &p.routed)
            );
            e.browser_mut().wait(Duration::from_millis(12));
        }
    }

    fn focus(&mut self, e: &mut Engine) {
        press(e, self.id, "tab", "", 0);
        self.see(e, 0, 0, 0, Some(true));
    }
}

fn event(engine: &Engine, kind: u32, text: &str) -> content::ViewEvent {
    let mut ev = fixture_event(engine, kind, 120., 142.);
    ev.text = text.into();
    let len = text.encode_utf16().count() as u32;
    ev.selection = (len, len);
    ev
}
fn send(e: &mut Engine, kind: u32, text: &str) {
    let ev = event(e, kind, text);
    e.view_event(ev);
    assert!(
        e.page_inputs.last().unwrap().routed.starts_with("Page {"),
        "IME {kind} did not reach its target: {:?}",
        e.page_inputs.last().map(|p| &p.routed)
    );
}

#[test]
#[ignore = "real pinned offline peer run on macOS, exclusive local test port"]
fn compose_and_switch_between_remote_documents() {
    assert!(option_env!("AXIO_OFFLINE_GECKO_DIGEST").is_some());
    let (_server, work, mut e) = product_fixture();
    let mut first = Page::open(&mut e, A);
    first.focus(&mut e);
    send(&mut e, 7, "e");
    first.see(&mut e, 1, 1, 0, Some(true));
    send(&mut e, 7, "é");
    first.see(&mut e, 2, 1, 0, Some(true));
    send(&mut e, 8, "é");
    first.see(&mut e, 2, 1, 1, Some(true));
    // Cancelling the next composition must preserve the committed prefix.
    send(&mut e, 7, "n");
    first.see(&mut e, 3, 2, 1, Some(true));
    send(&mut e, 10, "");
    first.see(&mut e, 2, 2, 2, Some(true));
    // Keep an old input route across selection. Blur finishes A's composition
    // once, and neither its pending text nor a late commit may reach B.
    send(&mut e, 7, "界");
    let composing = first.see(&mut e, 4, 3, 2, Some(true));
    let late = event(&e, 8, "é");
    let mut second = Page::open(&mut e, B);
    second.focus(&mut e);
    assert_ne!(second.last.unwrap().doc, composing.doc);
    assert_ne!(late.route, e.compositor().route(e.browser().shell()));
    e.view_event(late);
    assert_eq!(
        e.page_inputs.last().unwrap().routed,
        "Dropped(\"route_changed\")"
    );
    second.see(&mut e, 0, 0, 0, Some(true));
    // A non-BMP character consumes two UTF-16 code units.
    send(&mut e, 7, "🐟");
    second.see(&mut e, 5, 1, 0, Some(true));
    send(&mut e, 8, "🐟");
    second.see(&mut e, 5, 1, 1, Some(true));
    // At the wire boundary, an extra surrogate pair must not erase the
    // complete prefix. The previous emoji is already in the document.
    let over = format!("{}🐟", "x".repeat(1023));
    let exact = format!("{}🐟", "x".repeat(1022));
    send(&mut e, 7, &over);
    second.see(&mut e, 6, 2, 1, Some(true));
    send(&mut e, 7, &exact);
    second.see(&mut e, 7, 2, 1, Some(true));
    send(&mut e, 8, &over);
    let before = second.see(&mut e, 6, 2, 2, Some(true));
    e.select(first.id).unwrap();
    let restored = first.see(&mut e, 4, 3, 3, None);
    assert!(restored.hidden > composing.hidden);
    e.select(second.id).unwrap();
    let other = second.see(&mut e, 6, 2, 2, None);
    assert!(other.hidden > before.hidden);
    assert_eq!(e.tabs().len(), 2);
    one_fetch(A);
    one_fetch(B);
    assert!(e.errors().is_empty());
    drop(e);
    let log = std::fs::read_to_string(work.join("host.log")).unwrap();
    assert_eq!(product_startup(&log), (true, 0));
    println!(
        "GECKO_IME accent=1 cancel=1 finish=1 stale_dropped=1 non_bmp=1 utf16=1023,1024,1023 retained=2 requests=2"
    );
}
