# Krylite

**An embedded Rust database for transactional local state.**

[简体中文](README.zh-CN.md) · [Project site](https://www.pulselink.top/Krylite/en/) · [Documentation](https://www.pulselink.top/Krylite/en/docs/) · [Published crate](https://crates.io/crates/krylite) · [Engine comparison](https://www.pulselink.top/Krylite/en/compare/) · [Benchmark](https://github.com/blueokanna/Krylite/blob/main/Benchmark.md) · [Changelog](CHANGELOG.md)

[![Verify](https://github.com/blueokanna/Krylite/actions/workflows/verify.yml/badge.svg?branch=main)](https://github.com/blueokanna/Krylite/actions/workflows/verify.yml)

Krylite 0.1.2 supports two writable engines and streaming SQLite file interchange. The default Rust core uses `no_std + alloc`. The optional `sqlite-file` feature adds upstream SQLite on host platforms. Both require Rust 1.89 or later.

| Interface | Designed for |
| :--- | :--- |
| **SQLite file transactions** · `sqlite-file` | In-place SQL updates, secondary indexes, constraints, JOINs, and tables larger than RAM |
| **Native transactions** · default | Memory-resident integer-key tables, serializable optimistic transactions, and grouped WAL commits |
| **SQLite interchange** · default | Buffered reads of committed rowid images, atomic native imports, and streaming creation of new SQLite files |

## Writable SQLite files

```toml
[dependencies]
krylite = { version = "0.1.2", features = ["sqlite-file"] }
```

`FileDatabase::open` opens an existing SQLite file for in-place writes. `open_or_create` also permits creating the file. Both enable WAL, `synchronous=FULL`, and foreign key enforcement. The exposed `rusqlite` connection supports parameterized statements, streaming result rows, and incremental BLOB I/O.

```rust
fn update_reading(path: &std::path::Path, id: i64, value: f64) -> Result<usize, Box<dyn std::error::Error>> {
    use krylite::sqlite::{FileConfig, FileDatabase, driver::{TransactionBehavior, params}};

    let mut db = FileDatabase::open(path, FileConfig::default())?;
    let tx = db.connection_mut().transaction_with_behavior(TransactionBehavior::Immediate)?;
    let changed = tx.execute("UPDATE readings SET value = ?1 WHERE id = ?2", params![value, id])?;
    tx.commit()?;
    Ok(changed)
}
```

The main database page cache defaults to an 8 MiB target per connection. SQLite can spill dirty pages and temporary tables to disk. Applications can observe WAL checkpoint progress, including when a long-lived reader limits it. Durability depends on the SQLite VFS, filesystem, and storage device. [File API and operating limits](docs/sqlite.md#sqlite-文件事务)

## Native Rust engine

To use the portable core from crates.io, add the following dependency. Embedded and WebAssembly targets provide their own allocator and persistence adapter where needed.

```toml
[dependencies]
krylite = { version = "0.1.2", default-features = false }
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

A commit group synchronizes its WAL record before publishing a snapshot. Older versions remain available while a reader or transaction holds them. `Snapshot::downgrade` lets caches retain a weak reference without pinning rows. A native checkpoint streams the complete current state through bounded scratch space. Its write volume depends on the current database size. The `Storage` adapter defines the guarantees for sync and atomic checkpoint publication. [Architecture](https://github.com/blueokanna/Krylite/wiki/EN-Architecture) · [Storage contract](docs/storage.md)

## Streaming SQLite images

`SqliteImageWriter` builds a new SQLite file from rows supplied in primary-key order. `SqliteRows::append_blob` streams a BLOB from a `ReadAt` source directly into SQLite pages. The writer batches contiguous overflow pages in an I/O buffer of at most 64 KiB, and synchronizes the completed image through `WriteImage`. The host publishes the synchronized image through its own atomic replacement mechanism. [SQLite file format and I/O contracts](docs/sqlite.md#导出路径)

## SQLite and Turso migration

Open a SQLite-compatible local file with `sqlite-file` to preserve its schema and keep using SQLite SQL. Turso applications need to validate their local file format and migrate driver calls. Turso-specific features such as `BEGIN CONCURRENT`, MVCC and cloud synchronization require separate solutions. To move compatible tables into the portable native engine, take a stable source snapshot and run the following example.

```sh
cargo run --locked --example import_sqlite -- ./snapshot.db readings ./krylite-import
```

Each imported table requires a single `INTEGER PRIMARY KEY` and must fit in memory. Repeat `--table <name>` to include additional tables in the same native commit. The example checkpoints and reopens the destination to verify the import. [Migration guide](https://github.com/blueokanna/Krylite/wiki/EN-Migration) · [SQLite interchange contract](docs/sqlite.md)

## Language integration

The [integration matrix](https://www.pulselink.top/Krylite/en/docs/#choose) lists entry points and runtime requirements. Rust exposes Krylite’s API. WebAssembly embeds the `no_std + alloc` core. Go, C/C++, Node.js, Java, Python, Swift, Objective-C, Kotlin and Flutter use their SQLite drivers to read and write the same standard SQLite file. The integration checks exercise parameter binding, commit, rollback, and reopening through Krylite.

## Performance and verification

Steady-state medians for updates and indexed JOINs on a 270 MB database. Each backend ran three 30-second trials with a 192 MiB process-memory cap, `synchronous=FULL`, and a truncating checkpoint every 256 commits.

| Page-WAL backend | Transactions/s | Request P99 |
| :--- | ---: | ---: |
| Krylite 0.1.2 file backend | 1,914.39 | 0.814 ms |
| Direct SQLite 3.55.0 | 1,791.45 | 0.963 ms |
| Turso 0.9.0-pre.10 | 1,729.39 | 0.912 ms |

The two SQLite entries share an engine build. The benchmark report includes per-trial variation, checkpoint-specific latency, recovery results, and historical native-engine figures. [Benchmark protocol and data](docs/benchmarks.md#012-文件后端稳态对照)

Run `cargo test --locked` for the native suite and `cargo test --locked --features sqlite-file` for writable SQLite interoperability. Set `KRYLITE_SQLITE3` to a stock `sqlite3` executable to include the differential and interchange fixtures. [Test matrix](docs/testing.md) · [Apache-2.0 license](LICENSE)
