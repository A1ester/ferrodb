//! Column, table and referential constraints. Parse the complete statement
//! before opening its write transaction, including all VALUES expressions.
use super::super::catalog::{Column, ForeignKey, Kind, Scalar};
use super::super::{expr, lexer::Token, parser::Statement};
use super::{Action, Command, Spec};
use anyhow::{bail, ensure, Context, Result};

struct Parser<'a>(&'a [Token]);

pub(in crate::sql) fn parse(input: Vec<Token>) -> Result<Statement> {
    let mut p = Parser(&input);
    let action = if p.word("CREATE") {
        if p.word("UNIQUE") {
            p.expect("INDEX")?;
            let name = p.ident()?;
            p.expect("ON")?;
            Action::Unique(name, p.ident()?, p.names()?)
        } else {
            p.expect("TABLE")?;
            let table = p.ident()?;
            p.need(Token::Left)?;
            let mut spec = Spec::default();
            let mut primary = None;
            loop {
                p.constraint_name()?;
                if p.word("UNIQUE") {
                    spec.unique.push(p.names()?);
                } else if p.word("CHECK") {
                    spec.checks.push(p.parens()?.to_vec());
                } else if p.word("PRIMARY") {
                    p.expect("KEY")?;
                    let key = p.names()?;
                    ensure!(
                        key.len() == 1 && primary.is_none(),
                        "only one INT PRIMARY KEY is supported"
                    );
                    primary = key.into_iter().next();
                } else if p.word("FOREIGN") {
                    p.expect("KEY")?;
                    let columns = p.names()?;
                    p.expect("REFERENCES")?;
                    spec.foreign.push(p.references(columns)?);
                } else {
                    p.column(&mut spec)?;
                }
                if !p.take(&Token::Comma) {
                    break;
                }
            }
            p.need(Token::Right)?;
            if let Some(name) = primary {
                let col = spec
                    .columns
                    .iter_mut()
                    .find(|c| c.name.eq_ignore_ascii_case(&name))
                    .context("unknown PRIMARY KEY column")?;
                ensure!(!col.primary, "duplicate PRIMARY KEY");
                col.primary = true;
                col.not_null = true;
            }
            Action::Create(table, spec)
        }
    } else if p.word("ALTER") {
        p.expect("TABLE")?;
        let table = p.ident()?;
        if p.word("ADD") {
            p.word("COLUMN");
            let mut spec = Spec::default();
            p.column(&mut spec)?;
            ensure!(!spec.columns[0].primary, "cannot add another PRIMARY KEY");
            Action::Add(table, spec)
        } else if p.word("DROP") {
            p.word("COLUMN");
            Action::Drop(table, p.ident()?)
        } else {
            p.expect("RENAME")?;
            if p.word("TO") {
                Action::Rename(table, None, p.ident()?)
            } else {
                p.word("COLUMN");
                let old = p.ident()?;
                p.expect("TO")?;
                Action::Rename(table, Some(old), p.ident()?)
            }
        }
    } else {
        p.expect("INSERT")?;
        p.expect("INTO")?;
        let table = p.ident()?;
        let columns = if p.0.first() == Some(&Token::Left) {
            Some(p.names()?)
        } else {
            None
        };
        let mut rows = Vec::new();
        if columns.is_none() && p.word("DEFAULT") {
            p.expect("VALUES")?;
            Action::Insert(table, Some(vec![]), vec![vec![]])
        } else {
            p.expect("VALUES")?;
            loop {
                let mut parts = Parser(p.parens()?);
                let mut row = vec![];
                loop {
                    let mut len = 0;
                    while let Some(token) = parts.0.get(len) {
                        if token == &Token::Comma {
                            break;
                        }
                        if token == &Token::Left {
                            let mut nested = Parser(&parts.0[len..]);
                            len += nested.parens()?.len() + 2;
                        } else {
                            len += 1;
                        }
                    }
                    ensure!(len > 0, "missing VALUES expression");
                    let tokens = &parts.0[..len];
                    row.push(
                        if matches!(tokens,[Token::Word(w)] if w.eq_ignore_ascii_case("DEFAULT")) {
                            None
                        } else {
                            Some(expr::constant(tokens)?)
                        },
                    );
                    parts.0 = &parts.0[len..];
                    if !parts.take(&Token::Comma) {
                        break;
                    }
                }
                rows.push(row);
                if !p.take(&Token::Comma) {
                    break;
                }
            }
            Action::Insert(table, columns, rows)
        }
    };
    ensure!(p.0.is_empty(), "unexpected token after statement");
    Ok(Statement::Ddl(Box::new(Command(action))))
}

