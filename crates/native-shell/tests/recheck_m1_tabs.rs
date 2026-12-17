//! Regression tests for the M1 item 7 re-check (`docs/native/reviews/m1-tabs-security-recheck.md`):
//! the reviewer's probes, kept. `rc1_*` failed at a47c6d6d9.

mod support;

use std::time::Duration;

use native_engine::schema::{Presentation, RequestKind};
use native_engine::Command;
use native_shell::omnibox::{interpret, Interpretation, Refused};
use native_shell::{NavCause, Settings, ShellEvent, TabId};
use serde_json::json;
use support::*;

fn open(f: &mut Fx, url: &str, visible: bool) -> TabId {
    let tab = f.shell.open_tab(slot(), url, NavCause::User, visible).unwrap();
    f.committed(tab, 1);
    tab
}

fn loads(f: &Fx) -> Vec<(String, String, String)> {
    f.commands()
        .into_iter()
        .filter(|(_, c)| c["cmd"] == "create" || c["cmd"] == "navigate" || c["cmd"] == "reload")
        .map(|(_, c)| {
            (
                c["cmd"].as_str().unwrap().to_owned(),
                c["url"].as_str().unwrap_or("-").to_owned(),
                c["cause"].as_str().unwrap_or("-").to_owned(),
            )
        })
        .collect()
}

/// A window the user allowed (a link with `target=_blank`, `window.open`) whose first load
/// fails: its tab shows the engine's error page for the address. The fake host does not
/// start `https://refused.test/…`, so the probe writes the error commit itself.
fn failed_window(f: &mut Fx) -> (TabId, TabId) {
    let opener = open(f, "https://news.test/", true);
    let target = f.target(opener);
    let dead = "https://refused.test/article/42";
    f.raw(
        opener,
        &[json!({"event": "new_window", "target": target, "gen": 1, "req": 7, "url": dead, "user_gesture": true})],
    );
    let generation = f.until(|_, e| {
        e.iter().find_map(|e| match e {
            ShellEvent::Prompt { kind: RequestKind::NewWindow, req: 7, generation, .. } => Some(*generation),
            _ => None,
        })
    });
    let popup = f.shell.open_window(opener, 7, generation, true).unwrap();
    f.wait_for_command(|_, c| c["cmd"] == "create" && c["url"] == dead);
    f.run_for(Duration::from_millis(60));
    let t = f.target(popup);
    f.raw(popup, &[
        json!({"event": "commit", "target": t, "gen": 1, "nav": 0, "url": dead, "secure_content": false, "error": -105}),
        json!({"event": "load", "target": t, "gen": 1}),
    ]);
    f.committed(popup, 1);
    f.run_for(Duration::from_millis(40));
    (opener, popup)
}

/// New problem 1. The tab of a failed new window has no address the shell will load again:
/// its reload is recorded as a load of `about:blank`, and after a host failure its panel's
/// reload loads `about:blank`. Before the fixes both used the address in the bar.
#[test]
fn rc1_a_failed_new_window_keeps_its_address_through_reload_and_host_failure() {
    let mut f = fx(&[], Presentation::Frames);
    let (_opener, popup) = failed_window(&mut f);
    let dead = "https://refused.test/article/42";
    let t = f.tab(popup);
    eprintln!(
        "rc1: bar {:?}, error {:?}, cause {:?}, resume_url {:?}",
        t.nav.url(),
        t.nav.error(),
        t.nav.cause(),
        t.resume_url()
    );
    let resume = t.resume_url().map(str::to_owned);
    eprintln!("rc1: discard -> {:?}", f.shell.discard(popup));
    // The user presses reload on the error page.
    f.shell.reload(popup, NavCause::User).unwrap();
    let pending = f.tab(popup).nav.pending().map(|p| p.url.clone());
    eprintln!("rc1: reload of the live error tab: the record's pending address {pending:?}");
    f.run_for(Duration::from_millis(80));
    eprintln!("rc1: after it: bar {:?}, resume_url {:?}", f.tab(popup).nav.url(), f.tab(popup).resume_url());
    // Second round, a fresh fixture: the host fails under the error tab (visible).
    let mut g = fx(&[], Presentation::Frames);
    let (_o, popup2) = failed_window(&mut g);
    g.shell.test_command(popup2, Command::Test(json!({"exit": 9})));
    g.until(|s, _| s.tab(popup2).unwrap().panel.is_some().then_some(()));
    eprintln!("rc1: the host died: popup panel {:?}, resume_url {:?}", g.tab(popup2).panel, g.tab(popup2).resume_url());
    let before = loads(&g).len();
    // The user presses reload on the tab's panel.
    let reload = g.shell.reload(popup2, NavCause::User);
    g.until(|s, _| s.tab(popup2).unwrap().binding.is_some().then_some(()));
    g.run_for(Duration::from_millis(200));
    let after: Vec<_> = loads(&g).into_iter().skip(before).collect();
    eprintln!(
        "rc1: reload of the panel -> {reload:?}; the shell sent {after:?}; popup bar now {:?}",
        g.tab(popup2).nav.url()
    );
    let back = after.iter().any(|l| l.1 == dead);
    assert_eq!(pending.as_deref(), Some(dead), "a reload of the error tab is recorded as a load of another address");
    assert_eq!(resume.as_deref(), Some(dead), "the tab has no address to resume");
    assert!(back, "after a host failure the tab did not load its address again: {after:?}");
}

