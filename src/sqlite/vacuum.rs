use alloc::{collections::BTreeSet, vec};

use super::{Pager, ReadAt, be32, page_offset, valid_frame_page};
use crate::{Error, Result};

// SQLite pointer-map entries consist of a type byte and a big-endian parent.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::sqlite) enum Pointer {
    Root,
    Free,
    First(u32),
    Next(u32),
    Child(u32),
}

impl Pointer {
    fn encode(self) -> [u8; 5] {
        let (kind, parent) = match self {
            Self::Root => (1, 0),
            Self::Free => (2, 0),
            Self::First(page) => (3, page),
            Self::Next(page) => (4, page),
            Self::Child(page) => (5, page),
        };
        let [a, b, c, d] = parent.to_be_bytes();
        [kind, a, b, c, d]
    }
}

impl<S: ReadAt> Pager<S> {
    pub(in crate::sqlite) fn auto_vacuum(&self) -> bool {
        self.largest_root != 0
    }

    pub(super) fn validate_vacuum(&mut self) -> Result<()> {
        if !self.auto_vacuum() {
            if be32(&self.header, 64)? != 0 {
                return Err(Error::Unsupported);
            }
            return Ok(());
        }
        if self.pages != 1 && !self.valid(self.pages) {
            return Err(Error::Corrupt);
        }
        if self.largest_root != 1 {
            self.expect_pointer(self.largest_root, Pointer::Root)?;
        }
        Ok(())
    }

    // The page reserved for SQLite's pending byte has no entry. If it
    // coincides with the start of a group, the map moves forward one page.
    fn map_page(&self, page: u32) -> u32 {
        let stride = (self.size / 5 + 1) as u32;
        let map = page - (page - 2) % stride;
        if valid_frame_page(self.size, map) {
            map
        } else {
            map + 1
        }
    }

    pub(super) fn is_map_page(&self, page: u32) -> bool {
        self.auto_vacuum() && page >= 2 && page == self.map_page(page)
    }

    fn map_slot(&self, page: u32) -> Result<(u32, usize)> {
        if !self.valid(page) {
            return Err(Error::Corrupt);
        }
        let map = self.map_page(page);
        Ok((map, (page - map - 1) as usize * 5))
    }

    fn read_map(&mut self, page: u32) -> Result<[u8; 5]> {
        let (map, at) = self.map_slot(page)?;
        let mut bytes = [0; 5];
        self.read_exact_at(page_offset(self.size, map) + at as u64, &mut bytes)?;
        Ok(bytes)
    }

    pub(super) fn write_map(&mut self, page: u32, entry: [u8; 5]) -> Result<()> {
        let (map, at) = self.map_slot(page)?;
        if let Some(bytes) = self.dirty.get_mut(&map) {
            bytes[at..at + 5].copy_from_slice(&entry);
            return Ok(());
        }
        if self.read_map(page)? == entry {
            return Ok(());
        }
        let mut bytes = vec![0; self.size];
        self.read_exact_at(page_offset(self.size, map), &mut bytes)?;
        bytes[at..at + 5].copy_from_slice(&entry);
        self.stage(map, bytes)
    }

    pub(super) fn pointer(&mut self, page: u32) -> Result<Pointer> {
        let entry = self.read_map(page)?;
        let parent = be32(&entry, 1)?;
        if page <= self.largest_root {
            return if entry == Pointer::Root.encode() {
                Ok(Pointer::Root)
            } else {
                Err(Error::Corrupt)
            };
        }
        if entry == Pointer::Free.encode() {
            return Ok(Pointer::Free);
        }
        if parent == page || (parent != 1 && !self.valid(parent)) {
            return Err(Error::Corrupt);
        }
        match entry[0] {
            3 => Ok(Pointer::First(parent)),
            4 if parent > self.largest_root => Ok(Pointer::Next(parent)),
            5 => Ok(Pointer::Child(parent)),
            _ => Err(Error::Corrupt),
        }
    }

