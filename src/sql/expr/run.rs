use super::value::{finite, numeric, truth, Scope};
use super::*;
use crate::btree::BPlusTree;
use crate::sql::{
    executor::{scan, Metrics},
    parser::Expr,
    plan::Plan,
    spill::{self, Rows},
    Operator,
};
use std::{cmp::Ordering, time::Instant};
use Scalar::{Int, Null};

#[derive(Default)]
struct Data {
    names: Vec<String>,
    rows: Rows,
}
struct Frame<'a> {
    names: &'a [String],
    row: &'a [Scalar],
    parent: Option<&'a Frame<'a>>,
}
fn resolve(names: &[String], name: &str) -> Result<Option<usize>> {
    let mut hits = names.iter().enumerate().filter(|(_, s)| {
        s.eq_ignore_ascii_case(name)
            || s.split_once('.')
                .is_some_and(|(_, suffix)| suffix.eq_ignore_ascii_case(name))
    });
    let first = hits.next().map(|(i, _)| i);
    ensure!(hits.next().is_none(), "ambiguous column {name}");
    Ok(first)
}
impl Frame<'_> {
    fn field(&self, name: &str) -> Result<Scalar> {
        if let Some(i) = resolve(self.names, name)? {
            return Ok(self.row.get(i).cloned().unwrap_or(Null));
        }
        self.parent
            .with_context(|| format!("unknown column {name}"))?
            .field(name)
    }
}
struct Runtime<'a> {
    db: &'a mut Database,
    stats: QueryResult,
    mode: SelectMode,
    ctes: Vec<(String, Data)>,
    plans: Vec<Operator>,
}
struct Eval<'a, 'b> {
    rt: &'a mut Runtime<'b>,
    frame: &'a Frame<'a>,
    group: Option<&'a mut Rows>,
}
impl Scope for Eval<'_, '_> {
    fn field(&mut self, name: &str) -> Result<Scalar> {
        self.frame.field(name)
    }
    fn subquery(&mut self, q: &Query) -> Result<Vec<Scalar>> {
        let data = self.rt.query(q, Some(self.frame))?;
        ensure!(
            data.names.len() == 1,
            "scalar subquery must return one column"
        );
        data.rows
            .stream()?
            .map(|row| row?.pop().context("empty subquery row"))
            .collect()
    }
    fn aggregate(&mut self, name: &str, arg: &Node) -> Result<Scalar> {
        let group = self.group.as_mut().context("aggregate in invalid clause")?;
        if matches!(arg, Node::Star(_)) {
            return Ok(Int(group.count as i64));
        }
        let (mut count, mut integer, mut float, mut floating) = (0i64, 0i128, 0., false);
        let mut extreme: Option<Scalar> = None;
        group.visit(|row| {
            let frame = Frame {
                names: self.frame.names,
                row,
                parent: self.frame.parent,
            };
            let v = self.rt.eval(arg, &frame)?;
            if v == Null {
                return Ok(());
            }
            count += 1;
            match name {
                "SUM" | "AVG" => {
                    if let Int(i) = v {
                        integer += i128::from(i);
                    } else {
                        float += numeric(&v)?;
                        floating = true;
                    }
                }
                "MIN" | "MAX"
                    if extreme.as_ref().is_none_or(|e| {
                        order(&v, e)
                            == if name == "MIN" {
                                Ordering::Less
                            } else {
                                Ordering::Greater
                            }
                    }) =>
                {
                    extreme = Some(v);
                }
                _ => {}
            }
            Ok(())
        })?;
        Ok(match name {
            "COUNT" => Int(count),
            _ if count == 0 => Null,
            "AVG" => finite((float + integer as f64) / count as f64)?,
            "SUM" if floating => finite(float + integer as f64)?,
            "SUM" => Int(integer.try_into().context("SUM overflow")?),
            _ => extreme.unwrap_or(Null),
        })
    }
}

