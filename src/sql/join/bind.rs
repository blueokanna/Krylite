use super::*;

#[derive(Clone, Copy, PartialEq)]
enum ResultMode {
    Named,
    Values,
    Exists,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FilterClause {
    Where,
    On(usize),
    Alternative,
}

#[derive(Clone, Copy)]
struct Binding {
    side: usize,
    column: usize,
    merge: Option<usize>,
}

struct Visible<'a> {
    name: &'a str,
    binding: Binding,
}

struct Scope<'a> {
    tables: Range<usize>,
    visible: Option<Vec<Visible<'a>>>,
}

struct Binder<'a> {
    inputs: Vec<Input<'a>>,
    scopes: Vec<Scope<'a>>,
    merges: Vec<(Slot, Slot)>,
    parameters: &'a [Value],
}

pub(super) struct Bound<'a> {
    pub(super) scope: Range<usize>,
    pub(super) slots: Vec<Slot>,
    pub(super) constant: Option<&'a Value>,
    pub(super) count: bool,
    pub(super) order: Vec<(Slot, bool)>,
    pub(super) limit: u64,
    pub(super) offset: u64,
    pub(super) tests: Vec<Test<'a>>,
    pub(super) correlated: bool,
    pub(super) keep_right: bool,
    visible: Option<Vec<Visible<'a>>>,
    names: Vec<String>,
}

