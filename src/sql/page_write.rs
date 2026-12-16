use alloc::{
    collections::{BTreeMap, BTreeSet},
    format,
};

use super::*;
use crate::sqlite::{BlobColumn, BlobTarget, Key, TextEncoding, encode_record, pager::Pager};

#[derive(Default)]
pub(super) struct RowLayout {
    pub(super) stored: usize,
    pub(super) defaults: Vec<(usize, Value)>,
    pub(super) without_rowid: bool,
    pub(super) order: Vec<usize>,
    pub(super) primary: Vec<(usize, bool)>,
    generated: Vec<generated::Generated>,
    read_encoding: Option<TextEncoding>,
}

fn compare_prefix(record: Record<'_>, fields: &[(&Value, bool)]) -> Result<Ordering> {
    let mut values = record.values();
    for &(right, desc) in fields {
        let left = values.next().ok_or(Error::Corrupt)??;
        let order = match (left, right) {
            (SqliteValue::Text(a, crate::sqlite::TextEncoding::Utf8), Value::Text(b)) => {
                a.cmp(b.as_bytes())
            }
            (SqliteValue::Blob(a), Value::Blob(b)) => a.cmp(b),
            _ => compare(&left.to_owned()?, right),
        };
        if !order.is_eq() {
            return Ok(if desc { order.reverse() } else { order });
        }
    }
    Ok(Ordering::Equal)
}

impl RowLayout {
    pub(super) fn has_generated(&self) -> bool {
        !self.generated.is_empty()
    }

    pub(super) fn decode(
        &self,
        schema: &Schema,
        key: i64,
        record: Record<'_>,
    ) -> Result<Vec<Value>> {
        let mut row = vec![Value::Null; schema.columns().len()];
        let pk = schema.primary_key();
        let mut seen = 0;
        for (slot, value) in record.values().enumerate() {
            if slot >= self.physical_len() {
                return Err(Error::Corrupt);
            }
            let index = self.order.get(slot).copied().unwrap_or(slot);
            seen = slot + 1;
            let value = value?;
            if index == pk && value != SqliteValue::Null {
                return Err(Error::Corrupt);
            }
            row[index] = match (schema.columns()[index].affinity, value) {
                (Affinity::Real, SqliteValue::Integer(n)) => Value::Real(n as f64),
                _ => value.to_owned()?,
            };
        }
        if self.slot(pk).is_some_and(|slot| seen <= slot)
            || self.without_rowid && seen < self.primary.len()
        {
            return Err(Error::Corrupt);
        }
        if seen < self.physical_len() {
            for (index, default) in &self.defaults {
                if self.slot(*index).is_some_and(|slot| slot >= seen) {
                    row[*index] = default.clone();
                }
            }
        }
        row[pk] = Value::Integer(key);
        self.compute(schema, &mut row, true)?;
        Ok(row)
    }

