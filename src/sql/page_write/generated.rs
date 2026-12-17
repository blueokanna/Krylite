use super::*;
use crate::sql::arithmetic::Operator;
use alloc::boxed::Box;
use core::ops::Range;

const MAX_EXPRESSION_NODES: usize = 64;

pub(super) struct Reference {
    pub(super) name: String,
    pub(super) span: Range<usize>,
}

pub(super) struct Expression<C> {
    term: Term,
    pub(super) inputs: Vec<C>,
}

pub(super) struct Definition {
    column: usize,
    expr: Expression<Reference>,
    pub(super) stored: bool,
}

pub(super) struct Generated {
    pub(super) column: usize,
    expr: Expression<usize>,
    stored: bool,
}

impl Transform {
    pub(in crate::sql) fn parse(p: &mut Parser<'_>) -> Result<(Self, String)> {
        let (transform, input) = Self::parse_reference(p)?;
        Ok((transform, input.name))
    }

    fn parse_reference(p: &mut Parser<'_>) -> Result<(Self, Reference)> {
        let span = p.offset..p.cursor;
        let name = p.ident()?;
        if !p.mark(b'(')? {
            return Ok((Self::Column, Reference { name, span }));
        }
        let transform = match name.to_ascii_lowercase().as_str() {
            "lower" => Self::Lower,
            "upper" => Self::Upper,
            "length" => Self::Length,
            "abs" => Self::Abs,
            _ => return Err(Error::Unsupported),
        };
        let span = p.offset..p.cursor;
        let name = p.ident()?;
        p.expect_mark(b')')?;
        Ok((transform, Reference { name, span }))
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

enum Term {
    Reference(Transform, usize),
    Literal(Value, String),
    Binary(Operator, Box<[Term; 2]>),
}

struct ExpressionParser {
    inputs: Vec<Reference>,
    remaining: usize,
}

impl ExpressionParser {
    fn node(&mut self) -> Result<()> {
        self.remaining = self.remaining.checked_sub(1).ok_or(Error::Limit)?;
        Ok(())
    }

    fn term(&mut self, p: &mut Parser<'_>, precedence: u8, depth: usize) -> Result<Term> {
        if depth == MAX_EXPRESSION_NODES {
            return Err(Error::Limit);
        }
        let mut term = if p.mark(b'(')? {
            let group = self.term(p, 1, depth + 1)?;
            p.expect_mark(b')')?;
            group
        } else {
            self.node()?;
            self.atom(p)?
        };
        while let Some((op, binding)) = Operator::parse(&p.next) {
            if binding < precedence {
                break;
            }
            self.node()?;
            p.bump()?;
            let right = self.term(p, binding + 1, depth + 1)?;
            term = Term::Binary(op, Box::new([term, right]));
        }
        Ok(term)
    }

    fn atom(&mut self, p: &mut Parser<'_>) -> Result<Term> {
        if let Token::Mark(sign @ (b'+' | b'-')) = p.next {
            p.bump()?;
            let number = &p.source[p.offset..p.cursor];
            if !matches!(
                p.bump()?,
                Token::Literal(Value::Integer(_) | Value::Real(_))
            ) {
                return Err(Error::Unsupported);
            }
            let sql = format!("{}{number}", char::from(sign));
            let value = numeric(&sql).ok_or(Error::InvalidValue)?;
            return Ok(Term::Literal(value, sql));
        }
        if matches!(p.next, Token::Literal(Value::Integer(_) | Value::Real(_))) {
            let sql = p.source[p.offset..p.cursor].to_string();
            let Token::Literal(value) = p.bump()? else {
                unreachable!();
            };
            return Ok(Term::Literal(value, sql));
        }
        if p.word("NULL")? {
            return Ok(Term::Literal(Value::Null, String::from("NULL")));
        }
        let (transform, input) = Transform::parse_reference(p)?;
        let index = self.inputs.len();
        self.inputs.push(input);
        Ok(Term::Reference(transform, index))
    }
}

impl Term {
    fn evaluate<'a>(
        &'a self,
        row: &'a [Value],
        inputs: &[usize],
        encoding: TextEncoding,
    ) -> Result<Cow<'a, Value>> {
        match self {
            Self::Reference(f, i) => f.evaluate(&row[inputs[*i]]),
            Self::Literal(value, _) => Ok(Cow::Borrowed(value)),
            Self::Binary(op, terms) => {
                let left = terms[0].evaluate(row, inputs, encoding)?;
                let right = terms[1].evaluate(row, inputs, encoding)?;
                Ok(Cow::Owned(op.evaluate(&left, &right, encoding)?))
            }
        }
    }

