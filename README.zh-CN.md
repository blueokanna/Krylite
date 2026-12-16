# Krylite

[English](README.md) · [存储协议](docs/storage.md) · [SQLite 互操作](docs/sqlite.md) · [测试体系](docs/testing.md) · [基准报告](docs/benchmarks.md) · [版本记录](CHANGELOG.md)

Krylite 是面向本地状态管理的 Rust 进程内数据库。原生引擎提供不可变快照、乐观可串行化事务、预写日志及面向主键访问的 SQL 子集。核心库支持 `no_std + alloc`，持久化由宿主存储接口提供。通过 SQLite 接口可读取已提交的 format 3 镜像，或与使用 SQLite 的应用交换数据。

| 场景 | 接口 | 内存模型 |
| --- | --- | --- |
| Krylite 数据库读写 | `Database`、`Transaction`、`Snapshot` | 行和索引驻留内存，WAL 与检查点负责持久化。 |
| SQLite 文件查询 | `sqlite::SqliteReader`、`Statement::prepare_sqlite` | 页缓冲区和记录缓冲区由调用方提供，查询逐行输出。 |
| 生成 SQLite 文件 | `sqlite::SqliteImageWriter`、`sqlite::export_sqlite` | 将有序行流或快照编码到独立目标，页和记录工作区有界。 |

## 安装

Krylite 要求 **Rust 1.89 或更新版本**。Cargo 包名和 Rust 导入名均为 `krylite`。源码检出可通过路径依赖接入，0.1.1 发布后可使用 `cargo add krylite@0.1.1`。

```toml
[dependencies]
krylite = { path = "../Krylite" }
```

## 首次事务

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
    assert_eq!(db.snapshot().get("readings", 42)?,
        Some(&[Value::Integer(42), Value::Real(18.5)][..]));
    Ok(())
}
```

事务将修改暂存在按主键排序的写集中。点查立即可见本事务的替换和删除。写入后的首次范围读取会构建事务私有的 Merkle Patricia 树。删除最大主键时也会重新确定最大值，供自动分配 rowid 使用。点插入可将分支构建推迟到提交阶段，按键合并时，每批修改涉及的公共前缀只重建一次。

支持指针原子操作的平台可通过 `SharedDatabase::with_queue_capacity` 独立配置 FIFO 等待队列容量和 WAL 提交组上限。宿主调用 `try_flush_pending()`，按入队顺序校验点读和观察区间。每组同步一次 WAL 并发布一个快照，读者在整个存储 I/O 期间均可使用原快照。无指针原子操作的平台使用单所有者 `Database` 接口。

| 提交结果 | 调用方处理方式 |
| --- | --- |
| `submit` 退回事务 | 等待队列已满。保留原事务，在队列释放容量后重新提交。 |
| `Error::Conflict` | 基于新快照重新执行事务，包括决定写入内容的读取操作。 |
| `Error::Indeterminate` | 重开数据库，核对持久化的业务状态后再决定是否重试。 |

`MemoryStorage` 仅保存易失性数据。持久化 `Storage` 适配器必须保护已同步的 WAL 前缀，同步数据与文件长度变更，并保证检查点的原子切换持久生效。宿主通过 `checkpoint_if_needed()` 调度检查点。事务字节上限针对提交时编码的 WAL 负载，事务工作集和长期快照保留的内存需单独预算。

可在源码目录执行 `cargo run --locked --example persistent -- ./krylite-data`，运行文件持久化示例。第一个参数为 WAL 目录，第二个参数可指定独立的检查点目录。重开更名前创建的数据库时，按原顺序传入已有目录。[存储格式与适配器契约](docs/storage.md)

## 原生查询

`Statement::query` 返回拥有所有权的列名和结果行。`Statement::query_each` 通过回调借用投影值，包括文本和 BLOB。回调返回 `ControlFlow::Break` 即可停止遍历。`Snapshot::count_range` 和 `Transaction::count_range` 直接累加完整子树的行数。仅包含主键区间条件的 SQL `COUNT(*)` 复用该路径。

```rust
use core::ops::ControlFlow;
use krylite::{Snapshot, Statement, Value};

