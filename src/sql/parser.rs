//! Recursive descent parser. Boolean precedence is parentheses, NOT, AND, then OR.
use std::iter::Cloned;
use std::iter::Peekable;
use std::slice::Iter;

use anyhow::{bail, ensure, Context, Result};

use super::catalog::{Column, Scalar};
use super::lexer::{lex, Op, Token};

#[derive(Debug, Clone)]
pub(super) enum Expr<C> {
    Compare(C, Op, Scalar),
    Columns(C, Op, C),
    Literal(Scalar, Op, Scalar),
    IsNull(C, bool),
    LiteralNull(Scalar, bool),
    Not(Box<Self>),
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
    pub aliases: Vec<Option<String>>,
    pub relations: Box<Relations>,
}

#[derive(Debug)]
pub(super) struct Relations {
    pub qualifier: String,
    pub joins: Vec<Join>,
    pub groups: Vec<String>,
    pub having: Option<Expr<String>>,
    pub extra_order: Vec<(String, bool)>,
}

#[derive(Debug)]
pub(super) struct Join {
    pub table: String,
    pub qualifier: String,
    pub left: bool,
    pub on: Expr<String>,
}

impl Select {
    pub fn grouped(&self) -> bool {
        !self.relations.groups.is_empty()
            || self.relations.having.is_some()
            || self.columns.iter().any(|name| name.contains('('))
            || self
                .order
                .iter()
                .chain(&self.relations.extra_order)
                .any(|(name, _)| name.contains('('))
    }

    pub fn is_relational(&self) -> bool {
        !self.relations.joins.is_empty()
            || !self.relations.extra_order.is_empty()
            || self.grouped()
            || self.columns.iter().any(|name| name.ends_with('*'))
    }

    fn normalize(&mut self) -> Result<()> {
        for (field, _) in self.order.iter_mut().chain(&mut self.relations.extra_order) {
            if let Some(name) = alias(field, &self.columns, &self.aliases)? {
                *field = name.to_owned();
            }
        }
        if self.relations.joins.is_empty() {
            let qualifier = &self.relations.qualifier;
            if let Some(expr) = &mut self.filter {
                expr.unqualify(qualifier)?;
            }
            if self.columns.len() == 1 && self.columns[0].ends_with('*') {
                unqualify(&mut self.columns[0], qualifier)?;
                self.columns.clear();
                self.aliases.clear();
            }
            if !self.is_relational() {
                let qualifier = &self.relations.qualifier;
                for field in self
                    .columns
                    .iter_mut()
                    .chain(self.order.iter_mut().map(|(name, _)| name))
                {
                    unqualify(field, qualifier)?;
                }
            }
        }
        Ok(())
    }
}

pub(super) fn alias<'a>(
    name: &str,
    columns: &'a [String],
    aliases: &[Option<String>],
) -> Result<Option<&'a str>> {
    let mut hits = aliases.iter().zip(columns).filter_map(|(alias, column)| {
        alias
            .as_deref()
            .is_some_and(|a| a.eq_ignore_ascii_case(name))
            .then_some(column.as_str())
    });
    let first = hits.next();
    ensure!(hits.next().is_none(), "ambiguous alias {name}");
    Ok(first)
}

fn unqualify(name: &mut String, qualifier: &str) -> Result<()> {
    if let Some((prefix, column)) = name.split_once('.') {
        ensure!(
            qualifier.eq_ignore_ascii_case(prefix),
            "unknown table qualifier {prefix}"
        );
        *name = column.to_owned();
    }
    Ok(())
}

impl Expr<String> {
    pub fn unqualify(&mut self, qualifier: &str) -> Result<()> {
        match self {
            Self::Compare(name, ..) | Self::IsNull(name, _) => unqualify(name, qualifier),
            Self::Columns(a, _, b) => {
                unqualify(a, qualifier)?;
                unqualify(b, qualifier)
            }
            Self::And(items) | Self::Or(items) => {
                items.iter_mut().try_for_each(|e| e.unqualify(qualifier))
            }
            Self::Not(e) => e.unqualify(qualifier),
            _ => Ok(()),
        }
    }
}

#[derive(Debug)]
pub(super) enum Statement {
    Begin,
    Vacuum,
    Analyze(Option<String>),
    Ddl(Box<super::ddl::Command>),
    Extended(Box<super::expr::Command>),
    Commit,
    Rollback,
    Checkpoint,
    Show,
    Describe(String),
    Create(String, Vec<Column>),
    Drop(String),
    CreateIndex(String, String, Vec<String>),
    DropIndex(String),
    Insert(String, Vec<Vec<Scalar>>),
    Select(Select),
    Update(String, Vec<(String, Scalar)>, Option<Expr<String>>),
    Delete(String, Option<Expr<String>>),
}

impl Statement {
    pub fn writes(&self) -> bool {
        matches!(self,Self::Extended(command) if command.writes())
            || matches!(
                self,
                Self::Analyze(_)
                    | Self::Ddl(..)
                    | Self::Create(..)
                    | Self::Drop(_)
                    | Self::CreateIndex(..)
                    | Self::DropIndex(_)
                    | Self::Insert(..)
                    | Self::Update(..)
                    | Self::Delete(..)
            )
    }
}

