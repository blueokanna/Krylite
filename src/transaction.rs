use alloc::{
    collections::{BTreeMap, BTreeSet},
    string::String,
    vec::Vec,
};
use core::ops::{ControlFlow, RangeInclusive};

use crate::model::{Bounds, Row, State, Table, integer_key, table_name};
use crate::tree::{self, Tree};
use crate::{Error, Result, Schema, Shared, Snapshot, Value};

pub(crate) struct TableEdit {
    pub(crate) created: Option<Shared<Schema>>,
    pub(crate) writes: BTreeMap<i64, Tree>,
    tree: Tree,
    materialized: bool,
    maximum: Option<i64>,
    points: BTreeSet<i64>,
    ranges: BTreeSet<Bounds>,
}

impl TableEdit {
    fn new(created: Option<Shared<Schema>>, tree: Tree) -> Self {
        Self {
            created,
            writes: BTreeMap::new(),
            maximum: tree.as_ref().map(|root| root.max),
            materialized: false,
            tree,
            points: BTreeSet::new(),
            ranges: BTreeSet::new(),
        }
    }

    fn get(&self, key: i64) -> Option<&Row> {
        match self.writes.get(&key) {
            Some(change) => change.as_ref().map(|leaf| leaf.row()),
            None => tree::get(&self.tree, key),
        }
    }

    fn view(&mut self) -> &Tree {
        if !self.materialized && !self.writes.is_empty() {
            let changes: Vec<_> = self
                .writes
                .iter()
                .map(|(&key, leaf)| (key, leaf.clone()))
                .collect();
            self.tree = tree::merge(self.tree.as_ref(), &changes);
            self.materialized = true;
        }
        &self.tree
    }

    fn write(&mut self, key: i64, change: Tree) {
        if self.materialized {
            self.tree = tree::set(&self.tree, key, &change);
        }
        let deleting_max = change.is_none() && self.maximum == Some(key);
        if change.is_some() {
            self.maximum = Some(self.maximum.map_or(key, |max| max.max(key)));
        }
        self.writes.insert(key, change);
        if deleting_max {
            self.maximum = self.view().as_ref().map(|root| root.max);
        }
    }

    fn finish(self, current: &Tree, unchanged: bool) -> Tree {
        if unchanged && self.materialized {
            return self.tree;
        }
        let changes: Vec<_> = self.writes.into_iter().collect();
        tree::merge(current.as_ref(), &changes)
    }

    fn apply_sorted(&mut self, changes: Vec<(i64, Tree)>) {
        if self.materialized {
            self.tree = tree::merge(self.tree.as_ref(), &changes);
            self.maximum = self.tree.as_ref().map(|root| root.max);
            self.writes.extend(changes);
        } else {
            for (key, change) in changes {
                self.write(key, change);
            }
        }
    }
}

/// An optimistic transaction with read-your-writes and serializable commit validation.
/// Merkle roots over the observed key intervals detect phantoms at commit.
pub struct Transaction {
    pub(crate) base: Snapshot,
    pub(crate) edits: BTreeMap<String, TableEdit>,
    absent: BTreeSet<String>,
}

impl Transaction {
    pub(crate) fn new(base: Snapshot) -> Self {
        Self {
            base,
            edits: BTreeMap::new(),
            absent: BTreeSet::new(),
        }
    }

    pub fn create_table(&mut self, name: &str, schema: Schema) -> Result<()> {
        let name = table_name(name)?;
        if self.base.state().tables.contains_key(name.as_ref())
            || self.edits.contains_key(name.as_ref())
        {
            return Err(Error::AlreadyExists);
        }
        self.edits.insert(
            name.into_owned(),
            TableEdit::new(Some(Shared::new(schema)), None),
        );
        Ok(())
    }

    pub fn schema(&mut self, table: &str) -> Result<&Schema> {
        self.schema_handle(table).map(Shared::as_ref)
    }

