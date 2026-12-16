use alloc::{collections::BTreeSet, vec, vec::Vec};
use core::cmp::Ordering;

use super::pager::{Pager, Pointer};
use super::{
    DATABASE_HEADER, MAX_PAYLOAD, ReadAt, Record, SqliteValue, TextEncoding, be16, be32,
    local_payload, payload_bytes, put_varint, take_varint,
};
use crate::{Error, Result, Value, sql::compare};

pub(crate) enum Key<'a> {
    Row(i64),
    Index {
        fields: &'a [(&'a Value, bool)],
        unique: bool,
    },
    Prefix {
        fields: &'a [(&'a Value, bool)],
    },
}

impl Key<'_> {
    fn index(&self) -> bool {
        !matches!(self, Self::Row(_))
    }
}

// Short separators and index records stay in the node's single allocation.
enum Cell {
    Inline { len: u8, data: [u8; 22] },
    Large(Vec<u8>),
}

impl Cell {
    fn copy(bytes: &[u8]) -> Self {
        let mut data = [0; 22];
        if bytes.len() > data.len() {
            return Self::Large(bytes.to_vec());
        }
        data[..bytes.len()].copy_from_slice(bytes);
        Self::Inline {
            len: bytes.len() as u8,
            data,
        }
    }
}

impl core::ops::Deref for Cell {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Self::Inline { len, data } => &data[..usize::from(*len)],
            Self::Large(bytes) => bytes,
        }
    }
}

impl core::ops::DerefMut for Cell {
    fn deref_mut(&mut self) -> &mut [u8] {
        match self {
            Self::Inline { len, data } => &mut data[..usize::from(*len)],
            Self::Large(bytes) => bytes,
        }
    }
}

struct Node {
    // Child pointers are separate so an index key can move between levels.
    cells: Vec<Cell>,
    children: Vec<u32>,
}

struct Ancestor {
    page: u32,
    node: Branch,
    slot: usize,
}

enum Branch {
    // Keep the validated page until a split or merge needs its individual keys.
    Packed(Vec<u8>),
    Decoded(Node),
    Changed(Node),
}

impl Branch {
    fn unpack(self) -> Result<Node> {
        match self {
            Self::Packed(bytes) => Node::read(&bytes, bytes[0] == 2, 0),
            Self::Decoded(node) | Self::Changed(node) => Ok(node),
        }
    }
}

#[derive(Clone, Copy)]
enum Split {
    Balanced,
    Left,
    Right,
}

struct PackedPage {
    count: usize,
    end: usize,
    content: usize,
}

impl PackedPage {
    // Only contiguous, local cells can bypass Node::read and overflow mapping.
    fn read(page: &[u8], root: bool, index: bool) -> Result<Option<Self>> {
        let leaf = match (index, page[0]) {
            (true, 10) | (false, 13) => true,
            (true, 2) | (false, 5) => false,
            _ => return Err(Error::Corrupt),
        };
        let start = if leaf { 8 } else { 12 };
        let count = usize::from(be16(page, 3)?);
        if count == 0 && !(root && leaf) {
            return Err(Error::Corrupt);
        }
        if count == 0 || be16(page, 1)? != 0 || page[7] != 0 {
            return Ok(None);
        }
        let end = start + 2 * count;
        let content = usize::from(be16(page, 5)?);
        if end > content || content > page.len() {
            return Err(Error::Corrupt);
        }
        let max = if index {
            max_index_payload(page.len())
        } else {
            page.len() - 35
        };
        let mut previous = None;
        let mut next = page.len();
        for &ptr in page[start..end].as_chunks::<2>().0 {
            let pos = usize::from(u16::from_be_bytes(ptr));
            if pos < content {
                return Err(Error::Corrupt);
            }
            // The suffix from next onward is already occupied. A gap can
            // mean SQLite stored cells out of slot order, but overlap is invalid.
            let offset = pos + if leaf { 0 } else { 4 };
            let cell = page.get(offset..next).ok_or(Error::Corrupt)?;
            // A table branch carries only the child pointer and a signed rowid.
            let (prefix, payload) = if index || leaf {
                let (len, prefix) = match cell {
                    [n @ 0..=127, ..] => (u64::from(*n), 1),
                    _ => take_varint(cell)?,
                };
                if len == 0 {
                    return Err(Error::Corrupt);
                }
                if len > max as u64 {
                    return Ok(None);
                }
                (prefix, len as usize)
            } else {
                (0, 0)
            };
            let width = if index {
                prefix + payload
            } else {
                let (id, bytes) = take_varint(&cell[prefix..])?;
                let id = id as i64;
                if previous.replace(id).is_some_and(|prev| prev >= id) {
                    return Err(Error::Corrupt);
                }
                prefix + bytes + payload
            };
            match (pos + cell_size(width, leaf)).cmp(&next) {
                Ordering::Greater => return Err(Error::Corrupt),
                Ordering::Less => return Ok(None),
                Ordering::Equal => next = pos,
            }
        }
        if next != content {
            return Err(Error::Corrupt);
        }
        Ok(Some(Self {
            count,
            end,
            content,
        }))
    }
}

