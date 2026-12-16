# 测试体系 / Verification

Krylite 采用可重复的故障注入、差分校验、损坏文件输入和跨目标运行验证。测试设计参考 SQLite 对异常行为和持久化协议的验证方法。[SQLite 如何进行测试](https://sqlite.ac.cn/testing.html)

| 验证项 | 可执行用例 |
| --- | --- |
| 差分执行与文件互操作 | 标准 `sqlite3` 对照固定 SQL 和 96 轮生成事务，覆盖 1,536 次写操作、288 次查询、回滚、重放和检查点。`PRAGMA integrity_check` 校验 Krylite 导出。Krylite 读取和导入 SQLite 创建的 UTF-16 数据。基准包验证稳定版和预发布版 Turso 创建的 SQL 表经 SQLite `VACUUM INTO` 转为镜像后可导入并写入。 |
| 数据规模与边界值 | 512 到 65,536 字节页，最小与最大 rowid，多层 B-tree、溢出链、空表、超出缓冲区的记录和损坏的偏移。测试用 512 字节页缓冲随机读取 24 MiB 以上的 SQLite 数据库，并用有序流式写入创建同量级的 SQLite 文件。 |
| 单次、持续与复合 I/O 故障 | 枚举 WAL 提交、检查点和日志回收的 I/O 调用位置。分别模拟一次错误和持续错误。丢弃尚未同步的数据，检查恢复根与完整提交边界，再在恢复流程中逐点注入错误。 |
| 文件与 SQL 变异 | 枚举截断前缀，修改 SQLite 文件字节，验证缓存中的 B-tree 页仍须满足父节点键域，并通过实际查询入口执行 SQL 输入变异。 |
| 并发与发布边界 | 验证不相交写入、读写冲突和区间幻读。阻塞 WAL 同步以检查 200 个排队事务及 200 个旧快照的可见性、分组上限、异步回执和同步后发布。独立压力测试启动 200 个写线程和 200 个读线程并测量请求重叠。 |
| 快照发布与热点竞争 | 16 个读线程持续获取快照，写者发布 256 次。每个读者核对序号单调性与对应行数。另以 64 个同键事务逐轮重读、重试并重开数据库，核对最终累加值。 |
| 事务写集与恢复 | 以 `BTreeMap` 为参考模型，执行 6,144 次确定性混合操作，交替核对点读、区间计数、检查点和 WAL 重放。覆盖同帧跨表、重复键和跨越 256 项重放段的变更。 |
| SQL 执行 | 与 SQLite 对照范围更新、删除、自动分配主键和逗号形式的分页。验证借用式投影、重复列、提前终止、回调错误和范围写入冲突。 |
| 宿主文件适配器与进程中断 | 验证排他锁、检查点替换和旧格式。Linux 测试保留重复的文件描述符，验证关闭适配器后可立即重开。子进程在 WAL 部分写入、完整 WAL 同步、暂存同步、检查点发布及 WAL 清零同步后立即退出。父进程重开真实文件，核对序号、内容和再次检查点。进程退出与设备断电是不同的故障模型。 |
| SQLite 大对象流式构建 | 验证 BLOB 跨页、空 BLOB、后续字段解码、预先拒绝超限记录、读错误后禁止完成镜像，以及跨保留锁页的溢出链。独立宿主工具在进程上限下写入并逐字节复验 192 MiB BLOB。 |
| SQLite 可写文件 | 使用上游 SQLite 建库并由 `sqlite-file` 原地事务更新。验证部分二级索引更新、外键、唯一性、非空与 CHECK、JOIN、触发器、回滚和整库完整性。差分场景覆盖窗口查询、UPSERT 与 RETURNING、触发器与保存点、延迟外键和 STRICT 表迁移。用独立 SQLite CLI 核对有序结果、约束错误与重开后的持久状态。另测长读事务的 WAL 回写边界及小页缓存下的增量 BLOB 写入。 |
| 跨目标 | 裸机 Cortex-M 与 AArch64 校验默认核心。Node.js 加载 `no_std` 的 `wasm32-unknown-unknown` 模块，并运行事务、检查点恢复、SQLite 导出和流式查询。宿主 CI 启用 `sqlite-file`。 |

## GitHub Actions 验证报告

在 **Verify** 的运行摘要查看 `Benchmark.md`，或从 Artifacts 下载对应尝试编号的 **Benchmark** 归档。压缩包包含报告及同一次运行的测试日志、逐轮性能 CSV、内存限额测量和 LLVM 覆盖率 JSON。报告显示矩阵任务状态和缺失证据。测量任务成功却缺少应有记录时，汇总任务也会失败。[Verify 工作流](https://github.com/blueokanna/Krylite/actions/workflows/verify.yml)

## GitHub Pages 发布

**Publish project site** 在 `main` 的 **Verify** 成功后自动运行，也响应站点变更和手动重发。部署时读取 `main` 最近一次完整成功的验证归档，核对提交、运行尝试、任务结论与原始测量。图表和下载链接来自同一归档。失败、取消或证据不完整的运行不会替换线上数据。网站显示已发布结果对应的运行号、提交、时间与测量环境。可用 `python .github/scripts/check-site.py site` 在本地检查链接。[发布工作流](../.github/workflows/pages.yml) · [项目站](https://www.pulselink.top/Krylite/)

## SQLite 官方公开套件

GitHub Actions 的 **Upstream SQLite** 任务在 Ubuntu 上下载 SQLite 3.55.0 的完整官方源代码。脚本分别校验源代码压缩包和 `sqlite-file` 锁定依赖中 `sqlite3.c` 的 SHA3-256，确保测试使用同一上游发布版本。`make test` 执行 SQLite 自己的公开 Tcl 开发套件。随后从同一源码构建 `sqlite3` CLI，并用它运行 Krylite 的 `sql` 和 `sqlite_format` 测试。两次执行分别记录日志，验证范围为上游引擎和应用侧互操作。

Ubuntu 24.04 上的公开套件记录了 1,014,279 项检查和 0 项错误。使用同版 CLI 的 Krylite SQL 与文件格式测试另有 23 项通过。[官方套件日志](https://github.com/blueokanna/Krylite/actions/runs/49756588610/job/153280808617) · [同版 CLI 互操作日志](https://github.com/blueokanna/Krylite/actions/runs/49757602418/job/153284205857)

在满足工作流依赖的 Linux 环境中，从仓库根目录运行 `bash .github/scripts/test-upstream-sqlite.sh`。工作流归档 `upstream-sqlite-evidence`，包含上游测试日志和 Krylite 互操作输出。[SQLite 官方测试文档](https://www.sqlite.org/testing.html)

## 执行 / Execution

基准与 WASM 验证使用完整的源码检出目录。The registry archive contains the native integration tests.

```powershell
$env:KRYLITE_SQLITE3 = (Get-Command sqlite3).Source
cargo test --locked
cargo test --release --locked --all-features
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo fmt --all -- --check
cargo check --locked --target thumbv6m-none-eabi
cargo check --locked --target aarch64-unknown-none-softfloat
cargo build --release --locked --manifest-path tests/wasm/Cargo.toml --target wasm32-unknown-unknown
node tests/wasm/run.mjs
cargo test --release --locked --manifest-path benchmarks/Cargo.toml --features turso
cargo test --release --locked --manifest-path benchmarks/Cargo.toml --features turso-preview
cargo clippy --release --locked --manifest-path benchmarks/Cargo.toml --all-features --all-targets -- -D warnings
node benchmarks/verify.mjs
node benchmarks/verify.mjs docs/results/v0.1.1 --with-visibility
node benchmarks/verify.mjs docs/results/v0.1.1-preview --comparisons-only
```

On POSIX shells, use `export KRYLITE_SQLITE3="$(command -v sqlite3)"`. Set `KRYLITE_TEST_TMP` to place integration-test images on a specific filesystem. With `KRYLITE_SQLITE3` unset, the SQLite CLI comparison fixtures are skipped. Local format and fault tests still run.

## SQLite 测试方法的覆盖范围

| SQLite 方法 | Krylite 0.1.2 的验证范围 |
| --- | --- |
| I/O 错误、崩溃与复合故障 | 内存故障矩阵枚举提交、检查点、恢复的 I/O 调用位置。真实文件的子进程测试覆盖五个中断边界。真实设备和文件系统的断电行为需要单独验证。 |
| SQL 与数据库文件模糊测试 | 确定性生成 SQL、SQLite 差分、截断和字节变异语料可本地重放。长期覆盖引导模糊测试和完整 SQLLogicTest 仍待执行。 |
| 内存不足和资源泄漏 | SQLite 堆上限子进程验证实际分配失败、事务原子性及后续写入。另测页、记录、WAL 与重放边界及宿主文件锁释放。逐分配点 OOM 注入与全局自动泄漏检测属于独立验证范围。 |
| 回归、跨平台与覆盖率 | 测试覆盖 SQL、并发、恢复及历史格式文件。CI 配置在 Linux、Windows 和 macOS 运行原生检查，并单独验证 MSRV、裸机及 WASM。TH3、MC/DC 和突变测试仍待执行。 |

CI 使用与 Rust nightly 配套的 LLVM 工具，汇总启用全部宿主功能的库单元与集成测试，并在 `Benchmark.md` 列出行、区域和分支的分子与分母。

历史 Windows x86-64 试验启用标准 SQLite CLI，使用 Rust nightly 2026-11-08 的 `-C instrument-coverage -Z coverage-options=condition` 和 LLVM 23.1.5 汇总原生集成测试。统计范围为库源码，覆盖 **92.54% 的行（3,496/3,778）**、**76.90% 的已插桩分支（749/974）** 和 **85.73% 的代码区域（4,067/4,744）**。LLVM 未报告 MC/DC 条件计数。结果代表该构建和测试语料的覆盖范围。

[SQLite 测试方法](https://sqlite.ac.cn/testing.html) · [CI 配置](../.github/workflows/verify.yml)