    fn schema_handle(&mut self, table: &str) -> Result<&Shared<Schema>> {
        let name = table_name(table)?;
        if let Some(schema) = self
            .edits
            .get(name.as_ref())
            .and_then(|edit| edit.created.as_ref())
        {
            return Ok(schema);
        }
        if let Some(table) = self.base.state().tables.get(name.as_ref()) {
            return Ok(&table.schema);
        }
        self.absent.insert(name.into_owned());
        Err(Error::NoSuchTable)
    }

    fn edit(&mut self, table: &str) -> Result<&mut TableEdit> {
        let name = table_name(table)?;
        if !self.edits.contains_key(name.as_ref()) {
            let Some(table) = self.base.state().tables.get(name.as_ref()) else {
                self.absent.insert(name.into_owned());
                return Err(Error::NoSuchTable);
            };
            return Ok(self
                .edits
                .entry(name.into_owned())
                .or_insert_with(|| TableEdit::new(None, table.tree.clone())));
        }
        Ok(self
            .edits
            .get_mut(name.as_ref())
            .expect("existing transaction edit"))
    }

    pub fn get(&mut self, table: &str, key: i64) -> Result<Option<&[Value]>> {
        let edit = self.edit(table)?;
        edit.points.insert(key);
        Ok(edit.get(key).map(Shared::as_ref))
    }

    pub fn scan<B>(
        &mut self,
        table: &str,
        keys: RangeInclusive<i64>,
        descending: bool,
        mut visit: impl FnMut(i64, &[Value]) -> ControlFlow<B>,
    ) -> Result<ControlFlow<B>> {
        let edit = self.edit(table)?;
        let bounds: Bounds = keys.into();
        let fresh = edit.ranges.insert(bounds);
        let mut stopped_at = None;
        let result = tree::scan(edit.view(), bounds, descending, &mut |key, row| {
            let result = visit(key, row);
            if result.is_break() {
                stopped_at = Some(key);
            }
            result
        });
        if let Some(key) = stopped_at.filter(|_| fresh) {
            // Preserve the full interval during the callback and if it unwinds.
            edit.ranges.remove(&bounds);
            edit.ranges.insert(if descending {
                Bounds {
                    start: key,
                    ..bounds
                }
            } else {
                Bounds { end: key, ..bounds }
            });
        }
        Ok(result)
    }

    pub fn count(&mut self, table: &str) -> Result<u64> {
        self.count_range(table, i64::MIN..=i64::MAX)
    }

    /// Count keys and validate the same interval for phantoms at commit.
    pub fn count_range(&mut self, table: &str, keys: RangeInclusive<i64>) -> Result<u64> {
        let edit = self.edit(table)?;
        let bounds = keys.into();
        edit.ranges.insert(bounds);
        Ok(tree::count(edit.view(), bounds))
    }

    pub fn insert(&mut self, table: &str, values: Vec<Value>) -> Result<i64> {
        self.put(table, values, false)
    }

    pub fn replace(&mut self, table: &str, values: Vec<Value>) -> Result<i64> {
        self.put(table, values, true)
    }

    fn put(&mut self, table: &str, values: Vec<Value>, replace: bool) -> Result<i64> {
        let schema = self.schema_handle(table)?.clone();
        let value = values
            .get(schema.primary_key())
            .ok_or(Error::InvalidValue)?;
        let edit = self.edit(table)?;
        let key = insert_key(value, edit.maximum, &mut edit.ranges)?;
        let row = schema.make_row(values, key)?;
        edit.points.insert(key);
        if !replace && edit.get(key).is_some() {
            return Err(Error::Constraint);
        }
        edit.write(key, Some(tree::leaf(key, row)));
        Ok(key)
    }

