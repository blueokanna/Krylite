# Krylite

**An embedded Rust database for transactional local state.**

[简体中文](README.zh-CN.md) · [Documentation](https://github.com/blueokanna/Krylite/wiki/EN) · [Benchmark results](docs/benchmarks.md) · [Changelog](CHANGELOG.md)

[![Verify](https://github.com/blueokanna/Krylite/actions/workflows/verify.yml/badge.svg?branch=main)](https://github.com/blueokanna/Krylite/actions/workflows/verify.yml)

Krylite is a `no_std + alloc` library for integer-primary-key transactions and SQLite file interchange. Applications supply persistent storage through Rust traits. The library requires Rust 1.89 or later and uses neither the Rust standard library nor a SQLite C binding.

| Interface | Storage and query model |
| :--- | :--- |
| **Native transactions** | Memory-resident tables, serializable optimistic transactions, grouped WAL, and verified recovery |
| **SQLite interchange** | Buffered reads of committed rowid images, atomic table imports, and streaming creation of new SQLite files |

## Native Rust engine

For a local source checkout, add the following dependency.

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

## Streaming SQLite images

`SqliteImageWriter` builds a new SQLite file from rows supplied in primary-key order. `SqliteRows::append_blob` streams a BLOB from a `ReadAt` source directly into SQLite pages. The writer batches contiguous overflow pages in an I/O buffer of at most 64 KiB, and synchronizes the completed image through `WriteImage`. The host publishes the synchronized image through its own atomic replacement mechanism. [SQLite file format and I/O contracts](docs/sqlite.md#导出路径)

## SQLite and Turso migration

Capture a stable SQLite snapshot using a procedure supported by the source engine. The import example copies compatible tables from that image in one native commit, checkpoints, and verifies the result after reopening. Repeat `--table <name>` to include additional tables in the same commit.

```sh
cargo run --locked --example import_sqlite -- ./snapshot.db readings ./krylite-import
```

Native tables require a single `INTEGER PRIMARY KEY` and a memory-resident writable working set. Native SQL covers primary-key reads, ranges, and mutations. Turso-specific SQL, `BEGIN CONCURRENT`, Rust driver APIs, and synchronization require application changes. [Migration guide](https://github.com/blueokanna/Krylite/wiki/EN-Migration) · [SQLite interchange contract](docs/sqlite.md)

## Performance and verification

| Native 0.1.1 workload | Krylite | Turso 0.9.0-pre.10 MVCC |
| :--- | ---: | ---: |
| Hot primary-key reads, queries/s | 12,375,264 | 308,205 |
| Fixed mixed workload, serial admission, rows/s | 15,908 | 12,977 |
| Write-only, 64-slot Krylite queue, rows/s | 219,123 | 451,260 |

The native figures are medians of four runs on one Windows x86-64 host with memory-resident Krylite data. The benchmark report also covers bounded-memory image creation and external SQLite and Turso WAL baselines. [Benchmark protocol and data](docs/benchmarks.md)

Run `cargo test --locked` for the native suite, including subprocess crash recovery. Set `KRYLITE_SQLITE3` to a stock `sqlite3` executable to include the differential and interchange fixtures. File-system examples, integration tests, and benchmark executables use host APIs outside the library. [Test matrix](docs/testing.md) · [Apache-2.0 license](LICENSE)