    pub(in crate::sqlite) fn expect_pointer(&mut self, page: u32, expected: Pointer) -> Result<()> {
        if self.auto_vacuum() && self.pointer(page)? != expected {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    pub(in crate::sqlite) fn set_pointer(&mut self, page: u32, entry: Pointer) -> Result<()> {
        if self.auto_vacuum() {
            if page <= self.largest_root {
                return Err(Error::Corrupt);
            }
            self.write_map(page, entry.encode())?;
        }
        Ok(())
    }

    fn free_pages(&mut self, mut head: u32, count: u32) -> Result<BTreeSet<u32>> {
        let mut free = BTreeSet::new();
        while head != 0 {
            self.expect_pointer(head, Pointer::Free)?;
            if !free.insert(head) {
                return Err(Error::Corrupt);
            }
            let trunk = self.load(head)?;
            let n = be32(&trunk, 4)? as usize;
            if n > self.size / 4 - 2 || free.len() + n > count as usize {
                return Err(Error::Corrupt);
            }
            for i in 0..n {
                let page = be32(&trunk, 8 + 4 * i)?;
                self.expect_pointer(page, Pointer::Free)?;
                if !free.insert(page) {
                    return Err(Error::Corrupt);
                }
            }
            head = be32(&trunk, 0)?;
        }
        if free.len() != count as usize {
            return Err(Error::Corrupt);
        }
        Ok(free)
    }

    fn relocate(&mut self, from: u32, to: u32) -> Result<()> {
        let pointer = self.pointer(from)?;
        let data = match self.dirty.remove(&from) {
            Some(bytes) => bytes,
            None => self.load(from)?,
        };
        match pointer {
            Pointer::Root | Pointer::Free => return Err(Error::Corrupt),
            Pointer::Next(parent) => {
                if !matches!(self.pointer(parent)?, Pointer::First(_) | Pointer::Next(_)) {
                    return Err(Error::Corrupt);
                }
                let mut previous = self.load(parent)?;
                if be32(&previous, 0)? != from {
                    return Err(Error::Corrupt);
                }
                previous[..4].copy_from_slice(&to.to_be_bytes());
                self.save(parent, previous)?;
                self.set_pointer(to, pointer)?;
            }
            Pointer::First(parent) | Pointer::Child(parent) => {
                if parent != 1
                    && !matches!(self.pointer(parent)?, Pointer::Root | Pointer::Child(_))
                {
                    return Err(Error::Corrupt);
                }
                self.redirect_node(parent, from, to, matches!(pointer, Pointer::First(_)))?;
            }
        }
        if matches!(pointer, Pointer::Child(_)) {
            return self.move_node(from, to, data);
        }
        let next = be32(&data, 0)?;
        if next != 0 {
            self.expect_pointer(next, Pointer::Next(from))?;
            self.set_pointer(next, Pointer::Next(to))?;
        }
        self.save(to, data)
    }

    // SQLite keeps all roots before ordinary pages. If the next root slot is
    // free, substitute the allocated page in its exact position on the list.
    fn replace_free(&mut self, from: u32, to: u32) -> Result<()> {
        let (mut header, mut page, mut remaining) = self.free_list()?;
        let mut previous = 0;
        while page != 0 {
            self.expect_pointer(page, Pointer::Free)?;
            let mut trunk = self.load(page)?;
            let count = be32(&trunk, 4)?;
            if count as usize > self.size / 4 - 2 || count >= remaining {
                return Err(Error::Corrupt);
            }
            remaining -= count + 1;
            if page == from {
                if previous == 0 {
                    header[32..36].copy_from_slice(&to.to_be_bytes());
                    self.save(1, header)?;
                } else {
                    let mut link = self.load(previous)?;
                    link[..4].copy_from_slice(&to.to_be_bytes());
                    self.save(previous, link)?;
                }
                self.save(to, trunk)?;
                return self.set_pointer(to, Pointer::Free);
            }
            for at in (8..8 + 4 * count as usize).step_by(4) {
                if be32(&trunk, at)? == from {
                    trunk[at..at + 4].copy_from_slice(&to.to_be_bytes());
                    self.save(page, trunk)?;
                    return self.set_pointer(to, Pointer::Free);
                }
            }
            previous = page;
            page = be32(&trunk, 0)?;
        }
        Err(Error::Corrupt)
    }

    fn set_largest_root(&mut self, root: u32) -> Result<()> {
        let mut header = self.load(1)?;
        header[52..56].copy_from_slice(&root.to_be_bytes());
        self.largest_root = root;
        self.save(1, header)
    }

    pub(in crate::sqlite) fn reserve_root(&mut self) -> Result<u32> {
        let allocated = self.allocate()?;
        if !self.auto_vacuum() {
            return Ok(allocated);
        }
        let mut root = self.largest_root;
        loop {
            root = root.checked_add(1).ok_or(Error::Limit)?;
            if root > self.pages {
                return Err(Error::Corrupt);
            }
            if self.valid(root) {
                break;
            }
        }
        if allocated != root {
            if self.pointer(root)? == Pointer::Free {
                self.replace_free(root, allocated)?;
            } else {
                self.relocate(root, allocated)?;
            }
        }
        self.set_pointer(root, Pointer::Root)?;
        self.set_largest_root(root)?;
        Ok(root)
    }

    pub(in crate::sqlite) fn release_root(&mut self, root: u32) -> Result<Option<u32>> {
        if !self.auto_vacuum() {
            self.release(root)?;
            return Ok(None);
        }
        let last = self.largest_root;
        self.expect_pointer(last, Pointer::Root)?;
        if last != root {
            let data = self.load(last)?;
            self.move_node(last, root, data)?;
        }
        let mut previous = last - 1;
        while previous > 1 && !self.valid(previous) {
            previous -= 1;
        }
        self.set_largest_root(previous)?;
        self.release_unlinked(last)?;
        Ok((last != root).then_some(last))
    }

    fn shrink_tail(&mut self) {
        self.dirty.remove(&self.pages);
        self.pages -= 1;
        while self.pages > 1 && !self.valid(self.pages) {
            self.dirty.remove(&self.pages);
            self.pages -= 1;
        }
    }

    pub(super) fn vacuum_steps(&mut self, steps: u32) -> Result<u32> {
        if !self.auto_vacuum() || be32(&self.header, 64)? == 0 {
            return Ok(0);
        }
        let (_, _, count) = self.free_list()?;
        if steps == 0 || steps >= count {
            self.compact_all()?;
            return Ok(count);
        }
        for _ in 0..steps {
            let tail = self.pages;
            if tail <= self.largest_root {
                return Err(Error::Corrupt);
            }
            let hole = self.allocate()?;
            if hole != tail {
                if self.pointer(tail)? == Pointer::Free {
                    self.replace_free(tail, hole)?;
                } else {
                    self.relocate(tail, hole)?;
                }
            }
            self.shrink_tail();
        }
        let mut header = self.load(1)?;
        header[28..32].copy_from_slice(&self.pages.to_be_bytes());
        self.save(1, header)?;
        Ok(steps)
    }

    pub(super) fn finish_vacuum(&mut self) -> Result<()> {
        if !self.auto_vacuum() || self.dirty.is_empty() || be32(&self.header, 64)? != 0 {
            return Ok(());
        }
        self.compact_all()
    }

    fn compact_all(&mut self) -> Result<()> {
        let (_, head, count) = self.free_list()?;
        if count == 0 {
            return Ok(());
        }
        // Validate the entire chain before overwriting any trunk. Each step
        // consumes exactly one free page, possibly the tail itself.
        let mut free = self.free_pages(head, count)?;
        while !free.is_empty() {
            let tail = self.pages;
            if tail <= self.largest_root {
                return Err(Error::Corrupt);
            }
            if !free.remove(&tail) {
                let hole = free.pop_first().ok_or(Error::Corrupt)?;
                self.relocate(tail, hole)?;
            }
            self.shrink_tail();
        }
        let mut header = self.load(1)?;
        header[28..32].copy_from_slice(&self.pages.to_be_bytes());
        header[32..40].fill(0);
        self.save(1, header)
    }
}