    pub(crate) fn upsert_many(
        &mut self,
        table: &str,
        rows: Vec<Vec<Value>>,
        update: impl Fn(&[Value], &[Value]) -> Option<Vec<Value>>,
    ) -> Result<u64> {
        let schema = self.schema_handle(table)?.clone();
        let pk = schema.primary_key();
        let edit = self.edit(table)?;
        // A moved key can free the previous maximum for a later VALUES row.
        // Stage against a private persistent root until every row succeeds.
        let mut root = edit.view().clone();
        let mut writes = BTreeMap::new();
        let mut count = 0;
        for values in rows {
            let maximum = root.as_ref().map(|node| node.max);
            let key = insert_key(
                values.get(pk).ok_or(Error::InvalidValue)?,
                maximum,
                &mut edit.ranges,
            )?;
            let excluded = schema.make_row(values, key)?;
            edit.points.insert(key);
            let (dest, row) = if let Some(old) = tree::get(&root, key) {
                let Some(values) = update(old, &excluded) else {
                    continue;
                };
                let dest = integer_key(&values[pk]).ok_or(Error::Constraint)?;
                if dest != key {
                    edit.points.insert(dest);
                    if tree::get(&root, dest).is_some() {
                        return Err(Error::Constraint);
                    }
                    root = tree::set(&root, key, &None);
                    writes.insert(key, None);
                }
                (dest, schema.make_row(values, dest)?)
            } else {
                (key, excluded)
            };
            count += 1;
            let leaf = Some(tree::leaf(dest, row));
            root = tree::set(&root, dest, &leaf);
            writes.insert(dest, leaf);
        }
        edit.maximum = root.as_ref().map(|node| node.max);
        edit.tree = root;
        edit.materialized = true;
        edit.writes.extend(writes);
        Ok(count)
    }

    pub(crate) fn put_many(
        &mut self,
        table: &str,
        rows: Vec<Vec<Value>>,
        replace: bool,
        ignore: bool,
    ) -> Result<u64> {
        let schema = self.schema_handle(table)?.clone();
        let edit = self.edit(table)?;
        let mut maximum = edit.maximum;
        let mut writes = BTreeMap::new();
        let mut count = 0;
        for values in rows {
            let value = values
                .get(schema.primary_key())
                .ok_or(Error::InvalidValue)?;
            let key = insert_key(value, maximum, &mut edit.ranges)?;
            let row = schema.make_row(values, key)?;
            edit.points.insert(key);
            if !replace && (writes.contains_key(&key) || edit.get(key).is_some()) {
                if ignore {
                    continue;
                }
                return Err(Error::Constraint);
            }
            count += 1;
            maximum = Some(maximum.map_or(key, |max| max.max(key)));
            writes.insert(key, Some(tree::leaf(key, row)));
        }
        edit.apply_sorted(writes.into_iter().collect());
        Ok(count)
    }

    pub(crate) fn rekey(
        &mut self,
        table: &str,
        keys: RangeInclusive<i64>,
        matches: impl Fn(&[Value]) -> bool,
        assignments: &[(usize, &Value)],
        ignore: bool,
        replace: bool,
    ) -> Result<u64> {
        if keys.is_empty() {
            return Ok(0);
        }
        let schema = self.schema_handle(table)?.clone();
        let mut selected = Vec::new();
        let _ = self.scan(table, keys, false, |id, row| {
            if matches(row) {
                selected.push(id);
            }
            ControlFlow::<()>::Continue(())
        })?;
        let edit = self.edit(table)?;
        let mut root = edit.view().clone();
        let mut writes = BTreeMap::new();
        let mut count = 0;
        // A replacement can overwrite a key that is still scheduled to run.
        for id in selected {
            let Some(current) = tree::get(&root, id) else {
                continue;
            };
            let mut next = current.to_vec();
            for &(column, value) in assignments {
                next[column] = value.clone();
            }
            let key = integer_key(&next[schema.primary_key()]).ok_or(Error::Constraint)?;
            let row = schema.make_row(next, key)?;
            if key != id {
                edit.points.insert(key);
                if !replace && tree::get(&root, key).is_some() {
                    if ignore {
                        continue;
                    }
                    return Err(Error::Constraint);
                }
                root = tree::set(&root, id, &None);
                writes.insert(id, None);
            }
            let leaf = Some(tree::leaf(key, row));
            root = tree::set(&root, key, &leaf);
            writes.insert(key, leaf);
            count += 1;
        }
        edit.maximum = root.as_ref().map(|node| node.max);
        edit.tree = root;
        edit.materialized = true;
        edit.writes.extend(writes);
        Ok(count)
    }

