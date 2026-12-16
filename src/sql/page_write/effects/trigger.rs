use super::*;
use ddl::ident;

mod expression;
use expression::{Condition, Inputs, Scope, Source};

#[derive(Clone, Copy, PartialEq)]
enum Operation {
    Insert,
    Delete,
    Update,
}

struct Abort {
    message: Value,
    filter: Option<Condition>,
}

impl Abort {
    fn parse(p: &mut Parser<'_>, scope: Scope<'_>) -> Result<Self> {
        p.expect_word("SELECT")?;
        let case = p.word("CASE")?;
        let mut filter = None;
        if case {
            p.expect_word("WHEN")?;
            filter = Some(Condition::parse(p, scope)?);
            p.expect_word("THEN")?;
        }
        p.expect_word("RAISE")?;
        p.expect_mark(b'(')?;
        p.expect_word("ABORT")?;
        p.expect_mark(b',')?;
        let Token::Literal(message @ Value::Text(_)) = p.bump()? else {
            return Err(Error::Unsupported);
        };
        p.expect_mark(b')')?;
        if case {
            if p.word("ELSE")? {
                p.expect_word("NULL")?;
            }
            p.expect_word("END")?;
        } else if p.word("WHERE")? {
            filter = Some(Condition::parse(p, scope)?);
        }
        Ok(Self { message, filter })
    }
}

struct Assignment {
    column: usize,
    name: String,
    source: Source,
}

enum Write {
    Insert(Vec<(usize, Source)>),
    Update {
        set: Vec<Assignment>,
        assigned: Vec<usize>,
    },
    Delete,
}

struct Step {
    target: String,
    write: Write,
    filter: Option<Condition>,
}

impl Step {
    fn parse(
        p: &mut Parser<'_>,
        tables: &BTreeMap<String, Table>,
        scope: Scope<'_>,
    ) -> Result<Self> {
        let op = if p.word("INSERT")? {
            p.expect_word("INTO")?;
            Operation::Insert
        } else if p.word("UPDATE")? {
            Operation::Update
        } else if p.word("DELETE")? {
            p.expect_word("FROM")?;
            Operation::Delete
        } else {
            return Err(Error::Unsupported);
        };
        let target = p.ident()?.to_ascii_lowercase();
        let dest = tables
            .get(table_name(&target)?.as_ref())
            .ok_or(Error::Unsupported)?;
        let row_scope = Scope {
            target: Some((&target, dest)),
            ..scope
        };
        let write = match op {
            Operation::Insert => {
                let columns = if p.mark(b'(')? {
                    let columns =
                        p.list(|p| dest.writable(column_index(&dest.schema, &p.ident()?)?))?;
                    p.expect_mark(b')')?;
                    columns
                } else {
                    dest.input_columns()
                };
                p.expect_word("VALUES")?;
                p.expect_mark(b'(')?;
                let sources = p.list(|p| Source::parse(p, scope))?;
                p.expect_mark(b')')?;
                if sources.len() != columns.len()
                    || columns.iter().collect::<BTreeSet<_>>().len() != columns.len()
                {
                    return Err(Error::Unsupported);
                }
                Write::Insert(columns.into_iter().zip(sources).collect())
            }
            Operation::Update => {
                p.expect_word("SET")?;
                let mut assigned = Vec::new();
                let set = p.list(|p| {
                    let name = p.ident()?;
                    let column = dest.writable(column_index(&dest.schema, &name)?)?;
                    // SET rowid and SET id may address the same key but only the
                    // latter fires UPDATE OF id. Keep the spelling across reloads.
                    if dest.schema.columns()[column]
                        .name
                        .eq_ignore_ascii_case(&name)
                    {
                        assigned.push(column);
                    }
                    if p.bump()? != Token::Compare(Op::Eq) {
                        return Err(Error::Unsupported);
                    }
                    Ok(Assignment {
                        column,
                        name,
                        source: Source::parse(p, row_scope)?,
                    })
                })?;
                Write::Update { set, assigned }
            }
            Operation::Delete => Write::Delete,
        };
        let filter = if op != Operation::Insert && p.word("WHERE")? {
            Some(Condition::parse(p, row_scope)?)
        } else {
            None
        };
        Ok(Self {
            target,
            write,
            filter,
        })
    }

