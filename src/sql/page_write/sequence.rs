use super::*;

pub(super) const NAME: &str = "sqlite_sequence";
pub(super) const SQL: &str = "CREATE TABLE sqlite_sequence(name,seq)";

pub(super) struct Sequence {
    pub(super) root: u32,
    pub(super) name: String,
}

#[derive(Clone, Copy)]
pub(super) struct Slot {
    rowid: Option<i64>,
    last: i64,
    pub(super) high: i64,
}

impl Sequence {
    pub(super) fn read<S: ReadAt, B: AsMut<[u8]>>(
        &self,
        reader: &mut SqliteReader<S, B>,
        scratch: &mut [u8],
    ) -> Result<Slot> {
        let mut slot = Slot {
            rowid: None,
            last: 0,
            high: 0,
        };
        let _ = reader.scan(
            self.root,
            i64::MIN..=i64::MAX,
            false,
            scratch,
            |id, record| {
                slot.last = id;
                let mut fields = record.values();
                let name = fields.next().ok_or(Error::Corrupt)??;
                let seq = fields.next().ok_or(Error::Corrupt)??;
                if fields.next().is_some() {
                    return Err(Error::Corrupt);
                }
                if let SqliteValue::Text(bytes, _) = name
                    && bytes == self.name.as_bytes()
                {
                    let SqliteValue::Integer(high) = seq else {
                        return Err(Error::Unsupported);
                    };
                    if slot.rowid.replace(id).is_some() {
                        return Err(Error::Unsupported);
                    }
                    slot.high = high;
                }
                Ok(ControlFlow::<()>::Continue(()))
            },
        )?;
        Ok(slot)
    }

    pub(super) fn advance(
        &self,
        pager: &mut Pager<impl ReadAt>,
        slot: Slot,
        key: i64,
        limit: usize,
    ) -> Result<Slot> {
        if slot.rowid.is_some() && key <= slot.high {
            return Ok(slot);
        }
        let id = match slot.rowid {
            Some(id) => id,
            None => slot.last.checked_add(1).ok_or(Error::Limit)?,
        };
        let high = key.max(slot.high);
        let data = record(&self.name, high, limit)?;
        pager.change(
            self.root,
            Key::Row(id),
            Some(data),
            slot.rowid.is_some(),
            limit,
        )?;
        Ok(Slot {
            rowid: Some(id),
            high,
            ..slot
        })
    }

    pub(super) fn rename_or_drop(
        &self,
        pager: &mut Pager<impl ReadAt>,
        name: Option<&str>,
        scratch: &mut [u8],
    ) -> Result<()> {
        let size = pager.size;
        let mut reader = SqliteReader::open_wal_main(&mut *pager, vec![0; size])?;
        let slot = self.read(&mut reader, scratch)?;
        if let Some(id) = slot.rowid {
            let data = name
                .map(|s| record(s, slot.high, scratch.len()))
                .transpose()?;
            pager.change(self.root, Key::Row(id), data, true, scratch.len())?;
        }
        Ok(())
    }
}

fn record(name: &str, high: i64, limit: usize) -> Result<Vec<u8>> {
    encode_record(
        [Value::Text(name.into()), Value::Integer(high)].iter(),
        limit,
    )
}
