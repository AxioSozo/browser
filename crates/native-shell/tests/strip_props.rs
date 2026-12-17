//! Property tests of the browser model without engines: the tab strip's invariants under
//! random operations, and the address bar's interpretation of random text.

use native_shell::omnibox::{interpret, Interpretation};
use native_shell::origin;
use native_shell::strip::{SpaceId, Strip, StripError};
use native_shell::{Settings, TabId};
use proptest::prelude::*;

#[derive(Clone, Debug)]
enum Op {
    Add { space: usize, index: Option<usize> },
    Remove(usize),
    Select(usize),
    Move { tab: usize, space: usize, index: usize },
    Pin(usize, bool),
    AddSpace(u32),
    RemoveSpace(usize),
    Activate(usize),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (0..4usize, proptest::option::of(0..12usize)).prop_map(|(space, index)| Op::Add { space, index }),
        2 => (0..32usize).prop_map(Op::Remove),
        2 => (0..32usize).prop_map(Op::Select),
        2 => (0..32usize, 0..4usize, 0..12usize).prop_map(|(tab, space, index)| Op::Move { tab, space, index }),
        1 => (0..32usize, any::<bool>()).prop_map(|(t, p)| Op::Pin(t, p)),
        1 => (1..3u32).prop_map(Op::AddSpace),
        1 => (0..4usize).prop_map(Op::RemoveSpace),
        1 => (0..4usize).prop_map(Op::Activate),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    #[test]
    fn the_strip_keeps_its_invariants(ops in proptest::collection::vec(op(), 1..80)) {
        let mut strip = Strip::new("Home", 1);
        let mut next = 1u64;
        let mut alive: Vec<TabId> = Vec::new();
        for op in ops {
            let spaces: Vec<SpaceId> = strip.spaces().iter().map(|s| s.id).collect();
            let pick_space = |i: usize| spaces[i % spaces.len()];
            let pick_tab = |i: usize| (!alive.is_empty()).then(|| alive[i % alive.len()]);
            let visible_before = strip.visible();
            match op {
                Op::Add { space, index } => {
                    let tab = TabId(next);
                    next += 1;
                    strip.add(tab, pick_space(space), index).unwrap();
                    alive.push(tab);
                    // Adding never changes what is on screen unless the active space was empty.
                    if visible_before.is_some() {
                        prop_assert_eq!(strip.visible(), visible_before);
                    }
                }
                Op::Remove(i) => if let Some(tab) = pick_tab(i) {
                    strip.remove(tab).unwrap();
                    alive.retain(|t| *t != tab);
                    prop_assert!(strip.space_of(tab).is_none());
                },
                Op::Select(i) => if let Some(tab) = pick_tab(i) {
                    strip.select(tab).unwrap();
                    prop_assert_eq!(strip.visible(), Some(tab));
                },
                Op::Move { tab, space, index } => if let Some(tab) = pick_tab(tab) {
                    let to = pick_space(space);
                    let same = strip.space(strip.space_of(tab).unwrap()).unwrap().identity == strip.space(to).unwrap().identity;
                    let pinned = strip.space(strip.space_of(tab).unwrap()).unwrap().is_pinned(tab);
                    match strip.move_tab(tab, to, index) {
                        Ok(_) => {
                            prop_assert!(same);
                            prop_assert_eq!(strip.space_of(tab), Some(to));
                            prop_assert_eq!(strip.space(to).unwrap().is_pinned(tab), pinned);
                        }
                        Err(e) => {
                            prop_assert_eq!(e, StripError::IdentityMismatch);
                            prop_assert!(!same);
                        }
                    }
                },
                Op::Pin(i, p) => if let Some(tab) = pick_tab(i) {
                    strip.pin(tab, p).unwrap();
                    let s = strip.space(strip.space_of(tab).unwrap()).unwrap();
                    prop_assert_eq!(s.is_pinned(tab), p);
                },
                Op::AddSpace(identity) => { strip.add_space("s", identity); }
                Op::RemoveSpace(i) => {
                    let space = pick_space(i);
                    let empty = strip.space(space).unwrap().tabs.is_empty();
                    let r = strip.remove_space(space);
                    prop_assert_eq!(r.is_ok(), empty && spaces.len() > 1);
                }
                Op::Activate(i) => { strip.activate(pick_space(i)).unwrap(); }
            }
            prop_assert_eq!(strip.check(), Ok(()));
            let mut listed: Vec<TabId> = strip.tabs().collect();
            listed.sort();
            let mut expected = alive.clone();
            expected.sort();
            prop_assert_eq!(listed, expected);
        }
    }

    /// Whatever is typed, the bar loads only an address the shell would show as committed:
    /// `http`, `https` or `about:blank`, canonical. Never `javascript:`, `data:` or `file:`.
    #[test]
    fn typed_text_never_loads_another_scheme(text in "\\PC{0,40}", prefix in prop_oneof![
        Just(""), Just("javascript:"), Just("data:"), Just("file://"), Just("https://"), Just("http://"),
        Just("JaVaScRiPt:"), Just(" "), Just("view-source:"), Just("about:"),
    ]) {
        let typed = format!("{prefix}{text}");
        match interpret(&typed, &Settings::default().search) {
            None => prop_assert!(typed.trim().is_empty() || typed.trim() == "?"),
            Some(Interpretation::Address(url)) => {
                let parsed = origin::parse(&url);
                prop_assert!(parsed.as_ref().is_some_and(|a| a.display == url), "{url}");
                prop_assert!(url.starts_with("https://") || url.starts_with("http://") || url == "about:blank");
            }
            Some(Interpretation::Search { address, .. }) => {
                prop_assert!(address.starts_with("https://duckduckgo.com/?q="));
                prop_assert!(origin::parse(&address).is_some());
            }
            Some(Interpretation::Refused(_)) => {}
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4096))]

    /// The refusal check never panics (I1), whatever is around an address with user info:
    /// upper and lower case, non-ASCII hosts, IPv6, percent signs, tildes, control and
    /// zero-width characters (an `idna_adapter` 1.0 assertion was reachable before the
    /// parser got ASCII text only).
    #[test]
    fn the_refusal_check_never_panics(
        prefix in prop_oneof![
            Just(""), Just("https://"), Just("HTTP://"), Just("https://alice:pw@"), Just("alice:pw@"), Just("//"),
            Just("http://["), Just("view-source:"), Just("file:"), Just("~"), Just("%"), Just("mailto:"),
        ],
        body in "[a-zA-Z0-9:@/\\\\.%~\\[\\]?#\u{e9}\u{fc}\u{3b1}\u{200b}\u{ff20}\u{ff1a}\t\n -]{0,40}",
        // Percent-encoded capitals and non-ASCII bytes next to a host (re-check 2b, problem 1).
        units in proptest::collection::vec(proptest::sample::select(vec![
            "%41", "%5A", "%5a", "%c3%a9", "%C3%A9", "%aa", "%AA", "%2540", "%e2%80%8b", "%", "A", "Z", "\u{e9}", "@",
            ":", "/", ".", "xn--",
        ]), 0..8),
    ) {
        let units: String = units.concat();
        let _ = interpret(&format!("{prefix}{body}"), &Settings::default().search);
        let _ = interpret(&format!("{prefix}{units}{body}"), &Settings::default().search);
        let _ = interpret(&format!("{prefix}{body}{units}"), &Settings::default().search);
    }
}