/// Control for rc1: the same failure in a tab the user opened and typed in keeps its address.
#[test]
fn rc0_a_failed_load_the_user_typed_keeps_its_address() {
    let mut f = fx(&[], Presentation::Frames);
    let tab = open(&mut f, "https://a.test/", true);
    let dead = "https://refused.test/down";
    f.shell.navigate(tab, dead, NavCause::User).unwrap();
    let nav = f.tab(tab).nav.pending().expect("pending").nav;
    f.run_for(Duration::from_millis(60));
    let t = f.target(tab);
    f.raw(tab, &[
        json!({"event": "commit", "target": t, "gen": 2, "nav": nav, "url": dead, "secure_content": false, "error": -105}),
        json!({"event": "load", "target": t, "gen": 2}),
    ]);
    f.committed(tab, 2);
    f.run_for(Duration::from_millis(40));
    let t = f.tab(tab);
    eprintln!(
        "rc0: the user's failed load: bar {:?}, error {:?}, cause {:?}, resume_url {:?}",
        t.nav.url(),
        t.nav.error(),
        t.nav.cause(),
        t.resume_url()
    );
    assert_eq!(t.resume_url(), Some(dead));
}

/// Finding 2 stays closed: in the same allowed window, an error document for an address the
/// shell did not issue (the page redirected) is never resumable, whatever its scheme.
#[test]
fn rc1_a_redirected_failure_in_a_new_window_is_never_resumable() {
    for redirected in ["https://elsewhere.test/phish", "file:///etc/passwd"] {
        let mut f = fx(&[], Presentation::Frames);
        let opener = open(&mut f, "https://news.test/", true);
        let target = f.target(opener);
        let asked = "https://refused.test/article/42";
        f.raw(
            opener,
            &[json!({"event": "new_window", "target": target, "gen": 1, "req": 7, "url": asked, "user_gesture": true})],
        );
        let generation = f.until(|_, e| {
            e.iter().find_map(|e| match e {
                ShellEvent::Prompt { kind: RequestKind::NewWindow, req: 7, generation, .. } => Some(*generation),
                _ => None,
            })
        });
        let popup = f.shell.open_window(opener, 7, generation, true).unwrap();
        f.wait_for_command(|_, c| c["cmd"] == "create" && c["url"] == asked);
        f.run_for(Duration::from_millis(60));
        let t = f.target(popup);
        f.raw(popup, &[
            json!({"event": "commit", "target": t, "gen": 1, "nav": 0, "url": redirected, "secure_content": false, "error": -105}),
            json!({"event": "load", "target": t, "gen": 1}),
        ]);
        f.committed(popup, 1);
        assert_eq!(f.tab(popup).resume_url(), None, "{redirected}");
    }
}

/// The typed-input refusal (finding 4 and its re-checks), as the integration lead decided
/// it: credentials refused wherever an address with user info appears (parsed, not
/// pattern-matched); local paths and non-web addresses refused only as the whole input.
/// Every input of the tabs-2 re-check's three problem lists and of the first re-check's
/// 49 + 20, each with its expected result.
/// What typed text becomes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expect {
    Credentials,
    LocalFile,
    Protocol,
    Load,
    Search,
}
use Expect::*;

