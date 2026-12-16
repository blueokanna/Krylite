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
    indexes: Vec<Vec<Entry<R>>>,
}

pub(super) fn run<S: Source>(
    plan: &Bound<'_>,
    inputs: &[Input<'_>],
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
                if !passes && !input.outer {
                    return Ok(ControlFlow::Continue(()));
                }
                let mut converted = None;
                if let Some(link) = input.link {
                    let key = &row.as_ref()[input.key];
                    if *key == Value::Null {
                        return Ok(ControlFlow::Continue(()));
                    }
                    if let Cow::Owned(value) = comparison_value(link.affinity, key) {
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
    let data = Data { inputs, indexes };
    let mut rows = vec![None; inputs.len()];
    let first = &inputs[0];
    data.execute(
        plan,
        &mut rows,
        |rows, emit| {
            if first.range.is_empty() {
                return Ok(ControlFlow::Continue(()));
            }
            source.read(first, first.range.clone(), |_, row| {
                if !matches(&first.filters, row.as_ref()) {
                    return Ok(ControlFlow::Continue(()));
                }
                rows[0] = Some(row);
                data.walk(plan, 1, rows, emit)
            })
        },
        &mut visit,
    )
}

type Emit<'a, R> = dyn FnMut(&[Option<R>]) -> Flow + 'a;

impl<R: AsRef<[Value]> + Clone> Data<'_, R> {
    fn walk(
        &self,
        plan: &Bound<'_>,
        side: usize,
        rows: &mut [Option<R>],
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
        let mut hits = self.indexes[side].as_slice();
        if let Some(link) = input.link {
            let key = comparison_value(link.affinity, link.left.read(rows));
            let start = hits.partition_point(|entry| compare(entry.key(input.key), &key).is_lt());
            let rest = &hits[start..];
            let len = rest.partition_point(|entry| compare(entry.key(input.key), &key).is_eq());
            hits = &rest[..len];
        }
        let mut matched = false;
        'candidate: for hit in hits {
            rows[side] = Some(hit.row.clone());
            for test in &input.on {
                if !self.passes(test, rows)? {
                    continue 'candidate;
                }
            }
            // ON determines whether LEFT JOIN needs a NULL row. A subsequent
            // WHERE rejection never turns a real match into an unmatched row.
            matched = true;
            if hit.passes && self.walk(plan, side + 1, rows, emit)?.is_break() {
                return Ok(ControlFlow::Break(()));
            }
        }
        if !matched && input.outer && input.filters.iter().all(|f| f.test(&Value::Null)) {
            rows[side] = None;
            return self.walk(plan, side + 1, rows, emit);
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
                let ordering = compare(slot.read(a), slot.read(b));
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
                .map(|slot| slot.read(rows))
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
            Test::Literal(slot, filter) => return Ok(filter.test(slot.read(rows))),
            Test::Compare(left, op, right, affinity) => {
                let a = comparison_value(*affinity, left.read(rows));
                let b = comparison_value(*affinity, right.read(rows));
                return Ok(*a != Value::Null && *b != Value::Null && op.matches(compare(&a, &b)));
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
            self.walk(query, query.scope.start, rows, emit)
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
            let key = comparison_value(*affinity, needle.read(rows));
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
        let outer = needle.and_then(|slot| rows[slot.side].clone());
        let key = needle.map(|slot| {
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
