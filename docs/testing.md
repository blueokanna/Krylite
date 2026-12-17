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
| SQL 执行 | 与 SQLite 对照范围更新、删除、自动分配主键和分页。验证借用式投影、重复列、提前终止、回调错误和范围写入冲突。[原生事务](../tests/sql.rs) 验证改键冲突的语句原子性和并发读依赖。[聚合与窗口](../tests/sql_aggregate.rs) 用 29 条查询交叉验证原生表、rowid 和 `WITHOUT ROWID` 镜像。另用 42 条查询对照窗口偏移和四种 `EXCLUDE`，覆盖动态绑定、多个分区、NULL 排序、不同亲和性和大整数边界。 |
| 宿主文件适配器与进程中断 | 验证排他锁、检查点替换和旧格式。Linux 测试保留重复的文件描述符，验证关闭适配器后可立即重开。子进程在 WAL 部分写入、完整 WAL 同步、暂存同步、检查点发布及 WAL 清零同步后立即退出。父进程重开真实文件，核对序号、内容和再次检查点。进程退出与设备断电是不同的故障模型。 |
| SQLite 大对象流式构建 | 验证 BLOB 跨页、空 BLOB、后续字段解码、预先拒绝超限记录、读错误后禁止完成镜像，以及跨保留锁页的溢出链。独立宿主工具在进程上限下写入并逐字节复验 192 MiB BLOB。 |
| SQLite WAL 快照与写入 | 验证两种校验和字节序、提交前后的可见性、尾部修复和持久化顺序。独立 SQLite CLI 重开 Krylite 写入的 WAL，核对 SQL 结果、整库完整性并继续提交。 |
| SQLite 页式 SQL 与连接 | [页事务](../tests/sqlite_page_write.rs) 对照 432 次混合增删改，每轮核对索引查询和完整性。另用 197 行复合主键表和 768 字节记录缓冲验证跨批次更新、删除、树收缩和改键。[JOIN 差分](../tests/joins.rs) 用 59 条查询核对多级外连接、USING 与 NATURAL、合并列聚合、复合 ON、括号、IN 列表和相关子查询，覆盖 ON 拒绝与 WHERE 过滤的区别。[部分索引更新](../tests/sqlite_page_write.rs) 检查成员资格和键均保持不变时跳过索引页写入。 |
| SQLite 目录与约束 | [页事务](../tests/sqlite_page_write.rs) 覆盖 STRICT、AUTOINCREMENT、生成列、条件 UPSERT、部分表达式索引、复合外键、延迟检查与失败回滚。生成列差分覆盖多列算术、NULL、数值溢出、列改名及循环依赖拒绝。[列变更](../tests/sqlite_alter.rs) 在 143 行含溢出记录的复合主键表上验证分批删列。[触发器](../tests/sqlite_triggers.rs) 对比同表和跨表写入、逐行级联、BEFORE 拒绝、嵌套更新冲突策略及 REPLACE 隐式删除后重新查找冲突。改名对照显式关闭 `legacy_alter_table`。[自动清理](../tests/sqlite_vacuum.rs) 核对根页搬移、溢出链、部分和全部回收。 |
| SQLite 索引查找与页占用 | [镜像读取](../tests/sqlite_format.rs) 用 4,096 行复合主键检查内部页和叶页查找、缺失键、读次数和生成列投影。[页事务](../tests/sqlite_page_write.rs) 用 1 KiB 记录缓冲验证调序复合外键与忽略重复键，跳过无关的 100,000 字节 BLOB。[B-tree 专项](../tests/sqlite_btree.rs) 在 512 字节页上按正序和倒序各插入 1,024 个 32 字符主键，两次均为 89 页、89 帧。另测有符号 rowid 极值、负数分隔键、无效子页、重叠空闲块和 SQLite 重开完整性。 |
| 原生语言桥 | [C/C++ ABI 回归](../bridge/tests/native.c)、[Go 客户端](../bridge/go/krylite_test.go)、[Python 客户端](../bridge/python/test_krylite.py) 和 [Swift 模块](../bridge/tests/native.swift) 验证类型化参数及结果读取。C/C++、Go 和 Python 还覆盖事务、独占打开或文件重开。独立工作流配置了 Windows、Linux 和 macOS 客户端测试。 |
| SQLite 进程协调 | [Windows](../tests/sqlite_windows.rs) 和 [Unix](../tests/sqlite_unix.rs) 使用独立 CLI 检验双向提交、写者互斥、旧快照、跨 32 KiB 共享索引分区、未发布尾帧和恢复。[并发压力测试](../tests/sqlite_stress.rs) 默认让 SQLite 与 Krylite 各提交 512 次。每周 CI 为 Windows、Linux 和 macOS 设置 `KRYLITE_STRESS_ROUNDS=8192`，交替固定快照和重置 WAL。交叉编译无法验证内核锁语义，应检查对应系统的 CI 结果。 |
| SQLite 进程中断 | [真实文件恢复](../tests/sqlite_power_loss.rs) 在 WAL 写入、提交标记、同步、检查点和截断的 21 个位置或阶段中断写进程，其中主动退出 11 次，父进程终止 10 次。独立 SQLite 与 Krylite 分别重开，核对可见版本与数据。操作系统缓存仍然存在，提交标记写完但未同步时也可能可见。 |
| SQLite 模拟断电 | [故障注入](../tests/sqlite_power_loss.rs) 在写入、同步、截断和检查点重试时模拟丢失、部分持久化与重排序。两组矩阵有 2,657 个故障场景，另有 2 个大库提交标记部分写入的场景。Windows 本地使用 SQLite 3.53.4 检查 801 组不同故障镜像的行值和完整性。模型假定文件长度变更具有原子性，实际设备还需独立断电验证。 |
| SQLite WAL 离线检查点 | 独立 SQLite CLI 在 512、4,096 和 65,536 字节页上生成增长与截断用例，逐字节核对主文件。对回写、同步和 WAL 清理逐点注入失败，在保留可见写入和只保留持久写入两种情况下均验证重试。 |
| SQLite 现有 BLOB 流式更新 | 用独立 SQLite 按字节核对覆盖结果、相邻记录和数据库完整性。Windows 工作流将 192 MiB 更新放在 64 MiB 私有提交内存上限下执行，独立 SQLite 在限额之外生成和校验测试数据。 |
| 旧文件后端归档 | 0.1.2 的可写文件差分、SQLite 堆限额和原地更新测试保留在对应 [CI 归档](https://github.com/blueokanna/Krylite/actions/runs/49774584654)。0.1.3 开发版原生测试验证镜像互操作与独立 SQLite CLI 差分。 |
| 跨目标 | 裸机 Cortex-M 与 AArch64 校验默认核心。Node.js 运行 `wasm32-unknown-unknown` 测试模块，覆盖事务、检查点恢复、SQLite 导出和流式查询。全目标 Cargo 依赖图检查覆盖运行、构建和测试依赖。 |

## Windows 在线 WAL 压测

在 Windows x86-64、SQLite CLI 3.53.4 上，包含叶页复用的 0.1.3 发行构建运行了 8,192 轮，用时 170.44 秒。Krylite 和 SQLite 各提交 8,192 次。期间 Krylite 遇到 8,133 次写锁忙重试，SQLite 完成 511 次中途 WAL 截断重置。两个旧快照在每轮提交后保持原值，新快照和重开后的两个计数器最终均为 81,928,192，`PRAGMA integrity_check` 返回 `ok`。本轮同时运行了其他回归检查，耗时与重试次数受主机负载及调度影响。该结果覆盖有限轮次，不能推断多日稳定性或其他系统的锁行为。

```powershell
$env:KRYLITE_SQLITE3 = (Get-Command sqlite3).Source
$env:KRYLITE_STRESS_ROUNDS = '8192'
cargo test --release --locked --features windows-wal --test sqlite_stress -- --ignored --test-threads=1 --nocapture
```

多日测试可设置 `KRYLITE_STRESS_SECONDS=172800` 并移除 `KRYLITE_STRESS_ROUNDS`，以同一数据库连续运行至少两天。测试每 15 分钟报告已提交轮数、忙锁重试和 WAL 重置次数，在目标时长达到后的事务边界停止，最后由 SQLite 重开并检查完整性。Linux 和 macOS 使用 `--features unix-wal`。测试输出中的最终计数和实际时长是判断完成的依据。

## GitHub Actions 验证报告

在 **Verify** 的运行摘要查看 `Benchmark.md`，或从 Artifacts 下载对应尝试编号的 **Benchmark** 归档。压缩包包含报告及同一次运行的测试日志、逐轮性能 CSV、内存限额测量和 LLVM 覆盖率 JSON。报告显示矩阵任务状态和缺失证据。测量任务成功却缺少应有记录时，汇总任务也会失败。[Verify 工作流](https://github.com/blueokanna/Krylite/actions/workflows/verify.yml)

## GitHub Pages 发布

**Publish project site** 在 `main` 的 **Verify** 成功后自动运行，也响应站点变更和手动重发。部署时读取 `main` 最近一次完整成功的验证归档，核对提交、运行尝试、任务结论与原始测量。图表和下载链接来自同一归档。失败、取消或证据不完整的运行不会替换线上数据。网站显示已发布结果对应的运行号、提交、时间与测量环境。可用 `python .github/scripts/check-site.py site` 在本地检查链接。[发布工作流](../.github/workflows/pages.yml) · [项目站](https://www.pulselink.top/Krylite/)

## SQLite 官方公开套件

GitHub Actions 的 **Upstream SQLite** 任务在 Ubuntu 上下载 SQLite 3.55.0 的完整官方源代码。脚本校验官方源代码归档的 SHA3-256，并确认编译出的 CLI 对应该源码的发布版本和提交。`make test` 执行 SQLite 自己的公开 Tcl 开发套件。随后从同一源码构建 `sqlite3` CLI，运行 Krylite 的 SQL、JOIN、文件格式、页式写入和 WAL 互操作测试。两次执行分别记录日志，验证范围为上游引擎和应用侧互操作。

Ubuntu 24.04 上的公开套件记录了 1,014,279 项检查和 0 项错误。0.1.2 使用同版 CLI 的 Krylite SQL 与文件格式测试另有 24 项通过。[官方套件日志](https://github.com/blueokanna/Krylite/actions/runs/49756588610/job/153280808617) · [同版 CLI 互操作日志](https://github.com/blueokanna/Krylite/actions/runs/49773907068/job/153339386734)

在满足工作流依赖的 Linux 环境中，从仓库根目录运行 `bash .github/scripts/test-upstream-sqlite.sh`。工作流归档 `upstream-sqlite-evidence`，包含上游测试日志和 Krylite 互操作输出。[SQLite 官方测试文档](https://www.sqlite.org/testing.html)

## 执行 / Execution

基准与 WASM 验证使用完整的源码检出目录。The registry archive contains the native integration tests.

```powershell
$env:KRYLITE_SQLITE3 = (Get-Command sqlite3).Source
cargo test --locked
cargo test --release --locked
# Windows
cargo test --locked --features windows-wal --test sqlite_windows --test sqlite_stress -- --include-ignored --test-threads=1
# Linux and macOS
cargo test --locked --features unix-wal --test sqlite_unix --test sqlite_stress -- --include-ignored --test-threads=1
cargo clippy --all-targets --locked -- -D warnings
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

| SQLite 方法 | Krylite 0.1.3 开发版的验证范围 |
| --- | --- |
| I/O 错误、崩溃与复合故障 | 内存故障矩阵枚举提交、检查点、恢复的 I/O 调用位置。真实文件的子进程测试覆盖五个中断边界。真实设备和文件系统的断电行为需要单独验证。 |
| SQL 与数据库文件模糊测试 | 确定性生成 SQL、SQLite 差分、截断和字节变异语料可本地重放。长期覆盖引导模糊测试和完整 SQLLogicTest 仍待执行。 |
| 内存不足和资源泄漏 | 测试页、记录、WAL 与重放边界及宿主文件锁释放。逐分配点 OOM 注入与全局自动泄漏检测属于独立验证范围。 |
| 回归、跨平台与覆盖率 | 测试覆盖 SQL、并发、恢复及历史格式文件。CI 配置在 Linux、Windows 和 macOS 运行原生检查，并单独验证 MSRV、裸机及 WASM。TH3、MC/DC 和突变测试仍待执行。 |

CI 使用与 Rust nightly 配套的 LLVM 工具，汇总原生库单元与集成测试，并在 `Benchmark.md` 列出行、区域和分支的分子与分母。Coverage 归档记录 SQLite CLI 版本和失败回溯。聚合差分接受 `-quote` 的 `X'…'` 与 `x'…'` 两种 BLOB 拼写，触发器差分用 `quote(data)` 核对二进制值和 NULL。窗口夹具通过标准输入传送 SQL，并在查询前验证 SQLite 参数的值和类型。FULL JOIN 的混合亲和性用显式转换构造跨版本对照。接近 `2^53` 的 RANGE 帧另以精确边界计算断言，滑动求和回归核对整数精度和浮点溢出后的恢复。

Windows x86-64 使用 SQLite CLI 3.46.1 和 CI 同一 Rust nightly 2026-11-08。`--all-features --tests` 通过 190 项，2 项保留为 ignored。库源码行覆盖 **94.74%（14,651/15,464）**，区域覆盖 **87.11%（17,556/20,154）**，分支覆盖 **82.99%（3,829/4,614）**。本次统计覆盖核心和可选文件适配器。独立语言桥使用客户端回归验证。

```powershell
$env:KRYLITE_SQLITE3 = (Get-Command sqlite3).Source
python -u benchmarks\coverage.py nightly-2026-11-08 evidence
```

历史 Windows x86-64 试验使用 `-C instrument-coverage -Z coverage-options=condition` 和 LLVM 23.1.5，库源码行覆盖 92.54%（3,496/3,778），已插桩分支覆盖 76.90%（749/974），代码区域覆盖 85.73%（4,067/4,744）。该历史构建的源码范围和插桩配置不同。

[SQLite 测试方法](https://sqlite.ac.cn/testing.html) · [CI 配置](../.github/workflows/verify.yml)
