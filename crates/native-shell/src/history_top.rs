//! The address bar's history rows without reading all of history for every key.
//!
//! The answer is, row for row, that of one query over the whole table
//! (`History::suggest_by_full_query`, kept as the test's oracle): places that contain the text, those with
//! it at the start of a host first, then by frecency, last visit and id. Three facts keep the reading small:
//! - a text that is common shows up at once at the top of the ranking (`places_rank`);
//! - the places with the text at the start of a host are a range of an index (`places_start`, and
//!   `places_inner` for a host inside an address, as in `/web/https://…`);
//! - what contains a longer text contains the shorter one: the places found for the text typed before are the
//!   only ones to look at for the next key ([`Memo`], one bit per place, dropped at any write).
//!
//! What is left is one pass over the table for a text that is neither common nor typed from one that was.

use std::cell::RefCell;

use rusqlite::{params, Connection, Row};

use super::Suggestion;

/// Places read in rank order before judging whether the text is common.
const LOOK: usize = 32;
/// Common: at least one hit in this many places (three times as many for one or two characters).
const THIN: usize = 6;
/// At most this many candidates are looked up one by one; more: the ranking is walked first.
const FEW: usize = 64;
/// Entries of the ranking read per candidate before looking the candidates up after all (about equal cost).
const STEPS: usize = 100;
/// Characters of an address kept in `places_start` and `places_inner`.
const START: usize = 32;

/// The address after its scheme, after a second one inside it, and after a third.
const REST: &str = "substr(url, instr(url, '://') + 3)";
const REST_2: &str = "substr(substr(url, instr(url, '://') + 3), instr(substr(url, instr(url, '://') + 3), '://') + 3)";

const RANK: &str = "ORDER BY frecency DESC, last_visit DESC, id";
const KEEP: &str = "(visit_count > 0 AND length(CAST(url AS BLOB)) <= 8192)";
/// `LIKE` ignores the case of ASCII letters by itself: no `lower()`, which copies every title.
const HIT: &str = "(url LIKE '%' || ?1 || '%' ESCAPE '\\' OR title LIKE '%' || ?1 || '%' ESCAPE '\\')";
const HOST: &str = "(url LIKE 'http%://' || ?1 || '%' ESCAPE '\\' OR url LIKE 'http%://www.' || ?1 || '%' ESCAPE '\\')";

/// Schema version 2: the indexes this module reads. They hold nothing `places` does not, and SQLite keeps them.
pub(super) fn schema() -> String {
    format!(
        "DROP INDEX IF EXISTS places_frecency;
         CREATE INDEX IF NOT EXISTS places_rank ON places(frecency DESC, last_visit DESC);
         CREATE INDEX IF NOT EXISTS places_start ON places(lower(substr({REST}, 1, {START})));
         CREATE INDEX IF NOT EXISTS places_inner ON places(lower(substr({REST_2}, 1, {START}))) WHERE instr({REST}, '://') > 0;
         CREATE INDEX IF NOT EXISTS places_deep ON places(id) WHERE instr({REST_2}, '://') > 0;"
    )
}

/// A set of place ids, one bit per place.
#[derive(Clone, Default)]
struct Ids {
    bits: Vec<u64>,
    count: usize,
}

impl Ids {
    fn add(&mut self, id: i64) {
        let Ok(id) = usize::try_from(id) else { return };
        if id / 64 >= self.bits.len() {
            self.bits.resize(id / 64 + 1, 0);
        }
        let word = &mut self.bits[id / 64];
        self.count += usize::from(*word >> (id % 64) & 1 == 0);
        *word |= 1 << (id % 64);
    }

    fn has(&self, id: i64) -> bool {
        usize::try_from(id).is_ok_and(|id| self.bits.get(id / 64).is_some_and(|w| w >> (id % 64) & 1 == 1))
    }

