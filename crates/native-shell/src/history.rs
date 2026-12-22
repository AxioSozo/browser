//! Browsing history in SQLite: one database **per identity**, written only from the shell's
//! own navigation record.
//!
//! - **What is written.** A visit is recorded only from a cross-document commit the shell
//!   applied to a tab's navigation record ([`History::record_commit`] takes the [`Tab`],
//!   never an address): the committed address and the shell's cause. Never from an engine's
//!   claim (a `nav_start`, a pending navigation, a `url` the shell refused, a title alone).
//!   Not recorded: an engine error document (an opaque document, §4, §16), `about:blank`,
//!   and same-document address changes (a page could write thousands with `pushState`).
//! - **Per identity (I2).** Each identity has its own database file in its own profile
//!   directory, and [`Histories`] routes every call by the tab's identity. One identity's
//!   history therefore cannot appear in another's suggestions by any query: there is no
//!   query that spans two files.
//! - **Causes.** A typed address gets typed credit only when the user typed it ([`Typed`]).
//!   An agent's load and a `restore` are recorded, but never as typed and with little
//!   weight (contract §15.5: an agent's load is never credited as typed).
//! - **Frecency** (Firefox's idea, simplified): the average bonus of the last 10 visits
//!   (by age and cause) times the number of visits, recomputed for a place whenever its
//!   visits change.
//! - **Clearing**: everything, or the visits in a time range; places left without a visit
//!   go too, and the others get their frecency again. The file is vacuumed after a full
//!   clear, so cleared rows do not stay readable in free pages.
//! - **Read as untrusted.** The file is the user's and other programs can write it: every
//!   row read is checked again ([`origin::loadable`] address within the URL bound, title
//!   cut to 1,024 UTF-16 units), and a row the shell would not have written is skipped. A
//!   damaged file is set aside as `history.sqlite.damaged-<ms>` (kept, never deleted) and
//!   history starts again (review finding 6).
//! - **Slim.** A small page cache (128 KiB), no memory map, WAL. What this costs the shell
//!   is measured by `examples/t2_probe.rs` (README).

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};

use crate::core::Tab;
use crate::nav::NavCause;
use crate::origin;

pub use crate::history_types::{Place, Suggestion, Typed};

#[path = "history_top.rs"]
mod top;

/// A visit cause as stored (the column `cause`).
fn cause_code(cause: NavCause, typed: Typed) -> i64 {
    match (cause, typed) {
        (NavCause::User, Typed::Yes) => 1,
        (NavCause::User, Typed::No) => 2,
        (NavCause::Page, _) => 3,
        (NavCause::Agent, _) => 4,
        (NavCause::Restore, _) => 5,
    }
}

/// Bonus of a visit by cause, in percent.
const CAUSE_BONUS_SQL: &str = "CASE cause WHEN 1 THEN 200 WHEN 2 THEN 120 WHEN 3 THEN 100 ELSE 25 END";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS places (
  id INTEGER PRIMARY KEY,
  url TEXT NOT NULL UNIQUE,
  title TEXT NOT NULL DEFAULT '',
  visit_count INTEGER NOT NULL DEFAULT 0,
  typed_count INTEGER NOT NULL DEFAULT 0,
  last_visit INTEGER NOT NULL DEFAULT 0,
  frecency REAL NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS visits (
  id INTEGER PRIMARY KEY,
  place INTEGER NOT NULL REFERENCES places(id) ON DELETE CASCADE,
  at INTEGER NOT NULL,
  cause INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS visits_place_at ON visits(place, at);
CREATE INDEX IF NOT EXISTS visits_at ON visits(at);
";

/// The schema version in `PRAGMA user_version`.
const SCHEMA_VERSION: i64 = 2;
/// Titles are stored at most this long (the control channel's bound, §7.4 rule 7).
const MAX_TITLE: usize = 1024;

/// Makes `dir` (0700) and `file` (0600) private, creating them if needed.
fn private_files(dir: &Path, file: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    drop(std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(file)?);
    std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600))?;
    for journal in ["-wal", "-shm", "-journal"] {
        let mut name = file.as_os_str().to_owned();
        name.push(journal);
        match std::fs::set_permissions(&name, std::fs::Permissions::from_mode(0o600)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            other => other?,
        }
    }
    Ok(())
}

