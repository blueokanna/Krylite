use super::*;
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

#[derive(Clone, Copy)]
#[repr(u8)]
enum Operator {
    Add = b'+',
    Subtract = b'-',
    Multiply = b'*',
    Divide = b'/',
}

impl Operator {
    fn parse(token: &Token<'_>) -> Option<(Self, u8)> {
        Some(match token {
            Token::Mark(b'+') => (Self::Add, 1),
            Token::Mark(b'-') => (Self::Subtract, 1),
            Token::Mark(b'*') => (Self::Multiply, 2),
            Token::Mark(b'/') => (Self::Divide, 2),
            _ => return None,
        })
    }

    fn evaluate(self, left: &Value, right: &Value, encoding: TextEncoding) -> Result<Value> {
        use Number::{Integer, Real};
        if matches!(left, Value::Null) || matches!(right, Value::Null) {
            return Ok(Value::Null);
        }
        let (left, right) = (
            Number::read(left, encoding)?,
            Number::read(right, encoding)?,
        );
        if matches!(self, Self::Divide) && matches!(right, Integer(0) | Real(0.0)) {
            return Ok(Value::Null);
        }
        if let (Integer(a), Integer(b)) = (left, right) {
            let integer = match self {
                Self::Add => a.checked_add(b),
                Self::Subtract => a.checked_sub(b),
                Self::Multiply => a.checked_mul(b),
                Self::Divide => a.checked_div(b),
            };
            if let Some(integer) = integer {
                return Ok(Value::Integer(integer));
            }
        }
        let (a, b) = (left.real(), right.real());
        let real = match self {
            Self::Add => a + b,
            Self::Subtract => a - b,
            Self::Multiply => a * b,
            Self::Divide => a / b,
        };
        Ok(if real.is_nan() {
            Value::Null
        } else {
            Value::Real(real)
        })
    }
}

#[derive(Clone, Copy)]
enum Number {
    Integer(i64),
    Real(f64),
}

impl Number {
    fn read(value: &Value, encoding: TextEncoding) -> Result<Self> {
        Ok(match value {
            Value::Null => unreachable!(),
            Value::Integer(n) => Self::Integer(*n),
            Value::Real(n) => Self::Real(*n),
            Value::Text(text) => Self::prefix(text.as_bytes()),
            Value::Blob(bytes) if encoding == TextEncoding::Utf8 => Self::prefix(bytes),
            Value::Blob(bytes) => {
                let low = usize::from(encoding == TextEncoding::Utf16Be);
                let mut ascii = Vec::new();
                for pair in bytes.as_chunks::<2>().0 {
                    if pair[1 - low] != 0 || !pair[low].is_ascii() {
                        break;
                    }
                    ascii.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
                    ascii.push(pair[low]);
                }
                Self::prefix(&ascii)
            }
        })
    }

    fn real(self) -> f64 {
        match self {
            Self::Integer(n) => n as f64,
            Self::Real(n) => n,
        }
    }

    fn prefix(bytes: &[u8]) -> Self {
        fn space(byte: u8) -> bool {
            matches!(byte, b' ' | b'\t'..=b'\r')
        }

        fn digits(bytes: &[u8]) -> usize {
            bytes.iter().take_while(|b| b.is_ascii_digit()).count()
        }

        // Arithmetic accepts a numeric prefix of text or a blob, including
        // real syntax for whole numbers. Affinity conversion needs the whole string.
        let bytes = &bytes[bytes.iter().take_while(|&&b| space(b)).count()..];
        let sign = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
        let whole = digits(&bytes[sign..]);
        let mut end = sign + whole;
        let mut fraction = 0;
        if bytes.get(end) == Some(&b'.') {
            fraction = digits(&bytes[end + 1..]);
            end += 1 + fraction;
        }
        if whole == 0 && fraction == 0 {
            return Self::Integer(0);
        }
        if matches!(bytes.get(end), Some(b'e' | b'E')) {
            let start = end + 1 + usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
            let count = digits(&bytes[start..]);
            if count != 0 {
                end = start + count;
            }
        }
        let text = core::str::from_utf8(&bytes[..end]).expect("ASCII numeric prefix");
        // A NUL terminates SQLite's real conversion but prevents an integer parse.
        let nul = bytes[end..].iter().copied().find(|&b| !space(b)) == Some(0);
        if !nul && let Ok(n) = text.parse() {
            return Self::Integer(n);
        }
        Self::Real(text.parse().expect("valid numeric prefix"))
    }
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
        p.generated_expression = true;
        let term = p.expect_mark(b'(').and_then(|()| parser.term(p, 1, 0));
        p.generated_expression = false;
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
