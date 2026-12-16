use super::*;

pub(super) enum Plan<'a> {
    Abort,
    Ignore,
    Replace,
    Upsert(Vec<(Option<u32>, UpdateSet<'a>)>),
}

pub(super) struct Existing {
    pub(super) key: i64,
    pub(super) values: Vec<Value>,
    pub(super) len: usize,
}

pub(super) enum Resolution<'a> {
    Insert,
    Skip,
    Replace,
    Update(Existing, Vec<Value>, &'a [usize]),
}

impl<'a> Plan<'a> {
    pub(super) fn bind(
        table: &Table,
        conflict: &'a Conflict,
        parameters: &'a [Value],
    ) -> Result<Self> {
        let clauses = match conflict {
            Conflict::Abort => return Ok(Self::Abort),
            Conflict::Replace => return Ok(Self::Replace),
            Conflict::Ignore => return Ok(Self::Ignore),
            Conflict::Upsert(clauses) => clauses,
        };
        let mut bound = Vec::with_capacity(clauses.len());
        for clause in clauses {
            let root = table.conflict_target(clause)?;
            let update = UpdateSet::bind(&table.schema, clause, parameters)?;
            for i in update.columns() {
                table.writable(i)?;
            }
            bound.push((root, update));
        }
        Ok(Self::Upsert(bound))
    }

    pub(super) fn inherited(conflict: &Conflict) -> &'static Plan<'static> {
        match conflict {
            Conflict::Ignore => &Plan::Ignore,
            Conflict::Replace => &Plan::Replace,
            _ => &Plan::Abort,
        }
    }

    pub(super) fn resolve(
        &self,
        table: &Table,
        reader: &mut SqliteReader<impl ReadAt, impl AsMut<[u8]>>,
        row: &[Value],
        old: Option<&[Value]>,
        scratch: &mut [u8],
    ) -> Result<Resolution<'_>> {
        if matches!(self, Self::Abort) {
            return Ok(Resolution::Insert);
        }
        match table.rules.validate(&table.schema, row) {
            Err(Error::Constraint)
                if matches!(self, Self::Ignore) && table.rules.valid_types(row) =>
            {
                return Ok(Resolution::Skip);
            }
            other => other?,
        }
        match self {
            Self::Replace => return Ok(Resolution::Replace),
            Self::Ignore => {
                for index in table.conflict_order()? {
                    if table
                        .conflict_key(reader, row, old, index, scratch)?
                        .is_some()
                    {
                        return Ok(Resolution::Skip);
                    }
                }
            }
            Self::Upsert(clauses) => {
                for (root, update) in clauses {
                    for index in table.conflict_order()? {
                        if root.is_some_and(|r| r != index.map_or(table.root, |i| i.root)) {
                            continue;
                        }
                        let Some(key) = table.conflict_key(reader, row, None, index, scratch)?
                        else {
                            continue;
                        };
                        if update.is_empty() {
                            return Ok(Resolution::Skip);
                        }
                        let hit = table
                            .existing(reader, &table.key_fields(&key)?, scratch)?
                            .ok_or(Error::Corrupt)?;
                        let Some(next) = update.apply(&hit.values, row) else {
                            return Ok(Resolution::Skip);
                        };
                        return Ok(Resolution::Update(hit, next, &update.assigned));
                    }
                }
            }
            Self::Abort => unreachable!(),
        }
        Ok(Resolution::Insert)
    }
}