fn max_index_payload(size: usize) -> usize {
    (size - 12) * 64 / 255 - 23
}

struct Layout {
    start: usize,
    local: usize,
    len: usize,
}

impl Layout {
    fn read(cell: &[u8], size: usize, index: bool) -> Result<Self> {
        let (len, mut start) = take_varint(cell)?;
        let len = usize::try_from(len).map_err(|_| Error::Corrupt)?;
        if !(1..=MAX_PAYLOAD).contains(&len) {
            return Err(Error::Corrupt);
        }
        let local = if index {
            payload_bytes(size, len, max_index_payload(size))
        } else {
            start += take_varint(&cell[start..])?.1;
            local_payload(size, len)
        };
        Ok(Self { start, local, len })
    }

    fn width(&self) -> usize {
        self.start + self.local + if self.local < self.len { 4 } else { 0 }
    }

    fn overflow_offset(&self) -> Option<usize> {
        (self.local < self.len).then_some(self.start + self.local)
    }
}

fn header_size(page: u32) -> usize {
    if page == 1 { DATABASE_HEADER } else { 0 }
}

// The four-byte minimum includes the child pointer. Keep padding out of
// the logical key so promotion and demotion recompute it at the new level.
fn cell_size(width: usize, leaf: bool) -> usize {
    if leaf { width.max(4) } else { width + 4 }
}

fn find_slot(
    count: usize,
    mut compare: impl FnMut(usize) -> Result<Ordering>,
) -> Result<(usize, bool)> {
    let mut lo = 0;
    let mut hi = count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match compare(mid)? {
            Ordering::Less => lo = mid + 1,
            Ordering::Greater => hi = mid,
            Ordering::Equal => return Ok((mid, true)),
        }
    }
    Ok((lo, false))
}

fn row_key(cell: &[u8], leaf: bool) -> Result<i64> {
    let start = if leaf { take_varint(cell)?.1 } else { 0 };
    Ok(take_varint(&cell[start..])?.0 as i64)
}

impl Node {
    fn leaf(&self) -> bool {
        self.children.is_empty()
    }

    fn size(&self) -> usize {
        let leaf = self.leaf();
        let header = if leaf { 8 } else { 12 };
        header
            + self
                .cells
                .iter()
                .map(|cell| cell_size(cell.len(), leaf) + 2)
                .sum::<usize>()
    }

