use alloc::{string::String, vec, vec::Vec};

use crate::blake3;
use crate::model::{MAX_COLUMNS, MAX_NAME, MAX_VALUE, Row, State, Table, table_name};
use crate::tree::{self, Hash, Kind, Node, Tree};
use crate::{Affinity, Column, Error, Region, Result, Schema, Shared, Storage, Transaction, Value};

pub(crate) const HEADER: usize = 128;
pub(crate) const MAX_LOG_FRAME_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const LOG_MAGIC: &[u8; 8] = b"SQRWAL\0\x01";
pub(crate) const CHECKPOINT_MAGIC: &[u8; 8] = b"SQRIMG\0\x01";

pub(crate) struct Frame {
    pub(crate) len: u64,
    pub(crate) previous: u64,
    pub(crate) sequence: u64,
    pub(crate) root: Hash,
    pub(crate) digest: Hash,
}

impl Frame {
    pub(crate) fn encode(&self, magic: &[u8; 8]) -> [u8; HEADER] {
        let mut bytes = [0; HEADER];
        bytes[..8].copy_from_slice(magic);
        bytes[8..16].copy_from_slice(&self.len.to_le_bytes());
        bytes[16..24].copy_from_slice(&self.previous.to_le_bytes());
        bytes[24..32].copy_from_slice(&self.sequence.to_le_bytes());
        bytes[32..64].copy_from_slice(&self.root);
        bytes[64..96].copy_from_slice(&self.digest);
        let checksum = blake3::hash(&bytes[..96]);
        bytes[96..].copy_from_slice(checksum.as_bytes());
        bytes
    }

    pub(crate) fn decode(bytes: &[u8; HEADER], magic: &[u8; 8]) -> Result<Self> {
        if &bytes[..8] != magic || blake3::hash(&bytes[..96]).as_bytes() != &bytes[96..] {
            return Err(Error::Corrupt);
        }
        Ok(Self {
            len: u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
            previous: u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
            sequence: u64::from_le_bytes(bytes[24..32].try_into().unwrap()),
            root: bytes[32..64].try_into().unwrap(),
            digest: bytes[64..96].try_into().unwrap(),
        })
    }
}

trait Encode {
    fn bytes(&mut self, bytes: &[u8]) -> Result<()>;

    fn byte(&mut self, value: u8) -> Result<()> {
        self.bytes(&[value])
    }

    fn u32(&mut self, value: u32) -> Result<()> {
        self.bytes(&value.to_le_bytes())
    }

    fn u64(&mut self, value: u64) -> Result<()> {
        self.bytes(&value.to_le_bytes())
    }

    fn sized(&mut self, bytes: &[u8]) -> Result<()> {
        self.u32(u32::try_from(bytes.len()).map_err(|_| Error::Limit)?)?;
        self.bytes(bytes)
    }

    fn schema(&mut self, schema: &Schema) -> Result<()> {
        self.u32(schema.primary_key() as u32)?;
        self.u32(schema.columns().len() as u32)?;
        for column in schema.columns() {
            self.sized(column.name.as_bytes())?;
            self.byte(column.affinity as u8)?;
        }
        Ok(())
    }

    fn wal_table(&mut self, name: &str, schema: &Schema) -> Result<()> {
        self.byte(0)?;
        self.sized(name.as_bytes())?;
        self.schema(schema)
    }

    fn wal_change(&mut self, name: &str, key: i64, row: Option<&[Value]>) -> Result<()> {
        self.byte(if row.is_some() { 2 } else { 1 })?;
        self.sized(name.as_bytes())?;
        self.u64(key as u64)?;
        if let Some(row) = row {
            self.row(row)?;
        }
        Ok(())
    }

    fn row(&mut self, row: &[Value]) -> Result<()> {
        for value in row {
            match value {
                Value::Null => self.byte(0)?,
                Value::Integer(value) => {
                    self.byte(1)?;
                    self.u64(*value as u64)?;
                }
                Value::Real(value) => {
                    self.byte(2)?;
                    self.u64(value.to_bits())?;
                }
                Value::Text(value) => {
                    self.byte(3)?;
                    self.sized(value.as_bytes())?;
                }
                Value::Blob(value) => {
                    self.byte(4)?;
                    self.sized(value)?;
                }
            }
        }
        Ok(())
    }
}

