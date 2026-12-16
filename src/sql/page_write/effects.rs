use super::*;
use alloc::collections::VecDeque;

#[derive(Clone, Copy, Default, PartialEq)]
enum OnChange {
    #[default]
    NoAction,
    Restrict,
    Cascade,
    SetNull,
    SetDefault,
}

#[derive(Default, Clone, Copy)]
struct Actions {
    delete: OnChange,
    update: OnChange,
    deferred: bool,
}

pub(super) struct Reference {
    child: Vec<String>,
    parent: String,
    key: Option<Vec<String>>,
    actions: Actions,
}

impl Reference {
    pub(super) fn to_sql(&self) -> String {
        let list = |names: &[String]| {
            names
                .iter()
                .map(|n| ddl::ident(n))
                .collect::<Vec<_>>()
                .join(",")
        };
        let mut text = format!(
            "FOREIGN KEY({}) REFERENCES {}",
            list(&self.child),
            ddl::ident(&self.parent)
        );
        if let Some(names) = &self.key {
            text.push_str(&format!("({})", list(names)));
        }
        for (event, action) in [
            ("DELETE", self.actions.delete),
            ("UPDATE", self.actions.update),
        ] {
            let sql = match action {
                OnChange::NoAction => continue,
                OnChange::Cascade => "CASCADE",
                OnChange::Restrict => "RESTRICT",
                OnChange::SetNull => "SET NULL",
                OnChange::SetDefault => "SET DEFAULT",
            };
            text.push_str(&format!(" ON {event} {sql}"));
        }
        if self.actions.deferred {
            text.push_str(" DEFERRABLE INITIALLY DEFERRED");
        }
        text
    }
}

impl Rules {
    pub(super) fn reference(&mut self, p: &mut Parser<'_>, child: Vec<String>) -> Result<()> {
        let parent = p.ident()?.to_ascii_lowercase();
        let key = if p.mark(b'(')? {
            let names = p.list(Parser::ident)?;
            p.expect_mark(b')')?;
            Some(names)
        } else {
            None
        };
        let mut actions = Actions::default();
        while p.word("ON")? {
            let target = if p.word("DELETE")? {
                &mut actions.delete
            } else {
                p.expect_word("UPDATE")?;
                &mut actions.update
            };
            *target = if p.word("CASCADE")? {
                OnChange::Cascade
            } else if p.word("RESTRICT")? {
                OnChange::Restrict
            } else if p.word("SET")? {
                if p.word("NULL")? {
                    OnChange::SetNull
                } else {
                    p.expect_word("DEFAULT")?;
                    OnChange::SetDefault
                }
            } else {
                p.expect_word("NO")?;
                p.expect_word("ACTION")?;
                OnChange::NoAction
            };
        }
        let immediate =
            p.is_word("NOT") && Parser::new(&p.source[p.cursor..])?.is_word("DEFERRABLE");
        if immediate {
            p.bump()?;
        }
        if p.word("DEFERRABLE")? && p.word("INITIALLY")? {
            if p.word("DEFERRED")? {
                actions.deferred = !immediate;
            } else {
                p.expect_word("IMMEDIATE")?;
            }
        }
        self.foreign.push(Reference {
            child,
            parent,
            key,
            actions,
        });
        Ok(())
    }
}

pub(super) struct Link {
    child: String,
    parent: String,
    from: Vec<usize>,
    to: Vec<usize>,
    actions: Actions,
}

impl Table {
    fn columns(&self, names: &[String]) -> Result<Vec<usize>> {
        names
            .iter()
            .map(|name| {
                let i = self.schema.column(name)?;
                if i >= self.stored {
                    Err(Error::Unsupported)
                } else {
                    Ok(i)
                }
            })
            .collect()
    }

    pub(super) fn for_each<S: ReadAt>(
        &self,
        pager: &mut Pager<S>,
        scratch: &mut [u8],
        mut visit: impl FnMut(i64, Vec<Value>, usize) -> Result<()>,
    ) -> Result<()> {
        let size = pager.size;
        let mut reader = SqliteReader::open_wal_main(pager, vec![0; size * 2])?;
        let mut read = |id, record: Record<'_>| {
            visit(id, self.decode(id, record)?, record.encoded_len())?;
            Ok(ControlFlow::<()>::Continue(()))
        };
        if self.schema.without_rowid {
            let _ = reader.scan_index(self.root, false, scratch, |record| read(0, record))?;
        } else {
            let _ = reader.scan(self.root, i64::MIN..=i64::MAX, false, scratch, read)?;
        }
        Ok(())
    }
}