/// Problem 1 of the tabs-2 re-check, passwords (`p2_credentials`): refused, except as noted.
const TABS2_PASSWORDS: [(&str, Expect); 55] = [
    ("https://alice:hunter2@intranet.test/@team/pkg", Credentials),
    ("https://alice:hunter2@registry.intranet.test/@scope%2Fpkg", Credentials),
    ("https://alice:hunter2@intranet.test/x@", Credentials),
    ("https://alice:hunter2@intranet.test/?next=@", Credentials),
    ("https://alice:hunter2@intranet.test/#@", Credentials),
    ("alice:hunter2@intranet.test/@team", Credentials),
    ("git clone https://alice:hunter2@git.intranet.test/@team/repo.git", Credentials),
    ("https://alice:hunter2@", Credentials),
    ("alice:hunter2@", Credentials),
    ("https://alice:hunter2@_dmarc.intranet.test/", Credentials),
    ("https://alice:hunter2@-intranet.test/", Credentials),
    ("https://alice:hunter2@.intranet.test/", Credentials),
    ("https://alice:hunter2@%69ntranet.test/", Credentials),
    ("https://alice:hunter2@\u{200b}intranet.test/", Credentials),
    ("https://alice:hunter2@\u{2060}intranet.test/", Credentials),
    ("https://alice:hunter2@\u{feff}intranet.test/", Credentials),
    ("https://alice:hunter2\u{200b}@intranet.test/", Credentials),
    ("https://alice\u{200b}:hunter2@intranet.test/", Credentials),
    ("https://alice:hunter2@\tintranet.test/", Credentials),
    ("https://alice:hunter2@\nintranet.test/", Credentials),
    ("https://alice:hunter2\n@intranet.test/", Credentials),
    ("https://alice:\nhunter2@intranet.test/", Credentials),
    ("https://alice\t:hunter2@intranet.test/", Credentials),
    ("https://\nalice:hunter2@intranet.test/", Credentials),
    ("https://alice%253Ahunter2@intranet.test/", Credentials),
    ("alice%253Ahunter2%2540intranet.test", Search), // not a working credential to any parser (double encoding, entity, look-alike colon)
    ("https://alice:hunter2%2540intranet.test/", Search), // not a working credential to any parser (double encoding, entity, look-alike colon)
    ("https://alice&#58;hunter2@intranet.test/", Search), // not a working credential to any parser (double encoding, entity, look-alike colon)
    ("https://alice%3ahunter2%40intranet.test/", Credentials),
    ("alice∶hunter2@intranet.test", Search), // not a working credential to any parser (double encoding, entity, look-alike colon)
    ("alice꞉hunter2@intranet.test", Search), // not a working credential to any parser (double encoding, entity, look-alike colon)
    ("aliceːhunter2@intranet.test", Search), // not a working credential to any parser (double encoding, entity, look-alike colon)
    ("alice։hunter2@intranet.test", Search), // not a working credential to any parser (double encoding, entity, look-alike colon)
    ("alice:hunter2﹫intranet.test", Credentials),
    ("alice:hunter2＠intranet.test", Credentials),
    ("https∶//alice∶hunter2@intranet.test/", Search), // not a working credential to any parser (double encoding, entity, look-alike colon)
    ("https:∕∕alice:hunter2@intranet.test/", Credentials),
    ("https://alice:hunter2@[::1]/", Credentials),
    ("alice:hunter2@[::1]:8080", Credentials),
    ("http://alice:hunter2@[fe80::1%25en0]/", Credentials),
    ("http://alice@[::1]/", Credentials),
    ("data:text/plain,https://alice:hunter2@intranet.test/", Credentials),
    ("blob:https://alice:hunter2@intranet.test/1", Credentials),
    ("url=https://alice:hunter2@intranet.test/", Credentials),
    ("[https://alice:hunter2@intranet.test/]", Credentials),
    ("{https://alice:hunter2@intranet.test/}", Credentials),
    ("((https://alice:hunter2@intranet.test/))", Credentials),
    ("\"'https://alice:hunter2@intranet.test/'\"", Credentials),
    ("curl -u alice:hunter2 https://intranet.test/", Search), // decided: `-u name:secret` is a word, not an address; searches
    ("curl --user=alice:hunter2 https://intranet.test/", Search), // decided: `-u name:secret` is a word, not an address; searches
    ("curl -u alice:20262026 https://intranet.test/", Search), // decided: `-u name:secret` is a word, not an address; searches
    ("curl -u alice:hunter2/Zm9v= https://intranet.test/", Search), // decided: `-u name:secret` is a word, not an address; searches
    ("curl -u 'alice:hunter2' https://intranet.test/", Search), // decided: `-u name:secret` is a word, not an address; searches
    ("curl -u alice:hunter2 intranet", Search), // decided: `-u name:secret` is a word, not an address; searches
    ("curl -u alice@corp:hunter2 https://intranet.test/", Search), // decided: `-u name:secret` is a word, not an address; searches
];

