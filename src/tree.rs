use alloc::collections::{BTreeSet, btree_set};
use core::{
    iter::Peekable,
    ops::{Bound, ControlFlow},
};

use crate::Shared;
use crate::blake3;
use crate::model::{Bounds, Row, hash_value};

pub(crate) type Hash = [u8; 32];
pub(crate) type Tree = Option<Shared<Node>>;

pub(crate) struct Node {
    pub(crate) min: i64,
    pub(crate) max: i64,
    pub(crate) count: u64,
    pub(crate) hash: Hash,
    pub(crate) kind: Kind,
}

pub(crate) enum Kind {
    Leaf(Row),
    Branch {
        bit: u32,
        left: Shared<Node>,
        right: Shared<Node>,
    },
}

fn ordered(key: i64) -> u64 {
    key as u64 ^ (1 << 63)
}

fn difference(a: i64, b: i64) -> Option<u32> {
    (ordered(a) ^ ordered(b)).checked_ilog2()
}

fn goes_right(key: i64, bit: u32) -> bool {
    ordered(key) & (1 << bit) != 0
}

pub(crate) fn leaf(key: i64, row: Row) -> Shared<Node> {
    let mut hasher = blake3::Hasher::new();
    // Version 1 stores roots derived from these original domain tags.
    hasher.update(b"sqrust/leaf/1");
    hasher.update(&key.to_le_bytes());
    hasher.update(&(row.len() as u64).to_le_bytes());
    for value in row.iter() {
        hash_value(&mut hasher, value);
    }
    Shared::new(Node {
        min: key,
        max: key,
        count: 1,
        hash: *hasher.finalize().as_bytes(),
        kind: Kind::Leaf(row),
    })
}

pub(crate) fn branch(bit: u32, left: Shared<Node>, right: Shared<Node>) -> Shared<Node> {
    Shared::new(Node {
        min: left.min,
        max: right.max,
        count: left.count + right.count,
        hash: branch_hash(bit, left.hash, right.hash),
        kind: Kind::Branch { bit, left, right },
    })
}

fn branch_hash(bit: u32, left: Hash, right: Hash) -> Hash {
    // Preserve the version 1 branch hash for existing databases.
    const TAG: &[u8; 15] = b"sqrust/branch/1";
    let mut bytes = [0; 83];
    bytes[..15].copy_from_slice(TAG);
    bytes[15..19].copy_from_slice(&bit.to_le_bytes());
    bytes[19..51].copy_from_slice(&left);
    bytes[51..].copy_from_slice(&right);
    *blake3::hash(&bytes).as_bytes()
}

pub(crate) fn join_checkpoint(left: Shared<Node>, right: Shared<Node>) -> Option<Shared<Node>> {
    let bit = difference(left.min, right.max)?;
    if goes_right(left.max, bit) || !goes_right(right.min, bit) || left.max >= right.min {
        return None;
    }
    Some(branch(bit, left, right))
}

impl Node {
    pub(crate) fn row(&self) -> &Row {
        match &self.kind {
            Kind::Leaf(row) => row,
            Kind::Branch { .. } => unreachable!("expected a prepared leaf"),
        }
    }
}

pub(crate) fn get(root: &Tree, key: i64) -> Option<&Row> {
    lookup(root.as_deref(), key)
}

fn lookup(root: Option<&Node>, key: i64) -> Option<&Row> {
    let mut node = root?;
    if key < node.min || key > node.max {
        return None;
    }
    loop {
        match &node.kind {
            Kind::Leaf(row) => return (key == node.min).then_some(row),
            Kind::Branch { bit, left, right } => {
                node = if goes_right(key, *bit) { right } else { left };
            }
        }
    }
}