/// One identity's history.
pub struct History {
    conn: Connection,
    /// What the text typed so far found, for the next key.
    typed: RefCell<Option<top::Memo>>,
    /// Whether the file has the indexes [`top`] reads: not a newer shell's, nor one on a full disk.
    indexed: bool,
}

impl History {
    /// Opens (or creates) `<dir>/history.sqlite`. The directory is made 0700 and the
    /// database 0600 (SQLite gives its `-wal` and `-shm` files the database's mode), also
    /// when an older build made them with the default mode.
    pub fn open(dir: &Path) -> rusqlite::Result<History> {
        let path = dir.join("history.sqlite");
        private_files(dir, &path).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        let conn = Connection::open(&path)?;
        History::setup(conn, true)
    }

    pub fn open_in_memory() -> rusqlite::Result<History> {
        History::setup(Connection::open_in_memory()?, false)
    }

    fn setup(conn: Connection, file: bool) -> rusqlite::Result<History> {
        conn.execute_batch(
            "PRAGMA cache_size = -128; PRAGMA mmap_size = 0; PRAGMA foreign_keys = ON; PRAGMA secure_delete = ON;",
        )?;
        if file {
            conn.pragma_update(None, "journal_mode", "WAL")?;
            conn.pragma_update(None, "synchronous", "NORMAL")?;
        }
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            // A newer shell's file: read it, never change its schema.
            return Ok(History { conn, typed: RefCell::default(), indexed: false });
        }
        conn.execute_batch(SCHEMA)?;
        // The indexes only make suggestions fast: a full disk must not cost the user history itself.
        let indexed = conn.execute_batch(&top::schema()).is_ok();
        conn.pragma_update(None, "user_version", if indexed { SCHEMA_VERSION } else { version.max(1) })?;
        Ok(History { conn, typed: RefCell::default(), indexed })
    }

    /// Records the commit `tab` just applied, if it is one that history keeps. Call it on
    /// [`crate::ShellEvent::Committed`] for that tab. `typed`: the user typed or picked this
    /// address (only counted for a `User` cause). Returns whether a visit was written.
    pub fn record_commit(&mut self, tab: &Tab, typed: Typed, at_ms: i64) -> rusqlite::Result<bool> {
        let nav = &tab.nav;
        let Some(cause) = nav.cause() else { return Ok(false) };
        if nav.generation() == 0 || nav.error().is_some() || nav.origin() == "null" || nav.url().is_empty() {
            return Ok(false);
        }
        let typed = if cause == NavCause::User { typed } else { Typed::No };
        self.record(nav.url(), cause, typed, at_ms)?;
        Ok(true)
    }

    /// Writes one visit of `url`, which must be a committed address the shell shows.
    fn record(&mut self, url: &str, cause: NavCause, typed: Typed, at_ms: i64) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO places (url, visit_count, typed_count, last_visit) VALUES (?1, 1, ?2, ?3)
             ON CONFLICT(url) DO UPDATE SET visit_count = visit_count + 1, typed_count = typed_count + ?2,
               last_visit = max(last_visit, ?3)",
            params![url, (typed == Typed::Yes) as i64, at_ms],
        )?;
        let place: i64 = tx.query_row("SELECT id FROM places WHERE url = ?1", [url], |r| r.get(0))?;
        tx.execute(
            "INSERT INTO visits (place, at, cause) VALUES (?1, ?2, ?3)",
            params![place, at_ms, cause_code(cause, typed)],
        )?;
        update_frecency(&tx, place, at_ms)?;
        tx.commit()
    }

    /// For `examples/t2_probe.rs` only: a page visit of `url` without a tab.
    #[doc(hidden)]
    pub fn record_visit_for_probe(&mut self, url: &str, at_ms: i64) -> rusqlite::Result<()> {
        self.record(url, NavCause::Page, Typed::No, at_ms)
    }

    /// The committed document of `tab` has this title now (a page's text, display only).
    /// Only a place the shell already recorded gets it.
    pub fn set_title(&mut self, tab: &Tab) -> rusqlite::Result<()> {
        let title: String = tab.title.chars().filter(|c| !c.is_control()).take(MAX_TITLE).collect();
        self.conn
            .execute("UPDATE places SET title = ?2 WHERE url = ?1 AND title != ?2", params![tab.nav.url(), title])?;
        Ok(())
    }

    /// Suggestions for typed `text`: places whose address or title contains it, those whose
    /// host starts with it first, then by frecency.
    pub fn suggest(&self, text: &str, limit: usize) -> rusqlite::Result<Vec<Suggestion>> {
        let text = text.trim().to_lowercase();
        if text.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let (pattern, want) = (like_escape(&text), limit.saturating_mul(4));
        // Anything the fast way cannot read (a row another program wrote, an index that is gone) is
        // left to the query over the whole table, which skips such a row alone.
        let fast = if self.indexed { top::top(&self.conn, &self.typed, &text, &pattern, want).ok() } else { None };
        let rows = match fast {
            Some(rows) => rows,
            None => self.suggest_by_full_query(&pattern, want)?,
        };
        let mut out = Vec::new();
        for mut row in rows.into_iter().flatten() {
            if !written_by_us(&row.url) {
                continue;
            }
            row.title = cut_title(row.title);
            out.push(row);
            if out.len() == limit {
                break;
            }
        }
        Ok(out)
    }

    /// The rows [`top`] gives, by one query over the whole table: for a newer shell's file, and to test against.
    fn suggest_by_full_query(&self, pattern: &str, want: usize) -> rusqlite::Result<Vec<Option<Suggestion>>> {
        // Bounded in the query (a row of megabytes is never read whole), checked after it.
        let mut statement = self.conn.prepare(
            "SELECT url, substr(title, 1, 1024), frecency FROM places
             WHERE visit_count > 0 AND length(CAST(url AS BLOB)) <= 8192 AND (url LIKE '%' || ?1 || '%' ESCAPE '\\' OR lower(title) LIKE '%' || ?1 || '%' ESCAPE '\\')
             ORDER BY (url LIKE 'http%://' || ?1 || '%' ESCAPE '\\' OR url LIKE 'http%://www.' || ?1 || '%' ESCAPE '\\') DESC,
                      frecency DESC, last_visit DESC, id
             LIMIT ?2",
        )?;
        let rows = statement.query_map(params![pattern, i64::try_from(want).unwrap_or(i64::MAX)], |r| {
            Ok(Suggestion {
                url: r.get(0)?,
                title: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                frecency: r.get(2)?,
            })
        })?;
        Ok(rows.map(Result::ok).collect())
    }

    /// Clears all of this identity's history.
    pub fn clear(&mut self) -> rusqlite::Result<()> {
        *self.typed.get_mut() = None;
        self.conn.execute_batch("DELETE FROM visits; DELETE FROM places;")?;
        // Free pages would still hold the rows (secure_delete zeroes them; vacuum shrinks).
        self.conn.execute_batch("VACUUM;")?;
        self.checkpoint()
    }

    /// Moves the write-ahead log into the database and empties it, so cleared rows are in
    /// no file: `secure_delete` zeroes them in the database, and the log's older frames,
    /// which still hold them, are cut away (review finding 3).
    fn checkpoint(&mut self) -> rusqlite::Result<()> {
        let journal: String = self.conn.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
        if !journal.eq_ignore_ascii_case("wal") {
            return Ok(());
        }
        let busy: i64 = self.conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
        if busy != 0 {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                Some("the write-ahead log could not be emptied".into()),
            ));
        }
        Ok(())
    }

    /// Clears the visits in `[from_ms, to_ms)`. A place left without visits goes; the others
    /// get their counts and frecency from the visits that remain.
    pub fn clear_range(&mut self, from_ms: i64, to_ms: i64, now_ms: i64) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        let touched: Vec<i64> = {
            let mut s = tx.prepare("SELECT DISTINCT place FROM visits WHERE at >= ?1 AND at < ?2")?;
            let rows = s.query_map(params![from_ms, to_ms], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        tx.execute("DELETE FROM visits WHERE at >= ?1 AND at < ?2", params![from_ms, to_ms])?;
        for place in touched {
            let left: i64 = tx.query_row("SELECT count(*) FROM visits WHERE place = ?1", [place], |r| r.get(0))?;
            if left == 0 {
                tx.execute("DELETE FROM places WHERE id = ?1", [place])?;
                continue;
            }
            tx.execute(
                "UPDATE places SET visit_count = ?2,
                   typed_count = (SELECT count(*) FROM visits WHERE place = ?1 AND cause = 1),
                   last_visit = (SELECT max(at) FROM visits WHERE place = ?1) WHERE id = ?1",
                params![place, left],
            )?;
            update_frecency(&tx, place, now_ms)?;
        }
        tx.commit()?;
        self.checkpoint()
    }

    /// Recomputes every place's frecency for `now_ms` (ages move; call it when idle).
    pub fn refresh_frecency(&mut self, now_ms: i64) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        let places: Vec<i64> = {
            let mut s = tx.prepare("SELECT id FROM places")?;
            let rows = s.query_map([], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        for place in places {
            update_frecency(&tx, place, now_ms)?;
        }
        tx.commit()
    }

    pub fn place(&self, url: &str) -> rusqlite::Result<Option<Place>> {
        self.conn
            .query_row(
                "SELECT url, substr(title, 1, 1024), visit_count, typed_count FROM places WHERE url = ?1",
                [url],
                |r| {
                    Ok(Place {
                        url: r.get(0)?,
                        title: cut_title(r.get::<_, Option<String>>(1)?.unwrap_or_default()),
                        visits: r.get::<_, i64>(2)? as u64,
                        typed: r.get::<_, i64>(3)? as u64,
                    })
                },
            )
            .optional()
            .map(|place| place.filter(|p| written_by_us(&p.url)))
    }

    pub fn visit_count(&self) -> rusqlite::Result<u64> {
        self.conn.query_row("SELECT count(*) FROM visits", [], |r| r.get::<_, i64>(0)).map(|n| n as u64)
    }
}

/// An address history writes: canonical `http` or `https` within the URL bound.
fn written_by_us(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://")) && origin::loadable(url)
}

/// A title as the contract bounds it: 1,024 UTF-16 units, cut at a character boundary.
fn cut_title(mut title: String) -> String {
    let mut units = 0;
    if let Some((at, _)) = title.char_indices().find(|(_, c)| {
        units += c.len_utf16();
        units > native_engine::schema::MAX_TITLE
    }) {
        title.truncate(at);
    }
    title
}

/// A database SQLite cannot read as one: set aside, history starts again.
fn damaged(e: &rusqlite::Error) -> bool {
    matches!(
        e,
        rusqlite::Error::SqliteFailure(f, _)
            if matches!(f.code, rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt)
    )
}

/// Moves a damaged `history.sqlite` (and its journal files) aside, never deleting it.
fn set_aside(dir: &Path) -> std::io::Result<()> {
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let from = dir.join(format!("history.sqlite{suffix}"));
        match std::fs::rename(&from, dir.join(format!("history.sqlite.damaged-{ms}{suffix}"))) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            other => other?,
        }
    }
    Ok(())
}

