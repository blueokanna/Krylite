use super::*;
use page_write::Transform;

pub(super) struct Clause {
    pub(super) target: Vec<(Transform, String)>,
    pub(super) filters: Vec<Predicate>,
    changes: Vec<(String, Operand)>,
    conditions: Vec<Condition<Operand>>,
}

enum Operand {
    Excluded(String),
    Current(String),
    Value(Expr),
}

struct Condition<T> {
    left: T,
    op: Op,
    right: T,
    null_safe: bool,
}

impl Operand {
    fn parse(p: &mut Parser<'_>, table: &str) -> Result<Self> {
        if !matches!(p.next, Token::Word(_) | Token::Ident(_)) || p.is_word("NULL") {
            return Ok(Self::Value(p.expr()?));
        }
        let name = p.ident()?;
        if !p.mark(b'.')? {
            Ok(Self::Current(name))
        } else if name.eq_ignore_ascii_case("excluded") {
            Ok(Self::Excluded(p.ident()?))
        } else if name.eq_ignore_ascii_case(table) {
            Ok(Self::Current(p.ident()?))
        } else {
            Err(Error::NoSuchColumn)
        }
    }

    fn bind<'a>(&'a self, schema: &Schema, parameters: &'a [Value]) -> Result<Source<'a>> {
        Ok(match self {
            Self::Excluded(name) => Source::Excluded(column_index(schema, name)?),
            Self::Current(name) => Source::Current(column_index(schema, name)?),
            Self::Value(expr) => Source::Fixed(expr.value(parameters)),
        })
    }
}

impl Clause {
    pub(super) fn parse(p: &mut Parser<'_>, table: &str) -> Result<Vec<Self>> {
        let mut clauses = Vec::new();
        while p.word("ON")? {
            if clauses.len() == MAX_COLUMNS {
                return Err(Error::Limit);
            }
            p.expect_word("CONFLICT")?;
            let (target, filters) = if p.mark(b'(')? {
                let terms = p.list(|p| {
                    let term = Transform::parse(p)?;
                    if p.word("COLLATE")? {
                        p.expect_word("BINARY")?;
                    }
                    p.descending()?;
                    Ok(term)
                })?;
                p.expect_mark(b')')?;
                (terms, p.filters()?)
            } else {
                (Vec::new(), Vec::new())
            };
            p.expect_word("DO")?;
            let (changes, conditions) = if p.word("NOTHING")? {
                (Vec::new(), Vec::new())
            } else {
                p.expect_word("UPDATE")?;
                p.expect_word("SET")?;
                let changes = p.list(|p| {
                    let name = p.ident()?;
                    if p.bump()? != Token::Compare(Op::Eq) {
                        return Err(p.syntax());
                    }
                    Ok((name, Operand::parse(p, table)?))
                })?;
                let conditions = p.where_clause(|p| {
                    let left = Operand::parse(p, table)?;
                    let null_safe = p.word("IS")?;
                    let op = if null_safe {
                        if p.word("NOT")? { Op::Ne } else { Op::Eq }
                    } else if let Token::Compare(op) = p.bump()? {
                        op
                    } else {
                        return Err(p.syntax());
                    };
                    Ok(Condition {
                        left,
                        op,
                        right: Operand::parse(p, table)?,
                        null_safe,
                    })
                })?;
                (changes, conditions)
            };
            let catch_all = target.is_empty();
            clauses.push(Self {
                target,
                filters,
                changes,
                conditions,
            });
            if catch_all {
                break;
            }
        }
        Ok(clauses)
    }
}

enum Source<'a> {
    Excluded(usize),
    Current(usize),
    Fixed(&'a Value),
}

impl Source<'_> {
    fn value<'a>(&'a self, old: &'a [Value], excluded: &'a [Value]) -> &'a Value {
        match self {
            Self::Excluded(i) => &excluded[*i],
            Self::Current(i) => &old[*i],
            Self::Fixed(value) => value,
        }
    }

    fn affinity(&self, schema: &Schema) -> Option<Affinity> {
        match self {
            Self::Excluded(i) | Self::Current(i) => Some(schema.columns()[*i].affinity),
            Self::Fixed(_) => None,
        }
    }
}

pub(super) struct UpdateSet<'a> {
    changes: Vec<(usize, Source<'a>)>,
    pub(super) assigned: Vec<usize>,
    conditions: Vec<(Condition<Source<'a>>, Affinity)>,
}

impl<'a> UpdateSet<'a> {
    pub(super) fn native(
        schema: &Schema,
        clauses: &'a [Clause],
        parameters: &'a [Value],
    ) -> Result<Option<Self>> {
        let mut first = None;
        for clause in clauses {
            if !clause.filters.is_empty() {
                return Err(Error::Unsupported);
            }
            match clause.target.as_slice() {
                [] => (),
                [(Transform::Column, name)] => key_column(schema, name)?,
                _ => return Err(Error::Unsupported),
            }
            // Native tables have only one unique key, but every clause must bind.
            first.get_or_insert(Self::bind(schema, clause, parameters)?);
        }
        Ok(first)
    }

    pub(super) fn bind(
        schema: &Schema,
        clause: &'a Clause,
        parameters: &'a [Value],
    ) -> Result<Self> {
        let mut assigned = Vec::new();
        let mut changes = Vec::with_capacity(clause.changes.len());
        for (name, value) in &clause.changes {
            let i = column_index(schema, name)?;
            if schema.columns()[i].name.eq_ignore_ascii_case(name) {
                assigned.push(i);
            }
            changes.push((i, value.bind(schema, parameters)?));
        }
        let mut conditions = Vec::with_capacity(clause.conditions.len());
        for term in &clause.conditions {
            let left = term.left.bind(schema, parameters)?;
            let right = term.right.bind(schema, parameters)?;
            let affinity = match (left.affinity(schema), right.affinity(schema)) {
                (Some(a), Some(b)) => column_comparison(a, b),
                (Some(a), None) | (None, Some(a)) => a,
                (None, None) => Affinity::Blob,
            };
            conditions.push((
                Condition {
                    left,
                    op: term.op,
                    right,
                    null_safe: term.null_safe,
                },
                affinity,
            ));
        }
        Ok(Self {
            changes,
            assigned,
            conditions,
        })
    }

    pub(super) fn columns(&self) -> impl Iterator<Item = usize> + '_ {
        self.changes.iter().map(|(i, _)| *i)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    pub(super) fn apply(&self, old: &[Value], excluded: &[Value]) -> Option<Vec<Value>> {
        for (term, affinity) in &self.conditions {
            let left = comparison_value(*affinity, term.left.value(old, excluded));
            let right = comparison_value(*affinity, term.right.value(old, excluded));
            if !term.null_safe && (*left == Value::Null || *right == Value::Null)
                || !term.op.matches(compare(&left, &right))
            {
                return None;
            }
        }
        let mut next = old.to_vec();
        for (i, source) in &self.changes {
            next[*i] = source.value(old, excluded).clone();
        }
        Some(next)
    }
}
