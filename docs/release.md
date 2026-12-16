# Crates.io release

`krylite` 0.1.3 is an unpublished development version under Apache-2.0. Publication stays on hold pending further SQL compatibility, recovery and concurrency verification. The checkout includes native transactions, SQLite image interchange and direct WAL-mode writes to rowid and `WITHOUT ROWID` tables. SQLite and Turso serve as independent interoperability and benchmark references. The native WAL and checkpoint format remains at version 1.

```sh
cargo +1.89.0 test --offline --locked
cargo test --offline --release --locked
cargo clippy --offline --all-targets --locked -- -D warnings
cargo package --offline --locked --list
```

Use `KRYLITE_SQLITE3` to enable comparisons with an independent stock SQLite executable. The Rust and WASM integration examples depend on the local 0.1.3 checkout and can build offline with the toolchains and targets installed. [Verification](testing.md)

## Deployment scope

Krylite supports local integer-primary-key tables whose native rows and indexes fit in memory. Export a stable SQLite image from the source, import the required tables, and compare the source and destination counts and values before changing application traffic. Use the Krylite API with a storage adapter that meets the durability contract. [SQLite interchange](sqlite.md) · [Storage contract](storage.md)

| Application dependency | 0.1.3 source checkout |
| --- | --- |
| Primary-key reads, range scans, local writes | Native transactions and snapshots. Validate the application's statements against the supported SQL subset. |
| Existing SQLite or SQLite-compatible Turso files | Read rowid or `WITHOUT ROWID` tables from a consistent image. Native import requires compatible integer-key rowid tables. |
| Offline SQLite WAL | Physical page commits and checkpoints use bounded memory on an exclusively held WAL-mode file pair. |
| Page-backed SQL and secondary indexes | Supported writes include INSERT and UPDATE conflict policies, conditional UPSERT, STRICT, AUTOINCREMENT, selected generated columns, column renames and batched drops, composite keys, partial and expression indexes, BEFORE abort guards, AFTER writes, foreign-key actions and deferred checks. FULL and INCREMENTAL auto-vacuum are supported. Queries can group and rank results of inner, left, right, full and cross joins with `ON`, `USING` or `NATURAL`, Boolean conditions and correlated subqueries. Check the [SQL and memory limits](sqlite.md#页式-sql-写入) before deployment. |
| Online access | `no_std` hosts must supply synchronized `WalIndex` access and SQLite-compatible locks. The optional `windows-wal` and `unix-wal` adapters use `std` for local files. Unix needs compatible OFD locks and a separate SQLite process. Verify actual locks and crash recovery on the deployment OS and filesystem. Network drives and custom VFSes are unsupported. |
| Turso Rust API, concurrency extensions, and cloud sync | Requires application changes and workload-specific verification. |
| Datasets larger than RAM | Stream reads from a stable image or stream ordered rows and BLOBs into a new image. Native transaction state remains memory-resident. |

A deployment review should verify storage under interrupted writes, backup and restore with the application data, large-transaction and checkpoint latency, and memory use with long-lived snapshots.

Once the release gate is met, verify `cargo publish --locked --dry-run` and run integration tests from the resulting `target/package/krylite-0.1.3` checkout to check package contents. Publish only from an authorized crates.io account. [Cargo publishing guide](https://doc.rust-lang.org/cargo/reference/publishing.html)