pub(super) fn parse(input: &str) -> Result<Vec<Statement>> {
    let mut statements = Vec::new();
    let tokens = lex(input)?;
    for chunk in tokens
        .split(|(_, token)| *token == Token::Semi)
        .filter(|part| !part.is_empty())
    {
        let is = |i: usize, name: &str| matches!(chunk.get(i),Some((_,Token::Word(s))) if s.eq_ignore_ascii_case(name));
        if is(0, "ALTER") || is(0, "INSERT") || (is(0, "CREATE") && !is(1, "INDEX")) {
            statements.push(super::ddl::parse(
                chunk.iter().map(|(_, t)| t.clone()).collect(),
            )?);
            continue;
        }
        let mut parser = Parser {
            tokens: chunk.iter().cloned().peekable(),
            end: input.len(),
        };
        //Keep compact statements on the original bound-plan path. Only
        //reparse statements that use the richer expression grammar.
        let simple = parser.statement().and_then(|stmt| {
            if let Statement::Select(q) = &stmt {
                ensure!(
                    !q.columns.iter().any(|s| s.eq_ignore_ascii_case("NULL")),
                    "literal projection"
                );
            }
            ensure!(parser.tokens.peek().is_none(), "unexpected token");
            Ok(stmt)
        });
        let statement = match simple {
            Ok(stmt) => stmt,
            Err(_)
                if is(0, "SELECT")
                    || is(0, "EXPLAIN")
                    || is(0, "UPDATE")
                    || is(0, "DELETE")
                    || is(0, "WITH") =>
            {
                let tokens = chunk.iter().map(|(_, t)| t.clone()).collect::<Vec<_>>();
                super::expr::parse(&tokens)?
            }
            Err(err) => bail!("{err} at byte {}", parser.position()),
        };
        statements.push(statement);
    }
    ensure!(!statements.is_empty(), "expected a SQL statement");
    Ok(statements)
}

enum Operand {
    Column(String),
    Literal(Scalar),
}

struct Parser<'a> {
    tokens: Peekable<Cloned<Iter<'a, (usize, Token)>>>,
    end: usize,
}

