use super::*;
use alloc::{boxed::Box, format};
use core::{cell::OnceCell, ops::Range};

mod bind;
mod multi;

const MAX_TABLES: usize = 64;
const MAX_DEPTH: usize = 16;

struct ColumnRef {
    qualifier: Option<String>,
    name: String,
}

enum Item {
    Star(Option<String>),
    Column(ColumnRef, Option<String>),
    Count(Option<ColumnRef>, Option<String>),
    Constant(Expr),
}

struct Table {
    name: String,
    alias: Option<String>,
}

#[derive(Clone, Copy, Default)]
struct JoinKind {
    keep_left: bool,
    keep_right: bool,
}

struct Step {
    kind: JoinKind,
    condition: JoinCondition,
}

enum JoinCondition {
    On(Vec<Term>),
    Using(Vec<String>),
    Natural,
}

enum Term {
    Literal(Option<String>, Predicate),
    Compare(ColumnRef, Op, ColumnRef),
    Any(Vec<Vec<Term>>),
    InList {
        needle: ColumnRef,
        negated: bool,
        values: Vec<Expr>,
    },
    Subquery {
        needle: Option<ColumnRef>,
        negated: bool,
        query: Box<Join>,
    },
}

pub(super) struct Join {
    tables: Vec<Table>,
    steps: Vec<Step>,
    items: Vec<Item>,
    grouping: Option<Box<aggregate::Grouping>>,
    filters: Vec<Term>,
    order: Vec<(ColumnRef, bool)>,
    window: Window,
}

