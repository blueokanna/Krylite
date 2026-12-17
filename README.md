# Krylite

**An embedded Rust database for transactional local state.**

[简体中文](README.zh-CN.md) · [Project site](https://www.pulselink.top/Krylite/en/) · [Documentation](https://www.pulselink.top/Krylite/en/docs/) · [Published crate](https://crates.io/crates/krylite) · [Engine comparison](https://www.pulselink.top/Krylite/en/compare/) · [Benchmark](https://github.com/blueokanna/Krylite/blob/main/Benchmark.md) · [Changelog](CHANGELOG.md)

[![Verify](https://github.com/blueokanna/Krylite/actions/workflows/verify.yml/badge.svg?branch=main)](https://github.com/blueokanna/Krylite/actions/workflows/verify.yml)

The 0.1.3 source tree provides a dependency-free `no_std + alloc` core and requires Rust 1.89 or later. It includes a native transactional engine and interfaces for reading, writing and exchanging SQLite files. Native storage uses Krylite’s own WAL and checkpoint format. [Release status](docs/release.md)

| Interface | Designed for |
| :--- | :--- |
| **Native transactions** | Memory-resident integer-key tables, serializable optimistic transactions, and grouped WAL commits |
| **SQLite interchange** | Buffered rowid and `WITHOUT ROWID` reads, atomic native imports of compatible integer-key tables, and streaming file creation |
| **SQLite WAL writes** | Parameterized DML, INSERT and UPDATE conflict policies, conditional UPSERT, STRICT, AUTOINCREMENT, selected generated columns, column renames and drops, expression and partial indexes, composite foreign keys, cascades, deferred checks, selected BEFORE and AFTER triggers, and FULL or INCREMENTAL auto-vacuum |
| **File coordination** | Host-managed `WalIndex` in `no_std`, or optional `windows-wal` and `unix-wal` adapters using `std` for local Windows, Linux and macOS files |

`Statement` supports inner, left, right, full and cross joins on native data and SQLite images, including `USING` and `NATURAL`. Combine comparisons, `IN` lists and correlated subqueries with `AND`, `OR` and parentheses, then group, aggregate or rank the results. Complete equality keys can seek directly into UTF-8 `WITHOUT ROWID` trees.

`SqliteWriteBatch` coalesces dirty pages, edits packed leaves directly and processes column drops in batches. Eligible point updates skip unrelated overflow chains. Direct file writes require exclusion. Online writes require an active WAL index and compatible locks. On Unix, run SQLite in a separate process. SQL and schema support is partial. [Usage and limitations](docs/sqlite.md#页式-sql-写入) · [Seven workloads and point updates](docs/benchmarks.md)

## Native Rust engine

Use the checked-out sources as a path dependency. The example assumes the application and Krylite checkout are sibling directories. Embedded and WebAssembly applications supply an allocator and persistence adapter as needed by their runtime.

```toml
[dependencies]
krylite = { version = "=0.1.3", path = "../Krylite" }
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

To move compatible tables into the native engine, use the source’s backup or export mechanism to create a stable SQLite image. Turso-specific features such as `BEGIN CONCURRENT`, MVCC and cloud synchronization require separate migration work. Run the import example from the Krylite checkout.

```sh
cargo run --offline --locked --example import_sqlite -- ./snapshot.db readings ./krylite-import
```

Each imported table requires a single `INTEGER PRIMARY KEY` and must fit in memory. Repeat `--table <name>` to include additional tables in the same native commit. The example checkpoints and reopens the destination to verify the import. [SQLite interchange contract](docs/sqlite.md)

## Language integration

C, C++, Go, Python and Swift can connect directly to the native engine through the versioned C ABI. The bridge supports in-memory and file-backed databases, prepared statements, typed bindings, explicit transactions and checkpoints. Build the shared library from a source checkout. [API contract and Python usage](docs/bridge.md) · [C header](bridge/include/krylite.h)

```sh
cargo build --release --locked --manifest-path bridge/Cargo.toml
```

The WebAssembly guide embeds the Rust core. The Go, C/C++, Node.js, Java, Python, Swift, Objective-C, Kotlin and Flutter SQLite guides exercise separate file-interchange paths through each language’s SQLite driver. [Integration guides](site/en/docs/index.html#choose)

## Compatibility and measurements

Top-level `UPDATE SET` supports numeric arithmetic on native and SQLite page-backed tables. The SQL contract documents expression bounds, prior-row evaluation and the statement scope. General CTEs, view execution, virtual tables, and the full DDL, trigger and conflict grammars remain outside the supported SQL subset. [SQL support](docs/sqlite.md)

The recorded Windows comparison for the page engine covers seven read and write workloads. SQLite 3.55.0 had the lowest median in all seven. Krylite had lower medians than Turso 0.9.0-pre.10 in the four read workloads. The report includes raw samples, the targeted leaf and field update experiments, and the measurement protocol. [Benchmark report](docs/benchmarks.md#013-开发版的七类通用负载) · [Raw samples](docs/results/page-general-windows.csv)

Run `cargo test --offline --locked` for the native suite. Set `KRYLITE_SQLITE3` to a stock `sqlite3` executable to include the differential and interchange fixtures. [Test matrix](docs/testing.md) · [Apache-2.0 license](LICENSE)
