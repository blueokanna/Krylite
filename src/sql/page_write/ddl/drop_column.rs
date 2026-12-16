use super::*;
use crate::sqlite::TextEncoding;

impl Table {
    pub(super) fn remove_field(
        &self,
        pager: &mut Pager<impl ReadAt>,
        scratch: &mut [u8],
        column: usize,
    ) -> Result<()> {
        let layout = &self.rules.layout;
        let Some(slot) = layout.slot(column) else {
            // VIRTUAL columns have no field in existing records.
            return Ok(());
        };
        let limit = scratch.len();
        let mut buffer = vec![0; pager.size * 2];
        let mut start = i64::MIN;
        let mut resume = Vec::new();
        let mut rows = Vec::new();
        loop {
            let mut reader = SqliteReader::open_wal_main(&mut *pager, &mut buffer)?;
            let mut bytes = 0usize;
            let mut collect = |id, record: Record<'_>| {
                if let Some(data) = self.without_field(record, slot, limit)? {
                    bytes = bytes.saturating_add(data.len());
                    rows.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
                    rows.push((id, data));
                    if rows.len() == 64 || bytes >= limit {
                        return Ok(ControlFlow::Break(id));
                    }
                }
                Ok(ControlFlow::Continue(()))
            };
            let more = if !resume.is_empty() {
                self.resume_primary(&mut reader, scratch, &resume, true, |r| collect(0, r))?
            } else if layout.without_rowid {
                reader.scan_index(self.root, false, scratch, |r| collect(0, r))?
            } else {
                reader.scan(self.root, start..=i64::MAX, false, scratch, collect)?
            };
            // Keys and secondary index entries are unchanged. Replacing the
            // physical record directly also avoids firing user UPDATE triggers.
            for (id, data) in rows.drain(..) {
                if layout.without_rowid {
                    let key = Record::read(&data, TextEncoding::Utf8)?
                        .values()
                        .take(layout.primary.len())
                        .map(|v| v?.to_owned())
                        .collect::<Result<Vec<_>>>()?;
                    let fields: Vec<_> = key
                        .iter()
                        .zip(&layout.primary)
                        .map(|(v, &(_, desc))| (v, desc))
                        .collect();
                    pager.change(
                        self.root,
                        Key::Prefix { fields: &fields },
                        Some(data),
                        true,
                        limit,
                    )?;
                    resume = key;
                } else {
                    pager.change(self.root, Key::Row(id), Some(data), true, limit)?;
                }
            }
            let Some(next) = more.break_value().and_then(|id| id.checked_add(1)) else {
                return Ok(());
            };
            start = next;
        }
    }

    fn without_field(
        &self,
        record: Record<'_>,
        slot: usize,
        limit: usize,
    ) -> Result<Option<Vec<u8>>> {
        let layout = &self.rules.layout;
        let pk = layout.slot(self.schema.primary_key());
        let mut fields = Vec::new();
        let mut count = 0;
        // Preserve physical storage classes, the NULL rowid placeholder and
        // absent trailing ADD COLUMN fields (which still use their defaults).
        for (i, value) in record.values().enumerate() {
            let value = value?;
            if i >= layout.physical_len()
                || Some(i) == pk && value != SqliteValue::Null
                || layout.without_rowid && i < layout.primary.len() && value == SqliteValue::Null
            {
                return Err(Error::Corrupt);
            }
            if i != slot {
                fields.push(value.to_owned()?);
            }
            count += 1;
        }
        if pk.is_some_and(|i| count <= i) || layout.without_rowid && count < layout.primary.len() {
            return Err(Error::Corrupt);
        }
        if count <= slot {
            return Ok(None);
        }
        if fields.is_empty() {
            // SQLite rejects a header without any serial types. The only stored
            // field was column zero, so materialize the first added column.
            let default = layout
                .defaults
                .iter()
                .rev()
                .find(|(i, _)| layout.slot(*i) == Some(1));
            fields.push(default.map_or(Value::Null, |(_, v)| v.clone()));
        }
        Ok(Some(encode_record(fields.iter(), limit)?))
    }
}