/// Problem 3 of the tabs-2 re-check, local paths (`p2_local_paths`): refused as the whole input; inside a longer word, searched (decided boundary).
const TABS2_PATHS: [(&str, Expect); 48] = [
    ("data:text/plain,/Users/alice/tax-2026.pdf", Search), // decided: a path inside a word or a relative path searches
    ("data:text/html,file:///Users/alice/tax-2026.pdf", Search), // decided: a path inside a word or a relative path searches
    ("blob:file:///Users/alice/tax-2026.pdf", LocalFile),
    ("jar:file:///Users/alice/tax-2026.zip!/a", LocalFile),
    ("url=file:///Users/alice/tax-2026.pdf", Search), // decided: a path inside a word or a relative path searches
    ("x:/Users/alice/tax-2026.pdf", LocalFile),
    ("path=/Users/alice/tax-2026.pdf", Search), // decided: a path inside a word or a relative path searches
    ("--out=/Users/alice/tax-2026", Search),    // decided: a path inside a word or a relative path searches
    ("--config=/Users/alice/.aws/credentials", Search), // decided: a path inside a word or a relative path searches
    ("PATH=/Users/alice/bin", Search),          // decided: a path inside a word or a relative path searches
    ("[/Users/alice/tax-2026.pdf]", LocalFile),
    ("{/Users/alice/tax-2026}", LocalFile),
    ("\"path\":\"/Users/alice/tax-2026.pdf\"", Search), // decided: a path inside a word or a relative path searches
    ("cat</Users/alice/tax-2026", Search),              // decided: a path inside a word or a relative path searches
    ("%252FUsers%252Falice%252Ftax-2026.pdf", Search),  // decided: a path inside a word or a relative path searches
    ("%7E/Documents/tax-2026.pdf", LocalFile),
    ("%66ile:///Users/alice/tax-2026.pdf", Search), // decided: a path inside a word or a relative path searches
    ("file%3A%2F%2F%2FUsers%2Falice%2Ftax-2026.pdf", LocalFile),
    ("%2e%2e/alice/tax-2026", LocalFile),
    ("\u{200b}/Users/alice/tax-2026", LocalFile),
    ("/\u{200b}Users/alice/tax-2026", LocalFile),
    ("fi\u{200b}le:///Users/alice/tax-2026.pdf", LocalFile),
    ("∕Users∕alice∕tax-2026", LocalFile),
    ("⁄Users⁄alice⁄tax-2026", LocalFile),
    ("／Users／alice／tax-2026", LocalFile),
    ("∖∖nas∖alice∖tax-2026", Search), // decided: a path inside a word or a relative path searches
    ("file꞉///Users/alice/tax-2026.pdf", Search), // decided: a path inside a word or a relative path searches
    ("/Users/alice\t/tax-2026", LocalFile),
    ("/Users\n/alice/tax-2026", LocalFile),
    ("/Users/alice/tax-2026", LocalFile),
    ("/data/alice/tax-2026", LocalFile),
    ("/run/media/alice/usb/tax-2026", LocalFile),
    ("/nix/store/alice-tax-2026", LocalFile),
    ("/Shared/alice/tax-2026", LocalFile),
    ("$HOME/Documents/tax-2026", Search), // decided: a path inside a word or a relative path searches
    (".ssh/id_alice", Search),            // decided: a path inside a word or a relative path searches
    ("Documents/tax 2026/tax-2026", Search), // decided: a path inside a word or a relative path searches
    ("Documents\\tax-2026.pdf", Search),  // decided: a path inside a word or a relative path searches
    (".\\Documents\\tax-2026.pdf", LocalFile),
    ("%USERPROFILE%\\tax-2026.pdf", Search), // decided: a path inside a word or a relative path searches
    ("rsync://nas/alice/tax-2026.pdf", Protocol),
    ("webdav://nas/alice/tax-2026.pdf", Protocol),
    ("davs://nas/alice/tax-2026.pdf", Protocol),
    ("tftp://nas/alice/tax-2026.pdf", Protocol),
    ("s3://alice-bucket/tax-2026.pdf", Protocol),
    ("vnc://alice-mac.local", Protocol),
    ("FTP：//nas/alice/tax-2026.pdf", Protocol),
    ("view-source:view-source:ftp://nas/alice/tax-2026.pdf", Protocol),
];

