# Krylite

**An embedded Rust database for transactional local state.**

[简体中文](README.zh-CN.md) · [Documentation](https://github.com/blueokanna/Krylite/wiki/EN) · [Benchmark results](docs/benchmarks.md) · [Changelog](CHANGELOG.md)

[![Verify](https://github.com/blueokanna/Krylite/actions/workflows/verify.yml/badge.svg?branch=main)](https://github.com/blueokanna/Krylite/actions/workflows/verify.yml)

Krylite is an in-process database for integer-primary-key workloads. The `no_std + alloc` core keeps rows and indexes in memory and persists commits through a host-provided write-ahead log and checkpoint store. SQLite format 3 serves as the interchange format for supported tables.

| Interface | Scope |
| :--- | :--- |
| Native transactions | Serializable optimistic commits, immutable snapshots, point lookups, and ordered range scans |
| Native persistence | Grouped WAL writes, atomic checkpoint publication, and recovery with integrity verification |
| SQLite interchange | Buffered reads of committed rowid images, atomic single-table import, and generation of new SQLite files |

## Quick start

Krylite requires Rust **1.89 or later**. For a local source checkout, add the following dependency.

```toml
[dependencies]
krylite = { path = "../Krylite" }
```

```rust
use krylite::{Config, Database, MemoryStorage, Statement, Value};

fn main() -> krylite::Result<()> {
    let mut db = Database::open(MemoryStorage::default(), Config::default())?;
    let mut tx = db.begin();
    Statement::prepare("CREATE TABLE readings (id INTEGER PRIMARY KEY, value REAL)")?
        .execute(&mut tx, &[])?;
    Statement::prepare("INSERT INTO readings VALUES (?, ?)")?
        .execute(&mut tx, &[Value::Integer(42), Value::Real(18.5)])?;
    db.commit(tx)?;

    let snapshot = db.snapshot();
    let row = [Value::Integer(42), Value::Real(18.5)];
    assert_eq!(snapshot.get("readings", 42)?, Some(row.as_slice()));
    Ok(())
}
```

`MemoryStorage` is volatile. Run the file-backed example twice against the same directory to verify that the second invocation reopens the database and appends a row.

```sh
cargo run --locked --example persistent -- ./krylite-data
```

## Storage design

SQLite and Turso execute SQLite SQL over page-oriented storage. Krylite uses a structurally shared **Merkle Patricia tree** for native tables. Tree nodes carry key bounds, row counts, and content hashes. The same structure supports range counts, detection of changes in observed key intervals, and integrity checks during recovery. Validation of large point-read sets can traverse the original and current trees together and skip subtrees they still share.

A commit group synchronizes its WAL record before publishing a snapshot. Readers can continue on an existing snapshot during the write. Snapshot retention, WAL capacity, and checkpoint scheduling are part of the host's resource budget. [Architecture](https://github.com/blueokanna/Krylite/wiki/EN-Architecture) · [Storage contract](docs/storage.md)

## SQLite and Turso migration

Capture a stable SQLite snapshot using a procedure supported by the source engine. The import example copies one compatible table from the resulting image into a new native database, checkpoints it, and verifies it after reopening.

```sh
cargo run --locked --example import_sqlite -- ./snapshot.db readings ./krylite-import
```

Native tables require a single `INTEGER PRIMARY KEY`, and the writable working set must fit in memory. The SQL subset covers table creation, multi-row inserts, updates, deletes, projections, `COUNT(*)`, and primary-key ordering and pagination. Joins, secondary indexes, foreign keys, in-place writes to SQLite files, and the Turso driver and sync APIs are outside the 0.1.1 scope. [Migration guide](https://github.com/blueokanna/Krylite/wiki/EN-Migration) · [SQLite interchange contract](docs/sqlite.md)

## Performance and verification

| 0.1.1 workload | Krylite | Turso 0.9.0-pre.10 MVCC |
| :--- | ---: | ---: |
| Hot primary-key reads, queries/s | 12,375,264 | 308,205 |
| Fixed mixed workload, serial admission, rows/s | 15,908 | 12,977 |
| Write-only, 64-slot Krylite queue, rows/s | 219,123 | 451,260 |

Figures are medians of four runs on one Windows x86-64 host. Native Krylite data was memory-resident. The report provides queue settings, durability configuration, checkpoints, and raw results for both Turso baselines. [Benchmark protocol and data](docs/benchmarks.md)

Run `cargo test --locked` from the source checkout. Set `KRYLITE_SQLITE3` to a stock `sqlite3` executable to enable the SQLite differential and interchange cases. CI also checks crash recovery, bare-metal targets, and WebAssembly. [Verification guide](https://github.com/blueokanna/Krylite/wiki/EN-Verification) · [Apache-2.0 license](LICENSE)