fn update_frecency(conn: &Connection, place: i64, now_ms: i64) -> rusqlite::Result<()> {
    let day = 86_400_000i64;
    conn.execute(
        &format!(
            "UPDATE places SET frecency = visit_count * (
               SELECT coalesce(avg(bonus), 0) FROM (
                 SELECT (CASE WHEN ?2 - at <= 4 * ?3 THEN 100 WHEN ?2 - at <= 14 * ?3 THEN 70
                              WHEN ?2 - at <= 31 * ?3 THEN 50 WHEN ?2 - at <= 90 * ?3 THEN 30 ELSE 10 END)
                        * ({CAUSE_BONUS_SQL}) / 100.0 AS bonus
                 FROM visits WHERE place = ?1 ORDER BY at DESC LIMIT 10))
             WHERE id = ?1"
        ),
        params![place, now_ms, day],
    )?;
    Ok(())
}

fn like_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Every identity's history, each in its own file, opened when first used.
pub struct Histories {
    /// Where identity `n`'s history lives: `<root>/identity-<n>/`.
    root: Option<PathBuf>,
    open: std::collections::BTreeMap<u32, History>,
}

impl Histories {
    /// Histories under `root` (one directory per identity).
    pub fn new(root: &Path) -> Histories {
        Histories { root: Some(root.to_owned()), open: Default::default() }
    }