impl Catalog {
    pub(super) fn bind(
        mut tables: BTreeMap<String, Table>,
        triggers: Vec<(String, String, String)>,
    ) -> Result<Self> {
        let mut links = Vec::new();
        for (name, child) in &tables {
            for reference in &child.rules.foreign {
                let parent = tables.get(&reference.parent).ok_or(Error::Unsupported)?;
                let primary: Vec<_> = parent
                    .rules
                    .layout
                    .primary
                    .iter()
                    .map(|&(i, _)| i)
                    .collect();
                let to = match &reference.key {
                    Some(names) => parent.columns(names)?,
                    None => primary.clone(),
                };
                let from = child.columns(&reference.child)?;
                if from.len() != to.len()
                    || to.is_empty()
                    || (primary != to
                        && !parent.indexes.iter().any(|index| {
                            index.unique
                                && index.filters.is_empty()
                                && index.columns.len() == to.len()
                                && index
                                    .columns
                                    .iter()
                                    .zip(&to)
                                    .all(|(&(i, _, f), &j)| i == j && f == Transform::Column)
                        }))
                {
                    return Err(Error::Unsupported);
                }
                links.push(Link {
                    child: name.clone(),
                    parent: reference.parent.clone(),
                    from,
                    to,
                    actions: reference.actions,
                });
            }
        }
        for link in &links {
            tables
                .get_mut(&link.child)
                .ok_or(Error::Corrupt)?
                .foreign_columns
                .extend(&link.from);
            let parent = tables.get_mut(&link.parent).ok_or(Error::Corrupt)?;
            parent.foreign_columns.extend(&link.to);
            parent.actions |= link.actions.delete != OnChange::NoAction
                || link.actions.update != OnChange::NoAction;
        }
        for (owner, name, sql) in triggers {
            let trigger = Trigger::parse(&tables, &owner, &name, &sql)?;
            tables
                .get_mut(&owner)
                .ok_or(Error::Corrupt)?
                .triggers
                .push(trigger);
        }
        Ok(Self {
            tables,
            links,
            deferred: BTreeMap::new(),
            record_budget: 0,
        })
    }

    pub(super) fn has_dependents(&self, name: &str) -> bool {
        self.links
            .iter()
            .any(|l| l.parent.eq_ignore_ascii_case(name) && l.child != l.parent)
            || self
                .tables
                .values()
                .flat_map(|t| &t.triggers)
                .flat_map(|t| &t.steps)
                .any(|step| step.target.eq_ignore_ascii_case(name))
    }

    pub(crate) fn check_deferred<S: ReadAt>(&mut self, pager: &mut Pager<S>) -> Result<()> {
        if !self.deferred.is_empty() {
            let mut scratch = vec![0; self.record_budget];
            for (i, keys) in core::mem::take(&mut self.deferred) {
                self.links[i].validate(self, pager, &mut scratch, keys)?;
            }
        }
        Ok(())
    }
}

fn key_order(a: &[Value], b: &[Value]) -> Ordering {
    a.iter()
        .zip(b)
        .map(|(a, b)| compare(a, b))
        .find(|c| !c.is_eq())
        .unwrap_or(Ordering::Equal)
}

impl Link {
    fn child_key(&self, parent: &Table, row: &[Value]) -> Option<Vec<Value>> {
        if self.from.iter().any(|&i| row[i] == Value::Null) {
            return None;
        }
        Some(
            self.from
                .iter()
                .zip(&self.to)
                .map(|(&i, &j)| {
                    comparison_value(parent.schema.columns()[j].affinity, &row[i]).into_owned()
                })
                .collect(),
        )
    }