impl<'a> Parser<'a> {
    fn take(&mut self, wanted: &Token) -> bool {
        if self.0.first() == Some(wanted) {
            self.0 = &self.0[1..];
            true
        } else {
            false
        }
    }
    fn need(&mut self, t: Token) -> Result<()> {
        ensure!(self.take(&t), "expected {t:?}");
        Ok(())
    }
    fn word(&mut self, word: &str) -> bool {
        if matches!(self.0.first(),Some(Token::Word(w)) if w.eq_ignore_ascii_case(word)) {
            self.0 = &self.0[1..];
            true
        } else {
            false
        }
    }
    fn expect(&mut self, w: &str) -> Result<()> {
        ensure!(self.word(w), "expected {w}");
        Ok(())
    }
    fn ident(&mut self) -> Result<String> {
        let Some(Token::Word(s)) = self.0.first() else {
            bail!("expected identifier")
        };
        self.0 = &self.0[1..];
        Ok(s.clone())
    }
    fn names(&mut self) -> Result<Vec<String>> {
        self.need(Token::Left)?;
        let mut names = vec![self.ident()?];
        while self.take(&Token::Comma) {
            names.push(self.ident()?);
        }
        self.need(Token::Right)?;
        Ok(names)
    }
    fn parens(&mut self) -> Result<&'a [Token]> {
        self.need(Token::Left)?;
        let mut depth = 0;
        let inside = self.0;
        for (i, t) in inside.iter().enumerate() {
            match t {
                Token::Left => depth += 1,
                Token::Right if depth == 0 => {
                    ensure!(i != 0, "empty parenthesized expression");
                    self.0 = &inside[i + 1..];
                    return Ok(&inside[..i]);
                }
                Token::Right => depth -= 1,
                _ => {}
            }
        }
        bail!("missing closing parenthesis")
    }
    fn constraint_name(&mut self) -> Result<()> {
        if self.word("CONSTRAINT") {
            self.ident()?;
        }
        Ok(())
    }
    fn default_value(&mut self) -> Result<Scalar> {
        if matches!(self.0.first(), Some(Token::Left)) {
            expr::constant(self.parens()?)
        } else {
            let n = if matches!(self.0.first(), Some(Token::Plus | Token::Minus)) {
                2
            } else {
                1
            };
            let value = expr::constant(self.0.get(..n).context("missing DEFAULT value")?)?;
            self.0 = &self.0[n..];
            Ok(value)
        }
    }
    fn references(&mut self, columns: Vec<String>) -> Result<ForeignKey> {
        let parent = self.ident()?;
        let targets = if matches!(self.0.first(), Some(Token::Left)) {
            self.names()?
        } else {
            vec![]
        };
        while self.word("ON") {
            ensure!(
                self.word("DELETE") || self.word("UPDATE"),
                "expected DELETE or UPDATE"
            );
            if !self.word("RESTRICT") {
                self.expect("NO")?;
                self.expect("ACTION")?;
            }
        }
        Ok(ForeignKey {
            columns,
            parent,
            targets,
        })
    }
    fn column(&mut self, spec: &mut Spec) -> Result<()> {
        let name = self.ident()?;
        let kind = match self.ident()?.to_ascii_uppercase().as_str() {
            "INT" | "INTEGER" => Kind::Int,
            "TEXT" => Kind::Text,
            "FLOAT" | "REAL" => Kind::Float,
            other => bail!("unsupported column type {other}"),
        };
        let mut col = Column {
            name: name.clone(),
            kind,
            primary: false,
            not_null: false,
        };
        let mut nullable = None;
        loop {
            let named = self.word("CONSTRAINT");
            if named {
                self.ident()?;
            }
            if self.word("PRIMARY") {
                self.expect("KEY")?;
                ensure!(!col.primary, "duplicate PRIMARY KEY");
                col.primary = true;
            } else if self.word("NOT") {
                self.expect("NULL")?;
                ensure!(nullable.replace(false).is_none(), "duplicate nullability");
            } else if self.word("NULL") {
                ensure!(nullable.replace(true).is_none(), "duplicate nullability");
            } else if self.word("DEFAULT") {
                let value = self.default_value()?.coerce(&col)?;
                ensure!(
                    spec.defaults
                        .insert(name.to_ascii_lowercase(), value)
                        .is_none(),
                    "duplicate DEFAULT"
                );
            } else if self.word("UNIQUE") {
                spec.unique.push(vec![name.clone()]);
            } else if self.word("CHECK") {
                spec.checks.push(self.parens()?.to_vec());
            } else if self.word("REFERENCES") {
                spec.foreign.push(self.references(vec![name.clone()])?);
            } else {
                ensure!(!named, "expected a constraint");
                break;
            }
        }
        col.not_null = col.primary || nullable == Some(false);
        spec.columns.push(col);
        Ok(())
    }
}
