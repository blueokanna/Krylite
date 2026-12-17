use super::accumulator::WindowSum;
use super::*;
use alloc::collections::VecDeque;
use core::ops::Range;

#[derive(Clone, Copy)]
pub(super) enum Units {
    Rows,
    Groups,
    Range,
}

#[derive(Clone, Copy)]
pub(super) enum Bound<T> {
    First,
    Preceding(T),
    Current,
    Following(T),
    Last,
}

impl<T> Bound<T> {
    pub(super) fn category(&self) -> u8 {
        match self {
            Self::First => 0,
            Self::Preceding(_) => 1,
            Self::Current => 2,
            Self::Following(_) => 3,
            Self::Last => 4,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Exclusion {
    NoOthers,
    Current,
    Group,
    Ties,
}

pub(super) struct FrameSpec {
    pub(super) units: Units,
    pub(super) start: Bound<Expr>,
    pub(super) end: Bound<Expr>,
    pub(super) exclude: Option<Exclusion>,
}

impl Default for FrameSpec {
    fn default() -> Self {
        Self {
            units: Units::Range,
            start: Bound::First,
            end: Bound::Current,
            exclude: None,
        }
    }
}

impl FrameSpec {
    pub(super) fn needs_range_order(&self) -> bool {
        matches!(self.units, Units::Range)
            && (matches!(self.start, Bound::Preceding(_) | Bound::Following(_))
                || matches!(self.end, Bound::Preceding(_) | Bound::Following(_)))
    }

    pub(super) fn bind(&self, parameters: &[Value]) -> Result<Frame> {
        Ok(Frame {
            units: self.units,
            start: self.bind_bound(&self.start, parameters)?,
            end: self.bind_bound(&self.end, parameters)?,
            exclude: self.exclude,
        })
    }

    fn bind_bound(&self, bound: &Bound<Expr>, parameters: &[Value]) -> Result<Bound<Offset>> {
        Ok(match bound {
            Bound::First => Bound::First,
            Bound::Preceding(expr) => Bound::Preceding(self.offset(expr, parameters)?),
            Bound::Current => Bound::Current,
            Bound::Following(expr) => Bound::Following(self.offset(expr, parameters)?),
            Bound::Last => Bound::Last,
        })
    }

    fn offset(&self, expr: &Expr, parameters: &[Value]) -> Result<Offset> {
        let value = expr.value(parameters);
        let converted;
        let value = if let Value::Text(text) = value {
            converted = numeric(text).ok_or(Error::InvalidValue)?;
            &converted
        } else {
            value
        };
        match *value {
            Value::Integer(n) if n >= 0 => Ok(Offset::Integer(n)),
            Value::Real(n) if n >= 0.0 => {
                if matches!(self.units, Units::Range) {
                    if n.is_finite() {
                        Ok(Offset::Real(n))
                    } else {
                        Err(Error::Unsupported)
                    }
                } else if n < i64::MAX as f64 && (n as i64) as f64 == n {
                    Ok(Offset::Integer(n as i64))
                } else {
                    Err(Error::InvalidValue)
                }
            }
            _ => Err(Error::InvalidValue),
        }
    }
}

#[derive(Clone, Copy)]
enum Offset {
    Integer(i64),
    Real(f64),
}

impl Offset {
    fn rows(self) -> usize {
        match self {
            Self::Integer(n) => usize::try_from(n).unwrap_or(usize::MAX),
            Self::Real(_) => unreachable!("non-integral positional offset"),
        }
    }

    fn compare_shifted_integer(self, value: i64, limit: i64, direction: Direction) -> Ordering {
        let difference = i128::from(limit) - i128::from(value);
        let distance = if direction.descending {
            -difference
        } else {
            difference
        };
        if distance < 0 {
            return Ordering::Greater;
        }
        let distance = distance as u64;
        match self {
            Self::Integer(offset) => (offset as u64).cmp(&distance),
            Self::Real(offset) => {
                if offset >= (1_u128 << u64::BITS) as f64 {
                    return Ordering::Greater;
                }
                let whole = offset as u64;
                let order = whole.cmp(&distance);
                if order.is_eq() && offset > whole as f64 {
                    Ordering::Greater
                } else {
                    order
                }
            }
        }
    }

    fn shifted(self, value: &Value, dir: Direction) -> Option<Value> {
        let sign = if dir.descending { -1 } else { 1 };
        Some(match (self, value) {
            (Self::Integer(offset), Value::Integer(n)) => n
                .checked_add(sign * offset)
                .map(Value::Integer)
                .unwrap_or_else(|| Value::Real(*n as f64 + (sign * offset) as f64)),
            (Self::Real(offset), Value::Integer(n)) => {
                Value::Real(*n as f64 + sign as f64 * offset)
            }
            (Self::Integer(offset), Value::Real(n)) => Value::Real(n + (sign * offset) as f64),
            (Self::Real(offset), Value::Real(n)) => Value::Real(n + sign as f64 * offset),
            _ => return None,
        })
    }
}

fn integral_range_key(value: &Value) -> Option<i64> {
    match value {
        Value::Real(n) if *n == i64::MIN as f64 => Some(i64::MIN),
        Value::Integer(_) | Value::Real(_) => integer_key(value),
        _ => None,
    }
}

impl Bound<Offset> {
    fn position(self, current: usize, len: usize, end: bool) -> usize {
        let index = current + usize::from(end);
        match self {
            Self::First => 0,
            Self::Preceding(n) => index.saturating_sub(n.rows()),
            Self::Current => index,
            Self::Following(n) => index.saturating_add(n.rows()).min(len),
            Self::Last => len,
        }
    }

    fn range_position(
        self,
        rows: &[Vec<Value>],
        peers: &Range<usize>,
        order: &Order,
        end: bool,
    ) -> usize {
        let (preceding, offset) = match self {
            Self::First => return 0,
            Self::Current => return if end { peers.end } else { peers.start },
            Self::Last => return rows.len(),
            Self::Preceding(n) => (true, n),
            Self::Following(n) => (false, n),
        };
        let (slot, direction) = order[0];
        let current = &rows[peers.start][slot];
        let current_integer = integral_range_key(current);
        // Compare integral keys by distance so the shift cannot round or overflow.
        let target = if preceding {
            None
        } else {
            offset.shifted(current, direction)
        };
        rows.partition_point(|row| {
            let candidate = &row[slot];
            let raw = direction.compare(candidate, current);
            if preceding && !end && raw.is_ge() {
                return false;
            }
            if !preceding && end && raw.is_le() {
                return true;
            }
            let integral = current_integer
                .and_then(|key| integral_range_key(candidate).map(|candidate| (key, candidate)));
            let cmp = match (preceding, integral) {
                (true, Some((key, candidate))) => {
                    offset.compare_shifted_integer(candidate, key, direction)
                }
                (false, Some((key, candidate))) => offset
                    .compare_shifted_integer(key, candidate, direction)
                    .reverse(),
                (true, None) => {
                    let shifted = offset.shifted(candidate, direction);
                    direction.compare(shifted.as_ref().unwrap_or(candidate), current)
                }
                (false, None) => direction.compare(candidate, target.as_ref().unwrap_or(current)),
            };
            cmp.is_lt() || (end && cmp.is_eq())
        })
    }
}

#[derive(Clone, Copy)]
pub(super) struct Frame {
    units: Units,
    start: Bound<Offset>,
    end: Bound<Offset>,
    exclude: Option<Exclusion>,
}

impl Frame {
    fn span(
        self,
        rows: &[Vec<Value>],
        groups: &[usize],
        group: usize,
        row: usize,
        order: &Order,
    ) -> Result<Range<usize>> {
        let peers = groups[group]..groups[group + 1];
        let (start, end) = match self.units {
            Units::Rows => (
                self.start.position(row, rows.len(), false),
                self.end.position(row, rows.len(), true),
            ),
            Units::Groups => (
                groups[self.start.position(group, groups.len() - 1, false)],
                groups[self.end.position(group, groups.len() - 1, true)],
            ),
            Units::Range => (
                self.start.range_position(rows, &peers, order, false),
                self.end.range_position(rows, &peers, order, true),
            ),
        };
        // A rounded REAL sum can move a later INTEGER peer into an ending
        // PRECEDING boundary. SQLite's streaming cursor can step past its buffer.
        if matches!(self.units, Units::Range)
            && matches!(self.end, Bound::Preceding(_))
            && end > peers.end
        {
            return Err(Error::Unsupported);
        }
        Ok(start.min(end)..end)
    }

    pub(super) fn apply(
        self,
        rows: &mut [Vec<Value>],
        groups: &[usize],
        order: &Order,
        kind: Kind,
        arg: usize,
        output: usize,
    ) -> Result<()> {
        let mut state = Sliding::new(kind, self.start);
        let entire_partition =
            matches!(self.start, Bound::First) && matches!(self.end, Bound::Last);
        let per_row = (matches!(self.units, Units::Rows) && !entire_partition)
            || matches!(self.exclude, Some(Exclusion::Current | Exclusion::Ties));
        for (group, pair) in groups.windows(2).enumerate() {
            let peers = pair[0]..pair[1];
            let mut row = peers.start;
            while row < peers.end {
                let span = self.span(rows, groups, group, row, order)?;
                let result = if let Some(exclude) = self.exclude {
                    let retained = span.filter(|&i| match exclude {
                        Exclusion::NoOthers => true,
                        Exclusion::Current => i != row,
                        Exclusion::Group => !peers.contains(&i),
                        Exclusion::Ties => i == row || !peers.contains(&i),
                    });
                    if kind.sums_values() {
                        let mut sum = WindowSum::default();
                        for i in retained {
                            sum.add(&rows[i][arg]);
                        }
                        sum.value(kind)?
                    } else {
                        let mut acc = Accumulator::new(kind, false);
                        for i in retained {
                            acc.step(&rows[i][arg])?;
                        }
                        acc.value()?
                    }
                } else {
                    state.advance(rows, arg, span)?
                };
                let end = if per_row { row + 1 } else { peers.end };
                for current in &mut rows[row..end] {
                    current[output] = result.clone();
                }
                row = end;
            }
        }
        Ok(())
    }
}

struct Sliding {
    span: Range<usize>,
    state: SlidingState,
}

enum SlidingState {
    Accumulating(Accumulator),
    Summing(Kind, WindowSum),
    Extreme {
        kind: Kind,
        candidates: VecDeque<usize>,
    },
}

impl Sliding {
    fn new(kind: Kind, start: Bound<Offset>) -> Self {
        let state = if matches!(kind, Kind::Min | Kind::Max) && !matches!(start, Bound::First) {
            SlidingState::Extreme {
                kind,
                candidates: VecDeque::new(),
            }
        } else if kind.sums_values() {
            SlidingState::Summing(kind, WindowSum::default())
        } else {
            SlidingState::Accumulating(Accumulator::new(kind, false))
        };
        Self { span: 0..0, state }
    }

    fn advance(&mut self, rows: &[Vec<Value>], arg: usize, next: Range<usize>) -> Result<Value> {
        if next.start < self.span.start || next.end < self.span.end {
            return Err(Error::Unsupported);
        }
        let result = match &mut self.state {
            SlidingState::Accumulating(acc) => {
                let remove_end = self.span.end.min(next.start);
                for row in &rows[self.span.start..remove_end] {
                    acc.remove_count(&row[arg]);
                }
                for row in &rows[self.span.end.max(next.start)..next.end] {
                    acc.step(&row[arg])?;
                }
                acc.value()?
            }
            SlidingState::Summing(kind, sum) => {
                let mut start = self.span.end;
                if start <= next.start {
                    *sum = WindowSum::default();
                    start = next.start;
                } else if self.span.start != next.start {
                    for row in &rows[self.span.start..next.start] {
                        sum.remove(&row[arg]);
                    }
                    // Inverse floating-point operations cannot undo an overflow.
                    if sum.needs_rebuild() {
                        *sum = WindowSum::default();
                        start = next.start;
                    }
                }
                for row in &rows[start..next.end] {
                    sum.add(&row[arg]);
                }
                sum.value(*kind)?
            }
            SlidingState::Extreme { kind, candidates } => {
                while candidates.front().is_some_and(|&i| i < next.start) {
                    candidates.pop_front();
                }
                for i in self.span.end.max(next.start)..next.end {
                    let value = &rows[i][arg];
                    if matches!(value, Value::Null) {
                        continue;
                    }
                    while candidates.back().is_some_and(|&j| {
                        let cmp = compare(value, &rows[j][arg]);
                        if *kind == Kind::Min {
                            cmp.is_le()
                        } else {
                            cmp.is_ge()
                        }
                    }) {
                        candidates.pop_back();
                    }
                    candidates.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
                    candidates.push_back(i);
                }
                candidates
                    .front()
                    .map_or(Value::Null, |&i| rows[i][arg].clone())
            }
        };
        self.span = next;
        Ok(result)
    }
}
