//! Shared bench helpers: argument parsing, machine load, rusage, JSON fragments.

use std::collections::HashMap;

pub struct Args {
    pub command: String,
    values: HashMap<String, String>,
    pub raw: Vec<String>,
}

impl Args {
    pub fn parse() -> Args {
        let raw: Vec<String> = std::env::args().skip(1).collect();
        let command = raw.first().cloned().unwrap_or_default();
        let mut values = HashMap::new();
        let mut index = 1;
        while index < raw.len() {
            let key = raw[index].trim_start_matches("--").to_string();
            if index + 1 < raw.len() && !raw[index + 1].starts_with("--") {
                values.insert(key, raw[index + 1].clone());
                index += 2;
            } else {
                values.insert(key, "true".into());
                index += 1;
            }
        }
        Args { command, values, raw }
    }

    pub fn str(&self, key: &str, default: &str) -> String {
        self.values.get(key).cloned().unwrap_or_else(|| default.to_string())
    }
    pub fn u32(&self, key: &str, default: u32) -> u32 {
        self.values.get(key).and_then(|v| v.parse().ok()).unwrap_or(default)
    }
    pub fn f64(&self, key: &str, default: f64) -> f64 {
        self.values.get(key).and_then(|v| v.parse().ok()).unwrap_or(default)
    }
    pub fn flag(&self, key: &str) -> bool {
        self.values.get(key).is_some_and(|v| v == "true")
    }
    /// The options to pass through to the spawned producer.
    pub fn passthrough(&self) -> Vec<String> {
        self.raw[1..].to_vec()
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn load_average() -> [f64; 3] {
    let mut loads = [0f64; 3];
    unsafe { libc::getloadavg(loads.as_mut_ptr(), 3) };
    loads
}

/// (user, system) CPU microseconds of this process.
pub fn rusage_self_us() -> (u64, u64) {
    unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut usage);
        let us = |t: libc::timeval| t.tv_sec as u64 * 1_000_000 + t.tv_usec as u64;
        (us(usage.ru_utime), us(usage.ru_stime))
    }
}

/// Context switches (voluntary, involuntary) of this process.
pub fn context_switches() -> (u64, u64) {
    unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut usage);
        (usage.ru_nvcsw as u64, usage.ru_nivcsw as u64)
    }
}

/// Free memory in MiB: macOS free+speculative pages (vm_stat), Linux MemAvailable.
pub fn free_memory_mib() -> f64 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(text) = std::fs::read_to_string("/proc/meminfo") {
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("MemAvailable:") {
                    let kib: f64 = rest.trim().trim_end_matches("kB").trim().parse().unwrap_or(0.0);
                    return kib / 1024.0;
                }
            }
        }
        -1.0
    }
    #[cfg(target_os = "macos")]
    {
        let Ok(output) = std::process::Command::new("/usr/bin/vm_stat").output() else {
            return -1.0;
        };
        let text = String::from_utf8_lossy(&output.stdout);
        let page: f64 = text
            .lines()
            .next()
            .and_then(|line| line.split("page size of ").nth(1))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|value| value.parse().ok())
            .unwrap_or(16384.0);
        let pages = |label: &str| -> f64 {
            text.lines()
                .find(|line| line.starts_with(label))
                .and_then(|line| line.split(':').nth(1))
                .map(|value| value.trim().trim_end_matches('.').parse().unwrap_or(0.0))
                .unwrap_or(0.0)
        };
        (pages("Pages free") + pages("Pages speculative")) * page / (1024.0 * 1024.0)
    }
}

pub fn machine_json() -> String {
    let load = load_average();
    format!("\"load_avg\":[{:.2},{:.2},{:.2}],\"free_mem_mib\":{:.0}", load[0], load[1], load[2], free_memory_mib())
}

/// Shell teardown with a deadline (a hung host must not hang the shell): closes the
/// host's stdin (its shutdown signal), collects its report on a reader thread, waits at
/// most `deadline_ms`, then SIGKILLs it. Returns (report, killed).
pub fn finish_child(
    child: &mut std::process::Child,
    stdin: std::process::ChildStdin,
    deadline_ms: u64,
) -> (String, bool) {
    use std::io::Read;
    drop(stdin);
    let reader = child.stdout.take().map(|mut out| {
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = out.read_to_string(&mut text);
            text
        })
    });
    let start = std::time::Instant::now();
    let mut killed = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed().as_millis() as u64 >= deadline_ms => {
                let _ = child.kill();
                let _ = child.wait();
                killed = true;
                break;
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(5)),
            Err(_) => break,
        }
    }
    // The pipe closes when the host exits (or is killed), so the reader ends.
    let report = reader.and_then(|handle| handle.join().ok()).unwrap_or_default();
    (report, killed)
}
