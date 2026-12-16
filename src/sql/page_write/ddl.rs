use super::*;
use core::fmt::Write;

struct Entry {
    id: i64,
    kind: String,
    name: String,
    owner: String,
    root: u32,
    sql: Option<String>,
}

impl Entry {
    fn read(pager: &mut Pager<impl ReadAt>, scratch: &mut [u8]) -> Result<Vec<Self>> {
        let mut entries = Vec::new();
        let size = pager.size;
        let mut reader = SqliteReader::open_wal_main(pager, vec![0; size])?;
        let _ = reader.scan(1, i64::MIN..=i64::MAX, false, scratch, |id, record| {
            let mut values = record.values();
            let mut next = || {
                values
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
            let sql = match sql {
                Value::Null => None,
                Value::Text(s) => Some(s),
                _ => return Err(Error::Corrupt),
            };
            entries.push(Self {
                id,
                kind,
                name,
                owner,
                root: u32::try_from(root).map_err(|_| Error::Corrupt)?,
                sql,
            });
            Ok(ControlFlow::<()>::Continue(()))
        })?;
        Ok(entries)
    }

    fn rename_table(&mut self, old: &str, new: &str) -> Result<bool> {
        let owned = self.owner.eq_ignore_ascii_case(old);
        if self.kind == "view" {
            return Err(Error::Unsupported);
        }
        if let Some(sql) = self.sql.as_ref() {
            // The catalog has already parsed these declarations. Replace only
            // table-name tokens, preserving types, comments, literals and column names.
            let mut p = Parser::new(sql)?;
            p.expect_word("CREATE")?;
            p.word("UNIQUE")?;
            p.expect_word(&self.kind)?;
            if p.word("IF")? {
                p.expect_word("NOT")?;
                p.expect_word("EXISTS")?;
            }
            let mut rewritten = String::new();
            let mut start = 0;
            let quoted = ident(new);
            let mut name = |p: &mut Parser<'_>| -> Result<()> {
                let span = p.offset..p.cursor;
                if p.ident()?.eq_ignore_ascii_case(old) {
                    rewritten.push_str(&sql[start..span.start]);
                    rewritten.push_str(&quoted);
                    if rewritten.len() > MAX_SQL_BYTES {
                        return Err(Error::Limit);
                    }
                    start = span.end;
                }
                Ok(())
            };
            if self.kind == "table" {
                name(&mut p)?;
            } else {
                p.ident()?;
            }
            let mut body = false;
            while p.next != Token::End {
                if self.kind == "trigger" && p.word("BEGIN")? {
                    body = true;
                    continue;
                }
                if self.kind == "table" && p.word("AS")? {
                    generated::Expression::parse(&mut p)?;
                    continue;
                }
                if (self.kind == "table" && p.word("REFERENCES")?)
                    || (self.kind != "table" && p.word("ON")?)
                    || (body && (p.word("INTO")? || p.word("UPDATE")? || p.word("FROM")?))
                {
                    name(&mut p)?;
                } else {
                    p.bump()?;
                }
            }
            if start == 0 {
                return if owned {
                    Err(Error::Corrupt)
                } else {
                    Ok(false)
                };
            }
            rewritten.push_str(&sql[start..]);
            self.sql = Some(rewritten);
        } else if owned && self.kind == "index" {
            let prefix = format!("sqlite_autoindex_{}_", self.owner);
            let number = self.name.strip_prefix(&prefix).ok_or(Error::Corrupt)?;
            self.name = format!("sqlite_autoindex_{new}_{number}");
        } else {
            return Ok(false);
        }
        if owned {
            self.owner = new.to_string();
            if self.kind == "table" {
                self.name = new.to_string();
            }
        }
        Ok(true)
    }

    fn store(&self, pager: &mut Pager<impl ReadAt>, replace: bool, limit: usize) -> Result<()> {
        let values = [
            Value::Text(self.kind.clone()),
            Value::Text(self.name.clone()),
            Value::Text(self.owner.clone()),
            Value::Integer(i64::from(self.root)),
            self.sql.clone().map_or(Value::Null, Value::Text),
        ];
        pager.change(
            1,
            Key::Row(self.id),
            Some(encode_record(values.iter(), limit)?),
            replace,
            limit,
        )
    }
}