    fn read(bytes: &[u8], index: bool, header: usize) -> Result<Self> {
        let leaf = match (index, bytes[header]) {
            (true, 10) | (false, 13) => true,
            (true, 2) | (false, 5) => false,
            _ => return Err(Error::Corrupt),
        };
        let count = be16(bytes, header + 3)? as usize;
        let start = header + if leaf { 8 } else { 12 };
        let content = match be16(bytes, header + 5)? {
            0 => 65536,
            n => n as usize,
        };
        if start + count * 2 > content
            || content + count * 4 > bytes.len()
            || bytes[header + 7] > 60
            || (!leaf && count == 0 && header == 0)
        {
            return Err(Error::Corrupt);
        }
        let mut cells = Vec::with_capacity(count + 1);
        let mut children = Vec::with_capacity(if leaf { 0 } else { count + 2 });
        let mut previous = None;
        // The header and slots end before content, so this also bounds the packed size.
        let mut remaining = bytes.len() - content;
        let mut contiguous = true;
        for i in 0..count {
            let offset = be16(bytes, start + i * 2)? as usize;
            if offset < content {
                return Err(Error::Corrupt);
            }
            let mut cell = bytes.get(offset..).ok_or(Error::Corrupt)?;
            if !leaf {
                children.push(be32(cell, 0)?);
                cell = &cell[4..];
            }
            let width = if !index && !leaf {
                take_varint(cell)?.1
            } else {
                Layout::read(cell, bytes.len(), index)?.width()
            };
            let stored = cell_size(width, leaf);
            if offset + stored > bytes.len() {
                return Err(Error::Corrupt);
            }
            remaining = remaining.checked_sub(stored).ok_or(Error::Corrupt)?;
            contiguous &= offset == content + remaining;
            let cell = cell.get(..width).ok_or(Error::Corrupt)?;
            if !index {
                let key = row_key(cell, leaf)?;
                if previous.replace(key).is_some_and(|prev| prev >= key) {
                    return Err(Error::Corrupt);
                }
            }
            cells.push(Cell::copy(cell));
        }
        if !leaf {
            children.push(be32(bytes, header + 8)?);
            if children.iter().any(|&child| child <= 1) {
                return Err(Error::Corrupt);
            }
        }
        let node = Self { cells, children };
        let free = usize::from(be16(bytes, header + 1)?);
        let fragments = usize::from(bytes[header + 7]);
        if !contiguous || free != 0 {
            node.check_space(bytes, start, content, free, fragments)?;
        } else if remaining != fragments {
            return Err(Error::Corrupt);
        }
        Ok(node)
    }