    fn iter(&self) -> impl Iterator<Item = i64> + '_ {
        self.bits.iter().enumerate().flat_map(|(at, word)| {
            (0..64).filter(move |bit| word >> bit & 1 == 1).map(move |bit| (at * 64 + bit) as i64)
        })
    }

    fn change(&mut self, other: &Ids, f: impl Fn(u64, u64) -> u64) {
        if other.bits.len() > self.bits.len() {
            self.bits.resize(other.bits.len(), 0);
        }
        for (at, word) in self.bits.iter_mut().enumerate() {
            *word = f(*word, other.bits.get(at).copied().unwrap_or(0));
        }
        self.count = self.bits.iter().map(|w| w.count_ones() as usize).sum();
    }

    fn collect(&mut self, conn: &Connection, sql: &str, args: impl rusqlite::Params) -> rusqlite::Result<()> {
        let mut statement = conn.prepare(sql)?;
        let mut rows = statement.query(args)?;
        while let Some(row) = rows.next()? {
            self.add(row.get(0)?);
        }
        Ok(())
    }
}

/// The places that contain `text`, as found for an earlier key.
pub(super) struct Memo {
    text: String,
    ids: Ids,
    /// [`state`] of the database when they were found.
    state: (u64, i64),
}

/// Changes with every write: this connection's changes, and `data_version` for another connection's.
fn state(conn: &Connection) -> rusqlite::Result<(u64, i64)> {
    Ok((conn.total_changes(), conn.pragma_query_value(None, "data_version", |r| r.get(0))?))
}

/// A row of the answer; `None` for one SQLite cannot give as text (it keeps its place, as in the full query).
type Found = Option<Suggestion>;

fn found(row: &Row) -> Found {
    let title = row.get::<_, Option<String>>(1).ok()?.unwrap_or_default();
    Some(Suggestion { url: row.get(0).ok()?, title, frecency: row.get(2).ok()? })
}

/// The first `want` rows for `text` (trimmed, lower case, not empty); `pattern` is it escaped for `LIKE`.
pub(super) fn top(
    conn: &Connection,
    memo: &RefCell<Option<Memo>>,
    text: &str,
    pattern: &str,
    want: usize,
) -> rusqlite::Result<Vec<Found>> {
    let length = text.chars().count();
    // 1. The top of the ranking, for as long as the text is common there.
    let (mut hosts, mut others) = (Vec::new(), Vec::new());
    let thin = if length < 3 { 3 * THIN } else { THIN };
    let mut statement = conn.prepare(&format!(
        "SELECT url, substr(title, 1, 1024), frecency, {KEEP} AND {HIT}, {HOST} FROM places INDEXED BY places_rank {RANK}"
    ))?;
    let mut rows = statement.query([pattern])?;
    let mut seen = 0;
    loop {
        if hosts.len() == want {
            return Ok(hosts);
        }
        let rare = |hits: usize| seen >= LOOK && hits * thin < seen;
        if rare(hosts.len()) && (others.len() >= want || rare(others.len())) {
            break;
        }
        let Some(row) = rows.next()? else {
            // A small history was read whole.
            others.truncate(want - hosts.len());
            hosts.append(&mut others);
            return Ok(hosts);
        };
        seen += 1;
        if row.get(3)? {
            if row.get(4)? {
                hosts.push(found(row));
            } else if others.len() < want {
                others.push(found(row));
            }
        }
    }

    // 2. Every place with the text at the start of a host.
    let mut at_host = Ids::default();
    for start in [text.to_owned(), format!("www.{text}")] {
        let from: String = start.chars().take(START).collect();
        let to = format!("{from}\u{10FFFF}");
        for (index, rest, only) in
            [("places_start", REST, String::new()), ("places_inner", REST_2, format!("instr({REST}, '://') > 0 AND "))]
        {
            let key = format!("lower(substr({rest}, 1, {START}))");
            let sql = format!("SELECT id FROM places INDEXED BY {index} WHERE {only}{key} >= ?1 AND {key} < ?2");
            at_host.collect(conn, &sql, params![from, to])?;
        }
    }
    // Three or more schemes in one address: always looked at.
    let before = at_host.count;
    at_host.collect(
        conn,
        &format!("SELECT id FROM places INDEXED BY places_deep WHERE instr({REST_2}, '://') > 0"),
        [],
    )?;
    // Whether `at_host` holds host hits only, or places that still have to be tested.
    let whole_text = length + "www.".len() <= START;
    let exact = whole_text && at_host.count == before;
    let mut containing = None;
    if !whole_text && at_host.count > FEW {
        let ids = places_containing(conn, memo, text, pattern)?;
        at_host.change(&ids, |a, b| a & b);
        containing = Some(ids);
    }
    let (mut out, _) = best(conn, &at_host, true, pattern, want)?;

    // 3. The other places, unless the top already holds enough of them.
    let need = want - out.len();
    if others.len() >= need {
        others.truncate(need);
        out.append(&mut others);
        return Ok(out);
    }
    let mut ids = match containing {
        Some(ids) => ids,
        None => places_containing(conn, memo, text, pattern)?,
    };
    if exact {
        ids.change(&at_host, |a, b| a & !b);
    }
    let (mut rest, learned) = best(conn, &ids, false, pattern, need)?;
    out.append(&mut rest);
    if let Some(mut ids) = learned {
        if exact {
            ids.change(&at_host, |a, b| a | b); // taken out above; they contain it too
        }
        *memo.borrow_mut() = Some(Memo { text: text.to_owned(), ids, state: state(conn)? });
    }
    Ok(out)
}