pub(super) fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub(super) fn literal(value: &Value) -> Result<String> {
    Ok(match value {
        Value::Null => "NULL".into(),
        Value::Integer(n) => n.to_string(),
        Value::Real(r) if r.is_finite() => format!("{r:?}"),
        Value::Real(_) => return Err(Error::InvalidValue),
        Value::Text(s) => format!("'{}'", s.replace('\'', "''")),
        Value::Blob(bytes) => {
            let mut s = String::from("X'");
            for b in bytes {
                write!(s, "{b:02x}").map_err(|_| Error::Limit)?;
            }
            s.push('\'');
            s
        }
    })
}

pub(super) fn comparison_sql(column: &str, op: Op, right: &str) -> String {
    let op = match op {
        Op::Eq => "=",
        Op::Ne => "<>",
        Op::Lt => "<",
        Op::Le => "<=",
        Op::Gt => ">",
        Op::Ge => ">=",
        Op::IsNull => return format!("{column} IS NULL"),
        Op::IsNotNull => return format!("{column} IS NOT NULL"),
    };
    format!("{column}{op}{right}")
}

fn predicate(p: &Predicate) -> Result<String> {
    let Expr::Literal(value) = &p.value else {
        return Err(Error::Unsupported);
    };
    Ok(comparison_sql(&ident(&p.column), p.op, &literal(value)?))
}

fn column_sql(
    column: &Column,
    kind: Option<StrictType>,
    pk: bool,
    auto_increment: bool,
    not_null: bool,
    default: Option<&Value>,
) -> Result<String> {
    let mut text = ident(&column.name);
    // INT keeps an indexed integer primary key distinct from an INTEGER rowid alias.
    if !pk && column.affinity == Affinity::Integer && kind == Some(StrictType::Int) {
        text.push_str(" INT");
    } else if kind == Some(StrictType::Any) {
        text.push_str(" ANY");
    } else {
        write!(text, " {:?}", column.affinity).map_err(|_| Error::Limit)?;
    }
    if pk {
        text.push_str(" PRIMARY KEY");
        if auto_increment {
            text.push_str(" AUTOINCREMENT");
        }
    }
    if not_null {
        text.push_str(" NOT NULL");
    }
    if let Some(default) = default {
        text.push_str(" DEFAULT ");
        text.push_str(&literal(default)?);
    }
    Ok(text)
}

// Only serialize bound names and parsed expressions into sqlite_schema. In
// particular an unquoted keyword accepted by the parser cannot break a reopen.
fn table_sql(name: &str, schema: &Schema, rules: &Rules) -> Result<String> {
    let mut parts = Vec::new();
    let mut defaults = BTreeMap::new();
    for (i, v) in &rules.layout.defaults {
        if defaults.insert(*i, v).is_some() {
            return Err(Error::InvalidSchema);
        }
    }
    for (i, col) in schema.columns()[..rules.layout.stored].iter().enumerate() {
        let indexed_integer = !schema.without_rowid
            && i != schema.primary_key()
            && rules.layout.primary.len() == 1
            && rules.layout.primary[0].0 == i
            && col.affinity == Affinity::Integer;
        let kind = if indexed_integer {
            Some(StrictType::Int)
        } else {
            rules.strict.get(i).copied()
        };
        let mut part = column_sql(
            col,
            kind,
            i == schema.primary_key(),
            rules.auto_increment,
            rules.not_null.contains(&i),
            defaults.get(&i).copied(),
        )?;
        if let Some(g) = rules.layout.generated.iter().find(|g| g.column == i) {
            part.push_str(&g.sql(schema));
        }
        parts.push(part);
    }
    let mut seen = BTreeSet::new();
    for (slot, key) in rules.unique.iter().enumerate() {
        let mut names = Vec::new();
        let mut columns = Vec::new();
        for (name, desc) in key {
            let column = schema.column(name)?;
            if column >= rules.layout.stored || columns.contains(&column) {
                return Err(Error::InvalidSchema);
            }
            columns.push(column);
            let suffix = if *desc { " DESC" } else { "" };
            names.push(format!("{}{suffix}", ident(name)));
        }
        let primary = rules.primary_slot == Some(slot);
        if !seen.insert(columns) {
            return Err(Error::Unsupported);
        }
        let kind = if primary { "PRIMARY KEY" } else { "UNIQUE" };
        parts.push(format!("{kind}({})", names.join(",")));
    }
    for check in &rules.checks {
        if schema.column(&check.column)? >= rules.layout.stored {
            return Err(Error::Unsupported);
        }
        parts.push(format!("CHECK({})", predicate(check)?));
    }
    for fk in &rules.foreign {
        parts.push(fk.to_sql());
    }
    let tail = match (schema.without_rowid, rules.strict.is_empty()) {
        (true, false) => " WITHOUT ROWID, STRICT",
        (true, true) => " WITHOUT ROWID",
        (false, false) => " STRICT",
        (false, true) => "",
    };
    let sql = format!("CREATE TABLE {}({}){tail}", ident(name), parts.join(","));
    if sql.len() > MAX_SQL_BYTES {
        return Err(Error::Limit);
    }
    Ok(sql)
}

