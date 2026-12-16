# Crates.io release

The release candidate is `krylite` 0.1.1 under Apache-2.0. Cargo packages the library, persistent example, native integration tests, binary compatibility fixtures, and documentation. The benchmark and WASM test harness are standalone source-checkout packages at version 0.1.1. The native WAL and checkpoint format remains version 1.

```sh
cargo +1.89.0 test --locked
cargo test --release --locked
cargo clippy --all-targets --locked -- -D warnings
cargo package --locked --list
cargo publish --locked --dry-run
```

Cargo writes `target/package/krylite-0.1.1.crate` and verifies that the extracted library compiles. Run the integration tests from the extracted package as well to check that examples, documentation, and fixtures were included. Use `KRYLITE_SQLITE3` to enable the stock SQLite comparisons.

## Deployment scope

Krylite can take over local integer-primary-key tables whose native rows and indexes fit in memory. For a compatible source, export a stable SQLite image, import the required tables, and compare the source and destination counts and values before changing application traffic. The application uses the Krylite API with a storage adapter that meets the durability contract. [SQLite interchange](sqlite.md) · [Storage contract](storage.md)

| Application dependency | Krylite 0.1.1 migration scope |
| --- | --- |
| Primary-key reads, range scans, local writes | Native transactions and snapshots. Validate the application's statements against the supported SQL subset. |
| Existing SQLite or Turso database files | Import supported rowid tables from a stable SQLite image. Native writes use the Krylite format. |
| Turso API, full SQLite SQL/constraints, indexes, cloud sync | Requires an application-level migration. These interfaces and features are outside the 0.1.1 compatibility scope. |
| Dataset larger than RAM | SQLite image reads can stream with bounded caller buffers. The native writable dataset fits in host memory. |

A deployment review should verify the actual filesystem or flash under interrupted writes, backup and restore with the application data, the latency of large transactions and checkpoints, and workload memory use with long-lived snapshots. The verification guide lists current test coverage and remaining gaps. [Verification](testing.md)

For the actual release, recheck the crate name against the registry, use an authorized crates.io account, and run `cargo publish --locked`. Published versions are immutable and a successful dry run does not reserve the package name. [Cargo publishing guide](https://doc.rust-lang.org/cargo/reference/publishing.html)
