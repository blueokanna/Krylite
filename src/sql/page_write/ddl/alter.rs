use super::*;
use core::ops::Range;

pub(super) fn is_column_change(p: &Parser<'_>) -> Result<bool> {
    Ok(p.is_word("DROP")
        || p.is_word("RENAME") && !Parser::new(&p.source[p.cursor..])?.is_word("TO"))
}

impl Catalog {
    pub(super) fn alter_column(
        &self,
        pager: &mut Pager<impl ReadAt>,
        scratch: &mut [u8],
        entries: Vec<Entry>,
        name: &str,
        mut p: Parser<'_>,
    ) -> Result<()> {
        let rename = p.word("RENAME")?;
        if !rename {
            p.expect_word("DROP")?;
        }
        p.word("COLUMN")?;
        let old = p.ident()?;
        let new = if rename {
            p.expect_word("TO")?;
            Some(p.ident()?)
        } else {
            None
        };
        finish(p)?;
        let table = self
            .tables
            .get(table_name(name)?.as_ref())
            .ok_or(Error::NoSuchTable)?;
        let columns = &table.schema.columns()[..table.stored];
        let column = columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(&old))
            .ok_or(Error::NoSuchColumn)?;
        if let Some(new) = &new {
            if !crate::model::valid_name(new) {
                return Err(Error::InvalidSchema);
            }
            if columns
                .iter()
                .enumerate()
                .any(|(i, c)| i != column && c.name.eq_ignore_ascii_case(new))
            {
                return Err(Error::AlreadyExists);
            }
        } else if table.stored == 1
            || table.rules.layout.primary.iter().any(|&(i, _)| i == column)
            || table.indexes.iter().any(|i| i.depends_on(column, &old))
        {
            return Err(Error::Unsupported);
        }

        let mut change = ColumnChange {
            table: name,
            old: &old,
            new: new.as_deref(),
            spans: Vec::new(),
        };
        let mut updated = Vec::new();
        for mut entry in entries {
            if let Some(sql) = change.rewrite(&entry)? {
                if entry.kind == "table" {
                    declaration(&sql, &entry.name)?;
                }
                entry.sql = Some(sql);
                updated.push(entry);
            }
        }
        if !updated.iter().any(|entry| entry.root == table.root) {
            return Err(Error::Corrupt);
        }
        if !rename {
            table.remove_field(pager, scratch, column)?;
        }
        for entry in updated {
            entry.store(pager, true, scratch.len())?;
        }
        pager.bump_schema_cookie()
    }
}

// Catalog::read has bound the supported declarations. Record only identifier
// spans in the correct table's scope, leaving the rest of the SQL byte-for-byte.
struct ColumnChange<'a> {
    table: &'a str,
    old: &'a str,
    new: Option<&'a str>,
    spans: Vec<Range<usize>>,
}