impl Parser<'_> {
    fn alias(&mut self) -> Result<Option<String>> {
        if self.word("AS")?
            || (matches!(self.next, Token::Word(_) | Token::Ident(_))
                && ![
                    "FROM", "INNER", "LEFT", "RIGHT", "FULL", "CROSS", "NATURAL", "OUTER", "JOIN",
                    "ON", "USING", "WHERE", "GROUP", "HAVING", "ORDER", "LIMIT", "OFFSET", "UNION",
                ]
                .iter()
                .any(|word| self.is_word(word)))
        {
            Ok(Some(self.ident()?))
        } else {
            Ok(None)
        }
    }

    fn column_ref(&mut self) -> Result<ColumnRef> {
        let first = self.ident()?;
        if self.mark(b'.')? {
            Ok(ColumnRef {
                qualifier: Some(first),
                name: self.ident()?,
            })
        } else {
            Ok(ColumnRef {
                qualifier: None,
                name: first,
            })
        }
    }

    fn item(&mut self) -> Result<Item> {
        if matches!(self.next, Token::Literal(_) | Token::Parameter(_)) || self.is_word("NULL") {
            return Ok(Item::Constant(self.expr()?));
        }
        if self.mark(b'*')? {
            return Ok(Item::Star(None));
        }
        let first = self.ident()?;
        if first.eq_ignore_ascii_case("COUNT") && self.mark(b'(')? {
            let column = if self.mark(b'*')? {
                None
            } else {
                Some(self.column_ref()?)
            };
            self.expect_mark(b')')?;
            return Ok(Item::Count(column, self.alias()?));
        }
        let column = if self.mark(b'.')? {
            if self.mark(b'*')? {
                return Ok(Item::Star(Some(first)));
            }
            ColumnRef {
                qualifier: Some(first),
                name: self.ident()?,
            }
        } else {
            ColumnRef {
                qualifier: None,
                name: first,
            }
        };
        Ok(Item::Column(column, self.alias()?))
    }

    fn select_conditions(&mut self, depth: usize) -> Result<Vec<Term>> {
        if depth > MAX_DEPTH {
            return Err(Error::Limit);
        }
        let first = self.conjunction(|parser| parser.select_term(depth))?;
        if !self.word("OR")? {
            return Ok(first);
        }
        let mut alternatives = vec![first];
        loop {
            if alternatives.len() == MAX_COLUMNS {
                return Err(Error::Limit);
            }
            alternatives.push(self.conjunction(|parser| parser.select_term(depth))?);
            if !self.word("OR")? {
                return Ok(vec![Term::Any(alternatives)]);
            }
        }
    }

    fn select_term(&mut self, depth: usize) -> Result<Term> {
        if self.mark(b'(')? {
            let mut terms = self.select_conditions(depth + 1)?;
            self.expect_mark(b')')?;
            return Ok(if terms.len() == 1 {
                terms.pop().unwrap()
            } else {
                Term::Any(vec![terms])
            });
        }
        let negated = self.word("NOT")?;
        let (needle, negated) = if self.word("EXISTS")? {
            (None, negated)
        } else {
            if negated {
                return Err(self.syntax());
            }
            let left = self.column_ref()?;
            if let Token::Compare(op) = self.next {
                self.bump()?;
                if matches!(self.next, Token::Word(_) | Token::Ident(_)) && !self.is_word("NULL") {
                    return Ok(Term::Compare(left, op, self.column_ref()?));
                }
                return Ok(Term::Literal(
                    left.qualifier,
                    Predicate {
                        column: left.name,
                        op,
                        value: self.expr()?,
                    },
                ));
            }
            if self.is_word("IS") {
                return Ok(Term::Literal(
                    left.qualifier,
                    self.predicate_tail(left.name)?,
                ));
            }
            let negated = self.word("NOT")?;
            self.expect_word("IN")?;
            (Some(left), negated)
        };
        self.expect_mark(b'(')?;
        if !self.word("SELECT")? {
            let needle = needle.ok_or_else(|| self.syntax())?;
            let values = if self.mark(b')')? {
                Vec::new()
            } else {
                let values = self.list(Self::expr)?;
                self.expect_mark(b')')?;
                values
            };
            return Ok(Term::InList {
                needle,
                negated,
                values,
            });
        }
        let query = Box::new(self.select_body(depth + 1)?);
        self.expect_mark(b')')?;
        Ok(Term::Subquery {
            needle,
            negated,
            query,
        })
    }

    fn select_body(&mut self, depth: usize) -> Result<Join> {
        if depth > MAX_DEPTH {
            return Err(Error::Limit);
        }
        let items = self.list(Self::item)?;
        let mut query = self.select_from(depth)?;
        query.items = items;
        if self.word("ORDER")? {
            self.expect_word("BY")?;
            query.order = self.list(|parser| Ok((parser.column_ref()?, parser.descending()?)))?;
        }
        query.window = self.window()?;
        Ok(query)
    }

    pub(super) fn select_from(&mut self, depth: usize) -> Result<Join> {
        self.expect_word("FROM")?;
        let mut tables = vec![Table {
            name: self.ident()?,
            alias: self.alias()?,
        }];
        let mut steps = Vec::new();
        while ["LEFT", "RIGHT", "FULL", "INNER", "CROSS", "NATURAL", "JOIN"]
            .iter()
            .any(|word| self.is_word(word))
        {
            if tables.len() == MAX_TABLES {
                return Err(Error::Limit);
            }
            let natural = self.word("NATURAL")?;
            let full = self.word("FULL")?;
            let keep_left = full || self.word("LEFT")?;
            let kind = JoinKind {
                keep_left,
                keep_right: full || (!keep_left && self.word("RIGHT")?),
            };
            if kind.keep_left || kind.keep_right {
                self.word("OUTER")?;
            } else if !self.word("CROSS")? {
                self.word("INNER")?;
            }
            self.expect_word("JOIN")?;
            tables.push(Table {
                name: self.ident()?,
                alias: self.alias()?,
            });
            let condition = if natural {
                JoinCondition::Natural
            } else if self.word("ON")? {
                JoinCondition::On(self.select_conditions(depth)?)
            } else if self.word("USING")? {
                self.expect_mark(b'(')?;
                let columns = self.list(Self::ident)?;
                self.expect_mark(b')')?;
                JoinCondition::Using(columns)
            } else {
                JoinCondition::On(Vec::new())
            };
            steps.push(Step { kind, condition });
        }
        let filters = if self.word("WHERE")? {
            self.select_conditions(depth)?
        } else {
            Vec::new()
        };
        Ok(Join {
            tables,
            steps,
            items: Vec::new(),
            grouping: None,
            filters,
            order: Vec::new(),
            window: Window {
                limit: None,
                offset: None,
            },
        })
    }

    pub(super) fn select(&mut self) -> Result<Action> {
        let mut query = self.select_body(0)?;
        let simple = query.tables.len() == 1
            && query.tables[0].alias.is_none()
            && query
                .filters
                .iter()
                .all(|t| matches!(t, Term::Literal(None, _)))
            && query.order.len() <= 1
            && query.order.iter().all(|(c, _)| c.qualifier.is_none())
            && (matches!(
                query.items.as_slice(),
                [Item::Star(None)] | [Item::Count(None, None)]
            ) || query
                .items
                .iter()
                .all(|i| matches!(i, Item::Column(c, None) if c.qualifier.is_none())));
        if !simple {
            if query.table_names().len() > MAX_TABLES {
                return Err(Error::Limit);
            }
            return Ok(Action::Select(Select::Join(Box::new(query))));
        }
        let projection = match query.items.as_slice() {
            [Item::Star(None)] => Projection::All,
            [Item::Count(None, None)] => Projection::Count,
            _ => Projection::Columns(
                query
                    .items
                    .into_iter()
                    .map(|item| {
                        let Item::Column(c, _) = item else {
                            unreachable!()
                        };
                        c.name
                    })
                    .collect(),
            ),
        };
        let filters = query
            .filters
            .into_iter()
            .map(|term| {
                let Term::Literal(_, predicate) = term else {
                    unreachable!()
                };
                predicate
            })
            .collect();
        Ok(Action::Select(Select::Single(SingleSelect {
            table: query.tables.remove(0).name,
            projection,
            filters,
            order: query.order.pop().map(|(c, d)| (c.name, d)),
            window: query.window,
        })))
    }
}

