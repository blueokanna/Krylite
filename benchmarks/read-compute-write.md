# Local read–compute–write benchmark

The current harness compares the independent SQLite C engine, Turso page WAL, and Turso MVCC at 1, 4, and 16 workers. The archived 0.1.2 Windows run also measured the previous Krylite File adapter. The Turso reference uses the same transaction shape with its own runtime, hardware, and I/O settings. [TursoDB vs SQLite reference](https://tursodb.cn/zh-cn/compare/turso-vs-sqlite/)

## Workload

- Each trial starts with a fresh on-disk ledger of 1,024 rows. Each worker has its own connection and cycles through a private, contiguous range of 64 primary keys. Each transaction begins, reads one key, computes a new value, updates the same row and its generation, then commits. The compute loop repeatedly evaluates the same deterministic value transform for at least 2 ms of elapsed time and feeds the result into the update. It uses CPU and can run longer when the OS preempts a worker.
- Direct SQLite and Turso page WAL use `BEGIN IMMEDIATE`, so writer admission happens before the read and compute. The archived Krylite File adapter used the same transaction mode. Turso MVCC uses `BEGIN CONCURRENT`. Before timing each MVCC trial, a capability probe opens concurrent transactions on two connections, updates separate keys while both transactions are still open, then rolls both back.
- Every connection checks the active journal mode and reads back `synchronous=2` (`FULL`), 4 KiB pages, foreign keys enabled, and an 8 MiB page-cache target. Page WAL verifies `wal_autocheckpoint=0` and MVCC verifies `mvcc_checkpoint_threshold=-1`. These checks verify engine settings. Power-loss behavior depends on the storage stack and was outside this test.
- Workers use a zero driver busy timeout and the same application retry policy. A retryable busy, lock, or conflict error causes a rollback if the transaction is still open, a 1 ms sleep, and a full retry. The current per-request retry budget is 120 s on every backend. The archived local run below used 30 s. Exhausting the budget fails the trial and the benchmark job. Latency covers admission, compute, commit and retries. Throughput uses elapsed time from the first request start through the last commit. Statements are prepared before requests begin.
- Seeding, connection setup, a final explicit `TRUNCATE` checkpoint, and verification are outside the request timer. The CSV records checkpoint duration separately. After the checkpoint all database handles are dropped. The database is reopened and every ordered key, generation and value is checked against the expected ledger, including untouched keys and exact row count. Every request also checks the read generation and the number of rows updated.

## Windows results

The local run took place on December 16, 2026, on Windows 11 Pro for Workstations x86-64, build 26300, with an Intel Core i7-11850H (8 cores, 16 logical processors) and a ZHITAI PC005 Active 1 TB NVMe SSD on NTFS. The release build used Rust 1.100.1 (`20ddd0171`, `x86_64-pc-windows-msvc`) and the benchmark changes on base commit `bbb9fc1`. Krylite File 0.1.2 and direct `rusqlite` 0.44.0 both used bundled SQLite 3.55.0. Both Turso modes used `turso` 0.9.0-pre.10 through the locked `turso-preview` feature.

Each group used one warm-up and four measured trials with 256 commits per worker. Engine order rotated so each engine ran in each position once per worker count. All 48 measured trials passed the exact reopen check, covering 86,016 commits. The table shows medians across trials and the observed throughput range. [Raw Windows CSV](read-compute-write-windows.csv)

| Workers | Backend | Median tx/s | Tx/s range | Median P99 (ms) | Median retry attempts | Median requests retried |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 1 | Krylite File | 389.3 | 385.2–390.6 | 2.98 | 0 | 0.0% |
| 1 | Direct SQLite | 385.9 | 384.8–391.3 | 2.96 | 0 | 0.0% |
| 1 | Turso page WAL | 387.7 | 384.5–393.5 | 2.95 | 0 | 0.0% |
| 1 | Turso MVCC | 387.5 | 383.3–391.9 | 2.84 | 0 | 0.0% |
| 4 | Krylite File | 378.6 | 375.8–381.8 | 3.12 | 3,460.5 | 0.4% |
| 4 | Direct SQLite | 373.8 | 371.8–378.7 | 3.15 | 3,084.5 | 0.4% |
| 4 | Turso page WAL | 383.7 | 378.3–384.6 | 5.46 | 3,737.5 | 0.9% |
| 4 | Turso MVCC | 1,545.2 | 1,536.9–1,554.9 | 3.02 | 0 | 0.0% |
| 16 | Krylite File | 375.1 | 367.5–376.1 | 3.12 | 60,603 | 0.5% |
| 16 | Direct SQLite | 374.6 | 367.5–377.9 | 3.20 | 64,542.5 | 0.6% |
| 16 | Turso page WAL | 385.3 | 370.4–386.5 | 1,102.42 | 80,168 | 2.4% |
| 16 | Turso MVCC | 5,110.9 | 4,711.2–5,442.3 | 4.66 | 0 | 0.0% |

The Krylite File and direct SQLite throughput ranges overlap at each worker count. Fewer than 1% of their requests needed retries in every trial. P99 alone cannot characterize that small tail, even when those requests account for many retry attempts. Turso MVCC's 16-worker trial P99 ranged from 3.69 to 6.94 ms. These results apply to this small, disjoint-key ledger and the measured commit interval.

## Reproduce on Windows

Run from the repository root in PowerShell. The full sweep uses the preview feature for both Turso modes. This gives them the same engine build and exposes the page WAL checkpoint control used by the harness.

```powershell
cargo build --release --locked --manifest-path benchmarks\Cargo.toml --features turso-preview
if ($LASTEXITCODE -ne 0) { throw 'Benchmark build failed' }
$env:KRYLITE_BENCH_DIR = 'benchmarks\target'
$env:KRYLITE_WARMUPS = '1'
$env:KRYLITE_TRIALS = '4'
& .\benchmarks\target\release\krylite-benchmark.exe read-compute-write all all 256 |
    Set-Content -Encoding ascii benchmarks\target\read-compute-write.csv
if ($LASTEXITCODE -ne 0) { throw 'Benchmark run failed' }
```

The CLI also accepts a single backend (`sqlite`, `turso-wal`, or `turso-mvcc`) and a single worker count (`1`, `4`, or `16`). The current full sweep yields 36 measured trials. Each warm-up repeats a full trial and its ledger validation. Keep results from each Actions runner with its hardware, OS, and toolchain metadata.

## CSV schema

```text
backend,workers,transactions_per_worker,trial,position,transactions,elapsed_ns,tx_per_s,p50_us,p95_us,p99_us,retries,retried_requests,checkpoint_us,verified_rows
```

Each row is a measured trial. `trial` and `position` are one-based, and `position` gives the order within the worker count and trial. `transactions` counts successful commits. `p50_us`, `p95_us`, and `p99_us` use the nearest rank within the row's trial. `retries` counts all failed attempts that were retried, while `retried_requests` counts distinct requests that needed a retry. `checkpoint_us` covers the final explicit checkpoint. `verified_rows` counts the expected rows checked after reopening.