/// Problem 1 of the tabs-2 re-check, ordinary addresses with `@`, `~` or paths in them: load.
const TABS2_ADDRESSES: [(&str, Expect); 14] = [
    ("https://cdn.example.test/npm/widget@1.2.3/dist/widget.js", Load),
    ("cdn.example.test/widget@2", Load),
    ("https://example.com/unsubscribe?email=sam@example.org", Load),
    ("https://photos.example.test/people/12345@N01/", Load),
    ("https://social.example.test/@sam@other.example.test", Load),
    ("https://example.com/@sam", Load),
    ("https://example.com/maps/@52.37,4.89,15z", Load),
    ("https://example.com/a:b/c@d", Load),
    ("https://example.com/files/report.pdf", Load),
    ("https://example.com/~sam/index.html", Load),
    ("https://example.com/?q=/etc/hosts", Load),
    ("https://example.com/?next=file:///x", Load),
    ("example.com/a/../b", Load),
    ("localhost:3000/users/sam@example.com", Load),
];

/// Problem 2 of the tabs-2 re-check, ordinary searches (`p2_false_positives`): search.
const TABS2_SEARCHES: [(&str, Expect); 43] = [
    ("ssh: connect to host example.com port 22: Connection refused", Search),
    ("ssh: Could not resolve hostname", Search),
    ("ftp: command not found", Search),
    ("file: command linux", Search),
    ("what does \\n mean", Search),
    ("\\frac latex", Search),
    ("regex \\d+ meaning", Search),
    ("how to edit /etc/hosts", Search),
    ("what is /dev/null", Search),
    ("chmod 755 /var/www", Search),
    ("./configure: command not found", Search),
    ("cannot find module './widget'", Search),
    ("#include <sys/types.h>", Search),
    ("bits/stdc++.h", Search),
    ("sys/socket.h not found", Search),
    ("src/main.rs", Search),
    ("React/Vue.js comparison", Search),
    ("50mm f/1.8G review", Search),
    ("~30km/h in mph", Search),
    ("a ~ b meaning", Search),
    ("vue.js v-bind:class", Search),
    ("docker.io nginx:latest", Search),
    ("zoom.example 10:30am meeting", Search),
    ("example.com filetype:pdf", Search),
    ("site:example.com filetype:pdf", Search),
    ("from:sam@example.com", Search),
    ("mailto:sam@example.com", Search),
    ("user:pass@host url syntax", Search),
    ("git@git.example.test:team/repo.git", Search),
    ("scp notes.txt sam@host:/tmp", Search),
    ("// @ts-ignore meaning", Search),
    ("fatal error: openssl/ssl.h: No such file or directory", Search),
    ("ENOENT: no such file or directory, open '/home/sam/app/package.json'", Search),
    ("n/a", Search),
    ("w/o", Search),
    ("km/h", Search),
    ("he/him", Search),
    ("12/25/2026", Search),
    ("1/2.5 inch sensor", Search),
    ("U.S./Canada border", Search),
    ("@types/node", Search),
    ("C:\\ drive full", Search),
    ("tilde ~ key", Search),
];

