//! Types shared by history on and off.

/// What a recorded visit says about who started it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Typed {
    /// The user typed or picked this address in the address bar.
    Yes,
    No,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Suggestion {
    pub url: String,
    pub title: String,
    pub frecency: f64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub url: String,
    pub title: String,
    pub visits: u64,
    pub typed: u64,
}
