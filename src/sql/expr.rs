//! Extended scalar SQL. The same evaluator is used for constraints, defaults,
//! projections and assignments. Only query contexts allow subqueries.
use super::catalog::{Row, Scalar};
use super::lexer::{Op, Token};
use super::parser::{SelectMode, Statement};
use super::{Database, QueryResult};
use anyhow::{bail, ensure, Context, Result};

#[derive(Debug)]
pub(super) struct Command {
    mode: SelectMode,
    query: Query,
    mutation: Option<Option<Vec<(String, Node)>>>,
}
impl Command {
    pub fn writes(&self) -> bool {
        self.mutation.is_some()
    }
}

#[derive(Debug, Default)]
struct Query {
    ctes: Vec<(String, Vec<String>, Query)>,
    distinct: bool,
    fields: Vec<(Node, Option<String>)>,
    sources: Vec<Source>,
    filter: Option<Node>,
    groups: Vec<Node>,
    having: Option<Node>,
    order: Vec<(Node, bool)>,
    limit: Option<usize>,
    offset: usize,
}

#[derive(Debug)]
struct Source {
    name: String,
    alias: String,
    left: bool,
    on: Option<Node>,
    derived: Option<Box<Query>>,
}

#[derive(Debug)]
enum Node {
    Value(Scalar),
    Name(String),
    Star(Option<String>),
    Unary(Unary, Box<Node>),
    Binary(Binary, Box<Node>, Box<Node>),
    Between(Box<Node>, Box<Node>, Box<Node>),
    In(Box<Node>, Vec<Node>),
    Case(Option<Box<Node>>, Vec<(Node, Node)>, Option<Box<Node>>),
    Query(Box<Query>),
    Call(String, Box<Node>),
}
#[derive(Debug, Clone, Copy)]
enum Binary {
    And,
    Or,
    Compare(Op),
    Like,
    Concat,
    Add,
    Sub,
    Mul,
    Div,
    Rem,
}
#[derive(Debug, Clone, Copy)]
enum Unary {
    Plus,
    Minus,
    Not,
    IsNull(bool),
}

mod parse;
mod value;
pub(super) use parse::parse;
pub(super) use value::order;
mod run;
pub(super) fn check(tokens: &[Token], names: &[String], row: &[Scalar]) -> Result<bool> {
    Ok(value::truth(&value::simple(tokens, names, row)?) != Some(false))
}
pub(super) fn constant(tokens: &[Token]) -> Result<Scalar> {
    value::simple(tokens, &[], &[])
}
fn number(s: &str) -> Result<Scalar> {
    if s.contains(['.', 'e', 'E']) {
        let n = s.parse::<f64>().context("invalid FLOAT literal")?;
        ensure!(n.is_finite(), "FLOAT must be finite");
        Ok(Scalar::Float(n))
    } else {
        Ok(Scalar::Int(s.parse().context("invalid INT literal")?))
    }
}
