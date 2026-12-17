# SQLite 文件格式与交换契约

Krylite 通过 `ReadAt` 与 `WriteImage` 读取、导入、生成和更新 SQLite 文件。0.1.3 开发版支持在 WAL 模式的 rowid 和 `WITHOUT ROWID` 表上执行部分 SQL。默认核心使用 `no_std + alloc`，共享索引接口 `WalIndex` 由宿主实现。可选的 `windows-wal` 和 `unix-wal` 适配器使用标准库和操作系统文件锁。SQLite 和 Turso 仅用于独立验证与基准。[发布状态](release.md)

## 独立文件互操作验证

Krylite 的 Rust 示例用 `SqliteImageWriter` 生成含 `readings` 表的镜像。独立的 `sqlite3` CLI 为 `client` 列添加唯一索引，以供各语言 SQLite 客户端执行 UPSERT。客户端关闭连接后，SQLite CLI 可运行整库 `PRAGMA integrity_check`，Krylite 再使用 `SqliteReader` 核对镜像中的行。库的写入接口生成新镜像，事务更新由示例的各个 SQLite 客户端执行。

## 读取路径

`SqliteReader` 接受稳定的 SQLite format 3 主文件。页大小为 512 到 65,536 字节之间的二次幂。支持 rowid B-tree 的内部页、叶页、溢出链、有符号 rowid 和记录序列类型。SQLite 表的 `INTEGER PRIMARY KEY` 在记录中通常是 NULL，SQL 执行层将它恢复为 B-tree 的 rowid，并恢复 `REAL` 亲和列在 SQLite 文件中使用紧凑整数编码的值。

`ReadAt` 可映射本地文件、Flash 或由 WASM 宿主提供的随机访问区域。至少提供一页缓冲区。提供两页时，两页均可缓存。三页及以上时预留一页供溢出链使用。小缓存用最多 16 个 LRU 槽。能容纳更多槽且数据库超过 16 页时，缓存按页号直接映射，每槽额外使用 21 字节存放页号、校验标记和键域。`cache_pages()` 返回可用槽数。页和标签均保存在调用方提供的缓冲区内。原始点查与扫描复用记录缓冲，超出容量时返回 `BufferTooSmall` 及所需容量。

页号、页面布局、可变长度整数、子节点键域、遍历深度和溢出链边界均接受校验。页缓存保留已校验的键序和首尾键，重复访问仍会核对父节点指定的键域。仅依赖 rowid 或其主键别名的查询可直接消费键，省去记录解码与溢出页读取。需要非主键投影或过滤时，仍按访问路径校验记录。整库完整性校验应使用 SQLite `PRAGMA integrity_check`，其检查范围还包括空闲页、索引和全库页面归属关系。

输入可通过源端的 `VACUUM INTO`、备份流程或等效的原子镜像机制生成。直接复制在线 SQLite 数据库的单个主文件可能遗漏尚在 WAL 或回滚日志中的状态。`SqliteReader::open` 需要回滚格式文件头。WAL 文件对请使用快照入口。`scan` 和 `get` 面向 rowid 表。`scan_index` 按物理键序或逆序读取索引树的内部记录和叶记录。对于 `WITHOUT ROWID`，主键列在物理记录中排在前面，SQL 查询按声明顺序投影，不能引用隐式 rowid。

### 读取离线 WAL 快照

`WalSnapshot::open(main, wal, page_scratch, frame_index)` 叠加 SQLite 主文件和 WAL 中已提交的页。两个 `ReadAt` 输入必须来自同一次一致的离线快照，并在读取期间保持不变。调用方提供一页暂存区及 `WalFrame` 索引空间。截至最后一笔可见提交的每个 WAL 帧各占一个索引槽，包括同一页被重复写入的帧。长度为零的 WAL 表示日志缺失或已截断。