    fn validate<S: ReadAt>(
        &self,
        catalog: &Catalog,
        pager: &mut Pager<S>,
        scratch: &mut [u8],
        mut keys: Vec<Vec<Value>>,
    ) -> Result<()> {
        let parent = &catalog.tables[&self.parent];
        let child = &catalog.tables[&self.child];
        keys.sort_unstable_by(|a, b| key_order(a, b));
        keys.dedup_by(|a, b| key_order(a, b).is_eq());
        let mut found = vec![false; keys.len()];
        if self.to == [parent.schema.primary_key()] {
            let size = pager.size;
            let mut reader = SqliteReader::open_wal_main(&mut *pager, vec![0; size * 2])?;
            for (key, present) in keys.iter().zip(&mut found) {
                if let Some(id) = integer_key(&key[0]) {
                    *present = reader
                        .scan_rowids(parent.root, id..=id, false, |_| Ok(ControlFlow::Break(())))?
                        .is_break();
                }
            }
        } else {
            parent.for_each(pager, scratch, |_, row, _| {
                let key: Vec<_> = self.to.iter().map(|&i| row[i].clone()).collect();
                if let Ok(i) = keys.binary_search_by(|v| key_order(v, &key)) {
                    found[i] = true;
                }
                Ok(())
            })?;
        }
        // A deferred or cascading change may have removed the last reference.
        // Only unresolved keys need a scan of the final child image.
        if found.iter().all(|&v| v) {
            return Ok(());
        }
        child.for_each(pager, scratch, |_, row, _| {
            if let Some(key) = self.child_key(parent, &row)
                && let Ok(i) = keys.binary_search_by(|v| key_order(v, &key))
                && !found[i]
            {
                return Err(Error::Constraint);
            }
            Ok(())
        })
    }

    fn cascade<S: ReadAt>(
        &self,
        catalog: &Catalog,
        event: &Event,
        pager: &mut Pager<S>,
        scratch: &mut [u8],
        refs: &mut References,
    ) -> Result<()> {
        let parent = &catalog.tables[&self.parent];
        let Some(old) = &event.old else { return Ok(()) };
        let action = if let Some(new) = &event.new {
            if self.to.iter().all(|&i| compare(&old[i], &new[i]).is_eq()) {
                return Ok(());
            }
            self.actions.update
        } else {
            self.actions.delete
        };
        if action == OnChange::NoAction || self.to.iter().any(|&i| old[i] == Value::Null) {
            return Ok(());
        }
        let key: Vec<_> = self.to.iter().map(|&i| old[i].clone()).collect();
        let child = &catalog.tables[&self.child];
        let mut affected = Vec::new();
        child.for_each(pager, scratch, |id, row, len| {
            if self
                .child_key(parent, &row)
                .is_some_and(|v| key_order(&v, &key).is_eq())
            {
                if action == OnChange::Restrict {
                    return Err(Error::Constraint);
                }
                affected.push((id, row, len));
            }
            Ok(())
        })?;
        for (id, row, len) in affected {
            let prior = Some((row.as_slice(), len));
            if action == OnChange::Cascade && event.new.is_none() {
                child.write(pager, id, prior, None, scratch.len())?;
                refs.note(child, Some(&row), None, &[])?;
                continue;
            }
            let mut updated = row.clone();
            for (&i, &j) in self.from.iter().zip(&self.to) {
                updated[i] = match action {
                    OnChange::Cascade => event.new.as_ref().ok_or(Error::Corrupt)?[j].clone(),
                    OnChange::SetDefault => child
                        .rules
                        .layout
                        .defaults
                        .iter()
                        .rev()
                        .find(|(column, _)| *column == i)
                        .map_or(Value::Null, |(_, v)| v.clone()),
                    OnChange::SetNull => Value::Null,
                    _ => return Err(Error::Corrupt),
                };
            }
            let next_id =
                integer_key(&updated[child.schema.primary_key()]).ok_or(Error::Constraint)?;
            let next = child.schema.make_row(updated, next_id)?;
            if id == next_id {
                child.write(pager, id, prior, Some(&next), scratch.len())?;
            } else {
                child.write(pager, id, prior, None, scratch.len())?;
                child.write(pager, next_id, None, Some(&next), scratch.len())?;
            }
            refs.note(child, Some(&row), Some(&next), &self.from)?;
        }
        Ok(())
    }
}

