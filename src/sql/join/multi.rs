use super::bind::{Bound, Test};
use super::*;

impl Slot {
    fn read<R: AsRef<[Value]>>(self, rows: &[Option<R>]) -> &Value {
        rows[self.side]
            .as_ref()
            .map_or(&Value::Null, |row| &row.as_ref()[self.index])
    }
}

struct Data<'a, R> {
    inputs: &'a [Input<'a>],
    merges: &'a [(Slot, Slot)],
    indexes: Vec<Vec<Entry<R>>>,
}

pub(super) fn run<S: Source>(
    plan: &Bound<'_>,
    inputs: &[Input<'_>],
    merges: &[(Slot, Slot)],
    source: &mut S,
    mut visit: impl FnMut(QueryRow<'_>) -> Flow,
) -> Result<()> {
    if plan.limit == 0 || (plan.count && plan.offset != 0) {
        return Ok(());
    }
    // The inputs share a mutable reader. Index inner rows once, then stream the driving table.
    let mut indexes = vec![Vec::new()];
    for input in &inputs[1..] {
        let mut index = Vec::new();
        if !input.range.is_empty() {
            let _ = source.read(input, input.range.clone(), |_, row| {
                let passes = matches(&input.filters, row.as_ref());
                if !passes && !input.kind.keep_left && !input.kind.keep_right {
                    return Ok(ControlFlow::Continue(()));
                }
                let mut converted = None;
                if let Some(link) = input.link {
                    let key = &row.as_ref()[input.key];
                    let key = comparison_value(link.affinity, key);
                    if *key == Value::Null && !input.kind.keep_right {
                        return Ok(ControlFlow::Continue(()));
                    }
                    if let Cow::Owned(value) = key {
                        converted = Some(value);
                    }
                }
                index.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
                index.push(Entry {
                    row,
                    converted,
                    passes,
                });
                Ok(ControlFlow::Continue(()))
            })?;
        }
        if input.link.is_some() {
            index.sort_by(|a, b| compare(a.key(input.key), b.key(input.key)));
        }
        indexes.push(index);
    }
    let data = Data {
        inputs,
        indexes,
        merges,
    };
    let mut rows = vec![None; inputs.len()];
    let first = &inputs[0];
    data.execute(
        plan,
        &mut rows,
        |rows, emit| {
            let mut matched = data.right_matches(plan)?;
            if !first.range.is_empty()
                && source
                    .read(first, first.range.clone(), |_, row| {
                        if !matches(&first.filters, row.as_ref()) {
                            return Ok(ControlFlow::Continue(()));
                        }
                        rows[0] = Some(row);
                        data.walk(plan, 1, rows, &mut matched, emit)
                    })?
                    .is_break()
            {
                return Ok(ControlFlow::Break(()));
            }
            data.unmatched_right(plan, rows, &mut matched, emit)
        },
        &mut visit,
    )
}

type Emit<'a, R> = dyn FnMut(&[Option<R>]) -> Flow + 'a;

impl<R: AsRef<[Value]> + Clone> Data<'_, R> {
    fn resolved_slot(&self, slot: Slot, rows: &[Option<R>]) -> Slot {
        if let Some(index) = slot.merge {
            let (left, right) = self.merges[index];
            let left = self.resolved_slot(left, rows);
            if *left.read(rows) == Value::Null {
                return right;
            }
            left
        } else {
            slot
        }
    }

    fn read<'r>(&self, slot: Slot, rows: &'r [Option<R>]) -> &'r Value {
        self.resolved_slot(slot, rows).read(rows)
    }

    fn right_matches(&self, plan: &Bound<'_>) -> Result<Vec<Vec<bool>>> {
        if !plan.keep_right {
            return Ok(Vec::new());
        }
        plan.scope
            .clone()
            .map(|side| {
                let mut matched = Vec::new();
                if self.inputs[side].kind.keep_right {
                    let len = self.indexes[side].len();
                    matched
                        .try_reserve_exact(len)
                        .map_err(|_| Error::OutOfMemory)?;
                    matched.resize(len, false);
                }
                Ok(matched)
            })
            .collect()
    }

    fn unmatched_right(
        &self,
        plan: &Bound<'_>,
        rows: &mut [Option<R>],
        matched: &mut [Vec<bool>],
        emit: &mut Emit<'_, R>,
    ) -> Flow {
        // A right-only row of an earlier join is part of the left input of
        // every later join, so finish the steps in FROM-clause order.
        for side in plan
            .scope
            .clone()
            .filter(|&side| self.inputs[side].kind.keep_right)
        {
            rows[plan.scope.start..side].fill(None);
            for (index, entry) in self.indexes[side].iter().enumerate() {
                if !matched[side - plan.scope.start][index] {
                    rows[side] = Some(entry.row.clone());
                    if self.walk(plan, side + 1, rows, matched, emit)?.is_break() {
                        return Ok(ControlFlow::Break(()));
                    }
                }
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    fn walk(
        &self,
        plan: &Bound<'_>,
        side: usize,
        rows: &mut [Option<R>],
        matched: &mut [Vec<bool>],
        emit: &mut Emit<'_, R>,
    ) -> Flow {
        if side == plan.scope.end {
            for test in &plan.tests {
                if !self.passes(test, rows)? {
                    return Ok(ControlFlow::Continue(()));
                }
            }
            return emit(rows);
        }
        let input = &self.inputs[side];
        let entries = &self.indexes[side];
        let range = if let Some(link) = input.link {
            let key = comparison_value(link.affinity, self.read(link.left, rows));
            if *key == Value::Null {
                0..0
            } else {
                let start =
                    entries.partition_point(|entry| compare(entry.key(input.key), &key).is_lt());
                let len = entries[start..]
                    .partition_point(|entry| compare(entry.key(input.key), &key).is_eq());
                start..start + len
            }
        } else {
            0..entries.len()
        };
        let mut matched_left = false;
        'candidate: for index in range {
            let hit = &entries[index];
            rows[side] = Some(hit.row.clone());
            for test in &input.on {
                if !self.passes(test, rows)? {
                    continue 'candidate;
                }
            }
            // Record ON matches before any WHERE predicates can discard the result.
            matched_left = true;
            if input.kind.keep_right {
                matched[side - plan.scope.start][index] = true;
            }
            if hit.passes && self.walk(plan, side + 1, rows, matched, emit)?.is_break() {
                return Ok(ControlFlow::Break(()));
            }
        }
        if !matched_left
            && input.kind.keep_left
            && input.filters.iter().all(|f| f.test(&Value::Null))
        {
            rows[side] = None;
            return self.walk(plan, side + 1, rows, matched, emit);
        }
        Ok(ControlFlow::Continue(()))
    }

    fn execute(
        &self,
        plan: &Bound<'_>,
        rows: &mut [Option<R>],
        scan: impl FnOnce(&mut [Option<R>], &mut Emit<'_, R>) -> Flow,
        visit: &mut dyn FnMut(QueryRow<'_>) -> Flow,
    ) -> Result<()> {
        let mut limit = plan.limit;
        let mut offset = plan.offset;
        if limit == 0 || (plan.count && offset != 0) {
            return Ok(());
        }
        let keep = usize::try_from(limit.saturating_add(offset)).unwrap_or(usize::MAX);
        let mut sorted = Vec::new();
        let mut count = 0i64;
        let compare_rows = |a: &Vec<Option<R>>, b: &Vec<Option<R>>| {
            for &(slot, descending) in &plan.order {
                let ordering = compare(self.read(slot, a), self.read(slot, b));
                if !ordering.is_eq() {
                    return if descending {
                        ordering.reverse()
                    } else {
                        ordering
                    };
                }
            }
            Ordering::Equal
        };
        let mut output = |rows: &[Option<R>]| {
            if offset > 0 {
                offset -= 1;
                return Ok(ControlFlow::Continue(()));
            }
            let values: Vec<_> = plan
                .slots
                .iter()
                .map(|&slot| self.read(slot, rows))
                .chain(plan.constant)
                .collect();
            let status = visit(QueryRow {
                source: RowSource::Projected(&values),
            })?;
            limit -= 1;
            Ok(if limit == 0 {
                ControlFlow::Break(())
            } else {
                status
            })
        };
        let _ = scan(rows, &mut |rows| {
            if plan.count {
                count = count.checked_add(1).ok_or(Error::Limit)?;
            } else if plan.order.is_empty() {
                return output(rows);
            } else {
                sorted.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
                sorted.push(rows[..plan.scope.end].to_vec());
                if sorted.len() == keep.saturating_mul(2) {
                    sorted.sort_by(compare_rows);
                    sorted.truncate(keep);
                }
            }
            Ok(ControlFlow::Continue(()))
        })?;
        if plan.count {
            let _ = visit(QueryRow::pair(&[Value::Integer(count)], &[], &[0]))?;
        } else {
            sorted.sort_by(compare_rows);
            for row in sorted {
                if output(&row)?.is_break() {
                    break;
                }
            }
        }
        Ok(())
    }

    fn passes(&self, test: &Test<'_>, rows: &mut [Option<R>]) -> Result<bool> {
        let (needle, affinity, negated, query, cache) = match test {
            Test::Literal(slot, filter, affinity) => {
                let value = self.read(*slot, rows);
                return Ok(match affinity {
                    Some(affinity) => filter.test(&comparison_value(*affinity, value)),
                    None => filter.test(value),
                });
            }
            Test::Compare(left, op, right, affinity) => {
                let a = comparison_value(*affinity, self.read(*left, rows));
                let b = comparison_value(*affinity, self.read(*right, rows));
                return Ok(*a != Value::Null && *b != Value::Null && op.matches(compare(&a, &b)));
            }
            Test::Any(alternatives) => {
                'alternative: for tests in alternatives {
                    for test in tests {
                        if !self.passes(test, rows)? {
                            continue 'alternative;
                        }
                    }
                    return Ok(true);
                }
                return Ok(false);
            }
            Test::InList {
                needle,
                affinity,
                negated,
                values,
            } => {
                if values.is_empty() {
                    return Ok(*negated);
                }
                let key = comparison_value(*affinity, self.read(*needle, rows));
                if *key == Value::Null {
                    return Ok(false);
                }
                let found = values
                    .binary_search_by(|value| compare(value, &key))
                    .is_ok();
                return Ok(if *negated {
                    !found && *values[0] != Value::Null
                } else {
                    found
                });
            }
            Test::Subquery {
                needle,
                affinity,
                negated,
                query,
                cache,
            } => (needle, affinity, negated, query, cache),
        };
        let scan = |rows: &mut [Option<R>], emit: &mut Emit<'_, R>| {
            let mut matched = self.right_matches(query)?;
            if self
                .walk(query, query.scope.start, rows, &mut matched, emit)?
                .is_break()
            {
                return Ok(ControlFlow::Break(()));
            }
            self.unmatched_right(query, rows, &mut matched, emit)
        };
        if !query.correlated {
            if cache.get().is_none() {
                let mut set = Vec::new();
                self.execute(query, rows, scan, &mut |row| {
                    set.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
                    if needle.is_none() {
                        set.push(Value::Null);
                        return Ok(ControlFlow::Break(()));
                    }
                    set.push(
                        comparison_value(*affinity, row.get(0).ok_or(Error::InvalidSchema)?)
                            .into_owned(),
                    );
                    Ok(ControlFlow::Continue(()))
                })?;
                set.sort_unstable_by(compare);
                set.dedup_by(|a, b| compare(a, b).is_eq());
                let _ = cache.set(set);
            }
            let set = cache.get().ok_or(Error::InvalidSchema)?;
            if set.is_empty() {
                return Ok(*negated);
            }
            let Some(needle) = needle else {
                return Ok(!negated);
            };
            let key = comparison_value(*affinity, self.read(*needle, rows));
            if *key == Value::Null {
                return Ok(false);
            }
            let found = set.binary_search_by(|v| compare(v, &key)).is_ok();
            return Ok(if *negated {
                !found && set[0] != Value::Null
            } else {
                found
            });
        }
        // Hold a borrowed or shared outer row while the inner scan updates its own slots.
        let slot = needle.map(|slot| self.resolved_slot(slot, rows));
        let outer = slot.and_then(|slot| rows[slot.side].clone());
        let key = slot.map(|slot| {
            comparison_value(
                *affinity,
                outer
                    .as_ref()
                    .map_or(&Value::Null, |row| &row.as_ref()[slot.index]),
            )
        });
        let mut found = false;
        let mut unknown = false;
        self.execute(query, rows, scan, &mut |row| {
            if let Some(key) = &key {
                let value = comparison_value(*affinity, row.get(0).ok_or(Error::InvalidSchema)?);
                if **key == Value::Null || *value == Value::Null {
                    unknown = true;
                } else if compare(key, &value).is_eq() {
                    found = true;
                }
            } else {
                found = true;
            }
            Ok(if found || (*negated && unknown) {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            })
        })?;
        Ok(if *negated { !found && !unknown } else { found })
    }
}
