use super::*;
use alloc::boxed::Box;

pub(super) struct Reference {
    pub(super) qualifier: Option<String>,
    pub(super) name: String,
}

pub(super) enum Argument {
    Column(Reference),
    Value(Expr),
}

pub(super) enum Term {
    Star(Option<String>),
    Scalar(Argument),
    Aggregate(Kind, Argument, bool),
    Window(Box<Over>),
}

pub(super) enum Function {
    Rank(Ranking),
    Aggregate(Kind, Argument),
}

pub(super) struct Over {
    pub(super) function: Function,
    pub(super) frame: FrameSpec,
    pub(super) partition: Vec<Term>,
    pub(super) order: Vec<(Term, Direction)>,
}

pub(super) struct Item {
    pub(super) term: Term,
    pub(super) alias: Option<String>,
    pub(super) label: String,
}

pub(in crate::sql) struct Query {
    pub(in crate::sql) table: String,
    pub(in crate::sql) alias: Option<String>,
    pub(in crate::sql) filters: Vec<Predicate>,
    pub(in crate::sql) grouping: Grouping,
}

pub(in crate::sql) struct Grouping {
    pub(super) items: Vec<Item>,
    pub(super) group: Vec<Term>,
    pub(super) having: Vec<(Term, Op, Term)>,
    pub(super) order: Vec<(Term, Direction)>,
    pub(super) window: Window,
}

impl Grouping {
    fn needs_aggregate_plan(&self) -> bool {
        !self.group.is_empty()
            || self
                .items
                .iter()
                .any(|item| matches!(item.term, Term::Aggregate(..) | Term::Window(_)))
            || self
                .order
                .iter()
                .any(|(term, _)| matches!(term, Term::Window(_)))
    }
}