读取器验证 WAL 页大小、盐值和滚动校验和，在首个不完整或无效帧处结束扫描，仅暴露有效前缀中最后一笔提交的状态。直接通过 `ReadAt` 可读取原始页字节。调用 `WalSnapshot::into_reader` 后，`SqliteReader` 可使用页缓冲和记录缓冲读取支持的表，适配器只在读取时调整页首的日志模式和逻辑页数。此流程不修改源文件，也不参与在线锁、检查点或写事务。[SQLite WAL 格式](https://www.sqlite.org/fileformat2.html#wal_file_format)

## 页式 SQL 写入

`SqliteWriteBatch::begin` 接受排他持有的主库与 WAL，校验已有提交并建立页索引。已有 WAL 可继续追加。`execute` 接受预编译的 `INSERT`、`UPDATE` 或 `DELETE`，返回匹配行数。`reader` 可在提交前读取本批修改。每个脏页在提交时最多追加一帧。丢弃批次不会写入文件。任何 `execute` 或 `patch_blob` 错误都会使整个批次失效，此时 `commit` 返回 `Poisoned`。若提交返回 `Indeterminate`，先保留文件对并恢复核对，避免重复应用。

下面的函数假设已存在 `items(id INTEGER PRIMARY KEY, tick INTEGER, payload BLOB)`。主库和 WAL 必须满足下文的排他访问与持久性约定。`salt` 由宿主为新 WAL 提供，每代使用新鲜、不可预测的两个 32 位整数。

```rust
use krylite::{Statement, Value};
use krylite::sqlite::{ReadAt, SqliteWriteBatch, WalFrame, WriteImage};

fn update_tick(
    main: &mut impl ReadAt,
    wal: &mut (impl ReadAt + WriteImage),
    frames: &mut [WalFrame],
    salt: [u32; 2],
) -> krylite::Result<u64> {
    let update = Statement::prepare("UPDATE items SET tick=? WHERE id=?")?;
    let mut tx = SqliteWriteBatch::begin(main, wal, frames, salt, 64)?;
    let count = tx.execute(&update, &[Value::Integer(10001), Value::Integer(1)], &mut [0; 4096])?;
    tx.commit()?;
    Ok(count)
}
```

- 文件须为 WAL 模式、UTF-8、schema format 4、无保留页尾空间。对仅有一个空目录页且尚未设置格式的 WAL 主库，首次建表会初始化格式和编码。首次执行检查整个目录。虚拟表、超出下述范围的表达式、触发器或索引会阻止写入。视图可保留，不能直接修改。
- 支持 `auto_vacuum=NONE`、`FULL` 和 `INCREMENTAL`。页移动同时更新父页、指针映射和溢出链。FULL 提交前回收所有空闲页。INCREMENTAL 默认保留空闲链，`tx.incremental_vacuum(n)` 最多回收 n 个空闲页，传 0 则全部回收。返回数不含一并移除的指针映射页。逻辑文件缩小在检查点后才反映到主文件。
- 支持显式 `INTEGER PRIMARY KEY` 或隐式 rowid，含主键改写、按列插入、绑定参数、多行 `VALUES`、`DEFAULT VALUES` 和 `AND` 组合的简单过滤。普通 rowid 从当前最大键递增，达到 `i64::MAX` 时返回 `Limit`，尚未实现 SQLite 随机选取空闲键的回退路径。
- `INTEGER PRIMARY KEY AUTOINCREMENT` 在同一事务维护 `sqlite_sequence`。自动分配同时考虑当前最大键和历史高水位。删除记录不降低高水位，忽略冲突或转为更新也可能消耗序号。嵌套触发器共享本语句的序列状态。重复的同名序列行、非整数高水位或非标准序列表结构会导致拒绝写入。
- `STRICT` 表检查赋值经过亲和转换后的存储类型，`ANY` 保留原始类型。例如文本 `'0005'` 在严格 `ANY` 列中仍为文本。`INT PRIMARY KEY` 使用独立索引，只有符合 SQLite 别名规则的 `INTEGER PRIMARY KEY` 才映射到 rowid。
- `WITHOUT ROWID` 使用非空主键和索引树，支持复合主键和升降序。二级索引补齐缺少的主键列。UTF-8 下完整主键的等值过滤可按物理键序二分查找，直接命中内部页或叶页。普通删除和不改主键的更新分批处理，每批最多 64 行，累计编码大小达到记录缓冲长度时可提前结束。树重排后按上一批的末键重新定位，删除后从该键的插入位置继续。修改主键、触发器、级联或非默认冲突策略可能需要保存全部匹配键。回填索引可能保留整批记录。这类表不支持局部 BLOB 修补。
- 支持 BINARY 排序的列索引、复合升降序、`UNIQUE`、`NOT NULL`、字面量 `DEFAULT` 及单个比较或空值判断组成的 `CHECK`。唯一索引允许多个 NULL。索引表达式支持文本的 ASCII `lower`、`upper`，文本或 BLOB 的 `length`，整数或实数的 `abs`。部分索引支持 `AND` 连接的简单条件。
- `VIRTUAL` 和 `STORED` 生成列表达式支持常量、列引用、括号和二元 `+`、`-`、`*`、`/`，以及对单列使用 `abs`、`length`、`lower`、`upper`。算术最多 64 个表达式节点和 64 层嵌套，整数溢出时转为 REAL，除零返回 NULL。可引用多个普通列或生成列，按依赖顺序求值，拒绝循环、直接赋值、生成列主键和生成列默认值。省略插入列清单时只给普通列传值。虚拟列不占记录字段，存储列随写入重算。生成列查询可能解码整行。表达式索引和普通 UPDATE 的表达式范围见各自小节。
- 外键可引用复合主键或完整的普通唯一键，允许引用列顺序和索引物理顺序不同。支持 `NO ACTION`、`RESTRICT`、`CASCADE`、`SET NULL` 和 `SET DEFAULT`。即时外键在语句结束时验证，`DEFERRABLE INITIALLY DEFERRED` 在提交前验证。对受影响的键去重后按 rowid 或唯一索引查找父行。父键缺失时仍需检查子表最终状态，级联也可能扫描子表。
- `BEFORE` 支持静态消息的 `RAISE(ABORT,...)`，可以用 `WHEN`、`WHERE` 或 `CASE WHEN` 限定。`AFTER INSERT/UPDATE/DELETE` 可对同表或其他表依次执行单行 `INSERT ... VALUES`、`UPDATE`、`DELETE`。支持 `OLD`、`NEW`、目标行列、字面量、比较、`IS [NOT]`、括号、`AND` 和 `OR`。`UPDATE OF` 按赋值列表中的声明列名匹配，相同值也能触发。
- 有副作用的多行操作先固定目标键，再逐行重读。级联先于该行的 AFTER 触发器。按 `recursive_triggers=OFF` 抑制同一活动触发器重入。每条语句最多 16,384 个事件、32 层。尚不支持任意 BEFORE 主体、其他 RAISE 策略或完整的嵌套冲突策略传播。
- `frames` 需要覆盖截至最后提交的每一个帧，空 WAL 可传 `&mut []`。末参数是非零脏页上限，超限返回 `Limit`。批次还会从不可变快照缓存最多 4 个分支页，缓存页数也不超过该上限。紧凑的 rowid 表和索引叶页可直接移动本地记录和单元指针。紧凑内部页按需解码，rowid 分隔键相等时继续下探左侧子树，索引键相等时直接命中记录。分裂、合并、碎片或溢出记录需要完整处理。记录缓冲通常须能容纳单条目录记录、所访问的表记录和索引键。目录、树路径、外键检查、行副本和索引临时空间还使用堆内存，脏页上限只约束待提交页。
- 单键、单列更新在没有额外过滤、表上无触发器和生成列且目标不参与索引、外键或 CHECK 时，可以直接替换叶页中的字段。记录头和字段须完整位于叶页且序列类型保持不变。这样无需读取同行其余溢出页，记录缓冲只需容纳目录记录。条件不满足时按完整行处理。等长记录会比较每一页，仅暂存内容有变化的页。[三引擎实测](benchmarks.md#013-开发版的局部字段更新)
- `patch_blob(target, offset, source, schema_buffer)` 将独立稳定来源的全部字节写到 BLOB 内指定的零基偏移。保留长度，校验溢出链，按页比较。其他列可以有索引。表上有触发器或生成列、目标列受索引、外键或 CHECK 约束，或需要改变长度时，请使用 SQL。120,000 字节 BLOB 在两个不同页各修改一个字节的测试只追加两帧，原样覆盖不产生脏页。

### 顶层 UPDATE 赋值

原生事务和 SQLite 页事务的顶层 `UPDATE … SET` 支持字面量、绑定参数、源列与可用的 rowid 别名、括号、一元正负号及 `+`、`-`、`*`、`/`。例如 `UPDATE counters SET previous = total, total = total + ? WHERE id = ?` 中两个赋值均读取更新前的行。每项表达式最多 64 个节点和 64 层嵌套。整数算术溢出时转为 REAL，除零返回 NULL。函数调用、比较、CASE 和子查询仍不属于赋值表达式范围。触发器和 UPSERT 的赋值由其各自的语法限定。

固定值单列点更新仍可使用叶页原地字段替换。引用源列的算术赋值需要先读取行。多行改键在写入前记录原有目标键，避免扫描进入本语句新生成的键。

### 写入冲突与 UPSERT

`INSERT` 和 `UPDATE` 支持 `OR ABORT`、`OR IGNORE` 和 `OR REPLACE`。插入还可写成 `REPLACE INTO`，或在 `VALUES` 后使用多条 `ON CONFLICT`。每个输入行只执行第一个命中的分支。无目标分支只能放在末尾。目标可以是主键、完整唯一键或受支持的唯一表达式索引。部分索引目标的条件须与索引声明中的简单比较按顺序匹配。原生表只支持主键冲突，整条改键语句成功后才向事务发布修改。

`DO NOTHING` 和条件不成立的 `DO UPDATE ... WHERE` 不计入变更数。`SET` 可以使用字面量、参数、当前行或 `excluded` 列，所有赋值读取同一份旧行。`WHERE` 支持 `AND` 连接的比较和 `IS [NOT]`。例如按版本号保留较新内容可写为 `INSERT INTO notes(id,rev,body) VALUES(?,?,?) ON CONFLICT(id) DO UPDATE SET rev=excluded.rev,body=excluded.body WHERE excluded.rev>notes.rev`。

更新时排除当前行自身的唯一键。被 `IGNORE` 跳过的行不计入变更数，也不执行 AFTER 触发器。STRICT 类型和外键错误仍会中止批次。外层 `IGNORE` 和 `REPLACE` 传给受支持的触发器插入与更新，外键动作独立检查约束。

普通表先检查 rowid，再按目录逆序检查唯一索引。`WITHOUT ROWID` 主键按声明位置参与索引检查。无目标 `DO UPDATE` 选取首个冲突。`REPLACE` 隐式删除会执行外键动作，跳过父表 DELETE 触发器，每次删除后重新查找下一项冲突。若级联改写或删除了当前正在更新的源行，批次会拒绝继续。尚不支持 `OR FAIL` 和 `OR ROLLBACK`。页式批次任一语句出错后无法提交此前的语句。

### 事务内修改表结构

`execute_ddl` 每次接收一条语句，支持 `CREATE TABLE`、`CREATE [UNIQUE] INDEX`、`CREATE TRIGGER`、对应的 `DROP` 和 `ALTER TABLE` 的 `ADD COLUMN`、`RENAME TO`、`RENAME COLUMN`、`DROP COLUMN`。创建索引会回填已有行。重命名按 `legacy_alter_table=OFF` 处理，同步维护受支持的索引、外键、生成列、触发器和序列表引用。自动清理库中如需移动根页，会在同一事务更新 `sqlite_schema`。目录变更后重新绑定依赖。

增列支持部分普通列和可空虚拟列。删除物理列会重写记录，保留旧记录尾部缺列与显式 NULL 的区别。两种表都按主键分批改写，每批最多 64 条，加入一条记录后累计编码字节数达到记录缓冲长度也会结束该批。因此最后一条可使批次超过该长度，事务脏页和定位键另占内存。删除仍被引用的列、有视图时改名或删列、存在待验证延迟外键时变更目录、视图 DDL 和无法安全解析的依赖会被拒绝。新建表的声明类型按亲和性规范化，不能保证原始建表文本逐字保留。

```rust
use krylite::sqlite::{ReadAt, SqliteWriteBatch, WriteImage};

fn create_labels<M: ReadAt, W: ReadAt + WriteImage>(
    tx: &mut SqliteWriteBatch<'_, M, W>,
) -> krylite::Result<()> {
    let mut record = [0; 4096];
    tx.execute_ddl("CREATE TABLE labels(group_id INT, name TEXT, PRIMARY KEY(group_id,name)) WITHOUT ROWID", &mut record)?;
    tx.execute_ddl("CREATE UNIQUE INDEX folded ON labels(group_id,lower(name))", &mut record)
}

fn reclaim_pages<M: ReadAt, W: ReadAt + WriteImage>(
    tx: &mut SqliteWriteBatch<'_, M, W>,
) -> krylite::Result<u32> {
    tx.incremental_vacuum(16)
}
```

### 聚合与窗口

可对单表、多表连接或经相关子查询筛选的结果分组和计算窗口。连接执行器将投影行直接交给聚合计划。例如 `SELECT t.id, COUNT(p.id) AS n FROM teams t LEFT JOIN people p ON p.team=t.id AND p.active=1 GROUP BY t.id ORDER BY t.id` 会保留没有活跃成员的团队，并返回计数 0。

原生表与 SQLite 镜像可使用 `COUNT`、`SUM`、`TOTAL`、`AVG`、`MIN`、`MAX`，支持聚合参数 `DISTINCT`、`GROUP BY`、`HAVING`、别名、排序和分页。`COUNT(*)` 统计所有行，其他聚合跳过 NULL。空输入的 `COUNT` 返回 0，`TOTAL` 返回 0.0，其他聚合返回 NULL。整数 `SUM` 溢出可返回 `InvalidValue`。

窗口支持 `ROW_NUMBER`、`RANK`、`DENSE_RANK` 和上述聚合。聚合窗口的默认帧累计到当前排序键的最后一个并列行。`ROWS` 以行计数，`GROUPS` 以并列组计数，两者支持非负整数的 `PRECEDING` 和 `FOLLOWING` 偏移。带数字偏移的 `RANGE` 要求单一排序项，支持有限非负数、升降序与 NULL 排序。偏移可以是字面量或参数。可精确表示为 64 位整数的两个排序键按整数距离比较，避免大键转为 REAL 时改变帧边界。支持 `EXCLUDE NO OTHERS`、`CURRENT ROW`、`GROUP` 和 `TIES`。在浮点舍入使边界跨入后续整数并列组等无法保证结果一致的情况下，返回 `Unsupported`。

滑动 `SUM`、`TOTAL` 和 `AVG` 维护当前帧的整数和及补偿浮点和。浮点值离开后，仅含整数的 `SUM` 恢复精确的 64 位整数结果。移除导致非有限累加状态的帧成员时，会重算当前帧。分组键、去重集合、窗口分区和排序结果可能占用随输入增长的堆空间。显式 `EXCLUDE` 会重新聚合保留的帧成员，宽帧可能需要平方级工作量。计算式偏移和任意未分组裸列仍有限制。

### 多表连接和子查询

`Statement` 可在原生快照、原生事务和 SQLite 镜像上执行 `INNER`、`LEFT`、`RIGHT`、`FULL` 和 `CROSS JOIN`。连接条件可用 `ON`、`USING` 或 `NATURAL`。外连接以 ON 是否匹配决定给哪侧补 NULL，随后应用 WHERE。`USING` 和 `NATURAL` 合并未限定的同名列。FULL JOIN 的合并列取首个非 NULL 值，比较使用最左来源列的亲和性。部分旧版 SQLite 对该合并列使用无亲和性比较。`SELECT *` 只保留一份合并列，限定列和 `table.*` 仍可读取各表的原始列。隐式 rowid 可显式查询，参与合并的列须为声明列。

`ON` 与 `WHERE` 支持用 `AND`、`OR` 和括号组合列比较、字面量或参数比较、`IS [NOT] NULL`、`[NOT] IN` 列表，以及 `[NOT] IN` 和 `[NOT] EXISTS` 的嵌套与相关子查询。`ON` 只能引用当前及已引入的表或外层作用域。整条查询最多引用 64 个表，布尔括号和子查询合计最多嵌套 16 层。

支持别名、限定列名、排序和分页。普通 ON 连接直接按表结构绑定列，USING 和 NATURAL 维护合并列映射。简单双表等值内连接和左连接可按右侧 rowid 探测，保留左侧扫描位置并复用记录缓冲和页缓存。多条件连接可先按等值键缩小候选集。没有可用等值键时可能遍历两侧行的全部组合。RIGHT 和 FULL JOIN 会记录右侧各候选行是否匹配。多表输入、排序和子查询结果可能物化到堆。

### 共享 WAL 与在线访问

默认 `no_std + alloc` 核心提供 `snapshot_with_index` 和 `write_with_index`。宿主需要实现 `WalIndex`，提供已初始化的 SQLite 共享索引、对齐的本机字节序 16/32 位原子读写和跨进程全屏障。`prepare` 成功后，映射须保持可用，后续内存访问必须成功。写入会在持久提交前完成映射扩展和哈希槽规划，提交后依次发布帧映射和两份索引头。

宿主负责核对文件身份、排除热回滚日志和替换文件，并持有主库 SHARED 锁及共享 DMS、CKPT、RECOVER 锁。读快照采样时持有共享 WRITE 锁并锁住非零读槽，返回后可释放 WRITE，保留其余保护至快照释放。写事务全程持有排他 WRITE 锁。裸机使用者应提供等效互斥和持久化保证。单独实现 `ReadAt`、`WriteImage` 无法协调在线连接。

标准库宿主可选 `windows-wal` 对应 `sqlite::windows` 或 `unix-wal` 对应 `sqlite::unix`。两个模块均提供下面的三个入口。使用同一稳定路径和可信目录，排除链接别名、网络文件系统、自定义锁协议和并发替换。冲突返回 `Busy`。在线读取要求 `-shm` 可写。

Linux 和 macOS 适配器要求受支持的 64 位 ABI、可写主库、映射一致的本地文件系统，以及能和 SQLite `unix` VFS 的 POSIX 锁互操作的 OFD 锁。SQLite 必须位于独立进程，同一进程关闭该文件的任意描述符都可能释放传统 POSIX 锁。不要在 `fork` 后继续使用继承的保护对象。平台缺少兼容锁时会拒绝访问。Windows 使用标准 `win32` VFS。

- `windows::ReadGuard::open` 和 `snapshot` 固定已发布帧边界。活跃 WAL 上 SQLite 可继续追加，旧读事务仍看到原快照。读保护期间推迟检查点，请及时释放。无活跃连接时使用排他读取，阻止其他连接打开。
- `windows::write_online` 需要已有连接维护的有效 `-shm` 和匹配的 WAL。它获取单写者锁，与已有读者共存，校验 WAL、双份共享索引头、页号和哈希槽。成功同步提交帧后发布新帧映射和双份索引头。回调返回错误则放弃修改。遇到未初始化的共享索引、写者竞争或重置后仍残留旧帧的零帧 WAL 时可能返回 `Busy`。可由 SQLite 先完成恢复或截断。进程在同步和发布之间中断时应先核对恢复结果。
- `windows::ExclusiveGuard::open` 适合无活动连接时使用。`files()` 提供主库和 WAL 借用，支持上述批次与离线检查点。它持有主文件排他锁并清理旧共享索引。切换模式前先释放保护对象。

```rust
#[cfg(all(windows, feature = "windows-wal"))]
fn update_live(path: &std::path::Path, salt: [u32; 2]) -> krylite::Result<u64> {
    use krylite::{Statement, Value};
    use krylite::sqlite::{WalFrame, windows::write_online};
    let update = Statement::prepare("UPDATE items SET tick=? WHERE id=1")?;
    let mut frames = vec![WalFrame::default(); 4096];
    write_online(path, &mut frames, salt, 64, |tx| {
        tx.execute(&update, &[Value::Integer(10001)], &mut [0; 4096])
    })
}
```

### 离线 SQLite 页事务与检查点

`WalTransaction` 在既有 WAL 模式数据库的 `-wal` 文件中追加原生 SQLite 页帧。调用方提供完整页数据以及更新后的逻辑页数，并负责维持 B-tree、空闲页、索引和 schema 的一致性。事务只需一页扫描缓冲区，待写页逐帧落盘。`commit` 先同步帧数据，再写入并同步最终提交标记。标记写入或同步失败时，以 `Indeterminate` 返回，调用方应先恢复并核对提交结果再决定是否重试。

`checkpoint_sqlite_wal` 扫描校验和有效的 WAL 前缀，按顺序将截至末次提交的页帧回写主库，跳过最终逻辑大小之外的页。它只需一页缓冲区，无需为整个 WAL 建内存索引。顺序为先同步 WAL、再同步主库、最后清空并同步 WAL。期间报错时，使用同一组文件重新执行检查点；此前主文件仍需和 WAL 一起解释。

`checkpoint_sqlite_wal_indexed` 在索引非空时只回写每个保留页的最终版本，页 1 最后写入。每帧一槽时可原地排序，小索引会逆向分段重读帧头，最坏读取成本为二次方。空索引退回顺序回放。测试中 256 个 512 字节帧覆盖 4 页时，主库写入从 131,072 字节降至 2,048 字节，减少 98.44%。该比例只衡量该用例的主库写入量。

离线入口要求对主库与 WAL 持有排他访问，关闭其他连接，并在交回 SQLite 前确保 `-shm` 索引由 SQLite 重建。新建 WAL 时，适配器负责发布正确的 sidecar 路径及所需目录同步。适配器还须保证同步后的前缀和文件长度变更的持久性。[SQLite WAL 文件与锁格式](https://www.sqlite.org/walformat.html)

### 固定长度 BLOB 原地更新

`overwrite_blob` 通过 `BlobTarget { table, rowid, column }` 定位已有 BLOB。替换源通过 `ReadAt` 提供，长度必须等于原 BLOB。实现跨页读取替换内容，保留记录头及溢出页布局，并提交 SQLite WAL。调用一次使用一页 I/O 缓冲和调用方提供的 schema 记录缓冲，不会将整条 BLOB 载入内存。

`overwrite_blob` 面向简单列声明的普通 rowid 表，适用于整段流式覆盖和严格内存预算。已有提交时先执行检查点。包含索引、触发器、视图、虚拟表、自动清理布局或保留页字节的数据库会被拒绝。替换源读取失败时，未提交帧保持不可见，后续重试可清理该尾部。已有 WAL、局部补丁和变长更新可使用上文的页式事务。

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
