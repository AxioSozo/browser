//! Native input to the actual UTF-16 wire validator.
use super::ime_text;
use native_surface::wire::{ImeCommit, ImeSetComposition, MAX_IME_TEXT, Msg, validate};

fn checked(value: &str, selection: (u32, u32)) -> (String, u16, u16) {
    let (text, start, end) = ime_text(value, selection);
    let kept = String::from_utf16(&text).unwrap();
    assert!(value.starts_with(&kept));
    for n in [start, end] {
        assert!(String::from_utf16(&text[..n as usize]).is_ok());
    }
    validate(&Msg::ImeSetComposition(ImeSetComposition {
        target: 1,
        input_seq: 1,
        document_generation: 1,
        replacement: None,
        selection_start: start,
        selection_end: end,
        text: text.clone(),
        underlines: vec![],
    }))
    .unwrap();
    if !text.is_empty() {
        validate(&Msg::ImeCommit(ImeCommit {
            target: 1,
            input_seq: 2,
            document_generation: 1,
            replacement: None,
            relative_cursor: 0,
            text,
        }))
        .unwrap();
    }
    (kept, start, end)
}

#[test]
fn composition_and_commit_keep_the_whole_valid_prefix() {
    // The limit also appears in the NSTextInputClient and its detached test.
    assert_eq!(MAX_IME_TEXT, 1024);
    let a = "x".repeat(1023);
    let b = format!("{}🐟", "x".repeat(1022));
    assert_eq!(checked(&format!("{a}🐟"), (1025, 1025)), (a, 1023, 1023));
    assert_eq!(checked(&format!("{b}y"), (1022, 1025)), (b, 1022, 1024));
    assert_eq!(
        checked(&"🐟".repeat(8192), (1023, 65537)),
        ("🐟".repeat(512), 1022, 1024)
    );
}

#[test]
fn ime_selection_cannot_wrap_or_split_a_pair() {
    assert_eq!(checked("a🐟b", (2, 3)), ("a🐟b".into(), 1, 3));
    assert_eq!(checked("a🐟b", (u32::MAX, 2)), ("a🐟b".into(), 1, 4));
    assert_eq!(checked("", (3, 7)), ("".into(), 0, 0));
    for len in 1011..=1025 {
        for tail in ["a", "é", "界", "🐟", "👨‍👩‍👧‍👦", "e\u{301}"] {
            let text = format!("{}{tail}", "x".repeat(len));
            for n in 1010..=1026 {
                checked(&text, (n, n + 1));
            }
        }
    }
}