struct BoundedVec<'a> {
    buffer: &'a mut Vec<u8>,
    end: usize,
}

impl Encode for BoundedVec<'_> {
    fn bytes(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes.len() > self.end - self.buffer.len() {
            return Err(Error::Limit);
        }
        self.buffer.extend_from_slice(bytes);
        Ok(())
    }
}

pub(crate) struct ImportBudget {
    remaining: usize,
}

impl ImportBudget {
    pub(crate) fn new(remaining: usize) -> Self {
        Self { remaining }
    }

    pub(crate) fn create_table(&mut self, name: &str, schema: &Schema) -> Result<()> {
        self.wal_table(name, schema)
    }

    pub(crate) fn insert(&mut self, name: &str, key: i64, row: &[Value]) -> Result<()> {
        self.wal_change(name, key, Some(row))
    }
}

impl Encode for ImportBudget {
    fn bytes(&mut self, bytes: &[u8]) -> Result<()> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len())
            .ok_or(Error::Limit)?;
        Ok(())
    }
}

pub(crate) fn encode_transaction(
    tx: &Transaction,
    buffer: &mut Vec<u8>,
    limit: usize,
) -> Result<()> {
    let start = buffer.len();
    let mut out = BoundedVec {
        buffer,
        end: start + limit,
    };
    let result = (|| {
        for (name, edit) in &tx.edits {
            if let Some(schema) = &edit.created {
                out.wal_table(name, schema)?;
            }
            for (&key, row) in &edit.writes {
                out.wal_change(name, key, row.as_ref().map(|leaf| leaf.row().as_ref()))?;
            }
        }
        Ok(())
    })();
    if result.is_err() {
        out.buffer.truncate(start);
    }
    result
}

struct CheckpointWriter<'a, S> {
    storage: &'a mut S,
    buffer: Vec<u8>,
    capacity: usize,
    offset: u64,
    hash: blake3::Hasher,
}

impl<S: Storage> CheckpointWriter<'_, S> {
    fn write_chunk(
        storage: &mut S,
        offset: &mut u64,
        hash: &mut blake3::Hasher,
        chunk: &[u8],
    ) -> Result<()> {
        let end = offset.checked_add(chunk.len() as u64).ok_or(Error::Limit)?;
        storage.write_all(Region::Staging, *offset, chunk)?;
        hash.update(chunk);
        *offset = end;
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if !self.buffer.is_empty() {
            Self::write_chunk(self.storage, &mut self.offset, &mut self.hash, &self.buffer)?;
            self.buffer.clear();
        }
        Ok(())
    }
}

impl<S: Storage> Encode for CheckpointWriter<'_, S> {
    fn bytes(&mut self, mut bytes: &[u8]) -> Result<()> {
        if !self.buffer.is_empty() {
            let count = bytes.len().min(self.capacity - self.buffer.len());
            let (prefix, rest) = bytes.split_at(count);
            self.buffer.extend_from_slice(prefix);
            if self.buffer.len() < self.capacity {
                return Ok(());
            }
            self.flush()?;
            bytes = rest;
        }
        let mut chunks = bytes.chunks_exact(self.capacity);
        for chunk in &mut chunks {
            Self::write_chunk(self.storage, &mut self.offset, &mut self.hash, chunk)?;
        }
        self.buffer.extend_from_slice(chunks.remainder());
        Ok(())
    }
}

fn encode_node(out: &mut impl Encode, node: &Node) -> Result<()> {
    match &node.kind {
        Kind::Leaf(row) => {
            out.byte(0)?;
            out.u64(node.min as u64)?;
            out.row(row)
        }
        Kind::Branch { left, right, .. } => {
            out.byte(1)?;
            encode_node(out, left)?;
            encode_node(out, right)
        }
    }
}