    fn append_sql(&self, sql: &mut String, owner: &Table, dest: &Table) -> Result<()> {
        let target = ident(&self.target);
        match &self.write {
            Write::Insert(values) => {
                let mut names = Vec::new();
                let mut sources = Vec::new();
                for (i, source) in values {
                    names.push(ident(&dest.schema.columns()[*i].name));
                    sources.push(source.sql(owner, dest)?);
                }
                sql.push_str(&format!(
                    " INSERT INTO {target}({}) VALUES({})",
                    names.join(","),
                    sources.join(",")
                ));
            }
            Write::Update { set, .. } => {
                sql.push_str(&format!(" UPDATE {target} SET "));
                for (i, item) in set.iter().enumerate() {
                    if i != 0 {
                        sql.push(',');
                    }
                    sql.push_str(&ident(&item.name));
                    sql.push('=');
                    sql.push_str(&item.source.sql(owner, dest)?);
                }
            }
            Write::Delete => sql.push_str(&format!(" DELETE FROM {target}")),
        }
        if let Some(filter) = &self.filter {
            sql.push_str(" WHERE ");
            filter.append_sql(sql, owner, dest)?;
        }
        sql.push(';');
        Ok(())
    }

    fn execute(
        &self,
        inputs: Inputs<'_>,
        pager: &mut Pager<impl ReadAt>,
        scratch: &mut [u8],
        refs: &mut References,
    ) -> Result<()> {
        let target = &refs.catalog.tables[&self.target];
        let matches = |row: &[Value]| match &self.filter {
            Some(filter) => filter.test(Inputs { row, ..inputs }),
            None => Ok(true),
        };
        match &self.write {
            Write::Insert(values) => {
                let mut row = target.empty_row();
                for (i, source) in values {
                    row[*i] = source.value(inputs)?.clone();
                }
                target.insert(pager, row, refs.trigger_plan, scratch, refs)?;
                refs.flush(pager, scratch)
            }
            Write::Update { set, assigned } => {
                target.change_rows(
                    pager,
                    scratch,
                    refs,
                    assigned,
                    RowSelection::Matching(&matches),
                    |row| {
                        let mut updated = row.to_vec();
                        for item in set {
                            updated[item.column] =
                                item.source.value(Inputs { row, ..inputs })?.clone();
                        }
                        Ok(Some(updated))
                    },
                )?;
                Ok(())
            }
            Write::Delete => {
                target.change_rows(
                    pager,
                    scratch,
                    refs,
                    &[],
                    RowSelection::Matching(&matches),
                    |_| Ok(None),
                )?;
                Ok(())
            }
        }
    }
}

enum Body {
    Before(Vec<Abort>),
    After(Vec<Step>),
}

pub(in super::super) struct Trigger {
    operation: Operation,
    columns: Vec<usize>,
    when: Option<Condition>,
    body: Body,
}

impl Trigger {
    pub(in super::super) fn parse(
        tables: &BTreeMap<String, Table>,
        owner: &str,
        name: &str,
        sql: &str,
    ) -> Result<Self> {
        if sql.len() > MAX_SQL_BYTES {
            return Err(Error::Limit);
        }
        let mut p = Parser::new(sql)?;
        p.expect_word("CREATE")?;
        p.expect_word("TRIGGER")?;
        if !p.ident()?.eq_ignore_ascii_case(name) {
            return Err(Error::Corrupt);
        }
        let before = p.word("BEFORE")?;
        if !before {
            p.expect_word("AFTER")?;
        }
        let operation = if p.word("INSERT")? {
            Operation::Insert
        } else if p.word("UPDATE")? {
            Operation::Update
        } else {
            p.expect_word("DELETE")?;
            Operation::Delete
        };
        let table = tables.get(owner).ok_or(Error::Unsupported)?;
        let columns = if operation == Operation::Update && p.word("OF")? {
            table.columns(&p.list(Parser::ident)?)?
        } else {
            Vec::new()
        };
        p.expect_word("ON")?;
        if !p.ident()?.eq_ignore_ascii_case(owner) {
            return Err(Error::Corrupt);
        }
        if p.word("FOR")? {
            p.expect_word("EACH")?;
            p.expect_word("ROW")?;
        }
        let scope = Scope {
            owner: table,
            operation,
            target: None,
        };
        let when = if p.word("WHEN")? {
            Some(Condition::parse(&mut p, scope)?)
        } else {
            None
        };
        p.expect_word("BEGIN")?;
        let mut body = if before {
            Body::Before(Vec::new())
        } else {
            Body::After(Vec::new())
        };
        loop {
            match &mut body {
                Body::Before(guards) => guards.push(Abort::parse(&mut p, scope)?),
                Body::After(steps) => steps.push(Step::parse(&mut p, tables, scope)?),
            }
            p.expect_mark(b';')?;
            if p.word("END")? {
                break;
            }
        }
        finish(p)?;
        Ok(Self {
            operation,
            columns,
            when,
            body,
        })
    }