/// The first re-check's 49 inputs, at the new boundary (changed rows marked).
const RECHECK_49: [(&str, Expect); 49] = [
    ("https://alice:hunter2@intranet.test/", Credentials),
    ("alice:hunter2@intranet.test", Credentials),
    ("ftp://alice:hunter2@files.test/x", Credentials),
    ("file:///Users/alice/Documents/tax-2026.pdf", LocalFile),
    ("HTTPS://alice:hunter2@intranet.test/", Credentials),
    ("https:alice:hunter2@intranet.test/", Credentials),
    ("https:/alice:hunter2@intranet.test/", Credentials),
    ("https:\\\\alice:hunter2@intranet.test\\", Credentials),
    ("https:///alice:hunter2@intranet.test/", Credentials),
    ("//alice:hunter2@intranet.test/", Credentials),
    ("https：//alice:hunter2@intranet.test/", Credentials),
    ("postgres://alice:hunter2@db.intranet.test/prod", Credentials),
    ("view-source:https://alice:hunter2@intranet.test/", Credentials),
    ("ssh alice:hunter2@intranet.test", Credentials),
    ("https://alice%3Ahunter2@intranet.test/", Credentials),
    ("alice%3Ahunter2@intranet.test", Credentials),
    ("https://alice:hunter2@bücher.test/", Credentials),
    ("alice:hunter2@bücher.test", Credentials),
    ("alice:hunter2＠intranet.test", Credentials),
    ("https://alice:hunter2%40intranet.test/", Credentials),
    ("alice@intranet.test", Search),
    ("alice@intranet.test/reset", Search),
    ("alice:@intranet.test", Search),
    (":hunter2@intranet.test", Credentials),
    ("\"https://alice:hunter2@intranet.test/\"", Credentials),
    ("<https://alice:hunter2@intranet.test/>", Credentials),
    ("git clone https://alice:hunter2@git.intranet.test/repo.git", Credentials),
    ("curl -u alice:hunter2 https://intranet.test/", Search), // CHANGED: was refused; decided boundary, searches
    ("see https://alice:hunter2@intranet.test/ please", Credentials),
    ("/Users/alice/Documents/tax-2026.pdf", LocalFile),
    ("~/Documents/tax-2026.pdf", LocalFile),
    ("~alice/Documents/tax-2026.pdf", LocalFile),
    ("FILE:/Users/alice/tax-2026.pdf", LocalFile),
    ("file:tax-2026.pdf", LocalFile),
    (" file:///Users/alice/tax-2026.pdf", LocalFile),
    ("C:\\Users\\alice\\tax-2026.pdf", LocalFile),
    ("c:/Users/alice/tax-2026.pdf", LocalFile),
    ("\\\\nas\\alice\\tax-2026.pdf", LocalFile),
    ("\\Users\\alice\\tax-2026.pdf", LocalFile),
    ("\"C:\\Users\\alice\\tax-2026.pdf\"", LocalFile),
    ("'/Users/alice/Documents/tax-2026.pdf'", LocalFile),
    ("\"/Users/alice/Documents/tax-2026.pdf\"", LocalFile),
    ("Documents/tax-2026.pdf", Search), // CHANGED: was refused; decided boundary, searches
    ("//nas/alice/tax-2026.pdf", LocalFile),
    ("smb://nas/alice/tax-2026.pdf", Protocol),
    ("view-source:file:///Users/alice/tax-2026.pdf", LocalFile),
    ("open /Users/alice/Documents/tax-2026.pdf", Search), // CHANGED: was refused; decided boundary, searches
    ("%2FUsers%2Falice%2Ftax-2026.pdf", LocalFile),
    ("/Users/alice/My\\ File tax-2026.pdf", LocalFile),
];

/// The first re-check's 20 ordinary searches: still search.
const RECHECK_20: [(&str, Expect); 20] = [
    ("email me at a@b.com", Search),
    ("alice@example.com", Search),
    ("rust borrow checker", Search),
    ("10:30 meeting", Search),
    ("what is a 3:2 ratio", Search),
    ("re:invent 2026", Search),
    ("c++ std::vector", Search),
    ("python:3.12 docs", Search),
    ("/r/rust", Search),
    ("and/or grammar", Search),
    ("1/2 cup sugar", Search),
    ("AC/DC", Search),
    ("TCP/IP basics", Search),
    ("50% off shoes", Search),
    ("C# tutorial", Search),
    ("html <br> tag", Search),
    ("node.js vs deno", Search),
    ("weather in amsterdam", Search),
    ("\"quoted phrase\" search", Search),
    ("how to say hello in dutch", Search),
];