struct Event {
    root: u32,
    old: Option<Vec<Value>>,
    new: Option<Vec<Value>>,
    assigned: Vec<usize>,
    depth: usize,
}

type Checks = BTreeMap<usize, Vec<Vec<Value>>>;

pub(super) struct References<'a> {
    catalog: &'a Catalog,
    queue: VecDeque<Event>,
    checks: Checks,
    depth: usize,
    events: usize,
}

impl<'a> References<'a> {
    pub(super) fn new(catalog: &'a Catalog) -> Self {
        Self {
            catalog,
            queue: VecDeque::new(),
            checks: BTreeMap::new(),
            depth: 0,
            events: 0,
        }
    }

    pub(super) fn note(
        &mut self,
        table: &Table,
        old: Option<&[Value]>,
        new: Option<&[Value]>,
        assigned: &[usize],
    ) -> Result<()> {
        if !table.foreign_columns.is_empty() {
            // A TEXT parent distinguishes the child values INTEGER 1 and REAL 1.0.
            let changed = |columns: &[usize]| match (old, new) {
                (Some(a), Some(b)) => columns.iter().any(|&i| a[i] != b[i]),
                _ => true,
            };
            for (i, link) in self.catalog.links.iter().enumerate() {
                let parent = &self.catalog.tables[&link.parent];
                if parent.root == table.root
                    && let Some(row) = old
                    && changed(&link.to)
                    && link.to.iter().all(|&j| row[j] != Value::Null)
                {
                    self.checks
                        .entry(i)
                        .or_default()
                        .push(link.to.iter().map(|&j| row[j].clone()).collect());
                }
                if self.catalog.tables[&link.child].root == table.root
                    && let Some(row) = new
                    && changed(&link.from)
                    && let Some(key) = link.child_key(parent, row)
                {
                    self.checks.entry(i).or_default().push(key);
                }
            }
        }
        if (table.actions && old.is_some()) || !table.triggers.is_empty() {
            // Bound fan-out as well as depth for mutually dependent triggers.
            if self.depth >= 32 || self.events >= 16_384 {
                return Err(Error::Limit);
            }
            self.events += 1;
            self.queue.push_back(Event {
                root: table.root,
                old: old.map(<[Value]>::to_vec),
                new: new.map(<[Value]>::to_vec),
                assigned: assigned.to_vec(),
                depth: self.depth,
            });
        }
        Ok(())
    }

    pub(super) fn finish(
        mut self,
        pager: &mut Pager<impl ReadAt>,
        scratch: &mut [u8],
    ) -> Result<Checks> {
        let catalog = self.catalog;
        while let Some(event) = self.queue.pop_front() {
            self.depth = event.depth + 1;
            for link in &catalog.links {
                if catalog.tables[&link.parent].root == event.root {
                    link.cascade(catalog, &event, pager, scratch, &mut self)?;
                }
            }
            let table = catalog
                .tables
                .values()
                .find(|t| t.root == event.root)
                .ok_or(Error::Corrupt)?;
            for trigger in table.triggers.iter().rev() {
                trigger.fire(catalog, &event, pager, scratch, &mut self)?;
            }
        }
        let mut deferred = Checks::new();
        for (i, keys) in self.checks {
            let link = &catalog.links[i];
            if link.actions.deferred {
                deferred.insert(i, keys);
            } else {
                link.validate(catalog, pager, scratch, keys)?;
            }
        }
        Ok(deferred)
    }
}

#[derive(PartialEq)]
enum Operation {
    Insert,
    Delete,
    Update,
}

enum Source {
    Old(usize),
    New(usize),
    Literal(Value),
}

impl Source {
    fn parse(p: &mut Parser<'_>, table: &Table, op: &Operation) -> Result<Self> {
        if p.is_word("OLD") || p.is_word("NEW") {
            let old = p.word("OLD")?;
            if !old {
                p.expect_word("NEW")?;
            }
            p.expect_mark(b'.')?;
            let i = column_index(&table.schema, &p.ident()?)?;
            match (old, op) {
                (true, Operation::Insert) | (false, Operation::Delete) => Err(Error::Unsupported),
                (true, _) => Ok(Self::Old(i)),
                (false, _) => Ok(Self::New(i)),
            }
        } else if let Expr::Literal(value) = p.expr()? {
            Ok(Self::Literal(value))
        } else {
            Err(Error::Unsupported)
        }
    }

