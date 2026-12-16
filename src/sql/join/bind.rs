use super::*;

#[derive(Clone, Copy, PartialEq)]
enum ResultMode {
    Named,
    Values,
    Exists,
}

struct Binder<'a> {
    inputs: Vec<Input<'a>>,
    scopes: Vec<Range<usize>>,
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
    names: Vec<String>,
}

pub(super) enum Test<'a> {
    Compare(Slot, Op, Slot, Affinity),
    Literal(Slot, Filter<'a>),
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
        fn append<'a>(query: &'a Join, names: &mut Vec<&'a str>) {
            names.extend(query.tables.iter().map(|table| table.name.as_str()));
            for term in query
                .steps
                .iter()
                .flat_map(|step| &step.on)
                .chain(&query.filters)
            {
                if let Term::Subquery { query, .. } = term {
                    append(query, names);
                }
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
            parameters,
        };
        let mode = if with_names {
            ResultMode::Named
        } else {
            ResultMode::Values
        };
        let mut plan = binder.bind(self, &mut schemas, S::BORROWED, mode)?;
        let mut inputs = binder.inputs;
        if let Some(grouping) = &self.grouping {
            let tables: Vec<_> = inputs[plan.scope.clone()]
                .iter()
                .map(|input| aggregate::Relation {
                    name: input.name,
                    schema: input.schema,
                    stored: input.stored,
                })
                .collect();
            let reduction = grouping.bind(&tables, parameters)?;
            for &(side, column) in &reduction.columns {
                plan.slots.push(inputs[side].slot(column));
            }
            return reduction.joined(
                |collect| Self::execute(source, plan, inputs, collect).map(|_| ()),
                visit,
            );
        }
        Self::execute(source, plan, inputs, visit)
    }

    fn execute<'a, S: Source>(
        source: &mut S,
        plan: Bound<'a>,
        inputs: Vec<Input<'a>>,
        visit: impl FnMut(QueryRow<'_>) -> Flow,
    ) -> Result<Vec<String>> {
        if inputs.len() == 2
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
                outer: inputs[1].outer,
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
        multi::run(&plan, &inputs, source, visit)?;
        Ok(plan.names)
    }
}

impl<'a> Binder<'a> {
    fn resolve(&self, qualifier: Option<&str>, name: &str) -> Result<(usize, usize)> {
        for scope in self.scopes.iter().rev() {
            let mut found = None;
            for side in scope.clone() {
                let input = &self.inputs[side];
                if let Some(q) = qualifier {
                    if input.name.eq_ignore_ascii_case(q) {
                        return Ok((side, column_index(input.schema, name)?));
                    }
                } else if let Ok(index) = column_index(input.schema, name) {
                    if found.is_some() {
                        return Err(Error::InvalidSchema);
                    }
                    found = Some((side, index));
                }
            }
            if let Some(column) = found {
                return Ok(column);
            }
        }
        Err(if qualifier.is_some() {
            Error::NoSuchTable
        } else {
            Error::NoSuchColumn
        })
    }

    fn column(&mut self, column: &ColumnRef) -> Result<Slot> {
        let (side, index) = self.resolve(column.qualifier.as_deref(), &column.name)?;
        Ok(self.inputs[side].slot(index))
    }

    fn definition(&self, slot: Slot) -> &Column {
        let input = &self.inputs[slot.side];
        &input.schema.columns()[input.columns[slot.index]]
    }

