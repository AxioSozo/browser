//! The only movable part of a Preview pin is the enclosing .app.
//! Authenticate the resource before resolving any root. The common pin
//! verifier still checks every file, digest, link and argument on every start.
use crate::pin;
use crate::schema::Presentation;
use crate::supervisor::HostSpec;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub(crate) const ROOTS: [&str; 3] = ["Helpers/gecko/Gecko.app", "Resources/gecko-controller", "Helpers/gecko/launcher"];
const RESOURCE: &str = "Resources/gecko-pin.json";
pub(crate) const DIGEST: Option<&str> = option_env!("AXIO_PREVIEW_GECKO_DIGEST");

fn contents() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().and_then(|p| p.canonicalize()).map_err(|e| e.to_string())?;
    let base = exe.parent().and_then(Path::parent).ok_or("missing Preview bundle")?;
    if !exe.ends_with("Contents/MacOS/AxioSozo Main")
        || !base.parent().is_some_and(|p| p.extension().is_some_and(|s| s == "app"))
    {
        return Err("Gecko requires the Preview application bundle".into());
    }
    Ok(base.to_owned())
}

fn checked(base: &Path) -> Result<(PathBuf, Vec<u8>), String> {
    let path = base.join(RESOURCE);
    if !path.is_file() || path.canonicalize().as_ref().ok() != Some(&path) {
        return Err("missing or redirected Gecko resource".into());
    }
    let bytes = std::fs::read(&path).map_err(|e| format!("Gecko manifest: {e}"))?;
    authenticate(&bytes, DIGEST)?;
    Ok((path, bytes))
}

fn authenticate(bytes: &[u8], expected: Option<&str>) -> Result<(), String> {
    if Some(pin::hex(&Sha256::digest(bytes)).as_str()) != expected {
        return Err("Gecko manifest does not match this Preview".into());
    }
    Ok(())
}

/// Used at startup before any user-selected address is opened.
pub fn manifest() -> Result<PathBuf, String> {
    checked(&contents()?).map(|(path, _)| path)
}

/// Check the exact release executable's binding and rehash all components.
/// Does not open a window, touch any profile, or launch any host.
pub fn verify_package() -> Result<String, String> {
    let base = contents()?;
    let (_, raw) = checked(&base)?;
    let verified = pin::Pin::parse(&rebase(&raw, &base)?)?.verify()?;
    if verified.variant != pin::Variant::Product || verified.engine != "gecko" {
        return Err("wrong Gecko product".into());
    }
    Ok(pin::hex(&Sha256::digest(&raw)))
}

fn rebase(raw: &[u8], base: &Path) -> Result<Vec<u8>, String> {
    let mut doc: Value = serde_json::from_slice(raw).map_err(|e| e.to_string())?;
    let entries = doc["roots"].as_array_mut().filter(|v| v.len() == ROOTS.len()).ok_or("wrong Gecko roots")?;
    for (entry, name) in entries.iter_mut().zip(ROOTS) {
        if entry["root"] != name {
            return Err("unexpected Gecko root".into());
        }
        let path = base.join(name);
        entry["root"] = Value::String(path.to_str().ok_or("invalid bundle path")?.to_owned());
    }
    serde_json::to_vec(&doc).map_err(|e| e.to_string())
}

pub(crate) fn resolve(spec: &HostSpec) -> Result<Vec<u8>, String> {
    let base = contents()?;
    let (path, raw) = checked(&base)?;
    let parent = spec.profile.parent().ok_or("missing profile directory")?;
    if spec.pin != path
        || !spec.require_sandbox
        || spec.presentation != Presentation::Frames
        || spec.profile.file_name().is_none_or(|n| n != "profile-gecko")
        || spec.log.as_ref() != Some(&parent.join("host-gecko.log"))
        || !parent.is_absolute()
        || parent.canonicalize().ok().as_deref() != Some(parent)
        || spec.profile.starts_with(&base)
        || base.starts_with(&spec.profile)
        || match spec.profile.symlink_metadata() {
            Ok(m) => !m.is_dir(),
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        }
    {
        return Err("unexpected Preview Gecko host or profile".into());
    }
    rebase(&raw, &base)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_the_enclosing_app_moves() {
        let doc = json!({"roots": [{"root":ROOTS[0],"files":{"Contents/MacOS/XUL":"frozen"}},
            {"root":ROOTS[1]}, {"root":ROOTS[2]}], "variant":"product", "arguments":["{root0}/Contents/MacOS/firefox"]});
        let raw = serde_json::to_vec(&doc).unwrap();
        let digest = pin::hex(&Sha256::digest(&raw));
        assert!(authenticate(&raw, Some(&digest)).is_ok());
        assert!(authenticate(&raw, None).is_err());
        let mut changed = doc.clone();
        changed["roots"][0]["files"]["Contents/MacOS/XUL"] = json!("changed");
        assert!(authenticate(&serde_json::to_vec(&changed).unwrap(), Some(&digest)).is_err());
        for base in ["/A/One.app/Contents", "/Een map/Preview 二.app/Contents"] {
            let bytes = rebase(&raw, Path::new(base)).unwrap();
            let mut moved: Value = serde_json::from_slice(&bytes).unwrap();
            for (i, root) in ROOTS.into_iter().enumerate() {
                assert_eq!(moved["roots"][i]["root"], format!("{base}/{root}"));
                moved["roots"][i]["root"] = json!(root);
            }
            assert_eq!(moved, doc);
        }
        for bad in ["../engine", "/tmp/gecko", ROOTS[1], "Helpers/gecko/../Gecko.app"] {
            changed["roots"][0]["root"] = json!(bad);
            assert!(rebase(&serde_json::to_vec(&changed).unwrap(), Path::new("/x")).is_err());
        }
        changed["roots"] = json!([]);
        assert!(rebase(&serde_json::to_vec(&changed).unwrap(), Path::new("/x")).is_err());
    }
}
