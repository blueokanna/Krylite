# Krylite

[简体中文](README.zh-CN.md) · [Storage](docs/storage.md) · [SQLite interchange](docs/sqlite.md) · [Verification](docs/testing.md) · [Benchmarks](docs/benchmarks.md) · [Changelog](CHANGELOG.md)

Krylite is an in-process database for Rust applications that manage local state. It provides immutable snapshots, optimistic serializable transactions, a write-ahead log (WAL), and a SQL subset for primary-key workloads. Its `no_std + alloc` core uses host-supplied storage for persistence. Use the SQLite interface to inspect committed format 3 images or exchange data with applications that use SQLite.

| Operation | Interface | Memory model |
| --- | --- | --- |
| Read and write a Krylite database | `Database`, `Transaction`, `Snapshot` | Rows and indexes reside in memory. The WAL and checkpoints provide persistence. |
| Read a SQLite image | `sqlite::SqliteReader`, `Statement::prepare_sqlite` | Caller-owned page and record buffers. Results can be streamed one row at a time. |
| Write a SQLite image | `sqlite::SqliteImageWriter`, `sqlite::export_sqlite` | A sorted stream or snapshot is encoded into a private destination with bounded page and record workspace. |

## Installation

Krylite targets Rust **1.89 or later**. The Cargo package and Rust import are both named `krylite`. Use a path dependency for a source checkout, or run `cargo add krylite@0.1.1` once that version is published.

```toml
[dependencies]
krylite = { path = "../Krylite" }
```

## First transaction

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
    assert_eq!(db.snapshot().get("readings", 42)?,
        Some(&[Value::Integer(42), Value::Real(18.5)][..]));
    Ok(())
}
```

Writes first enter a transaction-local ordered map. Point reads see pending replacements and deletions immediately. The first range read after a write materializes a private Merkle Patricia tree. Deleting the largest key also resolves the new maximum for automatic rowid allocation. Point inserts can defer branch construction until commit. A merge rebuilds shared prefixes once per batch of sorted changes.

On targets with pointer atomics, `SharedDatabase::with_queue_capacity` sets the FIFO admission limit independently of the WAL group size. The host drives `try_flush_pending()`. Each group validates point reads and observed key intervals in queue order, synchronizes the WAL once and publishes one snapshot. Readers retain a consistent view during storage I/O. Targets without pointer atomics use the single-owner `Database` API.

| Outcome | Application response |
| --- | --- |
| `submit` returns the transaction | The queue is full. Retain the transaction and retry admission when capacity becomes available. |
| `Error::Conflict` | Start a fresh transaction and repeat the reads that determine the write. |
| `Error::Indeterminate` | Reopen storage and reconcile the operation against durable application state before retrying. |

`MemoryStorage` is volatile. A persistent `Storage` adapter must preserve every synchronized WAL prefix, synchronize data and length changes, and durably publish checkpoints atomically. The host schedules `checkpoint_if_needed()`. Transaction byte limits apply to the encoded WAL payload at commit. They do not bound the working set of a transaction or the memory retained by long-lived snapshots.

Run the file-backed example from a source checkout with `cargo run --locked --example persistent -- ./krylite-data`. It accepts a WAL directory and an optional separate checkpoint directory. To reopen a database created before the project rename, supply its existing directories in the same order. [Storage format and adapter contract](docs/storage.md)

## Native queries

`Statement::query` returns owned columns and rows. `Statement::query_each` lends projected values to a callback, including text and BLOBs. `ControlFlow::Break` ends traversal immediately. `Snapshot::count_range` and `Transaction::count_range` sum fully covered subtrees. SQL `COUNT(*)` uses the same path for primary-key intervals without residual predicates.

```rust
use core::ops::ControlFlow;
use krylite::{Snapshot, Statement, Value};

