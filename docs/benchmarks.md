# Krylite、SQLite 与 Turso 基准报告

[CI Benchmark.md](https://github.com/blueokanna/Krylite/actions/workflows/verify.yml) · [0.1.2 文件后端稳态对照](#012-文件后端稳态对照) · [并发可见性](concurrency.md) · [历史 CSV](results/)

每次 **Verify** 运行生成独立的 `Benchmark.md` 和原始证据压缩包。下文保留指定环境下的历史测量。当前构建的数据以对应提交的运行摘要和 **Benchmark** artifact 为准。

## SQLite 表叶页复用专项

在 Windows release 构建中，把原版 SQLite 生成的 16,384 行主表及 112 行关联表载入内存，使用 4 KiB 页、8 MiB 页缓冲和 4 KiB 记录缓冲。每批执行 256 次连续 64 行范围查询，计入绑定、执行和结果收集。每个样本运行 30 批，预热后取 11 个样本的每批中位数，结束时核对结果校验和。

| 同一夹具上的轮换顺序 | 优化前（毫秒） | 优化后（毫秒） |
| --- | ---: | ---: |
| 前 → 后 | 2.683 | 1.808 |
| 后 → 前 | 2.311 | 1.965 |
| 前 → 后 | 2.054 | 1.812 |

三组中位数的中位值从 2.311 毫秒降至 1.812 毫秒，降低约 22%。每次进程试验的范围查询负载累计均为 55 次 `ReadAt::read_exact_at`，计数包含头部与目录读取。叶页复用减少同页解析和缓存查询开销。点查耗时在两边交错，未得到稳定的点查改善。该专项描述热缓存内存扫描，逐样本计时未保存。

## 滑动窗口专项

Windows x86-64、Rust 1.89、release 构建。用原生动态库在内存库上分别运行修复前后的预编译 `SUM` 窗口。数据为 32,768 行、32 个分区，求和列是带 256 字节前导空格及尾缀的数值文本。预热后交替运行九轮，计入查询执行及结果物化，并在计时外逐行核对结果。

| 窗口帧 | 修复前中位数（ms） | 修复后中位数（ms） |
| --- | ---: | ---: |
| `ROWS BETWEEN 1023 FOLLOWING AND 1023 FOLLOWING` | 50.527 | 26.395 |
| `ROWS 7 PRECEDING` | 50.201 | 50.100 |

稀疏帧直接跳过从未进入结果帧的记录。普通滑动帧仍随成员进入和离开更新累加器，这组测量的中位数接近。

## 0.1.3 开发版的七类通用负载

Windows x86-64、Rust 1.100.1、release 构建。每轮为每个引擎复制同一份已完成检查点的种子库，含 16,384 条主表记录、112 条关联记录和一个二级索引，页大小 4 KiB。每组预热一轮，再轮换引擎顺序测量九轮。下表给出单客户端每批耗时中位数，单位为毫秒，数值越小越快。[全部 189 个样本](results/page-general-windows.csv) · [负载与校验源码](../benchmarks/src/page_general.rs)

| 每批操作 | Krylite 0.1.3 开发版 | SQLite 3.55.0 | Turso 0.9.0-pre.10 |
| --- | ---: | ---: | ---: |
| 4,096 次主键命中 | 3.7623 | 2.4846 | 5.9847 |
| 256 次连续 64 行范围查询 | 2.6117 | 1.7365 | 5.8324 |
| 256 次 INNER JOIN，共 14,336 行 | 6.2665 | 1.9924 | 6.2986 |
| 256 次 LEFT JOIN，共 16,384 行 | 5.7542 | 2.6092 | 7.6722 |
| 256 次带索引插入 | 5.1908 | 3.0468 | 3.9094 |
| 256 次更新索引列和普通列 | 8.1040 | 4.0877 | 5.9216 |
| 256 次带索引删除 | 6.4417 | 3.7679 | 4.3243 |

SQLite 在七项中的中位耗时均最低。Krylite 的四项查询中位数低于此次 Turso 预览版，其中 INNER JOIN 相差 0.0321 毫秒。三项索引写入高于两者。

与上一批通用负载相比，Krylite 范围查询从 2.7106 降至 2.6117 毫秒，降低 3.65%。LEFT JOIN、索引更新和删除也下降，点查、INNER JOIN 和索引插入上升。两批分开运行，SQLite 和 Turso 的测量值也有波动。这组数据保留各批实测，单项改动的影响参见上方范围扫描专项。 [叶页优化前的 189 个样本](results/page-general-before-leaf-reuse-windows.csv) · [合并列映射优化前的样本](results/page-general-before-join-allocation-windows.csv) · [紧凑 rowid 页优化前的样本](results/page-general-before-rowid-windows.csv)

部分索引的独立回归用两次 UPDATE 检查索引资格、键和行定位字段均稳定的情况。完整页读取从 4 次降至 3 次，发布的 WAL 从 2 帧减至 1 帧。[回归用例](../tests/sqlite_page_write.rs)

七类通用负载的 WAL 长度和上一批一致。插入时 Krylite 的 WAL 为 218,392 字节，SQLite 和 Turso 均为 185,432 字节。更新时分别为 395,552 和 383,192 字节。删除时三者均为 383,192 字节。四项查询的 WAL 长度均为 0。这些数字衡量关闭前的 WAL 文件长度。

读批次在同一快照内计入绑定、执行和有序结果消费。写批次计入开始事务至同步提交，`commit_ns` 已含在 `elapsed_ns` 内。打开、预编译、关闭、检查点和结果核对均在计时之外。核对读取顺序与每次查询的边界，写后用独立 SQLite 重开验证行、索引和完整性。Krylite 读取使用 8 MiB 调用方缓冲，写入使用 Windows 排他保护和 2,048 个脏页的上限。SQLite 和 Turso 配置 8 MiB 页缓存、`synchronous=FULL`，关闭自动检查点。各引擎的缓存策略、锁、执行计划和驱动开销存在差异。结果不覆盖并发、冷缓存或真实断电。

在空闲的 Windows 本地磁盘复现，完整运行应输出一行表头和 189 行数据。

```powershell
cargo run --release --locked --manifest-path benchmarks\Cargo.toml --features page-wal -- page-general
```

## 0.1.3 开发版的局部字段更新

场景是给带附件的一行数据更新计数器。每笔事务执行 128 次预编译的 `UPDATE items SET tick=? WHERE id=1`，将 10,000 依次改为 10,001 到 10,128。整数与记录头都位于叶页，序列类型保持不变，更新列没有索引或 CHECK。Krylite 只读取记录头和目标所在页，同批更新复用脏页，提交时只追加一帧。另有计数测试确认在 512 字节页和 1 MiB BLOB 上，连续更新的主库整页读取只有一个 schema 页和一个叶页。

Windows x86-64 本机运行，Rust 1.100.1，release 构建。每种大小每个引擎预热一次，之后九轮轮换顺序。每轮从同一个 SQLite 种子文件复制新库，4 KiB 页、空 WAL、单连接、无检查点竞争。SQLite 和 Turso 使用 `synchronous=FULL`，关闭自动检查点。Krylite 在写提交标记前后各同步一次 WAL。每轮结束后由独立的 SQLite 接口重开，核对最终整数、整个 BLOB 及 `PRAGMA integrity_check`。[逐轮 CSV](results/page-wal-windows.csv) · [基准源码](../benchmarks/src/page_wal.rs)

| 未修改的 BLOB | 引擎 | 事务中位耗时（ms） | 打开至提交中位耗时（ms） | 提交后 WAL 字节数 |
| --- | --- | ---: | ---: | ---: |
| 32 B | Krylite 0.1.3 开发版 | 1.293 | 2.030 | 4,152 |
| 32 B | SQLite 3.55.0 | 1.680 | 2.763 | 4,152 |
| 32 B | Turso 0.9.0-pre.10 | 2.011 | 3.385 | 4,152 |
| 1 MiB | Krylite 0.1.3 开发版 | 1.402 | 2.206 | 4,152 |
| 1 MiB | SQLite 3.55.0 | 76.333 | 77.765 | 4,152 |
| 1 MiB | Turso 0.9.0-pre.10 | 144.600 | 146.177 | 2,117,712 |

事务计时从 `begin` 或 `BEGIN IMMEDIATE` 到提交返回。此时 Krylite 已获得主库排他锁。打开至提交计时还包含打开文件、获取锁、各引擎的配置与预编译。两列都排除种子复制、关闭、重开和校验。WAL 文件长度在关闭前测量，不能代表物理磁盘总写入量。此微基准只覆盖同一行的定宽局部更新。它没有测量竞争、索引更新、变长记录、长 WAL 恢复或持续吞吐，不能据此推算其他负载的相对性能。

在 Windows 源码目录复现，输出 CSV 至标准输出。

```powershell
cargo run --release --locked --manifest-path benchmarks\Cargo.toml --features page-wal -- page-wal
```

## 0.1.2 文件后端稳态对照

`krylite-file` 通过 Krylite 的 `FileDatabase` 打开文件，`sqlite` 通过 `rusqlite` 直接打开文件。两者使用同一个上游 SQLite 3.55.0 构建。`turso` 使用 Turso 0.9.0-pre.10 的页式 WAL。实验在 Windows x86-64、Intel Core i7-11850H、NTFS 上运行。

每轮从 270,114,816 字节的同一 SQLite 种子文件复制开始。每笔事务按固定键序列更新一行，完成二级索引范围 JOIN 并核对结果，再提交。三者均验证 4 KiB 页、8 MiB 主库页缓存目标、`synchronous=FULL`、外键检查及关闭自动检查点。每 256 笔事务进行一次 `TRUNCATE` 检查点，等待计入请求延迟。进程受 Windows Job Object 的 192 MiB 私有提交内存硬上限约束，系统文件缓存另计。每轮预热 5 秒、计量 30 秒。三轮循环轮换各后端的运行位置，结束后均重开并核对更新总数。

| 后端（三轮中位数） | 事务/秒 | 请求 P99（ms） | 含检查点请求 P99（ms） | 检查点 P99（ms） | 峰值进程提交字节 |
| :--- | ---: | ---: | ---: | ---: | ---: |
| Krylite 0.1.2 文件后端 | 1,914.39 | 0.814 | 14.548 | 14.084 | 13,840,384 |
| 上游 SQLite 3.55.0 | 1,791.45 | 0.963 | 14.536 | 13.867 | 13,848,576 |
| Turso 0.9.0-pre.10 页式 WAL | 1,729.39 | 0.912 | 13.217 | 12.689 | 16,916,480 |

Krylite 文件后端和直连 SQLite 的吞吐区间分别为 1,869.80–1,978.85 与 1,550.06–1,927.75 事务/秒。两个 SQLite 对照共用 SQL 执行、事务和页式 WAL 实现，三轮波动不足以判断接入层的性能差异。第 4 轮直连 SQLite 的 P99 为 4.371 ms，归档数据保留该轮。 [九轮原始计量](results/v0.1.2/steady-wal.csv)

恢复测试在同样配置与内存上限下执行。每个后端先更新 4,096 行，再分别在提交前和提交返回后立即退出。六个场景均通过重开、逐行检查提交状态及上游 SQLite 的 `PRAGMA integrity_check`。该故障模型覆盖进程中断。断电耐久性需要在目标 VFS、文件系统与设备上独立验证。

## 原生 SQLite 镜像流式写入

在 Windows x86-64、Intel Core i7-11850H 和 NTFS 上，由 Krylite 的 `no_std + alloc` 写入器以 4 KiB 页构建单个含 **192 MiB BLOB** 的 SQLite 镜像。Windows Job Object 将进程提交内存限制在 **64 MiB**。峰值提交为 **4,038,656 字节（3.85 MiB）**，包含同一进程内随后执行的复验。写入器发出 3,078 次 `WriteImage::write_all_at` 调用，生成 201,531,392 字节文件。单次写入及同步耗时 0.318 秒，复验耗时另计。重开后由标准 SQLite 逐字节读取 BLOB 并执行 `PRAGMA integrity_check`。

复现实验使用下方脚本中的 `steady image`。该负载衡量新镜像构建。系统文件缓存不计入私有提交内存限额。

## SQLite 与 Turso 页式 WAL 对照

以下是 0.1.1 阶段在 Windows x86-64、Intel Core i7-11850H 与 NTFS 上归档的上游 SQLite 3.55.0 与 Turso 0.9.0-pre.10 页式 WAL 结果。基准程序直接连接两个外部引擎。两个后端从相同的 270,114,816 字节镜像起步。单进程以相同的主键序列执行写入、索引区间 JOIN、结果校验和提交。两个后端均读回校验 4 KiB 页、8 MiB 主库页缓存目标、`synchronous=FULL`、外键检查和关闭自动检查点。每 256 笔事务执行一次 `TRUNCATE` 检查点，等待计入请求延迟。结束后重开并核对已提交更新数。

Windows Job Object 在启动时对每个进程施加 **192 MiB 私有提交内存上限**。该上限覆盖应用进程，系统文件缓存另计。每次预热 5 秒、计量 30 秒。下表顺序即实际运行顺序。

| 轮次 | 后端 | 事务/秒 | P99（ms） | 检查点次数 | 峰值进程提交字节 |
| ---: | :--- | ---: | ---: | ---: | ---: |
| 1 | 上游 SQLite | 1,949.50 | 0.834 | 228 | 11,653,120 |
| 2 | Turso 页式 WAL | 1,775.05 | 0.961 | 208 | 14,536,704 |
| 3 | Turso 页式 WAL | 1,768.51 | 0.918 | 207 | 14,565,376 |
| 4 | 上游 SQLite | 1,926.35 | 0.867 | 226 | 11,653,120 |
| 5 | 上游 SQLite | 1,691.58 | 5.972 | 198 | 11,653,120 |
| 6 | Turso 页式 WAL | 1,767.56 | 0.914 | 207 | 14,553,088 |

上游 SQLite 与 Turso 的吞吐中位数分别为 1,926.35 与 1,768.51 事务/秒，各轮 P99 的中位数分别为 0.867 ms 与 0.918 ms。SQLite 第五轮 P99 为 5.972 ms。归档仅含每轮汇总，无法确定该轮尖峰的来源。

现行基准在全体请求 P99 之外，分别统计执行显式检查点和未执行显式检查点的请求 P99，并单独计量检查点耗时。每个引擎补测一轮，各测量 30 秒。以下数据用于诊断同一负载的尾延迟波动。

| 后端 | 事务/秒 | 全体请求 P99（ms） | 未执行检查点的请求 P99（ms） | 执行检查点的请求 P99（ms） | 检查点 P99（ms） |
| :--- | ---: | ---: | ---: | ---: | ---: |
| 上游 SQLite | 1,949.30 | 0.866 | 0.783 | 10.923 | 10.465 |
| Turso 页式 WAL | 1,410.52 | 6.272 | 1.121 | 25.005 | 24.498 |

恢复对照在相同的镜像、连接配置和 192 MiB 进程内存上限下运行。两个后端分别在更新 4,096 行后但提交前退出，以及在提交返回后退出。各后端重开后逐行验证提交结果，再关闭连接，由标准 SQLite 执行整库 `PRAGMA integrity_check`。四个场景均通过。该测试使用进程退出，设备断电需单独验证。

## 复现 0.1.2 的限内存实验

以下命令使用 [0.1.2 归档对应源码](https://github.com/blueokanna/Krylite/tree/c3d77f740cb3ff204330157e227786413244d96d)。0.1.3 开发版使用 `benchmarks\run-ci.ps1 -Suite steady -OutputDirectory benchmarks\target\steady` 对照独立 SQLite 和 Turso，并单独测量 Krylite 流式镜像。

```powershell
cargo build --release --locked --manifest-path benchmarks/Cargo.toml --features turso-preview
if ($LASTEXITCODE -ne 0) { throw 'Benchmark build failed' }
$exe = (Resolve-Path 'benchmarks\target\release\krylite-benchmark.exe').Path
if (-not ('BenchmarkCap' -as [type])) {
    Add-Type -Path (Resolve-Path 'benchmarks\steady-memory.cs').Path
}
$root = Join-Path $env:TEMP ('krylite-steady-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $root -ErrorAction Stop | Out-Null
try {
    $image = Join-Path $root 'stream.db'
    $exitCode = [BenchmarkCap]::Run($exe, ('steady image "{0}"' -f $image), 64MB, 120000)
    if ($exitCode -ne 0) { throw "Image build failed with exit code $exitCode" }
    Remove-Item -LiteralPath $image
    $seed = Join-Path $root 'seed.db'
    $exitCode = [BenchmarkCap]::Run($exe, ('steady seed "{0}"' -f $seed), 64MB, 120000)
    if ($exitCode -ne 0) { throw "Seed creation failed with exit code $exitCode" }
    $trial = 0
    foreach ($backend in 'krylite-file', 'sqlite', 'turso', 'sqlite', 'turso', 'krylite-file', 'turso', 'krylite-file', 'sqlite') {
        $trial++
        $db = Join-Path $root "$backend-$trial.db"
        Copy-Item -LiteralPath $seed -Destination $db -ErrorAction Stop
        Write-Output "trial=$trial,backend=$backend"
        $exitCode = [BenchmarkCap]::Run($exe, ('steady {0} "{1}" 30' -f $backend, $db), 192MB, 120000)
        if ($exitCode -ne 0) { throw "$backend failed with exit code $exitCode" }
        Remove-Item -LiteralPath $db
    }
} finally {
    Remove-Item -LiteralPath $root -Recurse -Force
}
```

在同一 PowerShell 会话中，可将指定恢复用例及其子进程置于同一个 Job Object。以下脚本为每个进程设置 192 MiB 上限。

```powershell
$build = cargo test --release --locked --no-run --message-format=json `
    --manifest-path benchmarks/Cargo.toml --features turso-preview
if ($LASTEXITCODE -ne 0) { throw 'Recovery test build failed' }
$testExe = $build | ConvertFrom-Json | Where-Object {
    $_.reason -eq 'compiler-artifact' -and $_.target.name -eq 'krylite-benchmark' `
        -and $_.profile.test -and $_.executable
} | Select-Object -ExpandProperty executable
$test = '--exact steady::recovery::recovers_before_and_after_commit_with_matched_wal_settings --nocapture'
$exitCode = [BenchmarkCap]::Run($testExe, $test, 192MB, 120000)
if ($exitCode -ne 0) { throw "Recovery test failed with exit code $exitCode" }
```

## 0.1.1 对照的版本和持久化设置

实验在 Windows x86-64、Intel Core i7-11850H（8 核 16 线程）、NTFS 和 Rust 1.100.1 上运行。Krylite 和压测程序均为 0.1.1，`rusqlite` 0.44.0 内置 SQLite 3.55.0。`--features turso` 使用 Turso 稳定版 0.8.4，`--features turso-preview` 单独使用 0.9.0-pre.10。两者均由同一个锁文件固定。启用两个 feature 时，驱动使用稳定版。

每个系列分别预热一次、正式运行四次，轮换引擎顺序，使用同一测试设备。SQLite 和两个版本的 Turso 均读回校验 `synchronous=FULL`。SQLite 和 Turso 预发布版校验 `wal_autocheckpoint=0`。Turso 0.8.4 缺少这个 PRAGMA，保留内建页式 WAL 检查点策略，自动检查点工作可能计入事务路径。两个 Turso MVCC 模式均校验 `mvcc_checkpoint_threshold=-1`。因此，0.8.4 的检查点列表示测量阶段结束后的显式检查点。各引擎关闭、重开并校验最终数据，显式检查点独立计时。

### Turso 0.8.4 稳定版

| 测试指标（四次中位数） | Krylite | SQLite WAL | Turso WAL | Turso MVCC |
| --- | ---: | ---: | ---: | ---: |
| 固定混合负载，统一串行准入，行/秒 | 16,099 | 14,098 | 9,307 | 9,133 |
| 固定混合负载，按并发模型调度，行/秒 | 311,248 | 14,381 | 9,323 | 54,248 |
| 固定混合负载，按并发模型调度，读 P99（µs） | 2.30 | 227.50 | 68.25 | 5,613.10 |
| 纯读主键点查，查/秒 | 9,378,442 | 819,400 | 1,476,999 | 301,448 |
| 纯写，64 槽，行/秒 | 302,485 | 15,823 | 10,185 | 140,115 |
| 纯写，256 槽，行/秒 | 740,246 | 15,476 | 10,103 | 137,382 |
| 扩展纯写，行/秒 | 735,385 | 16,279 | 14,772 | 387,875 |
| 扩展纯写，含结束时的一次显式检查点，行/秒 | 606,017 | 16,238 | 14,767 | 201,547 |
| 扩展纯写，写 P99（ms） | 2.815 | 0.913 | 1.651 | 7.884 |

固定混合负载下，Krylite 对 Turso MVCC 的写入吞吐约为统一串行准入的 1.76 倍、按并发模型调度的 5.74 倍。自适应测试中，Krylite 的四次写入吞吐范围为 286,517–369,972 行/秒，Turso MVCC 为 38,111–55,925 行/秒。扩展纯写中，SQLite WAL 和 Turso WAL 的写 P99 更低。Turso 0.8.4 的页式 WAL 默认自动检查点策略可能影响请求耗时，也会影响结束时需要显式检查点处理的工作量。 [稳定版原始数据](results/v0.1.1/)

### Turso 0.9.0-pre.10 预发布版

| 测试指标（四次中位数） | Krylite | SQLite WAL | Turso WAL | Turso MVCC |
| --- | ---: | ---: | ---: | ---: |
| 固定混合负载，统一串行准入，行/秒 | 15,908 | 14,336 | 12,993 | 12,977 |
| 固定混合负载，按并发模型调度，行/秒 | 360,005 | 14,156 | 13,065 | 46,883 |
| 纯读主键点查，查/秒 | 12,375,264 | 835,513 | 964,530 | 308,205 |
| 纯写，64 槽，行/秒 | 219,123 | 15,570 | 15,173 | 451,260 |
| 纯写，256 槽，行/秒 | 713,430 | 15,988 | 15,076 | 476,921 |
| 扩展纯写，行/秒 | 710,286 | 16,271 | 15,432 | 491,046 |
| 扩展纯写，含结束时的一次显式检查点，行/秒 | 574,781 | 16,232 | 15,394 | 260,123 |
| 扩展纯写，写 P99（ms） | 2.954 | 0.914 | 1.056 | 4.469 |

固定混合负载下，自适应调度的写入吞吐范围为 Krylite 287,191–375,260 行/秒、Turso MVCC 28,955–70,075 行/秒。预发布版在 64 槽纯写对照中领先 Krylite。使用 256 个等待槽和最多 200 笔事务的组提交配置后，Krylite 在这组负载中领先。两项参数同时变化。稳定版和预发布版的结果来自独立的运行批次。 [预发布版原始数据](results/v0.1.1-preview/)

## 如何理解结果

- 各引擎完整预热一次，正式运行四次。每次轮换起始引擎，使每个引擎在四个位置各运行一次。吞吐、P99 和检查点耗时分别取四次结果的中位数。P99 先在每次运行内按最近秩计算。表中范围为四次实测最小值和最大值。
- 各驱动使用同一组参数化 SQL、事务行数和主键分配规则，预先准备或缓存语句。每次读取都消费完整结果。计时从首个请求发起到最后一个请求完成，包含写入排队、事务准备、提交、同步和轮次等待。建库、预载、连接准备、校验、检查点及重开独立于请求计时。显式检查点耗时单列，未计算关闭及重开耗时。
- SQLite 和 Turso 每个会话均校验 `synchronous=FULL`，Turso MVCC 另校验 `mvcc_checkpoint_threshold=-1`。页式自动检查点按版本采用上文列出的设置。Krylite 每个提交组调用一次文件 `sync_all`，成功后发布快照。各引擎的日志布局、写放大、同步实现和检查点工作量不同。尚未进行物理断电验证。
- 各引擎在关闭前核对全部主键和负载。显式检查点完成后，Krylite 重开并核对 Merkle 根、序号及行数，SQLite 和 Turso 重开并逐段核对全表。任一校验失败即终止该次运行。
- 0.1.1 原生引擎对照覆盖已预载的小型数据集、无主键冲突的插入及主键读取，原生行和索引驻留内存。该组原生对照的进程内存未统一设限。0.1.2 的限内存范围、检查点频率及恢复边界以文件后端的稳态测试为准。

## 0.1.0 历史对照

以下横向表格来自 Krylite 0.1.0 更名前构建、SQLite 3.55.0 和 Turso 0.9.0-pre.10。历史 CSV 的引擎标识和相应列名已更新为 `krylite`，原始计量、参数和试验顺序均按记录保留。

### 固定读集，200 写与 200 读

共 12 轮，2,400 个写事务，每个事务 8 行，总计插入 19,200 行。每个引擎完成 57,600 条查询，精确返回 360,000 行。写入和查询吞吐共用同一个时间窗口，二者保持 1∶3 的比例。请求重叠量与读延迟独立记录。

#### 统一串行准入

所有引擎均在同一个进程内互斥规则下运行。每个写线程从事务开始前到提交返回持有写入准入锁，读线程独立运行。Krylite 每次正式运行都有 2,400 个 WAL 同步组。该组可观察限制为单个在途写事务时的差异。

| 引擎 | 写入行/秒 | 写入范围 | 查询/秒 | 写 P99（ms） | 读 P99（µs） | 检查点（ms） |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Krylite WAL | 15,266 | 14,812–15,745 | 45,797 | 103.27 | 4.20 | 11.926 |
| SQLite WAL | 12,502 | 12,272–12,957 | 37,506 | 129.87 | 139.45 | 4.556 |
| Turso WAL | 11,674 | 11,414–11,815 | 35,023 | 144.62 | 80.15 | 4.535 |
| Turso MVCC | 11,856 | 11,725–11,951 | 35,568 | 133.87 | 2,572.70 | 28.159 |

[统一串行准入原始数据](results/fixed-serial.csv)

#### 按并发模型调度

SQLite WAL 和 Turso WAL 在进程内串行准入，避免 200 个连接同时争抢单写者锁。Turso MVCC 使用 `BEGIN CONCURRENT`。Krylite 由独立存储线程处理有界 FIFO 队列，等待容量 256、提交组上限 200、合并窗口 100 µs。该组衡量引擎与相应宿主调度组合的表现。驱动还提供 `direct` 模式，用于直接测量各连接的锁竞争。

| 引擎 | 写入行/秒 | 写入范围 | 查询/秒 | 写 P99（ms） | 读 P99（µs） | 检查点（ms） |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Krylite WAL | 312,289 | 305,674–335,725 | 936,868 | 4.31 | 2.35 | 10.994 |
| SQLite WAL | 12,636 | 12,416–12,704 | 37,908 | 124.00 | 346.95 | 5.240 |
| Turso WAL | 11,724 | 11,552–11,915 | 35,171 | 138.89 | 253.95 | 4.461 |
| Turso MVCC | 94,940 | 85,050–96,696 | 284,821 | 12.40 | 3,613.45 | 28.788 |

[按并发模型调度原始数据](results/fixed-adaptive.csv)。Krylite 每次将 2,400 个写事务合并为 30–32 个同步组。相同读集下，串行准入和并发准入的差距表明，组提交对短事务吞吐影响显著。SQLite WAL 与 Turso WAL 的检查点均快于本次 Krylite 全量检查点。

### 独立读写

纯读由 200 个客户端各发起 2,000 次种子主键点查，共 400,000 次。纯写由 200 个客户端各提交 12 个事务，每个事务 8 行。两个工作负载仅在起跑时同步，随后各客户端独立推进。

| 引擎 | 纯读点查/秒 | 纯读 P99（µs） | 纯写行/秒，64 槽对照 | 纯写行/秒，256 槽对照 | 256 槽对照写 P99（ms） |
| --- | ---: | ---: | ---: | ---: | ---: |
| Krylite WAL | 12,408,437 | 2.35 | 256,031 | 704,529 | 3.51 |
| SQLite WAL | 921,722 | 826.05 | 14,277 | 14,239 | 1,170.43 |
| Turso WAL | 704,410 | 114.65 | 13,431 | 13,597 | 1,236.30 |
| Turso MVCC | 314,750 | 2,696.60 | 433,291 | 432,615 | 5.21 |

两组纯写均完整复测四个引擎。仅 Krylite 的队列和分组配置发生变更。64 个等待槽位、每组最多 64 个事务时，Krylite 每次出现 1,421–1,555 次满队列等待，Turso MVCC 的纯写吞吐更高。配置为 256 个槽位、每组最多 200 个事务后，满队列等待降为零，同步组从 40–43 个降至 14–15 个。两项配置同时变更，无法单独归因。压测程序对超过 64 个写客户端的负载默认采用后一种配置，库默认值保持 64。

[纯读](results/reads.csv) · [纯写，64 槽](results/writes.csv) · [纯写，256 槽](results/writes-256.csv)

将 256 槽配置设为压测默认值后，另行执行了一次未预热的 `krylite 200 0 12 8 0` 启动检查。该次合并为 14 个同步组，测得 289,291 行/秒，写 P99 为 38.75 ms。它与预热后的四次结果差异明显，未纳入上述中位数。单次短时结果不能作为延迟保证。

### 扩展纯写与检查点成本

200 个客户端各提交 120 个事务，每个事务 8 行。每次共提交 24,000 个事务、写入 192,000 行。Krylite 使用 256 个等待槽位和 200 个事务的提交组上限。各引擎均使用按并发模型调度的配置。

| 引擎 | 写入行/秒 | 写入范围 | 写 P99（ms） | 检查点（ms） | 含一次检查点的行/秒 |
| --- | ---: | ---: | ---: | ---: | ---: |
| Krylite WAL | 702,131 | 698,223–718,421 | 3.42 | 57.268 | 582,232 |
| SQLite WAL | 15,009 | 14,996–15,023 | 1.10 | 27.005 | 14,977 |
| Turso WAL | 14,265 | 14,158–14,313 | 1.15 | 29.988 | 14,234 |
| Turso MVCC | 478,664 | 467,800–490,932 | 4.45 | 327.941 | 264,661 |

[扩展纯写原始数据](results/writes-extended.csv)。最后一列逐次以 192,000 除以请求总时长与一次显式检查点耗时之和，再取四次中位数。Krylite 每次合并为 123–124 个 WAL 同步组，未出现满队列等待。每次请求阶段约 0.27 秒，这组数据无法外推到数小时的稳态写入。

SQLite WAL 和 Turso WAL 在扩展负载中的事务 P99 较低。串行准入使用宿主互斥锁，同一线程可能连续获得写入机会。24,000 次请求中，最慢的 240 次不会体现在 P99 中。该分位数不足以判断 200 个客户端之间的等待是否均衡。

## 原生引擎分阶段计时

`native` 使用 `MemoryStorage`，单线程执行 65,536 行插入、每组 64 个事务、每个事务 8 行。重放后验证内容根和行数，再进行 65,536 次返回自有结果的 SQL 点查和 256 次各覆盖 32,768 行的主键区间计数。优化前后使用相同计时程序，按旧、新、新、旧顺序运行，每个进程预热一次并计量七次。表中为每个版本 14 次计量的中位数。该结果不含设备同步成本。

| 阶段 | 优化前（ms） | 优化后（ms） |
| --- | ---: | ---: |
| 事务准备 | 122.418 | 31.141 |
| 组提交 | 36.183 | 28.503 |
| WAL 重放 | 146.593 | 43.287 |
| SQL 点查 | 67.501 | 63.417 |
| 区间 `COUNT(*)` | 74.795 | 0.307 |

事务将主键修改先写入有序写集，合并时复用叶节点并减少中间分支的散列计算。重放按同表递增主键分段合并。区间计数直接使用完整子树的行数，遇到额外列过滤条件仍需检查候选行。

原始计量按运行顺序为 [旧 1](results/native-before-1.csv)、[新 1](results/native-after-1.csv)、[新 2](results/native-after-2.csv)、[旧 2](results/native-before-2.csv)。旧版为本轮修改内核前保留的本地 release 二进制，工作区没有对应的 Git 版本。当前源码可重新执行新版测量。

## 旧快照提交校验

`native-validation` 在同一张内存表中预载 16,384 个偶数主键。读事务从旧快照记录点读键，提交时对比已插入一个奇数键或已插入全部交错奇数键的当前状态。计时覆盖只读提交（包括回收事务），点读准备和候选状态构建在计时外。每个版本各运行两次，顺序为旧、新、新、旧。每次预热一轮，记录七轮。每轮以提交总时长除以事务数，表中取每个版本 14 个样本的中位数。

| 观测点数 | 同表变更 | 修改前（µs/事务） | 修改后（µs/事务） |
| ---: | --- | ---: | ---: |
| 8 | 插入一个未观测的键 | 0.4550 | 0.4625 |
| 64 | 插入一个未观测的键 | 2.5075 | 0.6620 |
| 16,384 | 插入一个未观测的键 | 678.1895 | 52.4325 |
| 16,384 | 插入 16,384 个交错键 | 821.5505 | 631.8005 |

大读集校验沿主键顺序比较两棵树，利用共享子树跳过观测键。交错变更会改变更多分支，减少可跳过的路径。这个微基准使用 `MemoryStorage`，用于分离校验成本。写入吞吐、设备同步和持有旧快照的内存成本另行计量。[原始数据](results/native-validation.csv)

```powershell
cargo run --release --locked --manifest-path benchmarks/Cargo.toml -- native-validation
```

## SQLite 镜像读取改动前后对照

使用 Rust 1.100.1 在 Windows x86-64、Intel Core i7-11850H 上比较提交 `36f87cd` 与本次实现。两个构建使用同一份由 SQLite 3.53.4 生成的文件镜像。驱动预先将文件读入内存，通过 `ReadAt` 计数并核对查询结果。按旧、新、新、旧运行，每个进程预热一轮并计量五轮。表中为每版十轮的中位数。

| 负载 | 修改前（ms） | 修改后（ms） | 修改前 `ReadAt` 次数 | 修改后 `ReadAt` 次数 |
| --- | ---: | ---: | ---: | ---: |
| 400,000 次重复主键点查 | 696.76 | 503.16 | 140,003 | 140,003 |
| 50 轮仅主键投影和过滤 | 85.77 | 62.82 | 1,441,002 | 212,202 |

点查从 8,192 行、4,096 字节页的镜像读取 24 字节 BLOB，按 `2001 + (i × 37) mod 740` 访问主键。页读取次数保持一致，缓存命中时复用已验证的键序。投影负载在 4,096 行、512 字节页的镜像上查询 `SELECT id, id FROM events WHERE id >= 1 AND id <> 2048 ORDER BY id`，每行含 3,500 字节 BLOB。两项测量均使用八页缓冲区，其中一页用于溢出页。仅主键查询省去了记录和溢出页读取。计时反映内存镜像读取路径，跨引擎结果见上文的独立测试。

## 复现

从源码检出目录执行以下 PowerShell 命令。将 `$feature` 设为 `turso-preview` 可复跑预发布版，每次使用一个新结果目录。

```powershell
$feature = 'turso'
cargo build --release --locked --manifest-path benchmarks/Cargo.toml --features $feature
if ($LASTEXITCODE -ne 0) { throw 'Benchmark build failed' }
$bench = '.\benchmarks\target\release\krylite-benchmark.exe'
$results = New-Item -ItemType Directory (Join-Path (Get-Location) ('results-' + [guid]::NewGuid()))
$env:KRYLITE_WARMUPS = '1'
$env:KRYLITE_TRIALS = '4'
$env:KRYLITE_GROUP_WINDOW_US = '100'
function Run-Case($name, $scheduling, $queue, $group, [string[]]$workload) {
    $env:KRYLITE_RESULTS = Join-Path $results.FullName "$name.csv"
    $env:KRYLITE_SCHEDULING = $scheduling
    $env:KRYLITE_QUEUE_CAPACITY = $queue
    $env:KRYLITE_WAL_GROUP_SIZE = $group
    & $bench @workload
    if ($LASTEXITCODE -ne 0) { throw "Benchmark failed for $name" }
}
Run-Case fixed-serial serial 256 200 @('fixed','all','200','200','12','8','24')
Run-Case fixed-adaptive adaptive 256 200 @('fixed','all','200','200','12','8','24')
Run-Case reads adaptive 256 200 @('all','0','200','0','1','2000')
Run-Case writes adaptive 64 64 @('all','200','0','12','8','0')
Run-Case writes-256 adaptive 256 200 @('all','200','0','12','8','0')
Run-Case writes-extended adaptive 256 200 @('all','200','0','120','8','0')
node benchmarks/verify.mjs $results.FullName --comparisons-only
```

`KRYLITE_BENCH_DIR` 指定临时数据库所在设备。`KRYLITE_RESULTS` 指定单次命令新建的 CSV 文件。`native` 和 `native-validation` 直接将 CSV 写入标准输出。复核脚本检查轮换顺序、样本数量、返回行数、延迟分位顺序及重叠计数，并从纳秒时长重算吞吐。`node benchmarks/verify.mjs` 默认复核历史记录及旧快照微基准。
