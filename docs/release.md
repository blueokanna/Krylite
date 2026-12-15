# Crates.io release

The first release is `krylite` 0.1.0 under Apache-2.0. Cargo packages the library, persistent example, native integration tests, binary compatibility fixtures, and documentation. The root crate depends on `blake3` and, on pointer-atomic targets, `spin`. The benchmark and WASM test harness are standalone source-checkout packages.

The package points to docs.rs for API documentation, and crates.io displays the root `README.md` on the package page. Set `repository` to the public source URL when it is available.

```sh
cargo +1.89.0 test --locked
cargo test --release --locked
cargo clippy --all-targets --locked -- -D warnings
cargo package --locked --list
cargo publish --locked --dry-run
```

Cargo writes `target/package/krylite-0.1.0.crate` and verifies that the extracted library compiles. Run the integration tests from the extracted package as well to check that examples, documentation, and fixtures were included. Use `KRYLITE_SQLITE3` to enable the stock SQLite comparisons.

For the actual release, recheck the crate name against the registry, use an authorized crates.io account, and run `cargo publish --locked`. Published versions are immutable and a successful dry run does not reserve the package name. [Cargo publishing guide](https://doc.rust-lang.org/cargo/reference/publishing.html)
