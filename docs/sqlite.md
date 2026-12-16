# SQLite 文件格式与交换契约

## 读取路径

`SqliteReader` 接受稳定的 SQLite format 3 主文件。页大小为 512 到 65,536 字节之间的二次幂。支持 rowid B-tree 的内部页、叶页、溢出链、有符号 rowid 和记录序列类型。SQLite 表的 `INTEGER PRIMARY KEY` 在记录中通常是 NULL，SQL 执行层将它恢复为 B-tree 的 rowid，并恢复 `REAL` 亲和列在 SQLite 文件中使用紧凑整数编码的值。

`ReadAt` 可映射本地文件、Flash 或由 WASM 宿主提供的随机访问区域。至少提供一页缓冲区。提供两页时，两页均可缓存。提供三页及以上时，额外一页供溢出链使用，避免逐条大记录驱逐热 B-tree 页，其余最多 16 页用于缓存。原始扫描与点查复用调用方的记录缓冲区。记录超过预算时返回 `BufferTooSmall` 及所需容量。流式 SQL 只保留当前输出行及用于过滤的值，单行数据仍受记录预算约束。

页号、页面布局、可变长度整数、子节点键域、遍历深度和溢出链边界均接受校验。扫描验证其实际访问的路径。整库完整性校验应使用 SQLite `PRAGMA integrity_check`，其检查范围还包括空闲页、索引和全库页面归属关系。

输入应由 SQLite `VACUUM INTO`、备份流程或等效的原子镜像机制生成。直接复制在线 SQLite 数据库的单个主文件可能遗漏尚在 WAL 或回滚日志中的状态。读取器要求回滚格式文件头，遇到 WAL 格式文件头返回 `Unsupported`。原始记录扫描适用于有 rowid 的表，索引 B-tree 与 `WITHOUT ROWID` 表返回 `Unsupported`。

## 导入原生数据库

`sqlite::import_sqlite_table` 将一个兼容的 SQLite rowid 表导入一个全新原生表。源表需要能用 Krylite 的 `CREATE TABLE` 子集表达，并有单列 `INTEGER PRIMARY KEY`。调用方提供稳定的源镜像和记录缓冲区。整个表作为一笔原生事务提交。导入逐行核算 WAL 空间，触及配置上限时停止，宿主仍需为写集和记录缓冲提供内存。源表读取失败或目标已存在时，现有原生数据保持原样。遇到 `Indeterminate` 时，应重开原生库核对提交结果。

该接口迁移受支持的列声明和行。二级索引、触发器、视图及外部约束需要在迁移前单独评估。对于在线 SQLite 或 Turso 数据，先用源端支持的快照或导出流程生成已提交的、回滚格式的 SQLite 主文件。

从源码目录运行单表导入示例。第三个参数须为尚不存在的目标目录。示例逐页读取源文件，并在导入后生成检查点，再重开核对提交序号、完整性根和行数。

```sh
cargo run --locked --example import_sqlite -- ./snapshot.db readings ./krylite-import
```

可追加第四个参数，指定编码事务的字节上限，默认 262,144 字节，最大 67,108,864 字节。示例单独提供 1 MiB 的记录缓冲区。导入报错时，新建目录可能保留诊断或恢复所需的文件。遇到提交结果不确定时，应核对目标状态后再决定是否重试。

## 导出路径

`SqliteImageWriter` 从主键递增的行流生成普通 UTF-8 SQLite 数据库。写入端使用一条编码记录、固定数量的当前页以及每个 B-tree 层级的有限子页描述，数据集无需驻留内存。`export_sqlite` 复用同一写入端，将已提交 Krylite 快照转换为 SQLite 文件。写入端按主键顺序写叶页，通过分层归并构建内部页，必要时将大记录写成溢出链。最后写入 `sqlite_schema`、数据库头和文件长度，再同步输出。

导出以 `WriteImage` 为边界，清空目标后写入内容。生产部署可以将 `WriteImage` 绑定到独立临时文件或 Flash 暂存区，在同步成功后由宿主原子发布。导出出错时，目标可能包含部分镜像。格式中只包含 Krylite 快照已有的表和数据。数据库交由 SQLite 后，可以用 SQLite 继续读写。

[SQLite 数据库文件格式](https://sqlite.ac.cn/fileformat.html) · [SQLite VACUUM INTO](https://sqlite.ac.cn/lang_vacuum.html)