fn sample_ids(snapshot: &Snapshot, first: i64) -> krylite::Result<Vec<i64>> {
    let query = Statement::prepare("SELECT id FROM readings WHERE id >= ? ORDER BY id LIMIT 32")?;
    let mut ids = Vec::new();
    query.query_each(snapshot, &[Value::Integer(first)], |row| {
        if let Some(Value::Integer(id)) = row.get(0) {
            ids.push(*id);
        }
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(ids)
}
```

## SQLite images

Use `sqlite::import_sqlite_table` to load one compatible integer-primary-key table from a stable SQLite image in a single native commit. The imported table is writable through Krylite. [Import scope and limits](docs/sqlite.md#导入原生数据库)

`SqliteReader::open(source, pages)` takes a `ReadAt` source and page storage. A single page buffer is sufficient. Additional pages activate a bounded cache. The record buffer sets the maximum payload that `get`, `scan`, and streaming SQL projection can materialize. `scan_rowids` and `COUNT(*)` without a residual filter traverse the table without loading row payloads.

```rust
use core::ops::ControlFlow;
use krylite::{Statement, Value, sqlite::{ReadAt, SqliteReader}};

fn inspect(source: impl ReadAt, page: &mut [u8], record: &mut [u8]) -> krylite::Result<()> {
    let mut db = SqliteReader::open(source, page)?;
    let select = Statement::prepare("SELECT value FROM readings WHERE id >= ? ORDER BY id LIMIT 100")?;
    let mut query = select.prepare_sqlite(&mut db, record)?;
    query.query(&[Value::Integer(42)], record, |row| {
        assert_eq!(row.len(), 1);
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(())
}
```

Provide a stable, committed image, such as a file produced by SQLite `VACUUM INTO`. The reader traverses rowid table B-trees and overflow chains and decodes UTF-8, UTF-16LE, and UTF-16BE records. It requires rollback-format headers. A live SQLite database, its journal, and its WAL require SQLite-managed snapshot or backup handling.

`SqliteImageWriter` builds new SQLite files larger than RAM by accepting rows in ascending rowid order and enforcing a maximum encoded record size. `export_sqlite` uses the same builder for native snapshots. Both APIs truncate and synchronize the destination. To replace an existing file, write a separate image and have the host publish it atomically after success. [SQLite format and interchange contract](docs/sqlite.md)

## SQL and platform scope

The SQL subset includes `CREATE TABLE`, multi-row `INSERT [OR REPLACE]`, `UPDATE`, `DELETE`, projections, `COUNT(*)`, primary-key ordering, both SQLite `LIMIT` syntaxes and positional bindings. `SELECT`, `UPDATE` and `DELETE` share comparison, null-test and `AND` predicates. Updates and deletes without `WHERE` affect the entire table. Assignments accept literals and parameters on non-key columns. Native tables require one `INTEGER PRIMARY KEY`. Streaming SQL on SQLite images requires a compatible declaration. Raw rowid access can read a wider range of schemas.

The writable engine uses the Krylite WAL and checkpoint format. In-place SQLite writes, SQLite WAL replay, `WITHOUT ROWID`, joins, secondary-index queries, foreign keys, and databases larger than RAM in the writable engine are outside the current implementation. Page I/O on embedded or WASM targets uses the platform's `ReadAt` and `Storage` adapters. Hardware durability requires verification against the target filesystem or flash controller.

## Verification

```sh
cargo test --locked
cargo test --release --locked
cargo clippy --all-targets --locked -- -D warnings
cargo check --locked --target thumbv6m-none-eabi
cargo check --locked --target aarch64-unknown-none-softfloat
cargo build --release --locked --manifest-path tests/wasm/Cargo.toml --target wasm32-unknown-unknown
node tests/wasm/run.mjs
```

Set `KRYLITE_SQLITE3` to the path of a stock `sqlite3` executable to run two-way format validation and SQL differential tests. The test methodology follows SQLite's approach to anomaly testing, corrupted images, boundary conditions, and regression testing. [Test procedures and coverage boundaries](docs/testing.md)

## Performance measurements

The [comparison protocol](docs/benchmarks.md) uses identical result sets across engines, rotates execution order and reports checkpoints separately. Set `KRYLITE_WARMUPS=1` and `KRYLITE_TRIALS=4` to reproduce the four measured trials. `KRYLITE_SCHEDULING=serial` admits one writer per engine. The default `adaptive` mode serializes admission for SQLite WAL and Turso WAL while allowing concurrent submissions to Krylite and Turso MVCC. The [concurrency workload](docs/concurrency.md) also probes batches while commits are in flight. Those probes can return different row counts depending on the schedule.

```sh
cargo run --release --locked --manifest-path benchmarks/Cargo.toml --features turso -- fixed all 200 200 12 8 24
```

## License

Krylite is licensed under Apache-2.0. [License text](LICENSE)
