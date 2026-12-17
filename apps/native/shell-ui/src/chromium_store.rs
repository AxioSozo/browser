//! An ad-hoc signed Chromium build cannot assume access to another build's
//! storage. A profile choice never supplies an executable, arguments or a path.
use std::fs;
use std::io::{self, Write};
use std::path::Path;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Store { Original, Updated }

impl Store {
    pub fn label(self) -> &'static str {
        match self { Self::Original => "Original 749", Self::Updated => "Updated" }
    }
    pub fn suffix(self) -> &'static str {
        match self { Self::Original => "-chromium", Self::Updated => "-chromium-updated" }
    }

    pub fn read(work: &Path) -> Result<Self, String> {
        let path = work.join("chromium-store");
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::Original),
            Ok(m) if m.is_file() && m.len() <= 16 => {}
            _ => return Err("Cannot verify Chromium storage choice".into()),
        }
        match fs::read(&path).as_deref() {
            Ok(b"original\n") => Ok(Self::Original),
            Ok(b"updated\n") => Ok(Self::Updated),
            _ => Err("Invalid Chromium storage choice".into()),
        }
    }

    pub fn save(self, work: &Path) -> io::Result<()> {
        let tmp = work.join(format!(".chromium-store-{}", std::process::id()));
        let mut file = fs::File::create_new(&tmp)?;
        let result = (|| {
            file.write_all(match self { Self::Original => b"original\n", Self::Updated => b"updated\n" })?;
            file.sync_all()?;
            fs::rename(&tmp, work.join("chromium-store"))
        })();
        if result.is_err() { let _ = fs::remove_file(tmp); }
        result
    }
}

pub const ORIGINAL_HOST: &str = "chromium-mac-2d03f3f2c269";

pub fn previous(work: &Path, store: Store) -> Result<Option<String>, String> {
    let path = work.join(format!("profile{}", store.suffix()));
    let metadata = work.join(format!("pin{}.json", store.suffix()));
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // 749 writes a pin even if the user only visited WebKit pages.
            if matches!(metadata.symlink_metadata(), Err(err) if err.kind() == io::ErrorKind::NotFound) {
                return Ok(None);
            }
        }
        Ok(m) if m.is_dir() => {}
        _ => return Err("Invalid Chromium storage directory".into()),
    }
    let info = metadata.symlink_metadata().map_err(|_| "missing Chromium profile version")?;
    if !info.is_file() || info.len() > 2 * 1024 * 1024 {
        return Err("invalid Chromium profile metadata".into());
    }
    let bytes = fs::read(metadata).map_err(|_| "missing Chromium profile version")?;
    let pin = native_engine::pin::Pin::parse(&bytes).map_err(|_| "invalid Chromium profile version")?;
    if pin.engine != "chromium" || pin.variant != native_engine::pin::Variant::Product {
        return Err("unrecognized Chromium profile".into());
    }
    Ok(Some(pin.build_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reversible_selection_does_not_move_or_merge_data() {
        let root = std::env::temp_dir().join(format!("chromium-choice-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        assert_eq!(Store::read(&root), Ok(Store::Original));
        for mode in [Store::Updated, Store::Original] {
            let path = root.join(format!("profile{}", mode.suffix()));
            fs::create_dir(&path).unwrap();
            fs::write(path.join("marker"), mode.label()).unwrap();
            mode.save(&root).unwrap();
            assert_eq!(Store::read(&root), Ok(mode));
            assert!(previous(&root, mode).is_err()); // no valid pin
        }
        assert_eq!(fs::read_to_string(root.join("profile-chromium/marker")).unwrap(), "Original 749");
        assert_eq!(fs::read_to_string(root.join("profile-chromium-updated/marker")).unwrap(), "Updated");
        fs::write(root.join("chromium-store"), "unknown").unwrap();
        assert!(Store::read(&root).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
