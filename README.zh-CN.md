# Krylite

**面向本地事务数据的 Rust 嵌入式数据库。**

[English](README.md) · [技术文档](https://github.com/blueokanna/Krylite/wiki/ZH) · [基准报告](docs/benchmarks.md) · [版本记录](CHANGELOG.md)

[![Verify](https://github.com/blueokanna/Krylite/actions/workflows/verify.yml/badge.svg?branch=main)](https://github.com/blueokanna/Krylite/actions/workflows/verify.yml)

Krylite 是面向整数主键事务与 SQLite 文件互操作的 `no_std + alloc` 库。应用通过 Rust trait 提供持久化存储。库要求 Rust 1.89 或更高版本，无 Rust 标准库或 SQLite C 绑定依赖。

| 接口 | 存储与查询模型 |
| :--- | :--- |
| **原生事务** | 内存常驻表、乐观可串行化事务、WAL 组提交及恢复校验 |
| **SQLite 文件互操作** | 缓冲读取已提交的 rowid 镜像、多表原子导入及流式构建新文件 |

## Rust 原生引擎

使用本地源码时，通过路径依赖引入。

```toml
[dependencies]
krylite = { path = "../Krylite" }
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

每个提交组先同步 WAL，再发布快照。写入期间，读者仍可访问已取得的快照。宿主负责规划快照保留时间、日志空间及检查点调度。[引擎架构](https://github.com/blueokanna/Krylite/wiki/ZH-Architecture) · [存储契约](docs/storage.md)

## 流式构建 SQLite 镜像

`SqliteImageWriter` 按主键顺序接收行并生成新的 SQLite 文件。`SqliteRows::append_blob` 通过 `ReadAt` 将大对象直接写入数据页。连续溢出页以最大 64 KiB 的 I/O 缓冲区合并写入。镜像完成后通过 `WriteImage` 同步，再由宿主按存储介质的契约原子发布。[SQLite 格式与 I/O 契约](docs/sqlite.md#导出路径)

## SQLite 与 Turso 迁移

通过源引擎支持的流程生成一致的 SQLite 镜像。导入示例从镜像提取兼容表，在一笔原生事务中提交，生成检查点并重开验证。重复传入 `--table 表名` 可将其他表纳入同一次提交。

```sh
cargo run --locked --example import_sqlite -- ./snapshot.db readings ./krylite-import
```

原生表要求单列 `INTEGER PRIMARY KEY`，可写工作集需容纳于内存。原生 SQL 覆盖主键读取、区间查询和数据变更。依赖 Turso 特有 SQL、`BEGIN CONCURRENT`、Rust 驱动或同步接口的应用需要适配。[迁移指南](https://github.com/blueokanna/Krylite/wiki/ZH-Migration) · [SQLite 文件互操作契约](docs/sqlite.md)

## 性能与验证

| 0.1.1 原生引擎测试负载 | Krylite | Turso 0.9.0-pre.10 MVCC |
| :--- | ---: | ---: |
| 热数据主键点查，查询/秒 | 12,375,264 | 308,205 |
| 固定混合负载，统一串行准入，行/秒 | 15,908 | 12,977 |
| 纯写，Krylite 队列为 64 槽，行/秒 | 219,123 | 451,260 |

原生引擎数据为同一 Windows x86-64 主机上四次运行的中位数，Krylite 数据驻留内存。基准报告另列出限额内存下的镜像构建验证，以及独立的 SQLite 与 Turso WAL 对照。[测量规程与原始数据](docs/benchmarks.md)

使用 `cargo test --locked` 运行原生测试，包括子进程中断恢复。将 `KRYLITE_SQLITE3` 设为标准 `sqlite3` 可执行文件路径，可启用差分和互操作用例。文件系统示例、集成测试和基准程序在库外使用宿主接口。[测试矩阵](docs/testing.md) · [Apache-2.0 许可证](LICENSE)