fn insert(node: &Shared<Node>, inserted: &Shared<Node>) -> Shared<Node> {
    let key = inserted.min;
    let diff = difference(key, node.min);
    if let Kind::Branch { bit, left, right } = &node.kind
        && diff.is_none_or(|diff| diff <= *bit)
    {
        return if goes_right(key, *bit) {
            branch(*bit, left.clone(), insert(right, inserted))
        } else {
            branch(*bit, insert(left, inserted), right.clone())
        };
    }
    match diff {
        Some(bit) if goes_right(key, bit) => branch(bit, node.clone(), inserted.clone()),
        Some(bit) => branch(bit, inserted.clone(), node.clone()),
        None => inserted.clone(),
    }
}

fn remove(node: &Shared<Node>, key: i64) -> Tree {
    if key < node.min || key > node.max {
        return Some(node.clone());
    }
    match &node.kind {
        Kind::Leaf(_) => None,
        Kind::Branch { bit, left, right } if goes_right(key, *bit) => Some(
            remove(right, key)
                .map_or_else(|| left.clone(), |right| branch(*bit, left.clone(), right)),
        ),
        Kind::Branch { bit, left, right } => Some(
            remove(left, key)
                .map_or_else(|| right.clone(), |left| branch(*bit, left, right.clone())),
        ),
    }
}

pub(crate) fn set(root: &Tree, key: i64, change: &Tree) -> Tree {
    match (root, change) {
        (None, change) => change.clone(),
        (Some(root), Some(leaf)) => Some(insert(root, leaf)),
        (Some(root), None) => remove(root, key),
    }
}

/// Apply sorted, distinct edits. Graft prepared leaves and rebuild each shared
/// prefix once while merging this transaction into the candidate tree.
pub(crate) fn merge(root: Option<&Shared<Node>>, edits: &[(i64, Tree)]) -> Tree {
    match edits {
        [] => return root.cloned(),
        [(key, None)] => return root.and_then(|node| remove(node, *key)),
        [(_, Some(leaf))] => {
            return Some(root.map_or_else(|| leaf.clone(), |node| insert(node, leaf)));
        }
        _ => {}
    }

    let smallest = edits[0].0;
    let largest = edits[edits.len() - 1].0;
    let min = root.map_or(smallest, |node| node.min.min(smallest));
    let max = root.map_or(largest, |node| node.max.max(largest));
    let bit = difference(min, max).expect("multiple distinct keys");
    let split = edits.partition_point(|(key, _)| !goes_right(*key, bit));
    let (left, right) = split_at_bit(root, bit);
    match (merge(left, &edits[..split]), merge(right, &edits[split..])) {
        (Some(left), Some(right)) => Some(branch(bit, left, right)),
        (left, right) => left.or(right),
    }
}

fn split_at_bit(
    root: Option<&Shared<Node>>,
    bit: u32,
) -> (Option<&Shared<Node>>, Option<&Shared<Node>>) {
    let Some(node) = root else {
        return (None, None);
    };
    match &node.kind {
        Kind::Branch {
            bit: node_bit,
            left,
            right,
        } if *node_bit == bit => (Some(left), Some(right)),
        _ if goes_right(node.min, bit) => (None, Some(node)),
        _ => (Some(node), None),
    }
}

#[inline]
pub(crate) fn points_unchanged(old: &Tree, current: &Tree, points: &BTreeSet<i64>) -> bool {
    const BATCH_THRESHOLD: usize = 32;
    if points.len() < BATCH_THRESHOLD {
        return points
            .iter()
            .all(|&key| same_point(old.as_deref(), current.as_deref(), key));
    }
    same_points(
        old.as_ref(),
        current.as_ref(),
        points,
        &mut points.range(..).peekable(),
    )
}

fn same_point(old: Option<&Node>, current: Option<&Node>, key: i64) -> bool {
    match (lookup(old, key), lookup(current, key)) {
        (None, None) => true,
        (Some(old), Some(current)) => Shared::ptr_eq(old, current),
        _ => false,
    }
}

