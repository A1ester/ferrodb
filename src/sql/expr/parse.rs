use super::*;

struct Reader<'a> {
    tokens: &'a [Token],
    depth: u8,
}

pub(super) fn scalar(tokens: &[Token]) -> Result<Node> {
    let mut r = Reader { tokens, depth: 0 };
    let node = r.value(0)?;
    ensure!(r.tokens.is_empty(), "trailing expression tokens");
    Ok(node)
}

pub(in crate::sql) fn parse(tokens: &[Token]) -> Result<Statement> {
    let mut r = Reader { tokens, depth: 0 };
    let mode = if r.word("EXPLAIN") {
        if r.word("ANALYZE") {
            SelectMode::Analyze
        } else {
            SelectMode::Explain
        }
    } else {
        SelectMode::Query
    };
    let update = r.word("UPDATE");
    let (query, mutation) = if update || r.word("DELETE") {
        ensure!(mode == SelectMode::Query, "only SELECT can be explained");
        if !update {
            r.need("FROM")?;
        }
        let source = r.source(false, false)?;
        let changes = if update {
            r.need("SET")?;
            Some(r.list(|r| {
                let name = r.ident()?;
                r.require(Token::Compare(Op::Eq))?;
                Ok((name, r.value(0)?))
            })?)
        } else {
            None
        };
        let filter = r.filter()?;
        (
            Query {
                sources: vec![source],
                filter,
                ..Query::default()
            },
            Some(changes),
        )
    } else {
        (r.query()?, None)
    };
    ensure!(r.tokens.is_empty(), "trailing tokens in SQL");
    Ok(Statement::Extended(Box::new(Command {
        mode,
        query,
        mutation,
    })))
}