impl Node {
    fn label(&self) -> String {
        match self {
            Node::Name(s) => s.rsplit('.').next().unwrap().into(),
            Node::Call(f, arg) => format!("{f}({})", arg.label()),
            Node::Star(_) => "*".into(),
            Node::Value(v) => v.to_json().to_string(),
            _ => "expression".into(),
        }
    }
    fn validate(&self, frame: &Frame<'_>, aggregates: bool) -> Result<bool> {
        let mut grouped = false;
        self.visit(&mut |node| {
            match node {
                Node::Name(s) => {
                    frame.field(s)?;
                }
                Node::Call(_, arg) => {
                    ensure!(aggregates, "aggregate in invalid clause");
                    if !matches!(**arg, Node::Star(_)) {
                        arg.validate(frame, false)?;
                    }
                    grouped = true;
                    return Ok(false);
                }
                Node::Star(_) => bail!("invalid wildcard"),
                _ => {}
            }
            Ok(true)
        })?;
        Ok(grouped)
    }
    fn pushdown(&self, alias: &str) -> Option<Expr<String>> {
        let local = |s: &str| match s.split_once('.') {
            Some((q, col)) if q.eq_ignore_ascii_case(alias) => Some(col.to_owned()),
            None => Some(s.to_owned()),
            _ => None,
        };
        match self {
            Node::Binary(Binary::Compare(op), a, b) => match (&**a, &**b) {
                (Node::Name(s), Node::Value(v)) => Some(Expr::Compare(local(s)?, *op, v.clone())),
                _ => None,
            },
            Node::Between(x, lo, hi) => match (&**x, &**lo, &**hi) {
                (Node::Name(s), Node::Value(a), Node::Value(b)) => Some(Expr::And(vec![
                    Expr::Compare(local(s)?, Op::Ge, a.clone()),
                    Expr::Compare(local(s)?, Op::Le, b.clone()),
                ])),
                _ => None,
            },
            Node::Binary(Binary::And, a, b) => {
                let parts = [a.pushdown(alias), b.pushdown(alias)]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>();
                (!parts.is_empty()).then_some(Expr::And(parts))
            }
            Node::Unary(Unary::IsNull(neg), x) => {
                if let Node::Name(s) = &**x {
                    Some(Expr::IsNull(local(s)?, *neg))
                } else {
                    None
                }
            }
            _ => None,
        }
    }
}