/// Every place that contains `text`, and maybe more: those found for a text it was typed from, else a full pass.
fn places_containing(
    conn: &Connection,
    memo: &RefCell<Option<Memo>>,
    text: &str,
    pattern: &str,
) -> rusqlite::Result<Ids> {
    let now = state(conn)?;
    if let Some(m) = memo.borrow().as_ref().filter(|m| m.state == now && text.contains(&m.text)) {
        return Ok(m.ids.clone());
    }
    let mut ids = Ids::default();
    ids.collect(conn, &format!("SELECT id FROM places WHERE {HIT}"), [pattern])?;
    *memo.borrow_mut() = Some(Memo { text: text.to_owned(), ids: ids.clone(), state: now });
    Ok(ids)
}

/// The first `limit` of `ids` that contain the text at the start of a host (`host`) or only elsewhere. Also,
/// when every id had to be tested for the text anywhere, the ids that contain it.
fn best(
    conn: &Connection,
    ids: &Ids,
    host: bool,
    pattern: &str,
    limit: usize,
) -> rusqlite::Result<(Vec<Found>, Option<Ids>)> {
    let mut out = Vec::new();
    if ids.count == 0 {
        return Ok((out, None));
    }
    let side = if host { HOST.to_owned() } else { format!("NOT {HOST}") };
    let mut place = conn.prepare(&format!(
        "SELECT url, substr(title, 1, 1024), frecency FROM places WHERE id = ?2 AND {KEEP} AND {HIT} AND {side}"
    ))?;
    let mut read = |id: i64, out: &mut Vec<Found>| -> rusqlite::Result<()> {
        if let Some(row) = place.query(params![pattern, id])?.next()? {
            out.push(found(row));
        }
        Ok(())
    };
    if ids.count > FEW {
        // Walk the ranking, in the index alone, and read a place only when it is a candidate.
        let mut statement = conn.prepare(&format!("SELECT id FROM places INDEXED BY places_rank {RANK}"))?;
        let mut rows = statement.query([])?;
        let mut tried = 0;
        for _ in 0..ids.count.saturating_mul(STEPS) {
            if tried == ids.count || out.len() == limit {
                return Ok((out, None));
            }
            // So few pass that testing them all is cheaper.
            if tried >= LOOK && limit.saturating_mul(tried) > ids.count * (out.len() + 1) {
                break;
            }
            let Some(row) = rows.next()? else { break };
            let id = row.get(0)?;
            if ids.has(id) {
                tried += 1;
                read(id, &mut out)?;
            }
        }
        if tried == ids.count || out.len() == limit {
            return Ok((out, None));
        }
        out.clear();
    }
    let mut test =
        conn.prepare(&format!("SELECT frecency, last_visit, {KEEP} AND {side} FROM places WHERE id = ?2 AND {HIT}"))?;
    let (mut ranked, mut containing): (Vec<(f64, i64, i64)>, Ids) = Default::default();
    for id in ids.iter() {
        if let Some(row) = test.query(params![pattern, id])?.next()? {
            containing.add(id);
            if row.get(2)? {
                ranked.push((row.get(0)?, row.get(1)?, id));
            }
        }
    }
    ranked.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
    for (_, _, id) in ranked.into_iter().take(limit) {
        read(id, &mut out)?;
    }
    Ok((out, (!host).then_some(containing)))
}
