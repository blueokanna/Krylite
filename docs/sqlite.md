# SQLite 文件格式与交换契约

本文描述只读镜像检查、原生事务导入与独立文件构建。库使用 `ReadAt` 和 `WriteImage` 接入宿主存储，兼容路径以已提交的 SQLite 镜像为边界。

## 读取路径

`SqliteReader` 接受稳定的 SQLite format 3 主文件。页大小为 512 到 65,536 字节之间的二次幂。支持 rowid B-tree 的内部页、叶页、溢出链、有符号 rowid 和记录序列类型。SQLite 表的 `INTEGER PRIMARY KEY` 在记录中通常是 NULL，SQL 执行层将它恢复为 B-tree 的 rowid，并恢复 `REAL` 亲和列在 SQLite 文件中使用紧凑整数编码的值。

`ReadAt` 可映射本地文件、Flash 或由 WASM 宿主提供的随机访问区域。至少提供一页缓冲区。提供两页时，两页均可缓存。提供三页及以上时，额外一页供溢出链使用，避免逐条大记录驱逐热 B-tree 页，其余最多 16 页用于缓存。原始扫描与点查复用调用方的记录缓冲区。记录超过预算时返回 `BufferTooSmall` 及所需容量。流式 SQL 只保留当前输出行及用于过滤的值，单行数据仍受记录预算约束。

页号、页面布局、可变长度整数、子节点键域、遍历深度和溢出链边界均接受校验。页缓存保留已校验的键序和首尾键，重复访问仍会核对父节点指定的键域。仅依赖 rowid 或其主键别名的查询可直接消费键，省去记录解码与溢出页读取。需要非主键投影或过滤时，仍按访问路径校验记录。整库完整性校验应使用 SQLite `PRAGMA integrity_check`，其检查范围还包括空闲页、索引和全库页面归属关系。

输入应由 SQLite `VACUUM INTO`、备份流程或等效的原子镜像机制生成。直接复制在线 SQLite 数据库的单个主文件可能遗漏尚在 WAL 或回滚日志中的状态。读取器要求回滚格式文件头，遇到 WAL 格式文件头返回 `Unsupported`。原始记录扫描适用于有 rowid 的表，索引 B-tree 与 `WITHOUT ROWID` 表返回 `Unsupported`。

## 导入原生数据库

`sqlite::import_sqlite_table` 将一个兼容的 SQLite rowid 表导入一个全新原生表。源表需要能用 Krylite 的 `CREATE TABLE` 子集表达，并有单列 `INTEGER PRIMARY KEY`。调用方提供稳定的源镜像和记录缓冲区。整个表作为一笔原生事务提交。导入逐行核算 WAL 空间，触及配置上限时停止，宿主仍需为写集和记录缓冲提供内存。源表读取失败或目标已存在时，现有原生数据保持原样。遇到 `Indeterminate` 时，应重开原生库核对提交结果。

`sqlite::import_sqlite_tables` 接受同一镜像中的 `(源表, 目标表)` 列表，并在一笔事务中提交全部表。目标表名须彼此不同且尚不存在。所有表共用同一 WAL 负载上限，任一表读取、校验或预算检查失败都会撤销整批未提交修改。空列表按只读事务处理。

导入迁移受支持的列声明和行。二级索引、触发器、视图及外部约束需要在迁移前单独评估。对于在线 SQLite 或 Turso 数据，先用源端支持的快照或导出流程生成已提交的、回滚格式的 SQLite 主文件。

从源码目录运行单表导入示例。第三个参数须为尚不存在的目标目录。示例逐页读取源文件，并在导入后生成检查点，再重开核对提交序号、完整性根和行数。

```sh
cargo run --locked --example import_sqlite -- ./snapshot.db readings ./krylite-import
```

可追加第四个参数，指定编码事务的字节上限，默认 262,144 字节，最大 67,108,864 字节。在可选的字节上限之后，可以重复传入 `--table 表名`。例如，以下命令将 `readings` 和 `devices` 同批导入，并使用 8 MiB 的 WAL 负载预算。

```sh
cargo run --locked --example import_sqlite -- ./snapshot.db readings ./krylite-import 8388608 --table devices
```

示例单独提供 1 MiB 的记录缓冲区。导入报错时，新建目录可能保留诊断或恢复所需的文件。遇到提交结果不确定时，应核对目标状态后再决定是否重试。

## 导出路径

`SqliteImageWriter` 从主键严格递增的行流生成 UTF-8 SQLite 数据库。写入端使用记录头、有限数量的页缓冲和每层 B-tree 的子页描述。普通字段从借用的值直接编码到输出页，连续溢出页合并写入，额外 I/O 缓冲最多 64 KiB。`export_sqlite` 使用同一写入端转换已提交的原生快照。

单个 BLOB 可以大于可用内存。调用 `SqliteRows::append_blob` 时，在对应的零基列下标放置 `Value::Null` 占位，再提供长度已知的 `ReadAt` 来源。该列必须是非主键列。来源按偏移顺序读取，每次最多一页。空来源生成空 BLOB。记录预算包含字段与记录头，超过上限时会在读取内容前返回 `Limit`。源读取或页写入失败后，构建器拒绝完成该镜像。

下例将一个 BLOB 写入主键为 `1` 的 `items` 表。调用方提供暂存目标和 BLOB 来源，记录预算包含 SQLite 记录头。

```rust
use krylite::{Affinity, Column, Schema, Value};
use krylite::sqlite::{ReadAt, SqliteImageWriter, WriteImage};

fn build_image(
    staging: &mut impl WriteImage,
    blob: &mut dyn ReadAt,
    max_record_bytes: usize,
) -> krylite::Result<()> {
    let schema = Schema::new(
        vec![Column::new("id", Affinity::Integer), Column::new("data", Affinity::Blob)],
        0,
    )?;
    let mut image = SqliteImageWriter::begin(staging, 4096, max_record_bytes)?;
    image.add_table("items", &schema, |rows| {
        rows.append_blob(1, &[Value::Null, Value::Null], 1, blob)
    })?;
    image.finish()
}
```

构建器最后写入 `sqlite_schema`、数据库头和文件长度，再同步输出。有限内存的写入路径面向新 SQLite 镜像，原生事务引擎的表和索引驻留内存。

构建器会清空 `WriteImage` 目标。使用独立临时文件或 Flash 暂存区，待 `finish` 成功后由宿主原子发布。失败时丢弃暂存镜像。生成文件包含所声明的 rowid 表及其数据，可交由标准 SQLite 打开。

[SQLite 数据库文件格式](https://sqlite.ac.cn/fileformat.html) · [SQLite VACUUM INTO](https://sqlite.ac.cn/lang_vacuum.html)