impl Runtime<'_> {
    fn eval(&mut self, node: &Node, frame: &Frame<'_>) -> Result<Scalar> {
        node.evaluate(&mut Eval {
            rt: self,
            frame,
            group: None,
        })
    }
    fn matches(&mut self, test: Option<&Node>, frame: &Frame<'_>) -> Result<bool> {
        if let Some(node) = test {
            return Ok(truth(&self.eval(node, frame)?) == Some(true));
        }
        Ok(true)
    }
    fn source(
        &mut self,
        s: &Source,
        predicate: Option<&Node>,
        outer: Option<&Frame<'_>>,
    ) -> Result<Data> {
        let mut data = if let Some(inner) = &s.derived {
            self.query(inner, outer)?
        } else if let Some((_, saved)) = self
            .ctes
            .iter_mut()
            .rev()
            .find(|(n, _)| n.eq_ignore_ascii_case(&s.name))
        {
            let mut rows = Rows::default();
            saved
                .rows
                .visit(|row| rows.push(row.clone(), self.db.work_mem, &mut self.stats))?;
            Data {
                names: saved.names.clone(),
                rows,
            }
        } else {
            let table = self.db.catalog.get(&s.name)?;
            let plan = Plan::bind(table, predicate.and_then(|e| e.pushdown(&s.alias)), None)?;
            let mut rows = Rows::default();
            let mut metrics = Metrics::default();
            if self.mode != SelectMode::Explain {
                let start = self.db.pool.page_visits();
                let tree = BPlusTree::open(table.root, table.order);
                for row in scan(
                    &mut self.db.pool,
                    &tree,
                    table,
                    &plan,
                    &mut metrics.scan,
                    self.mode == SelectMode::Analyze,
                ) {
                    rows.push(row?, self.db.work_mem, &mut self.stats)?;
                }
                metrics.pages = self.db.pool.page_visits() - start;
            }
            if self.stats.table.is_none() {
                self.stats.table = Some(table.name.clone());
                self.stats.plan = plan.name().into();
            }
            self.stats.scanned_rows += metrics.scan.scanned;
            self.stats.estimated_cost += plan.cost;
            if self.plans.len() < 64 {
                self.plans.push(metrics.input(&plan, self.mode));
            }
            Data {
                names: table.columns.iter().map(|c| c.name.clone()).collect(),
                rows,
            }
        };
        if !s.alias.is_empty() {
            for name in &mut data.names {
                *name = format!("{}.{}", s.alias, name);
            }
        }
        Ok(data)
    }

    fn inputs(&mut self, q: &Query, outer: Option<&Frame<'_>>) -> Result<Data> {
        let mut data = Data::default();
        if q.sources.is_empty() {
            if self.mode != SelectMode::Explain {
                data.rows.push(vec![], self.db.work_mem, &mut self.stats)?;
            }
        } else {
            data = self.source(
                &q.sources[0],
                if q.sources.len() == 1 {
                    q.filter.as_ref()
                } else {
                    None
                },
                outer,
            )?;
        }
        for (i, s) in q.sources.iter().enumerate().skip(1) {
            ensure!(
                !q.sources[..i]
                    .iter()
                    .any(|p| p.alias.eq_ignore_ascii_case(&s.alias)),
                "duplicate source alias"
            );
            let mut right = self.source(s, None, outer)?;
            data.names.extend(right.names);
            let test = s.on.as_ref().context("JOIN requires ON")?;
            test.validate(
                &Frame {
                    names: &data.names,
                    row: &[],
                    parent: outer,
                },
                false,
            )?;
            let mut joined = Rows::default();
            for row in data.rows.stream()? {
                let mut left = row?;
                let width = left.len();
                let mut hit = false;
                right.rows.visit(|r| {
                    left.extend(r.iter().cloned());
                    if self.matches(
                        Some(test),
                        &Frame {
                            names: &data.names,
                            row: &left,
                            parent: outer,
                        },
                    )? {
                        joined.push(left.clone(), self.db.work_mem, &mut self.stats)?;
                        hit = true;
                    }
                    left.truncate(width);
                    Ok(())
                })?;
                if s.left && !hit {
                    left.resize(data.names.len(), Null);
                    joined.push(left, self.db.work_mem, &mut self.stats)?;
                }
            }
            self.stats.plan = "NESTED_LOOP_JOIN".into();
            data.rows = joined;
        }
        if let Some(filter) = &q.filter {
            filter.validate(
                &Frame {
                    names: &data.names,
                    row: &[],
                    parent: outer,
                },
                false,
            )?;
            let mut rows = Rows::default();
            for row in data.rows.stream()? {
                let row = row?;
                if self.matches(
                    Some(filter),
                    &Frame {
                        names: &data.names,
                        row: &row,
                        parent: outer,
                    },
                )? {
                    rows.push(row, self.db.work_mem, &mut self.stats)?;
                }
            }
            data.rows = rows;
        }
        Ok(data)
    }
}

//The spill sorter orders adjacent group members. Reusable Rows limits a
//single skewed group's resident size, even when it spans many sort runs.
fn same(a: &[Scalar], b: &[Scalar]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| order(x, y).is_eq())
}