fn sample_ids(snapshot: &Snapshot, first: i64) -> krylite::Result<Vec<i64>> {
    let query = Statement::prepare("SELECT id FROM readings WHERE id >= ? ORDER BY id LIMIT 32")?;
    let mut ids = Vec::new();
    query.query_each(snapshot, &[Value::Integer(first)], |row| {
        if let Some(Value::Integer(id)) = row.get(0) {
            ids.push(*id);
        }
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(ids)
}
```

## SQLite 文件互操作

使用 `sqlite::import_sqlite_table` 可从稳定的 SQLite 镜像一次性导入一个兼容的整数主键表。导入以单笔原生事务提交，成功后即可用 Krylite 更新该表。[导入范围和预算](docs/sqlite.md#导入原生数据库)

`SqliteReader::open(source, pages)` 接受一个 `ReadAt` 随机访问源和调用方提供的页缓冲区。最小预算为一页。额外缓冲区用于有界页缓存。记录缓冲区限制可物化的单条记录大小。`scan_rowids` 与无剩余过滤条件的 `COUNT(*)` 可直接遍历键，无需读取记录负载。

```rust
use core::ops::ControlFlow;
use krylite::{Statement, Value, sqlite::{ReadAt, SqliteReader}};

fn inspect(source: impl ReadAt, page: &mut [u8], record: &mut [u8]) -> krylite::Result<()> {
    let mut db = SqliteReader::open(source, page)?;
    let select = Statement::prepare("SELECT value FROM readings WHERE id >= ? ORDER BY id LIMIT 100")?;
    let mut query = select.prepare_sqlite(&mut db, record)?;
    query.query(&[Value::Integer(42)], record, |row| {
        assert_eq!(row.len(), 1);
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(())
}
```

读取端要求稳定且已提交的回滚格式镜像，例如 SQLite `VACUUM INTO` 生成的文件。支持 rowid 表的 B-tree 和溢出页，以及 UTF-8、UTF-16LE 和 UTF-16BE 记录。在线 SQLite 数据库及其回滚日志或 WAL 应由 SQLite 的快照或备份机制处理。

`SqliteImageWriter` 接收按 rowid 递增的行，可在限制单条编码记录大小的前提下构建超出 RAM 的新 SQLite 文件。`export_sqlite` 使用同一构建路径转换原生快照。两个接口均会截断并同步目标。替换现有文件时，由宿主先写独立镜像，再在成功后原子发布。[SQLite 文件格式与交换契约](docs/sqlite.md)

## SQL 与平台范围

SQL 子集包括 `CREATE TABLE`、多行 `INSERT [OR REPLACE]`、`UPDATE`、`DELETE`、列投影、`COUNT(*)`、主键排序、两种 SQLite `LIMIT` 语法及位置参数。`SELECT`、`UPDATE` 和 `DELETE` 共用比较、空值测试及 `AND` 条件。省略 `WHERE` 时，更新和删除作用于全表。`UPDATE` 支持用字面量或参数为非主键列赋值。原生表要求单列 `INTEGER PRIMARY KEY`。SQLite 镜像上的流式 SQL 要求兼容的表声明，原始 rowid 接口可读取更多类型的表结构。

可写引擎使用 Krylite 自有 WAL 和检查点。原地更新 SQLite 文件、SQLite WAL 重放、`WITHOUT ROWID`、JOIN、二级索引查询、外键，以及可写引擎的数据超出 RAM，均处于当前实现范围之外。嵌入式与 WASM 宿主通过 `ReadAt` 和 `Storage` 提供 I/O，实际介质的持久性需要结合文件系统或 Flash 控制器验证。

## 验证

```sh
cargo test --locked
cargo test --release --locked
cargo clippy --all-targets --locked -- -D warnings
cargo check --locked --target thumbv6m-none-eabi
cargo check --locked --target aarch64-unknown-none-softfloat
cargo build --release --locked --manifest-path tests/wasm/Cargo.toml --target wasm32-unknown-unknown
node tests/wasm/run.mjs
```

将 `KRYLITE_SQLITE3` 设为标准 `sqlite3` 可执行文件路径，可运行双向文件互操作与 SQL 差分测试。测试方法参考 SQLite 的故障注入、损坏镜像、边界值和回归验证体系。[测试步骤与覆盖边界](docs/testing.md)

## 性能测量

[引擎对照](docs/benchmarks.md) 固定各引擎的查询结果集，轮换运行顺序，单独记录检查点耗时。设置 `KRYLITE_WARMUPS=1` 和 `KRYLITE_TRIALS=4` 可复现四次正式测量。`KRYLITE_SCHEDULING=serial` 限制每个引擎同时仅执行一个写事务。默认的 `adaptive` 模式对 SQLite WAL 和 Turso WAL 使用串行准入，允许 Krylite 和 Turso MVCC 并发提交。[并发可见性测试](docs/concurrency.md) 还会探测正在提交的批次，实际返回行数随调度顺序变化。

```sh
cargo run --release --locked --manifest-path benchmarks/Cargo.toml --features turso -- fixed all 200 200 12 8 24
```

## 许可证

Krylite 采用 Apache-2.0 许可证。[许可证正文](LICENSE)
