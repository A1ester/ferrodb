//! Recursive descent parser. Boolean precedence is parentheses, AND, then OR.
use std::iter::Peekable;
use std::vec::IntoIter;

use anyhow::{bail, ensure, Context, Result};

use super::catalog::{Column, Kind, Scalar};
use super::lexer::{lex, Op, Token};

#[derive(Debug)]
pub(super) enum Expr<C> {
    Compare(C, Op, Scalar),
    And(Vec<Self>),
    Or(Vec<Self>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SelectMode {
    Query,
    Explain,
    Analyze,
}

#[derive(Debug)]
pub(super) struct Select {
    pub mode: SelectMode,
    pub table: String,
    pub columns: Vec<String>,
    pub filter: Option<Expr<String>>,
    pub order: Option<(String, bool)>,
    pub limit: Option<usize>,
}

#[derive(Debug)]
pub(super) enum Statement {
    Begin,
    Commit,
    Rollback,
    Checkpoint,
    Show,
    Describe(String),
    Create(String, Vec<Column>),
    Drop(String),
    Insert(String, Vec<Vec<Scalar>>),
    Select(Select),
    Update(String, Vec<(String, Scalar)>, Option<Expr<String>>),
    Delete(String, Option<Expr<String>>),
}

impl Statement {
    pub fn writes(&self) -> bool {
        matches!(
            self,
            Self::Create(..)
                | Self::Drop(_)
                | Self::Insert(..)
                | Self::Update(..)
                | Self::Delete(..)
        )
    }
}

pub(super) fn parse(input: &str) -> Result<Vec<Statement>> {
    let mut parser = Parser {
        tokens: lex(input)?.into_iter().peekable(),
        end: input.len(),
    };
    let mut statements = Vec::new();
    while parser.tokens.peek().is_some() {
        if parser.consume(&Token::Semi) {
            continue;
        }
        let statement = parser
            .statement()
            .map_err(|error| anyhow::anyhow!("{error} at byte {}", parser.position()))?;
        ensure!(
            parser.tokens.peek().is_none() || parser.consume(&Token::Semi),
            "expected ';' at byte {}",
            parser.position()
        );
        statements.push(statement);
    }
    ensure!(!statements.is_empty(), "expected a SQL statement");
    Ok(statements)
}

struct Parser {
    tokens: Peekable<IntoIter<(usize, Token)>>,
    end: usize,
}

impl Parser {
    fn position(&mut self) -> usize {
        self.tokens.peek().map_or(self.end, |v| v.0)
    }

    fn next(&mut self) -> Result<Token> {
        let (_, token) = self.tokens.next().context("unexpected end of input")?;
        Ok(token)
    }

    fn consume(&mut self, token: &Token) -> bool {
        self.tokens.next_if(|(_, next)| next == token).is_some()
    }

    fn require(&mut self, token: Token) -> Result<()> {
        ensure!(self.consume(&token), "expected {token:?}");
        Ok(())
    }

    fn keyword(&mut self, name: &str) -> bool {
        self.tokens
            .next_if(|(_, t)| matches!(t, Token::Word(w) if w.eq_ignore_ascii_case(name)))
            .is_some()
    }

    fn expect(&mut self, name: &str) -> Result<()> {
        ensure!(self.keyword(name), "expected {name}");
        Ok(())
    }

    fn ident(&mut self) -> Result<String> {
        match self.next()? {
            Token::Word(word) => Ok(word),
            _ => bail!("expected identifier"),
        }
    }

    fn list<T>(&mut self, read: impl Fn(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let mut items = vec![read(self)?];
        while self.consume(&Token::Comma) {
            items.push(read(self)?);
        }
        Ok(items)
    }

    fn literal(&mut self) -> Result<Scalar> {
        match self.next()? {
            Token::Number(n) if n.contains(['.', 'e', 'E']) => {
                let v = n.parse::<f64>().context("invalid FLOAT literal")?;
                ensure!(v.is_finite(), "FLOAT must be finite");
                Ok(Scalar::Float(v))
            }
            Token::Number(n) => Ok(Scalar::Int(n.parse().context("invalid INT literal")?)),
            Token::Text(s) => Ok(Scalar::Text(s)),
            _ => bail!("expected a number or a single-quoted string"),
        }
    }

    fn column(&mut self) -> Result<Column> {
        let name = self.ident()?;
        let kind = match self.ident()?.to_ascii_uppercase().as_str() {
            "INT" => Kind::Int,
            "FLOAT" => Kind::Float,
            "TEXT" => Kind::Text,
            other => bail!("unsupported column type {other}"),
        };
        let primary = self.keyword("PRIMARY");
        if primary {
            self.expect("KEY")?;
        }
        Ok(Column {
            name,
            kind,
            primary,
        })
    }

    fn statement(&mut self) -> Result<Statement> {
        match self.ident()?.to_ascii_uppercase().as_str() {
            "BEGIN" => {
                self.keyword("TRANSACTION");
                Ok(Statement::Begin)
            }
            "COMMIT" => Ok(Statement::Commit),
            "ROLLBACK" => Ok(Statement::Rollback),
            "CHECKPOINT" => Ok(Statement::Checkpoint),
            "SHOW" => {
                self.expect("TABLES")?;
                Ok(Statement::Show)
            }
            "DESCRIBE" => Ok(Statement::Describe(self.ident()?)),
            "CREATE" => {
                self.expect("TABLE")?;
                let table = self.ident()?;
                self.require(Token::Left)?;
                let columns = self.list(Self::column)?;
                self.require(Token::Right)?;
                Ok(Statement::Create(table, columns))
            }
            "DROP" => {
                self.expect("TABLE")?;
                Ok(Statement::Drop(self.ident()?))
            }
            "INSERT" => {
                self.expect("INTO")?;
                let table = self.ident()?;
                self.expect("VALUES")?;
                let rows = self.list(|p| {
                    p.require(Token::Left)?;
                    let values = p.list(Self::literal)?;
                    p.require(Token::Right)?;
                    Ok(values)
                })?;
                Ok(Statement::Insert(table, rows))
            }
            "SELECT" => self.select(SelectMode::Query),
            "EXPLAIN" => {
                let mode = if self.keyword("ANALYZE") {
                    SelectMode::Analyze
                } else {
                    SelectMode::Explain
                };
                self.expect("SELECT")?;
                self.select(mode)
            }
            "UPDATE" => {
                let table = self.ident()?;
                self.expect("SET")?;
                let assignments = self.list(|p| {
                    let name = p.ident()?;
                    p.require(Token::Compare(Op::Eq))?;
                    Ok((name, p.literal()?))
                })?;
                Ok(Statement::Update(table, assignments, self.filter()?))
            }
            "DELETE" => {
                self.expect("FROM")?;
                Ok(Statement::Delete(self.ident()?, self.filter()?))
            }
            other => bail!("unknown statement {other}"),
        }
    }

    fn select(&mut self, mode: SelectMode) -> Result<Statement> {
        let columns = if self.consume(&Token::Star) {
            Vec::new()
        } else {
            self.list(Self::ident)?
        };
        self.expect("FROM")?;
        let table = self.ident()?;
        let filter = self.filter()?;
        let order = if self.keyword("ORDER") {
            self.expect("BY")?;
            let column = self.ident()?;
            let desc = self.keyword("DESC");
            if !desc {
                self.keyword("ASC");
            }
            Some((column, desc))
        } else {
            None
        };
        let limit = if self.keyword("LIMIT") {
            let Token::Number(n) = self.next()? else {
                bail!("expected a non-negative LIMIT");
            };
            Some(n.parse().context("expected a non-negative LIMIT")?)
        } else {
            None
        };
        Ok(Statement::Select(Select {
            mode,
            table,
            columns,
            filter,
            order,
            limit,
        }))
    }

    fn filter(&mut self) -> Result<Option<Expr<String>>> {
        self.keyword("WHERE").then(|| self.or(0)).transpose()
    }

    fn or(&mut self, depth: usize) -> Result<Expr<String>> {
        let first = self.and(depth)?;
        if !self.keyword("OR") {
            return Ok(first);
        }
        let mut terms = vec![first, self.and(depth)?];
        while self.keyword("OR") {
            terms.push(self.and(depth)?);
        }
        Ok(Expr::Or(terms))
    }

    fn and(&mut self, depth: usize) -> Result<Expr<String>> {
        let first = self.term(depth)?;
        if !self.keyword("AND") {
            return Ok(first);
        }
        let mut terms = vec![first, self.term(depth)?];
        while self.keyword("AND") {
            terms.push(self.term(depth)?);
        }
        Ok(Expr::And(terms))
    }

    fn term(&mut self, depth: usize) -> Result<Expr<String>> {
        if self.consume(&Token::Left) {
            ensure!(depth < 32, "WHERE nesting exceeds 32 levels");
            let expr = self.or(depth + 1)?;
            self.require(Token::Right)?;
            return Ok(expr);
        }
        let name = self.ident()?;
        let Token::Compare(op) = self.next()? else {
            bail!("expected a comparison operator");
        };
        Ok(Expr::Compare(name, op, self.literal()?))
    }
}
