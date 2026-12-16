# Changelog

## 0.1.1 (unreleased)

- Import compatible SQLite rowid tables into a new native table with an atomic commit.
- Validate large point read sets by traversing shared snapshot trees together.
- Narrow the validation interval when a range visitor stops early, while keeping the observed gaps protected against phantoms.
- Add deterministic SQLite differential workloads, real-file subprocess crash tests, and versioned benchmark results.

## 0.1.0 (development baseline)

- Adopt the Krylite name and the `krylite` Cargo package. The native format remains at version 1. Existing WAL and checkpoint files can be opened using their original storage directories.
- Provide in-memory tables with optimistic serializable transactions, immutable snapshots, and bounded group commit on pointer-atomic targets.
- Support native SQL over integer primary-key tables and stream borrowed query results. Read committed SQLite rowid tables and generate standard SQLite files from sorted inputs.
- Ship under Apache-2.0 with a minimum supported Rust version of 1.89.
