use alloc::{
    borrow::Cow,
    string::{String, ToString},
    vec,
    vec::Vec,
};
use core::{
    cmp::Ordering,
    ops::{ControlFlow, RangeInclusive},
};

use crate::codec::ImportBudget;
use crate::model::{MAX_COLUMNS, integer_key, numeric, table_name};
use crate::sqlite::{ReadAt, Record, SqliteReader, SqliteTable, SqliteValue};
use crate::{
    Affinity, Column, Commit, Database, Error, Result, Schema, Snapshot, Storage, Transaction,
    Value,
};

#[derive(Debug, PartialEq)]
pub enum Output {
    Changed(u64),
    Rows {
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
    },
}

/// A borrowed projection of one native result row, valid for the callback duration.
#[derive(Clone, Copy)]
pub struct QueryRow<'a> {
    values: &'a [Value],
    columns: &'a [usize],
}

impl<'a> QueryRow<'a> {
    pub fn get(&self, index: usize) -> Option<&'a Value> {
        self.columns.get(index).map(|&source| &self.values[source])
    }

    pub fn values(&self) -> impl ExactSizeIterator<Item = &'a Value> + '_ {
        self.columns.iter().map(|&source| &self.values[source])
    }
}

/// A parsed single SQL statement with positional SQLite-style parameters.
pub struct Statement {
    action: Action,
    parameters: usize,
}

/// A read-only statement bound to one immutable SQLite image and table schema.
pub struct SqliteQuery<'statement, 'reader, S, B> {
    select: &'statement Select,
    parameter_count: usize,
    reader: &'reader mut SqliteReader<S, B>,
    root_page: u32,
    schema: Schema,
}

enum Action {
    Create {
        table: String,
        schema: Schema,
        conditional: bool,
    },
    Insert {
        table: String,
        columns: Option<Vec<String>>,
        values: Vec<Vec<Expr>>,
        replace: bool,
    },
    Select(Select),
    Update {
        table: String,
        values: Vec<(String, Expr)>,
        filters: Vec<Predicate>,
    },
    Delete {
        table: String,
        filters: Vec<Predicate>,
    },
}

struct Select {
    table: String,
    projection: Projection,
    filters: Vec<Predicate>,
    order: Option<(String, bool)>,
    limit: Option<Expr>,
    offset: Option<Expr>,
}

enum Projection {
    All,
    Count,
    Columns(Vec<String>),
}

struct Predicate {
    column: String,
    op: Op,
    value: Expr,
}

#[derive(Clone, Copy, PartialEq)]
enum Op {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    IsNull,
    IsNotNull,
}

enum Expr {
    Literal(Value),
    Parameter(usize),
}

impl Expr {
    fn value<'a>(&'a self, parameters: &'a [Value]) -> &'a Value {
        match self {
            Self::Literal(value) => value,
            Self::Parameter(index) => &parameters[*index],
        }
    }
}

#[derive(PartialEq)]
enum Token<'a> {
    Word(&'a str),
    Ident(String),
    Literal(Value),
    Parameter(Option<usize>),
    Compare(Op),
    Mark(u8),
    End,
}

struct Parser<'a> {
    source: &'a str,
    cursor: usize,
    offset: usize,
    next: Token<'a>,
    parameters: usize,
}

impl<'a> Parser<'a> {
    fn new(source: &'a str) -> Result<Self> {
        let mut parser = Self {
            source,
            cursor: 0,
            offset: 0,
            next: Token::End,
            parameters: 0,
        };
        parser.bump()?;
        Ok(parser)
    }

    fn syntax(&self) -> Error {
        Error::Syntax {
            offset: self.offset,
        }
    }

    fn trivia(&mut self) -> Result<()> {
        loop {
            let rest = &self.source[self.cursor..];
            if rest.starts_with("--") {
                self.cursor += rest.find('\n').unwrap_or(rest.len());
            } else if let Some(comment) = rest.strip_prefix("/*") {
                let end = comment.find("*/").ok_or(Error::Syntax {
                    offset: self.cursor,
                })?;
                self.cursor += end + 4;
            } else if rest.as_bytes().first().is_some_and(u8::is_ascii_whitespace) {
                self.cursor += 1;
            } else {
                return Ok(());
            }
        }
    }

    fn quoted(&mut self, quote: u8) -> Result<String> {
        let mut result = String::new();
        loop {
            let rest = &self.source[self.cursor..];
            let end = rest
                .as_bytes()
                .iter()
                .position(|&byte| byte == quote)
                .ok_or_else(|| self.syntax())?;
            result.push_str(&rest[..end]);
            self.cursor += end + 1;
            if self.source.as_bytes().get(self.cursor) == Some(&quote) {
                self.cursor += 1;
                result.push(char::from(quote));
            } else {
                return Ok(result);
            }
        }
    }