impl Index {
    fn backfill(
        &self,
        table: &Table,
        pager: &mut Pager<impl ReadAt>,
        scratch: &mut [u8],
    ) -> Result<()> {
        let needed: Vec<_> = table
            .schema
            .columns()
            .iter()
            .enumerate()
            .map(|(i, c)| {
                i == table.schema.primary_key()
                    || self.depends_on(i, &c.name)
                    || table.rules.layout.primary.iter().any(|&(pk, _)| pk == i)
            })
            .collect();
        let limit = scratch.len();
        let mut rows = Vec::new();
        let mut buffer = vec![0; pager.size * 2];
        let mut start = i64::MIN;
        loop {
            let mut reader = SqliteReader::open_wal_main(&mut *pager, &mut buffer)?;
            let mut bytes = 0usize;
            let mut collect = |id, record: Record<'_>| {
                let mut row = table.decode(id, record)?;
                for (value, &keep) in row.iter_mut().zip(&needed) {
                    if !keep {
                        *value = Value::Null;
                    }
                }
                rows.push(row);
                bytes = bytes.saturating_add(record.encoded_len());
                if !table.schema.without_rowid && (rows.len() == 64 || bytes >= limit) {
                    return Ok(ControlFlow::Break(id));
                }
                Ok(ControlFlow::Continue(()))
            };
            let more = if table.schema.without_rowid {
                reader.scan_index(table.root, false, scratch, |r| collect(0, r))?
            } else {
                reader.scan(table.root, start..=i64::MAX, false, scratch, collect)?
            };
            for row in rows.drain(..) {
                table.index_entry(pager, self, &row, true, limit)?;
            }
            let Some(next) = more.break_value().and_then(|id| id.checked_add(1)) else {
                return Ok(());
            };
            start = next;
        }
    }

    fn sql(&self, name: &str, owner: &str, table: &Table) -> Result<String> {
        let mut parts = Vec::new();
        for &(i, desc, f) in &self.columns {
            if i >= table.stored {
                return Err(Error::Unsupported);
            }
            let mut term = f.sql(&table.schema.columns()[i].name);
            if desc {
                term.push_str(" DESC");
            }
            parts.push(term);
        }
        let unique = if self.unique { "UNIQUE " } else { "" };
        let mut sql = format!(
            "CREATE {unique}INDEX {} ON {}({})",
            ident(name),
            ident(owner),
            parts.join(",")
        );
        if !self.filters.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(
                &self
                    .filters
                    .iter()
                    .map(predicate)
                    .collect::<Result<Vec<_>>>()?
                    .join(" AND "),
            );
        }
        Ok(sql)
    }
}

mod alter;
mod drop_column;

