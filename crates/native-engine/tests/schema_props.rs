//! Every field of every event is type-checked: a valid sample of each event is accepted, and
//! each field removed, given another JSON type, repeated or joined by an unknown field is
//! refused. Random input never panics the parser.

use native_engine::schema::{parse_event, Event, RequestDetail};
use proptest::prelude::*;
use serde_json::{json, Map, Value};

/// One valid sample per event, with the names of its optional fields.
fn samples() -> Vec<(Value, &'static [&'static str])> {
    let tg = |extra: Value| {
        let mut object = json!({"target": 1, "gen": 2});
        object.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        object
    };
    let with = |name: &str, body: Value| {
        let mut object = Map::new();
        object.insert("event".into(), json!(name));
        object.extend(body.as_object().unwrap().clone());
        Value::Object(object)
    };
    vec![
        (
            with(
                "hello",
                json!({"token": "t0k3n", "pid": 42, "protocol": 1, "engine": "fake", "build_id": "b1",
                       "test_hooks": false, "restore_full": true, "presentation": "frames", "sandboxed": true}),
            ),
            &["sandboxed"][..],
        ),
        (with("heartbeat", json!({"n": 3})), &[]),
        (with("fatal", json!({"reason": "no gpu"})), &[]),
        (with("completed", json!({"id": 9, "ok": false, "error": "refused"})), &["error"]),
        (with("layer", json!({"target": 1, "context_id": 77, "w": 800.5, "h": 600.5, "scale": 2.0})), &[]),
        (with("layer_config", json!({"target": 1, "config_seq": 3, "w": 800.5, "h": 600.5, "scale": 2.0})), &[]),
        (
            with("commit", tg(json!({"nav": 3, "url": "https://a.test/", "secure_content": true, "error": -102}))),
            &["error"],
        ),
        (with("first_paint", tg(json!({}))), &[]),
        (with("load", tg(json!({}))), &[]),
        (
            with("nav_fail", tg(json!({"nav": 3, "url": "https://a.test/", "certificate": true, "cancelled": false}))),
            &[],
        ),
        (with("nav_start", tg(json!({"nav": 3, "url": "https://a.test/"}))), &[]),
        (with("title", tg(json!({"title": "T"}))), &[]),
        (with("url", tg(json!({"url": "https://a.test/#x"}))), &[]),
        (with("security", tg(json!({"secure_content": false}))), &[]),
        (with("loading", tg(json!({"loading": true, "progress": 0.5}))), &[]),
        (with("text_input", tg(json!({"mode": "password", "x": 1.5, "y": 2.5, "w": 3.5, "h": 4.5}))), &[]),
        (with("notice", tg(json!({"kind": "blocked_popup", "count": 2}))), &[]),
        (with("content_crash", tg(json!({}))), &[]),
        (with("content_hang", tg(json!({"responsive": false}))), &[]),
        (with("permission_request", tg(json!({"req": 5, "kind": "camera"}))), &[]),
        (with("dialog", tg(json!({"req": 5, "kind": "confirm", "message": "sure?"}))), &[]),
        (with("download_request", tg(json!({"req": 5, "filename": "a.zip", "url": "https://a.test/a.zip"}))), &[]),
        (with("new_window", tg(json!({"req": 5, "url": "https://a.test/", "user_gesture": true}))), &[]),
        (with("console", tg(json!({"level": "warn", "message": "m"}))), &[]),
    ]
}

fn parse(value: &Value) -> Result<(), String> {
    parse_event(value.to_string().as_bytes()).map(|_| ())
}

fn kind(value: &Value) -> u8 {
    match value {
        Value::Null => 0,
        Value::Bool(_) => 1,
        Value::Number(_) => 2,
        Value::String(_) => 3,
        Value::Array(_) => 4,
        Value::Object(_) => 5,
    }
}

#[test]
fn every_event_sample_is_accepted() {
    for (sample, optional) in samples() {
        assert_eq!(parse(&sample), Ok(()), "{sample}");
        for name in optional {
            let mut without = sample.clone();
            without.as_object_mut().unwrap().remove(*name);
            assert_eq!(parse(&without), Ok(()), "optional {name} of {sample}");
        }
    }
}