impl Runtime<'_> {
    fn project(
        &mut self,
        q: &Query,
        frame: &Frame<'_>,
        mut group: Option<&mut Rows>,
        out: &mut Data,
    ) -> Result<()> {
        let mut row = Vec::new();
        for (node, _) in &q.fields {
            if let Node::Star(qual) = node {
                for (name, v) in frame.names.iter().zip(frame.row) {
                    if selected(name, qual) {
                        row.push(v.clone());
                    }
                }
            } else {
                let mut ctx = Eval {
                    rt: self,
                    frame,
                    group: group.as_deref_mut(),
                };
                row.push(node.evaluate(&mut ctx)?);
            }
        }
        let lookup = |n: &str| -> Result<Option<usize>> {
            if let Some(i) = resolve(&out.names, n)? {
                return Ok(Some(i));
            }
            Ok(None)
        };
        let mut sorts = vec![];
        if let Some(test) = &q.having {
            let aliases = Frame {
                names: &out.names,
                row: &row,
                parent: Some(frame),
            };
            let mut ctx = Eval {
                rt: self,
                frame,
                group: group.as_deref_mut(),
            };
            let value = test.evaluate(&mut Aliases {
                ctx: &mut ctx,
                aliases: &aliases,
            })?;
            if truth(&value) != Some(true) {
                return Ok(());
            }
        }
        for (node, _) in &q.order {
            match node {
                Node::Name(n) if lookup(n)?.is_some() => {
                    sorts.push(row[lookup(n)?.unwrap()].clone());
                }
                Node::Value(Int(n)) => {
                    ensure!(
                        *n > 0 && (*n as usize) <= row.len(),
                        "invalid ORDER BY position"
                    );
                    sorts.push(row[*n as usize - 1].clone());
                }
                _ => {
                    let mut ctx = Eval {
                        rt: self,
                        frame,
                        group: group.as_deref_mut(),
                    };
                    sorts.push(node.evaluate(&mut ctx)?);
                }
            }
        }
        row.extend(sorts);
        out.rows.push(row, self.db.work_mem, &mut self.stats)
    }

    fn query(&mut self, q: &Query, outer: Option<&Frame<'_>>) -> Result<Data> {
        let old_len = self.ctes.len();
        for (name, fields, select) in &q.ctes {
            ensure!(
                !self.ctes[old_len..]
                    .iter()
                    .any(|(n, _)| n.eq_ignore_ascii_case(name)),
                "duplicate WITH name"
            );
            let mut d = self.query(select, outer)?;
            if !fields.is_empty() {
                ensure!(fields.len() == d.names.len(), "wrong number of CTE columns");
                d.names.clone_from(fields);
            }
            self.ctes.push((name.clone(), d));
        }
        let data = self.inputs(q, outer)?;
        let frame = Frame {
            names: &data.names,
            row: &[],
            parent: outer,
        };
        let mut out = Data::default();
        let mut grouped = !q.groups.is_empty();
        for g in &q.groups {
            g.validate(&frame, false)?;
        }
        for (node, alias) in &q.fields {
            if let Node::Star(qual) = node {
                let start = out.names.len();
                for name in &data.names {
                    if selected(name, qual) {
                        out.names.push(name.rsplit('.').next().unwrap().to_owned());
                    }
                }
                ensure!(out.names.len() > start, "unknown wildcard");
            } else {
                grouped |= node.validate(&frame, true)?;
                out.names
                    .push(alias.clone().unwrap_or_else(|| node.label()));
            }
        }
        let aliases = Frame {
            names: &out.names,
            row: &[],
            parent: Some(&frame),
        };
        if let Some(n) = &q.having {
            grouped |= n.validate(&aliases, true)?;
        }
        for (node, _) in &q.order {
            grouped |= node.validate(&aliases, true)?;
        }
        ensure!(grouped || q.having.is_none(), "HAVING requires aggregation");
        if self.mode == SelectMode::Explain {
            self.ctes.truncate(old_len);
            return Ok(out);
        }
        if grouped {
            let width = data.names.len();
            let group_order = (width..width + q.groups.len())
                .map(|i| (i, false))
                .collect::<Vec<_>>();
            let mut input = Rows::default();
            if q.groups.is_empty() {
                input = data.rows;
            } else {
                for item in data.rows.stream()? {
                    let mut row = item?;
                    for expr in &q.groups {
                        let v = self.eval(expr, &Frame { row: &row, ..frame })?;
                        row.push(v);
                    }
                    input.push(row, self.db.work_mem, &mut self.stats)?;
                }
                input = spill::sort_rows(
                    input.stream()?,
                    &group_order,
                    None,
                    self.db.work_mem,
                    &mut self.stats,
                )?;
            }
            let mut first: Option<Row> = None;
            let mut group = Rows::default();
            for item in input.stream()? {
                let row = item?;
                if let Some(first_row) = &first {
                    if !same(&first_row[width..], &row[width..]) {
                        self.project(
                            q,
                            &Frame {
                                row: &first_row[..width],
                                ..frame
                            },
                            Some(&mut group),
                            &mut out,
                        )?;
                        group = Rows::default();
                        first = None;
                    }
                }
                if first.is_none() {
                    first = Some(row.clone());
                }
                group.push(row, self.db.work_mem, &mut self.stats)?;
            }
            if first.is_some() || q.groups.is_empty() {
                let row = first.unwrap_or_else(|| vec![Null; width]);
                self.project(
                    q,
                    &Frame {
                        row: &row[..width],
                        ..frame
                    },
                    Some(&mut group),
                    &mut out,
                )?;
            }
        } else {
            for item in data.rows.stream()? {
                self.project(
                    q,
                    &Frame {
                        row: &item?,
                        ..frame
                    },
                    None,
                    &mut out,
                )?;
            }
        }
        let width = out.names.len();
        if q.distinct {
            let by = (0..width).map(|i| (i, false)).collect::<Vec<_>>();
            let mut previous: Option<Row> = None;
            let mut unique = Rows::default();
            for item in spill::sort(
                out.rows.stream()?,
                &by,
                None,
                self.db.work_mem,
                &mut self.stats,
            )? {
                let row = item?;
                if previous
                    .as_ref()
                    .is_none_or(|prev| !same(prev, &row[..width]))
                {
                    previous = Some(row[..width].to_vec());
                    unique.push(row, self.db.work_mem, &mut self.stats)?;
                }
            }
            out.rows = unique;
        }
        if !q.order.is_empty() {
            let by = q
                .order
                .iter()
                .enumerate()
                .map(|(i, (_, desc))| (width + i, *desc))
                .collect::<Vec<_>>();
            out.rows = spill::sort_rows(
                out.rows.stream()?,
                &by,
                q.limit.map(|n| n.saturating_add(q.offset)),
                self.db.work_mem,
                &mut self.stats,
            )?;
        }
        if q.offset != 0 || q.limit.is_some() || !q.order.is_empty() {
            let mut rows = Rows::default();
            for item in out
                .rows
                .stream()?
                .skip(q.offset)
                .take(q.limit.unwrap_or(usize::MAX))
            {
                let mut row = item?;
                row.truncate(width);
                rows.push(row, self.db.work_mem, &mut self.stats)?;
            }
            out.rows = rows;
        }
        self.ctes.truncate(old_len);
        Ok(out)
    }

    fn mutate(&mut self, q: &Query, changes: Option<Vec<(String, Node)>>) -> Result<()> {
        let data = self.inputs(q, None)?;
        let table = &q.sources[0].name;
        let source = self.db.catalog.get(table)?;
        let pk = source.key;
        let key = source.columns[pk].name.clone();
        let mut used = std::collections::HashSet::new();
        let frame = Frame {
            names: &data.names,
            row: &[],
            parent: None,
        };
        let mut targets = vec![];
        for (name, expr) in changes.iter().flatten() {
            let index = source.index(name)?;
            ensure!(used.insert(index), "duplicate assignment to column {name}");
            expr.validate(&frame, false)?;
            targets.push(name.clone());
        }
        //Evaluate every assignment against the original rows before moving
        //any keys. Snapshot predicates and correlated subqueries cannot be
        //retargeted by earlier changes from this statement.
        let mut values = Rows::default();
        for item in data.rows.stream()? {
            let row = item?;
            let mut update = vec![row[pk].clone()];
            for (_, expr) in changes.iter().flatten() {
                update.push(self.eval(expr, &Frame { row: &row, ..frame })?);
            }
            values.push(update, self.db.work_mem, &mut self.stats)?;
        }
        for item in values.stream()? {
            let mut items = item?.into_iter();
            let test = Some(Expr::Compare(
                key.clone(),
                Op::Eq,
                items.next().context("missing primary key")?,
            ));
            let stmt = if changes.is_some() {
                Statement::Update(
                    table.clone(),
                    targets.iter().cloned().zip(items).collect(),
                    test,
                )
            } else {
                Statement::Delete(table.clone(), test)
            };
            let changed = self.db.evaluate(stmt)?.affected;
            ensure!(changed == 1, "source key disappeared during update");
            self.stats.affected += changed;
        }
        Ok(())
    }
}
fn selected(name: &str, qual: &Option<String>) -> bool {
    qual.as_ref().is_none_or(|s| {
        name.split_once('.')
            .is_some_and(|(p, _)| s.eq_ignore_ascii_case(p))
    })
}

