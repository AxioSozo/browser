//! Close a tab or resize after the controller exported its first frame.
//! The offline driver independently requires the whole action to fall
//! inside the first real IOSurface lookup. There is no injected delay.
use super::*;
use native_surface::mach::now_ns;

#[test]
#[ignore = "signed isolated Gecko stage, no display"]
fn close_during_first_import() {
    during_import(true);
}

#[test]
#[ignore = "signed isolated Gecko stage, no display"]
fn resize_during_first_import() {
    during_import(false);
}

fn during_import(close: bool) {
    assert!(option_env!("AXIO_OFFLINE_GECKO_DIGEST").is_some());
    assert!(std::env::var_os("AXIO_LAB_COLD_GRAPHICS").is_some());
    let (_server, _work, mut engine) = product_fixture();
    let mut run = Observation::new();
    let original = engine.open(PAGE, true).unwrap();
    engine.set_page_focus(true);
    let (binding, document) = loop {
        engine.tick();
        let tab = engine.browser().tab(original).unwrap();
        assert!(tab.panel.is_none() && tab.nav.failure().is_none() && engine.errors().is_empty());
        assert_eq!(
            engine.compositor().stats().presents,
            0,
            "first frame already received"
        );
        if tab.nav.url() == PAGE
            && tab.nav.host_generation() >= 2
            && tab.cover.painted()
            && let Some(title) = Motion::parse_title(&tab.title, 'A', 'N')
        {
            assert!(tab.cover.covered() && !tab.accepts_input());
            break (tab.binding.unwrap(), title.document);
        }
        assert!(
            run.start.elapsed() < Duration::from_secs(8),
            "controller did not export a frame"
        );
        engine.browser_mut().wait(Duration::from_millis(2));
    };
    let begin = now_ns();
    let current = if close {
        let closed = engine.close(original).unwrap();
        assert!(closed.failed.is_none() && engine.browser().tab(original).is_none());
        let next = closed.opened.unwrap();
        engine.edit_address(PAGE);
        engine.submit_address().unwrap();
        next
    } else {
        engine.resize(760, 548);
        original
    };
    engine.tick();
    let end = now_ns();
    let tab = engine.browser().tab(current).unwrap();
    assert_eq!(engine.browser().visible(), Some(current));
    assert!(tab.cover.covered() && !tab.accepts_input());
    assert_eq!(engine.compositor().stats().presents, 0);
    let next = tab.binding.unwrap();
    assert_eq!(next.host, binding.host);
    assert_eq!(next.target == binding.target, !close);
    engine.set_page_focus(true);
    let motion = expect_motion(&mut run, &mut engine, current, PAGE, InputState::Empty);
    assert_eq!(motion.document == document, !close);
    assert!(engine.browser().tab(current).unwrap().accepts_input());
    let stats = engine.compositor().stats();
    assert!(stats.channel_failures.is_empty() && stats.tab_faults.is_empty());
    assert!(
        !stats.presented.is_empty()
            && stats
                .presented
                .iter()
                .all(|(_, target, _, _)| *target == next.target)
    );
    let Content::Image(view) = engine.content() else {
        panic!("software compositor required")
    };
    let (width, height) = view.sampled_content_size.lock().unwrap().unwrap();
    assert_eq!((width, height), if close { (900, 640) } else { (760, 548) });
    let count = if close { 2 } else { 1 };
    receipts(count);
    let action = if close { "close" } else { "resize" };
    println!(
        "GECKO_IMPORT action={action} begin_ns={begin} end_ns={end} calls={count} size={width}x{height} same_host=1 samples=3"
    );
}
