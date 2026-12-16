use super::*;

#[derive(Clone, Copy, PartialEq)]
enum Clause {
    Select,
    Group,
    Having,
    Order,
    Over,
}

struct Binder<'a, 's> {
    query: &'a Grouping,
    tables: &'s [Relation<'s>],
    joined: Option<&'s [JoinedColumn<'s>]>,
    parameters: &'a [Value],
    plan: Plan<'a>,
}

impl<'a> Binder<'a, '_> {
    fn slot(&mut self) -> usize {
        let slot = self.plan.width;
        self.plan.width += 1;
        slot
    }

    fn column(&self, reference: &Reference) -> Result<SourceColumn> {
        if let Some(joined) = self.joined.filter(|_| reference.qualifier.is_none()) {
            let mut columns = joined
                .iter()
                .filter(|c| c.name.eq_ignore_ascii_case(&reference.name));
            if let Some(column) = columns.next() {
                if columns.next().is_some() {
                    return Err(Error::InvalidSchema);
                }
                return Ok(column.source);
            }
        }
        let mut result = None;
        for (side, table) in self.tables.iter().enumerate() {
            if reference
                .qualifier
                .as_ref()
                .is_some_and(|q| !q.eq_ignore_ascii_case(table.name))
            {
                continue;
            }
            if let Ok(index) = column_index(table.schema, &reference.name)
                && result
                    .replace(SourceColumn::Physical(side, index))
                    .is_some()
            {
                return Err(Error::InvalidSchema);
            }
        }
        result.ok_or(Error::NoSuchColumn)
    }

    fn definition(&self, input: usize) -> (&str, Affinity) {
        match self.plan.columns[input] {
            SourceColumn::Physical(side, column) => {
                let column = &self.tables[side].schema.columns()[column];
                (&column.name, column.affinity)
            }
            SourceColumn::Merged(index) => {
                let column = &self.joined.unwrap()[index];
                (column.name, column.affinity)
            }
        }
    }

    fn source(&mut self, index: SourceColumn) -> Input<'a> {
        let columns = &mut self.plan.columns;
        let position = columns.iter().position(|&i| i == index).unwrap_or_else(|| {
            columns.push(index);
            columns.len() - 1
        });
        Input::Column(position)
    }

    fn argument(&mut self, arg: &'a Argument) -> Result<Input<'a>> {
        Ok(match arg {
            Argument::Column(reference) => self.source(self.column(reference)?),
            Argument::Value(expr) => Input::Constant(match expr.value(self.parameters) {
                Value::Real(n) if n.is_nan() => &Value::Null,
                value => value,
            }),
        })
    }

    fn input(&mut self, input: Input<'a>) -> usize {
        if let Some(&(slot, _)) = self.plan.inputs.iter().find(|(_, source)| *source == input) {
            return slot;
        }
        let slot = self.slot();
        self.plan.inputs.push((slot, input));
        slot
    }

    fn projected_column(&self, slot: usize) -> Option<usize> {
        self.plan.inputs.iter().find_map(|&(i, input)| match input {
            Input::Column(index) if i == slot => Some(index),
            _ => None,
        })
    }

    fn term(&mut self, term: &'a Term, clause: Clause) -> Result<usize> {
        if matches!(clause, Clause::Group | Clause::Order)
            && let Term::Scalar(Argument::Value(Expr::Literal(Value::Integer(n)))) = term
        {
            return usize::try_from(*n)
                .ok()
                .and_then(|n| n.checked_sub(1))
                .and_then(|i| self.plan.output.get(i))
                .copied()
                .ok_or(Error::NoSuchColumn);
        }
        if matches!(clause, Clause::Group | Clause::Having | Clause::Order)
            && let Term::Scalar(Argument::Column(reference)) = term
            && reference.qualifier.is_none()
            && (clause == Clause::Order || self.column(reference) == Err(Error::NoSuchColumn))
            && let Some(index) = self
                .plan
                .names
                .iter()
                .position(|n| n.eq_ignore_ascii_case(&reference.name))
        {
            return Ok(self.plan.output[index]);
        }
        match term {
            Term::Scalar(arg) => {
                let input = self.argument(arg)?;
                Ok(self.input(input))
            }
            Term::Aggregate(kind, arg, distinct) => {
                let input = self.argument(arg)?;
                if let Some(a) = self
                    .plan
                    .aggregates
                    .iter()
                    .find(|a| a.kind == *kind && a.input == input && a.distinct == *distinct)
                {
                    return Ok(a.slot);
                }
                let slot = self.slot();
                self.plan.aggregates.push(Reduction {
                    slot,
                    kind: *kind,
                    input,
                    distinct: *distinct,
                });
                Ok(slot)
            }
            Term::Window(over) => {
                let function = match &over.function {
                    Function::Rank(rank) => Analytic::Rank(*rank),
                    Function::Aggregate(kind, arg) => {
                        let input = self.argument(arg)?;
                        Analytic::Aggregate(
                            *kind,
                            self.input(input),
                            over.frame.bind(self.parameters)?,
                        )
                    }
                };
                let partition = over
                    .partition
                    .iter()
                    .map(|t| self.term(t, Clause::Over))
                    .collect::<Result<Vec<_>>>()?;
                let order = self.order(&over.order, Clause::Over)?;
                let slot = self.slot();
                if let Some(window) = self.plan.windows.last_mut()
                    && window.partition == partition
                    && window.order == order
                {
                    window.functions.push((slot, function));
                } else {
                    self.plan.windows.push(WindowPlan {
                        partition,
                        order,
                        functions: vec![(slot, function)],
                    });
                }
                Ok(slot)
            }
            Term::Star(_) => Err(Error::Unsupported),
        }
    }

    fn having_operand(&mut self, term: &'a Term) -> Result<(usize, Option<Affinity>)> {
        let slot = self.term(term, Clause::Having)?;
        if self
            .plan
            .windows
            .iter()
            .any(|w| w.functions.iter().any(|(i, _)| *i == slot))
        {
            return Err(Error::Unsupported);
        }
        let affinity = self
            .projected_column(slot)
            .map(|index| self.definition(index).1);
        Ok((slot, affinity))
    }

    fn having(&mut self, left: &'a Term, op: Op, right: &'a Term) -> Result<()> {
        let (left, a) = self.having_operand(left)?;
        let (condition, group_only) = if let Term::Scalar(Argument::Value(expr)) = right {
            let affinity = a.unwrap_or(Affinity::Blob);
            let filter = Filter {
                column: left,
                op,
                right: comparison_value(affinity, expr.value(self.parameters)),
            };
            (Having::Literal(filter, affinity), a.is_some())
        } else {
            let (right, b) = self.having_operand(right)?;
            let affinity = match (a, b) {
                (Some(a), Some(b)) => column_comparison(a, b),
                _ => a.or(b).unwrap_or(Affinity::Blob),
            };
            (
                Having::Compare(left, op, right, affinity),
                a.is_some() && b.is_some(),
            )
        };
        if group_only {
            self.plan.group_filters.push(condition);
        } else {
            self.plan.having.push(condition);
        }
        Ok(())
    }

    fn order(&mut self, order: &'a [(Term, Direction)], clause: Clause) -> Result<Order> {
        order
            .iter()
            .map(|(term, direction)| Ok((self.term(term, clause)?, *direction)))
            .collect()
    }

    fn project(&mut self) -> Result<()> {
        for item in &self.query.items {
            if let Term::Star(qualifier) = &item.term {
                if let Some(joined) = self.joined.filter(|_| qualifier.is_none()) {
                    if self.plan.output.len() + joined.len() > MAX_COLUMNS {
                        return Err(Error::Limit);
                    }
                    for column in joined {
                        let input = self.source(column.source);
                        let slot = self.input(input);
                        self.plan.output.push(slot);
                        self.plan.names.push(column.name.to_string());
                    }
                    continue;
                }
                let mut found = false;
                for (side, table) in self.tables.iter().enumerate() {
                    if qualifier
                        .as_ref()
                        .is_some_and(|q| !q.eq_ignore_ascii_case(table.name))
                    {
                        continue;
                    }
                    found = true;
                    if self.plan.output.len() + table.stored > MAX_COLUMNS {
                        return Err(Error::Limit);
                    }
                    for index in 0..table.stored {
                        let input = self.source(SourceColumn::Physical(side, index));
                        let slot = self.input(input);
                        self.plan.output.push(slot);
                        self.plan
                            .names
                            .push(table.schema.columns()[index].name.clone());
                    }
                }
                if !found {
                    return Err(Error::NoSuchTable);
                }
            } else {
                let slot = self.term(&item.term, Clause::Select)?;
                let name = item
                    .alias
                    .as_deref()
                    .or_else(|| {
                        self.projected_column(slot)
                            .map(|index| self.definition(index).0)
                    })
                    .unwrap_or(&item.label);
                self.plan.names.push(name.to_string());
                self.plan.output.push(slot);
            }
            if self.plan.output.len() > MAX_COLUMNS {
                return Err(Error::Limit);
            }
        }
        Ok(())
    }
}