impl Parser<'_> {
    pub(in crate::sql) fn select_statement(&mut self) -> Result<Action> {
        // Keep the existing single-table, COUNT(*) and join plans. The old parser
        // also accepts lists of COUNTs syntactically but cannot execute them.
        let count_list = self.is_word("COUNT")
            || self.constant()
            || matches!(&self.next, Token::Ident(name) if name.eq_ignore_ascii_case("COUNT"));
        let original = self.select();
        let complete = original.is_ok() && matches!(self.next, Token::End | Token::Mark(b';'));
        if complete
            && (!count_list
                || matches!(original, Ok(Action::Select(Select::Single(_))))
                || !self.source.contains(','))
        {
            return original;
        }
        if matches!(original, Err(Error::Limit | Error::Bindings)) {
            return original;
        }
        let mut parser = Parser::new(self.source)?;
        parser.expect_word("SELECT")?;
        match parser.aggregate_query() {
            Ok((source, grouping))
                if matches!(parser.next, Token::End | Token::Mark(b';'))
                    && (!complete || grouping.items.len() > 1)
                    && grouping.needs_aggregate_plan() =>
            {
                *self = parser;
                source.aggregate(grouping)
            }
            Err(error) if !complete => Err(error),
            _ => original,
        }
    }

    fn aggregate_alias(&mut self) -> Result<Option<String>> {
        if self.word("AS")?
            || (matches!(self.next, Token::Word(_) | Token::Ident(_))
                && ![
                    "FROM", "WHERE", "GROUP", "HAVING", "ORDER", "LIMIT", "OFFSET", "JOIN",
                    "INNER", "LEFT", "RIGHT", "CROSS", "FULL", "NATURAL", "UNION", "OVER",
                    "FILTER",
                ]
                .iter()
                .any(|word| self.is_word(word)))
        {
            Ok(Some(self.ident()?))
        } else {
            Ok(None)
        }
    }

    fn aggregate_column(&mut self, first: String) -> Result<Reference> {
        if self.mark(b'.')? {
            Ok(Reference {
                qualifier: Some(first),
                name: self.ident()?,
            })
        } else {
            Ok(Reference {
                qualifier: None,
                name: first,
            })
        }
    }

    fn constant(&self) -> bool {
        self.is_word("NULL") || matches!(self.next, Token::Literal(_) | Token::Parameter(_))
    }

    fn aggregate_argument(&mut self) -> Result<Argument> {
        if self.constant() {
            Ok(Argument::Value(self.expr()?))
        } else {
            let first = self.ident()?;
            Ok(Argument::Column(self.aggregate_column(first)?))
        }
    }

    fn aggregate_term(&mut self, allow_window: bool) -> Result<Term> {
        if self.constant() {
            return Ok(Term::Scalar(Argument::Value(self.expr()?)));
        }
        let first = self.ident()?;
        if !self.mark(b'(')? {
            let (qualifier, name) = if self.mark(b'.')? {
                if self.mark(b'*')? {
                    return Ok(Term::Star(Some(first)));
                }
                (Some(first), self.ident()?)
            } else {
                (None, first)
            };
            return Ok(Term::Scalar(Argument::Column(Reference {
                qualifier,
                name,
            })));
        }
        let function = match first.to_ascii_uppercase().as_str() {
            "ROW_NUMBER" => Function::Rank(Ranking::RowNumber),
            "RANK" => Function::Rank(Ranking::Rank),
            "DENSE_RANK" => Function::Rank(Ranking::DenseRank),
            name => {
                let kind = match name {
                    "COUNT" => Kind::Count,
                    "SUM" => Kind::Sum,
                    "AVG" => Kind::Avg,
                    "TOTAL" => Kind::Total,
                    "MIN" => Kind::Min,
                    "MAX" => Kind::Max,
                    _ => return Err(Error::Unsupported),
                };
                let distinct = self.word("DISTINCT")?;
                let arg = if !distinct && kind == Kind::Count && self.mark(b'*')? {
                    Argument::Value(Expr::Literal(Value::Integer(1)))
                } else {
                    if !distinct {
                        self.word("ALL")?;
                    }
                    self.aggregate_argument()?
                };
                self.expect_mark(b')')?;
                if !self.is_word("OVER") {
                    return Ok(Term::Aggregate(kind, arg, distinct));
                }
                if distinct {
                    return Err(Error::Unsupported);
                }
                return self.over(Function::Aggregate(kind, arg), allow_window);
            }
        };
        self.expect_mark(b')')?;
        self.over(function, allow_window)
    }

    fn over(&mut self, function: Function, allowed: bool) -> Result<Term> {
        if !allowed {
            return Err(Error::Unsupported);
        }
        self.expect_word("OVER")?;
        self.expect_mark(b'(')?;
        let partition = if self.word("PARTITION")? {
            self.expect_word("BY")?;
            self.list(|p| p.aggregate_term(false))?
        } else {
            Vec::new()
        };
        let order = self.aggregate_order(false)?;
        let frame = self.window_frame()?;
        if frame.needs_range_order() && order.len() != 1 {
            return Err(Error::Unsupported);
        }
        self.expect_mark(b')')?;
        Ok(Term::Window(Box::new(Over {
            function,
            frame,
            partition,
            order,
        })))
    }

    fn window_bound(&mut self, start: bool) -> Result<Bound<Expr>> {
        if self.word("UNBOUNDED")? {
            return if start {
                self.expect_word("PRECEDING")?;
                Ok(Bound::First)
            } else {
                self.expect_word("FOLLOWING")?;
                Ok(Bound::Last)
            };
        }
        if self.word("CURRENT")? {
            self.expect_word("ROW")?;
            return Ok(Bound::Current);
        }
        let mut parentheses = 0;
        while self.mark(b'(')? {
            parentheses += 1;
        }
        if !self.constant() {
            return Err(Error::Unsupported);
        }
        let offset = self.expr()?;
        for _ in 0..parentheses {
            if !self.mark(b')')? {
                return Err(Error::Unsupported);
            }
        }
        if self.word("PRECEDING")? {
            Ok(Bound::Preceding(offset))
        } else if self.word("FOLLOWING")? {
            Ok(Bound::Following(offset))
        } else {
            Err(Error::Unsupported)
        }
    }

    fn window_frame(&mut self) -> Result<FrameSpec> {
        let units = if self.word("ROWS")? {
            Units::Rows
        } else if self.word("GROUPS")? {
            Units::Groups
        } else if self.word("RANGE")? {
            Units::Range
        } else {
            return Ok(FrameSpec::default());
        };
        let between = self.word("BETWEEN")?;
        let start = self.window_bound(true)?;
        let end = if between {
            self.expect_word("AND")?;
            self.window_bound(false)?
        } else {
            Bound::Current
        };
        if start.category() > end.category() {
            return Err(Error::Unsupported);
        }
        let exclude = if !self.word("EXCLUDE")? {
            None
        } else if self.word("NO")? {
            self.expect_word("OTHERS")?;
            Some(Exclusion::NoOthers)
        } else if self.word("CURRENT")? {
            self.expect_word("ROW")?;
            Some(Exclusion::Current)
        } else if self.word("GROUP")? {
            Some(Exclusion::Group)
        } else {
            self.expect_word("TIES")?;
            Some(Exclusion::Ties)
        };
        Ok(FrameSpec {
            units,
            start,
            end,
            exclude,
        })
    }

    fn aggregate_order(&mut self, allow_window: bool) -> Result<Vec<(Term, Direction)>> {
        if !self.word("ORDER")? {
            return Ok(Vec::new());
        }
        self.expect_word("BY")?;
        self.list(|p| {
            let term = p.aggregate_term(allow_window)?;
            let descending = p.descending()?;
            let nulls_last = if p.word("NULLS")? {
                if p.word("LAST")? {
                    true
                } else {
                    p.expect_word("FIRST")?;
                    false
                }
            } else {
                descending
            };
            Ok((
                term,
                Direction {
                    descending,
                    nulls_last,
                },
            ))
        })
    }

    fn aggregate_item(&mut self) -> Result<Item> {
        let start = self.offset;
        let term = if self.mark(b'*')? {
            Term::Star(None)
        } else {
            self.aggregate_term(true)?
        };
        let label = self.source[start..self.offset].trim_end().to_string();
        let alias = if matches!(term, Term::Star(_)) {
            None
        } else {
            self.aggregate_alias()?
        };
        Ok(Item { term, alias, label })
    }

    fn aggregate_query(&mut self) -> Result<(join::Join, Grouping)> {
        let items = self.list(Self::aggregate_item)?;
        let source = self.select_from(0)?;
        let group = if self.word("GROUP")? {
            self.expect_word("BY")?;
            self.list(|p| p.aggregate_term(false))?
        } else {
            Vec::new()
        };
        let mut having = Vec::new();
        if self.word("HAVING")? {
            loop {
                if having.len() == MAX_COLUMNS {
                    return Err(Error::Limit);
                }
                let left = self.aggregate_term(false)?;
                let (op, right) = if let Token::Compare(op) = self.next {
                    self.bump()?;
                    (op, self.aggregate_term(false)?)
                } else {
                    let predicate = self.predicate_tail(String::new())?;
                    (predicate.op, Term::Scalar(Argument::Value(predicate.value)))
                };
                having.push((left, op, right));
                if !self.word("AND")? {
                    break;
                }
            }
        }
        let order = self.aggregate_order(true)?;
        let window = self.window()?;
        Ok((
            source,
            Grouping {
                items,
                group,
                having,
                order,
                window,
            },
        ))
    }
}
