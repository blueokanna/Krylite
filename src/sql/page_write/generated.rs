use super::*;

pub(super) struct Definition {
    column: usize,
    input: String,
    transform: Transform,
    pub(super) stored: bool,
}

pub(super) struct Generated {
    pub(super) column: usize,
    input: usize,
    transform: Transform,
    stored: bool,
}

impl Transform {
    pub(in crate::sql) fn parse(p: &mut Parser<'_>) -> Result<(Self, String)> {
        let name = p.ident()?;
        if !p.mark(b'(')? {
            return Ok((Self::Column, name));
        }
        let transform = match name.to_ascii_lowercase().as_str() {
            "lower" => Self::Lower,
            "upper" => Self::Upper,
            "length" => Self::Length,
            "abs" => Self::Abs,
            _ => return Err(Error::Unsupported),
        };
        let input = p.ident()?;
        p.expect_mark(b')')?;
        Ok((transform, input))
    }

    pub(super) fn sql(self, name: &str) -> String {
        let column = ddl::ident(name);
        match self {
            Self::Column => column,
            Self::Lower => format!("lower({column})"),
            Self::Upper => format!("upper({column})"),
            Self::Abs => format!("abs({column})"),
            Self::Length => format!("length({column})"),
        }
    }
}

fn expression(transform: Transform, name: &str, stored: bool) -> String {
    let term = transform.sql(name);
    let mode = if stored { "STORED" } else { "VIRTUAL" };
    format!(" GENERATED ALWAYS AS ({term}) {mode}")
}

impl Definition {
    pub(super) fn parse(p: &mut Parser<'_>, column: usize) -> Result<Self> {
        if p.word("GENERATED")? {
            p.expect_word("ALWAYS")?;
        }
        p.expect_word("AS")?;
        p.expect_mark(b'(')?;
        let (transform, input) = Transform::parse(p)?;
        p.expect_mark(b')')?;
        let stored = p.word("STORED")?;
        if !stored {
            p.word("VIRTUAL")?;
        }
        Ok(Self {
            column,
            input,
            transform,
            stored,
        })
    }

    pub(super) fn sql(&self) -> String {
        expression(self.transform, &self.input, self.stored)
    }
}

impl Generated {
    pub(super) fn sql(&self, schema: &Schema) -> String {
        expression(
            self.transform,
            &schema.columns()[self.input].name,
            self.stored,
        )
    }
}

impl Rules {
    pub(super) fn bind_generated(&mut self, schema: &Schema) -> Result<()> {
        if self.computed.is_empty() {
            return Ok(());
        }
        let layout = &mut self.layout;
        let mut pending = BTreeMap::new();
        for spec in self.computed.drain(..) {
            let input = schema.column(&spec.input)?;
            let column = spec.column;
            if input >= layout.stored
                || layout.primary.iter().any(|&(i, _)| i == column)
                || layout.defaults.iter().any(|&(i, _)| i == column)
                || pending.contains_key(&column)
            {
                return Err(Error::InvalidSchema);
            }
            pending.insert(
                column,
                Generated {
                    column,
                    input,
                    transform: spec.transform,
                    stored: spec.stored,
                },
            );
        }
        if !layout.without_rowid {
            layout.order.extend(0..layout.stored);
        }
        layout
            .order
            .retain(|i| pending.get(i).is_none_or(|g| g.stored));
        // Bind forward references without recursion. No ready column means a cycle.
        while !pending.is_empty() {
            let ready = pending
                .values()
                .find(|g| !pending.contains_key(&g.input))
                .ok_or(Error::InvalidSchema)?
                .column;
            layout
                .generated
                .push(pending.remove(&ready).ok_or(Error::InvalidSchema)?);
        }
        Ok(())
    }
}

impl RowLayout {
    pub(super) fn compute(&self, schema: &Schema, row: &mut [Value], reading: bool) -> Result<()> {
        for g in &self.generated {
            if reading && g.stored {
                continue;
            }
            let value = g.transform.evaluate(&row[g.input])?.into_owned();
            let value = schema.columns()[g.column].affinity.apply(value);
            crate::model::check_value(&value)?;
            row[g.column] = value;
        }
        Ok(())
    }

    pub(super) fn physical_len(&self) -> usize {
        if self.order.is_empty() {
            self.stored
        } else {
            self.order.len()
        }
    }

    pub(super) fn slot(&self, column: usize) -> Option<usize> {
        if self.order.is_empty() {
            (column < self.stored).then_some(column)
        } else {
            self.order.iter().position(|&i| i == column)
        }
    }
}

impl Table {
    pub(super) fn writable(&self, i: usize) -> Result<usize> {
        if self.rules.layout.generated.iter().any(|g| g.column == i) {
            return Err(Error::InvalidSchema);
        }
        Ok(i)
    }

    pub(super) fn input_columns(&self) -> Vec<usize> {
        (0..self.stored)
            .filter(|&i| self.writable(i).is_ok())
            .collect()
    }

    pub(super) fn updated_row(&self, mut values: Vec<Value>, key: i64) -> Result<Vec<Value>> {
        self.schema.coerce_row(&mut values, key)?;
        self.rules
            .layout
            .compute(&self.schema, &mut values, false)?;
        Ok(values)
    }
}