impl Join {
    pub(super) fn aggregate(mut self, grouping: aggregate::Grouping) -> Result<Action> {
        if self.tables.len() == 1
            && self
                .filters
                .iter()
                .all(|term| matches!(term, Term::Literal(..)))
        {
            let table = self.tables.remove(0);
            let name = table.alias.as_ref().unwrap_or(&table.name);
            let filters = self
                .filters
                .into_iter()
                .map(|term| {
                    let Term::Literal(qualifier, filter) = term else {
                        unreachable!()
                    };
                    if qualifier.is_some_and(|q| !q.eq_ignore_ascii_case(name)) {
                        return Err(Error::NoSuchColumn);
                    }
                    Ok(filter)
                })
                .collect::<Result<_>>()?;
            return Ok(Action::Select(Select::Aggregate(Box::new(
                aggregate::Query {
                    table: table.name,
                    alias: table.alias,
                    filters,
                    grouping,
                },
            ))));
        }
        if self.table_names().len() > MAX_TABLES {
            return Err(Error::Limit);
        }
        self.grouping = Some(Box::new(grouping));
        Ok(Action::Select(Select::Join(Box::new(self))))
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Slot {
    side: usize,
    index: usize,
    merge: Option<usize>,
}

impl Slot {
    fn value<R: AsRef<[Value]>>(self, pair: &(R, Option<R>)) -> &Value {
        if self.side == 0 {
            &pair.0.as_ref()[self.index]
        } else {
            pair.1
                .as_ref()
                .map_or(&Value::Null, |row| &row.as_ref()[self.index])
        }
    }
}

#[derive(Clone, Copy)]
struct Link {
    left: Slot,
    affinity: Affinity,
}

pub(super) struct Input<'a> {
    table: &'a str,
    name: &'a str,
    schema: &'a Schema,
    stored: usize,
    rowid: bool,
    link: Option<Link>,
    kind: JoinKind,
    on: Vec<bind::Test<'a>>,
    side: usize,
    columns: Vec<usize>,
    key: usize,
    filters: Vec<Filter<'a>>,
    range: RangeInclusive<i64>,
    descending: bool,
}

impl Input<'_> {
    fn slot(&mut self, column: usize) -> Slot {
        let index = self
            .columns
            .iter()
            .position(|&i| i == column)
            .unwrap_or_else(|| {
                self.columns.push(column);
                self.columns.len() - 1
            });
        Slot {
            side: self.side,
            index,
            merge: None,
        }
    }