    fn affinity(&self, left: Slot, right: Slot) -> Affinity {
        column_comparison(
            self.definition(left).affinity,
            self.definition(right).affinity,
        )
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
        self.scopes.push(start..start);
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
                outer: false,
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
        };
        // Bind subqueries after reserving the contiguous range of local inputs.
        // An ON clause may only see tables through its own right-hand side.
        for (side, step) in (start + 1..).zip(&query.steps) {
            self.scopes.last_mut().unwrap().end = side + 1;
            self.inputs[side].outer = step.outer;
            for term in &step.on {
                self.filter(term, &mut plan, schemas, borrowed, Some(side))?;
            }
            self.inputs[side].on = core::mem::take(&mut plan.tests);
        }
        self.scopes.last_mut().unwrap().end = plan.scope.end;
        for term in &query.filters {
            self.filter(term, &mut plan, schemas, borrowed, None)?;
        }
        self.project(query, &mut plan, mode)?;
        self.order(query, &mut plan, mode)?;
        // Validate even unreachable subqueries, but do not read their inputs.
        if limit == 0 || (plan.count && (offset != 0 || mode == ResultMode::Exists)) {
            for input in &mut self.inputs[start..] {
                input.range = RangeInclusive::new(1, 0);
            }
        }
        self.scopes.pop();
        Ok(plan)
    }

    fn filter(
        &mut self,
        term: &'a Term,
        plan: &mut Bound<'a>,
        schemas: &mut impl Iterator<Item = (&'a Schema, Option<&'a page_write::RowLayout>)>,
        borrowed: bool,
        joining: Option<usize>,
    ) -> Result<()> {
        let start = plan.scope.start;
        match term {
            Term::Literal(qualifier, term) => {
                let (side, index) = self.resolve(qualifier.as_deref(), &term.column)?;
                let input = &mut self.inputs[side];
                let value = term.value.value(self.parameters);
                // Never eliminate a matched row before a right-side IS NULL test.
                if joining.is_none()
                    && side >= start
                    && input.rowid
                    && index == input.schema.primary_key()
                    && term.op != Op::Ne
                    && (side == start || term.op != Op::IsNull)
                {
                    let (low, high) = rowid_bounds(term.op, value).unwrap_or((1, 0));
                    input.range = low.max(*input.range.start())..=high.min(*input.range.end());
                    if side == start {
                        return Ok(());
                    }
                }
                let slot = input.slot(index);
                let filter = Filter {
                    column: slot.index,
                    op: term.op,
                    right: comparison_value(input.schema.columns()[index].affinity, value),
                };
                if joining.is_some() || side < start {
                    plan.correlated |= side < start;
                    plan.tests.push(Test::Literal(slot, filter));
                } else {
                    input.filters.push(filter);
                }
            }
            Term::Compare(left, op, right) => {
                let mut left = self.column(left)?;
                let mut right = self.column(right)?;
                let affinity = self.affinity(left, right);
                plan.correlated |= left.side < start || right.side < start;
                let side = joining.unwrap_or(start);
                if *op == Op::Eq && self.inputs[side].link.is_none() {
                    if left.side == side {
                        core::mem::swap(&mut left, &mut right);
                    }
                    if left.side < side && right.side == side {
                        self.inputs[side].link = Some(Link { left, affinity });
                        self.inputs[side].key = right.index;
                        return Ok(());
                    }
                }
                plan.tests.push(Test::Compare(left, *op, right, affinity));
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
                        self.affinity(left, *right)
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
                    let mut found = false;
                    for side in plan.scope.clone() {
                        let input = &mut self.inputs[side];
                        if qualifier
                            .as_ref()
                            .is_some_and(|q| !input.name.eq_ignore_ascii_case(q))
                        {
                            continue;
                        }
                        found = true;
                        if mode == ResultMode::Exists {
                            continue;
                        }
                        for index in 0..input.stored {
                            if with_names {
                                plan.names.push(input.schema.columns()[index].name.clone());
                            }
                            plan.slots.push(input.slot(index));
                        }
                    }
                    if !found {
                        return Err(Error::NoSuchTable);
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
                        self.inputs[slot.side].filters.push(Filter {
                            column: slot.index,
                            op: Op::IsNotNull,
                            right: Cow::Borrowed(&Value::Null),
                        });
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
            let (side, index) = self.resolve(column.qualifier.as_deref(), &column.name)?;
            if side < plan.scope.start {
                return Err(Error::Unsupported);
            }
            if !plan.count && mode != ResultMode::Exists {
                plan.order
                    .push((self.inputs[side].slot(index), *descending));
            }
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