    pub(super) fn scan_primary<T>(
        &self,
        root: u32,
        reader: &mut SqliteReader<impl ReadAt, impl AsMut<[u8]>>,
        filters: &[Filter<'_>],
        reverse: bool,
        scratch: &mut [u8],
        mut visit: impl FnMut(Record<'_>) -> Result<ControlFlow<T>>,
    ) -> Result<ControlFlow<T>> {
        if filters.len() >= self.primary.len()
            && reader.encoding() == crate::sqlite::TextEncoding::Utf8
        {
            let fields: Option<Vec<_>> = self
                .primary
                .iter()
                .map(|&(i, desc)| {
                    filters
                        .iter()
                        .find(|f| f.column == i && f.op == Op::Eq)
                        .map(|f| (f.right.as_ref(), desc))
                })
                .collect();
            if let Some(fields) = fields {
                if fields.iter().any(|(v, _)| **v == Value::Null) {
                    return Ok(ControlFlow::Continue(()));
                }
                return Ok(reader
                    .seek_index(
                        root,
                        scratch,
                        |record| compare_prefix(record, &fields),
                        &mut visit,
                    )?
                    .unwrap_or(ControlFlow::Continue(())));
            }
        }
        reader.scan_index(root, reverse, scratch, visit)
    }
}

pub(super) struct ImageTable {
    pub(super) root: u32,
    pub(super) schema: Schema,
    pub(super) layout: RowLayout,
}

impl ImageTable {
    pub(super) fn scan<T, S: ReadAt, B: AsMut<[u8]>>(
        &self,
        reader: &mut SqliteReader<S, B>,
        keys: RangeInclusive<i64>,
        reverse: bool,
        record: &mut [u8],
        mut visit: impl FnMut(i64, Record<'_>) -> Result<ControlFlow<T>>,
    ) -> Result<ControlFlow<T>> {
        if self.layout.without_rowid {
            reader.scan_index(self.root, reverse, record, |row| visit(0, row))
        } else {
            reader.scan(self.root, keys, reverse, record, visit)
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum StrictType {
    Int,
    Integer,
    Real,
    Text,
    Blob,
    Any,
}

impl StrictType {
    pub(super) fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "INT" => Self::Int,
            "INTEGER" => Self::Integer,
            "REAL" => Self::Real,
            "TEXT" => Self::Text,
            "BLOB" => Self::Blob,
            "ANY" => Self::Any,
            _ => return None,
        })
    }

    fn accepts(self, value: &Value) -> bool {
        matches!(
            (self, value),
            (_, Value::Null)
                | (Self::Any, _)
                | (Self::Int | Self::Integer, Value::Integer(_))
                | (Self::Real, Value::Real(_))
                | (Self::Text, Value::Text(_))
                | (Self::Blob, Value::Blob(_))
        )
    }
}

#[derive(Default)]
pub(super) struct Rules {
    layout: RowLayout,
    strict: Vec<StrictType>,
    auto_increment: bool,
    not_null: Vec<usize>,
    unique: Vec<Vec<(String, bool)>>,
    primary_slot: Option<usize>,
    pub(super) columns_end: Option<usize>,
    descending_inline: bool,
    checks: Vec<Predicate>,
    foreign: Vec<Reference>,
    computed: Vec<generated::Definition>,
}

mod conflict;
mod ddl;
mod effects;
mod generated;
mod sequence;
use effects::{Link, Reference, References, Trigger};
use sequence::Sequence;

struct UniqueKey {
    root: u32,
    // Map physical key fields to the caller's column order. Empty for rowid.
    order: Vec<(usize, bool)>,
}

impl Table {
    fn unique_key(&self, columns: &[usize]) -> Option<UniqueKey> {
        if !self.schema.without_rowid && columns == [self.schema.primary_key()] {
            return Some(UniqueKey {
                root: self.root,
                order: Vec::new(),
            });
        }
        let bind = |root, physical: &[(usize, bool)]| {
            if physical.len() != columns.len() {
                return None;
            }
            let mut order = Vec::with_capacity(columns.len());
            for &(column, desc) in physical {
                let slot = columns.iter().enumerate().position(|(slot, &i)| {
                    i == column && !order.iter().any(|&(used, _)| used == slot)
                })?;
                order.push((slot, desc));
            }
            Some(UniqueKey { root, order })
        };
        if self.schema.without_rowid
            && let Some(key) = bind(self.root, &self.rules.layout.primary)
        {
            return Some(key);
        }
        self.indexes.iter().find_map(|index| {
            if !index.unique
                || !index.filters.is_empty()
                || index.columns.len() != columns.len()
                || index
                    .columns
                    .iter()
                    .any(|&(_, _, f)| f != Transform::Column)
            {
                return None;
            }
            let physical: Vec<_> = index
                .columns
                .iter()
                .map(|&(i, desc, _)| (i, desc))
                .collect();
            bind(index.root, &physical)
        })
    }
}

impl Rules {
    fn key_columns(parser: &mut Parser<'_>) -> Result<Vec<(String, bool)>> {
        parser.list(|p| {
            let name = p.ident()?;
            if p.word("COLLATE")? {
                p.expect_word("BINARY")?;
            }
            Ok((name, p.descending()?))
        })
    }

    pub(super) fn primary(
        &mut self,
        parser: &mut Parser<'_>,
        inline: Option<&str>,
    ) -> Result<String> {
        let names = if let Some(name) = inline {
            self.descending_inline = parser.descending()?;
            vec![(name.to_string(), self.descending_inline)]
        } else {
            Self::key_columns(parser)?
        };
        self.auto_increment = parser.word("AUTOINCREMENT")?;
        let first = names[0].0.clone();
        self.primary_slot = Some(self.unique.len());
        self.unique.push(names);
        Ok(first)
    }

    pub(super) fn resolve_primary(
        &mut self,
        parser: &mut Parser<'_>,
        columns: &mut [Column],
        integer: &[bool],
        strict_types: Vec<Option<StrictType>>,
    ) -> Result<Option<usize>> {
        loop {
            if parser.word("WITHOUT")? {
                parser.expect_word("ROWID")?;
                self.layout.without_rowid = true;
            } else if parser.word("STRICT")? {
                if self.strict.is_empty() {
                    for (column, kind) in columns.iter_mut().zip(&strict_types) {
                        let kind = kind.ok_or(Error::InvalidSchema)?;
                        // ANY in a STRICT table preserves the storage class, even for numeric text.
                        if kind == StrictType::Any {
                            column.affinity = Affinity::Blob;
                        }
                        self.strict.push(kind);
                    }
                }
            } else {
                break;
            }
            if !parser.mark(b',')? {
                break;
            }
            if !parser.is_word("WITHOUT") && !parser.is_word("STRICT") {
                return Err(parser.syntax());
            }
        }
        let Some(slot) = self.primary_slot else {
            return if self.layout.without_rowid {
                Err(Error::InvalidSchema)
            } else {
                Ok(None)
            };
        };
        for (name, desc) in &self.unique[slot] {
            let i = columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(name))
                .ok_or(Error::NoSuchColumn)?;
            if self.layout.primary.iter().any(|&(k, _)| k == i) {
                return Err(Error::Unsupported);
            }
            self.layout.primary.push((i, *desc));
        }
        if self.layout.without_rowid || !self.strict.is_empty() {
            self.not_null
                .extend(self.layout.primary.iter().map(|&(i, _)| i));
        }
        if self.layout.without_rowid {
            for &(i, _) in &self.layout.primary {
                self.layout.order.push(i);
            }
            for i in 0..columns.len() {
                if !self.layout.order.contains(&i) {
                    self.layout.order.push(i);
                }
            }
        } else if let &[(i, _)] = self.layout.primary.as_slice()
            && integer[i]
            && !self.descending_inline
        {
            self.unique.remove(slot);
            self.primary_slot = None;
            return Ok(Some(i));
        }
        Ok(None)
    }

    fn check(&mut self, parser: &mut Parser<'_>) -> Result<()> {
        parser.expect_mark(b'(')?;
        self.checks.push(parser.predicate()?);
        parser.expect_mark(b')')
    }

    pub(super) fn table_constraint(&mut self, parser: &mut Parser<'_>) -> Result<bool> {
        if parser.word("UNIQUE")? {
            parser.expect_mark(b'(')?;
            self.unique.push(Self::key_columns(parser)?);
            parser.expect_mark(b')')?;
        } else if parser.word("CHECK")? {
            self.check(parser)?;
        } else if parser.word("FOREIGN")? {
            parser.expect_word("KEY")?;
            parser.expect_mark(b'(')?;
            let child = parser.list(Parser::ident)?;
            parser.expect_mark(b')')?;
            parser.expect_word("REFERENCES")?;
            self.reference(parser, child)?;
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    pub(super) fn column_constraints(
        &mut self,
        parser: &mut Parser<'_>,
        name: &str,
        column: usize,
    ) -> Result<()> {
        loop {
            if parser.word("NOT")? {
                parser.expect_word("NULL")?;
                self.not_null.push(column);
            } else if parser.word("UNIQUE")? {
                self.unique.push(vec![(name.to_string(), false)]);
            } else if parser.word("CHECK")? {
                self.check(parser)?;
            } else if parser.word("REFERENCES")? {
                self.reference(parser, vec![name.to_string()])?;
            } else if parser.word("COLLATE")? {
                parser.expect_word("BINARY")?;
            } else if parser.word("DEFAULT")? {
                let wrapped = parser.mark(b'(')?;
                let Expr::Literal(value) = parser.expr()? else {
                    return Err(Error::Unsupported);
                };
                if wrapped {
                    parser.expect_mark(b')')?;
                }
                self.layout.defaults.push((column, value));
            } else if parser.is_word("GENERATED") || parser.is_word("AS") {
                self.computed
                    .push(generated::Definition::parse(parser, column)?);
            } else if !parser.word("NULL")? {
                return Ok(());
            }
        }
    }

    fn valid_types(&self, row: &[Value]) -> bool {
        self.strict
            .iter()
            .zip(row)
            .all(|(&kind, value)| kind.accepts(value))
    }

    fn validate(&self, schema: &Schema, row: &[Value]) -> Result<()> {
        if self.not_null.iter().any(|&i| row[i] == Value::Null) || !self.valid_types(row) {
            return Err(Error::Constraint);
        }
        for term in &self.checks {
            let column = column_index(schema, &term.column)?;
            let right = term.value.value(&[]);
            // CHECK accepts NULL. IS NULL and IS NOT NULL always produce a boolean.
            if !matches!(term.op, Op::IsNull | Op::IsNotNull)
                && (row[column] == Value::Null || *right == Value::Null)
            {
                continue;
            }
            let filter = Filter {
                column,
                op: term.op,
                right: comparison_value(schema.columns()[column].affinity, right),
            };
            if !filter.test(&row[column]) {
                return Err(Error::Constraint);
            }
        }
        Ok(())
    }
}

fn finish(mut parser: Parser<'_>) -> Result<()> {
    parser.mark(b';')?;
    if parser.parameters != 0 || parser.next != Token::End {
        return Err(Error::Unsupported);
    }
    Ok(())
}

fn schema_error(error: Error) -> Error {
    match error {
        Error::Syntax { .. } | Error::InvalidSchema | Error::NoSuchColumn => Error::Unsupported,
        other => other,
    }
}

fn declaration(sql: &str, name: &str) -> Result<(Schema, Rules)> {
    if sql.len() > MAX_SQL_BYTES {
        return Err(Error::Limit);
    }
    let mut parser = Parser::new(sql)?;
    parser.expect_word("CREATE")?;
    let mut rules = Rules::default();
    let mut declared = parser.parse_declaration(true, Some(&mut rules))?;
    finish(parser)?;
    if !declared.table.eq_ignore_ascii_case(name) {
        return Err(Error::Corrupt);
    }
    if rules.auto_increment && declared.primary_key.is_none() {
        return Err(Error::InvalidSchema);
    }
    rules.layout.stored = declared.columns.len();
    for (index, value) in &mut rules.layout.defaults {
        let affinity = declared.columns[*index].affinity;
        *value = affinity.apply(core::mem::replace(value, Value::Null));
        crate::model::check_value(value)?;
    }
    let key = if let Some(key) = declared.primary_key {
        key
    } else {
        let alias = ["rowid", "_rowid_", "oid"]
            .into_iter()
            .find(|alias| {
                !declared
                    .columns
                    .iter()
                    .any(|col| col.name.eq_ignore_ascii_case(alias))
            })
            .ok_or(Error::Unsupported)?;
        declared.columns.push(Column::new(alias, Affinity::Integer));
        rules.layout.stored
    };
    let mut schema = Schema::new(declared.columns, key)?;
    schema.without_rowid = rules.layout.without_rowid;
    rules.bind_generated(&schema)?;
    Ok((schema, rules))
}

pub(super) fn query_table<S: ReadAt, B: AsMut<[u8]>>(
    reader: &mut SqliteReader<S, B>,
    name: &str,
    record: &mut [u8],
) -> Result<ImageTable> {
    let table = reader.find_table(name, record)?.ok_or(Error::NoSuchTable)?;
    let (schema, mut rules) = declaration(&table.create_sql, name).map_err(schema_error)?;
    rules.layout.read_encoding = Some(reader.encoding());
    Ok(ImageTable {
        root: table.root_page,
        schema,
        layout: rules.layout,
    })
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Transform {
    Column,
    Lower,
    Upper,
    Length,
    Abs,
}

impl Transform {
    fn evaluate(self, value: &Value) -> Result<Cow<'_, Value>> {
        use Value::*;
        let result = match (self, value) {
            (Self::Column, _) | (_, Null) => return Ok(Cow::Borrowed(value)),
            (Self::Lower, Text(s)) => Text(s.to_ascii_lowercase()),
            (Self::Upper, Text(s)) => Text(s.to_ascii_uppercase()),
            (Self::Length, Text(s)) => Integer(s.chars().take_while(|&c| c != '\0').count() as i64),
            (Self::Length, Blob(b)) => Integer(b.len() as i64),
            (Self::Abs, Integer(n)) => Integer(n.checked_abs().ok_or(Error::InvalidValue)?),
            (Self::Abs, Real(n)) => Real(n.abs()),
            _ => return Err(Error::Unsupported),
        };
        Ok(Cow::Owned(result))
    }
}

struct Index {
    root: u32,
    columns: Vec<(usize, bool, Transform)>,
    unique: bool,
    filters: Vec<Predicate>,
}

impl Index {
    fn depends_on(&self, column: usize, name: &str) -> bool {
        self.columns.iter().any(|&(i, _, _)| i == column)
            || self
                .filters
                .iter()
                .any(|p| p.column.eq_ignore_ascii_case(name))
    }
}

struct Table {
    root: u32,
    sequence: Option<Sequence>,
    schema: Schema,
    stored: usize,
    rules: Rules,
    indexes: Vec<Index>,
    foreign_columns: Vec<usize>,
    actions: bool,
    triggers: Vec<Trigger>,
}

pub(crate) struct Catalog {
    tables: BTreeMap<String, Table>,
    links: Vec<Link>,
    deferred: BTreeMap<usize, Vec<Vec<Value>>>,
    record_budget: usize,
}

fn index_definition(
    sql: &str,
    name: &str,
    owner: &str,
    root: u32,
    schema: &Schema,
) -> Result<Index> {
    if sql.len() > MAX_SQL_BYTES {
        return Err(Error::Limit);
    }
    let mut parser = Parser::new(sql)?;
    parser.expect_word("CREATE")?;
    let unique = parser.word("UNIQUE")?;
    parser.expect_word("INDEX")?;
    if !parser.ident()?.eq_ignore_ascii_case(name) {
        return Err(Error::Corrupt);
    }
    parser.expect_word("ON")?;
    if !parser.ident()?.eq_ignore_ascii_case(owner) {
        return Err(Error::Corrupt);
    }
    parser.expect_mark(b'(')?;
    let columns = parser.list(|p| {
        let (transform, name) = Transform::parse(p)?;
        let column = schema.column(&name)?;
        if p.word("COLLATE")? {
            p.expect_word("BINARY")?;
        }
        let desc = p.word("DESC")?;
        if !desc {
            p.word("ASC")?;
        }
        Ok((column, desc, transform))
    })?;
    parser.expect_mark(b')')?;
    let filters = parser.filters()?;
    for filter in &filters {
        schema.column(&filter.column)?;
    }
    finish(parser)?;
    Ok(Index {
        root,
        columns,
        unique,
        filters,
    })
}

impl Catalog {
    pub(crate) fn blob_column(&self, target: BlobTarget<'_>) -> Result<BlobColumn> {
        let table = self
            .tables
            .get(table_name(target.table)?.as_ref())
            .ok_or(Error::NoSuchTable)?;
        let index = table.schema.column(target.column)?;
        let pk = table.schema.primary_key();
        if index == pk {
            return Err(Error::InvalidValue);
        }
        table.direct_column(index).ok_or(Error::Unsupported)
    }

    pub(crate) fn read<S: ReadAt>(pager: &mut Pager<S>, record: &mut [u8]) -> Result<Self> {
        let size = pager.size;
        let mut reader = SqliteReader::open_wal_main(&mut *pager, vec![0; size])?;
        let mut tables = BTreeMap::new();
        let mut indexes = Vec::new();
        let mut triggers = Vec::new();
        let mut roots = BTreeSet::new();
        let mut automatic = BTreeMap::new();
        let _ = reader.scan(1, i64::MIN..=i64::MAX, false, record, |_, record| {
            let mut fields = record.values();
            let mut next = || {
                fields
                    .next()
                    .ok_or(Error::Corrupt)?
                    .and_then(SqliteValue::to_owned)
            };
            let (
                Value::Text(kind),
                Value::Text(name),
                Value::Text(owner),
                Value::Integer(root),
                sql,
            ) = (next()?, next()?, next()?, next()?, next()?)
            else {
                return Err(Error::Corrupt);
            };
            if fields.next().is_some() {
                return Err(Error::Corrupt);
            }
            if kind == "view" && root == 0 {
                return Ok(ControlFlow::<()>::Continue(()));
            }
            if kind == "trigger" && root == 0 {
                let Value::Text(sql) = sql else {
                    return Err(Error::Corrupt);
                };
                triggers.push((owner.to_ascii_lowercase(), name, sql));
                return Ok(ControlFlow::Continue(()));
            }
            if !matches!(kind.as_str(), "table" | "index") || root == 0 {
                return Err(Error::Unsupported);
            }
            let root = u32::try_from(root).map_err(|_| Error::Corrupt)?;
            if !roots.insert(root) {
                return Err(Error::Corrupt);
            }
            if kind == "table" {
                let Value::Text(sql) = sql else {
                    return Err(Error::Corrupt);
                };
                if !name.eq_ignore_ascii_case(&owner) {
                    return Err(Error::Corrupt);
                }
                let (schema, rules) = declaration(&sql, &name).map_err(schema_error)?;
                let stored = rules.layout.stored;
                for (i, names) in rules.unique.iter().enumerate() {
                    if rules.layout.without_rowid && rules.primary_slot == Some(i) {
                        continue;
                    }
                    let columns = names
                        .iter()
                        .map(|(column, desc)| {
                            schema
                                .column(column)
                                .map(|id| (id, *desc, Transform::Column))
                        })
                        .collect::<Result<Vec<_>>>()?;
                    automatic.insert(
                        format!("sqlite_autoindex_{name}_{}", i + 1),
                        (name.clone(), columns),
                    );
                }
                if name.eq_ignore_ascii_case(sequence::NAME) && sql != sequence::SQL {
                    return Err(Error::Unsupported);
                }
                let table = Table {
                    root,
                    sequence: rules.auto_increment.then(|| Sequence {
                        root: 0,
                        name: name.clone(),
                    }),
                    schema,
                    stored,
                    rules,
                    indexes: Vec::new(),
                    foreign_columns: Vec::new(),
                    actions: false,
                    triggers: Vec::new(),
                };
                if tables.insert(name.to_ascii_lowercase(), table).is_some() {
                    return Err(Error::Corrupt);
                }
            } else {
                indexes.push((root, name, owner, sql));
            }
            Ok(ControlFlow::Continue(()))
        })?;
        if !roots.into_iter().all(|root| pager.valid(root)) {
            return Err(Error::Corrupt);
        }
        for (root, name, owner, sql) in indexes {
            let table = tables
                .get_mut(&owner.to_ascii_lowercase())
                .ok_or(Error::Corrupt)?;
            let index = match sql {
                Value::Text(sql) => index_definition(&sql, &name, &owner, root, &table.schema)
                    .map_err(schema_error)?,
                Value::Null => {
                    let (expected, columns) = automatic.remove(&name).ok_or(Error::Unsupported)?;
                    if !expected.eq_ignore_ascii_case(&owner) {
                        return Err(Error::Corrupt);
                    }
                    Index {
                        root,
                        columns,
                        unique: true,
                        filters: Vec::new(),
                    }
                }
                _ => return Err(Error::Corrupt),
            };
            table.indexes.push(index);
        }
        if !automatic.is_empty() {
            return Err(Error::Unsupported);
        }
        let root = tables.get(sequence::NAME).map(|table| table.root);
        for table in tables.values_mut() {
            if let Some(sequence) = &mut table.sequence {
                sequence.root = root.ok_or(Error::Corrupt)?;
            }
        }
        Self::bind(tables, triggers).map_err(schema_error)
    }
}

impl Table {
    fn direct_column(&self, index: usize) -> Option<BlobColumn> {
        let name = &self.schema.columns()[index].name;
        let pk = self.schema.primary_key();
        if index == pk
            || !self.rules.layout.generated.is_empty()
            || self.foreign_columns.contains(&index)
            || !self.triggers.is_empty()
            || self.indexes.iter().any(|idx| idx.depends_on(index, name))
            || self.rules.layout.without_rowid
            || self
                .rules
                .checks
                .iter()
                .any(|term| term.column.eq_ignore_ascii_case(name))
        {
            return None;
        }
        Some(BlobColumn {
            root: self.root,
            columns: self.stored,
            index,
            rowid_alias: (pk < self.stored).then_some(pk),
        })
    }

    fn decode(&self, key: i64, record: Record<'_>) -> Result<Vec<Value>> {
        self.rules.layout.decode(&self.schema, key, record)
    }

    fn resume_primary<T>(
        &self,
        reader: &mut SqliteReader<impl ReadAt, impl AsMut<[u8]>>,
        scratch: &mut [u8],
        key: &[Value],
        expect_present: bool,
        mut visit: impl FnMut(Record<'_>) -> Result<ControlFlow<T>>,
    ) -> Result<ControlFlow<T>> {
        let fields = self.key_fields(key)?;
        reader.scan_index_after(
            self.root,
            scratch,
            expect_present,
            |r| compare_prefix(r, &fields),
            |r| {
                if !compare_prefix(r, &fields)?.is_gt() {
                    return Err(Error::Corrupt);
                }
                visit(r)
            },
        )
    }

    fn indexed(&self, index: &Index, row: &[Value]) -> Result<bool> {
        for term in &index.filters {
            let i = self.schema.column(&term.column)?;
            let filter = Filter {
                column: i,
                op: term.op,
                right: comparison_value(self.schema.columns()[i].affinity, term.value.value(&[])),
            };
            if !filter.test(&row[i]) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn index_entry<S: ReadAt>(
        &self,
        pager: &mut Pager<S>,
        index: &Index,
        row: &[Value],
        insert: bool,
        limit: usize,
    ) -> Result<()> {
        if self.indexed(index, row)? {
            self.change_index_entry(pager, index, row, insert, limit)?;
        }
        Ok(())
    }

    fn change_index_entry<S: ReadAt>(
        &self,
        pager: &mut Pager<S>,
        index: &Index,
        row: &[Value],
        insert: bool,
        limit: usize,
    ) -> Result<()> {
        let values = index
            .columns
            .iter()
            .map(|&(i, _, transform)| transform.evaluate(&row[i]))
            .collect::<Result<Vec<_>>>()?;
        let mut fields: Vec<_> = values
            .iter()
            .zip(&index.columns)
            .map(|(value, &(_, desc, _))| (value.as_ref(), desc))
            .collect();
        let unique =
            insert && index.unique && !fields.iter().any(|(value, _)| **value == Value::Null);
        if self.schema.without_rowid {
            for &(i, desc) in &self.rules.layout.primary {
                if !index
                    .columns
                    .iter()
                    .any(|&(k, _, f)| k == i && f == Transform::Column)
                {
                    fields.push((&row[i], desc));
                }
            }
        } else {
            fields.push((&row[self.schema.primary_key()], false));
        }
        let data = insert
            .then(|| encode_record(fields.iter().map(|&(v, _)| v), limit))
            .transpose()?;
        pager.change(
            index.root,
            if unique && self.schema.without_rowid {
                Key::Prefix {
                    fields: &fields[..index.columns.len()],
                }
            } else {
                Key::Index {
                    fields: &fields,
                    unique,
                }
            },
            data,
            !insert,
            limit,
        )
    }

    fn write<S: ReadAt>(
        &self,
        pager: &mut Pager<S>,
        key: i64,
        previous: Option<(&[Value], usize)>,
        new: Option<&[Value]>,
        limit: usize,
    ) -> Result<()> {
        let old = previous.map(|(row, _)| row);
        if let Some(row) = new {
            self.rules.validate(&self.schema, row)?;
        }
        for index in &self.indexes {
            let partial = !index.filters.is_empty();
            let indexed_old = match old {
                Some(row) if partial && !self.indexed(index, row)? => None,
                row => row,
            };
            let indexed_new = match new {
                Some(row) if partial && !self.indexed(index, row)? => None,
                row => row,
            };
            if let (Some(old), Some(new)) = (indexed_old, indexed_new) {
                let unchanged = |i: usize| match (&old[i], &new[i]) {
                    (Value::Real(a), Value::Real(b)) if partial => a.to_bits() == b.to_bits(),
                    (a, b) => a == b,
                };
                // Keep expression validation for partial indexes that contain both rows.
                if index.columns.iter().all(|&(i, _, transform)| {
                    (!partial || transform == Transform::Column) && unchanged(i)
                }) && self.rules.layout.primary.iter().all(|&(i, _)| unchanged(i))
                    && (self.schema.without_rowid || unchanged(self.schema.primary_key()))
                {
                    continue;
                }
            }
            if let Some(row) = indexed_old {
                self.change_index_entry(pager, index, row, false, limit)?;
            }
            if let Some(row) = indexed_new {
                self.change_index_entry(pager, index, row, true, limit)?;
            }
        }
        if self.schema.without_rowid {
            let layout = &self.rules.layout;
            fn fields<'a>(layout: &RowLayout, row: &'a [Value]) -> Vec<(&'a Value, bool)> {
                layout
                    .primary
                    .iter()
                    .map(|&(i, desc)| (&row[i], desc))
                    .collect()
            }
            if let Some(row) = old {
                pager.change(
                    self.root,
                    Key::Prefix {
                        fields: &fields(layout, row),
                    },
                    None,
                    true,
                    limit,
                )?;
            }
            if let Some(row) = new {
                let data = encode_record(layout.order.iter().map(|&i| &row[i]), limit)?;
                pager.change(
                    self.root,
                    Key::Prefix {
                        fields: &fields(layout, row),
                    },
                    Some(data),
                    false,
                    limit,
                )?;
            }
            return Ok(());
        }
        let data = new
            .map(|row| {
                encode_record(
                    (0..self.rules.layout.physical_len()).map(|slot| {
                        let i = self.rules.layout.order.get(slot).copied().unwrap_or(slot);
                        if i == self.schema.primary_key() {
                            &Value::Null
                        } else {
                            &row[i]
                        }
                    }),
                    limit,
                )
            })
            .transpose()?;
        if let (Some((_, len)), Some(bytes)) = (previous, &data)
            && len == bytes.len()
        {
            return pager.patch_record(self.root, key, bytes);
        }
        pager.change(self.root, Key::Row(key), data, old.is_some(), limit)
    }

    fn empty_row(&self) -> Vec<Value> {
        let mut row = vec![Value::Null; self.schema.columns().len()];
        for (index, default) in &self.rules.layout.defaults {
            if *index != self.schema.primary_key() {
                row[*index] = default.clone();
            }
        }
        row
    }

    fn insert<S: ReadAt>(
        &self,
        pager: &mut Pager<S>,
        mut row: Vec<Value>,
        plan: &conflict::Plan<'_>,
        scratch: &mut [u8],
        refs: &mut References,
    ) -> Result<bool> {
        let pk = self.schema.primary_key();
        let automatic = !self.schema.without_rowid && row[pk] == Value::Null;
        let size = pager.size;
        // An explicit key with the default conflict policy needs no preliminary
        // read. Pager::change enforces uniqueness during the actual insertion.
        let mut reader =
            (automatic || self.sequence.is_some() || !matches!(plan, conflict::Plan::Abort))
                .then(|| SqliteReader::open_wal_main(&mut *pager, vec![0; size]))
                .transpose()?;
        // Nested trigger steps share the statement's high-water marks. A DDL
        // operation always creates a fresh binding before the next statement.
        let sequence = if let Some(seq) = &self.sequence {
            let slot = match refs.sequences.get(&self.root) {
                Some(slot) => *slot,
                None => seq.read(reader.as_mut().ok_or(Error::Corrupt)?, scratch)?,
            };
            Some((seq, slot))
        } else {
            None
        };
        let key = if self.schema.without_rowid {
            0
        } else if row[pk] == Value::Null {
            let highest = reader.as_mut().ok_or(Error::Corrupt)?.scan_rowids(
                self.root,
                i64::MIN..=i64::MAX,
                true,
                |id| Ok(ControlFlow::Break(id)),
            )?;
            let mut last = highest.break_value().unwrap_or(0);
            if let Some((_, slot)) = &sequence {
                last = last.max(slot.high);
            }
            last.checked_add(1).ok_or(Error::Limit)?
        } else {
            integer_key(&row[pk]).ok_or(Error::Constraint)?
        };
        // BEFORE INSERT sees the proposed values before NOT NULL replacement
        // and SQLite's -1 sentinel for a rowid that has not been allocated yet.
        self.schema
            .coerce_row(&mut row, if automatic { -1 } else { key })?;
        if !self.triggers.is_empty() {
            self.rules.layout.compute(&self.schema, &mut row, false)?;
        }
        let mut after = false;
        for trigger in self.triggers.iter().rev() {
            after |= trigger.before(None, Some(&row), &[])?;
        }
        row[pk] = Value::Integer(key);
        if matches!(plan, conflict::Plan::Replace) {
            self.replace_nulls(&mut row)?;
        }
        self.rules.layout.compute(&self.schema, &mut row, false)?;
        let resolution = match reader.as_mut() {
            Some(reader) => plan.resolve(self, reader, &row, None, scratch)?,
            None => conflict::Resolution::Insert,
        };
        let limit = scratch.len();
        // SQLite consumes the attempted rowid even on IGNORE and DO UPDATE.
        if let Some((seq, slot)) = sequence {
            let slot = seq.advance(pager, slot, key, limit)?;
            refs.sequences.insert(self.root, slot);
        }
        match resolution {
            conflict::Resolution::Skip => return Ok(false),
            conflict::Resolution::Update(old, values, assigned) => {
                let next_key = integer_key(&values[pk]).ok_or(Error::Constraint)?;
                let next = self.updated_row(values, next_key)?;
                refs.note(self, Some(&old.values), Some(&next), assigned)?;
                let prior = Some((old.values.as_slice(), old.len));
                if next_key == old.key {
                    self.write(pager, old.key, prior, Some(&next), limit)?;
                } else {
                    self.write(pager, old.key, prior, None, limit)?;
                    self.write(pager, next_key, None, Some(&next), limit)?;
                }
                return Ok(true);
            }
            conflict::Resolution::Replace => {
                self.replace_conflicts(pager, scratch, refs, &row, None)?;
            }
            conflict::Resolution::Insert => {}
        }
        refs.record(self, None, Some(&row), &[], after)?;
        self.write(pager, key, None, Some(&row), limit)?;
        Ok(true)
    }

    fn modify<S: ReadAt>(
        &self,
        pager: &mut Pager<S>,
        terms: &[Predicate],
        assignments: Option<&[(String, Expr)]>,
        parameters: &[Value],
        scratch: &mut [u8],
        refs: &mut References,
    ) -> Result<u64> {
        let (keys, filters) = predicates(&self.schema, terms, parameters)?;
        let mut assigned = Vec::new();
        let assignments = assignments
            .map(|items| {
                items
                    .iter()
                    .map(|(name, expr)| {
                        let i = self.writable(column_index(&self.schema, name)?)?;
                        // UPDATE OF matches the SET name, even for unchanged values.
                        // Assigning rowid does not name its INTEGER PRIMARY KEY alias.
                        if !self.triggers.is_empty()
                            && self.schema.columns()[i].name.eq_ignore_ascii_case(name)
                        {
                            assigned.push(i);
                        }
                        Ok((i, expr.value(parameters)))
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .transpose()?;
        if let Some(&[(index, value)]) = assignments.as_deref()
            && keys.start() == keys.end()
            && filters.is_empty()
            && let Some(column) = self.direct_column(index)
            && (*value != Value::Null || !self.rules.not_null.contains(&index))
            && crate::model::check_value(value).is_ok()
        {
            let affinity = self.schema.columns()[index].affinity;
            let converted = match (affinity, value) {
                (_, Value::Blob(_) | Value::Null)
                | (Affinity::Text | Affinity::Blob, Value::Text(_)) => Cow::Borrowed(value),
                _ => Cow::Owned(affinity.apply(value.clone())),
            };
            if self
                .rules
                .strict
                .get(index)
                .is_none_or(|kind| kind.accepts(&converted))
                && let Some(changed) = pager.patch_local(column, *keys.start(), &converted)?
            {
                return Ok(changed);
            }
        }
        let layout = &self.rules.layout;
        // A moved primary key could reappear in a later batch. Freeze the
        // original keys just as we do when a trigger can rewrite pending rows.
        let moves_primary = layout.without_rowid
            && assignments.as_ref().is_some_and(|set| {
                set.iter()
                    .any(|&(i, _)| layout.primary.iter().any(|&(k, _)| k == i))
            });
        if moves_primary
            || self.actions
            || !self.triggers.is_empty()
            || !matches!(refs.trigger_plan, conflict::Plan::Abort)
        {
            return self.modify_with_effects(
                pager,
                scratch,
                refs,
                (keys, &filters),
                assignments.as_deref(),
                &assigned,
            );
        }
        let mut start = *keys.start();
        let mut changed = 0;
        let mut moved = None;
        let size = pager.size;
        let mut buffer = vec![0; size * 2];
        let budget = scratch.len();
        let mut resume = Vec::new();
        let mut rows = Vec::new();
        while start <= *keys.end() {
            let mut reader = SqliteReader::open_wal_main(&mut *pager, &mut buffer)?;
            let mut bytes = 0usize;
            let mut collect = |key, record: Record<'_>| {
                if moved != Some(key) {
                    let row = self.decode(key, record)?;
                    if matches(&filters, &row) {
                        bytes = bytes.saturating_add(record.encoded_len());
                        rows.push((key, row, record.encoded_len()));
                        if rows.len() == 64
                            || bytes >= budget && (!layout.without_rowid || rows.len() > 1)
                        {
                            return Ok(ControlFlow::Break(key));
                        }
                    }
                }
                Ok(ControlFlow::Continue(()))
            };
            let more = if !resume.is_empty() {
                self.resume_primary(&mut reader, scratch, &resume, assignments.is_some(), |r| {
                    collect(0, r)
                })?
            } else if layout.without_rowid {
                layout.scan_primary(self.root, &mut reader, &filters, false, scratch, |r| {
                    collect(0, r)
                })?
            } else {
                reader.scan(self.root, start..=*keys.end(), false, scratch, collect)?
            };
            if layout.without_rowid && more.is_break() {
                let (_, last, _) = rows.last().ok_or(Error::Corrupt)?;
                resume.clear();
                resume.extend(layout.primary.iter().map(|&(i, _)| last[i].clone()));
            }
            for (key, old, len) in rows.drain(..) {
                let previous = Some((old.as_slice(), len));
                if let Some(assignments) = &assignments {
                    let mut row = old.clone();
                    for &(i, value) in assignments {
                        row[i] = value.clone();
                    }
                    let new_key =
                        integer_key(&row[self.schema.primary_key()]).ok_or(Error::Constraint)?;
                    let row = self.updated_row(row, new_key)?;
                    refs.note(self, Some(&old), Some(&row), &assigned)?;
                    if new_key == key {
                        self.write(pager, key, previous, Some(&row), budget)?;
                    } else {
                        self.write(pager, key, previous, None, budget)?;
                        self.write(pager, new_key, None, Some(&row), budget)?;
                        moved = Some(new_key);
                    }
                } else {
                    refs.note(self, Some(&old), None, &[])?;
                    self.write(pager, key, previous, None, budget)?;
                }
                refs.flush(pager, scratch)?;
                changed += 1;
            }
            let Some(last) = more.break_value() else {
                break;
            };
            if !layout.without_rowid {
                let Some(next) = last.checked_add(1) else {
                    break;
                };
                start = next;
            }
        }
        Ok(changed)
    }
}

pub(crate) fn execute<S: ReadAt>(
    pager: &mut Pager<S>,
    catalog: &mut Catalog,
    statement: &Statement,
    parameters: &[Value],
    scratch: &mut [u8],
) -> Result<u64> {
    if statement.parameters != parameters.len() {
        return Err(Error::Bindings);
    }
    let resolve = |name: &str| {
        catalog
            .tables
            .get(table_name(name)?.as_ref())
            .ok_or(Error::NoSuchTable)
    };
    let mut refs = References::new(catalog);
    let changed = match &statement.action {
        Action::Insert {
            table,
            columns,
            values,
            conflict,
        } => {
            let table = resolve(table)?;
            let plan = conflict::Plan::bind(table, conflict, parameters)?;
            refs.trigger_plan = conflict::Plan::inherited(conflict);
            let fields = if let Some(columns) = columns {
                let mut fields = Vec::new();
                for column in columns {
                    let index = table.writable(column_index(&table.schema, column)?)?;
                    if fields.contains(&index) {
                        return Err(Error::InvalidSchema);
                    }
                    fields.push(index);
                }
                fields
            } else {
                table.input_columns()
            };
            let mut changed = 0;
            for input in values {
                if input.len() != fields.len() {
                    return Err(Error::InvalidValue);
                }
                let mut row = table.empty_row();
                for (&i, expr) in fields.iter().zip(input) {
                    row[i] = expr.value(parameters).clone();
                }
                changed += u64::from(table.insert(pager, row, &plan, scratch, &mut refs)?);
                refs.flush(pager, scratch)?;
            }
            changed
        }
        Action::Update {
            table,
            conflict,
            values,
            filters,
        } => {
            refs.trigger_plan = conflict::Plan::inherited(conflict);
            resolve(table)?.modify(pager, filters, Some(values), parameters, scratch, &mut refs)?
        }
        Action::Delete { table, filters } => {
            resolve(table)?.modify(pager, filters, None, parameters, scratch, &mut refs)?
        }
        _ => return Err(Error::Unsupported),
    };
    for (link, keys) in refs.finish(pager, scratch)? {
        catalog.deferred.entry(link).or_default().extend(keys);
        catalog.record_budget = catalog.record_budget.max(scratch.len());
    }
    Ok(changed)
}
