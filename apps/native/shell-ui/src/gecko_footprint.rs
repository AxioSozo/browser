//! Measurements for the isolated single-host turnover test only. Report sizes
//! for this test process and the children of this test, never paths or IDs.
use super::{Engine, Observation};
use native_engine::sys::{child_pids, proc_info};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

fn children(parent: i32) -> BTreeSet<i32> {
    child_pids(parent)
        .into_iter()
        .filter(|&pid| proc_info(pid).is_some_and(|p| p.ppid == parent && !p.zombie))
        .collect()
}

fn bytes(pid: i32, parent: Option<i32>) -> Option<u64> {
    let before = proc_info(pid)?;
    if before.zombie || parent.is_some_and(|id| before.ppid != id) {
        return None;
    }
    let mut usage = std::mem::MaybeUninit::<libc::rusage_info_v0>::uninit();
    // SAFETY: RUSAGE_INFO_V0 writes a v0 structure. Read it only on success.
    let result =
        unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V0, usage.as_mut_ptr().cast()) };
    let after = proc_info(pid)?;
    if result != 0
        || after.zombie
        || before.ppid != after.ppid
        || before.unique != after.unique
        || before.version != after.version
    {
        return None;
    }
    // SAFETY: the OS returned success for this structure and version.
    let size = unsafe { usage.assume_init() }.ri_phys_footprint;
    (size != 0).then_some(size)
}

fn sum(ids: &BTreeSet<i32>, owner: i32) -> Option<u64> {
    ids.iter().map(|&pid| bytes(pid, Some(owner))).sum()
}

fn sample(host: i32) -> Option<serde_json::Value> {
    let shell = i32::try_from(std::process::id()).ok()?;
    let mut owned = children(shell);
    let nested = children(host);
    if !owned.remove(&host) || owned.is_empty() || nested.is_empty() {
        return None;
    }
    let shell_bytes = bytes(shell, None)?;
    let host_bytes = bytes(host, Some(shell))?;
    let peer_bytes = sum(&owned, shell)?;
    let nested_bytes = sum(&nested, host)?;
    let peer_count = owned.len();
    owned.insert(host);
    if owned != children(shell) || nested != children(host) {
        return None;
    }
    Some(serde_json::json!({
        "shell_bytes": shell_bytes,
        "host_bytes": host_bytes,
        "peer_bytes": peer_bytes,
        "host_child_bytes": nested_bytes,
        "peers": peer_count,
        "host_children": nested.len(),
    }))
}

pub(super) fn record(engine: &mut Engine, run: &Observation, round: usize, tabs: usize) {
    // Let pending releases and normal spare replenishment run. Continue the
    // normal event loop and refuse a host change or any asynchronous error.
    let supervisor = engine.browser().shell().supervisor();
    let [id] = supervisor.hosts()[..] else {
        panic!("expected one host")
    };
    let host = supervisor.host_pid(id).expect("missing host");
    let start = Instant::now();
    loop {
        engine.tick();
        // Keep consuming the software canvas while waiting. Otherwise the
        // final frame of a closed tab can itself hold up buffer retirement.
        let super::Content::Image(shared) = engine.content() else {
            panic!("expected software compositor")
        };
        if let Some((txn, _)) = shared.latest.lock().unwrap().as_ref() {
            shared
                .painted
                .fetch_max(*txn, std::sync::atomic::Ordering::AcqRel);
        }
        assert!(engine.errors().is_empty());
        assert_eq!(engine.tabs().len(), tabs);
        let current = engine.browser().shell().supervisor();
        assert_eq!(current.host_pid(id), Some(host));
        assert!(current.is_ready(id));
        if start.elapsed() >= Duration::from_secs(2)
            && let Some(data) = sample(host)
        {
            let row = serde_json::json!({
                "round": round, "tabs": tabs, "elapsed_ms": run.start.elapsed().as_millis(),
                "footprint": data
            });
            #[cfg(all(feature = "offline-gecko-reopen", debug_assertions))]
            let row = {
                let targets: BTreeSet<_> = engine
                    .browser()
                    .shell()
                    .tabs()
                    .filter_map(|tab| {
                        let binding = tab.binding?;
                        assert_eq!(binding.host, id);
                        Some(binding.target)
                    })
                    .collect();
                assert_eq!(targets.len(), tabs);
                let Some((buffers, largest_ring, bytes)) =
                    engine.compositor().offline_surface_usage(id, &targets)
                else {
                    assert!(
                        start.elapsed() < Duration::from_secs(5),
                        "unsettled surface registrations"
                    );
                    engine.browser_mut().wait(Duration::from_millis(20));
                    continue;
                };
                assert!(largest_ring <= 6 && bytes > 0);
                let mut row = row;
                row["surfaces"] = serde_json::json!({
                    "live": targets.len(), "buffers": buffers, "largest_ring": largest_ring, "bytes": bytes
                });
                row
            };
            println!("GECKO_SAMPLE {row}");
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(5), "no stable sample");
        engine.browser_mut().wait(Duration::from_millis(20));
    }
}
