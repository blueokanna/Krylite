use super::*;

mod trigger;
pub(super) use trigger::Trigger;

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
    lookup: UniqueKey,
    actions: Actions,
}

enum RowSelection<'a> {
    Statement(RangeInclusive<i64>, &'a [Filter<'a>]),
    Matching(&'a dyn Fn(&[Value]) -> Result<bool>),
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
        visit: impl FnMut(i64, Vec<Value>, usize) -> Result<()>,
    ) -> Result<()> {
        self.visit_rows(
            pager,
            scratch,
            RowSelection::Statement(i64::MIN..=i64::MAX, &[]),
            visit,
        )
    }

    fn visit_rows(
        &self,
        pager: &mut Pager<impl ReadAt>,
        scratch: &mut [u8],
        selection: RowSelection<'_>,
        mut visit: impl FnMut(i64, Vec<Value>, usize) -> Result<()>,
    ) -> Result<()> {
        let (keys, filters) = match &selection {
            RowSelection::Statement(keys, filters) => (keys.clone(), *filters),
            RowSelection::Matching(_) => (i64::MIN..=i64::MAX, &[][..]),
        };
        if keys.is_empty() {
            return Ok(());
        }
        let size = pager.size;
        let mut reader = SqliteReader::open_wal_main(pager, vec![0; size * 2])?;
        let mut read = |id, record: Record<'_>| {
            let row = self.decode(id, record)?;
            let selected = match &selection {
                RowSelection::Statement(_, filters) => matches(filters, &row),
                RowSelection::Matching(test) => test(&row)?,
            };
            if selected {
                visit(id, row, record.encoded_len())?;
            }
            Ok(ControlFlow::<()>::Continue(()))
        };
        if self.schema.without_rowid {
            let _ = self.rules.layout.scan_primary(
                self.root,
                &mut reader,
                filters,
                false,
                scratch,
                |record| read(0, record),
            )?;
        } else {
            let _ = reader.scan(self.root, keys, false, scratch, read)?;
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
                if from.len() != to.len() || to.is_empty() {
                    return Err(Error::Unsupported);
                }
                let lookup = parent.unique_key(&to).ok_or(Error::Unsupported)?;
                links.push(Link {
                    child: name.clone(),
                    parent: reference.parent.clone(),
                    from,
                    to,
                    lookup,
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
                .iter()
                .filter(|(owner, _)| !owner.eq_ignore_ascii_case(name))
                .flat_map(|(_, t)| &t.triggers)
                .any(|trigger| trigger.writes(name))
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
        let size = pager.size;
        let mut reader = SqliteReader::open_wal_main(&mut *pager, vec![0; size * 2])?;
        let mut fields = Vec::with_capacity(self.lookup.order.len());
        for (key, present) in keys.iter().zip(&mut found) {
            if self.lookup.order.is_empty() {
                if let Some(id) = integer_key(&key[0]) {
                    *present = reader
                        .scan_rowids(parent.root, id..=id, false, |_| Ok(ControlFlow::Break(())))?
                        .is_break();
                }
            } else {
                fields.clear();
                fields.extend(self.lookup.order.iter().map(|&(i, desc)| (&key[i], desc)));
                *present = reader
                    .seek_index(
                        self.lookup.root,
                        scratch,
                        |r| compare_prefix(r, &fields),
                        |_| Ok(()),
                    )?
                    .is_some();
            }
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
        // Foreign-key actions enforce their own constraints even under OR IGNORE.
        let outer = core::mem::replace(&mut refs.trigger_plan, &conflict::Plan::Abort);
        child.change_rows(
            pager,
            scratch,
            refs,
            &self.from,
            RowSelection::Matching(&|row| {
                let matched = self
                    .child_key(parent, row)
                    .is_some_and(|v| key_order(&v, &key).is_eq());
                if matched && action == OnChange::Restrict {
                    return Err(Error::Constraint);
                }
                Ok(matched)
            }),
            |row| {
                if action == OnChange::Cascade && event.new.is_none() {
                    return Ok(None);
                }
                let mut updated = row.to_vec();
                for (&i, &j) in self.from.iter().zip(&self.to) {
                    child.writable(i)?;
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
                Ok(Some(updated))
            },
        )?;
        refs.trigger_plan = outer;
        Ok(())
    }
}

struct Event {
    root: u32,
    after: bool,
    old: Option<Vec<Value>>,
    new: Option<Vec<Value>>,
    assigned: Vec<usize>,
}

type Checks = BTreeMap<usize, Vec<Vec<Value>>>;

pub(super) struct References<'a> {
    catalog: &'a Catalog,
    queue: Vec<Event>,
    active: Vec<(u32, usize)>,
    checks: Checks,
    pub(super) sequences: BTreeMap<u32, sequence::Slot>,
    pub(super) trigger_plan: &'static conflict::Plan<'static>,
    depth: usize,
    events: usize,
}

impl<'a> References<'a> {
    pub(super) fn new(catalog: &'a Catalog) -> Self {
        Self {
            catalog,
            queue: Vec::new(),
            active: Vec::new(),
            checks: BTreeMap::new(),
            sequences: BTreeMap::new(),
            trigger_plan: &conflict::Plan::Abort,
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
        let mut after = false;
        for trigger in table.triggers.iter().rev() {
            after |= trigger.before(old, new, assigned)?;
        }
        self.record(table, old, new, assigned, after)
    }

    pub(super) fn record(
        &mut self,
        table: &Table,
        old: Option<&[Value]>,
        new: Option<&[Value]>,
        assigned: &[usize],
        after: bool,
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
        if (table.actions && old.is_some()) || after {
            // Bound fan-out as well as depth for mutually dependent triggers.
            if self.depth >= 32 || self.events >= 16_384 {
                return Err(Error::Limit);
            }
            self.events += 1;
            self.queue.push(Event {
                root: table.root,
                after,
                old: old.map(<[Value]>::to_vec),
                new: new.map(<[Value]>::to_vec),
                assigned: assigned.to_vec(),
            });
        }
        Ok(())
    }

    pub(super) fn flush(
        &mut self,
        pager: &mut Pager<impl ReadAt>,
        scratch: &mut [u8],
    ) -> Result<()> {
        if self.queue.is_empty() {
            return Ok(());
        }
        let catalog = self.catalog;
        self.depth += 1;
        // Nested writes drain their own events before the next row or trigger step.
        for event in core::mem::take(&mut self.queue) {
            for link in &catalog.links {
                if catalog.tables[&link.parent].root == event.root {
                    link.cascade(catalog, &event, pager, scratch, self)?;
                }
            }
            if !event.after {
                continue;
            }
            let table = catalog
                .tables
                .values()
                .find(|t| t.root == event.root)
                .ok_or(Error::Corrupt)?;
            for (index, trigger) in table.triggers.iter().enumerate().rev() {
                // SQLite defaults to recursive_triggers=OFF. Other triggers still run.
                let id = (event.root, index);
                if !self.active.contains(&id) {
                    self.active.push(id);
                    trigger.fire(&event, pager, scratch, self)?;
                    self.active.pop();
                }
            }
        }
        self.depth -= 1;
        Ok(())
    }

    pub(super) fn finish(
        mut self,
        pager: &mut Pager<impl ReadAt>,
        scratch: &mut [u8],
    ) -> Result<Checks> {
        self.flush(pager, scratch)?;
        let catalog = self.catalog;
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

impl Table {
    pub(super) fn modify_with_effects(
        &self,
        pager: &mut Pager<impl ReadAt>,
        scratch: &mut [u8],
        refs: &mut References,
        (keys, filters): (RangeInclusive<i64>, &[Filter<'_>]),
        assignments: Option<&[(usize, &Value)]>,
        assigned: &[usize],
    ) -> Result<u64> {
        self.change_rows(
            pager,
            scratch,
            refs,
            assigned,
            RowSelection::Statement(keys, filters),
            |row| {
                let Some(set) = assignments else {
                    return Ok(None);
                };
                let mut updated = row.to_vec();
                for &(i, value) in set {
                    updated[i] = value.clone();
                }
                Ok(Some(updated))
            },
        )
    }

    // Freeze the set of keys before writing. A nested trigger may delete or
    // update a later match, so read its current image when the key is visited.
    fn change_rows(
        &self,
        pager: &mut Pager<impl ReadAt>,
        scratch: &mut [u8],
        refs: &mut References,
        assigned: &[usize],
        selection: RowSelection<'_>,
        change: impl Fn(&[Value]) -> Result<Option<Vec<Value>>>,
    ) -> Result<u64> {
        enum RowKey {
            Id(i64),
            Primary(Vec<Value>),
        }
        let primary = &self.rules.layout.primary;
        let mut keys = Vec::new();
        self.visit_rows(pager, scratch, selection, |id, row, _| {
            keys.push(if self.schema.without_rowid {
                RowKey::Primary(primary.iter().map(|&(i, _)| row[i].clone()).collect())
            } else {
                RowKey::Id(id)
            });
            Ok(())
        })?;
        if keys.is_empty() {
            return Ok(0);
        }
        let mut changed = 0;
        let mut buffer = vec![0; pager.size * 2];
        for key in keys {
            let mut reader = SqliteReader::open_wal_main(&mut *pager, &mut buffer)?;
            let (id, old, len) = match key {
                RowKey::Id(id) => {
                    let Some(record) = reader.get(self.root, id, scratch)? else {
                        continue;
                    };
                    (id, self.decode(id, record)?, record.encoded_len())
                }
                RowKey::Primary(key) => {
                    let fields: Vec<_> = key
                        .iter()
                        .zip(primary)
                        .map(|(value, &(_, desc))| (value, desc))
                        .collect();
                    let current = reader.seek_index(
                        self.root,
                        scratch,
                        |record| compare_prefix(record, &fields),
                        |record| Ok((0, self.decode(0, record)?, record.encoded_len())),
                    )?;
                    let Some(current) = current else { continue };
                    current
                }
            };
            let prior = Some((old.as_slice(), len));
            if let Some(updated) = change(&old)? {
                let key =
                    integer_key(&updated[self.schema.primary_key()]).ok_or(Error::Constraint)?;
                let mut new = self.updated_row(updated, key)?;
                let mut after = false;
                for trigger in self.triggers.iter().rev() {
                    after |= trigger.before(Some(&old), Some(&new), assigned)?;
                }
                if matches!(refs.trigger_plan, conflict::Plan::Replace) {
                    self.replace_nulls(&mut new)?;
                    self.rules.layout.compute(&self.schema, &mut new, false)?;
                }
                match refs
                    .trigger_plan
                    .resolve(self, &mut reader, &new, Some(&old), scratch)?
                {
                    conflict::Resolution::Skip => continue,
                    conflict::Resolution::Replace => {
                        self.replace_conflicts(pager, scratch, refs, &new, Some(&old))?;
                    }
                    conflict::Resolution::Insert => {}
                    conflict::Resolution::Update(..) => return Err(Error::Corrupt),
                }
                refs.record(self, Some(&old), Some(&new), assigned, after)?;
                if key == id {
                    self.write(pager, id, prior, Some(&new), scratch.len())?;
                } else {
                    self.write(pager, id, prior, None, scratch.len())?;
                    self.write(pager, key, None, Some(&new), scratch.len())?;
                }
            } else {
                refs.note(self, Some(&old), None, &[])?;
                self.write(pager, id, prior, None, scratch.len())?;
            }
            refs.flush(pager, scratch)?;
            changed += 1;
        }
        Ok(changed)
    }
}
