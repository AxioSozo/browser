//! History switched off (`--no-default-features`): the same calls, nothing kept. Only for
//! measuring what SQLite costs the shell (T2, `examples/t2_probe.rs`).

use std::path::Path;

use crate::core::Tab;

pub use crate::history_types::{Place, Suggestion, Typed};

/// What a history call can fail with (never, here).
#[derive(Debug)]
pub struct Error;

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("history is off")
    }
}

pub type Result<T> = std::result::Result<T, Error>;

pub struct History;

impl History {
    pub fn record_commit(&mut self, _tab: &Tab, _typed: Typed, _at_ms: i64) -> Result<bool> {
        Ok(false)
    }
    #[doc(hidden)]
    pub fn record_visit_for_probe(&mut self, _url: &str, _at_ms: i64) -> Result<()> {
        Ok(())
    }
    pub fn set_title(&mut self, _tab: &Tab) -> Result<()> {
        Ok(())
    }
    pub fn suggest(&self, _text: &str, _limit: usize) -> Result<Vec<Suggestion>> {
        Ok(Vec::new())
    }
    pub fn clear(&mut self) -> Result<()> {
        Ok(())
    }
    pub fn clear_range(&mut self, _from_ms: i64, _to_ms: i64, _now_ms: i64) -> Result<()> {
        Ok(())
    }
}

pub struct Histories(History);

impl Histories {
    pub fn new(_root: &Path) -> Histories {
        Histories(History)
    }
    pub fn in_memory() -> Histories {
        Histories(History)
    }
    pub fn of(&mut self, _identity: u32) -> Result<&mut History> {
        Ok(&mut self.0)
    }
    pub fn of_tab(&mut self, _tab: &Tab) -> Result<&mut History> {
        Ok(&mut self.0)
    }
}