struct Aliases<'a, 'b, 'c> {
    ctx: &'a mut Eval<'b, 'c>,
    aliases: &'a Frame<'a>,
}
impl Scope for Aliases<'_, '_, '_> {
    fn field(&mut self, name: &str) -> Result<Scalar> {
        self.aliases.field(name)
    }
    fn subquery(&mut self, q: &Query) -> Result<Vec<Scalar>> {
        self.ctx.subquery(q)
    }
    fn aggregate(&mut self, name: &str, arg: &Node) -> Result<Scalar> {
        self.ctx.aggregate(name, arg)
    }
}

impl Database {
    pub(in crate::sql) fn extended(&mut self, cmd: Command) -> Result<QueryResult> {
        self.extended_with(cmd, Vec::new())
    }

    pub(crate) fn virtual_select(
        &mut self,
        sql: &str,
        views: Vec<crate::sql::VirtualRelation>,
    ) -> Result<QueryResult> {
        let tokens = crate::sql::lexer::lex(sql)?
            .into_iter()
            .map(|(_, t)| t)
            .collect::<Vec<_>>();
        let Statement::Extended(cmd) = parse(&tokens)? else {
            bail!("expected SELECT");
        };
        ensure!(
            !cmd.writes() && cmd.mode == SelectMode::Query,
            "expected SELECT"
        );
        self.extended_with(*cmd, views)
    }

