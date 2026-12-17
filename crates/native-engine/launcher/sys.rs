//! The launcher's only `unsafe` code: three system calls, declared here so that the launcher
//! needs nothing but `std` (`build.rs` compiles it with `rustc` alone).

use std::ffi::{c_char, c_int, c_ulong, CStr};
use std::io;
use std::ptr;

pub const CLONE_NEWNS: c_int = 0x0002_0000;
pub const CLONE_NEWCGROUP: c_int = 0x0200_0000;
pub const CLONE_NEWUSER: c_int = 0x1000_0000;

pub const MS_RDONLY: c_ulong = 1;
pub const MS_NOSUID: c_ulong = 2;
pub const MS_NODEV: c_ulong = 4;
pub const MS_NOEXEC: c_ulong = 8;
pub const MS_BIND: c_ulong = 4096;
pub const MS_REC: c_ulong = 16384;
pub const MS_PRIVATE: c_ulong = 1 << 18;

const PR_SET_CHILD_SUBREAPER: c_int = 36;

extern "C" {
    fn unshare(flags: c_int) -> c_int;
    fn mount(
        source: *const c_char,
        target: *const c_char,
        fstype: *const c_char,
        flags: c_ulong,
        data: *const std::ffi::c_void,
    ) -> c_int;
    fn prctl(option: c_int, ...) -> c_int;
}

/// `unshare(flags)`.
pub fn unshare_now(flags: c_int) -> io::Result<()> {
    // SAFETY: an integer argument only.
    if unsafe { unshare(flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// `mount(source, target, fstype, flags, data)`.
pub fn mount_now(
    source: &CStr,
    target: &CStr,
    fstype: Option<&CStr>,
    flags: c_ulong,
    data: Option<&CStr>,
) -> io::Result<()> {
    // SAFETY: NUL-terminated strings borrowed for the call, or NULL where the call allows it.
    let rc = unsafe {
        mount(
            source.as_ptr(),
            target.as_ptr(),
            fstype.map_or(ptr::null(), |f| f.as_ptr()),
            flags,
            data.map_or(ptr::null(), |d| d.as_ptr().cast()),
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// `prctl(PR_SET_CHILD_SUBREAPER, 1)`: survives `exec`.
pub fn set_child_subreaper() -> io::Result<()> {
    // SAFETY: integer arguments only.
    if unsafe { prctl(PR_SET_CHILD_SUBREAPER, 1 as c_ulong, 0 as c_ulong, 0 as c_ulong, 0 as c_ulong) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