#[test]
fn every_field_with_another_type_or_missing_is_refused() {
    let others = [json!(null), json!(true), json!(7), json!("x"), json!([1]), json!({"a": 1})];
    let mut checked = 0;
    for (sample, optional) in samples() {
        let fields: Vec<String> = sample.as_object().unwrap().keys().filter(|k| *k != "event").cloned().collect();
        for name in &fields {
            let original = &sample[name];
            if !optional.contains(&name.as_str()) {
                let mut without = sample.clone();
                without.as_object_mut().unwrap().remove(name);
                assert_eq!(parse(&without), Err(format!("missing_{name}")), "{without}");
            }
            for other in others.iter().filter(|o| kind(o) != kind(original)) {
                let mut changed = sample.clone();
                changed[name] = other.clone();
                assert_eq!(parse(&changed), Err(format!("bad_{name}")), "{changed}");
                checked += 1;
            }
            if original.is_u64() {
                for bad in [json!(1.5), json!(-1), json!(9_007_199_254_740_993u64)] {
                    let mut changed = sample.clone();
                    changed[name] = bad;
                    assert_eq!(parse(&changed), Err(format!("bad_{name}")), "{changed}");
                }
                // Written as 2.0 or 2e0: still not an integer.
                for text in [format!("{}.0", original), format!("{}e0", original)] {
                    let line = sample.to_string().replacen(
                        &format!("\"{name}\":{original}"),
                        &format!("\"{name}\":{text}"),
                        1,
                    );
                    assert_eq!(parse_event(line.as_bytes()).map(|_| ()), Err(format!("bad_{name}")), "{line}");
                }
            }
            if original.is_string() && name != "event" {
                let mut changed = sample.clone();
                changed[name] = json!("x".repeat(9000));
                let parsed = parse_event(changed.to_string().as_bytes());
                let unshowable = matches!(parsed, Ok(Event::Request { detail: RequestDetail::Unshowable { .. }, .. }));
                match (sample["event"].as_str().unwrap(), name.as_str()) {
                    // Display-only text is cut to its bound; text the user decides on in a
                    // prompt is never cut (that request is refused); a page's address ends
                    // its tab only.
                    ("title", "title") | ("console", "message") => {
                        assert!(parsed.is_ok() && !unshowable, "overlong {name}: {parsed:?}")
                    }
                    ("dialog", "message") | ("download_request", "filename") => {
                        assert!(unshowable, "overlong {name}: {parsed:?}")
                    }
                    (_, "title" | "message" | "filename") => panic!("unlisted page text {name}"),
                    (_, "url") => assert!(matches!(parsed, Ok(Event::TabFault { .. })), "overlong {name}: {parsed:?}"),
                    _ => assert_eq!(parsed.map(|_| ()), Err(format!("bad_{name}")), "overlong {name}"),
                }
            }
            // Repeated: never resolved by taking the first or last.
            let text = sample.to_string();
            let line = format!("{},\"{name}\":{original}}}", &text[..text.len() - 1]);
            assert_eq!(parse_event(line.as_bytes()).map(|_| ()), Err("duplicate_key".into()), "{line}");
        }
        let mut extra = sample.clone();
        extra["zzz_extra"] = json!(0);
        assert_eq!(parse(&extra), Err("unknown_field_zzz_extra".into()));
    }
    assert!(checked > 300, "{checked}");
}

