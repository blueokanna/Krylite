# 测试体系 / Verification

Krylite 采用可重复的故障注入、差分校验、损坏文件输入和跨目标运行验证。测试设计参考 SQLite 对异常行为和持久化协议的验证方法。[SQLite 如何进行测试](https://sqlite.ac.cn/testing.html)

| 验证项 | 可执行用例 |
| --- | --- |
| 差分执行与文件互操作 | 标准 `sqlite3` 执行 SQL 对照，运行 `PRAGMA integrity_check` 校验 Krylite 导出，并更新导出文件。Krylite 读取 SQLite 创建的 UTF-16 数据库。 |
| 数据规模与边界值 | 512 到 65,536 字节页，最小与最大 rowid，多层 B-tree、溢出链、空表、超出缓冲区的记录和损坏的偏移。测试用 512 字节页缓冲随机读取 24 MiB 以上的 SQLite 数据库，并用有序流式写入创建同量级的 SQLite 文件。 |
| 单次、持续与复合 I/O 故障 | 枚举 WAL 提交、检查点和日志回收的 I/O 调用位置。分别模拟一次错误和持续错误。丢弃尚未同步的数据，检查恢复根与完整提交边界，再在恢复流程中逐点注入错误。 |
| 文件与 SQL 变异 | 枚举截断前缀，修改 SQLite 文件字节，组合 SQL 输入变异并通过实际查询入口执行。 |
| 并发与发布边界 | 验证不相交写入、读写冲突和区间幻读。阻塞 WAL 同步以检查 200 个排队事务及 200 个旧快照的可见性、分组上限、异步回执和同步后发布。独立压力测试启动 200 个写线程和 200 个读线程并测量请求重叠。 |
| 快照发布与热点竞争 | 16 个读线程持续获取快照，写者发布 256 次。每个读者核对序号单调性与对应行数。另以 64 个同键事务逐轮重读、重试并重开数据库，核对最终累加值。 |
| 事务写集与恢复 | 以 `BTreeMap` 为参考模型，执行 6,144 次确定性混合操作，交替核对点读、区间计数、检查点和 WAL 重放。覆盖同帧跨表、重复键和跨越 256 项重放段的变更。 |
| SQL 执行 | 与 SQLite 对照范围更新、删除、自动分配主键和逗号形式的分页。验证借用式投影、重复列、提前终止、回调错误和范围写入冲突。 |
| 宿主文件适配器 | 分别验证 WAL 与检查点存储的排他锁。连续替换两次检查点后重开，核对根和行数，验证空检查点被拒绝。 |
| 跨目标 | 裸机 Cortex-M 与 AArch64 编译检查。Node.js 加载 `wasm32-unknown-unknown` 产物并运行事务、检查点恢复、SQLite 导出和流式查询。 |

## 执行 / Execution

基准与 WASM 验证使用完整的源码检出目录。The registry archive contains the native integration tests.

```powershell
$env:KRYLITE_SQLITE3 = (Get-Command sqlite3).Source
cargo test --locked
cargo test --release --locked
cargo clippy --all-targets --locked -- -D warnings
cargo fmt --all -- --check
cargo check --locked --target thumbv6m-none-eabi
cargo check --locked --target aarch64-unknown-none-softfloat
cargo build --release --locked --manifest-path tests/wasm/Cargo.toml --target wasm32-unknown-unknown
node tests/wasm/run.mjs
cargo test --release --locked --manifest-path benchmarks/Cargo.toml --all-features
cargo clippy --release --locked --manifest-path benchmarks/Cargo.toml --all-features --all-targets -- -D warnings
node benchmarks/verify.mjs
```

On POSIX shells, use `export KRYLITE_SQLITE3="$(command -v sqlite3)"`. Set `KRYLITE_TEST_TMP` to place integration-test images on a specific filesystem. With `KRYLITE_SQLITE3` unset, the SQLite CLI comparison fixtures are skipped. Local format and fault tests still run.

当前验证不包含 TH3、完整 SQLLogicTest、覆盖引导的持续模糊测试、分支或 MC/DC 覆盖率测量、全局分配器故障枚举，以及真实硬件断电。调用方提供的页和记录缓冲预算有独立校验，运行原生事务和 SQL 时仍需要为 `alloc` 提供足够堆空间。

The current suite covers the behaviors listed above. TH3, full SQLLogicTest, continuous coverage-guided fuzzing, measured branch or MC/DC coverage, global allocator fault injection, and physical power-loss tests have yet to be run.