    fn write_sql<'a>(&self, output: &mut String, name: &impl Fn(usize) -> &'a str) {
        match self {
            Self::Reference(f, i) => output.push_str(&f.sql(name(*i))),
            Self::Literal(_, sql) => output.push_str(sql),
            Self::Binary(op, terms) => {
                output.push('(');
                terms[0].write_sql(output, name);
                output.push(' ');
                output.push(char::from(*op as u8));
                output.push(' ');
                terms[1].write_sql(output, name);
                output.push(')');
            }
        }
    }
}

impl<C> Expression<C> {
    fn sql<'a>(&self, name: impl Fn(usize) -> &'a str, stored: bool) -> String {
        let mut sql = String::from(" GENERATED ALWAYS AS (");
        self.term.write_sql(&mut sql, &name);
        sql.push_str(if stored { ") STORED" } else { ") VIRTUAL" });
        sql
    }
}

impl Expression<Reference> {
    pub(super) fn parse(p: &mut Parser<'_>) -> Result<Self> {
        let mut parser = ExpressionParser {
            inputs: Vec::new(),
            remaining: MAX_EXPRESSION_NODES,
        };
        p.arithmetic_expression = true;
        let term = p.expect_mark(b'(').and_then(|()| parser.term(p, 1, 0));
        p.arithmetic_expression = false;
        let term = term?;
        p.expect_mark(b')')?;
        Ok(Self {
            term,
            inputs: parser.inputs,
        })
    }

    fn bind(self, schema: &Schema, stored: usize) -> Result<Expression<usize>> {
        let inputs = self
            .inputs
            .iter()
            .map(|input| {
                let i = schema.column(&input.name)?;
                if i >= stored {
                    return Err(Error::InvalidSchema);
                }
                Ok(i)
            })
            .collect::<Result<_>>()?;
        Ok(Expression {
            term: self.term,
            inputs,
        })
    }
}

impl Definition {
    pub(super) fn parse(p: &mut Parser<'_>, column: usize) -> Result<Self> {
        if p.word("GENERATED")? {
            p.expect_word("ALWAYS")?;
        }
        p.expect_word("AS")?;
        let expr = Expression::parse(p)?;
        let stored = p.word("STORED")?;
        if !stored {
            p.word("VIRTUAL")?;
        }
        Ok(Self {
            column,
            expr,
            stored,
        })
    }

    pub(super) fn sql(&self) -> String {
        self.expr.sql(|i| &self.expr.inputs[i].name, self.stored)
    }
}

impl Generated {
    pub(super) fn sql(&self, schema: &Schema) -> String {
        self.expr
            .sql(|i| &schema.columns()[self.expr.inputs[i]].name, self.stored)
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
            let column = spec.column;
            if layout.primary.iter().any(|&(i, _)| i == column)
                || layout.defaults.iter().any(|&(i, _)| i == column)
                || pending.contains_key(&column)
            {
                return Err(Error::InvalidSchema);
            }
            pending.insert(
                column,
                Generated {
                    column,
                    expr: spec.expr.bind(schema, layout.stored)?,
                    stored: spec.stored,
                },
            );
        }
        if pending.len() == layout.stored {
            return Err(Error::InvalidSchema);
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
                .find(|g| g.expr.inputs.iter().all(|i| !pending.contains_key(i)))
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
        let encoding = self.read_encoding.unwrap_or(TextEncoding::Utf8);
        for g in &self.generated {
            if reading && g.stored {
                continue;
            }
            let value = g
                .expr
                .term
                .evaluate(row, &g.expr.inputs, encoding)?
                .into_owned();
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