    pub(in super::super) fn to_sql(
        &self,
        tables: &BTreeMap<String, Table>,
        name: &str,
        owner: &str,
    ) -> Result<String> {
        let operation = match self.operation {
            Operation::Insert => "INSERT",
            Operation::Update => "UPDATE",
            Operation::Delete => "DELETE",
        };
        let table = &tables[&owner.to_ascii_lowercase()];
        let timing = match self.body {
            Body::Before(_) => "BEFORE",
            Body::After(_) => "AFTER",
        };
        let mut sql = format!("CREATE TRIGGER {} {timing} {operation}", ident(name));
        if !self.columns.is_empty() {
            let names: Vec<_> = self
                .columns
                .iter()
                .map(|&i| ident(&table.schema.columns()[i].name))
                .collect();
            sql.push_str(" OF ");
            sql.push_str(&names.join(","));
        }
        sql.push_str(&format!(" ON {}", ident(owner)));
        if let Some(when) = &self.when {
            sql.push_str(" WHEN ");
            when.append_sql(&mut sql, table, table)?;
        }
        sql.push_str(" BEGIN");
        match &self.body {
            Body::Before(guards) => {
                for guard in guards {
                    sql.push_str(&format!(
                        " SELECT RAISE(ABORT,{})",
                        ddl::literal(&guard.message)?
                    ));
                    if let Some(filter) = &guard.filter {
                        sql.push_str(" WHERE ");
                        filter.append_sql(&mut sql, table, table)?;
                    }
                    sql.push(';');
                }
            }
            Body::After(steps) => {
                for step in steps {
                    step.append_sql(&mut sql, table, &tables[&step.target])?;
                }
            }
        }
        sql.push_str(" END");
        if sql.len() > MAX_SQL_BYTES {
            return Err(Error::Limit);
        }
        Ok(sql)
    }

    pub(super) fn writes(&self, name: &str) -> bool {
        matches!(&self.body, Body::After(steps) if steps.iter().any(|step| step.target.eq_ignore_ascii_case(name)))
    }

    fn applies(&self, inputs: Inputs<'_>, assigned: &[usize]) -> bool {
        let operation = match (inputs.old, inputs.new) {
            (None, Some(_)) => Operation::Insert,
            (Some(_), None) => Operation::Delete,
            (Some(_), Some(_)) => Operation::Update,
            _ => return false,
        };
        operation == self.operation
            && (self.columns.is_empty() || self.columns.iter().any(|i| assigned.contains(i)))
    }

    pub(in super::super) fn before(
        &self,
        old: Option<&[Value]>,
        new: Option<&[Value]>,
        assigned: &[usize],
    ) -> Result<bool> {
        let inputs = Inputs { old, new, row: &[] };
        if !self.applies(inputs, assigned) {
            return Ok(false);
        }
        let Body::Before(guards) = &self.body else {
            return Ok(true);
        };
        if let Some(when) = &self.when
            && !when.test(inputs)?
        {
            return Ok(false);
        }
        for guard in guards {
            if let Some(filter) = &guard.filter
                && !filter.test(inputs)?
            {
                continue;
            }
            return Err(Error::Constraint);
        }
        Ok(false)
    }

    pub(super) fn fire(
        &self,
        event: &Event,
        pager: &mut Pager<impl ReadAt>,
        scratch: &mut [u8],
        refs: &mut References,
    ) -> Result<()> {
        let Body::After(steps) = &self.body else {
            return Ok(());
        };
        let inputs = Inputs {
            old: event.old.as_deref(),
            new: event.new.as_deref(),
            row: &[],
        };
        if !self.applies(inputs, &event.assigned) {
            return Ok(());
        }
        if let Some(when) = &self.when
            && !when.test(inputs)?
        {
            return Ok(());
        }
        for step in steps {
            step.execute(inputs, pager, scratch, refs)?;
        }
        Ok(())
    }
}