impl Grouping {
    pub(in crate::sql) fn bind<'a>(
        &'a self,
        tables: &[Relation<'_>],
        joined: Option<&[JoinedColumn<'_>]>,
        parameters: &'a [Value],
    ) -> Result<Plan<'a>> {
        let mut binder = Binder {
            query: self,
            tables,
            joined,
            parameters,
            plan: Plan::default(),
        };
        binder.project()?;
        for term in &self.group {
            let slot = binder.term(term, Clause::Group)?;
            let index = binder.projected_column(slot).ok_or(Error::Unsupported)?;
            binder.plan.group.push((slot, index));
        }
        if self.group.is_empty() && binder.plan.aggregates.is_empty() && !self.having.is_empty() {
            return Err(Error::Unsupported);
        }
        for (left, op, right) in &self.having {
            binder.having(left, *op, right)?;
        }
        binder.plan.order = binder.order(&self.order, Clause::Order)?;
        let mut plan = binder.plan;
        // The group tree can deliver its full key in either direction.
        if plan.windows.is_empty()
            && let Some(&(_, first)) = plan.order.first()
            && first.descending == first.nulls_last
            && plan.group.len() == plan.order.len()
            && plan
                .group
                .iter()
                .zip(&plan.order)
                .all(|((key, _), (slot, dir))| key == slot && *dir == first)
        {
            plan.reverse_groups = first.descending;
            plan.order.clear();
        }
        if !plan.aggregates.is_empty() || !plan.group.is_empty() {
            for &(slot, input) in &plan.inputs {
                if matches!(input, Input::Column(_)) && !plan.group.iter().any(|&(i, _)| i == slot)
                {
                    return Err(Error::Unsupported);
                }
            }
        }
        (plan.limit, plan.offset) = self.window.bind(parameters)?;
        Ok(plan)
    }
}

impl Query {
    pub(super) fn bind<'a>(
        &'a self,
        schema: &Schema,
        stored: usize,
        parameters: &'a [Value],
    ) -> Result<(Plan<'a>, Vec<usize>, Selection<'a>)> {
        let table = Relation {
            name: self.alias.as_ref().unwrap_or(&self.table),
            schema,
            stored,
        };
        let mut plan = self.grouping.bind(&[table], None, parameters)?;
        let columns = core::mem::take(&mut plan.columns)
            .into_iter()
            .map(|column| match column {
                SourceColumn::Physical(_, index) => index,
                SourceColumn::Merged(_) => unreachable!(),
            })
            .collect();
        let (keys, filters) = predicates(schema, &self.filters, parameters)?;
        let selection = Selection {
            keys,
            filters,
            descending: false,
            count: false,
            offset: 0,
            limit: if plan.limit == 0 { 0 } else { u64::MAX },
        };
        Ok((plan, columns, selection))
    }
}
