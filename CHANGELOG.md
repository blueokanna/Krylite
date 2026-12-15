# Changelog

## 0.1.0 (unreleased)

- Adopt the Krylite name and the `krylite` Cargo package. The native format remains at version 1. Existing WAL and checkpoint files can be opened using their original storage directories.
- Provide in-memory tables with optimistic serializable transactions, immutable snapshots, and bounded group commit on pointer-atomic targets.
- Support native SQL over integer primary-key tables and stream borrowed query results. Read committed SQLite rowid tables and generate standard SQLite files from sorted inputs.
- Ship under Apache-2.0 with a minimum supported Rust version of 1.89.