impl Table {
    fn conflict_target(&self, clause: &Clause) -> Result<Option<u32>> {
        if clause.target.is_empty() {
            return Ok(None);
        }
        let columns = clause
            .target
            .iter()
            .map(|(_, name)| column_index(&self.schema, name))
            .collect::<Result<Vec<_>>>()?;
        if clause.filters.is_empty() && clause.target.iter().all(|(f, _)| *f == Transform::Column) {
            return Ok(Some(
                self.unique_key(&columns).ok_or(Error::InvalidSchema)?.root,
            ));
        }
        // Partial index predicates must match the bound expression, including literal types.
        for index in &self.indexes {
            if !index.unique || index.columns.len() != columns.len()
                || index.filters.len() != clause.filters.len()
                || !index.filters.iter().zip(&clause.filters).all(|(a,b)| {
                    a.column.eq_ignore_ascii_case(&b.column) && a.op == b.op &&
                    matches!((&a.value,&b.value), (Expr::Literal(x),Expr::Literal(y)) if x == y)
                }) {
                continue;
            }
            let mut used = vec![false; columns.len()];
            if index.columns.iter().all(|&(column, _, f)| {
                let slot = (0..columns.len())
                    .find(|&i| !used[i] && columns[i] == column && clause.target[i].0 == f);
                if let Some(i) = slot {
                    used[i] = true;
                }
                slot.is_some()
            }) {
                return Ok(Some(index.root));
            }
        }
        Err(Error::InvalidSchema)
    }

    // SQLite tests the rowid first, then unique indexes in reverse catalog
    // order. A WITHOUT ROWID primary key occupies its declared index slot.
    fn conflict_order(&self) -> Result<impl Iterator<Item = Option<&Index>>> {
        let slot = if self.schema.without_rowid {
            self.rules.primary_slot.ok_or(Error::Corrupt)?
        } else {
            self.indexes.len()
        };
        let (early, late) = self.indexes.split_at_checked(slot).ok_or(Error::Corrupt)?;
        Ok(late
            .iter()
            .rev()
            .map(Some)
            .chain(core::iter::once(None))
            .chain(early.iter().rev().map(Some))
            .filter(|idx| idx.is_none_or(|i| i.unique)))
    }

    fn conflict_key(
        &self,
        reader: &mut SqliteReader<impl ReadAt, impl AsMut<[u8]>>,
        row: &[Value],
        old: Option<&[Value]>,
        index: Option<&Index>,
        scratch: &mut [u8],
    ) -> Result<Option<Vec<Value>>> {
        let key = if let Some(index) = index {
            if !self.indexed(index, row)? {
                return Ok(None);
            }
            let values = index
                .columns
                .iter()
                .map(|&(i, _, f)| f.evaluate(&row[i]))
                .collect::<Result<Vec<_>>>()?;
            if values.iter().any(|value| **value == Value::Null) {
                return Ok(None);
            }
            let fields: Vec<_> = values
                .iter()
                .zip(&index.columns)
                .map(|(v, &(_, desc, _))| (v.as_ref(), desc))
                .collect();
            let Some(key) = reader.seek_index(
                index.root,
                scratch,
                |r| compare_prefix(r, &fields),
                |r| self.index_key(index, r),
            )?
            else {
                return Ok(None);
            };
            key
        } else {
            let fields = self.storage_key(row);
            if self.schema.without_rowid {
                if reader
                    .seek_index(
                        self.root,
                        scratch,
                        |r| compare_prefix(r, &fields),
                        |_| Ok(()),
                    )?
                    .is_none()
                {
                    return Ok(None);
                }
            } else {
                let id = integer_key(fields[0].0).ok_or(Error::Constraint)?;
                if reader
                    .scan_rowids(self.root, id..=id, false, |_| Ok(ControlFlow::Break(())))?
                    .is_continue()
                {
                    return Ok(None);
                }
            }
            fields.into_iter().map(|(v, _)| v.clone()).collect()
        };
        // Updating a row is allowed to keep its own primary and unique keys.
        if old.is_some_and(|old| {
            self.storage_key(old)
                .iter()
                .zip(&key)
                .all(|((a, _), b)| compare(a, b).is_eq())
        }) {
            return Ok(None);
        }
        Ok(Some(key))
    }