    // SQLite can store cells in arbitrary physical order. On this fallback only,
    // check that no two cells or freeblocks claim the same bytes before repacking.
    fn check_space(
        &self,
        page: &[u8],
        start: usize,
        content: usize,
        mut free: usize,
        fragments: usize,
    ) -> Result<()> {
        let mut unused = page.len() - content;
        let mut used = vec![0u8; unused.div_ceil(8)];
        let mut claim = |at: usize, size: usize| {
            if at < content || at + size > page.len() {
                return Err(Error::Corrupt);
            }
            for byte in at - content..at - content + size {
                let bits = &mut used[byte / 8];
                let mask = 1 << (byte % 8);
                if *bits & mask != 0 {
                    return Err(Error::Corrupt);
                }
                *bits |= mask;
            }
            unused -= size;
            Ok(())
        };
        for (slot, cell) in self.cells.iter().enumerate() {
            let at = usize::from(be16(page, start + slot * 2)?);
            claim(at, cell_size(cell.len(), self.leaf()))?;
        }
        while free != 0 {
            let next = usize::from(be16(page, free)?);
            let size = usize::from(be16(page, free + 2)?);
            if size < 4 || (next != 0 && next < free + size) {
                return Err(Error::Corrupt);
            }
            claim(free, size)?;
            free = next;
        }
        if unused != fragments {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    fn pack(&self, size: usize, index: bool, header: usize) -> Result<Vec<u8>> {
        if self.size() + header > size
            || (!self.leaf() && self.children.len() != self.cells.len() + 1)
        {
            return Err(Error::Corrupt);
        }
        let mut out = vec![0; size];
        out[header] = match (index, self.leaf()) {
            (true, true) => 10,
            (true, false) => 2,
            (false, true) => 13,
            (false, false) => 5,
        };
        out[header + 3..header + 5].copy_from_slice(&(self.cells.len() as u16).to_be_bytes());
        let mut ptr = header + 8;
        if let Some(last) = self.children.last() {
            out[ptr..ptr + 4].copy_from_slice(&last.to_be_bytes());
            ptr += 4;
        }
        let mut end = size;
        for (slot, cell) in self.cells.iter().enumerate() {
            end -= cell_size(cell.len(), self.leaf());
            let mut start = end;
            if !self.leaf() {
                out[start..start + 4].copy_from_slice(&self.children[slot].to_be_bytes());
                start += 4;
            }
            out[start..start + cell.len()].copy_from_slice(cell);
            out[ptr..ptr + 2].copy_from_slice(&(end as u16).to_be_bytes());
            ptr += 2;
        }
        out[header + 5..header + 7].copy_from_slice(&(end as u16).to_be_bytes());
        Ok(out)
    }

    fn links(
        &self,
        page: u32,
        size: usize,
        index: bool,
        mut visit: impl FnMut(u32, Pointer) -> Result<()>,
    ) -> Result<()> {
        for &child in &self.children {
            visit(child, Pointer::Child(page))?;
        }
        if index || self.leaf() {
            for cell in &self.cells {
                if let Some(at) = Layout::read(cell, size, index)?.overflow_offset() {
                    visit(be32(cell, at)?, Pointer::First(page))?;
                }
            }
        }
        Ok(())
    }

    fn split(&mut self, size: usize, index: bool, split: Split) -> Result<(Cell, Self)> {
        if self.leaf() && !index {
            // A large middle record can need a page of its own. The caller
            // keeps splitting the suffix until all leaf cells fit.
            let mut used = 8;
            let mut pivot = 0;
            for cell in &self.cells {
                used += cell_size(cell.len(), true) + 2;
                if used > size {
                    break;
                }
                pivot += 1;
            }
            if pivot == 0 || pivot == self.cells.len() {
                return Err(Error::Corrupt);
            }
            let key = row_key(&self.cells[pivot - 1], true)?;
            let divider = Cell::copy(put_varint(key as u64, &mut [0; 9]));
            return Ok((
                divider,
                Self {
                    cells: self.cells.split_off(pivot),
                    children: Vec::new(),
                },
            ));
        }
        let total = self.size();
        let header = if self.leaf() { 8 } else { 12 };
        let mut left = header;
        let mut best = None;
        for (i, cell) in self.cells.iter().enumerate() {
            let width = cell_size(cell.len(), self.leaf()) + 2;
            let right = total - left - width + header;
            if i > 0 && i + 1 < self.cells.len() && left <= size && right <= size {
                // Leave room on the growing edge. The promoted index entry
                // belongs to neither child, and both children must stay nonempty.
                let cost = match split {
                    Split::Balanced => left.abs_diff(right),
                    Split::Left => left,
                    Split::Right => right,
                };
                best = Some(best.map_or((cost, i), |prev| core::cmp::min(prev, (cost, i))));
            }
            left += width;
        }
        let (_, pivot) = best.ok_or(Error::Corrupt)?;
        let cells = self.cells.split_off(pivot + 1);
        let divider = self.cells.pop().ok_or(Error::Corrupt)?;
        let children = if self.leaf() {
            Vec::new()
        } else {
            self.children.split_off(pivot + 1)
        };
        Ok((divider, Self { cells, children }))
    }
}

impl<S: ReadAt> Pager<S> {
    fn node(&mut self, page: u32, index: bool) -> Result<Node> {
        let data = self.load(page)?;
        self.decode_node(page, &data, index)
    }

    fn decode_node(&mut self, page: u32, data: &[u8], index: bool) -> Result<Node> {
        let node = Node::read(data, index, header_size(page))?;
        if self.auto_vacuum() {
            node.links(page, self.size, index, |child, pointer| {
                self.expect_pointer(child, pointer)
            })?;
        }
        Ok(node)
    }

    fn save_node(&mut self, page: u32, node: &Node, index: bool) -> Result<()> {
        let header = header_size(page);
        let mut data = node.pack(self.size, index, header)?;
        if page == 1 {
            // Allocations and releases may have changed the header during repair.
            self.read_exact_at(0, &mut data[..header])?;
        }
        if self.auto_vacuum() {
            node.links(page, self.size, index, |child, pointer| {
                self.set_pointer(child, pointer)
            })?;
        }
        self.save(page, data)
    }

    pub(super) fn move_node(&mut self, from: u32, to: u32, data: Vec<u8>) -> Result<()> {
        let index = matches!(data[0], 2 | 10);
        let node = self.decode_node(from, &data, index)?;
        node.links(to, self.size, index, |child, pointer| {
            self.set_pointer(child, pointer)
        })?;
        self.save(to, data)
    }

    pub(super) fn redirect_node(
        &mut self,
        parent: u32,
        from: u32,
        to: u32,
        overflow: bool,
    ) -> Result<()> {
        let data = self.load(parent)?;
        let index = matches!(data[header_size(parent)], 2 | 10);
        let mut node = self.decode_node(parent, &data, index)?;
        let mut found = 0;
        if overflow && (index || node.leaf()) {
            for cell in &mut node.cells {
                if let Some(at) = Layout::read(cell, self.size, index)?.overflow_offset()
                    && be32(cell, at)? == from
                {
                    cell[at..at + 4].copy_from_slice(&to.to_be_bytes());
                    found += 1;
                }
            }
        } else if !overflow {
            for child in &mut node.children {
                if *child == from {
                    *child = to;
                    found += 1;
                }
            }
        }
        if found != 1 {
            return Err(Error::Corrupt);
        }
        self.save_node(parent, &node, index)
    }

    fn overflow(
        &mut self,
        cell: &[u8],
        layout: &Layout,
        mut visit: impl FnMut(&mut Self, u32, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut remaining = layout.len - layout.local;
        if remaining == 0 {
            return Ok(());
        }
        let mut next = be32(cell, layout.start + layout.local)?;
        while remaining > 0 {
            let page = next;
            if !self.valid(page) {
                return Err(Error::Corrupt);
            }
            let data = self.load(page)?;
            next = be32(&data, 0)?;
            let n = remaining.min(self.size - 4);
            remaining -= n;
            if (next == 0) != (remaining == 0) || page == next {
                return Err(Error::Corrupt);
            }
            if next != 0 {
                self.expect_pointer(next, Pointer::Next(page))?;
            }
            visit(self, page, &data[4..4 + n])?;
        }
        Ok(())
    }

    fn make_cell(&mut self, key: &Key<'_>, bytes: &[u8]) -> Result<Vec<u8>> {
        let mut cell = put_varint(bytes.len() as u64, &mut [0; 9]).to_vec();
        if let Key::Row(id) = key {
            cell.extend_from_slice(put_varint(*id as u64, &mut [0; 9]));
        }
        let layout = Layout::read(&cell, self.size, key.index())?;
        cell.extend_from_slice(&bytes[..layout.local]);
        let mut next = 0u32;
        for chunk in bytes[layout.local..].chunks(self.size - 4).rev() {
            let page = self.allocate()?;
            let mut data = vec![0; self.size];
            data[..4].copy_from_slice(&next.to_be_bytes());
            data[4..4 + chunk.len()].copy_from_slice(chunk);
            if next != 0 {
                self.set_pointer(next, Pointer::Next(page))?;
            }
            self.save(page, data)?;
            next = page;
        }
        if next != 0 {
            cell.extend_from_slice(&next.to_be_bytes());
        }
        Ok(cell)
    }

    fn compare_key(
        &mut self,
        cell: &[u8],
        leaf: bool,
        key: &Key<'_>,
        limit: usize,
    ) -> Result<Ordering> {
        let (fields, unique) = match key {
            Key::Row(id) => return Ok(row_key(cell, leaf)?.cmp(id)),
            Key::Index { fields, unique } => (*fields, *unique),
            Key::Prefix { fields } => (*fields, false),
        };
        let layout = Layout::read(cell, self.size, true)?;
        if layout.len > limit {
            return Err(Error::BufferTooSmall {
                required: layout.len,
            });
        }
        let local = &cell[layout.start..layout.start + layout.local];
        let mut full;
        let bytes = if layout.local == layout.len {
            local
        } else {
            full = local.to_vec();
            self.overflow(cell, &layout, |_, _, part| {
                full.extend_from_slice(part);
                Ok(())
            })?;
            &full
        };
        let mut values = Record::read(bytes, TextEncoding::Utf8)?.values();
        let mut order = Ordering::Equal;
        for (i, &(value, desc)) in fields.iter().enumerate() {
            let left = values.next().ok_or(Error::Corrupt)??;
            if order.is_eq() && !(unique && i + 1 == fields.len()) {
                order = match (left, value) {
                    (SqliteValue::Blob(a), Value::Blob(b)) => a.cmp(b),
                    (SqliteValue::Text(a, TextEncoding::Utf8), Value::Text(b)) => {
                        a.cmp(b.as_bytes())
                    }
                    _ => compare(&left.to_owned()?, value),
                };
                if desc {
                    order = order.reverse();
                }
            }
        }
        if matches!(key, Key::Prefix { .. }) {
            for value in values {
                value?;
            }
        } else if values.next().is_some() {
            return Err(Error::Corrupt);
        }
        Ok(order)
    }

    pub(crate) fn create_root(&mut self, index: bool) -> Result<u32> {
        let root = self.reserve_root()?;
        let empty = Node {
            cells: Vec::new(),
            children: Vec::new(),
        };
        self.save_node(root, &empty, index)?;
        Ok(root)
    }

    pub(crate) fn drop_tree(&mut self, root: u32, index: bool) -> Result<Option<u32>> {
        if root <= 1 {
            return Err(Error::Corrupt);
        }
        self.expect_pointer(root, Pointer::Root)?;
        let mut seen = BTreeSet::from([root]);
        let mut stack = vec![(root, 0)];
        while let Some((page, depth)) = stack.pop() {
            if depth >= 32 {
                return Err(Error::Corrupt);
            }
            let node = self.node(page, index)?;
            if index || node.leaf() {
                for cell in &node.cells {
                    let layout = Layout::read(cell, self.size, index)?;
                    self.overflow(cell, &layout, |pager, part, _| {
                        if !seen.insert(part) {
                            return Err(Error::Corrupt);
                        }
                        pager.release(part)
                    })?;
                }
            }
            for child in node.children {
                if !self.valid(child) || !seen.insert(child) {
                    return Err(Error::Corrupt);
                }
                stack.push((child, depth + 1));
            }
            if page != root {
                self.release(page)?;
            }
        }
        self.release_root(root)
    }

    // Validate every link, even when the binary search will skip its cell.
    fn packed_child(
        &mut self,
        parent: u32,
        page: &[u8],
        count: usize,
        key: &Key<'_>,
        limit: usize,
    ) -> Result<(usize, Option<u32>)> {
        let child = |slot| {
            let at = if slot == count {
                8
            } else {
                usize::from(be16(page, 12 + slot * 2)?)
            };
            be32(page, at)
        };
        for slot in 0..=count {
            let id = child(slot)?;
            if id == parent || !self.valid(id) {
                return Err(Error::Corrupt);
            }
            self.expect_pointer(id, Pointer::Child(parent))?;
        }
        let (slot, found) = find_slot(count, |i| {
            let pos = usize::from(be16(page, 12 + i * 2)?);
            self.compare_key(&page[pos + 4..], false, key, limit)
        })?;
        // An equal table separator still routes to its left child. Only an
        // index stores an actual record at the matching interior slot.
        Ok((
            slot,
            if found && key.index() {
                None
            } else {
                Some(child(slot)?)
            },
        ))
    }

    fn splice_leaf(
        &mut self,
        page: &mut [u8],
        packed: PackedPage,
        key: &Key<'_>,
        data: Option<&[u8]>,
        limit: usize,
    ) -> Result<bool> {
        let PackedPage {
            count,
            end,
            content,
        } = packed;
        let mut buffer = [0; 9];
        let mut id_bytes = [0; 9];
        let (rowid, max) = match key {
            Key::Row(id) => (put_varint(*id as u64, &mut id_bytes), page.len() - 35),
            _ => (&[][..], max_index_payload(page.len())),
        };
        let prefix = if let Some(bytes) = data {
            let prefix = put_varint(bytes.len() as u64, &mut buffer);
            if bytes.is_empty()
                || bytes.len() > max
                || end + 2 + cell_size(bytes.len() + prefix.len() + rowid.len(), true) > content
            {
                return Ok(false);
            }
            prefix
        } else if count == 1 {
            return Ok(false);
        } else {
            &[]
        };
        let (slot, found) = find_slot(count, |i| {
            let pos = usize::from(be16(page, 8 + i * 2)?);
            self.compare_key(&page[pos..], true, key, limit)
        })?;
        if found == data.is_some() {
            return Err(if found {
                Error::Constraint
            } else {
                Error::Corrupt
            });
        }
        let ptr = 8 + slot * 2;
        let boundary = if slot == 0 {
            page.len()
        } else {
            usize::from(be16(page, ptr - 2)?)
        };
        let (count, base, moved) = if let Some(bytes) = data {
            let width = cell_size(bytes.len() + prefix.len() + rowid.len(), true);
            let pos = boundary - width;
            page.copy_within(content..boundary, content - width);
            page.copy_within(ptr..end, ptr + 2);
            page[ptr..ptr + 2].copy_from_slice(&(pos as u16).to_be_bytes());
            let key_start = pos + prefix.len();
            let start = key_start + rowid.len();
            page[pos..key_start].copy_from_slice(prefix);
            page[key_start..start].copy_from_slice(rowid);
            page[start..start + bytes.len()].copy_from_slice(bytes);
            page[start + bytes.len()..boundary].fill(0);
            (count + 1, content - width, ptr + 2..end + 2)
        } else {
            let pos = usize::from(be16(page, ptr)?);
            if !key.index() {
                let required = take_varint(&page[pos..boundary])?.0 as usize;
                if required > limit {
                    return Err(Error::BufferTooSmall { required });
                }
            }
            let width = boundary - pos;
            page.copy_within(content..pos, content + width);
            page.copy_within(ptr + 2..end, ptr);
            page[end - 2..end].fill(0);
            page[content..content + width].fill(0);
            (count - 1, content + width, ptr..end - 2)
        };
        for ptr in page[moved].as_chunks_mut::<2>().0 {
            let offset = usize::from(u16::from_be_bytes(*ptr));
            *ptr = ((base + (offset - content)) as u16).to_be_bytes();
        }
        page[3..5].copy_from_slice(&(count as u16).to_be_bytes());
        page[5..7].copy_from_slice(&(base as u16).to_be_bytes());
        Ok(true)
    }

    pub(crate) fn change(
        &mut self,
        root: u32,
        key: Key<'_>,
        data: Option<Vec<u8>>,
        must_exist: bool,
        limit: usize,
    ) -> Result<()> {
        let index = key.index();
        if root == 1 {
            if index {
                return Err(Error::Unsupported);
            }
        } else {
            self.expect_pointer(root, Pointer::Root)?;
        }
        let mut path = Vec::new();
        // A local first or last slot is an outer edge only if every ancestor agrees.
        let mut leftmost = index && !must_exist && data.is_some();
        let mut rightmost = leftmost;
        let mut page = root;
        loop {
            if path.len() >= 32 {
                return Err(Error::Corrupt);
            }
            let mut raw = self.load(page)?;
            // Page one carries a database header. Structural edits, overflow
            // chains and fragmented leaves still use the general repair path.
            let packed = if index || (page != 1 && (raw[0] == 5 || must_exist != data.is_some())) {
                PackedPage::read(&raw, page == root, index)?
            } else {
                None
            };
            let (mut node, lo, found) = match packed {
                Some(packed) if matches!(raw[0], 2 | 5) => {
                    let (slot, child) = self.packed_child(page, &raw, packed.count, &key, limit)?;
                    if let Some(child) = child {
                        leftmost &= slot == 0;
                        rightmost &= slot == packed.count;
                        path.push(Ancestor {
                            page,
                            node: Branch::Packed(raw),
                            slot,
                        });
                        page = child;
                        continue;
                    }
                    if !must_exist {
                        return Err(Error::Constraint);
                    }
                    (Node::read(&raw, true, 0)?, slot, true)
                }
                other => {
                    if let Some(packed) = other
                        && must_exist != data.is_some()
                        && self.splice_leaf(&mut raw, packed, &key, data.as_deref(), limit)?
                    {
                        return self.save(page, raw);
                    }
                    let node = self.decode_node(page, &raw, index)?;
                    let (lo, found) = find_slot(node.cells.len(), |i| {
                        self.compare_key(&node.cells[i], node.leaf(), &key, limit)
                    })?;
                    (node, lo, found)
                }
            };
            drop(raw);
            if !node.leaf() && !(index && found) {
                let child = node.children[lo];
                leftmost &= lo == 0;
                rightmost &= lo == node.cells.len();
                path.push(Ancestor {
                    page,
                    node: Branch::Decoded(node),
                    slot: lo,
                });
                page = child;
                continue;
            }
            if found != must_exist {
                return Err(if found {
                    Error::Constraint
                } else {
                    Error::Corrupt
                });
            }
            let split = if rightmost && lo == node.cells.len() {
                Split::Right
            } else if leftmost && lo == 0 {
                Split::Left
            } else {
                Split::Balanced
            };
            if found {
                let old = &node.cells[lo];
                let layout = Layout::read(old, self.size, index)?;
                if layout.len > limit {
                    return Err(Error::BufferTooSmall {
                        required: layout.len,
                    });
                }
                self.overflow(old, &layout, |pager, page, _| pager.release(page))?;
                node.cells.remove(lo);
            }
            if let Some(bytes) = data {
                node.cells
                    .insert(lo, Cell::Large(self.make_cell(&key, &bytes)?));
            } else if !node.leaf() {
                // Internal index records are real entries, unlike table separators.
                // Move the predecessor (including its overflow pointer) up intact.
                let target = path.len();
                let mut child = node.children[lo];
                path.push(Ancestor {
                    page,
                    node: Branch::Changed(node),
                    slot: lo,
                });
                loop {
                    if path.len() >= 32 {
                        return Err(Error::Corrupt);
                    }
                    page = child;
                    node = self.node(page, true)?;
                    if node.leaf() {
                        let predecessor = node.cells.pop().ok_or(Error::Corrupt)?;
                        let Branch::Changed(target) = &mut path[target].node else {
                            return Err(Error::Corrupt);
                        };
                        target.cells.insert(lo, predecessor);
                        break;
                    }
                    let slot = node.cells.len();
                    child = node.children[slot];
                    path.push(Ancestor {
                        page,
                        node: Branch::Decoded(node),
                        slot,
                    });
                }
            }
            return self.repair(path, page, node, index, split);
        }
    }

    fn repair(
        &mut self,
        mut path: Vec<Ancestor>,
        mut page: u32,
        mut node: Node,
        index: bool,
        mut split: Split,
    ) -> Result<()> {
        loop {
            let capacity = self.size - header_size(page);
            if path.is_empty() && node.cells.is_empty() && !node.leaf() {
                let child = node.children[0];
                let sole = self.node(child, index)?;
                // The schema root can have just a right child when its database
                // header prevents the child's cells from fitting on page one.
                if sole.size() <= capacity {
                    node = sole;
                    self.release(child)?;
                }
            }
            if node.size() <= capacity && (!node.cells.is_empty() || path.is_empty()) {
                self.save_node(page, &node, index)?;
                let Some(pos) = path
                    .iter()
                    .rposition(|entry| matches!(entry.node, Branch::Changed(_)))
                else {
                    return Ok(());
                };
                let entry = path.swap_remove(pos);
                path.truncate(pos);
                page = entry.page;
                node = entry.node.unpack()?;
                continue;
            }
            let (parent_page, mut parent, mut slot) = if let Some(entry) = path.pop() {
                (entry.page, entry.node.unpack()?, entry.slot)
            } else {
                // Keep the first two children of a growing root balanced.
                split = Split::Balanced;
                let root = page;
                page = self.allocate()?;
                let parent = Node {
                    cells: Vec::new(),
                    children: vec![page],
                };
                (root, parent, 0)
            };
            if node.cells.is_empty() {
                if parent.cells.is_empty() {
                    if parent_page != 1 {
                        return Err(Error::Corrupt);
                    }
                    self.release(page)?;
                    page = 1;
                    continue;
                }
                let other = if slot == 0 { 1 } else { slot - 1 };
                let sibling_id = parent.children[other];
                let mut sibling = self.node(sibling_id, index)?;
                if node.leaf() != sibling.leaf() || sibling_id == page {
                    return Err(Error::Corrupt);
                }
                if other < slot {
                    core::mem::swap(&mut node, &mut sibling);
                }
                slot = slot.min(other);
                let divider = parent.cells.remove(slot);
                parent.children.remove(other);
                if index || !node.leaf() {
                    node.cells.push(divider);
                }
                node.cells.extend(sibling.cells);
                node.children.extend(sibling.children);
                self.release(sibling_id)?;
            }
            while node.size() > self.size {
                let (divider, right) = node.split(self.size, index, split)?;
                self.save_node(page, &node, index)?;
                page = self.allocate()?;
                parent.cells.insert(slot, divider);
                slot += 1;
                parent.children.insert(slot, page);
                node = right;
            }
            self.save_node(page, &node, index)?;
            page = parent_page;
            node = parent;
        }
    }
}