    /// Histories in memory only (tests, private windows).
    pub fn in_memory() -> Histories {
        Histories { root: None, open: Default::default() }
    }

    /// The history of `identity`, opened on first use.
    pub fn of(&mut self, identity: u32) -> rusqlite::Result<&mut History> {
        if !self.open.contains_key(&identity) {
            let history = match &self.root {
                Some(root) => {
                    let dir = root.join(format!("identity-{identity}"));
                    match History::open(&dir) {
                        Err(e) if damaged(&e) => {
                            set_aside(&dir).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
                            History::open(&dir)?
                        }
                        other => other?,
                    }
                }
                None => History::open_in_memory()?,
            };
            self.open.insert(identity, history);
        }
        Ok(self.open.get_mut(&identity).expect("inserted"))
    }

    /// The history of `tab`'s identity.
    pub fn of_tab(&mut self, tab: &Tab) -> rusqlite::Result<&mut History> {
        self.of(tab.slot.identity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frecency_prefers_typed_and_recent_and_matches_escape_wildcards() {
        let mut h = History::open_in_memory().unwrap();
        let now = 100 * 86_400_000;
        h.record("https://a.test/", NavCause::User, Typed::Yes, now).unwrap();
        h.record("https://b.test/a", NavCause::Page, Typed::No, now).unwrap();
        h.record("https://c.test/a", NavCause::Page, Typed::No, now - 60 * 86_400_000).unwrap();
        h.record("https://d.test/100%_x", NavCause::Agent, Typed::No, now).unwrap();
        let urls: Vec<String> = h.suggest("test", 10).unwrap().into_iter().map(|s| s.url).collect();
        assert_eq!(urls[0], "https://a.test/");
        assert!(urls.iter().position(|u| u == "https://b.test/a") < urls.iter().position(|u| u == "https://c.test/a"));
        // `%` and `_` are text, not wildcards.
        let hits = h.suggest("100%_", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(h.suggest("0%x", 10).unwrap().is_empty());
        // Host prefix first, whatever the frecency.
        for _ in 0..5 {
            h.record("https://zzz.test/c.test", NavCause::User, Typed::Yes, now).unwrap();
        }
        assert_eq!(h.suggest("c.te", 10).unwrap()[0].url, "https://c.test/a");
    }

    #[test]
    fn clear_by_range_keeps_the_rest_and_recounts() {
        let mut h = History::open_in_memory().unwrap();
        h.record("https://a.test/", NavCause::User, Typed::Yes, 1_000).unwrap();
        h.record("https://a.test/", NavCause::Page, Typed::No, 2_000).unwrap();
        h.record("https://b.test/", NavCause::Page, Typed::No, 2_500).unwrap();
        h.clear_range(1_500, 3_000, 3_000).unwrap();
        assert_eq!(h.place("https://a.test/").unwrap().map(|p| (p.visits, p.typed)), Some((1, 1)));
        assert_eq!(h.place("https://b.test/").unwrap(), None);
        h.clear_range(0, 1_500, 3_000).unwrap();
        assert_eq!((h.place("https://a.test/").unwrap(), h.visit_count().unwrap()), (None, 0));
        h.record("https://c.test/", NavCause::Page, Typed::No, 5_000).unwrap();
        h.clear().unwrap();
        assert!(h.suggest("c", 5).unwrap().is_empty());
    }

    use proptest::prelude::*;

    #[test]
    fn a_foreign_row_or_a_lost_index_costs_that_row_or_time_never_the_answer() {
        let mut h = History::open_in_memory().unwrap();
        for n in 0..200 {
            h.record(&format!("https://a.test/{n}"), NavCause::User, Typed::Yes, n).unwrap();
        }
        for n in 0..10 {
            h.record(&format!("https://zz.test/{n}"), NavCause::Page, Typed::No, n).unwrap();
        }
        h.conn.execute("UPDATE places SET last_visit = 'x' WHERE url = 'https://zz.test/3'", []).unwrap();
        assert_eq!(h.suggest("zz.t", 12).unwrap().len(), 10);
        h.conn.execute("UPDATE places SET frecency = 'x' WHERE url = 'https://zz.test/3'", []).unwrap();
        assert_eq!(h.suggest("zz.t", 12).unwrap().len(), 9);
        h.conn.execute_batch("DROP INDEX places_rank").unwrap();
        assert_eq!(h.suggest("zz.t", 12).unwrap().len(), 9);
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

        /// Typing a text, going back, and history changing under the open bar: every key's
        /// rows are those of the query over the whole table.
        #[test]
        fn typed_rows_match_the_full_query(
            places in proptest::collection::vec((0..8usize, 0..8usize, 0..6usize, 0..5i64), 40..160),
            keys in proptest::collection::vec((0..14usize, 1..12usize, 0..6usize), 1..12),
        ) {
            const HOSTS: [&str; 8] = ["a.test", "www.a.test", "docs.b.test", "www.www.c.test", "b.test", "ab.test", "www.ab.test", "aa.example"];
            const PATHS: [&str; 8] = ["/", "/a", "/A/B", "/go?to=https://a.test/x", "/web/http://www.b.test/ab", "/r/https://b.test/https://www.ab.test/", "/100%25_x", "/abab"];
            const TITLES: [&str; 6] = ["", "Ab", "Élan vital", "東京 タワー", "a%b_c", "zz www.a.test"];
            const TEXTS: [&str; 14] = ["ab.test/", "www.a", "https://www.ab", "://a", "élan", "東京", "a%b_", "zz", "docs.b.test/web/http://www.b.test/ab", "b", "test", "zz www", "/a", "qq"];
            let mut h = History::open_in_memory().unwrap();
            for (n, (host, path, title, at)) in places.iter().enumerate() {
                let url = format!("https://{}{}{}", HOSTS[*host], PATHS[*path], if n % 3 == 0 { format!("?{n}") } else { String::new() });
                h.record(&url, NavCause::Page, Typed::No, *at).unwrap();
                h.conn.execute("UPDATE places SET title = ?2 WHERE url = ?1", params![url, TITLES[*title]]).unwrap();
            }
            for (text, limit, change) in keys {
                let text = TEXTS[text];
                let ends: Vec<usize> = text.char_indices().map(|(i, c)| i + c.len_utf8()).collect();
                for end in ends.iter().chain(ends.iter().rev().skip(1)) {
                    let pattern = like_escape(&text[..*end]);
                    let full = h.suggest_by_full_query(&pattern, limit).unwrap();
                    prop_assert_eq!(top::top(&h.conn, &h.typed, &text[..*end], &pattern, limit).unwrap(), full, "{:?}", &text[..*end]);
                    if change == 0 && end % 2 == 0 {
                        h.record("https://ab.test/new", NavCause::User, Typed::Yes, *end as i64).unwrap();
                    }
                }
            }
        }
    }

    #[derive(Clone, Debug)]
    enum Op {
        Visit(usize, i64),
        ClearRange(i64, i64),
        Clear,
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

        /// The database agrees with a list of visits under random visits and clears.
        #[test]
        fn history_matches_a_model(ops in proptest::collection::vec(prop_oneof![
            6 => (0..5usize, 0..1000i64).prop_map(|(u, t)| Op::Visit(u, t)),
            2 => (0..1000i64, 0..1000i64).prop_map(|(a, b)| Op::ClearRange(a.min(b), a.max(b))),
            1 => Just(Op::Clear),
        ], 1..40)) {
            let mut h = History::open_in_memory().unwrap();
            let mut model: Vec<(usize, i64)> = Vec::new();
            for op in ops {
                match op {
                    Op::Visit(u, t) => {
                        h.record(&format!("https://u{u}.test/"), NavCause::Page, Typed::No, t).unwrap();
                        model.push((u, t));
                    }
                    Op::ClearRange(a, b) => {
                        h.clear_range(a, b, 1000).unwrap();
                        model.retain(|(_, t)| *t < a || *t >= b);
                    }
                    Op::Clear => {
                        h.clear().unwrap();
                        model.clear();
                    }
                }
                prop_assert_eq!(h.visit_count().unwrap(), model.len() as u64);
                for u in 0..5 {
                    let n = model.iter().filter(|(m, _)| *m == u).count() as u64;
                    let place = h.place(&format!("https://u{u}.test/")).unwrap();
                    prop_assert_eq!(place.map_or(0, |p| p.visits), n);
                }
            }
        }
    }
}