    fn next_token(&mut self) -> Result<Token<'a>> {
        self.trivia()?;
        self.offset = self.cursor;
        let bytes = self.source.as_bytes();
        let Some(&byte) = bytes.get(self.cursor) else {
            return Ok(Token::End);
        };
        self.cursor += 1;
        match byte {
            b'\'' => Ok(Token::Literal(Value::Text(self.quoted(byte)?))),
            b'"' | b'`' => Ok(Token::Ident(self.quoted(byte)?)),
            b'[' => {
                let rest = &self.source[self.cursor..];
                let end = rest.find(']').ok_or_else(|| self.syntax())?;
                self.cursor += end + 1;
                Ok(Token::Ident(rest[..end].to_string()))
            }
            b'x' | b'X' if bytes.get(self.cursor) == Some(&b'\'') => {
                self.cursor += 1;
                let text = self.quoted(b'\'')?;
                if !text.len().is_multiple_of(2)
                    || !text.bytes().all(|byte| byte.is_ascii_hexdigit())
                {
                    return Err(self.syntax());
                }
                let blob = (0..text.len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
                    .collect();
                Ok(Token::Literal(Value::Blob(blob)))
            }
            b'?' => {
                let start = self.cursor;
                while bytes.get(self.cursor).is_some_and(u8::is_ascii_digit) {
                    self.cursor += 1;
                }
                let index = if self.cursor == start {
                    None
                } else {
                    Some(
                        self.source[start..self.cursor]
                            .parse()
                            .map_err(|_| Error::Bindings)?,
                    )
                };
                Ok(Token::Parameter(index))
            }
            b'!' if bytes.get(self.cursor) == Some(&b'=') => {
                self.cursor += 1;
                Ok(Token::Compare(Op::Ne))
            }
            b'<' if bytes.get(self.cursor) == Some(&b'>') => {
                self.cursor += 1;
                Ok(Token::Compare(Op::Ne))
            }
            b'=' | b'<' | b'>' => {
                let inclusive = bytes.get(self.cursor) == Some(&b'=');
                self.cursor += usize::from(inclusive);
                let op = match (byte, inclusive) {
                    (b'=', _) => Op::Eq,
                    (b'<', true) => Op::Le,
                    (b'<', false) => Op::Lt,
                    (b'>', true) => Op::Ge,
                    _ => Op::Gt,
                };
                Ok(Token::Compare(op))
            }
            b'(' | b')' | b',' | b';' | b'*' => Ok(Token::Mark(byte)),
            b'0'..=b'9' | b'-' | b'+' | b'.' => {
                self.digits();
                if byte != b'.' && bytes.get(self.cursor) == Some(&b'.') {
                    self.cursor += 1;
                    self.digits();
                }
                if matches!(bytes.get(self.cursor), Some(b'e' | b'E')) {
                    self.cursor += 1;
                    if matches!(bytes.get(self.cursor), Some(b'-' | b'+')) {
                        self.cursor += 1;
                    }
                    self.digits();
                }
                let number = &self.source[self.offset..self.cursor];
                if let Ok(integer) = number.parse::<i64>() {
                    return Ok(Token::Literal(Value::Integer(integer)));
                }
                let real: f64 = number.parse().map_err(|_| self.syntax())?;
                if real.is_nan() {
                    return Err(Error::InvalidValue);
                }
                Ok(Token::Literal(Value::Real(real)))
            }
            byte if byte.is_ascii_alphabetic() || byte == b'_' || !byte.is_ascii() => {
                while bytes.get(self.cursor).is_some_and(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$') || !byte.is_ascii()
                }) {
                    self.cursor += 1;
                }
                Ok(Token::Word(&self.source[self.offset..self.cursor]))
            }
            _ => Err(self.syntax()),
        }
    }

    fn digits(&mut self) {
        while self
            .source
            .as_bytes()
            .get(self.cursor)
            .is_some_and(u8::is_ascii_digit)
        {
            self.cursor += 1;
        }
    }

    fn bump(&mut self) -> Result<Token<'a>> {
        let token = self.next_token()?;
        Ok(core::mem::replace(&mut self.next, token))
    }

    fn is_word(&self, word: &str) -> bool {
        matches!(self.next, Token::Word(value) if value.eq_ignore_ascii_case(word))
    }

    fn word(&mut self, word: &str) -> Result<bool> {
        if self.is_word(word) {
            self.bump()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn expect_word(&mut self, word: &str) -> Result<()> {
        if self.word(word)? {
            Ok(())
        } else {
            Err(self.syntax())
        }
    }

    fn mark(&mut self, mark: u8) -> Result<bool> {
        if self.next == Token::Mark(mark) {
            self.bump()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn expect_mark(&mut self, mark: u8) -> Result<()> {
        if self.mark(mark)? {
            Ok(())
        } else {
            Err(self.syntax())
        }
    }

    fn ident(&mut self) -> Result<String> {
        if !matches!(self.next, Token::Word(_) | Token::Ident(_)) {
            return Err(self.syntax());
        }
        match self.bump()? {
            Token::Word(word) => Ok(word.to_string()),
            Token::Ident(word) => Ok(word),
            _ => unreachable!(),
        }
    }

    fn expr(&mut self) -> Result<Expr> {
        let offset = self.offset;
        match self.bump()? {
            Token::Literal(value) => Ok(Expr::Literal(value)),
            Token::Word(word) if word.eq_ignore_ascii_case("NULL") => {
                Ok(Expr::Literal(Value::Null))
            }
            Token::Parameter(index) => {
                let index = index.unwrap_or(self.parameters + 1);
                if !(1..=32766).contains(&index) {
                    return Err(Error::Bindings);
                }
                self.parameters = self.parameters.max(index);
                Ok(Expr::Parameter(index - 1))
            }
            _ => Err(Error::Syntax { offset }),
        }
    }

    fn list<T>(&mut self, mut item: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let mut result = Vec::new();
        loop {
            if result.len() == MAX_COLUMNS {
                return Err(Error::Limit);
            }
            result.push(item(self)?);
            if !self.mark(b',')? {
                return Ok(result);
            }
        }
    }

    fn predicate(&mut self) -> Result<Predicate> {
        let column = self.ident()?;
        if self.word("IS")? {
            let negated = self.word("NOT")?;
            self.expect_word("NULL")?;
            return Ok(Predicate {
                column,
                op: if negated { Op::IsNotNull } else { Op::IsNull },
                value: Expr::Literal(Value::Null),
            });
        }
        let Token::Compare(op) = self.next else {
            return Err(self.syntax());
        };
        self.bump()?;
        Ok(Predicate {
            column,
            op,
            value: self.expr()?,
        })
    }

    fn filters(&mut self) -> Result<Vec<Predicate>> {
        let mut filters = Vec::new();
        if self.word("WHERE")? {
            loop {
                if filters.len() == MAX_COLUMNS {
                    return Err(Error::Limit);
                }
                filters.push(self.predicate()?);
                if !self.word("AND")? {
                    break;
                }
            }
        }
        Ok(filters)
    }

    fn create(&mut self) -> Result<Action> {
        self.expect_word("TABLE")?;
        let conditional = self.word("IF")?;
        if conditional {
            self.expect_word("NOT")?;
            self.expect_word("EXISTS")?;
        }
        let table = self.ident()?;
        self.expect_mark(b'(')?;
        let mut columns = Vec::new();
        let mut integer = Vec::new();
        let mut key: Option<String> = None;
        loop {
            if self.word("PRIMARY")? {
                self.expect_word("KEY")?;
                self.expect_mark(b'(')?;
                let name = self.ident()?;
                self.expect_mark(b')')?;
                if key.replace(name).is_some() {
                    return Err(Error::InvalidSchema);
                }
                break;
            }
            if columns.len() == MAX_COLUMNS {
                return Err(Error::Limit);
            }
            let name = self.ident()?;
            let (affinity, exact_integer) = self.declared_type()?;
            if self.word("PRIMARY")? {
                self.expect_word("KEY")?;
                if !exact_integer {
                    return Err(Error::Unsupported);
                }
                if key.replace(name.clone()).is_some() {
                    return Err(Error::InvalidSchema);
                }
            }
            integer.push(exact_integer);
            columns.push(Column { name, affinity });
            if !self.mark(b',')? {
                break;
            }
        }
        self.expect_mark(b')')?;
        let key = key.ok_or(Error::InvalidSchema)?;
        let index = columns
            .iter()
            .position(|column| column.name.eq_ignore_ascii_case(&key))
            .ok_or(Error::NoSuchColumn)?;
        if !integer[index] {
            return Err(Error::Unsupported);
        }
        let schema = Schema::new(columns, index)?;
        Ok(Action::Create {
            table,
            schema,
            conditional,
        })
    }

    fn declared_type(&mut self) -> Result<(Affinity, bool)> {
        if self.is_word("PRIMARY") || matches!(self.next, Token::Mark(b',' | b')')) {
            return Ok((Affinity::Blob, false));
        }
        let mut name = self.ident()?.to_ascii_uppercase();
        while matches!(self.next, Token::Word(_)) {
            if [
                "PRIMARY",
                "CONSTRAINT",
                "NOT",
                "NULL",
                "UNIQUE",
                "CHECK",
                "DEFAULT",
                "COLLATE",
                "REFERENCES",
                "GENERATED",
                "AS",
            ]
            .iter()
            .any(|word| self.is_word(word))
            {
                break;
            }
            name.push(' ');
            name.push_str(&self.ident()?.to_ascii_uppercase());
        }
        let sized = self.mark(b'(')?;
        if sized {
            if !matches!(
                self.bump()?,
                Token::Literal(Value::Integer(_) | Value::Real(_))
            ) {
                return Err(Error::InvalidSchema);
            }
            if self.mark(b',')?
                && !matches!(
                    self.bump()?,
                    Token::Literal(Value::Integer(_) | Value::Real(_))
                )
            {
                return Err(Error::InvalidSchema);
            }
            self.expect_mark(b')')?;
        }
        let affinity = if name.contains("INT") {
            Affinity::Integer
        } else if ["CHAR", "CLOB", "TEXT"]
            .iter()
            .any(|word| name.contains(word))
        {
            Affinity::Text
        } else if name.contains("BLOB") || name.is_empty() {
            Affinity::Blob
        } else if ["REAL", "FLOA", "DOUB"]
            .iter()
            .any(|word| name.contains(word))
        {
            Affinity::Real
        } else {
            Affinity::Numeric
        };
        Ok((affinity, !sized && name == "INTEGER"))
    }

    fn insert(&mut self) -> Result<Action> {
        let replace = self.word("OR")?;
        if replace {
            self.expect_word("REPLACE")?;
        }
        self.expect_word("INTO")?;
        let table = self.ident()?;
        let columns = if self.mark(b'(')? {
            let columns = self.list(Self::ident)?;
            self.expect_mark(b')')?;
            Some(columns)
        } else {
            None
        };
        self.expect_word("VALUES")?;
        let mut values = Vec::new();
        loop {
            if values.len() == 4096 {
                return Err(Error::Limit);
            }
            self.expect_mark(b'(')?;
            values.push(self.list(Self::expr)?);
            self.expect_mark(b')')?;
            if !self.mark(b',')? {
                break;
            }
        }
        Ok(Action::Insert {
            table,
            columns,
            values,
            replace,
        })
    }

    fn select(&mut self) -> Result<Action> {
        let projection = if self.mark(b'*')? {
            Projection::All
        } else {
            let first = self.ident()?;
            if first.eq_ignore_ascii_case("COUNT") && self.mark(b'(')? {
                self.expect_mark(b'*')?;
                self.expect_mark(b')')?;
                Projection::Count
            } else {
                let mut columns = vec![first];
                if self.mark(b',')? {
                    columns.extend(self.list(Self::ident)?);
                }
                Projection::Columns(columns)
            }
        };
        self.expect_word("FROM")?;
        let table = self.ident()?;
        let filters = self.filters()?;
        let order = if self.word("ORDER")? {
            self.expect_word("BY")?;
            let column = self.ident()?;
            let descending = self.word("DESC")?;
            if !descending {
                self.word("ASC")?;
            }
            Some((column, descending))
        } else {
            None
        };
        let limit = if self.word("LIMIT")? {
            Some(self.expr()?)
        } else {
            None
        };
        let (limit, offset) = if limit.is_some() && self.mark(b',')? {
            (Some(self.expr()?), limit)
        } else if limit.is_some() && self.word("OFFSET")? {
            (limit, Some(self.expr()?))
        } else {
            (limit, None)
        };
        Ok(Action::Select(Select {
            table,
            projection,
            filters,
            order,
            limit,
            offset,
        }))
    }

    fn update(&mut self) -> Result<Action> {
        let table = self.ident()?;
        self.expect_word("SET")?;
        let values = self.list(|parser| {
            let column = parser.ident()?;
            if parser.next != Token::Compare(Op::Eq) {
                return Err(parser.syntax());
            }
            parser.bump()?;
            Ok((column, parser.expr()?))
        })?;
        let filters = self.filters()?;
        Ok(Action::Update {
            table,
            values,
            filters,
        })
    }

    fn delete(&mut self) -> Result<Action> {
        self.expect_word("FROM")?;
        let table = self.ident()?;
        let filters = self.filters()?;
        Ok(Action::Delete { table, filters })
    }
}

trait View {
    fn schema(&mut self, table: &str) -> Result<&Schema>;
    fn get(&mut self, table: &str, key: i64) -> Result<Option<&[Value]>>;
    fn count_range(&mut self, table: &str, keys: RangeInclusive<i64>) -> Result<u64>;
    fn scan(
        &mut self,
        table: &str,
        keys: RangeInclusive<i64>,
        descending: bool,
        visit: impl FnMut(i64, &[Value]) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>>;
}

impl View for Transaction {
    fn schema(&mut self, table: &str) -> Result<&Schema> {
        Transaction::schema(self, table)
    }
    fn get(&mut self, table: &str, key: i64) -> Result<Option<&[Value]>> {
        Transaction::get(self, table, key)
    }
    fn count_range(&mut self, table: &str, keys: RangeInclusive<i64>) -> Result<u64> {
        Transaction::count_range(self, table, keys)
    }
    fn scan(
        &mut self,
        table: &str,
        keys: RangeInclusive<i64>,
        descending: bool,
        visit: impl FnMut(i64, &[Value]) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>> {
        Transaction::scan(self, table, keys, descending, visit)
    }
}

impl View for &Snapshot {
    fn schema(&mut self, table: &str) -> Result<&Schema> {
        Snapshot::schema(self, table)
    }
    fn get(&mut self, table: &str, key: i64) -> Result<Option<&[Value]>> {
        Snapshot::get(self, table, key)
    }
    fn count_range(&mut self, table: &str, keys: RangeInclusive<i64>) -> Result<u64> {
        Snapshot::count_range(self, table, keys)
    }
    fn scan(
        &mut self,
        table: &str,
        keys: RangeInclusive<i64>,
        descending: bool,
        visit: impl FnMut(i64, &[Value]) -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>> {
        Snapshot::scan(self, table, keys, descending, visit)
    }
}

fn column_index(schema: &Schema, column: &str) -> Result<usize> {
    match schema.column(column) {
        Err(Error::NoSuchColumn)
            if ["rowid", "_rowid_", "oid"]
                .iter()
                .any(|alias| column.eq_ignore_ascii_case(alias)) =>
        {
            Ok(schema.primary_key())
        }
        result => result,
    }
}

fn key_column(schema: &Schema, column: &str) -> Result<()> {
    if column_index(schema, column)? != schema.primary_key() {
        return Err(Error::Unsupported);
    }
    Ok(())
}

fn all_or_none(op: Op, ordering: Ordering) -> Option<(i64, i64)> {
    op.matches(ordering).then_some((i64::MIN, i64::MAX))
}

fn integer_bounds(op: Op, key: i64) -> Option<(i64, i64)> {
    Some(match op {
        Op::Eq => (key, key),
        Op::Ge => (key, i64::MAX),
        Op::Le => (i64::MIN, key),
        Op::Gt => (key.checked_add(1)?, i64::MAX),
        Op::Lt => (i64::MIN, key.checked_sub(1)?),
        Op::IsNotNull => (i64::MIN, i64::MAX),
        Op::IsNull | Op::Ne => return None,
    })
}

fn rowid_bounds(op: Op, value: &Value) -> Option<(i64, i64)> {
    if matches!(op, Op::IsNull | Op::IsNotNull) {
        return (op == Op::IsNotNull).then_some((i64::MIN, i64::MAX));
    }
    match value {
        Value::Null => None,
        Value::Integer(key) => integer_bounds(op, *key),
        Value::Text(text) => match numeric(text) {
            Some(number) => rowid_bounds(op, &number),
            None => all_or_none(op, Ordering::Less),
        },
        Value::Blob(_) => all_or_none(op, Ordering::Less),
        Value::Real(real) if real.is_nan() => None,
        Value::Real(real) if *real < i64::MIN as f64 => all_or_none(op, Ordering::Greater),
        Value::Real(real) if *real >= i64::MAX as f64 => all_or_none(op, Ordering::Less),
        // SQLite's direct rowid equality seek does not coerce this REAL boundary to INTEGER.
        Value::Real(real) if op == Op::Eq && *real == i64::MIN as f64 => None,
        Value::Real(real) => {
            let truncated = *real as i64;
            if truncated as f64 == *real {
                return integer_bounds(op, truncated);
            }
            let floor = if *real < 0.0 {
                truncated.checked_sub(1)?
            } else {
                truncated
            };
            match op {
                Op::Eq | Op::Ne | Op::IsNull | Op::IsNotNull => None,
                Op::Lt | Op::Le => Some((i64::MIN, floor)),
                Op::Gt | Op::Ge => Some((floor.checked_add(1)?, i64::MAX)),
            }
        }
    }
}

impl Op {
    fn matches(self, ordering: Ordering) -> bool {
        match self {
            Self::Eq => ordering.is_eq(),
            Self::Ne => ordering.is_ne(),
            Self::Lt => ordering.is_lt(),
            Self::Le => ordering.is_le(),
            Self::Gt => ordering.is_gt(),
            Self::Ge => ordering.is_ge(),
            Self::IsNull | Self::IsNotNull => false,
        }
    }
}

struct Filter<'a> {
    column: usize,
    op: Op,
    right: Cow<'a, Value>,
}

impl Filter<'_> {
    fn test(&self, left: &Value) -> bool {
        let left_null =
            matches!(left, Value::Null) || matches!(left, Value::Real(real) if real.is_nan());
        if matches!(self.op, Op::IsNull | Op::IsNotNull) {
            return left_null == (self.op == Op::IsNull);
        }
        if left_null {
            return false;
        }
        let right = self.right.as_ref();
        if matches!(right, Value::Null) || matches!(right, Value::Real(real) if real.is_nan()) {
            return false;
        }
        self.op.matches(compare(left, right))
    }
}

fn numeric_compare(integer: i64, real: f64) -> Ordering {
    if real < i64::MIN as f64 {
        return Ordering::Greater;
    }
    if real >= i64::MAX as f64 {
        return Ordering::Less;
    }
    let truncated = real as i64;
    integer.cmp(&truncated).then_with(|| {
        (truncated as f64)
            .partial_cmp(&real)
            .unwrap_or(Ordering::Equal)
    })
}

fn compare(left: &Value, right: &Value) -> Ordering {
    fn type_order(value: &Value) -> u8 {
        match value {
            Value::Null => 0,
            Value::Integer(_) | Value::Real(_) => 1,
            Value::Text(_) => 2,
            Value::Blob(_) => 3,
        }
    }
    match (left, right) {
        (Value::Integer(left), Value::Integer(right)) => left.cmp(right),
        (Value::Real(left), Value::Real(right)) => {
            left.partial_cmp(right).unwrap_or(Ordering::Equal)
        }
        (Value::Integer(left), Value::Real(right)) => numeric_compare(*left, *right),
        (Value::Real(left), Value::Integer(right)) => numeric_compare(*right, *left).reverse(),
        (Value::Text(left), Value::Text(right)) => left.as_bytes().cmp(right.as_bytes()),
        (Value::Blob(left), Value::Blob(right)) => left.cmp(right),
        (left, right) => type_order(left).cmp(&type_order(right)),
    }
}

fn comparison_value(affinity: Affinity, value: &Value) -> Cow<'_, Value> {
    if matches!(value, Value::Real(real) if real.is_nan()) {
        return Cow::Owned(Value::Null);
    }
    match (affinity, value) {
        (Affinity::Integer | Affinity::Real | Affinity::Numeric, Value::Text(text)) => {
            numeric(text).map_or(Cow::Borrowed(value), Cow::Owned)
        }
        (Affinity::Text, Value::Integer(_) | Value::Real(_)) => {
            Cow::Owned(affinity.apply(value.clone()))
        }
        _ => Cow::Borrowed(value),
    }
}

struct Selection<'a> {
    keys: RangeInclusive<i64>,
    descending: bool,
    offset: u64,
    limit: u64,
    count: bool,
    filters: Vec<Filter<'a>>,
}

fn projection(schema: &Schema, select: &Select) -> Result<Vec<usize>> {
    Ok(match &select.projection {
        Projection::All => (0..schema.columns().len()).collect(),
        Projection::Columns(columns) => columns
            .iter()
            .map(|column| column_index(schema, column))
            .collect::<Result<Vec<_>>>()?,
        Projection::Count => Vec::new(),
    })
}

fn column_names(schema: &Schema, columns: &[usize]) -> Vec<String> {
    if columns.is_empty() {
        vec!["COUNT(*)".to_string()]
    } else {
        columns
            .iter()
            .map(|&index| schema.columns()[index].name.clone())
            .collect()
    }
}

fn predicates<'a>(
    schema: &Schema,
    terms: &'a [Predicate],
    parameters: &'a [Value],
) -> Result<(RangeInclusive<i64>, Vec<Filter<'a>>)> {
    let mut empty = false;
    let mut start = i64::MIN;
    let mut end = i64::MAX;
    let mut filters = Vec::new();
    for filter in terms {
        let column = column_index(schema, &filter.column)?;
        let value = filter.value.value(parameters);
        if column != schema.primary_key() || filter.op == Op::Ne {
            filters.push(Filter {
                column,
                op: filter.op,
                right: comparison_value(schema.columns()[column].affinity, value),
            });
        } else if let Some((lower, upper)) = rowid_bounds(filter.op, value) {
            start = start.max(lower);
            end = end.min(upper);
        } else {
            empty = true;
        }
    }
    if empty {
        start = 1;
        end = 0;
    }
    Ok((start..=end, filters))
}

fn matches(filters: &[Filter<'_>], values: &[Value]) -> bool {
    filters
        .iter()
        .all(|filter| filter.test(&values[filter.column]))
}

fn plan<'a>(schema: &Schema, select: &'a Select, parameters: &'a [Value]) -> Result<Selection<'a>> {
    let (keys, filters) = predicates(schema, &select.filters, parameters)?;
    let descending = if let Some((column, descending)) = &select.order {
        key_column(schema, column)?;
        *descending
    } else {
        false
    };
    let limit = select
        .limit
        .as_ref()
        .map(|limit| integer_key(limit.value(parameters)).ok_or(Error::InvalidValue))
        .transpose()?
        .unwrap_or(-1);
    let offset = select
        .offset
        .as_ref()
        .map(|offset| integer_key(offset.value(parameters)).ok_or(Error::InvalidValue))
        .transpose()?
        .unwrap_or(0);
    let count = matches!(select.projection, Projection::Count);
    Ok(Selection {
        keys,
        descending,
        offset: offset.max(0) as u64,
        limit: if limit < 0 { u64::MAX } else { limit as u64 },
        count,
        filters,
    })
}

fn select(view: &mut impl View, select: &Select, parameters: &[Value]) -> Result<Output> {
    let schema = view.schema(&select.table)?;
    let columns = projection(schema, select)?;
    let names = column_names(schema, &columns);
    let selection = plan(schema, select, parameters)?;
    let mut rows = Vec::new();
    visit_selection(view, select, selection, &columns, |row| {
        rows.push(row.values().cloned().collect());
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(Output::Rows {
        columns: names,
        rows,
    })
}

fn visit_selection(
    view: &mut impl View,
    select: &Select,
    selection: Selection<'_>,
    columns: &[usize],
    mut visit: impl FnMut(QueryRow<'_>) -> Result<ControlFlow<()>>,
) -> Result<()> {
    let table = &select.table;
    let Selection {
        keys,
        descending,
        mut offset,
        mut limit,
        count,
        filters,
    } = selection;
    let empty = keys.is_empty();
    let start = *keys.start();
    let end = *keys.end();
    let matches = |values: &[Value]| matches(&filters, values);
    if limit != 0 && (!count || offset == 0) {
        if count {
            let mut total = 0;
            if !empty && start == end {
                total = u64::from(view.get(table, start)?.is_some_and(matches));
            } else if !empty && filters.is_empty() {
                total = view.count_range(table, keys)?;
            } else if !empty {
                let _ = view.scan(table, keys, descending, |_, values| {
                    total += u64::from(matches(values));
                    ControlFlow::Continue(())
                })?;
            }
            let value = Value::Integer(i64::try_from(total).map_err(|_| Error::Limit)?);
            let _ = visit(QueryRow {
                values: &[value],
                columns: &[0],
            })?;
        } else if !empty {
            let mut status = Ok(());
            let mut project = |_: i64, values: &[Value]| {
                if !matches(values) {
                    return ControlFlow::Continue(());
                }
                if offset != 0 {
                    offset -= 1;
                    return ControlFlow::Continue(());
                }
                limit -= 1;
                match visit(QueryRow { values, columns }) {
                    Ok(ControlFlow::Continue(())) if limit > 0 => ControlFlow::Continue(()),
                    Ok(_) => ControlFlow::Break(()),
                    Err(error) => {
                        status = Err(error);
                        ControlFlow::Break(())
                    }
                }
            };
            if start == end {
                if let Some(values) = view.get(table, start)? {
                    let _ = project(start, values);
                }
            } else {
                let _ = view.scan(table, keys, descending, project)?;
            }
            status?;
        }
    }
    Ok(())
}

fn project_record(
    record: Record<'_>,
    key: i64,
    schema: &Schema,
    columns: &[usize],
    row: &mut [Value],
) -> Result<()> {
    let mut columns_seen = 0;
    for (index, value) in record.values().enumerate() {
        let value = value?;
        let column = schema.columns().get(index).ok_or(Error::Corrupt)?;
        columns_seen = index + 1;
        let value = if index == schema.primary_key() {
            SqliteValue::Integer(key)
        } else if let (Affinity::Real, SqliteValue::Integer(value)) = (column.affinity, value) {
            SqliteValue::Real(value as f64)
        } else {
            value
        };
        for (output, &source) in row.iter_mut().zip(columns) {
            if source == index {
                *output = value.to_owned()?;
            }
        }
    }
    if columns_seen <= schema.primary_key() {
        return Err(Error::Corrupt);
    }
    Ok(())
}

fn sqlite_table<S: ReadAt, B: AsMut<[u8]>>(
    reader: &mut SqliteReader<S, B>,
    name: &str,
    record_buffer: &mut [u8],
) -> Result<(SqliteTable, Schema)> {
    let table = reader
        .find_table(name, record_buffer)?
        .ok_or(Error::NoSuchTable)?;
    let definition = Statement::prepare(&table.create_sql).map_err(|error| match error {
        Error::Syntax { .. } | Error::InvalidSchema => Error::Unsupported,
        other => other,
    })?;
    let Action::Create {
        schema,
        table: declared,
        ..
    } = definition.action
    else {
        return Err(Error::Corrupt);
    };
    if !declared.eq_ignore_ascii_case(name) {
        return Err(Error::Corrupt);
    }
    Ok((table, schema))
}

/// Import the rows and supported column declarations of one SQLite image table.
///
/// The destination must be a new native table. A single transaction publishes
/// it, so the table must fit the configured transaction and memory budgets.
/// A failed read or validation leaves the table unpublished. As with any
/// commit, an indeterminate storage failure requires reopening to reconcile it.
pub fn import_sqlite_table<S: ReadAt, B: AsMut<[u8]>, D: Storage>(
    reader: &mut SqliteReader<S, B>,
    source: &str,
    database: &mut Database<D>,
    destination: &str,
    record_buffer: &mut [u8],
) -> Result<Commit> {
    import_sqlite_tables(reader, &[(source, destination)], database, record_buffer)
}

/// Import `(source, destination)` tables from one SQLite image in one commit.
///
/// Destination names must be distinct and unused. All table definitions and
/// rows share the database's transaction budget. A failure before commit
/// leaves every destination unpublished. An empty list is a read-only commit.
/// An indeterminate commit requires reopening the database to reconcile it.
pub fn import_sqlite_tables<S: ReadAt, B: AsMut<[u8]>, D: Storage>(
    reader: &mut SqliteReader<S, B>,
    tables: &[(&str, &str)],
    database: &mut Database<D>,
    record_buffer: &mut [u8],
) -> Result<Commit> {
    let mut tx = database.begin();
    let mut budget = ImportBudget::new(database.config().max_transaction_bytes);
    for &(source, destination) in tables {
        let (table, schema) = sqlite_table(reader, source, record_buffer)?;
        let destination = table_name(destination)?;
        tx.create_table(&destination, schema.clone())?;
        budget.create_table(&destination, &schema)?;
        let columns: Vec<_> = (0..schema.columns().len()).collect();
        let _ = reader.scan(
            table.root_page,
            i64::MIN..=i64::MAX,
            false,
            record_buffer,
            |key, record| {
                let mut row = vec![Value::Null; columns.len()];
                project_record(record, key, &schema, &columns, &mut row)?;
                tx.insert(&destination, row)?;
                let stored = tx
                    .get(&destination, key)?
                    .expect("just inserted the imported key");
                budget.insert(&destination, key, stored)?;
                Ok(ControlFlow::<()>::Continue(()))
            },
        )?;
    }
    database.commit(tx)
}

impl Statement {
    pub fn prepare(sql: &str) -> Result<Self> {
        if sql.len() > 1024 * 1024 {
            return Err(Error::Limit);
        }
        let mut parser = Parser::new(sql)?;
        let action = if parser.word("CREATE")? {
            parser.create()?
        } else if parser.word("INSERT")? {
            parser.insert()?
        } else if parser.word("SELECT")? {
            parser.select()?
        } else if parser.word("UPDATE")? {
            parser.update()?
        } else if parser.word("DELETE")? {
            parser.delete()?
        } else {
            return Err(Error::Unsupported);
        };
        parser.mark(b';')?;
        if parser.next != Token::End {
            return Err(parser.syntax());
        }
        Ok(Self {
            action,
            parameters: parser.parameters,
        })
    }

    pub fn parameter_count(&self) -> usize {
        self.parameters
    }

    pub fn query(&self, mut snapshot: &Snapshot, parameters: &[Value]) -> Result<Output> {
        if parameters.len() != self.parameters {
            return Err(Error::Bindings);
        }
        match &self.action {
            Action::Select(statement) => select(&mut snapshot, statement, parameters),
            _ => Err(Error::Unsupported),
        }
    }

    /// Stream a SELECT without copying column names, text, blobs or result rows.
    /// Returning `Break` stops traversal. Callback errors are propagated immediately.
    pub fn query_each(
        &self,
        mut snapshot: &Snapshot,
        parameters: &[Value],
        visit: impl FnMut(QueryRow<'_>) -> Result<ControlFlow<()>>,
    ) -> Result<()> {
        if parameters.len() != self.parameters {
            return Err(Error::Bindings);
        }
        let Action::Select(select) = &self.action else {
            return Err(Error::Unsupported);
        };
        let schema = snapshot.schema(&select.table)?;
        let columns = projection(schema, select)?;
        let selection = plan(schema, select, parameters)?;
        visit_selection(&mut snapshot, select, selection, &columns, visit)
    }

    /// Execute a SELECT against a compatible rowid table in a SQLite image.
    /// Rows are streamed through `visit`; breaking the callback stops traversal.
    pub fn query_sqlite<S: ReadAt, B: AsMut<[u8]>>(
        &self,
        reader: &mut SqliteReader<S, B>,
        parameters: &[Value],
        record_buffer: &mut [u8],
        visit: impl FnMut(&[Value]) -> Result<ControlFlow<()>>,
    ) -> Result<Vec<String>> {
        if parameters.len() != self.parameters {
            return Err(Error::Bindings);
        }
        self.prepare_sqlite(reader, record_buffer)?
            .query(parameters, record_buffer, visit)
    }

    /// Resolve the SQLite catalog once before executing a statement repeatedly.
    pub fn prepare_sqlite<'statement, 'reader, S: ReadAt, B: AsMut<[u8]>>(
        &'statement self,
        reader: &'reader mut SqliteReader<S, B>,
        record_buffer: &mut [u8],
    ) -> Result<SqliteQuery<'statement, 'reader, S, B>> {
        let Action::Select(select) = &self.action else {
            return Err(Error::Unsupported);
        };
        let (table, schema) = sqlite_table(reader, &select.table, record_buffer)?;
        Ok(SqliteQuery {
            select,
            parameter_count: self.parameters,
            reader,
            root_page: table.root_page,
            schema,
        })
    }
}

impl<S: ReadAt, B: AsMut<[u8]>> SqliteQuery<'_, '_, S, B> {
    pub fn query(
        &mut self,
        parameters: &[Value],
        record_buffer: &mut [u8],
        mut visit: impl FnMut(&[Value]) -> Result<ControlFlow<()>>,
    ) -> Result<Vec<String>> {
        if parameters.len() != self.parameter_count {
            return Err(Error::Bindings);
        }
        let mut columns = projection(&self.schema, self.select)?;
        let names = column_names(&self.schema, &columns);
        let Selection {
            keys,
            descending,
            mut offset,
            mut limit,
            count,
            filters,
        } = plan(&self.schema, self.select, parameters)?;
        if limit == 0 || (count && offset != 0) {
            return Ok(names);
        }
        if count && filters.is_empty() {
            let mut total = 0i64;
            let _ = self
                .reader
                .scan_rowids(self.root_page, keys, descending, |_| {
                    total = total.checked_add(1).ok_or(Error::Limit)?;
                    Ok(ControlFlow::<()>::Continue(()))
                })?;
            let _ = visit(&[Value::Integer(total)])?;
        } else {
            let output_columns = columns.len();
            columns
                .try_reserve(filters.len())
                .map_err(|_| Error::OutOfMemory)?;
            columns.extend(filters.iter().map(|filter| filter.column));
            let mut row = Vec::new();
            row.try_reserve_exact(columns.len())
                .map_err(|_| Error::OutOfMemory)?;
            row.resize(columns.len(), Value::Null);
            let rowids_only = columns
                .iter()
                .all(|&column| column == self.schema.primary_key());
            let mut total = 0i64;
            let scan_row = |key, record: Option<Record<'_>>| {
                if let Some(record) = record {
                    row.fill(Value::Null);
                    project_record(record, key, &self.schema, &columns, &mut row)?;
                } else {
                    row.fill(Value::Integer(key));
                }
                let (output, observed) = row.split_at(output_columns);
                if !filters
                    .iter()
                    .zip(observed)
                    .all(|(filter, value)| filter.test(value))
                {
                    return Ok(ControlFlow::Continue(()));
                }
                if count {
                    total = total.checked_add(1).ok_or(Error::Limit)?;
                    return Ok(ControlFlow::Continue(()));
                }
                if offset != 0 {
                    offset -= 1;
                    return Ok(ControlFlow::Continue(()));
                }
                limit -= 1;
                let status = visit(output)?;
                if limit == 0 {
                    Ok(ControlFlow::Break(()))
                } else {
                    Ok(status)
                }
            };
            let _ = self.reader.scan_impl(
                self.root_page,
                keys,
                descending,
                (!rowids_only).then_some(record_buffer),
                scan_row,
            )?;
            if count {
                let _ = visit(&[Value::Integer(total)])?;
            }
        }
        Ok(names)
    }
}

impl Statement {
    pub fn execute(&self, tx: &mut Transaction, parameters: &[Value]) -> Result<Output> {
        if parameters.len() != self.parameters {
            return Err(Error::Bindings);
        }
        let changed = match &self.action {
            Action::Select(statement) => return select(tx, statement, parameters),
            Action::Create {
                table,
                schema,
                conditional,
            } => {
                match tx.create_table(table, schema.clone()) {
                    Err(Error::AlreadyExists) if *conditional => {}
                    result => result?,
                }
                0
            }
            Action::Insert {
                table,
                columns,
                values,
                replace,
            } => {
                let schema = tx.schema(table)?;
                let width = schema.columns().len();
                let indexes = columns
                    .as_ref()
                    .map(|columns| {
                        let mut bound = [false; MAX_COLUMNS];
                        columns
                            .iter()
                            .map(|column| {
                                let index = column_index(schema, column)?;
                                if core::mem::replace(&mut bound[index], true) {
                                    return Err(Error::InvalidSchema);
                                }
                                Ok(index)
                            })
                            .collect::<Result<Vec<_>>>()
                    })
                    .transpose()?;
                let bind = |values: &[Expr]| {
                    if let Some(indexes) = &indexes {
                        if indexes.len() != values.len() {
                            return Err(Error::InvalidValue);
                        }
                        let mut row = vec![Value::Null; width];
                        for (&index, value) in indexes.iter().zip(values) {
                            row[index] = value.value(parameters).clone();
                        }
                        Ok(row)
                    } else if values.len() == width {
                        Ok(values
                            .iter()
                            .map(|value| value.value(parameters).clone())
                            .collect())
                    } else {
                        Err(Error::InvalidValue)
                    }
                };
                if let [values] = values.as_slice() {
                    let row = bind(values)?;
                    if *replace {
                        tx.replace(table, row)?;
                    } else {
                        tx.insert(table, row)?;
                    }
                    1
                } else {
                    let rows = values
                        .iter()
                        .map(|values| bind(values))
                        .collect::<Result<_>>()?;
                    tx.put_many(table, rows, *replace)?
                }
            }
            Action::Update {
                table,
                values,
                filters,
            } => {
                let schema = tx.schema(table)?;
                let (keys, filters) = predicates(schema, filters, parameters)?;
                let assignments: Vec<_> = values
                    .iter()
                    .map(|(column, value)| {
                        let index = column_index(schema, column)?;
                        if index == schema.primary_key() {
                            return Err(Error::Unsupported);
                        }
                        Ok((index, value.value(parameters)))
                    })
                    .collect::<Result<_>>()?;
                tx.modify(
                    table,
                    keys,
                    |row| matches(&filters, row),
                    Some(&assignments),
                )?
            }
            Action::Delete { table, filters } => {
                let (keys, filters) = predicates(tx.schema(table)?, filters, parameters)?;
                tx.modify(table, keys, |row| matches(&filters, row), None)?
            }
        };
        Ok(Output::Changed(changed))
    }
}