    fn extended_with(
        &mut self,
        cmd: Command,
        views: Vec<crate::sql::VirtualRelation>,
    ) -> Result<QueryResult> {
        let start = Instant::now();
        let visits = self.pool.page_visits();
        let mut rt = Runtime {
            db: self,
            stats: QueryResult::new("CONSTANT", None),
            mode: cmd.mode,
            ctes: vec![],
            plans: vec![],
        };
        for view in views {
            let mut rows = Rows::default();
            for row in view.rows {
                ensure!(row.len() == view.fields.len(), "invalid view row");
                rows.push(row, rt.db.work_mem, &mut rt.stats)?;
            }
            rt.ctes.push((
                view.name,
                Data {
                    names: view.fields,
                    rows,
                },
            ));
        }
        if let Some(changes) = cmd.mutation {
            rt.mutate(&cmd.query, changes)?;
            return Ok(rt.stats);
        }
        let data = rt.query(&cmd.query, None)?;
        let elapsed = start.elapsed().as_secs_f64() * 1e6;
        let pages = rt.db.pool.page_visits() - visits;
        let actual = data.rows.count;
        let mut result = rt.stats;
        let executed = cmd.mode != SelectMode::Explain;
        let estimate = rt.plans.first().map_or(1, |node| node.estimated_rows);
        result.operator = Some(Operator {
            name: "Project".into(),
            details: Some(if cmd.query.distinct {
                "DISTINCT".into()
            } else {
                data.names.join(", ")
            }),
            estimated_rows: estimate,
            actual_rows: executed.then_some(actual),
            pages: executed.then_some(pages),
            elapsed_us: (cmd.mode == SelectMode::Analyze).then_some(elapsed),
            children: rt.plans,
        });
        if cmd.mode == SelectMode::Query {
            result.kind = "query".into();
            result.columns = data.names;
            for item in data.rows.stream()? {
                result
                    .rows
                    .push(item?.iter().map(Scalar::to_json).collect());
            }
        } else {
            use serde_json::json;
            result.kind = if executed { "analyze" } else { "explain" }.into();
            result.columns = vec!["plan".into(), "estimated_rows".into()];
            let mut row = vec![json!(result.plan), json!(estimate)];
            if executed {
                result.columns.extend(
                    ["actual_rows", "scanned_rows", "pages", "elapsed_us"].map(String::from),
                );
                row.extend([
                    json!(actual),
                    json!(result.scanned_rows),
                    json!(pages),
                    json!(elapsed),
                ]);
            }
            result.rows.push(row);
        }
        Ok(result)
    }
}