    fn primary(&self) -> Option<Slot> {
        if !self.rowid {
            return None;
        }
        let index = self
            .columns
            .iter()
            .position(|&i| i == self.schema.primary_key())?;
        Some(Slot {
            side: self.side,
            index,
            merge: None,
        })
    }
}

struct Plan<'a> {
    inputs: [Input<'a>; 2],
    outer: bool,
    affinity: Affinity,
    names: Vec<String>,
    columns: Vec<usize>,
    count: bool,
    order: Vec<(Slot, bool)>,
    limit: u64,
    offset: u64,
}

pub(super) trait Source {
    type Row: AsRef<[Value]> + Clone;
    const BORROWED: bool = false;
    const STREAM_BATCH: usize = 64;

    fn stream_probe(
        &mut self,
        _inputs: &[Input<'_>; 2],
        _unmatched: bool,
        _output: impl FnMut(&[Value], Option<&[Value]>) -> Flow,
    ) -> Result<bool> {
        Ok(false)
    }

    fn read(
        &mut self,
        input: &Input<'_>,
        keys: RangeInclusive<i64>,
        visit: impl FnMut(i64, Self::Row) -> Result<ControlFlow<()>>,
    ) -> Result<ControlFlow<()>>;
}

fn native_scan(
    view: &mut impl View,
    input: &Input<'_>,
    keys: RangeInclusive<i64>,
    mut visit: impl FnMut(i64, &[Value]) -> Result<ControlFlow<()>>,
) -> Result<ControlFlow<()>> {
    if keys.start() == keys.end() {
        let key = *keys.start();
        return match view.get(input.table, key)? {
            Some(values) => visit(key, values),
            None => Ok(ControlFlow::Continue(())),
        };
    }
    let mut result = Ok(ControlFlow::Continue(()));
    let _ = view.scan(input.table, keys, input.descending, |key, values| {
        result = visit(key, values);
        result.unwrap_or(ControlFlow::Break(()))
    })?;
    result
}

impl<'a> Source for &'a Snapshot {
    type Row = &'a [Value];
    const BORROWED: bool = true;

    fn read(
        &mut self,
        input: &Input<'_>,
        keys: RangeInclusive<i64>,
        mut visit: impl FnMut(i64, Self::Row) -> Result<ControlFlow<()>>,
    ) -> Result<ControlFlow<()>> {
        let snapshot = *self;
        if keys.start() == keys.end() {
            let key = *keys.start();
            return match snapshot.get(input.table, key)? {
                Some(row) => visit(key, row),
                None => Ok(ControlFlow::Continue(())),
            };
        }
        // Reborrow from the immutable snapshot so sorted rows can outlive the scan callback.
        native_scan(self, input, keys, |key, _| {
            visit(key, snapshot.get(input.table, key)?.ok_or(Error::Corrupt)?)
        })
    }
}

impl Source for Transaction {
    type Row = crate::Shared<[Value]>;