pub(crate) fn write_checkpoint<S: Storage>(
    storage: &mut S,
    state: &State,
    root: Hash,
    buffer_bytes: usize,
) -> Result<()> {
    storage.truncate(Region::Staging, 0)?;
    // Reserve the frame header so adapters can use sequential writes while staging.
    storage.write_all(Region::Staging, 0, &[0; HEADER])?;
    let mut out = CheckpointWriter {
        storage,
        buffer: Vec::with_capacity(buffer_bytes),
        capacity: buffer_bytes,
        offset: HEADER as u64,
        hash: blake3::Hasher::new(),
    };
    out.u64(state.tables.len() as u64)?;
    for (name, table) in &state.tables {
        out.sized(name.as_bytes())?;
        out.schema(&table.schema)?;
        if let Some(tree) = &table.tree {
            out.byte(1)?;
            encode_node(&mut out, tree)?;
        } else {
            out.byte(0)?;
        }
    }
    out.flush()?;
    let frame = Frame {
        len: out.offset - HEADER as u64,
        previous: 0,
        sequence: state.sequence,
        root,
        digest: *out.hash.finalize().as_bytes(),
    };
    storage.write_all(Region::Staging, 0, &frame.encode(CHECKPOINT_MAGIC))?;
    storage.sync(Region::Staging)?;
    storage.publish_checkpoint()?;
    Ok(())
}

pub(crate) struct Reader<'a, S> {
    storage: &'a mut S,
    region: Region,
    offset: u64,
    end: u64,
    buffer: &'a mut [u8],
    cursor: usize,
    available: usize,
    hash: blake3::Hasher,
}

impl<'a, S: Storage> Reader<'a, S> {
    pub(crate) fn new(
        storage: &'a mut S,
        region: Region,
        offset: u64,
        end: u64,
        buffer: &'a mut [u8],
    ) -> Self {
        Self {
            storage,
            region,
            offset,
            end,
            buffer,
            cursor: 0,
            available: 0,
            hash: blake3::Hasher::new(),
        }
    }

    fn remaining(&self) -> u64 {
        self.end - self.offset + (self.available - self.cursor) as u64
    }

    fn refill(&mut self) -> Result<()> {
        let count = (self.end - self.offset).min(self.buffer.len() as u64) as usize;
        let bytes = &mut self.buffer[..count];
        self.storage.read_exact(self.region, self.offset, bytes)?;
        self.hash.update(bytes);
        self.offset += count as u64;
        self.cursor = 0;
        self.available = count;
        Ok(())
    }

    fn bytes(&mut self, mut bytes: &mut [u8]) -> Result<()> {
        if bytes.len() as u64 > self.remaining() {
            return Err(Error::Corrupt);
        }
        while !bytes.is_empty() {
            if self.cursor == self.available {
                self.refill()?;
            }
            let count = bytes.len().min(self.available - self.cursor);
            bytes[..count].copy_from_slice(&self.buffer[self.cursor..self.cursor + count]);
            self.cursor += count;
            bytes = &mut bytes[count..];
        }
        Ok(())
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut value = [0; N];
        self.bytes(&mut value)?;
        Ok(value)
    }