impl ColumnChange<'_> {
    fn rewrite(&mut self, entry: &Entry) -> Result<Option<String>> {
        self.spans.clear();
        let local = entry.owner.eq_ignore_ascii_case(self.table);
        if entry.kind == "view" {
            return Err(Error::Unsupported);
        }
        if entry.kind == "index" && (!local || entry.sql.is_none() || self.new.is_none()) {
            return Ok(None);
        }
        let sql = entry.sql.as_deref().ok_or(Error::Corrupt)?;
        let mut p = Parser::new(sql)?;
        p.expect_word("CREATE")?;
        p.word("UNIQUE")?;
        p.expect_word(&entry.kind)?;
        if p.word("IF")? {
            p.expect_word("NOT")?;
            p.expect_word("EXISTS")?;
        }
        p.ident()?;
        match entry.kind.as_str() {
            "table" => self.table_parts(&mut p, local)?,
            "index" => self.index(&mut p)?,
            "trigger" => self.trigger(&mut p, local)?,
            _ => return Err(Error::Unsupported),
        }
        if self.spans.is_empty() {
            return Ok(None);
        }
        let replacement = self.new.map(ident).unwrap_or_default();
        let mut output = String::new();
        let mut start = 0;
        for span in &self.spans {
            output.push_str(&sql[start..span.start]);
            output.push_str(&replacement);
            // A bare column can directly precede a double-quoted type. Keep
            // the two quotes from becoming an escaped quote in the new name.
            if self.new.is_some() && sql[span.end..].starts_with('"') {
                output.push(' ');
            }
            if output.len() > MAX_SQL_BYTES {
                return Err(Error::Limit);
            }
            start = span.end;
        }
        output.push_str(&sql[start..]);
        if output.len() > MAX_SQL_BYTES {
            return Err(Error::Limit);
        }
        Ok(Some(output))
    }

    fn reference(&mut self, name: &str, span: Range<usize>, local: bool) -> Result<()> {
        if local && name.eq_ignore_ascii_case(self.old) {
            if self.new.is_none() {
                return Err(Error::Unsupported);
            }
            self.spans.push(span);
        } else if local && self.new.is_some_and(|new| name.eq_ignore_ascii_case(new)) {
            // A rename must not capture an existing reference to a hidden rowid.
            return Err(Error::Unsupported);
        }
        Ok(())
    }

    fn column(&mut self, p: &mut Parser<'_>, local: bool) -> Result<()> {
        let span = p.offset..p.cursor;
        self.reference(&p.ident()?, span, local)
    }

    fn columns(&mut self, p: &mut Parser<'_>, local: bool) -> Result<()> {
        p.list(|p| self.column(p, local))?;
        Ok(())
    }

    fn predicate(&mut self, p: &mut Parser<'_>, local: bool) -> Result<()> {
        let span = p.offset..p.cursor;
        self.reference(&p.predicate()?.column, span, local)
    }

    fn key_term(&mut self, p: &mut Parser<'_>, local: bool, index: bool) -> Result<()> {
        let span = p.offset..p.cursor;
        let name = p.ident()?;
        if index && p.mark(b'(')? {
            self.column(p, local)?;
            p.expect_mark(b')')?;
        } else {
            self.reference(&name, span, local)?;
        }
        if p.word("COLLATE")? {
            p.expect_word("BINARY")?;
        }
        p.descending()?;
        Ok(())
    }

    fn index(&mut self, p: &mut Parser<'_>) -> Result<()> {
        p.expect_word("ON")?;
        p.ident()?;
        p.expect_mark(b'(')?;
        p.list(|p| self.key_term(p, true, true))?;
        p.expect_mark(b')')?;
        if p.word("WHERE")? {
            loop {
                self.predicate(p, true)?;
                if !p.word("AND")? {
                    break;
                }
            }
        }
        Ok(())
    }

    fn table_parts(&mut self, p: &mut Parser<'_>, local: bool) -> Result<()> {
        p.expect_mark(b'(')?;
        let mut comma = None;
        loop {
            let start = p.offset;
            if p.word("CONSTRAINT")? {
                p.ident()?;
            }
            let mut remove = false;
            if p.is_word("PRIMARY") || p.is_word("UNIQUE") {
                if p.word("PRIMARY")? {
                    p.expect_word("KEY")?;
                } else {
                    p.expect_word("UNIQUE")?;
                }
                p.expect_mark(b'(')?;
                p.list(|p| self.key_term(p, local, false))?;
                p.expect_mark(b')')?;
            } else if p.word("FOREIGN")? {
                p.expect_word("KEY")?;
                p.expect_mark(b'(')?;
                self.columns(p, local)?;
                p.expect_mark(b')')?;
            } else if !p.is_word("CHECK") {
                let span = p.offset..p.cursor;
                let name = p.ident()?;
                remove = local && self.new.is_none() && name.eq_ignore_ascii_case(self.old);
                if !remove {
                    self.reference(&name, span, local)?;
                }
                p.declared_type(true)?;
            }
            // Inline constraints disappear with their own column. Table constraints
            // and references in other declarations must still bind afterwards.
            while !matches!(p.next, Token::Mark(b',' | b')')) {
                if p.word("REFERENCES")? {
                    let parent = p.ident()?.eq_ignore_ascii_case(self.table);
                    if p.mark(b'(')? {
                        self.columns(p, parent && !remove)?;
                        p.expect_mark(b')')?;
                    }
                } else if p.word("CHECK")? {
                    p.expect_mark(b'(')?;
                    self.predicate(p, local && !remove)?;
                    p.expect_mark(b')')?;
                } else if p.word("AS")? {
                    for input in generated::Expression::parse(p)?.inputs {
                        self.reference(&input.name, input.span, local && !remove)?;
                    }
                } else if p.mark(b'(')? {
                    p.expr()?;
                    p.expect_mark(b')')?;
                } else if p.bump()? == Token::End {
                    return Err(Error::Unsupported);
                }
            }
            if remove {
                self.spans.push(if p.next == Token::Mark(b',') {
                    start..p.cursor
                } else {
                    comma.ok_or(Error::Unsupported)?..p.offset
                });
            }
            comma = Some(p.offset);
            if !p.mark(b',')? {
                return p.expect_mark(b')');
            }
        }
    }

    fn source(&mut self, p: &mut Parser<'_>, owner: bool, target: Option<&str>) -> Result<()> {
        if matches!(p.next, Token::Literal(_)) || p.is_word("NULL") {
            p.expr()?;
            return Ok(());
        }
        let span = p.offset..p.cursor;
        let name = p.ident()?;
        if !p.mark(b'.')? {
            let target = target.ok_or(Error::Unsupported)?;
            return self.reference(&name, span, target.eq_ignore_ascii_case(self.table));
        }
        let row = name.eq_ignore_ascii_case("OLD") || name.eq_ignore_ascii_case("NEW");
        let dest = target.is_some_and(|t| t.eq_ignore_ascii_case(&name));
        match (row, dest) {
            (true, false) => self.column(p, owner),
            (false, true) => self.column(p, name.eq_ignore_ascii_case(self.table)),
            _ => Err(Error::Unsupported),
        }
    }

    fn conditions(&mut self, p: &mut Parser<'_>, owner: bool, target: Option<&str>) -> Result<()> {
        // The trigger parser has checked grouping and precedence. Only the two
        // operands of each comparison need a scope here.
        loop {
            while p.mark(b'(')? {}
            self.source(p, owner, target)?;
            if p.word("IS")? {
                p.word("NOT")?;
            } else if !matches!(p.bump()?, Token::Compare(_)) {
                return Err(Error::Unsupported);
            }
            self.source(p, owner, target)?;
            while p.mark(b')')? {}
            if !p.word("AND")? && !p.word("OR")? {
                return Ok(());
            }
        }
    }

    fn guard(&mut self, p: &mut Parser<'_>, owner: bool) -> Result<()> {
        p.expect_word("SELECT")?;
        let case = p.word("CASE")?;
        if case {
            p.expect_word("WHEN")?;
            self.conditions(p, owner, None)?;
            p.expect_word("THEN")?;
        }
        p.expect_word("RAISE")?;
        p.expect_mark(b'(')?;
        p.expect_word("ABORT")?;
        p.expect_mark(b',')?;
        p.expr()?;
        p.expect_mark(b')')?;
        if case {
            if p.word("ELSE")? {
                p.expect_word("NULL")?;
            }
            p.expect_word("END")?;
        } else if p.word("WHERE")? {
            self.conditions(p, owner, None)?;
        }
        Ok(())
    }

    fn trigger(&mut self, p: &mut Parser<'_>, owner: bool) -> Result<()> {
        let before = p.word("BEFORE")?;
        if !before {
            p.expect_word("AFTER")?;
        }
        if p.word("UPDATE")? {
            if p.word("OF")? {
                self.columns(p, owner)?;
            }
        } else if !p.word("INSERT")? {
            p.expect_word("DELETE")?;
        }
        p.expect_word("ON")?;
        p.ident()?;
        if p.word("FOR")? {
            p.expect_word("EACH")?;
            p.expect_word("ROW")?;
        }
        if p.word("WHEN")? {
            self.conditions(p, owner, None)?;
        }
        p.expect_word("BEGIN")?;
        while !p.word("END")? {
            if before {
                self.guard(p, owner)?;
            } else if p.word("INSERT")? {
                p.expect_word("INTO")?;
                let target = p.ident()?.eq_ignore_ascii_case(self.table);
                if p.mark(b'(')? {
                    self.columns(p, target)?;
                    p.expect_mark(b')')?;
                } else if target && self.new.is_none() {
                    return Err(Error::Unsupported);
                }
                p.expect_word("VALUES")?;
                p.expect_mark(b'(')?;
                p.list(|p| self.source(p, owner, None))?;
                p.expect_mark(b')')?;
            } else {
                let update = p.word("UPDATE")?;
                if !update {
                    p.expect_word("DELETE")?;
                    p.expect_word("FROM")?;
                }
                let target = p.ident()?;
                if update {
                    p.expect_word("SET")?;
                    p.list(|p| {
                        self.column(p, target.eq_ignore_ascii_case(self.table))?;
                        if p.bump()? != Token::Compare(Op::Eq) {
                            return Err(Error::Unsupported);
                        }
                        self.source(p, owner, Some(&target))
                    })?;
                }
                if p.word("WHERE")? {
                    self.conditions(p, owner, Some(&target))?;
                }
            }
            p.expect_mark(b';')?;
        }
        Ok(())
    }
}