/// Re-check 2b (`m1-tabs-2b-recheck.md`): its problem lists.
const RECHECK_2B: [(&str, Expect); 58] = [
    // Problem 2: a web scheme glued to an option, a number or a date.
    ("curl -xhttp://alice:hunter2@proxy.intranet.test:3128 https://example.test/", Credentials),
    ("curl -Uhttps://alice:hunter2@intranet.test/ x", Credentials),
    ("1.https://alice:hunter2@intranet.test/", Credentials),
    ("2026-12-11https://alice:hunter2@intranet.test/", Credentials),
    // Its other working credentials, refused before and after.
    ("see:https://alice:hunter2@intranet.test/", Credentials),
    ("url=https://alice:hunter2@intranet.test/", Credentials),
    ("git+https://alice:hunter2@git.intranet.test/team/repo.git", Credentials),
    ("pip install pkg@git+https://alice:hunter2@git.intranet.test/team/pkg.git", Credentials),
    ("https:alice:hunter2@intranet.test", Credentials),
    ("https:/alice:hunter2@intranet.test/", Credentials),
    ("https:\\\\alice:hunter2@intranet.test\\x", Credentials),
    ("HtTpS://Alice:Hunter2@Intranet.Test/", Credentials),
    ("https://alice:hunter2@intranet.test:8443/@team/pkg?next=@#@", Credentials),
    ("https://:hunter2@intranet.test/", Credentials),
    ("https://alice:p@ss:w0rd@intranet.test/", Credentials),
    ("https://alice:hunter2@[fd00::1]:8443/", Credentials),
    ("https://alice:hunter2@0x7f.1/", Credentials),
    ("https://alice:hunter2@b\u{fc}cher.test/", Credentials),
    ("https://alice:h\u{fc}nter2@intranet.test/", Credentials),
    ("wss://alice:hunter2@intranet.test/socket", Credentials),
    ("postgres://alice:hunter2@db.intranet.test:5432/app", Credentials),
    ("redis://:hunter2@cache.intranet.test:6379/0", Credentials),
    ("alice:hunter2@intranet.test:8443/x", Credentials),
    (":hunter2@intranet.test", Credentials),
    ("alice:hunter2@intranet.test/caf\u{e9}", Credentials),
    // CHANGED: was LocalFile; `file:` before no path is the user `file` with a password.
    ("file:hunter2@intranet.test", Credentials),
    ("https://alice:hunter2@\u{a0}intranet.test/", Credentials),
    ("https://alice:hunter2\r\n@intranet.test/", Credentials),
    // Decided boundary (integration lead, re-check 2b): a user named like one of the
    // mail-like schemes (`news`, `to`, …) is read as that scheme and searches.
    ("news:hunter2@intranet.test", Search),
    ("to:hunter2@intranet.test/x", Search),
    // Problem 3: sentences that start with a system path, `~/` or a protocol name search
    // (the nine the integration lead listed, then the re-check's others).
    ("/usr/bin/ld: cannot find -lssl", Search),
    ("/usr/bin/env: 'python': No such file or directory", Search),
    ("/dev/null meaning", Search),
    ("/etc/nginx/nginx.conf syntax", Search),
    ("~/.bashrc vs ~/.bash_profile", Search),
    ("~/.ssh/config example", Search),
    ("s3:GetObject access denied", Search),
    ("ssh:notty", Search),
    ("file:line macro rust", Search),
    ("/etc/hosts file location mac", Search),
    ("/var/run/docker.sock permission denied", Search),
    ("/proc/cpuinfo flags explained", Search),
    ("/usr/bin/env python3", Search),
    ("/bin/sh: 1: widget: not found", Search),
    ("s3:GetObject", Search),
    ("ftp:21 port", Search),
    ("/r/rust", Search),
    // Paths as the whole input stay refused: user directories with spaces, system
    // directories without, `~/` ending in a file name, protocols with `//`, `file:` paths.
    ("/Users/alice/My Documents/tax 2026.pdf", LocalFile),
    ("/home/alice", LocalFile),
    ("/data/alice/tax-2026", LocalFile),
    ("~/Documents/tax 2026.pdf", LocalFile),
    ("/etc/hosts", LocalFile),
    ("/dev/null", LocalFile),
    ("/Volumes/Backup Disk/alice/tax 2026.pdf", LocalFile),
    ("s3://alice-private/tax-2026.pdf", Protocol),
    ("ssh://build.intranet.test", Protocol),
    ("file:/Users/alice/tax-2026.pdf", LocalFile),
    ("file:C:/Users/alice/tax-2026.pdf", LocalFile),
];

fn outcome(text: &str) -> Expect {
    match interpret(text, &Settings::default().search) {
        Some(Interpretation::Refused(Refused::Credentials)) => Credentials,
        Some(Interpretation::Refused(Refused::LocalFile)) => LocalFile,
        Some(Interpretation::Refused(Refused::Protocol)) => Protocol,
        Some(Interpretation::Address(_)) => Load,
        Some(Interpretation::Search { .. }) | None => Search,
    }
}