impl Parser<'_> {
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
        let token = self.next()?;
        let token = if matches!(token, Token::Minus | Token::Plus) {
            let Token::Number(s) = self.next()? else {
                bail!("expected number")
            };
            Token::Number(if token == Token::Minus {
                format!("-{s}")
            } else {
                s
            })
        } else {
            token
        };
        match token {
            Token::Number(n) if n.contains(['.', 'e', 'E']) => {
                let v = n.parse::<f64>().context("invalid FLOAT literal")?;
                ensure!(v.is_finite(), "FLOAT must be finite");
                Ok(Scalar::Float(v))
            }
            Token::Number(n) => Ok(Scalar::Int(n.parse().context("invalid INT literal")?)),
            Token::Text(s) => Ok(Scalar::Text(s)),
            Token::Word(w) if w.eq_ignore_ascii_case("NULL") => Ok(Scalar::Null),
            _ => bail!("expected NULL, a number or a single-quoted string"),
        }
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
            "CREATE" if self.keyword("INDEX") => {
                let index = self.ident()?;
                self.expect("ON")?;
                let table = self.ident()?;
                self.require(Token::Left)?;
                let columns = self.list(Self::ident)?;
                self.require(Token::Right)?;
                Ok(Statement::CreateIndex(index, table, columns))
            }
            "DROP" if self.keyword("INDEX") => Ok(Statement::DropIndex(self.ident()?)),
            "ANALYZE" => Ok(Statement::Analyze(if self.tokens.peek().is_none() {
                None
            } else {
                Some(self.ident()?)
            })),
            "VACUUM" => Ok(Statement::Vacuum),
            "DROP" => {
                self.expect("TABLE")?;
                Ok(Statement::Drop(self.ident()?))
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

    fn field(&mut self, star: bool) -> Result<String> {
        if star && self.consume(&Token::Star) {
            return Ok("*".into());
        }
        let name = self.ident()?;
        self.qualify(name, star)
    }

    fn qualify(&mut self, name: String, star: bool) -> Result<String> {
        if !self.consume(&Token::Dot) {
            return Ok(name);
        }
        if star && self.consume(&Token::Star) {
            return Ok(format!("{name}.*"));
        }
        Ok(format!("{name}.{}", self.ident()?))
    }

    fn expression(&mut self, star: bool) -> Result<String> {
        if star && self.consume(&Token::Star) {
            return Ok("*".into());
        }
        let name = self.ident()?;
        if !self.consume(&Token::Left) {
            return self.qualify(name, star);
        }
        let function = name.to_ascii_uppercase();
        ensure!(
            matches!(function.as_str(), "COUNT" | "SUM" | "AVG" | "MIN" | "MAX"),
            "unknown function {name}"
        );
        let argument = if function == "COUNT" && self.consume(&Token::Star) {
            "*".into()
        } else {
            self.field(false)?
        };
        self.require(Token::Right)?;
        Ok(format!("{function}({argument})"))
    }

    fn source(&mut self) -> Result<(String, String)> {
        let table = self.ident()?;
        let explicit = self.keyword("AS");
        let implicit = matches!(self.tokens.peek(),Some((_,Token::Word(w))) if !matches!(
            w.to_ascii_uppercase().as_str(), "LEFT"|"INNER"|"JOIN"|"ON"|"RIGHT"|"FULL"|"CROSS"|"NATURAL"|"OUTER"|"WHERE"|"ORDER"|"GROUP"|"LIMIT"|"HAVING"|"OFFSET"|"UNION"
        ));
        let alias = if explicit || implicit {
            self.ident()?
        } else {
            table.clone()
        };
        Ok((table, alias))
    }

    fn select(&mut self, mode: SelectMode) -> Result<Statement> {
        let fields = self.list(|p| {
            let column = p.expression(true)?;
            let alias = if p.keyword("AS") {
                ensure!(!column.ends_with('*'), "cannot alias a wildcard");
                Some(p.ident()?)
            } else {
                None
            };
            Ok((column, alias))
        })?;
        let (columns, aliases) = fields.into_iter().unzip();
        self.expect("FROM")?;
        let (table, qualifier) = self.source()?;
        let mut joins = Vec::new();
        loop {
            let left = self.keyword("LEFT");
            if left {
                self.keyword("OUTER");
            }
            if left || self.keyword("INNER") {
                self.expect("JOIN")?;
            } else if !self.keyword("JOIN") {
                break;
            }
            let (table, qualifier) = self.source()?;
            self.expect("ON")?;
            let on = self.or(0)?;
            joins.push(Join {
                table,
                qualifier,
                left,
                on,
            });
        }
        let filter = self.filter()?;
        let groups = if self.keyword("GROUP") {
            self.expect("BY")?;
            self.list(|p| p.field(false))?
        } else {
            Vec::new()
        };
        let having = self.keyword("HAVING").then(|| self.or(0)).transpose()?;
        let mut sorts = if self.keyword("ORDER") {
            self.expect("BY")?;
            self.list(|p| {
                let column = p.expression(false)?;
                let desc = p.keyword("DESC");
                if !desc {
                    p.keyword("ASC");
                }
                Ok((column, desc))
            })?
        } else {
            Vec::new()
        }
        .into_iter();
        let order = sorts.next();
        let extra_order = sorts.collect();
        let limit = if self.keyword("LIMIT") {
            let Token::Number(n) = self.next()? else {
                bail!("expected a non-negative LIMIT");
            };
            Some(n.parse().context("expected a non-negative LIMIT")?)
        } else {
            None
        };
        let mut select = Select {
            mode,
            table,
            columns,
            aliases,
            filter,
            order,
            limit,
            relations: Box::new(Relations {
                qualifier,
                joins,
                groups,
                having,
                extra_order,
            }),
        };
        select.normalize()?;
        Ok(Statement::Select(select))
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

    fn operand(&mut self) -> Result<Operand> {
        if matches!(self.tokens.peek(),Some((_,Token::Word(w))) if !w.eq_ignore_ascii_case("NULL"))
        {
            Ok(Operand::Column(self.expression(false)?))
        } else {
            Ok(Operand::Literal(self.literal()?))
        }
    }

    fn term(&mut self, depth: usize) -> Result<Expr<String>> {
        if self.keyword("NOT") {
            ensure!(depth < 32, "WHERE nesting exceeds 32 levels");
            return Ok(Expr::Not(Box::new(self.term(depth + 1)?)));
        }
        if self.consume(&Token::Left) {
            ensure!(depth < 32, "WHERE nesting exceeds 32 levels");
            let expr = self.or(depth + 1)?;
            self.require(Token::Right)?;
            return Ok(expr);
        }
        let left = self.operand()?;
        if self.keyword("IS") {
            let negated = self.keyword("NOT");
            self.expect("NULL")?;
            return Ok(match left {
                Operand::Column(name) => Expr::IsNull(name, negated),
                Operand::Literal(literal) => Expr::LiteralNull(literal, negated),
            });
        }
        let Token::Compare(op) = self.next()? else {
            bail!("expected a comparison operator");
        };
        Ok(match (left, self.operand()?) {
            (Operand::Column(name), Operand::Literal(v)) => Expr::Compare(name, op, v),
            (Operand::Column(a), Operand::Column(b)) => Expr::Columns(a, op, b),
            (Operand::Literal(a), Operand::Literal(b)) => Expr::Literal(a, op, b),
            (Operand::Literal(v), Operand::Column(name)) => {
                let reversed = match op {
                    Op::Lt => Op::Gt,
                    Op::Le => Op::Ge,
                    Op::Gt => Op::Lt,
                    Op::Ge => Op::Le,
                    other => other,
                };
                Expr::Compare(name, reversed, v)
            }
        })
    }
}