pub(super) enum Test<'a> {
    Compare(Slot, Op, Slot, Affinity),
    Literal(Slot, Filter<'a>, Option<Affinity>),
    Any(Vec<Vec<Test<'a>>>),
    InList {
        needle: Slot,
        affinity: Affinity,
        negated: bool,
        values: Vec<Cow<'a, Value>>,
    },
    Subquery {
        needle: Option<Slot>,
        affinity: Affinity,
        negated: bool,
        query: Box<Bound<'a>>,
        cache: OnceCell<Vec<Value>>,
    },
}

impl Join {
    pub(in crate::sql) fn table_names(&self) -> Vec<&str> {
        fn append_term<'a>(term: &'a Term, names: &mut Vec<&'a str>) {
            match term {
                Term::Subquery { query, .. } => append(query, names),
                Term::Any(alternatives) => {
                    for term in alternatives.iter().flatten() {
                        append_term(term, names);
                    }
                }
                _ => {}
            }
        }

        fn append<'a>(query: &'a Join, names: &mut Vec<&'a str>) {
            names.extend(query.tables.iter().map(|table| table.name.as_str()));
            for step in &query.steps {
                if let JoinCondition::On(terms) = &step.condition {
                    for term in terms {
                        append_term(term, names);
                    }
                }
            }
            for term in &query.filters {
                append_term(term, names);
            }
        }
        let mut names = Vec::new();
        append(self, &mut names);
        names
    }

    pub(in crate::sql) fn native<V: View>(
        &self,
        view: &mut V,
        parameters: &[Value],
        visit: impl FnMut(QueryRow<'_>) -> Flow,
    ) -> Result<Vec<String>> {
        let schemas = self
            .table_names()
            .into_iter()
            .map(|name| view.schema(name).cloned())
            .collect::<Result<Vec<_>>>()?;
        self.run(
            view,
            schemas.iter().map(|schema| (schema, None)),
            parameters,
            true,
            visit,
        )
    }

    pub(in crate::sql) fn query_each(
        &self,
        mut snapshot: &Snapshot,
        parameters: &[Value],
        visit: impl FnMut(QueryRow<'_>) -> Flow,
    ) -> Result<()> {
        let schemas = self
            .table_names()
            .into_iter()
            .map(|name| Ok((snapshot.schema(name)?, None)))
            .collect::<Result<Vec<_>>>()?;
        self.run(&mut snapshot, schemas.into_iter(), parameters, false, visit)?;
        Ok(())
    }

    pub(in crate::sql) fn sqlite<S: ReadAt, B: AsMut<[u8]>>(
        &self,
        query: &mut SqliteQuery<'_, '_, S, B>,
        parameters: &[Value],
        buffer: &mut [u8],
        mut visit: impl FnMut(&[Value]) -> Flow,
    ) -> Result<Vec<String>> {
        let mut source = Image {
            reader: query.reader,
            left: &query.left,
            others: &query.others,
            buffer,
        };
        let schemas = core::iter::once(&query.left)
            .chain(&query.others)
            .map(|table| (&table.schema, Some(&table.layout)));
        let mut output = Vec::new();
        self.run(&mut source, schemas, parameters, true, |row| {
            output.clear();
            output.extend(row.values().cloned());
            visit(&output)
        })
    }

    fn run<'a, S: Source>(
        &'a self,
        source: &mut S,
        mut schemas: impl Iterator<Item = (&'a Schema, Option<&'a page_write::RowLayout>)>,
        parameters: &'a [Value],
        with_names: bool,
        visit: impl FnMut(QueryRow<'_>) -> Flow,
    ) -> Result<Vec<String>> {
        let mut binder = Binder {
            inputs: Vec::new(),
            scopes: Vec::new(),
            merges: Vec::new(),
            parameters,
        };
        let mode = if with_names {
            ResultMode::Named
        } else {
            ResultMode::Values
        };
        let mut plan = binder.bind(self, &mut schemas, S::BORROWED, mode)?;
        if let Some(grouping) = &self.grouping {
            use aggregate::SourceColumn;
            let tables: Vec<_> = binder.inputs[plan.scope.clone()]
                .iter()
                .map(|input| aggregate::Relation {
                    name: input.name,
                    schema: input.schema,
                    stored: input.stored,
                })
                .collect();
            let joined = plan.visible.as_ref().map(|visible| {
                visible
                    .iter()
                    .enumerate()
                    .map(|(index, visible)| {
                        let Binding {
                            side,
                            column,
                            merge,
                        } = visible.binding;
                        aggregate::JoinedColumn {
                            name: visible.name,
                            affinity: binder.inputs[side].schema.columns()[column].affinity,
                            source: if merge.is_some() {
                                SourceColumn::Merged(index)
                            } else {
                                SourceColumn::Physical(side - plan.scope.start, column)
                            },
                        }
                    })
                    .collect::<Vec<_>>()
            });
            let reduction = grouping.bind(&tables, joined.as_deref(), parameters)?;
            for &column in &reduction.columns {
                let slot = match column {
                    SourceColumn::Physical(side, column) => {
                        binder.inputs[plan.scope.start + side].slot(column)
                    }
                    SourceColumn::Merged(index) => {
                        binder.slot(plan.visible.as_ref().unwrap()[index].binding)
                    }
                };
                plan.slots.push(slot);
            }
            return reduction.joined(
                |collect| {
                    Self::execute(source, plan, binder.inputs, &binder.merges, collect).map(|_| ())
                },
                visit,
            );
        }
        Self::execute(source, plan, binder.inputs, &binder.merges, visit)
    }

    fn execute<'a, S: Source>(
        source: &mut S,
        plan: Bound<'a>,
        inputs: Vec<Input<'a>>,
        merges: &[(Slot, Slot)],
        visit: impl FnMut(QueryRow<'_>) -> Flow,
    ) -> Result<Vec<String>> {
        if !plan.keep_right
            && inputs.len() == 2
            && plan.scope.len() == 2
            && inputs[1].link.is_some()
            && inputs[1].on.is_empty()
            && plan.tests.is_empty()
            && plan.constant.is_none()
        {
            let mut inputs: [Input<'_>; 2] = inputs.try_into().map_err(|_| Error::InvalidSchema)?;
            let link = inputs[1].link.ok_or(Error::InvalidSchema)?;
            inputs[0].key = link.left.index;
            let columns = plan
                .slots
                .into_iter()
                .map(|slot| {
                    if slot.side == 0 {
                        slot.index
                    } else {
                        inputs[0].columns.len() + slot.index
                    }
                })
                .collect();
            return Plan {
                outer: inputs[1].kind.keep_left,
                inputs,
                affinity: link.affinity,
                names: plan.names,
                columns,
                count: plan.count,
                order: plan.order,
                limit: plan.limit,
                offset: plan.offset,
            }
            .run(source, visit);
        }
        multi::run(&plan, &inputs, merges, source, visit)?;
        Ok(plan.names)
    }
}

impl<'a> Binder<'a> {
    fn resolve(&self, qualifier: Option<&str>, name: &str) -> Result<Binding> {
        for scope in self.scopes.iter().rev() {
            if let Some(qualifier) = qualifier {
                if let Some(side) = scope
                    .tables
                    .clone()
                    .find(|&side| self.inputs[side].name.eq_ignore_ascii_case(qualifier))
                {
                    let column = column_index(self.inputs[side].schema, name)?;
                    return Ok(Binding {
                        side,
                        column,
                        merge: None,
                    });
                }
                continue;
            }
            let mut declared = scope
                .visible
                .iter()
                .flatten()
                .filter(|column| column.name.eq_ignore_ascii_case(name))
                .map(|column| column.binding)
                .chain(scope.tables.clone().filter_map(|side| {
                    if scope.visible.is_some() {
                        return None;
                    }
                    let input = &self.inputs[side];
                    let column = input.schema.column(name).ok()?;
                    (column < input.stored).then_some(Binding {
                        side,
                        column,
                        merge: None,
                    })
                }));
            if let Some(column) = declared.next() {
                if declared.next().is_some() {
                    return Err(Error::InvalidSchema);
                }
                return Ok(column);
            }
            // Implicit rowid aliases are accessible by name but never participate in USING.
            let mut implicit = scope.tables.clone().filter_map(|side| {
                let schema = self.inputs[side].schema;
                column_index(schema, name)
                    .ok()
                    .filter(|&column| {
                        column >= self.inputs[side].stored || schema.column(name).is_err()
                    })
                    .map(|column| Binding {
                        side,
                        column,
                        merge: None,
                    })
            });
            if let Some(column) = implicit.next() {
                if implicit.next().is_some() {
                    return Err(Error::InvalidSchema);
                }
                return Ok(column);
            }
        }
        Err(if qualifier.is_some() {
            Error::NoSuchTable
        } else {
            Error::NoSuchColumn
        })
    }

    fn slot(&mut self, binding: Binding) -> Slot {
        let mut slot = self.inputs[binding.side].slot(binding.column);
        slot.merge = binding.merge;
        slot
    }

    fn column(&mut self, column: &ColumnRef) -> Result<Slot> {
        let binding = self.resolve(column.qualifier.as_deref(), &column.name)?;
        Ok(self.slot(binding))
    }

    fn definition(&self, slot: Slot) -> &Column {
        let input = &self.inputs[slot.side];
        &input.schema.columns()[input.columns[slot.index]]
    }

    fn compare(
        &mut self,
        plan: &mut Bound<'a>,
        indexed_side: Option<usize>,
        mut left: Slot,
        op: Op,
        mut right: Slot,
    ) {
        let affinity = column_comparison(
            self.definition(left).affinity,
            self.definition(right).affinity,
        );
        plan.correlated |= left.side < plan.scope.start || right.side < plan.scope.start;
        if let Some(side) = indexed_side
            && op == Op::Eq
            && self.inputs[side].link.is_none()
        {
            if left.side == side && left.merge.is_none() {
                core::mem::swap(&mut left, &mut right);
            }
            if left.side < side && right.side == side && right.merge.is_none() {
                self.inputs[side].link = Some(Link { left, affinity });
                self.inputs[side].key = right.index;
                return;
            }
        }
        plan.tests.push(Test::Compare(left, op, right, affinity));
    }

    fn bind(
        &mut self,
        query: &'a Join,
        schemas: &mut impl Iterator<Item = (&'a Schema, Option<&'a page_write::RowLayout>)>,
        borrowed: bool,
        mode: ResultMode,
    ) -> Result<Bound<'a>> {
        let start = self.inputs.len();
        let scope = start..start + query.tables.len();
        self.scopes.push(Scope {
            tables: start..start,
            visible: (query.grouping.is_some()
                || query
                    .steps
                    .iter()
                    .any(|step| !matches!(step.condition, JoinCondition::On(_))))
            .then(Vec::new),
        });
        for (i, table) in query.tables.iter().enumerate() {
            let side = start + i;
            let name = table.alias.as_deref().unwrap_or(&table.name);
            if self.inputs[start..]
                .iter()
                .any(|t| t.name.eq_ignore_ascii_case(name))
            {
                return Err(Error::InvalidSchema);
            }
            let (schema, layout) = schemas.next().ok_or(Error::InvalidSchema)?;
            self.inputs.push(Input {
                table: &table.name,
                name,
                schema,
                side,
                stored: layout.map_or(schema.columns().len(), |l| l.stored),
                rowid: layout.is_none_or(|l| !l.without_rowid),
                columns: if borrowed {
                    (0..schema.columns().len()).collect()
                } else {
                    Vec::new()
                },
                link: None,
                kind: JoinKind::default(),
                on: Vec::new(),
                key: 0,
                filters: Vec::new(),
                range: i64::MIN..=i64::MAX,
                descending: false,
            });
        }
        let (limit, offset) = query.window.bind(self.parameters)?;
        let mut plan = Bound {
            scope,
            slots: Vec::new(),
            names: Vec::new(),
            constant: None,
            count: false,
            order: Vec::new(),
            tests: Vec::new(),
            limit,
            offset,
            correlated: false,
            keep_right: query.steps.iter().any(|step| step.kind.keep_right),
            visible: None,
        };
        // Reserve contiguous local inputs before binding nested queries. Each ON
        // clause sees only the tables through its right-hand side.
        self.expose(start, &[]);
        for (side, step) in (start + 1..).zip(&query.steps) {
            self.inputs[side].kind = step.kind;
            if let JoinCondition::On(terms) = &step.condition {
                self.expose(side, &[]);
                for term in terms {
                    self.filter(term, &mut plan, schemas, borrowed, FilterClause::On(side))?;
                }
            } else {
                self.using_columns(side, step, &mut plan)?;
            }
            self.inputs[side].on = core::mem::take(&mut plan.tests);
        }
        for term in &query.filters {
            self.filter(term, &mut plan, schemas, borrowed, FilterClause::Where)?;
        }
        self.project(query, &mut plan, mode)?;
        self.order(query, &mut plan, mode)?;
        // Validate even unreachable subqueries, but do not read their inputs.
        if limit == 0 || (plan.count && (offset != 0 || mode == ResultMode::Exists)) {
            for input in &mut self.inputs[start..] {
                input.range = RangeInclusive::new(1, 0);
            }
        }
        let scope = self.scopes.pop().unwrap();
        if query.grouping.is_some() {
            plan.visible = scope.visible;
        }
        Ok(plan)
    }

    fn expose(&mut self, side: usize, omit: &[usize]) {
        let input = &self.inputs[side];
        let scope = self.scopes.last_mut().unwrap();
        scope.tables.end = side + 1;
        let Some(columns) = &mut scope.visible else {
            return;
        };
        columns.extend(
            input.schema.columns()[..input.stored]
                .iter()
                .enumerate()
                .filter(|(column, _)| !omit.contains(column))
                .map(|(column, definition)| Visible {
                    name: &definition.name,
                    binding: Binding {
                        side,
                        column,
                        merge: None,
                    },
                }),
        );
    }

    fn using_columns(&mut self, side: usize, step: &Step, plan: &mut Bound<'a>) -> Result<()> {
        let input = &self.inputs[side];
        let right = &input.schema.columns()[..input.stored];
        let mut pairs = Vec::new();
        match &step.condition {
            JoinCondition::Using(names) => {
                for name in names {
                    let index = input.schema.column(name)?;
                    if index >= right.len() {
                        return Err(Error::NoSuchColumn);
                    }
                    pairs.push((index, name.as_str()));
                }
            }
            JoinCondition::Natural => {
                let scope = self.scopes.last().unwrap();
                for (index, column) in right.iter().enumerate() {
                    if scope
                        .visible
                        .as_ref()
                        .unwrap()
                        .iter()
                        .any(|left| left.name.eq_ignore_ascii_case(&column.name))
                    {
                        pairs.push((index, column.name.as_str()));
                    }
                }
            }
            JoinCondition::On(_) => unreachable!(),
        }
        let mut omit = Vec::new();
        for (column, name) in pairs {
            if omit.contains(&column) {
                continue;
            }
            let scope = self.scopes.last().unwrap();
            let mut left = scope
                .visible
                .as_ref()
                .unwrap()
                .iter()
                .enumerate()
                .filter(|(_, left)| left.name.eq_ignore_ascii_case(name));
            let (position, left_column) = left.next().ok_or(Error::NoSuchColumn)?;
            if step.kind.keep_right && left.next().is_some() {
                return Err(Error::InvalidSchema);
            }
            let left_binding = left_column.binding;
            let right_binding = Binding {
                side,
                column,
                merge: None,
            };
            let left_slot = self.slot(left_binding);
            let right_slot = self.slot(right_binding);
            self.compare(plan, Some(side), left_slot, Op::Eq, right_slot);
            if step.kind.keep_right {
                let binding = if step.kind.keep_left {
                    let merge = self.merges.len();
                    self.merges.push((left_slot, right_slot));
                    Binding {
                        merge: Some(merge),
                        ..left_binding
                    }
                } else {
                    right_binding
                };
                self.scopes.last_mut().unwrap().visible.as_mut().unwrap()[position].binding =
                    binding;
            }
            omit.push(column);
        }
        self.expose(side, &omit);
        Ok(())
    }

    fn filter(
        &mut self,
        term: &'a Term,
        plan: &mut Bound<'a>,
        schemas: &mut impl Iterator<Item = (&'a Schema, Option<&'a page_write::RowLayout>)>,
        borrowed: bool,
        clause: FilterClause,
    ) -> Result<()> {
        let start = plan.scope.start;
        match term {
            Term::Literal(qualifier, term) => {
                let binding = self.resolve(qualifier.as_deref(), &term.column)?;
                let Binding {
                    side,
                    column,
                    merge,
                } = binding;
                let value = term.value.value(self.parameters);
                let push = clause == FilterClause::Where
                    && side >= start
                    && !plan.keep_right
                    && merge.is_none();
                let input = &mut self.inputs[side];
                // Preserve ON matches when NULL-extension could pass the WHERE predicate.
                if push
                    && input.rowid
                    && column == input.schema.primary_key()
                    && term.op != Op::Ne
                    && (side == start || term.op != Op::IsNull)
                {
                    let (low, high) = rowid_bounds(term.op, value).unwrap_or((1, 0));
                    input.range = low.max(*input.range.start())..=high.min(*input.range.end());
                    if side == start {
                        return Ok(());
                    }
                }
                let slot = self.slot(binding);
                let affinity = self.definition(slot).affinity;
                let filter = Filter {
                    column: slot.index,
                    op: term.op,
                    right: comparison_value(affinity, value),
                };
                if push {
                    self.inputs[side].filters.push(filter);
                } else {
                    plan.correlated |= side < start;
                    plan.tests
                        .push(Test::Literal(slot, filter, merge.map(|_| affinity)));
                }
            }
            Term::Compare(left, op, right) => {
                let left = self.column(left)?;
                let right = self.column(right)?;
                let indexed_side = match clause {
                    FilterClause::On(side) => Some(side),
                    FilterClause::Where if !plan.keep_right => Some(start),
                    _ => None,
                };
                self.compare(plan, indexed_side, left, *op, right);
            }
            Term::Any(alternatives) => {
                let mut bound = Vec::new();
                let start = plan.tests.len();
                for terms in alternatives {
                    for term in terms {
                        self.filter(term, plan, schemas, borrowed, FilterClause::Alternative)?;
                    }
                    bound.push(plan.tests.split_off(start));
                }
                plan.tests.push(Test::Any(bound));
            }
            Term::InList {
                needle,
                negated,
                values,
            } => {
                let needle = self.column(needle)?;
                let affinity = self.definition(needle).affinity;
                plan.correlated |= needle.side < start;
                let mut values: Vec<_> = values
                    .iter()
                    .map(|expr| comparison_value(affinity, expr.value(self.parameters)))
                    .collect();
                values.sort_unstable_by(|a, b| compare(a, b));
                values.dedup_by(|a, b| compare(a, b).is_eq());
                plan.tests.push(Test::InList {
                    needle,
                    affinity,
                    negated: *negated,
                    values,
                });
            }
            Term::Subquery {
                needle,
                negated,
                query,
            } => {
                let needle = needle.as_ref().map(|c| self.column(c)).transpose()?;
                let mode = if needle.is_some() {
                    ResultMode::Values
                } else {
                    ResultMode::Exists
                };
                let child = self.bind(query, schemas, borrowed, mode)?;
                let affinity = if let Some(left) = needle {
                    plan.correlated |= left.side < start;
                    if child.count || child.constant.is_some() {
                        self.definition(left).affinity
                    } else if let [right] = child.slots.as_slice() {
                        column_comparison(
                            self.definition(left).affinity,
                            self.definition(*right).affinity,
                        )
                    } else {
                        return Err(Error::InvalidSchema);
                    }
                } else {
                    Affinity::Blob
                };
                plan.correlated |= child.correlated;
                plan.tests.push(Test::Subquery {
                    needle,
                    affinity,
                    negated: *negated,
                    query: Box::new(child),
                    cache: OnceCell::new(),
                });
            }
        }
        Ok(())
    }

    fn project(&mut self, query: &'a Join, plan: &mut Bound<'a>, mode: ResultMode) -> Result<()> {
        let with_names = mode == ResultMode::Named;
        for item in &query.items {
            match item {
                Item::Star(qualifier) => {
                    let scope = self.scopes.last().unwrap();
                    if qualifier.is_none()
                        && let Some(visible) = &scope.visible
                    {
                        if mode != ResultMode::Exists {
                            for column in visible {
                                if with_names {
                                    plan.names.push(column.name.to_string());
                                }
                                let Binding {
                                    side,
                                    column,
                                    merge,
                                } = column.binding;
                                let mut slot = self.inputs[side].slot(column);
                                slot.merge = merge;
                                plan.slots.push(slot);
                            }
                        }
                    } else {
                        let mut matched = false;
                        for input in &mut self.inputs[plan.scope.clone()] {
                            if qualifier
                                .as_ref()
                                .is_some_and(|q| !input.name.eq_ignore_ascii_case(q))
                            {
                                continue;
                            }
                            matched = true;
                            if mode != ResultMode::Exists {
                                for index in 0..input.stored {
                                    if with_names {
                                        plan.names.push(input.schema.columns()[index].name.clone());
                                    }
                                    plan.slots.push(input.slot(index));
                                }
                            }
                        }
                        if !matched {
                            return Err(Error::NoSuchTable);
                        }
                    }
                }
                Item::Column(column, alias) => {
                    if mode == ResultMode::Exists {
                        self.resolve(column.qualifier.as_deref(), &column.name)?;
                        continue;
                    }
                    let slot = self.column(column)?;
                    plan.correlated |= slot.side < plan.scope.start;
                    if with_names {
                        plan.names.push(
                            alias
                                .as_ref()
                                .unwrap_or(&self.definition(slot).name)
                                .clone(),
                        );
                    }
                    plan.slots.push(slot);
                }
                Item::Count(column, alias) => {
                    if query.items.len() != 1 {
                        return Err(Error::Unsupported);
                    }
                    plan.count = true;
                    if let Some(c) = column {
                        let slot = self.column(c)?;
                        if slot.side < plan.scope.start {
                            return Err(Error::Unsupported);
                        }
                        let filter = Filter {
                            column: slot.index,
                            op: Op::IsNotNull,
                            right: Cow::Borrowed(&Value::Null),
                        };
                        if plan.keep_right || slot.merge.is_some() {
                            plan.tests.push(Test::Literal(slot, filter, None));
                        } else {
                            self.inputs[slot.side].filters.push(filter);
                        }
                    }
                    if with_names {
                        plan.names
                            .push(alias.clone().unwrap_or_else(|| match column {
                                None => "COUNT(*)".to_string(),
                                Some(c) => match &c.qualifier {
                                    Some(q) => format!("COUNT({q}.{})", c.name),
                                    None => format!("COUNT({})", c.name),
                                },
                            }));
                    }
                }
                Item::Constant(expr) => {
                    if query.items.len() != 1 || plan.scope.start == 0 {
                        return Err(Error::Unsupported);
                    }
                    if mode != ResultMode::Exists {
                        plan.constant = Some(expr.value(self.parameters));
                    }
                }
            }
            if plan.slots.len() > MAX_COLUMNS * plan.scope.len() {
                return Err(Error::Limit);
            }
        }
        Ok(())
    }

    fn order(&mut self, query: &Join, plan: &mut Bound<'_>, mode: ResultMode) -> Result<()> {
        for (column, descending) in &query.order {
            if let [Item::Count(_, Some(alias))] = query.items.as_slice()
                && column.qualifier.is_none()
                && alias.eq_ignore_ascii_case(&column.name)
            {
                continue;
            }
            let alias = query.items.iter().find_map(|item| match item {
                Item::Column(c, Some(alias))
                    if column.qualifier.is_none() && alias.eq_ignore_ascii_case(&column.name) =>
                {
                    Some(c)
                }
                _ => None,
            });
            let column = alias.unwrap_or(column);
            let binding = self.resolve(column.qualifier.as_deref(), &column.name)?;
            if binding.side < plan.scope.start {
                return Err(Error::Unsupported);
            }
            if !plan.count && mode != ResultMode::Exists {
                plan.order.push((self.slot(binding), *descending));
            }
        }
        if plan.keep_right {
            return Ok(());
        }
        // A rowid fixes the entire row. Consecutive rowid keys can be supplied by scan order.
        let mut next = plan.scope.start;
        for &(slot, desc) in &plan.order {
            if slot.side < next {
                continue;
            }
            if slot.side != next || Some(slot) != self.inputs[next].primary() {
                return Ok(());
            }
            self.inputs[next].descending = desc;
            next += 1;
        }
        plan.order.clear();
        Ok(())
    }
}
