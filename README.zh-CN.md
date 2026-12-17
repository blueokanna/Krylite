# Krylite

**面向本地事务数据的 Rust 嵌入式数据库。**

[English](README.md) · [项目站](https://www.pulselink.top/Krylite/) · [技术文档](https://www.pulselink.top/Krylite/docs/) · [发布包](https://crates.io/crates/krylite) · [引擎对比](https://www.pulselink.top/Krylite/compare/) · [基准报告](https://github.com/blueokanna/Krylite/blob/main/Benchmark.md) · [版本记录](CHANGELOG.md)

[![Verify](https://github.com/blueokanna/Krylite/actions/workflows/verify.yml/badge.svg?branch=main)](https://github.com/blueokanna/Krylite/actions/workflows/verify.yml)

0.1.3 源码提供无外部依赖的 `no_std + alloc` 核心，要求 Rust 1.89 或更高版本。源码包含原生事务引擎和 SQLite 文件读写及交换接口。原生存储使用 Krylite 自身的 WAL 和检查点格式。[发布状态](docs/release.md)

| 接口 | 适用场景 |
| :--- | :--- |
| **原生事务** | 驻内存整数主键表、乐观可串行化事务及 WAL 组提交 |
| **SQLite 文件交换** | 缓冲读取 rowid 和 `WITHOUT ROWID` 表、将兼容的整数主键表导入原生事务及流式构建新文件 |
| **SQLite WAL 写入** | 参数化增删改、插入和更新冲突策略、条件 UPSERT、STRICT、AUTOINCREMENT、受限生成列、列改名与删除、表达式与部分索引、复合外键、级联与延迟检查、受限 BEFORE 和 AFTER 触发器、FULL 和 INCREMENTAL 自动清理 |
| **跨进程访问** | `no_std` 由宿主实现 `WalIndex`，Windows、Linux 和 macOS 可选基于 `std` 的 `windows-wal` 或 `unix-wal` 适配器 |

`Statement` 可在原生表和 SQLite 镜像上执行 INNER、LEFT、RIGHT、FULL 和 CROSS JOIN，支持 `USING` 与 `NATURAL`。可用 `AND`、`OR` 和括号组合比较条件、`IN` 列表和相关子查询，再对结果分组、聚合或计算窗口排名。UTF-8 的 `WITHOUT ROWID` 表支持按完整主键等值查找。

`SqliteWriteBatch` 在同一事务中合并脏页，可直接编辑紧凑叶页，删列时分批改写记录。满足条件的局部更新可跳过同行的大 BLOB 溢出链。直接写文件对需要排他访问，在线写入需要活跃 WAL 索引和兼容的锁。Unix 上 SQLite 必须运行在独立进程。SQL 和表结构仍有范围限制。[使用示例与限制](docs/sqlite.md#页式-sql-写入) · [三引擎七类负载及局部更新实测](docs/benchmarks.md)

## Rust 原生引擎

以路径依赖引入检出的源码。以下示例假设应用和 Krylite 源码目录同级。嵌入式和 WASM 应用根据运行时需要提供分配器和持久化适配器。

```toml
[dependencies]
krylite = { version = "=0.1.3", path = "../Krylite" }
```

```rust
use krylite::{Config, Database, MemoryStorage, Statement, Value};

fn main() -> krylite::Result<()> {
    let mut db = Database::open(MemoryStorage::default(), Config::default())?;
    let mut tx = db.begin();
    Statement::prepare("CREATE TABLE readings (id INTEGER PRIMARY KEY, value REAL)")?
        .execute(&mut tx, &[])?;
    Statement::prepare("INSERT INTO readings VALUES (?, ?)")?
        .execute(&mut tx, &[Value::Integer(42), Value::Real(18.5)])?;
    db.commit(tx)?;

    let snapshot = db.snapshot();
    let row = [Value::Integer(42), Value::Real(18.5)];
    assert_eq!(snapshot.get("readings", 42)?, Some(row.as_slice()));
    Ok(())
}
```

`MemoryStorage` 仅保存易失数据。对同一目录运行两次下列示例，第二次将重开已有数据库并追加一行。

```sh
cargo run --locked --example persistent -- ./krylite-data
```

## 存储设计

SQLite 和 Turso 在页式存储上执行 SQLite SQL。Krylite 的原生表采用支持结构共享的 **Merkle Patricia 树**。树节点记录主键边界、子树行数和内容哈希。同一结构承担区间计数、已观察区间的变更检测及恢复完整性校验。对于大规模点读集，提交校验可同步遍历事务起始树和当前树，跳过两者共享的子树。

每个提交组先同步 WAL，再发布快照。读者和事务持有旧版本期间，相关节点继续可用。缓存可通过 `Snapshot::downgrade` 保存弱引用，避免延长旧版本生命周期。原生检查点以有界缓冲流式序列化完整当前状态，写入量随当前数据规模增长。同步及检查点原子发布由 `Storage` 适配器保证。[引擎架构](https://github.com/blueokanna/Krylite/wiki/ZH-Architecture) · [存储契约](docs/storage.md)

## 流式构建 SQLite 镜像

`SqliteImageWriter` 按主键顺序接收行并生成新的 SQLite 文件。`SqliteRows::append_blob` 通过 `ReadAt` 将大对象直接写入数据页。连续溢出页以最大 64 KiB 的 I/O 缓冲区合并写入。镜像完成后通过 `WriteImage` 同步，再由宿主按存储介质的契约原子发布。[SQLite 格式与 I/O 契约](docs/sqlite.md#导出路径)

## SQLite 与 Turso 迁移

使用源端支持的备份或导出机制生成稳定的 SQLite 镜像，再将兼容的表迁入原生引擎。`BEGIN CONCURRENT`、Turso MVCC 和云同步需单独适配。在 Krylite 源码目录运行导入示例。

```sh
cargo run --offline --locked --example import_sqlite -- ./snapshot.db readings ./krylite-import
```

导入表须使用单列 `INTEGER PRIMARY KEY`，原生可写工作集须容纳于内存。重复传入 `--table 表名` 可将多个表纳入同一次原生事务。示例在提交后生成检查点并重开验证。[SQLite 文件交换契约](docs/sqlite.md)

## 语言接入

C、C++、Go、Python 和 Swift 可通过版本化 C ABI 直连原生引擎，使用内存或文件数据库、预编译语句、类型化参数、显式事务及检查点。从源码检出目录构建动态库。[接口契约与 Python 用法](docs/bridge.md) · [C 头文件](bridge/include/krylite.h)

```sh
cargo build --release --locked --manifest-path bridge/Cargo.toml
```

WebAssembly 指南嵌入 Rust 核心。Go、C/C++、Node.js、Java、Python、Swift、Objective-C、Kotlin 和 Flutter 的 SQLite 指南使用各语言的 SQLite 驱动验证文件交换。[语言接入文档](site/docs/index.html#choose)

## 兼容范围与性能数据

原生表和 SQLite 页式写入均支持顶层 `UPDATE SET` 数值算术。SQL 契约列出了表达式上限、旧行求值规则和语句适用范围。通用 CTE、视图执行、虚拟表以及完整 DDL、触发器和冲突处理语法仍待实现。[SQL 支持范围](docs/sqlite.md)

已存档的 Windows 页引擎对照包含七类读写负载。SQLite 3.55.0 的七项中位耗时均最低。Krylite 在四项读负载上的中位耗时低于 Turso 0.9.0-pre.10。报告保留原始样本、叶页扫描和局部字段更新的专项测量，以及复测规程。[基准报告](docs/benchmarks.md#013-开发版的七类通用负载) · [原始样本](docs/results/page-general-windows.csv)

使用 `cargo test --offline --locked` 运行原生测试。将 `KRYLITE_SQLITE3` 设为标准 `sqlite3` 可执行文件路径，可同时执行独立 CLI 差分用例。[测试矩阵](docs/testing.md) · [Apache-2.0 许可证](LICENSE)