#[test]
fn text_the_user_decides_on_in_a_prompt_is_never_cut() {
    let download = |filename: &str| {
        let line = json!({"event": "download_request", "target": 1, "gen": 1, "req": 3, "filename": filename, "url": "https://a.test/f"});
        match parse_event(line.to_string().as_bytes()) {
            Ok(Event::Request { detail, .. }) => detail,
            other => panic!("{other:?}"),
        }
    };
    let whole = "\u{1F600}".repeat(127) + "x"; // 255 UTF-16 units
    assert_eq!(download(&whole), RequestDetail::Download { filename: whole.clone(), url: "https://a.test/f".into() });
    // The re-check's name: invoice.pdf, 250 spaces, .exe (265 units). Never shown cut.
    let spoof = format!("invoice.pdf{}.exe", " ".repeat(250));
    assert_eq!(download(&spoof), RequestDetail::Unshowable { reason: "filename_too_long".into() });
    assert_eq!(download(&(whole.clone() + "x")), RequestDetail::Unshowable { reason: "filename_too_long".into() });
    let line =
        r#"{"event":"download_request","target":1,"gen":1,"req":3,"filename":"a\ud800.exe","url":"https://a.test/f"}"#;
    assert!(
        matches!(parse_event(line.as_bytes()), Ok(Event::Request { detail: RequestDetail::Unshowable { ref reason }, .. }) if reason == "filename_not_text")
    );
    let dialog = |message: String| {
        let line = json!({"event": "dialog", "target": 1, "gen": 1, "req": 4, "kind": "confirm", "message": message});
        match parse_event(line.to_string().as_bytes()) {
            Ok(Event::Request { detail, .. }) => detail,
            other => panic!("{other:?}"),
        }
    };
    let text = "y".repeat(1024);
    assert_eq!(dialog(text.clone()), RequestDetail::Dialog { kind: "confirm".into(), message: text });
    assert_eq!(dialog("y".repeat(1025)), RequestDetail::Unshowable { reason: "message_too_long".into() });
}

fn title_of(line: &str) -> Result<String, String> {
    match parse_event(line.as_bytes())? {
        Event::Title { title, .. } => Ok(title),
        other => Err(format!("{other:?}")),
    }
}

#[test]
fn a_pages_text_is_cut_to_its_bound_in_utf16_units_never_refused() {
    // 513 astral characters are 1026 UTF-16 units: over the title bound of 1024.
    let title = "\u{1F600}".repeat(512);
    let ok = json!({"event": "title", "target": 1, "gen": 1, "title": title.clone()});
    assert_eq!(title_of(&ok.to_string()), Ok(title.clone()));
    let over = json!({"event": "title", "target": 1, "gen": 1, "title": "\u{1F600}".repeat(513)});
    assert_eq!(title_of(&over.to_string()), Ok(title), "cut at a character, not inside a pair");
    // A host's own strings stay strict.
    let fatal = json!({"event": "fatal", "reason": "x".repeat(257)});
    assert_eq!(parse(&fatal), Err("bad_reason".into()));
}

#[test]
fn a_lone_surrogate_becomes_u_fffd_and_pairs_and_escapes_stay() {
    let line = |title: &str| format!(r#"{{"event":"title","target":1,"gen":1,"title":"{title}"}}"#);
    assert_eq!(title_of(&line(r"\ud83d")), Ok("\u{FFFD}".into()));
    assert_eq!(title_of(&line(r"\udc00x")), Ok("\u{FFFD}x".into()));
    assert_eq!(title_of(&line(r"a\ud83d\ud83d\ude00b")), Ok("a\u{FFFD}\u{1F600}b".into()));
    assert_eq!(title_of(&line(r"\uD83D\uDE00")), Ok("\u{1F600}".into()));
    assert_eq!(title_of(&line(r"\ude00\ud83d")), Ok("\u{FFFD}\u{FFFD}".into()));
    // An escaped backslash before "ud83d" is text, not an escape.
    assert_eq!(title_of(&line(r"\\ud83d")), Ok(r"\ud83d".into()));
    assert_eq!(title_of(&line(r"\\\ud83d")), Ok("\\\u{FFFD}".into()));
    // Outside strings nothing is rewritten, and a key stays strict.
    assert_eq!(
        parse_event(br#"{"event":"title","target":1,"gen":1,"title":"t","\ud800":1}"#).map(|_| ()),
        Err("unknown_field_\u{FFFD}".into())
    );
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 4000, ..ProptestConfig::default() })]

    #[test]
    fn random_bytes_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
        let _ = parse_event(&bytes);
    }

    #[test]
    fn a_damaged_sample_never_panics(which in 0usize..23, cut in 0usize..400, byte in any::<u8>()) {
        let samples = samples();
        let text = samples[which % samples.len()].0.to_string().into_bytes();
        let mut damaged = text.clone();
        let at = cut % damaged.len();
        damaged[at] = byte;
        let _ = parse_event(&damaged);
        let _ = parse_event(&text[..at]);
    }
}
