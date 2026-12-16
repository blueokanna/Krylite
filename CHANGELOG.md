# Changelog

## 0.1.3 (unreleased, publication held)

- Remove the SQLite-backed `sqlite-file` runtime and its `FileDatabase` API. Krylite's dependency-free Rust core provides native transactions and SQLite image import, reading, and generation. SQLite and Turso serve as independent references for file interoperability and benchmarks.
- Read the latest committed state from a consistent offline SQLite main file and WAL pair, with caller-provided scratch and frame-index space.
- Write SQLite-compatible WAL page transactions and checkpoint the committed prefix into an exclusively held database with one page of scratch space. Verify the output against stock SQLite and test interruption at checkpoint write boundaries.
- Stream same-length replacements into existing rowid BLOBs through SQLite WAL. Validate bounded-memory updates and reject incompatible schema features before modifying the log.
- Seed the integration fixture with Krylite's image writer and verify client rows with its image reader. A standalone SQLite CLI and the language samples exercise file interoperability.
- Add `SqliteWriteBatch` for parameterized rowid inserts, updates, deletes, B-tree splits, overflow and freelist reuse, binary indexes, UNIQUE, NOT NULL, literal defaults, simple CHECK constraints and immediate foreign keys to integer primary keys. Skip unrelated overflow pages on eligible point updates and stage only changed pages for BLOB patches.
- Read and edit `WITHOUT ROWID` tables, maintain selected expression and partial indexes, and support composite foreign keys, cascades, deferred checks and selected AFTER triggers with `UPDATE OF` and `WHEN` conditions. Add transactional `execute_ddl` including table renames, FULL compaction and bounded `incremental_vacuum`.
- Support STRICT storage classes, AUTOINCREMENT sequences, DEFAULT VALUES and selected VIRTUAL and STORED generated columns. Generated arithmetic can reference several columns. Rename and drop columns with dependency checks and physical record migration.
- Support INSERT and UPDATE with OR ABORT, OR IGNORE and OR REPLACE. Recheck unique keys after cascading deletions. Stage native primary-key changes atomically and evaluate ordered conditional UPSERT clauses against the original and excluded rows.
- Execute BEFORE abort guards and multi-step AFTER writes on the same or other tables. Re-read pending rows after nested actions and share sequence state within each statement.
- Seek complete composite keys and foreign-key parents in index trees. Resume batched column drops, ordinary updates and deletes by primary key even after tree rebalancing.
- Defer unpacking dense rowid and index branches until structural edits, splice local records into packed leaves and favor dense pages for ordered inserts. Reject overlapping cells and freeblocks.
- Group, aggregate and rank single-table and joined rows on native data and SQLite images. Support DISTINCT arguments, GROUP BY, HAVING, numeric window-frame offsets and all four EXCLUDE forms.
- Support right and full outer joins, `USING` and `NATURAL`, including merged columns in projections, filters and aggregates. Extend ON and WHERE with parenthesized `AND` and `OR` and parameterized `IN` lists. Retain streaming primary-key probes for eligible inner and left joins.
- Skip rewriting partial indexes on ordinary columns when an update preserves membership, key and row locator.
- Reuse table leaf pages across rowid scan records. Resume validated cell traversal after overflow reads evict a leaf.
- Accept both SQLite CLI spellings of quoted BLOBs in aggregate comparisons and serialize trigger BLOB results explicitly. Include the CLI version in coverage evidence.
- Add `checkpoint_sqlite_wal_indexed`, `no_std` shared WAL operations over a host-supplied `WalIndex`, and optional `windows-wal` and `unix-wal` file adapters for pinned snapshots, single-writer commits and exclusive maintenance.
- Add deterministic crash simulation, process interruption and recovery checks, weekly cross-process stress tests and [seven general workloads plus a point update comparison](docs/benchmarks.md). Explicitly release Unix file-description locks on guard drop and launch the SQLite executable directly on Windows CI.
- Hold publication pending further SQL, recovery and concurrent-write verification.

## 0.1.2

- Add the optional `sqlite-file` backend for in-place SQLite transactions, secondary indexes, constraints, JOINs, and disk-backed tables. The connection enables WAL and FULL synchronous commits, exposes incremental BLOB I/O, and reports checkpoint progress.
- Reclaim retired snapshot slots when their reader guards are released. A spare publication slot lets the writer advance while one retired slot is briefly held. Weak snapshot handles let caches reference a version without retaining its rows.
- Stream full checkpoint chunks directly from large values while preserving native WAL and checkpoint format 1.
- Validate the host file backend against stock SQLite files. Compare steady-state throughput, tail latency, and subprocess recovery against direct SQLite and Turso under the same process memory and WAL settings.

## 0.1.1

- Stream BLOBs directly into SQLite image pages under `no_std + alloc`, and batch writes to contiguous overflow pages.
- Add process-limited validation for SQLite image generation and checkpoint-specific latency metrics for external benchmarks.
- Import one or more compatible SQLite rowid tables in one native transaction with a shared WAL budget.
- Reuse verified SQLite page key order across cache hits and skip record and overflow-page reads for rowid-only SQL queries.
- Validate large point read sets by traversing shared snapshot trees together.
- Narrow the validation interval when a range visitor stops early, while keeping the observed gaps protected against phantoms.
- Add deterministic SQLite differential workloads, real-file subprocess crash tests, and versioned benchmark results.

## 0.1.0 (development baseline)

- Adopt the Krylite name and the `krylite` Cargo package. The native format remains at version 1. Existing WAL and checkpoint files can be opened using their original storage directories.
- Provide in-memory tables with optimistic serializable transactions, immutable snapshots, and bounded group commit on pointer-atomic targets.
- Support native SQL over integer primary-key tables and stream borrowed query results. Read committed SQLite rowid tables and generate standard SQLite files from sorted inputs.
- Ship under Apache-2.0 with a minimum supported Rust version of 1.89.
