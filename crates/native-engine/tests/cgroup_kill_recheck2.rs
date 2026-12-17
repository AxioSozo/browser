//! M2.4 re-check 2: `HostCgroup::kill` on a cgroup that was removed meanwhile.
//!
//! Fix round 2 counts `ENOENT` from `cgroup.kill` as done ("removed meanwhile"). The kernel
//! answers `ENOENT` only while the removal is in progress; once the cgroup is removed, a write
//! through the descriptor opened at its creation fails with `ENODEV`. The supervisor's kill
//! (`HostProcess::kill`) can come after the exit watcher's `remove()` and before `reaped` is
//! set, and then reports `cgroup.kill: No such device` as something left.
//!
//! Needs a cgroup the user may write (run under
//! `systemd-run --user --scope -p Delegate=yes`); without one the tests say so and pass,
//! unless `AXIO_REQUIRE_CGROUP=1`.
#![cfg(target_os = "linux")]

use native_engine::cgroup::Cgroups;

fn cgroups() -> Option<Cgroups> {
    // With or without the launcher: the cgroup itself is what is tested, nothing is spawned.
    match Cgroups::detect(false).or_else(|_| Cgroups::detect(true)) {
        Ok(c) => Some(c),
        Err(why) => {
            assert!(std::env::var_os("AXIO_REQUIRE_CGROUP").is_none(), "no cgroup: {why}");
            println!("RECHECK2 cgroup_kill: skipped, no cgroup: {why}");
            None
        }
    }
}

#[test]
fn kill_of_a_removed_cgroup_is_done() {
    let Some(cgroups) = cgroups() else { return };
    let cgroup = cgroups.create().expect("a host cgroup");
    cgroup.remove().expect("remove the empty cgroup");
    let result = cgroup.kill();
    println!("RECHECK2 cgroup_kill after remove: {result:?}");
    assert!(result.is_ok(), "kill of a removed (so empty) cgroup must be done: {result:?}");
}

/// The race the fix was made for: the removal and the kill at the same time. Every outcome
/// must be `Ok` (killed nothing, or removed meanwhile).
#[test]
fn kill_racing_the_removal_is_done() {
    let Some(cgroups) = cgroups() else { return };
    let mut errors = std::collections::BTreeMap::<String, u32>::new();
    for _ in 0..2000 {
        let cgroup = std::sync::Arc::new(cgroups.create().expect("a host cgroup"));
        let other = cgroup.clone();
        let remover = std::thread::spawn(move || other.remove());
        let result = cgroup.kill();
        let _ = remover.join();
        let _ = cgroup.remove();
        *errors.entry(result.map_or_else(|e| e.to_string(), |()| "ok".into())).or_default() += 1;
    }
    println!("RECHECK2 cgroup_kill racing remove, 2000 rounds: {errors:?}");
    assert!(errors.keys().all(|k| k == "ok"), "{errors:?}");
}