    /// Resolve all matches against the pre-statement view. Publish changes to the
    /// transaction only after every replacement has passed affinity and size checks.
    pub(crate) fn modify(
        &mut self,
        table: &str,
        keys: RangeInclusive<i64>,
        matches: impl Fn(&[Value]) -> bool,
        assignments: Option<&[(usize, &Value)]>,
    ) -> Result<u64> {
        if keys.is_empty() {
            return Ok(0);
        }
        let schema = self.schema_handle(table)?.clone();
        let mut changes = Vec::new();
        let mut stage = |key, row: &[Value]| {
            if matches(row) {
                let change = if let Some(assignments) = assignments {
                    let mut next = row.to_vec();
                    for &(column, value) in assignments {
                        next[column] = value.clone();
                    }
                    match schema.make_row(next, key) {
                        Ok(row) => Some(tree::leaf(key, row)),
                        Err(error) => return ControlFlow::Break(error),
                    }
                } else {
                    None
                };
                changes.push((key, change));
            }
            ControlFlow::Continue(())
        };
        let status = if keys.start() == keys.end() {
            let key = *keys.start();
            self.get(table, key)?
                .map_or(ControlFlow::Continue(()), |row| stage(key, row))
        } else {
            self.scan(table, keys, false, stage)?
        };
        if let ControlFlow::Break(error) = status {
            return Err(error);
        }
        let count = changes.len() as u64;
        self.edit(table)?.apply_sorted(changes);
        Ok(count)
    }

    pub fn delete(&mut self, table: &str, key: i64) -> Result<bool> {
        let edit = self.edit(table)?;
        edit.points.insert(key);
        if edit.get(key).is_none() {
            return Ok(false);
        }
        edit.write(key, None);
        Ok(true)
    }

    pub(crate) fn dirty(&self) -> bool {
        self.edits
            .values()
            .any(|edit| edit.created.is_some() || !edit.writes.is_empty())
    }

    pub(crate) fn validate(&self, candidate: &State) -> Result<()> {
        if self
            .absent
            .iter()
            .any(|name| candidate.tables.contains_key(name))
        {
            return Err(Error::Conflict);
        }
        for (name, edit) in &self.edits {
            let current = candidate.tables.get(name);
            if edit.created.is_some() {
                if current.is_some() {
                    return Err(Error::Conflict);
                }
                continue;
            }
            let current = current.ok_or(Error::Conflict)?;
            let old = &self.base.state().tables[name];
            if Shared::ptr_eq(old, current) {
                continue;
            }
            if edit.ranges.iter().any(|&bounds| {
                tree::range_root(&old.tree, bounds) != tree::range_root(&current.tree, bounds)
            }) || !tree::points_unchanged(&old.tree, &current.tree, &edit.points)
            {
                return Err(Error::Conflict);
            }
        }
        Ok(())
    }

    pub(crate) fn apply(self, candidate: &mut State) {
        for (name, mut edit) in self.edits {
            if let Some(schema) = edit.created.take() {
                candidate.tables.insert(
                    name,
                    Shared::new(Table {
                        schema,
                        tree: edit.finish(&None, true),
                    }),
                );
            } else if !edit.writes.is_empty() {
                let current = candidate.tables.get_mut(&name).expect("validated table");
                let unchanged = Shared::ptr_eq(&self.base.state().tables[&name], current);
                let tree = edit.finish(&current.tree, unchanged);
                Shared::make_mut(current).tree = tree;
            }
        }
    }
}

fn insert_key(value: &Value, maximum: Option<i64>, ranges: &mut BTreeSet<Bounds>) -> Result<i64> {
    if !matches!(value, Value::Null) {
        return integer_key(value).ok_or(Error::InvalidValue);
    }
    ranges.insert(Bounds {
        start: maximum.unwrap_or(i64::MIN),
        end: i64::MAX,
    });
    match maximum {
        None => Ok(1),
        Some(max) => max.checked_add(1).ok_or(Error::Limit),
    }
}
