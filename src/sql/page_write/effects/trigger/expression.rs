use super::*;

#[derive(Clone, Copy)]
pub(super) struct Scope<'a> {
    pub(super) owner: &'a Table,
    pub(super) operation: Operation,
    pub(super) target: Option<(&'a str, &'a Table)>,
}

#[derive(Clone, Copy)]
pub(super) struct Inputs<'a> {
    pub(super) old: Option<&'a [Value]>,
    pub(super) new: Option<&'a [Value]>,
    pub(super) row: &'a [Value],
}

pub(super) enum Source {
    Old(usize),
    New(usize),
    Target(usize),
    Literal(Value),
}

impl Source {
    pub(super) fn parse(p: &mut Parser<'_>, scope: Scope<'_>) -> Result<Self> {
        if matches!(p.next, Token::Literal(_)) || p.is_word("NULL") {
            let Expr::Literal(value) = p.expr()? else {
                return Err(Error::Unsupported);
            };
            return Ok(Self::Literal(value));
        }
        let name = p.ident()?;
        if !p.mark(b'.')? {
            let (_, target) = scope.target.ok_or(Error::Unsupported)?;
            return Ok(Self::Target(column_index(&target.schema, &name)?));
        }
        let column = p.ident()?;
        if let Some((target, table)) = scope.target
            && name.eq_ignore_ascii_case(target)
        {
            return Ok(Self::Target(column_index(&table.schema, &column)?));
        }
        if name.eq_ignore_ascii_case("OLD") && scope.operation != Operation::Insert {
            Ok(Self::Old(column_index(&scope.owner.schema, &column)?))
        } else if name.eq_ignore_ascii_case("NEW") && scope.operation != Operation::Delete {
            Ok(Self::New(column_index(&scope.owner.schema, &column)?))
        } else {
            Err(Error::Unsupported)
        }
    }

    fn affinity(&self, scope: Scope<'_>) -> Option<Affinity> {
        match self {
            Self::Old(i) | Self::New(i) => Some(scope.owner.schema.columns()[*i].affinity),
            Self::Target(i) => Some(scope.target?.1.schema.columns()[*i].affinity),
            Self::Literal(_) => None,
        }
    }

    pub(super) fn value<'a>(&'a self, inputs: Inputs<'a>) -> Result<&'a Value> {
        match self {
            Self::Old(i) => inputs.old.and_then(|row| row.get(*i)),
            Self::New(i) => inputs.new.and_then(|row| row.get(*i)),
            Self::Target(i) => inputs.row.get(*i),
            Self::Literal(value) => Some(value),
        }
        .ok_or(Error::Corrupt)
    }

    pub(super) fn sql(&self, owner: &Table, target: &Table) -> Result<String> {
        let name = |i: usize| ident(&owner.schema.columns()[i].name);
        match self {
            Self::Old(i) => Ok(format!("OLD.{}", name(*i))),
            Self::New(i) => Ok(format!("NEW.{}", name(*i))),
            Self::Target(i) => Ok(ident(&target.schema.columns()[*i].name)),
            Self::Literal(value) => ddl::literal(value),
        }
    }
}

pub(super) enum Condition {
    All(Vec<Self>),
    Any(Vec<Self>),
    Compare {
        left: Source,
        op: Op,
        right: Source,
        affinity: Affinity,
        null_safe: bool,
    },
}

impl Condition {
    pub(super) fn parse(p: &mut Parser<'_>, scope: Scope<'_>) -> Result<Self> {
        Self::group(p, scope, 0, &mut 0)
    }

    fn group(
        p: &mut Parser<'_>,
        scope: Scope<'_>,
        depth: usize,
        count: &mut usize,
    ) -> Result<Self> {
        if depth >= 16 {
            return Err(Error::Limit);
        }
        let mut alternatives = Vec::new();
        loop {
            let mut terms = Vec::new();
            loop {
                if *count == MAX_COLUMNS {
                    return Err(Error::Limit);
                }
                let term = if p.mark(b'(')? {
                    let term = Self::group(p, scope, depth + 1, count)?;
                    p.expect_mark(b')')?;
                    term
                } else {
                    *count += 1;
                    Self::comparison(p, scope)?
                };
                terms.push(term);
                if !p.word("AND")? {
                    break;
                }
            }
            alternatives.push(if terms.len() == 1 {
                terms.remove(0)
            } else {
                Self::All(terms)
            });
            if !p.word("OR")? {
                break;
            }
        }
        Ok(if alternatives.len() == 1 {
            alternatives.remove(0)
        } else {
            Self::Any(alternatives)
        })
    }

    fn comparison(p: &mut Parser<'_>, scope: Scope<'_>) -> Result<Self> {
        let left = Source::parse(p, scope)?;
        let null_safe = p.word("IS")?;
        let op = if null_safe {
            if p.word("NOT")? { Op::Ne } else { Op::Eq }
        } else if let Token::Compare(op) = p.bump()? {
            op
        } else {
            return Err(Error::Unsupported);
        };
        let right = Source::parse(p, scope)?;
        let affinity = match (left.affinity(scope), right.affinity(scope)) {
            (Some(a), Some(b)) => column_comparison(a, b),
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => Affinity::Blob,
        };
        Ok(Self::Compare {
            left,
            op,
            right,
            affinity,
            null_safe,
        })
    }

    // WHEN and WHERE both accept only TRUE. With AND/OR and no unary
    // negation, UNKNOWN can be treated as false at each comparison.
    pub(super) fn test(&self, inputs: Inputs<'_>) -> Result<bool> {
        match self {
            Self::All(terms) | Self::Any(terms) => {
                let any = matches!(self, Self::Any(_));
                for term in terms {
                    if term.test(inputs)? == any {
                        return Ok(any);
                    }
                }
                Ok(!any)
            }
            Self::Compare {
                left,
                op,
                right,
                affinity,
                null_safe,
            } => {
                let left = comparison_value(*affinity, left.value(inputs)?);
                let right = comparison_value(*affinity, right.value(inputs)?);
                if !null_safe && (*left == Value::Null || *right == Value::Null) {
                    return Ok(false);
                }
                Ok(op.matches(compare(&left, &right)))
            }
        }
    }

    pub(super) fn append_sql(&self, sql: &mut String, owner: &Table, dest: &Table) -> Result<()> {
        match self {
            Self::All(terms) | Self::Any(terms) => {
                let all = matches!(self, Self::All(_));
                for (i, term) in terms.iter().enumerate() {
                    if i != 0 {
                        sql.push_str(if all { " AND " } else { " OR " });
                    }
                    let group = all && matches!(term, Self::Any(_));
                    if group {
                        sql.push('(');
                    }
                    term.append_sql(sql, owner, dest)?;
                    if group {
                        sql.push(')');
                    }
                }
            }
            Self::Compare {
                left,
                op,
                right,
                null_safe,
                ..
            } => {
                let left = left.sql(owner, dest)?;
                let right = right.sql(owner, dest)?;
                if *null_safe {
                    sql.push_str(&left);
                    sql.push_str(if *op == Op::Eq { " IS " } else { " IS NOT " });
                    sql.push_str(&right);
                } else {
                    sql.push_str(&ddl::comparison_sql(&left, *op, &right));
                }
            }
        }
        Ok(())
    }
}