    fn value<'a>(&'a self, event: &'a Event) -> Result<&'a Value> {
        match self {
            Self::Old(i) => Ok(&event.old.as_ref().ok_or(Error::Corrupt)?[*i]),
            Self::New(i) => Ok(&event.new.as_ref().ok_or(Error::Corrupt)?[*i]),
            Self::Literal(value) => Ok(value),
        }
    }

    fn sql(&self, table: &Table) -> Result<String> {
        let name = |i: usize| ddl::ident(&table.schema.columns()[i].name);
        match self {
            Self::Old(i) => Ok(format!("OLD.{}", name(*i))),
            Self::New(i) => Ok(format!("NEW.{}", name(*i))),
            Self::Literal(value) => ddl::literal(value),
        }
    }
}

struct Condition {
    left: Source,
    op: Op,
    right: Source,
    affinity: Affinity,
}

impl Condition {
    fn parse(p: &mut Parser<'_>, table: &Table, operation: &Operation) -> Result<Self> {
        let left = Source::parse(p, table, operation)?;
        let (Source::New(i) | Source::Old(i)) = &left else {
            return Err(Error::Unsupported);
        };
        let (op, right) = if p.word("IS")? {
            let negated = p.word("NOT")?;
            p.expect_word("NULL")?;
            (
                if negated { Op::IsNotNull } else { Op::IsNull },
                Source::Literal(Value::Null),
            )
        } else {
            let Token::Compare(op) = p.bump()? else {
                return Err(Error::Unsupported);
            };
            (op, Source::parse(p, table, operation)?)
        };
        let columns = table.schema.columns();
        let affinity = match &right {
            Source::New(j) | Source::Old(j) => {
                column_comparison(columns[*i].affinity, columns[*j].affinity)
            }
            Source::Literal(_) => columns[*i].affinity,
        };
        Ok(Self {
            left,
            op,
            right,
            affinity,
        })
    }

    fn test(&self, event: &Event) -> Result<bool> {
        let left = self.left.value(event)?;
        let left = if matches!(self.right, Source::Literal(_)) {
            Cow::Borrowed(left)
        } else {
            comparison_value(self.affinity, left)
        };
        Ok(Filter {
            column: 0,
            op: self.op,
            right: comparison_value(self.affinity, self.right.value(event)?),
        }
        .test(&left))
    }
}

struct Insert {
    target: String,
    values: Vec<(usize, Source)>,
}

pub(super) struct Trigger {
    operation: Operation,
    columns: Vec<usize>,
    conditions: Vec<Condition>,
    steps: Vec<Insert>,
}

