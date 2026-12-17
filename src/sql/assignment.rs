use super::{arithmetic::Operator, *};
use crate::sqlite::TextEncoding;
use alloc::boxed::Box;

const MAX_EXPRESSION_NODES: usize = 64;
const MIN_MAGNITUDE: Value = Value::Real(9_223_372_036_854_775_808.0);

enum Expression<T> {
    Atom(T),
    Negate(Box<Self>),
    Binary(Operator, Box<[Self; 2]>),
}

enum Atom {
    Fixed(Expr),
    Column(String),
    MinMagnitude,
}

pub(super) struct Assignment {
    column: String,
    value: Expression<Atom>,
}

impl Assignment {
    pub(super) fn parse(parser: &mut Parser<'_>, table: &str) -> Result<Self> {
        let column = parser.ident()?;
        if parser.next != Token::Compare(Op::Eq) {
            return Err(parser.syntax());
        }
        parser.arithmetic_expression = true;
        let mut remaining = MAX_EXPRESSION_NODES;
        let value = parser
            .bump()
            .and_then(|_| Expression::parse(parser, table, 1, 0, &mut remaining));
        parser.arithmetic_expression = false;
        Ok(Self {
            column,
            value: value?,
        })
    }
}

impl Expression<Atom> {
    fn parse(
        p: &mut Parser<'_>,
        table: &str,
        precedence: u8,
        depth: usize,
        remaining: &mut usize,
    ) -> Result<Self> {
        if depth == MAX_EXPRESSION_NODES {
            return Err(Error::Limit);
        }
        let mut term = if p.mark(b'(')? {
            let group = Self::parse(p, table, 1, depth + 1, remaining)?;
            p.expect_mark(b')')?;
            group
        } else {
            *remaining = remaining.checked_sub(1).ok_or(Error::Limit)?;
            if let Token::Mark(sign @ (b'+' | b'-')) = p.next {
                p.bump()?;
                let operand = Self::parse(p, table, 3, depth + 1, remaining)?;
                if sign == b'-' {
                    operand.negate()
                } else {
                    operand
                }
            } else {
                Self::Atom(Self::atom(p, table)?)
            }
        };
        while let Some((op, binding)) = Operator::parse(&p.next) {
            if binding < precedence {
                break;
            }
            *remaining = remaining.checked_sub(1).ok_or(Error::Limit)?;
            p.bump()?;
            let right = Self::parse(p, table, binding + 1, depth + 1, remaining)?;
            term = Self::Binary(op, Box::new([term, right]));
        }
        Ok(term)
    }

    fn atom(p: &mut Parser<'_>, table: &str) -> Result<Atom> {
        if matches!(p.next, Token::Word(_) | Token::Ident(_)) && !p.is_word("NULL") {
            let name = p.ident()?;
            let column = if p.mark(b'.')? {
                if !name.eq_ignore_ascii_case(table) {
                    return Err(Error::NoSuchColumn);
                }
                p.ident()?
            } else {
                name
            };
            return Ok(Atom::Column(column));
        }
        let token = &p.source[p.offset..p.cursor];
        if matches!(p.next, Token::Literal(Value::Real(_)))
            && token.trim_start_matches('0') == "9223372036854775808"
        {
            p.bump()?;
            return Ok(Atom::MinMagnitude);
        }
        Ok(Atom::Fixed(p.expr()?))
    }

    fn negate(self) -> Self {
        let value = match self {
            // The positive spelling overflows i64, but its exact negative fits.
            Self::Atom(Atom::MinMagnitude) => Value::Integer(i64::MIN),
            Self::Atom(Atom::Fixed(Expr::Literal(Value::Integer(n)))) => n
                .checked_neg()
                .map_or_else(|| Value::Real(-(n as f64)), Value::Integer),
            Self::Atom(Atom::Fixed(Expr::Literal(Value::Real(n)))) => Value::Real(-n),
            _ => return Self::Negate(Box::new(self)),
        };
        Self::Atom(Atom::Fixed(Expr::Literal(value)))
    }

    fn bind<'a>(
        &'a self,
        schema: &Schema,
        parameters: &'a [Value],
    ) -> Result<Expression<Input<'a>>> {
        Ok(match self {
            Self::Atom(atom) => Expression::Atom(match atom {
                Atom::Fixed(value) => Input::Fixed(value.value(parameters)),
                Atom::Column(name) => Input::Column(column_index(schema, name)?),
                Atom::MinMagnitude => Input::Fixed(&MIN_MAGNITUDE),
            }),
            Self::Negate(operand) => {
                Expression::Negate(Box::new(operand.bind(schema, parameters)?))
            }
            Self::Binary(op, terms) => Expression::Binary(
                *op,
                Box::new([
                    terms[0].bind(schema, parameters)?,
                    terms[1].bind(schema, parameters)?,
                ]),
            ),
        })
    }
}

enum Input<'a> {
    Fixed(&'a Value),
    Column(usize),
}

impl Expression<Input<'_>> {
    fn evaluate<'a>(&'a self, row: &'a [Value], encoding: TextEncoding) -> Result<Cow<'a, Value>> {
        match self {
            Self::Atom(Input::Fixed(value)) => Ok(Cow::Borrowed(value)),
            Self::Atom(Input::Column(index)) => Ok(Cow::Borrowed(&row[*index])),
            Self::Negate(operand) => {
                let value = operand.evaluate(row, encoding)?;
                Ok(Cow::Owned(Operator::Subtract.evaluate(
                    &Value::Integer(0),
                    &value,
                    encoding,
                )?))
            }
            Self::Binary(op, terms) => {
                let left = terms[0].evaluate(row, encoding)?;
                let right = terms[1].evaluate(row, encoding)?;
                Ok(Cow::Owned(op.evaluate(&left, &right, encoding)?))
            }
        }
    }
}

pub(super) struct Assignments<'a>(Vec<(usize, Expression<Input<'a>>)>);

impl<'a> Assignments<'a> {
    pub(super) fn bind(
        items: &'a [Assignment],
        schema: &Schema,
        parameters: &'a [Value],
        mut writable: impl FnMut(usize, &str) -> Result<()>,
    ) -> Result<Self> {
        let expressions = items
            .iter()
            .map(|item| {
                let index = column_index(schema, &item.column)?;
                writable(index, &item.column)?;
                Ok((index, item.value.bind(schema, parameters)?))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self(expressions))
    }

    pub(super) fn columns(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().map(|&(index, _)| index)
    }

    pub(super) fn fixed(&self) -> Option<(usize, &Value)> {
        match self.0.as_slice() {
            [(index, Expression::Atom(Input::Fixed(value)))] => Some((*index, *value)),
            _ => None,
        }
    }

    pub(super) fn apply(&self, old: &[Value], encoding: TextEncoding) -> Result<Vec<Value>> {
        let mut next = old.to_vec();
        for (index, expression) in &self.0 {
            next[*index] = expression.evaluate(old, encoding)?.into_owned();
        }
        Ok(next)
    }
}