    pub(super) fn replace_conflicts(
        &self,
        pager: &mut Pager<impl ReadAt>,
        scratch: &mut [u8],
        refs: &mut References,
        row: &[Value],
        old: Option<&[Value]>,
    ) -> Result<()> {
        let mut buffer = vec![0; pager.size];
        for index in self.conflict_order()? {
            // Re-probe after each deletion. A foreign-key action can change or
            // remove the row that a subsequent unique index would have found.
            let mut reader = SqliteReader::open_wal_main(&mut *pager, &mut buffer)?;
            let Some(key) = self.conflict_key(&mut reader, row, old, index, scratch)? else {
                continue;
            };
            let hit = self
                .existing(&mut reader, &self.key_fields(&key)?, scratch)?
                .ok_or(Error::Corrupt)?;
            refs.record(self, Some(&hit.values), None, &[], false)?;
            self.write(
                pager,
                hit.key,
                Some((&hit.values, hit.len)),
                None,
                scratch.len(),
            )?;
            if self.actions {
                refs.flush(pager, scratch)?;
                if let Some(old) = old {
                    let mut reader = SqliteReader::open_wal_main(&mut *pager, &mut buffer)?;
                    let current = self.existing(&mut reader, &self.storage_key(old), scratch)?;
                    if current.is_none_or(|r| r.values != old) {
                        return Err(Error::Unsupported);
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn replace_nulls(&self, row: &mut [Value]) -> Result<()> {
        for (i, default) in &self.rules.layout.defaults {
            if *i != self.schema.primary_key()
                && row[*i] == Value::Null
                && self.rules.not_null.contains(i)
            {
                row[*i] = self.schema.columns()[*i].affinity.apply(default.clone());
                crate::model::check_value(&row[*i])?;
            }
        }
        Ok(())
    }

    fn storage_key<'a>(&self, row: &'a [Value]) -> Vec<(&'a Value, bool)> {
        if self.schema.without_rowid {
            self.rules
                .layout
                .primary
                .iter()
                .map(|&(i, desc)| (&row[i], desc))
                .collect()
        } else {
            vec![(&row[self.schema.primary_key()], false)]
        }
    }

    pub(super) fn key_fields<'a>(&self, key: &'a [Value]) -> Result<Vec<(&'a Value, bool)>> {
        if !self.schema.without_rowid {
            return Ok(vec![(key.first().ok_or(Error::Corrupt)?, false)]);
        }
        if key.len() != self.rules.layout.primary.len() {
            return Err(Error::Corrupt);
        }
        Ok(key
            .iter()
            .zip(&self.rules.layout.primary)
            .map(|(v, &(_, desc))| (v, desc))
            .collect())
    }

    // A WITHOUT ROWID secondary index omits any PK columns already present
    // as plain index terms. The remaining PK fields follow in physical order.
    fn index_key(&self, index: &Index, record: Record<'_>) -> Result<Vec<Value>> {
        let values = record.values().collect::<Result<Vec<_>>>()?;
        let mut suffix = index.columns.len();
        let mut key = Vec::new();
        if self.schema.without_rowid {
            for &(i, _) in &self.rules.layout.primary {
                let slot = index
                    .columns
                    .iter()
                    .position(|&(j, _, f)| i == j && f == Transform::Column)
                    .unwrap_or_else(|| {
                        suffix += 1;
                        suffix - 1
                    });
                key.push(values.get(slot).ok_or(Error::Corrupt)?.to_owned()?);
            }
        } else {
            let Some(SqliteValue::Integer(id)) = values.get(suffix) else {
                return Err(Error::Corrupt);
            };
            key.push(Value::Integer(*id));
            suffix += 1;
        }
        if suffix != values.len() {
            return Err(Error::Corrupt);
        }
        Ok(key)
    }

    fn existing(
        &self,
        reader: &mut SqliteReader<impl ReadAt, impl AsMut<[u8]>>,
        fields: &[(&Value, bool)],
        scratch: &mut [u8],
    ) -> Result<Option<Existing>> {
        let read = |key, record: Record<'_>| {
            Ok(Existing {
                key,
                values: self.decode(key, record)?,
                len: record.encoded_len(),
            })
        };
        if self.schema.without_rowid {
            reader.seek_index(
                self.root,
                scratch,
                |record| compare_prefix(record, fields),
                |r| read(0, r),
            )
        } else {
            let key = integer_key(fields[0].0).ok_or(Error::Corrupt)?;
            reader
                .get(self.root, key, scratch)?
                .map(|r| read(key, r))
                .transpose()
        }
    }
}
