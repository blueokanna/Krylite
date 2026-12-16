use super::*;
use alloc::collections::BTreeMap;

mod accumulator;
mod bind;
mod parse;

use accumulator::{Accumulator, Kind};
pub(super) use parse::{Grouping, Query};

pub(super) struct Relation<'a> {
    pub(super) name: &'a str,
    pub(super) schema: &'a Schema,
    pub(super) stored: usize,
}
use parse::{Argument, Function, Reference, Term};

// GROUP BY and DISTINCT use SQL numeric equality, including INTEGER/REAL pairs.
struct Key(Vec<Value>);

impl Ord for Key {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0
            .iter()
            .zip(&other.0)
            .map(|(a, b)| compare(a, b))
            .find(|o| o.is_ne())
            .unwrap_or_else(|| self.0.len().cmp(&other.0.len()))
    }
}
impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Key {}

#[derive(Clone, Copy, PartialEq)]
enum Input<'a> {
    Column(usize),
    Constant(&'a Value),
}

impl<'a> Input<'a> {
    fn read<'r>(self, get: impl Fn(usize) -> &'r Value) -> &'r Value
    where
        'a: 'r,
    {
        match self {
            Self::Column(index) => get(index),
            Self::Constant(value) => value,
        }
    }
}

struct Reduction<'a> {
    slot: usize,
    kind: Kind,
    input: Input<'a>,
    distinct: bool,
}

#[derive(Clone, Copy, PartialEq)]
struct Direction {
    descending: bool,
    nulls_last: bool,
}

type Order = Vec<(usize, Direction)>;

fn ordered(left: &[Value], right: &[Value], order: &Order) -> Ordering {
    for &(slot, direction) in order {
        let (a, b) = (&left[slot], &right[slot]);
        let cmp = compare(a, b);
        if cmp.is_ne() {
            let reverse = if matches!(a, Value::Null) || matches!(b, Value::Null) {
                direction.nulls_last
            } else {
                direction.descending
            };
            return if reverse { cmp.reverse() } else { cmp };
        }
    }
    Ordering::Equal
}

#[derive(Clone, Copy)]
enum Ranking {
    RowNumber,
    Rank,
    DenseRank,
}

#[derive(Clone, Copy)]
enum Frame {
    ThroughPeers,
    ThroughRow,
    Peers,
    Row,
    Partition,
}

enum Analytic {
    Rank(Ranking),
    Aggregate(Kind, usize, Frame),
}

struct WindowPlan {
    partition: Vec<usize>,
    order: Order,
    functions: Vec<(usize, Analytic)>,
}

impl WindowPlan {
    fn partition_cmp(&self, a: &[Value], b: &[Value]) -> Ordering {
        self.partition
            .iter()
            .map(|&i| compare(&a[i], &b[i]))
            .find(|o| o.is_ne())
            .unwrap_or(Ordering::Equal)
    }

