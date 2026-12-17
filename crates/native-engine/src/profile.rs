//! Fresh profile preferences before every engine start.
//!
//! An engine profile's own preference files have the last word over the pinned
//! application's defaults, and no pin can cover a profile (the engine writes it). So they
//! are never kept: before every start the shell removes the files the pin names
//! (`prefs.js`: what Gecko saved during the last run) and writes the pin's files new
//! (`user.js`), as files of this process that were never there before (`O_EXCL`,
//! `O_NOFOLLOW`). A symbolic link, a directory or a file of another kind in their place
//! is refused, and so is a profile directory that is a symbolic link or writable by others.

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use crate::pin::ProfileFiles;

pub fn prepare(profile: &Path, files: &ProfileFiles) -> Result<(), String> {
    match fs::symlink_metadata(profile) {
        Ok(meta) if meta.file_type().is_dir() => {
            if meta.mode() & 0o022 != 0 {
                return Err("profile_prefs: the profile directory is writable by others".into());
            }
            // A profile of another user is never used.
            if meta.uid() != crate::sys::effective_uid() {
                return Err("profile_prefs: the profile directory belongs to another user".into());
            }
        }
        Ok(_) => return Err("profile_prefs: the profile path is not a directory".into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(profile).map_err(|e| format!("profile_prefs: cannot create the profile: {e}"))?;
            fs::set_permissions(profile, fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("profile_prefs: cannot set the profile's mode: {e}"))?;
        }
        Err(error) => return Err(format!("profile_prefs: {error}")),
    }
    for name in files.remove.iter().chain(files.write.keys()) {
        let path = profile.join(name);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_file() || meta.file_type().is_symlink() => {
                fs::remove_file(&path).map_err(|e| format!("profile_prefs: cannot remove {name}: {e}"))?
            }
            Ok(_) => return Err(format!("profile_prefs: {name} is not a file")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("profile_prefs: {name}: {error}")),
        }
    }
    for (name, text) in &files.write {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(profile.join(name))
            .map_err(|e| format!("profile_prefs: cannot create {name}: {e}"))?;
        file.write_all(text.as_bytes()).map_err(|e| format!("profile_prefs: cannot write {name}: {e}"))?;
    }
    Ok(())
}