impl Reader<'_> {
    fn take(&mut self) -> Result<Token> {
        let (t, rest) = self.tokens.split_first().context("unexpected end of SQL")?;
        self.tokens = rest;
        Ok(t.clone())
    }
    fn consume(&mut self, t: Token) -> bool {
        if self.tokens.first() == Some(&t) {
            self.tokens = &self.tokens[1..];
            true
        } else {
            false
        }
    }
    fn require(&mut self, t: Token) -> Result<()> {
        ensure!(self.consume(t.clone()), "expected {t:?}");
        Ok(())
    }
    fn at(&self, w: &str) -> bool {
        matches!(self.tokens.first(),Some(Token::Word(s)) if w.eq_ignore_ascii_case(s))
    }
    fn word(&mut self, w: &str) -> bool {
        if self.at(w) {
            self.tokens = &self.tokens[1..];
            true
        } else {
            false
        }
    }
    fn need(&mut self, w: &str) -> Result<()> {
        ensure!(self.word(w), "expected {w}");
        Ok(())
    }
    fn ident(&mut self) -> Result<String> {
        let Token::Word(w) = self.take()? else {
            bail!("expected identifier")
        };
        Ok(w)
    }
    fn list<T>(&mut self, mut elem: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let mut out = vec![elem(self)?];
        while self.consume(Token::Comma) {
            out.push(elem(self)?);
        }
        Ok(out)
    }
    fn unsigned(&mut self) -> Result<usize> {
        let Token::Number(n) = self.take()? else {
            bail!("expected nonnegative integer")
        };
        Ok(n.parse()?)
    }
    fn subquery(&mut self) -> Result<Box<Query>> {
        let q = Box::new(self.query()?);
        self.require(Token::Right)?;
        Ok(q)
    }
    fn enter(&mut self) -> Result<()> {
        ensure!(self.depth < 32, "SQL nesting exceeds 32 levels");
        self.depth += 1;
        Ok(())
    }
    fn filter(&mut self) -> Result<Option<Node>> {
        self.word("WHERE")
            .then(|| {
                let test = self.value(0)?;
                ensure!(
                    !matches!(test, Node::Name(_)),
                    "expected comparison in WHERE"
                );
                Ok(test)
            })
            .transpose()
    }
    fn source(&mut self, left: bool, joined: bool) -> Result<Source> {
        let derived = self
            .consume(Token::Left)
            .then(|| self.subquery())
            .transpose()?;
        let name = if derived.is_none() {
            self.ident()?
        } else {
            String::new()
        };
        let explicit = self.word("AS");
        let implied = matches!(self.tokens.first(),Some(Token::Word(w)) if !matches!(w.to_ascii_uppercase().as_str(),
            "SET"|"WHERE"|"ON"|"INNER"|"LEFT"|"OUTER"|"JOIN"|"RIGHT"|"FULL"|"CROSS"|"NATURAL"|"GROUP"|"ORDER"|"HAVING"|"LIMIT"|"OFFSET"|"UNION"));
        let alias = if explicit || implied {
            self.ident()?
        } else {
            name.clone()
        };
        let on = if joined {
            self.need("ON")?;
            Some(self.value(0)?)
        } else {
            None
        };
        Ok(Source {
            name,
            alias,
            on,
            left,
            derived,
        })
    }
    fn query(&mut self) -> Result<Query> {
        self.enter()?;
        let mut q = Query::default();
        if self.word("WITH") {
            ensure!(!self.at("RECURSIVE"), "recursive CTEs are unsupported");
            q.ctes = self.list(|r| {
                let name = r.ident()?;
                let fields = if r.consume(Token::Left) {
                    let names = r.list(Self::ident)?;
                    r.require(Token::Right)?;
                    names
                } else {
                    vec![]
                };
                r.need("AS")?;
                r.require(Token::Left)?;
                Ok((name, fields, *r.subquery()?))
            })?;
        }
        self.need("SELECT")?;
        q.distinct = self.word("DISTINCT");
        q.fields = self.list(|r| {
            let v = r.value(0)?;
            let alias = if r.word("AS") {
                ensure!(!matches!(v, Node::Star(_)), "cannot alias wildcard");
                Some(r.ident()?)
            } else {
                None
            };
            Ok((v, alias))
        })?;
        if self.word("FROM") {
            q.sources.push(self.source(false, false)?);
            loop {
                let left = self.word("LEFT");
                if left {
                    self.word("OUTER");
                }
                if left || self.word("INNER") {
                    self.need("JOIN")?;
                } else if !self.word("JOIN") {
                    break;
                }
                q.sources.push(self.source(left, true)?);
            }
        }
        q.filter = self.filter()?;
        if self.word("GROUP") {
            self.need("BY")?;
            q.groups = self.list(|r| r.value(0))?;
        }
        if self.word("HAVING") {
            q.having = Some(self.value(0)?);
        }
        if self.word("ORDER") {
            self.need("BY")?;
            q.order = self.list(|r| {
                let expr = r.value(0)?;
                let desc = r.word("DESC");
                if !desc {
                    r.word("ASC");
                }
                Ok((expr, desc))
            })?;
        }
        if self.word("LIMIT") {
            q.limit = Some(self.unsigned()?);
        }
        if self.word("OFFSET") {
            q.offset = self.unsigned()?;
        }
        self.depth -= 1;
        Ok(q)
    }

    fn value(&mut self, min: u8) -> Result<Node> {
        self.enter()?;
        let mut lhs = self.atom()?;
        let mut width = 0;
        loop {
            let neg = self.at("NOT")
                && matches!(self.tokens.get(1),Some(Token::Word(w)) if matches!(w.to_ascii_uppercase().as_str(),"IN"|"BETWEEN"|"LIKE"));
            let token = self.tokens.get(usize::from(neg));
            let (bp, op) = match token {
                Some(Token::Word(w)) => match w.to_ascii_uppercase().as_str() {
                    "OR" => (1, Some(Binary::Or)),
                    "AND" => (2, Some(Binary::And)),
                    "IS" | "BETWEEN" | "IN" => (4, None),
                    "LIKE" => (4, Some(Binary::Like)),
                    _ => break,
                },
                Some(Token::Compare(op)) => (4, Some(Binary::Compare(*op))),
                Some(Token::Plus) => (5, Some(Binary::Add)),
                Some(Token::Minus) => (5, Some(Binary::Sub)),
                Some(Token::Star) => (6, Some(Binary::Mul)),
                Some(Token::Slash) => (6, Some(Binary::Div)),
                Some(Token::Percent) => (6, Some(Binary::Rem)),
                Some(Token::Concat) => (7, Some(Binary::Concat)),
                _ => break,
            };
            if bp < min {
                break;
            }
            width += 1;
            ensure!(width <= 64, "expression too long");
            if neg {
                self.take()?;
            }
            lhs = if let Some(op) = op {
                self.take()?;
                Node::Binary(op, Box::new(lhs), Box::new(self.value(bp + 1)?))
            } else if self.word("IS") {
                let not = self.word("NOT");
                self.need("NULL")?;
                Node::Unary(Unary::IsNull(not), Box::new(lhs))
            } else if self.word("BETWEEN") {
                let lower = self.value(bp + 1)?;
                self.need("AND")?;
                Node::Between(
                    Box::new(lhs),
                    Box::new(lower),
                    Box::new(self.value(bp + 1)?),
                )
            } else {
                self.need("IN")?;
                self.require(Token::Left)?;
                let items = if self.at("SELECT") || self.at("WITH") {
                    vec![Node::Query(self.subquery()?)]
                } else if self.consume(Token::Right) {
                    vec![]
                } else {
                    let v = self.list(|r| r.value(0))?;
                    self.require(Token::Right)?;
                    v
                };
                Node::In(Box::new(lhs), items)
            };
            if neg {
                lhs = Node::Unary(Unary::Not, Box::new(lhs));
            }
        }
        self.depth -= 1;
        Ok(lhs)
    }
    fn atom(&mut self) -> Result<Node> {
        if self.word("NOT") {
            return Ok(Node::Unary(Unary::Not, Box::new(self.value(3)?)));
        }
        if self.word("NULL") {
            return Ok(Node::Value(Scalar::Null));
        }
        if self.word("CASE") {
            let base = if self.at("WHEN") {
                None
            } else {
                Some(Box::new(self.value(0)?))
            };
            let mut cases = vec![];
            while self.word("WHEN") {
                let test = self.value(0)?;
                self.need("THEN")?;
                cases.push((test, self.value(0)?));
            }
            ensure!(!cases.is_empty(), "CASE requires WHEN");
            let other = if self.word("ELSE") {
                Some(Box::new(self.value(0)?))
            } else {
                None
            };
            self.need("END")?;
            return Ok(Node::Case(base, cases, other));
        }
        Ok(match self.take()? {
            Token::Number(s) => Node::Value(number(&s)?),
            Token::Text(s) => Node::Value(Scalar::Text(s)),
            Token::Minus if matches!(self.tokens.first(), Some(Token::Number(_))) => {
                let Token::Number(s) = self.take()? else {
                    unreachable!()
                };
                Node::Value(number(&format!("-{s}"))?)
            }
            Token::Minus => Node::Unary(Unary::Minus, Box::new(self.value(8)?)),
            Token::Plus => Node::Unary(Unary::Plus, Box::new(self.value(8)?)),
            Token::Left if self.at("SELECT") || self.at("WITH") => Node::Query(self.subquery()?),
            Token::Left => {
                let e = self.value(0)?;
                self.require(Token::Right)?;
                e
            }
            Token::Star => Node::Star(None),
            Token::Word(w) if self.consume(Token::Dot) => {
                if self.consume(Token::Star) {
                    Node::Star(Some(w))
                } else {
                    Node::Name(format!("{w}.{}", self.ident()?))
                }
            }
            Token::Word(name) if self.consume(Token::Left) => {
                let name = name.to_ascii_uppercase();
                ensure!(
                    matches!(name.as_str(), "COUNT" | "SUM" | "AVG" | "MIN" | "MAX"),
                    "unknown function {name}"
                );
                let arg = self.value(0)?;
                ensure!(
                    !matches!(arg, Node::Star(_)) || name == "COUNT",
                    "only COUNT accepts *"
                );
                self.require(Token::Right)?;
                Node::Call(name, Box::new(arg))
            }
            Token::Word(w) => Node::Name(w),
            t => bail!("expected expression, got {t:?}"),
        })
    }
}