fn same_points<'a>(
    old: Option<&Shared<Node>>,
    current: Option<&Shared<Node>>,
    observed: &'a BTreeSet<i64>,
    points: &mut Peekable<btree_set::Range<'a, i64>>,
) -> bool {
    const RESEEK_MIN_ROWS: u64 = 32;
    let (min, max) = match (old, current) {
        (Some(old), Some(current)) if Shared::ptr_eq(old, current) => {
            if old.count >= RESEEK_MIN_ROWS && points.peek().is_some_and(|&&key| key <= old.max) {
                *points = observed
                    .range((Bound::Excluded(old.max), Bound::Unbounded))
                    .peekable();
            } else {
                while points.next_if(|&&key| key <= old.max).is_some() {}
            }
            return true;
        }
        (Some(old), Some(current)) => (old.min.min(current.min), old.max.max(current.max)),
        (Some(node), None) | (None, Some(node)) => (node.min, node.max),
        (None, None) => return true,
    };
    // Both trees lack observed keys in the gap before the next pair of subtrees.
    while points.next_if(|&&key| key < min).is_some() {}
    if points.peek().is_none_or(|&&key| key > max) {
        return true;
    }
    let Some(bit) = difference(min, max) else {
        points.next();
        return same_point(old.map(Shared::as_ref), current.map(Shared::as_ref), min);
    };
    let (old_left, old_right) = split_at_bit(old, bit);
    let (current_left, current_right) = split_at_bit(current, bit);
    same_points(old_left, current_left, observed, points)
        && same_points(old_right, current_right, observed, points)
}

/// Count fully covered subtrees without visiting their leaves.
pub(crate) fn count(root: &Tree, bounds: Bounds) -> u64 {
    fn covered(node: &Node, bounds: Bounds) -> u64 {
        if node.max < bounds.start || node.min > bounds.end {
            return 0;
        }
        if bounds.start <= node.min && node.max <= bounds.end {
            return node.count;
        }
        match &node.kind {
            Kind::Branch { left, right, .. } => covered(left, bounds) + covered(right, bounds),
            Kind::Leaf(_) => 0,
        }
    }
    root.as_deref().map_or(0, |node| covered(node, bounds))
}

pub(crate) fn range_root(tree: &Tree, bounds: Bounds) -> Option<Hash> {
    fn clipped(node: &Node, bounds: Bounds) -> Option<Hash> {
        if node.min > bounds.end || node.max < bounds.start {
            return None;
        }
        if node.min >= bounds.start && node.max <= bounds.end {
            return Some(node.hash);
        }
        let Kind::Branch { bit, left, right } = &node.kind else {
            return None;
        };
        match (clipped(left, bounds), clipped(right, bounds)) {
            (Some(left), Some(right)) => Some(branch_hash(*bit, left, right)),
            (one, other) => one.or(other),
        }
    }

    if bounds.start > bounds.end {
        return None;
    }
    tree.as_deref().and_then(|node| clipped(node, bounds))
}

pub(crate) fn scan<B>(
    node: &Tree,
    bounds: Bounds,
    descending: bool,
    visit: &mut impl FnMut(i64, &[crate::Value]) -> ControlFlow<B>,
) -> ControlFlow<B> {
    fn walk<B>(
        node: &Node,
        bounds: Bounds,
        descending: bool,
        visit: &mut impl FnMut(i64, &[crate::Value]) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        if node.min > bounds.end || node.max < bounds.start {
            return ControlFlow::Continue(());
        }
        match &node.kind {
            Kind::Leaf(row) => visit(node.min, row),
            Kind::Branch { left, right, .. } => {
                let (first, second) = if descending {
                    (right, left)
                } else {
                    (left, right)
                };
                walk(first, bounds, descending, visit)?;
                walk(second, bounds, descending, visit)
            }
        }
    }

    match node {
        Some(node) if bounds.start <= bounds.end => walk(node, bounds, descending, visit),
        _ => ControlFlow::Continue(()),
    }
}
