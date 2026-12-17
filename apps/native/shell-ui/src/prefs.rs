//! The window's own preferences (appearance, sidebar, motion), kept next to the profile in
//! `<work>/shell-ui.json`. Browser settings (search, default engine) are native-shell's
//! `settings.json` in the same folder. Unknown or wrong values read as the defaults.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Motion {
    /// Follow System Settings > Accessibility > Display > Reduce motion.
    #[default]
    System,
    /// No animation (the sidebar and its overlay appear and go at once).
    Reduce,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Prefs {
    pub appearance: Appearance,
    /// The sidebar is hidden (Cmd-B): the page fills the window edge to edge.
    pub sidebar_hidden: bool,
    pub motion: Motion,
    pub leading_close: bool,
}

impl Prefs {
    pub fn path(work: &Path) -> PathBuf {
        work.join("shell-ui.json")
    }

    pub fn load(work: &Path) -> Prefs {
        let Ok(text) = std::fs::read_to_string(Self::path(work)) else { return Prefs::default() };
        let Ok(v) = serde_json::from_str::<Value>(&text) else { return Prefs::default() };
        Prefs {
            appearance: match v["appearance"].as_str() {
                Some("light") => Appearance::Light,
                Some("dark") => Appearance::Dark,
                _ => Appearance::System,
            },
            sidebar_hidden: v["sidebar_hidden"].as_bool().unwrap_or(false),
            leading_close: v["leading_close"].as_bool().unwrap_or(false),
            motion: if v["motion"].as_str() == Some("reduce") { Motion::Reduce } else { Motion::System },
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "version": 1,
            "appearance": match self.appearance { Appearance::System => "system", Appearance::Light => "light", Appearance::Dark => "dark" },
            "sidebar_hidden": self.sidebar_hidden,
            "leading_close": self.leading_close,
            "motion": match self.motion { Motion::System => "system", Motion::Reduce => "reduce" },
        })
    }

    /// Written whole through a temporary file (a crash never leaves half a file).
    pub fn save(&self, work: &Path) -> std::io::Result<()> {
        let path = Self::path(work);
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&self.to_json()).unwrap_or_default())?;
        std::fs::rename(tmp, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefs_round_trip_and_bad_files_read_as_defaults() {
        let d = std::env::temp_dir().join(format!("axio-prefs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(Prefs::load(&d), Prefs::default());
        let p = Prefs { appearance: Appearance::Dark, sidebar_hidden: true, motion: Motion::Reduce, leading_close: true };
        p.save(&d).unwrap();
        assert_eq!(Prefs::load(&d), p);
        std::fs::write(Prefs::path(&d), "{not json").unwrap();
        assert_eq!(Prefs::load(&d), Prefs::default());
        std::fs::write(Prefs::path(&d), r#"{"appearance":"neon","sidebar_hidden":"yes"}"#).unwrap();
        assert_eq!(Prefs::load(&d), Prefs::default());
        let _ = std::fs::remove_dir_all(&d);
    }
}
