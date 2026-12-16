# Krylite

**面向本地事务数据的 Rust 嵌入式数据库。**

[English](README.md) · [项目站](https://www.pulselink.top/Krylite/) · [技术文档](https://www.pulselink.top/Krylite/docs/) · [发布包](https://crates.io/crates/krylite) · [引擎对比](https://www.pulselink.top/Krylite/compare/) · [基准报告](https://github.com/blueokanna/Krylite/blob/main/Benchmark.md) · [版本记录](CHANGELOG.md)

[![Verify](https://github.com/blueokanna/Krylite/actions/workflows/verify.yml/badge.svg?branch=main)](https://github.com/blueokanna/Krylite/actions/workflows/verify.yml)

Krylite 0.1.2 提供两条可写事务路径，并支持 SQLite 文件的流式交换。默认的 Rust 核心基于 `no_std + alloc`。可选的 `sqlite-file` 特性在宿主平台使用上游 SQLite。两条路径均要求 Rust 1.89 或更高版本。

| 接口 | 适用场景 |
| :--- | :--- |
| **SQLite 文件事务** · `sqlite-file` | 原地 SQL 更新、二级索引、约束、JOIN 与超内存可写表 |
| **原生事务** · 默认 | 驻内存整数主键表、乐观可串行化事务及 WAL 组提交 |
| **SQLite 文件交换** · 默认 | 缓冲读取已提交的 rowid 镜像、原生事务导入及流式构建新文件 |

## SQLite 文件事务

```toml
[dependencies]
krylite = { version = "0.1.2", features = ["sqlite-file"] }
```

`FileDatabase::open` 打开现有 SQLite 文件并执行原地事务。`open_or_create` 也允许新建文件。两者均启用 WAL、`synchronous=FULL` 和外键检查。应用通过 `rusqlite` 连接绑定参数、逐行获取结果或分块读写 BLOB。

```rust
fn update_reading(path: &std::path::Path, id: i64, value: f64) -> Result<usize, Box<dyn std::error::Error>> {
    use krylite::sqlite::{FileConfig, FileDatabase, driver::{TransactionBehavior, params}};

    let mut db = FileDatabase::open(path, FileConfig::default())?;
    let tx = db.connection_mut().transaction_with_behavior(TransactionBehavior::Immediate)?;
    let changed = tx.execute("UPDATE readings SET value = ?1 WHERE id = ?2", params![value, id])?;
    tx.commit()?;
    Ok(changed)
}
```

主库页缓存默认每连接以 8 MiB 为目标。SQLite 可将脏页和临时表写入磁盘。检查点接口返回 WAL 回写进度，可观察长读事务造成的阻塞。断电耐久性取决于 SQLite VFS、文件系统及实际介质。[文件后端接口与运行边界](docs/sqlite.md#sqlite-文件事务)

## Rust 原生引擎

从 crates.io 引入原生核心。嵌入式和 WASM 应用按目标环境提供分配器与持久化适配器。

```toml
[dependencies]
krylite = { version = "0.1.2", default-features = false }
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

对兼容 SQLite 的本地文件，启用 `sqlite-file` 可保留表结构并继续使用 SQLite SQL。Turso 应用需验证本地文件格式并迁移驱动调用。`BEGIN CONCURRENT`、Turso MVCC 和云同步需单独适配。若目标是迁往可移植的原生引擎，先从源库生成一致镜像，再执行下列导入。

```sh
cargo run --locked --example import_sqlite -- ./snapshot.db readings ./krylite-import
```

导入表须使用单列 `INTEGER PRIMARY KEY`，原生可写工作集须容纳于内存。重复传入 `--table 表名` 可将多个表纳入同一次原生事务。示例在提交后生成检查点并重开验证。[迁移指南](https://github.com/blueokanna/Krylite/wiki/ZH-Migration) · [SQLite 文件交换契约](docs/sqlite.md)

## 语言接入

[接入矩阵](https://www.pulselink.top/Krylite/docs/#choose) 列出各运行时的入口和依赖。Rust 使用 Krylite API，WebAssembly 嵌入 `no_std + alloc` 核心。Go、C/C++、Node.js、Java、Python、Swift、Objective-C、Kotlin 和 Flutter 通过各自的 SQLite 驱动读写同一标准文件。接入验证覆盖参数绑定、提交、回滚及 Krylite 重开检查。

## 性能与验证

稳态负载在 270 MB 数据库上执行更新与索引 JOIN。每个后端运行三轮，每轮计量 30 秒，在 192 MiB 进程内存上限下使用 `synchronous=FULL`，每 256 笔提交执行一次截断检查点。下表为三轮中位数。

| 页式 WAL 后端 | 事务/秒 | 请求 P99 |
| :--- | ---: | ---: |
| Krylite 0.1.2 文件后端 | 1,914.39 | 0.814 ms |
| 直连 SQLite 3.55.0 | 1,791.45 | 0.963 ms |
| Turso 0.9.0-pre.10 | 1,729.39 | 0.912 ms |

两条 SQLite 路径使用同一引擎构建。报告附逐轮数据、检查点尾延迟、故障恢复结果及历史原生引擎对照。[测量规程与原始数据](docs/benchmarks.md#012-文件后端稳态对照)

使用 `cargo test --locked` 运行原生测试，使用 `cargo test --locked --features sqlite-file` 验证可写文件互操作。将 `KRYLITE_SQLITE3` 设为标准 `sqlite3` 可执行文件路径，可同时执行独立 CLI 差分用例。[测试矩阵](docs/testing.md) · [Apache-2.0 许可证](LICENSE)