    fn apply(&self, rows: &mut [Vec<Value>]) -> Result<()> {
        rows.sort_by(|a, b| {
            self.partition_cmp(a, b)
                .then_with(|| ordered(a, b, &self.order))
        });
        let mut start = 0;
        while start < rows.len() {
            let mut end = start + 1;
            while end < rows.len() && self.partition_cmp(&rows[start], &rows[end]).is_eq() {
                end += 1;
            }
            let partition = &mut rows[start..end];
            let mut states: Vec<_> = self
                .functions
                .iter()
                .map(|(_, f)| match f {
                    Analytic::Aggregate(kind, _, _) => Some(Accumulator::new(*kind, false)),
                    Analytic::Rank(_) => None,
                })
                .collect();
            for ((_, function), state) in self.functions.iter().zip(&mut states) {
                if let (Analytic::Aggregate(_, arg, Frame::Partition), Some(state)) =
                    (function, state)
                {
                    for row in partition.iter() {
                        state.step(&row[*arg])?;
                    }
                }
            }
            let mut first = 0;
            let mut dense = 0;
            while first < partition.len() {
                dense += 1;
                let mut next = first + 1;
                while next < partition.len()
                    && ordered(&partition[first], &partition[next], &self.order).is_eq()
                {
                    next += 1;
                }
                let peers = &mut partition[first..next];
                for ((slot, function), state) in self.functions.iter().zip(&mut states) {
                    match function {
                        Analytic::Rank(rank) => {
                            for (i, row) in peers.iter_mut().enumerate() {
                                let n = match rank {
                                    Ranking::RowNumber => first + i + 1,
                                    Ranking::Rank => first + 1,
                                    Ranking::DenseRank => dense,
                                };
                                row[*slot] =
                                    Value::Integer(i64::try_from(n).map_err(|_| Error::Limit)?);
                            }
                        }
                        Analytic::Aggregate(kind, arg, frame) => {
                            let state = state.as_mut().expect("aggregate state");
                            if matches!(frame, Frame::ThroughRow | Frame::Row) {
                                for row in peers.iter_mut() {
                                    if matches!(frame, Frame::Row) {
                                        *state = Accumulator::new(*kind, false);
                                    }
                                    state.step(&row[*arg])?;
                                    row[*slot] = state.value()?;
                                }
                                continue;
                            }
                            if matches!(frame, Frame::Peers) {
                                *state = Accumulator::new(*kind, false);
                            }
                            if !matches!(frame, Frame::Partition) {
                                for row in peers.iter() {
                                    state.step(&row[*arg])?;
                                }
                            }
                            let result = state.value()?;
                            for row in peers.iter_mut() {
                                row[*slot] = result.clone();
                            }
                        }
                    }
                }
                first = next;
            }
            start = end;
        }
        Ok(())
    }
}

enum Having<'a> {
    Literal(Filter<'a>),
    Compare(usize, Op, usize, Affinity),
}

impl Having<'_> {
    fn test(&self, row: &[Value]) -> bool {
        match self {
            Self::Literal(filter) => filter.test(&row[filter.column]),
            &Self::Compare(left, op, right, affinity) => Filter {
                column: left,
                op,
                right: comparison_value(affinity, &row[right]),
            }
            .test(&comparison_value(affinity, &row[left])),
        }
    }
}

#[derive(Default)]
pub(super) struct Plan<'a> {
    pub(super) columns: Vec<(usize, usize)>,
    names: Vec<String>,
    output: Vec<usize>,
    width: usize,
    inputs: Vec<(usize, Input<'a>)>,
    aggregates: Vec<Reduction<'a>>,
    group: Vec<(usize, usize)>,
    reverse_groups: bool,
    group_filters: Vec<Having<'a>>,
    having: Vec<Having<'a>>,
    windows: Vec<WindowPlan>,
    order: Order,
    limit: u64,
    offset: u64,
}

#[derive(Default)]
struct Results {
    groups: BTreeMap<Key, Vec<Accumulator>>,
    rows: Vec<Vec<Value>>,
}

