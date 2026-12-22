//! `history_bench <root> <trace>`: the address bar's history rows for every key of a typing trace, over
//! `<root>/identity-1/history.sqlite`. Prints CPU time per key and a hash of every answer, so the same file run on
//! two commits shows both the speed and whether the rows are the same. The first line is the time to open.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;
use std::time::Instant;

use native_shell::history::Histories;

fn cpu_ms() -> f64 {
    // SAFETY: clock_gettime fills a timespec of our own.
    unsafe {
        let mut t: libc::timespec = std::mem::zeroed();
        assert_eq!(libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t), 0);
        t.tv_sec as f64 * 1e3 + t.tv_nsec as f64 / 1e6
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut histories = Histories::new(Path::new(&args[1]));
    let (began, cpu) = (Instant::now(), cpu_ms());
    let history = histories.of(1).unwrap();
    println!("open wall {:.1} ms, cpu {:.1} ms", began.elapsed().as_secs_f64() * 1e3, cpu_ms() - cpu);
    let trace = std::fs::read_to_string(&args[2]).unwrap();
    let (mut spent, mut answers) = (Vec::new(), DefaultHasher::new());
    for key in trace.lines().filter(|l| !l.starts_with('#')) {
        let cpu = cpu_ms();
        let rows = history.suggest(key, 6).unwrap();
        spent.push(cpu_ms() - cpu);
        for row in rows {
            (key, row.url, row.title, row.frecency.to_bits()).hash(&mut answers);
        }
    }
    let total: f64 = spent.iter().sum();
    spent.sort_by(f64::total_cmp);
    let at = |q: f64| spent[(q * (spent.len() - 1) as f64).round() as usize];
    println!(
        "keys {} cpu ms p50 {:.3} p90 {:.3} p99 {:.3} max {:.3} total {total:.0} answers {:016x}",
        spent.len(),
        at(0.5),
        at(0.9),
        at(0.99),
        at(1.0),
        answers.finish()
    );
}