    fn read(
        &mut self,
        input: &Input<'_>,
        keys: RangeInclusive<i64>,
        mut visit: impl FnMut(i64, Self::Row) -> Result<ControlFlow<()>>,
    ) -> Result<ControlFlow<()>> {
        native_scan(self, input, keys, |key, values| {
            let row: Vec<_> = input.columns.iter().map(|&i| values[i].clone()).collect();
            visit(key, row.into())
        })
    }
}

struct Image<'a, S, B> {
    reader: &'a mut SqliteReader<S, B>,
    left: &'a page_write::ImageTable,
    others: &'a [page_write::ImageTable],
    buffer: &'a mut [u8],
}

impl<S: ReadAt, B: AsMut<[u8]>> Source for Image<'_, S, B> {
    type Row = crate::Shared<[Value]>;
    // A callback may stop before a later payload exceeds the caller's record buffer.
    const STREAM_BATCH: usize = 1;

    fn stream_probe(
        &mut self,
        [left, right]: &[Input<'_>; 2],
        unmatched: bool,
        mut output: impl FnMut(&[Value], Option<&[Value]>) -> Flow,
    ) -> Result<bool> {
        let inner = &self.others[0];
        let mut outer_row = vec![Value::Null; left.columns.len()];
        let mut inner_row = vec![Value::Null; right.columns.len()];
        let only_keys = |input: &Input<'_>| {
            input
                .columns
                .iter()
                .all(|&i| i == input.schema.primary_key())
        };
        let left_keys = only_keys(left);
        let right_keys = only_keys(right);
        // Reborrow the same reader for the probe while the outer walk keeps
        // its position. Neither row borrows a page after projection.
        let _ = self.reader.scan_cells(
            self.left.root,
            left.range.clone(),
            left.descending,
            |reader, page, cell| {
                let id = cell.key;
                if left_keys {
                    outer_row.fill(Value::Integer(id));
                } else {
                    let record = reader.payload(page, cell, self.buffer)?;
                    project_record(
                        record,
                        id,
                        left.schema,
                        Some(&self.left.layout),
                        &left.columns,
                        &mut outer_row,
                    )?;
                }
                if !matches(&left.filters, &outer_row) {
                    return Ok(ControlFlow::Continue(()));
                }
                if let Some(key) = integer_key(&outer_row[left.key])
                    && right.range.contains(&key)
                {
                    let hit = reader.scan_impl(
                        inner.root,
                        key..=key,
                        false,
                        (!right_keys).then_some(&mut *self.buffer),
                        |id, record| {
                            if let Some(record) = record {
                                project_record(
                                    record,
                                    id,
                                    right.schema,
                                    Some(&inner.layout),
                                    &right.columns,
                                    &mut inner_row,
                                )?;
                            } else {
                                inner_row.fill(Value::Integer(id));
                            }
                            Ok(ControlFlow::Break(()))
                        },
                    )?;
                    if hit.is_break() {
                        return if matches(&right.filters, &inner_row) {
                            output(&outer_row, Some(&inner_row))
                        } else {
                            Ok(ControlFlow::Continue(()))
                        };
                    }
                }
                if unmatched {
                    output(&outer_row, None)
                } else {
                    Ok(ControlFlow::Continue(()))
                }
            },
        )?;
        Ok(true)
    }

    fn read(
        &mut self,
        input: &Input<'_>,
        keys: RangeInclusive<i64>,
        mut visit: impl FnMut(i64, Self::Row) -> Result<ControlFlow<()>>,
    ) -> Result<ControlFlow<()>> {
        let table = if input.side == 0 {
            self.left
        } else {
            &self.others[input.side - 1]
        };
        if !table.layout.without_rowid
            && input
                .columns
                .iter()
                .all(|&i| i == input.schema.primary_key())
        {
            return self
                .reader
                .scan_rowids(table.root, keys, input.descending, |key| {
                    visit(key, vec![Value::Integer(key); input.columns.len()].into())
                });
        }
        table.scan(
            self.reader,
            keys,
            input.descending,
            self.buffer,
            |key, record| {
                let mut row = vec![Value::Null; input.columns.len()];
                project_record(
                    record,
                    key,
                    input.schema,
                    Some(&table.layout),
                    &input.columns,
                    &mut row,
                )?;
                visit(key, row.into())
            },
        )
    }
}