impl Plan<'_> {
    pub(super) fn joined(
        self,
        scan: impl FnOnce(&mut dyn FnMut(QueryRow<'_>) -> Result<ControlFlow<()>>) -> Result<()>,
        mut visit: impl FnMut(QueryRow<'_>) -> Result<ControlFlow<()>>,
    ) -> Result<Vec<String>> {
        let mut results = Results::default();
        if self.limit != 0 {
            scan(&mut |row| self.push(&mut results, |i| row.get(i).expect("bound join column")))?;
        }
        self.finish(results, |row, columns| {
            visit(QueryRow::pair(row, &[], columns))
        })
    }

    fn accumulators(&self) -> Vec<Accumulator> {
        self.aggregates
            .iter()
            .map(|a| Accumulator::new(a.kind, a.distinct))
            .collect()
    }

    fn push<'r>(
        &'r self,
        results: &mut Results,
        get: impl Fn(usize) -> &'r Value + Copy,
    ) -> Result<ControlFlow<()>> {
        if self.group.is_empty() && self.aggregates.is_empty() {
            let mut row = vec![Value::Null; self.width];
            for &(slot, input) in &self.inputs {
                row[slot] = input.read(get).clone();
            }
            results
                .rows
                .try_reserve(1)
                .map_err(|_| Error::OutOfMemory)?;
            results.rows.push(row);
        } else {
            let key = Key(self
                .group
                .iter()
                .map(|&(_, index)| get(index).clone())
                .collect());
            let group = results
                .groups
                .entry(key)
                .or_insert_with(|| self.accumulators());
            for (aggregate, state) in self.aggregates.iter().zip(group) {
                state.step(aggregate.input.read(get))?;
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    fn finish(
        self,
        mut results: Results,
        mut visit: impl FnMut(&[Value], &[usize]) -> Result<ControlFlow<()>>,
    ) -> Result<Vec<String>> {
        if self.limit == 0 {
            return Ok(self.names);
        }
        if results.groups.is_empty() && self.group.is_empty() && !self.aggregates.is_empty() {
            results.groups.insert(Key(Vec::new()), self.accumulators());
        }
        let mut rows = results.rows;
        let stream = self.order.is_empty() && self.windows.is_empty();
        let (mut offset, mut limit) = (self.offset, self.limit);
        if !stream {
            rows.try_reserve(results.groups.len())
                .map_err(|_| Error::OutOfMemory)?;
        }
        let mut groups = results.groups.into_iter();
        while let Some((key, states)) = if self.reverse_groups {
            groups.next_back()
        } else {
            groups.next()
        } {
            let mut row = vec![Value::Null; self.width];
            for (&(slot, _), value) in self.group.iter().zip(key.0) {
                row[slot] = value;
            }
            for &(slot, input) in &self.inputs {
                if let Input::Constant(value) = input {
                    row[slot] = value.clone();
                }
            }
            if !self.group_filters.iter().all(|filter| filter.test(&row)) {
                continue;
            }
            for (aggregate, state) in self.aggregates.iter().zip(states) {
                row[aggregate.slot] = state.value()?;
            }
            if !self.having.iter().all(|filter| filter.test(&row)) {
                continue;
            }
            // Once group order is final, a LIMIT or a visitor can stop before the
            // next group is finalized (and before it can report SUM overflow).
            if !stream {
                rows.push(row);
            } else if offset > 0 {
                offset -= 1;
            } else {
                limit -= 1;
                if visit(&row, &self.output)?.is_break() || limit == 0 {
                    break;
                }
            }
        }
        if stream {
            return Ok(self.names);
        }
        // The first window is the outermost sort. Stable passes preserve peer order.
        for window in self.windows.iter().rev() {
            window.apply(&mut rows)?;
        }
        if !self.order.is_empty() {
            rows.sort_by(|a, b| ordered(a, b, &self.order));
        }
        let skip = usize::try_from(self.offset).unwrap_or(usize::MAX);
        let take = usize::try_from(self.limit).unwrap_or(usize::MAX);
        for row in rows.iter().skip(skip).take(take) {
            if visit(row, &self.output)?.is_break() {
                break;
            }
        }
        Ok(self.names)
    }
}

impl Query {
    pub(super) fn native(
        &self,
        view: &mut impl View,
        parameters: &[Value],
        mut visit: impl FnMut(QueryRow<'_>) -> Result<ControlFlow<()>>,
    ) -> Result<Vec<String>> {
        let schema = view.schema(&self.table)?;
        let (plan, columns, selection) = self.bind(schema, schema.columns().len(), parameters)?;
        let mut results = Results::default();
        visit_selection(view, &self.table, selection, &columns, |row| {
            plan.push(&mut results, |i| row.get(i).expect("bound input"))
        })?;
        plan.finish(results, |row, columns| {
            visit(QueryRow::pair(row, &[], columns))
        })
    }

    pub(super) fn sqlite<S: ReadAt, B: AsMut<[u8]>>(
        &self,
        image: &mut SqliteQuery<'_, '_, S, B>,
        parameters: &[Value],
        buffer: &mut [u8],
        mut visit: impl FnMut(&[Value]) -> Result<ControlFlow<()>>,
    ) -> Result<Vec<String>> {
        let (plan, columns, selection) =
            self.bind(&image.left.schema, image.left.layout.stored, parameters)?;
        let mut results = Results::default();
        image.visit_rows(selection, columns, buffer, |row| {
            plan.push(&mut results, |i| &row[i])
        })?;
        let mut output = Vec::new();
        plan.finish(results, |row, columns| {
            output.clear();
            output.extend(columns.iter().map(|&i| row[i].clone()));
            visit(&output)
        })
    }
}