impl Catalog {
    pub(crate) fn execute_ddl(
        &self,
        pager: &mut Pager<impl ReadAt>,
        sql: &str,
        scratch: &mut [u8],
    ) -> Result<()> {
        if sql.len() > MAX_SQL_BYTES {
            return Err(Error::Limit);
        }
        if sql.contains('\0') || !self.deferred.is_empty() {
            return Err(Error::Unsupported);
        }
        let mut entries = Entry::read(pager, scratch)?;
        let limit = scratch.len();
        let mut p = Parser::new(sql)?;
        if p.word("ALTER")? {
            p.expect_word("TABLE")?;
            let name = p.ident()?;
            if alter::is_column_change(&p)? {
                return self.alter_column(pager, scratch, entries, &name, p);
            }
            if p.word("RENAME")? {
                p.expect_word("TO")?;
                let new = p.ident()?;
                finish(p)?;
                if !self.tables.contains_key(table_name(&name)?.as_ref()) {
                    return Err(Error::NoSuchTable);
                }
                table_name(&new)?;
                if entries
                    .iter()
                    .any(|e| e.kind != "trigger" && e.name.eq_ignore_ascii_case(&new))
                {
                    return Err(Error::AlreadyExists);
                }
                if let Some(seq) = &self.tables[&name.to_ascii_lowercase()].sequence {
                    seq.rename_or_drop(pager, Some(&new), scratch)?;
                }
                for entry in &mut entries {
                    if entry.rename_table(&name, &new)? {
                        entry.store(pager, true, limit)?;
                    }
                }
                return pager.bump_schema_cookie();
            }
            p.expect_word("ADD")?;
            p.word("COLUMN")?;
            let mut entry = entries
                .into_iter()
                .find(|e| e.kind == "table" && e.name.eq_ignore_ascii_case(&name))
                .ok_or(Error::NoSuchTable)?;
            table_name(&entry.name)?;
            let column = p.ident()?;
            let (affinity, _, kind) = p.declared_type(true)?;
            let kind = if self.tables[&entry.name.to_ascii_lowercase()]
                .rules
                .strict
                .is_empty()
            {
                None
            } else {
                Some(kind.ok_or(Error::InvalidSchema)?)
            };
            let mut rules = Rules::default();
            rules.column_constraints(&mut p, &column, 0)?;
            finish(p)?;
            if !rules.unique.is_empty()
                || !rules.checks.is_empty()
                || !rules.foreign.is_empty()
                || rules.layout.defaults.len() > 1
            {
                return Err(Error::Unsupported);
            }
            let default = rules.layout.defaults.first().map(|(_, value)| value);
            let not_null = !rules.not_null.is_empty();
            if not_null && default.is_none_or(|v| *v == Value::Null) {
                return Err(Error::Constraint);
            }
            let mut part = column_sql(
                &Column::new(column, affinity),
                kind,
                false,
                false,
                not_null,
                default,
            )?;
            if let Some(spec) = rules.computed.first() {
                if spec.stored || rules.computed.len() != 1 || default.is_some() {
                    return Err(Error::Unsupported);
                }
                part.push_str(&spec.sql());
            }
            let original = entry.sql.as_deref().ok_or(Error::Corrupt)?;
            let mut parser = Parser::new(original)?;
            parser.expect_word("CREATE")?;
            let mut parsed = Rules::default();
            parser.parse_declaration(true, Some(&mut parsed))?;
            let pos = parsed.columns_end.ok_or(Error::Unsupported)?;
            let new_sql = format!("{},{part}{}", &original[..pos], &original[pos..]);
            declaration(&new_sql, &entry.name)?;
            entry.sql = Some(new_sql);
            entry.store(pager, true, limit)?;
        } else {
            let create = p.word("CREATE")?;
            if !create {
                p.expect_word("DROP")?;
            }
            let unique = create && p.word("UNIQUE")?;
            let kind = p.ident()?.to_ascii_lowercase();
            if !matches!(kind.as_str(), "table" | "index" | "trigger") || unique && kind != "index"
            {
                return Err(Error::Unsupported);
            }
            let conditional = p.word("IF")?;
            if conditional {
                if create {
                    p.expect_word("NOT")?;
                }
                p.expect_word("EXISTS")?;
            }
            let suffix = &sql[p.offset..];
            let name = p.ident()?;
            table_name(&name)?;
            let existing = entries.iter().find(|e| {
                e.name.eq_ignore_ascii_case(&name) && (e.kind == "trigger") == (kind == "trigger")
            });
            if !create {
                finish(p)?;
                let Some(entry) = existing.filter(|e| e.kind == kind) else {
                    return if conditional {
                        Ok(())
                    } else {
                        Err(Error::NoSuchTable)
                    };
                };
                if entry.sql.is_none() {
                    return Err(Error::Unsupported);
                }
                if kind == "table"
                    && (entries.iter().any(|e| e.kind == "view")
                        || self.has_dependents(&entry.name))
                {
                    return Err(Error::Unsupported);
                }
                if kind == "table"
                    && let Some(seq) = &self.tables[&name.to_ascii_lowercase()].sequence
                {
                    seq.rename_or_drop(pager, None, scratch)?;
                }
                // Drop higher roots first, so moving the last surviving root
                // into a hole never invalidates a later drop in this statement.
                let mut drops: Vec<_> = entries
                    .iter()
                    .filter(|e| {
                        e.id == entry.id || kind == "table" && e.owner.eq_ignore_ascii_case(&name)
                    })
                    .map(|e| {
                        (
                            e.root,
                            e.id,
                            e.kind == "index"
                                || e.root != 0
                                    && self.tables[&e.owner.to_ascii_lowercase()]
                                        .schema
                                        .without_rowid,
                        )
                    })
                    .collect();
                drops.sort_unstable_by_key(|entry| core::cmp::Reverse(entry.0));
                for (root, id, index) in drops {
                    pager.change(1, Key::Row(id), None, true, limit)?;
                    entries.retain(|e| e.id != id);
                    if root != 0
                        && let Some(last) = pager.drop_tree(root, index)?
                    {
                        let moved = entries
                            .iter_mut()
                            .find(|e| e.root == last)
                            .ok_or(Error::Corrupt)?;
                        moved.root = root;
                        moved.store(pager, true, limit)?;
                    }
                }
            } else {
                if existing.is_some_and(|e| !conditional || kind != e.kind) {
                    return Err(Error::AlreadyExists);
                }
                let id = entries
                    .last()
                    .map_or(0, |e| e.id)
                    .checked_add(1)
                    .ok_or(Error::Limit)?;
                let mut entry = Entry {
                    id,
                    kind: kind.clone(),
                    owner: name.clone(),
                    name: name.clone(),
                    root: 0,
                    sql: None,
                };
                if kind == "table" {
                    let (schema, rules) = declaration(sql, &name)?;
                    if existing.is_some() {
                        return Ok(());
                    }
                    entry.sql = Some(table_sql(&name, &schema, &rules)?);
                    entry.root = pager.create_root(schema.without_rowid)?;
                    entry.store(pager, false, limit)?;
                    for i in 0..rules.unique.len() {
                        if schema.without_rowid && rules.primary_slot == Some(i) {
                            continue;
                        }
                        entry.kind = "index".into();
                        entry.id = entry.id.checked_add(1).ok_or(Error::Limit)?;
                        entry.name = format!("sqlite_autoindex_{name}_{}", i + 1);
                        entry.sql = None;
                        entry.root = pager.create_root(true)?;
                        entry.store(pager, false, limit)?;
                    }
                    if rules.auto_increment && !self.tables.contains_key(sequence::NAME) {
                        let sequence = Entry {
                            id: entry.id.checked_add(1).ok_or(Error::Limit)?,
                            kind: "table".into(),
                            name: sequence::NAME.into(),
                            owner: sequence::NAME.into(),
                            root: pager.create_root(false)?,
                            sql: Some(sequence::SQL.into()),
                        };
                        sequence.store(pager, false, limit)?;
                    }
                } else if kind == "index" {
                    p.expect_word("ON")?;
                    let owner = p.ident()?;
                    let table = self
                        .tables
                        .get(table_name(&owner)?.as_ref())
                        .ok_or(Error::NoSuchTable)?;
                    entry.owner = entries
                        .iter()
                        .find(|e| e.root == table.root)
                        .ok_or(Error::Corrupt)?
                        .name
                        .clone();
                    let prefix = if unique {
                        "CREATE UNIQUE INDEX"
                    } else {
                        "CREATE INDEX"
                    };
                    let mut index = index_definition(
                        &format!("{prefix} {suffix}"),
                        &name,
                        &owner,
                        0,
                        &table.schema,
                    )?;
                    if existing.is_some() {
                        return Ok(());
                    }
                    entry.sql = Some(index.sql(&name, &entry.owner, table)?);
                    index.root = pager.create_root(true)?;
                    entry.root = index.root;
                    index.backfill(table, pager, scratch)?;
                    entry.store(pager, false, limit)?;
                } else {
                    if !p.word("BEFORE")? {
                        p.expect_word("AFTER")?;
                    }
                    if p.word("UPDATE")? {
                        if p.word("OF")? {
                            p.list(Parser::ident)?;
                        }
                    } else {
                        p.ident()?;
                    }
                    p.expect_word("ON")?;
                    let owner = p.ident()?.to_ascii_lowercase();
                    entry.owner = entries
                        .iter()
                        .find(|e| e.kind == "table" && e.name.eq_ignore_ascii_case(&owner))
                        .ok_or(Error::NoSuchTable)?
                        .name
                        .clone();
                    let trigger = Trigger::parse(
                        &self.tables,
                        &owner,
                        &name,
                        &format!("CREATE TRIGGER {suffix}"),
                    )?;
                    if existing.is_some() {
                        return Ok(());
                    }
                    entry.sql = Some(trigger.to_sql(&self.tables, &name, &entry.owner)?);
                    entry.store(pager, false, limit)?;
                }
            }
        }
        pager.bump_schema_cookie()
    }
}