    fn byte(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn sized(&mut self, limit: usize) -> Result<Vec<u8>> {
        let count = self.u32()? as usize;
        if count > limit || count as u64 > self.remaining() {
            return Err(Error::Corrupt);
        }
        let mut output = vec![0; count];
        self.bytes(&mut output)?;
        Ok(output)
    }

    fn string(&mut self, limit: usize) -> Result<String> {
        String::from_utf8(self.sized(limit)?).map_err(|_| Error::Corrupt)
    }

    fn name(&mut self) -> Result<String> {
        let name = self.string(MAX_NAME)?;
        if !matches!(table_name(&name), Ok(canonical) if canonical == name) {
            return Err(Error::Corrupt);
        }
        Ok(name)
    }

    fn schema(&mut self) -> Result<Schema> {
        let primary_key = self.u32()? as usize;
        let count = self.u32()? as usize;
        if count == 0 || count > MAX_COLUMNS || primary_key >= count {
            return Err(Error::Corrupt);
        }
        let mut columns = Vec::with_capacity(count);
        for _ in 0..count {
            let name = self.string(MAX_NAME)?;
            let affinity = match self.byte()? {
                0 => Affinity::Blob,
                1 => Affinity::Text,
                2 => Affinity::Integer,
                3 => Affinity::Real,
                4 => Affinity::Numeric,
                _ => return Err(Error::Corrupt),
            };
            columns.push(Column { name, affinity });
        }
        Schema::new(columns, primary_key).map_err(|_| Error::Corrupt)
    }

    fn row(&mut self, schema: &Schema, key: i64) -> Result<Row> {
        let mut values = Vec::with_capacity(schema.columns().len());
        for _ in schema.columns() {
            let value = match self.byte()? {
                0 => Value::Null,
                1 => Value::Integer(self.u64()? as i64),
                2 => {
                    let value = f64::from_bits(self.u64()?);
                    if value.is_nan() {
                        return Err(Error::Corrupt);
                    }
                    Value::Real(value)
                }
                3 => Value::Text(self.string(MAX_VALUE)?),
                4 => Value::Blob(self.sized(MAX_VALUE)?),
                _ => return Err(Error::Corrupt),
            };
            values.push(value);
        }
        if values[schema.primary_key()] != Value::Integer(key) {
            return Err(Error::Corrupt);
        }
        Ok(Shared::from(values))
    }

    fn node(&mut self, depth: u8, schema: &Schema) -> Result<Shared<Node>> {
        match self.byte()? {
            0 => {
                let key = self.u64()? as i64;
                Ok(tree::leaf(key, self.row(schema, key)?))
            }
            1 if depth < 64 => {
                let left = self.node(depth + 1, schema)?;
                let right = self.node(depth + 1, schema)?;
                tree::join_checkpoint(left, right).ok_or(Error::Corrupt)
            }
            _ => Err(Error::Corrupt),
        }
    }

    fn table_tree(&mut self, schema: &Schema) -> Result<Tree> {
        match self.byte()? {
            0 => Ok(None),
            1 => self.node(0, schema).map(Some),
            _ => Err(Error::Corrupt),
        }
    }

    pub(crate) fn checkpoint(&mut self, state: &mut State) -> Result<()> {
        let tables = self.u64()?;
        for _ in 0..tables {
            let name = self.name()?;
            let schema = Shared::new(self.schema()?);
            let tree = self.table_tree(&schema)?;
            if state
                .tables
                .insert(name, Shared::new(Table { schema, tree }))
                .is_some()
            {
                return Err(Error::Corrupt);
            }
        }
        Ok(())
    }

    pub(crate) fn replay(&mut self, state: &mut State) -> Result<()> {
        // A frame can mix tables and repeat keys across transactions. Only merge
        // increasing runs, preserving operation order with bounded scratch space.
        const RUN: usize = 256;
        let mut changes: Vec<(i64, Tree)> = Vec::new();
        let mut active = String::new();
        let flush = |state: &mut State, name: &str, changes: &mut Vec<(i64, Tree)>| -> Result<()> {
            if !changes.is_empty() {
                let table = Shared::make_mut(state.tables.get_mut(name).ok_or(Error::Corrupt)?);
                table.tree = tree::merge(table.tree.as_ref(), changes);
                changes.clear();
            }
            Ok(())
        };
        while self.remaining() != 0 {
            let opcode = self.byte()?;
            let name = self.name()?;
            match opcode {
                0 => {
                    let schema = Shared::new(self.schema()?);
                    if state
                        .tables
                        .insert(name, Shared::new(Table { schema, tree: None }))
                        .is_some()
                    {
                        return Err(Error::Corrupt);
                    }
                }
                1 | 2 => {
                    let key = self.u64()? as i64;
                    if name != active
                        || changes.len() == RUN
                        || changes.last().is_some_and(|(prev, _)| *prev >= key)
                    {
                        flush(state, &active, &mut changes)?;
                        active = name;
                    }
                    let table = state.tables.get(&active).ok_or(Error::Corrupt)?;
                    let change = if opcode == 2 {
                        Some(tree::leaf(key, self.row(&table.schema, key)?))
                    } else {
                        None
                    };
                    changes.push((key, change));
                }
                _ => return Err(Error::Corrupt),
            }
        }
        flush(state, &active, &mut changes)
    }

    pub(crate) fn skip(&mut self) -> Result<()> {
        while self.offset < self.end {
            self.refill()?;
        }
        self.cursor = self.available;
        Ok(())
    }

    pub(crate) fn finish(self, digest: &Hash) -> Result<()> {
        if self.remaining() != 0 || self.hash.finalize().as_bytes() != digest {
            return Err(Error::Corrupt);
        }
        Ok(())
    }
}
