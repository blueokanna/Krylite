# Krylite

**面向本地事务数据的 Rust 嵌入式数据库。**

[English](README.md) · [技术文档](https://github.com/blueokanna/Krylite/wiki/ZH) · [基准报告](docs/benchmarks.md) · [版本记录](CHANGELOG.md)

[![Verify](https://github.com/blueokanna/Krylite/actions/workflows/verify.yml/badge.svg?branch=main)](https://github.com/blueokanna/Krylite/actions/workflows/verify.yml)

Krylite 是面向整数主键负载的进程内数据库。`no_std + alloc` 核心将数据行和索引保存在内存中，经由宿主提供的预写日志与检查点存储持久化提交。受支持的表可通过 SQLite 格式 3 文件与其他数据库交换数据。

| 接口 | 支持范围 |
| :--- | :--- |
| 原生事务 | 乐观可串行化提交、不可变快照、主键点查及有序范围扫描 |
| 原生持久化 | WAL 组提交、原子发布检查点及恢复完整性校验 |
| SQLite 文件互操作 | 缓冲读取已提交的 rowid 镜像、原子导入单表及生成新的 SQLite 文件 |

## 快速开始

Krylite 要求 **Rust 1.89 或更高版本**。使用本地源码时，通过路径依赖引入。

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

## SQLite 与 Turso 迁移

通过源引擎支持的流程生成稳定的 SQLite 镜像。下列示例将其中一个兼容表导入新的 Krylite 数据库，生成检查点，并重开验证提交结果。

```sh
cargo run --locked --example import_sqlite -- ./snapshot.db readings ./krylite-import
```

原生表要求单列 `INTEGER PRIMARY KEY`，可写工作集需容纳于内存。SQL 子集涵盖建表、多行插入、更新、删除、列投影、`COUNT(*)`、主键排序和分页。JOIN、二级索引、外键、SQLite 文件原地写入及 Turso 驱动和同步接口均超出 0.1.1 的兼容范围。[迁移指南](https://github.com/blueokanna/Krylite/wiki/ZH-Migration) · [SQLite 文件互操作契约](docs/sqlite.md)

## 性能与验证

| 0.1.1 测试负载 | Krylite | Turso 0.9.0-pre.10 MVCC |
| :--- | ---: | ---: |
| 热数据主键点查，查询/秒 | 12,375,264 | 308,205 |
| 固定混合负载，统一串行准入，行/秒 | 15,908 | 12,977 |
| 纯写，Krylite 队列为 64 槽，行/秒 | 219,123 | 451,260 |

数据为同一 Windows x86-64 主机上四次运行的中位数。Krylite 原生数据驻留内存。基准报告列出队列设置、持久化配置、检查点开销及两个 Turso 基线的原始数据。[测量规程与原始数据](docs/benchmarks.md)

从源码目录运行 `cargo test --locked`。将 `KRYLITE_SQLITE3` 设为标准 `sqlite3` 可执行文件的路径，启用差分和互操作测试。CI 同时验证崩溃恢复、裸机目标及 WebAssembly。[验证指南](https://github.com/blueokanna/Krylite/wiki/ZH-Verification) · [Apache-2.0 许可证](LICENSE)