#[test]
fn rc4_typed_input_table() {
    let mut wrong = Vec::new();
    let mut counts = std::collections::BTreeMap::new();
    for (name, table) in [
        ("tabs-2 passwords", &TABS2_PASSWORDS[..]),
        ("tabs-2 paths", &TABS2_PATHS[..]),
        ("tabs-2 addresses", &TABS2_ADDRESSES[..]),
        ("tabs-2 searches", &TABS2_SEARCHES[..]),
        ("re-check 49", &RECHECK_49[..]),
        ("re-check 20", &RECHECK_20[..]),
        ("re-check 2b", &RECHECK_2B[..]),
    ] {
        for (text, want) in table {
            let got = outcome(text);
            let kind = match got {
                Credentials | LocalFile | Protocol => "refused",
                Load => "loaded",
                Search => "searched",
            };
            *counts.entry(kind).or_insert(0) += 1;
            if got != *want {
                wrong.push(format!("{name}: {text:?}: want {want:?}, got {got:?}"));
            }
        }
    }
    eprintln!("rc4: {counts:?}");
    assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), wrong.join("\n"));
    // Long input: the password after 50,000 words, and after a 200 kB word.
    let long_words = format!("{} https://alice:hunter2@intranet.test/", "word ".repeat(50_000));
    let long_word = format!("{}https://alice:hunter2@intranet.test/", "a".repeat(200_000));
    assert_eq!(outcome(&long_words), Credentials);
    assert_eq!(outcome(&long_word), Credentials);
    // A search the user asks for with `?` stays one, whatever it contains.
    assert_eq!(outcome("?/Users/alice/notes.txt"), Search);
    // A multi-byte character before a `scheme://` inside a word (found by the property test).
    assert_eq!(outcome("alice:pw@%é://"), Search, "no host the bar would load");
    assert_eq!(outcome("é://x"), Search);
    // A percent-encoded byte in a host next to a capital (an idna_adapter assertion).
    let _ = outcome("view-source:\u{ff20}A%AA");
    let _ = outcome("https://alice:pw@A%AA/");
}

/// Re-check 2b, problem 1: one word with many `scheme://` in it (a pasted minified file)
/// costs time linear in its length, also through `suggestions` on every keystroke. Before
/// the fix each `://` re-parsed the rest of the word: 100 kB of `a://` took 10 s (release).
#[test]
fn rc2b_one_word_with_many_addresses_is_linear() {
    let mb = 1_000_000;
    let schemes = "a://".repeat(mb / 4);
    let schemes_then_password = format!("{schemes}https://alice:hunter2@intranet.test/");
    let json_unit = "\"u\":\"https://cdn.example.test/a.js\",";
    let json = format!("{{{}}}", json_unit.repeat(mb / json_unit.len()));
    let urls = "https://a.test/x,".repeat(mb / 17);
    // Release: 100 ms; debug builds (the url crate unoptimised) get a generous bound.
    let bound = if cfg!(debug_assertions) { Duration::from_secs(5) } else { Duration::from_millis(100) };
    for (name, text, want) in [
        // As the whole input `a://…` is a drive (`a:/…`), as `c:/Users/…` is.
        ("1 MB of a://", &schemes, Some(LocalFile)),
        ("1 MB of a://, then a password", &schemes_then_password, Some(Credentials)),
        ("1 MB of minified JSON with addresses", &json, Some(Search)),
        // One long https address (commas are path characters); only its time is checked here.
        ("1 MB of https://a.test/x,", &urls, None),
    ] {
        let started = std::time::Instant::now();
        let got = outcome(text);
        let took = started.elapsed();
        eprintln!("rc2b timing: {name}: {took:?}");
        if let Some(want) = want {
            assert_eq!(got, want, "{name}");
        }
        assert!(took < bound, "{name}: {took:?}, bound {bound:?}");
    }
}

/// Re-check 2b, problem 1: a percent-encoded capital or non-ASCII byte in a host reached the
/// `idna_adapter` debug assertion (no ASCII capital in a host it maps) in debug builds.
#[test]
fn rc2b_percent_encoded_host_bytes_do_not_panic() {
    assert_eq!(outcome("https://alice:hunter2@%5a%c3%a9.test/"), Credentials);
    assert_eq!(outcome("https://alice:hunter2@%41.test/"), Credentials);
    for text in ["https://%41%aa", "x@%41%aa https://example.test/", "https://%5A%c3%a9.test/", "%41%aa.test/x"] {
        assert_ne!(outcome(text), Load, "{text:?}");
    }
}
