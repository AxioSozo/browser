# Address bar rows from history: evidence and gate

Everything here is synthetic (`gen.py`, hosts end in `.test` or `.example`). Nothing comes from a real profile.

**State: the Rust code has never been compiled or run.** The figures below come from a C model with the same SQL and
the same algorithm (`cand_b.h`), against the query of `History::suggest` as it is on `main`, in the same SQLite
(3.55.0) with the same PRAGMAs. They say the idea works. They say nothing yet about the Rust code.

## Measured with the C model

CPU per key, 1,234 keys in 62 typing sessions (`trace.txt`), three paired runs, the second one shown. The machine was
busy, so CPU time is given and not wall time.

| 200,000 pages, 800,000 visits | now | model |
|---|---|---|
| p50 | 55.3 ms | 0.34 ms |
| p90 | 61.7 ms | 1.80 ms |
| p99 | 75.9 ms | 42.6 ms |
| max | 85.6 ms | 63.3 ms |
| whole trace | 69.2 s | 3.4 s |
| keys over 8.3 ms (one frame at 120 Hz) | 1,234 | 79 |
| allocations per key, p50 | 200,027 | 48 |

With 20,000 pages: p50 5.3 to 0.19 ms, p99 7.1 to 4.3 ms, whole trace 6.7 to 0.50 s.

- Answers that differ: 0 of 1,234 keys, and 0 of 388,751 comparisons in the random check (`prop_b.c`), which caught
  5 of 5 deliberately broken variants.
- The statements in `history_top.rs` were also replayed from Python on small databases: 11,038 keys, 0 different.
- File 91.6 to 101.3 MB (+10.5%). Making the indexes took 0.3 s CPU, with `synchronous = OFF`.
- Writing a new page 0.045 to 0.056 ms CPU. Changing a title and clearing 1,000 pages: no measurable change.
- Cleared text was found in no file afterwards.

**Missed target.** Set before any candidate existed: p99 at most 1 ms, max at most 4 ms, and at most 512 KiB of extra
memory. The model still reads the whole table for 64 of the 1,234 keys (text that is neither common nor typed from
text that was), which is the p99. Peak memory of the process went up 1.1 MB.

## Gate before this may merge

1. `cargo test --locked -p native-shell` and
   `cargo clippy --locked -p native-shell --all-targets -- -D warnings` pass.
2. `history_bench`, release build, on the base commit (with only `history_bench.rs` added) and on this branch, each on
   its own copy of the same file:

       python3 gen.py 200000 600000 <root>/identity-1/history.sqlite
       cargo run --release --locked -p native-shell --example history_bench -- <root> trace.txt

3. The `answers` hash is the same on both, p50 at least 50 times lower, total at least 10 times lower, p99 not higher,
   first open (makes the indexes) at most 500 ms, file at most 12% larger, peak memory at most 1.5 MB higher.

If any of these fails, park it.

## Risks and the way back

- The first open after the update makes the indexes on the thread that opens the file.
- Whatever the fast route cannot read goes to the original query. That covers a row another program wrote, a missing
  index and a disk too full to make the indexes: slower, same rows.
- `user_version` goes from 1 to 2. From reading the code, an older shell opens such a file as a newer one's and keeps
  working. This has not been tested.
- Way back: revert the commit. The indexes stay in the file and cost disk space until they are dropped.

The C model and this file can be left out of the final merge; `history_bench.rs`, `gen.py` and `trace.txt` are what the
gate needs.