struct Entry<R> {
    row: R,
    converted: Option<Value>,
    passes: bool,
}

impl<R: AsRef<[Value]>> Entry<R> {
    fn key(&self, index: usize) -> &Value {
        self.converted.as_ref().unwrap_or(&self.row.as_ref()[index])
    }
}

type Flow = Result<ControlFlow<()>>;

impl Plan<'_> {
    fn run<S: Source>(
        self,
        source: &mut S,
        mut visit: impl FnMut(QueryRow<'_>) -> Flow,
    ) -> Result<Vec<String>> {
        if self.limit == 0 || (self.count && self.offset != 0) {
            return Ok(self.names);
        }
        let nulls = vec![Value::Null; self.inputs[1].columns.len()];
        let unmatched = self.outer && matches(&self.inputs[1].filters, &nulls);
        let mut limit = self.limit;
        let mut offset = self.offset;
        let mut total = 0i64;
        let mut sorted = Vec::new();
        let keep = usize::try_from(limit.saturating_add(offset)).unwrap_or(usize::MAX);
        let compare_rows = |a: &(S::Row, Option<S::Row>), b: &(S::Row, Option<S::Row>)| {
            for &(slot, descending) in &self.order {
                let order = compare(slot.value(a), slot.value(b));
                if !order.is_eq() {
                    return if descending { order.reverse() } else { order };
                }
            }
            Ordering::Equal
        };
        let mut output = |left: &[Value], right: Option<&[Value]>| {
            if offset != 0 {
                offset -= 1;
                return Ok(ControlFlow::Continue(()));
            }
            let row = QueryRow::pair(left, right.unwrap_or(&nulls), &self.columns);
            limit -= 1;
            let status = visit(row)?;
            Ok(if limit == 0 {
                ControlFlow::Break(())
            } else {
                status
            })
        };
        let [left, right] = &self.inputs;
        let probe =
            left.rowid && right.rowid && right.columns[right.key] == right.schema.primary_key();
        let readable = !left.range.is_empty() && !right.range.is_empty();
        if readable
            && probe
            && !self.count
            && self.order.is_empty()
            && source.stream_probe(&self.inputs, unmatched, &mut output)?
        {
            return Ok(self.names);
        }
        let mut emit = |left: &S::Row, right: Option<&S::Row>, n: usize| {
            if self.count {
                total = total
                    .checked_add(i64::try_from(n).map_err(|_| Error::Limit)?)
                    .ok_or(Error::Limit)?;
            } else if self.order.is_empty() {
                return output(left.as_ref(), right.map(AsRef::as_ref));
            } else {
                sorted.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
                sorted.push((left.clone(), right.cloned()));
                // Bound the sort workspace for ORDER BY ... LIMIT, preserving ties.
                if sorted.len() == keep.saturating_mul(2) {
                    sorted.sort_by(compare_rows);
                    sorted.truncate(keep);
                }
            }
            Ok(ControlFlow::Continue(()))
        };
        if readable {
            if probe {
                self.probe(source, unmatched, &mut emit)?;
            } else {
                self.lookup(source, unmatched, &mut emit)?;
            }
        }
        if self.count {
            let _ = visit(QueryRow::pair(&[Value::Integer(total)], &[], &[0]))?;
        } else if !sorted.is_empty() {
            sorted.sort_by(compare_rows);
            for (left, right) in sorted {
                if output(left.as_ref(), right.as_ref().map(AsRef::as_ref))?.is_break() {
                    break;
                }
            }
        }
        Ok(self.names)
    }

    fn probe<S: Source>(
        &self,
        source: &mut S,
        unmatched: bool,
        mut emit: impl FnMut(&S::Row, Option<&S::Row>, usize) -> Flow,
    ) -> Result<()> {
        let [left, right] = &self.inputs;
        let mut range = left.range.clone();
        // Both inputs share one mutable reader or transaction. Resume the left scan
        // between batches, releasing its borrow before the point reads on the right.
        let streaming = !self.count && self.order.is_empty();
        let maximum = if streaming { S::STREAM_BATCH } else { 64 };
        let mut remaining = self.limit.saturating_add(self.offset);
        let mut batch = Vec::with_capacity(maximum);
        while !range.is_empty() {
            let batch_size = if streaming {
                remaining.min(maximum as u64) as usize
            } else {
                maximum
            };
            let mut last = 0;
            let more = source.read(left, range.clone(), |key, row| {
                if matches(&left.filters, row.as_ref()) {
                    batch.push(row);
                    if batch.len() == batch_size {
                        last = key;
                        return Ok(ControlFlow::Break(()));
                    }
                }
                Ok(ControlFlow::Continue(()))
            })?;
            for row in batch.drain(..) {
                let mut found = None;
                if let Some(key) = integer_key(&row.as_ref()[left.key])
                    && right.range.contains(&key)
                {
                    let _ = source.read(right, key..=key, |_, hit| {
                        found = Some(hit);
                        Ok(ControlFlow::Break(()))
                    })?;
                }
                let passes = found
                    .as_ref()
                    .map_or(unmatched, |hit| matches(&right.filters, hit.as_ref()));
                if passes {
                    if emit(&row, found.as_ref(), 1)?.is_break() {
                        return Ok(());
                    }
                    if streaming {
                        remaining -= 1;
                    }
                }
            }
            if more.is_continue() {
                break;
            }
            range = if left.descending {
                if last == *range.start() {
                    break;
                }
                *range.start()..=last - 1
            } else {
                if last == *range.end() {
                    break;
                }
                last + 1..=*range.end()
            };
        }
        Ok(())
    }

    fn lookup<S: Source>(
        &self,
        source: &mut S,
        unmatched: bool,
        mut emit: impl FnMut(&S::Row, Option<&S::Row>, usize) -> Flow,
    ) -> Result<()> {
        let [left, right] = &self.inputs;
        let mut index = Vec::new();
        let _ = source.read(right, right.range.clone(), |_, row| {
            let key = &row.as_ref()[right.key];
            let passes = matches(&right.filters, row.as_ref());
            // Keep rejected keys when a null-extended row would pass WHERE.
            if (passes || unmatched) && !matches!(key, Value::Null) {
                let converted = match comparison_value(self.affinity, key) {
                    Cow::Owned(value) => Some(value),
                    Cow::Borrowed(_) => None,
                };
                index.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
                index.push(Entry {
                    row,
                    converted,
                    passes,
                });
            }
            Ok(ControlFlow::Continue(()))
        })?;
        index.sort_by(|a, b| {
            compare(a.key(right.key), b.key(right.key)).then_with(|| b.passes.cmp(&a.passes))
        });
        let _ = source.read(left, left.range.clone(), |_, l| {
            if !matches(&left.filters, l.as_ref()) {
                return Ok(ControlFlow::Continue(()));
            }
            let key = comparison_value(self.affinity, &l.as_ref()[left.key]);
            let start = index.partition_point(|entry| compare(entry.key(right.key), &key).is_lt());
            let rest = &index[start..];
            let equal = |entry: &Entry<S::Row>| compare(entry.key(right.key), &key).is_eq();
            if !rest.first().is_some_and(equal) {
                if unmatched {
                    return emit(&l, None, 1);
                }
            } else {
                let len = rest.partition_point(|entry| entry.passes && equal(entry));
                if self.count {
                    return emit(&l, None, len);
                }
                for entry in &rest[..len] {
                    if emit(&l, Some(&entry.row), 1)?.is_break() {
                        return Ok(ControlFlow::Break(()));
                    }
                }
            }
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(())
    }
}