impl Trigger {
    pub(super) fn parse(
        tables: &BTreeMap<String, Table>,
        owner: &str,
        name: &str,
        sql: &str,
    ) -> Result<Self> {
        if sql.len() > MAX_SQL_BYTES {
            return Err(Error::Limit);
        }
        let mut p = Parser::new(sql)?;
        p.expect_word("CREATE")?;
        p.expect_word("TRIGGER")?;
        if !p.ident()?.eq_ignore_ascii_case(name) {
            return Err(Error::Corrupt);
        }
        p.expect_word("AFTER")?;
        let operation = if p.word("INSERT")? {
            Operation::Insert
        } else if p.word("UPDATE")? {
            Operation::Update
        } else {
            p.expect_word("DELETE")?;
            Operation::Delete
        };
        let table = tables.get(owner).ok_or(Error::Unsupported)?;
        let columns = if operation == Operation::Update && p.word("OF")? {
            table.columns(&p.list(Parser::ident)?)?
        } else {
            Vec::new()
        };
        p.expect_word("ON")?;
        if !p.ident()?.eq_ignore_ascii_case(owner) {
            return Err(Error::Corrupt);
        }
        if p.word("FOR")? {
            p.expect_word("EACH")?;
            p.expect_word("ROW")?;
        }
        let mut conditions = Vec::new();
        if p.word("WHEN")? {
            loop {
                if conditions.len() == MAX_COLUMNS {
                    return Err(Error::Limit);
                }
                conditions.push(Condition::parse(&mut p, table, &operation)?);
                if !p.word("AND")? {
                    break;
                }
            }
        }
        p.expect_word("BEGIN")?;
        let mut steps = Vec::new();
        while p.word("INSERT")? {
            p.expect_word("INTO")?;
            let target = p.ident()?.to_ascii_lowercase();
            if target == owner {
                return Err(Error::Unsupported);
            }
            let dest = tables.get(&target).ok_or(Error::Unsupported)?;
            let columns = if p.mark(b'(')? {
                let columns = dest.columns(&p.list(Parser::ident)?)?;
                p.expect_mark(b')')?;
                columns
            } else {
                (0..dest.stored).collect()
            };
            p.expect_word("VALUES")?;
            p.expect_mark(b'(')?;
            let sources = p.list(|p| Source::parse(p, table, &operation))?;
            if sources.len() != columns.len()
                || columns.iter().collect::<BTreeSet<_>>().len() != columns.len()
            {
                return Err(Error::Unsupported);
            }
            p.expect_mark(b')')?;
            p.expect_mark(b';')?;
            steps.push(Insert {
                target,
                values: columns.into_iter().zip(sources).collect(),
            });
        }
        if steps.is_empty() {
            return Err(Error::Unsupported);
        }
        p.expect_word("END")?;
        finish(p)?;
        Ok(Self {
            operation,
            columns,
            conditions,
            steps,
        })
    }

    pub(super) fn to_sql(
        &self,
        tables: &BTreeMap<String, Table>,
        name: &str,
        owner: &str,
    ) -> Result<String> {
        use ddl::ident;
        let operation = match self.operation {
            Operation::Insert => "INSERT",
            Operation::Update => "UPDATE",
            Operation::Delete => "DELETE",
        };
        let table = &tables[&owner.to_ascii_lowercase()];
        let mut sql = format!("CREATE TRIGGER {} AFTER {operation}", ident(name));
        if !self.columns.is_empty() {
            let names: Vec<_> = self
                .columns
                .iter()
                .map(|&i| ident(&table.schema.columns()[i].name))
                .collect();
            sql.push_str(" OF ");
            sql.push_str(&names.join(","));
        }
        sql.push_str(&format!(" ON {}", ident(owner)));
        for (i, condition) in self.conditions.iter().enumerate() {
            sql.push_str(if i == 0 { " WHEN " } else { " AND " });
            sql.push_str(&ddl::comparison_sql(
                &condition.left.sql(table)?,
                condition.op,
                &condition.right.sql(table)?,
            ));
        }
        sql.push_str(" BEGIN");
        for step in &self.steps {
            let dest = &tables[&step.target];
            let mut names = Vec::new();
            let mut values = Vec::new();
            for (i, source) in &step.values {
                names.push(ident(&dest.schema.columns()[*i].name));
                values.push(source.sql(table)?);
            }
            sql.push_str(&format!(
                " INSERT INTO {}({}) VALUES({});",
                ident(&step.target),
                names.join(","),
                values.join(",")
            ));
        }
        sql.push_str(" END");
        Ok(sql)
    }

    fn fire(
        &self,
        catalog: &Catalog,
        event: &Event,
        pager: &mut Pager<impl ReadAt>,
        scratch: &mut [u8],
        refs: &mut References,
    ) -> Result<()> {
        let operation = match (&event.old, &event.new) {
            (None, Some(_)) => Operation::Insert,
            (Some(_), None) => Operation::Delete,
            (Some(_), Some(_)) => Operation::Update,
            _ => return Err(Error::Corrupt),
        };
        if operation != self.operation
            || (!self.columns.is_empty()
                && !self.columns.iter().any(|i| event.assigned.contains(i)))
        {
            return Ok(());
        }
        for condition in &self.conditions {
            if !condition.test(event)? {
                return Ok(());
            }
        }
        for step in &self.steps {
            let target = &catalog.tables[&step.target];
            let mut row = target.empty_row();
            for (i, source) in &step.values {
                row[*i] = source.value(event)?.clone();
            }
            target.insert(pager, row, false, scratch, refs)?;
        }
        Ok(())
    }
}
