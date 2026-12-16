//! Resolve source names in join order, before any reads. Projection and
//! HAVING operate on a second layout containing group keys and aggregate slots.
use anyhow::{ensure, Context, Result};

use crate::sql::catalog::{Catalog, Column, Table};
use crate::sql::parser::{alias, Expr, Select};
use crate::sql::plan::Plan;

use super::aggregate::Aggregate;
use super::join::Join;

struct Field {
    source: usize,
    qualifier: String,
    column: Column,
}

#[derive(Default)]
pub(super) struct Scope(Vec<Field>);

impl Scope {
    fn include(&mut self, source: usize, qualifier: &str, table: &Table) -> Result<()> {
        ensure!(
            !self
                .0
                .iter()
                .any(|f| f.qualifier.eq_ignore_ascii_case(qualifier)),
            "duplicate table alias {qualifier}"
        );
        self.0
            .extend(table.columns.iter().cloned().map(|column| Field {
                source,
                qualifier: qualifier.into(),
                column,
            }));
        Ok(())
    }

    pub fn index(&self, name: &str) -> Result<usize> {
        let (prefix, column) = name
            .split_once('.')
            .map_or((None, name), |(prefix, col)| (Some(prefix), col));
        let mut indices = self.0.iter().enumerate().filter(|(_, f)| {
            prefix.is_none_or(|p| f.qualifier.eq_ignore_ascii_case(p))
                && f.column.name.eq_ignore_ascii_case(column)
        });
        let (index, _) = indices
            .next()
            .with_context(|| format!("unknown column {name}"))?;
        ensure!(indices.next().is_none(), "ambiguous column {name}");
        Ok(index)
    }

    pub fn column(&self, index: usize) -> &Column {
        &self.0[index].column
    }

    fn resolve(&self, name: &str) -> Result<(usize, Column)> {
        let i = self.index(name)?;
        Ok((i, self.column(i).clone()))
    }

    fn expand(&self, projection: &mut Vec<String>, wildcard: &str) -> Result<()> {
        let qualifier = wildcard.strip_suffix(".*");
        let initial = projection.len();
        for field in &self.0 {
            if qualifier.is_none_or(|p| field.qualifier.eq_ignore_ascii_case(p)) {
                projection.push(format!("{}.{}", field.qualifier, field.column.name));
            }
        }
        ensure!(projection.len() > initial, "unknown wildcard {wildcard}");
        Ok(())
    }
}

pub(super) struct Input<'a> {
    pub table: &'a Table,
    pub alias: String,
    pub plan: Plan,
}

pub(super) struct Bound<'a> {
    pub base: Input<'a>,
    pub joins: Vec<(Join, Input<'a>)>,
    pub filter: Option<Expr<usize>>,
    pub aggregate: Option<Aggregate>,
    pub having: Option<Expr<usize>>,
    pub order: Vec<(usize, bool)>,
    pub columns: Vec<String>,
    pub projection: Vec<usize>,
}

fn conjunction<C>(mut terms: Vec<Expr<C>>) -> Option<Expr<C>> {
    match terms.len() {
        0 => None,
        1 => terms.pop(),
        _ => Some(Expr::And(terms)),
    }
}

//A WHERE term referring to the nullable side of a LEFT JOIN must remain
//above that join. In particular, pushing down IS NULL could create matches.
fn distribute(
    scope: &Scope,
    select: &Select,
    filter: Expr<String>,
    predicates: &mut [Vec<Expr<String>>],
) -> Result<Option<Expr<usize>>> {
    if select.relations.joins.is_empty() {
        predicates[0].push(filter);
        return Ok(None);
    }
    let terms = if let Expr::And(v) = filter {
        v
    } else {
        vec![filter]
    };
    let mut residual = Vec::new();
    for mut term in terms {
        let mut origin: Option<usize> = None;
        let mut local = true;
        let bound = term.clone().resolve(&mut |name| {
            let (i, col) = scope.resolve(name)?;
            let source = scope.0[i].source;
            local &= *origin.get_or_insert(source) == source;
            Ok((i, col))
        })?;
        if let Some(source) =
            origin.filter(|&i| local && (i == 0 || !select.relations.joins[i - 1].left))
        {
            let qualifier = if source == 0 {
                &select.relations.qualifier
            } else {
                &select.relations.joins[source - 1].qualifier
            };
            term.unqualify(qualifier)?;
            predicates[source].push(term);
        } else {
            residual.push(bound);
        }
    }
    Ok(conjunction(residual))
}

pub(super) fn bind<'a>(catalog: &'a Catalog, mut select: Select) -> Result<Bound<'a>> {
    let mut scope = Scope::default();
    let first = catalog.get(&select.table)?;
    scope.include(0, &select.relations.qualifier, first)?;
    let mut steps = Vec::new();
    for (index, join) in select.relations.joins.iter().enumerate() {
        let table = catalog.get(&join.table)?;
        let split = scope.0.len();
        scope.include(index + 1, &join.qualifier, table)?;
        let predicate = join.on.clone().resolve(&mut |name| scope.resolve(name))?;
        steps.push((
            Join::new(predicate, join.left, split, table.columns.len()),
            table,
        ));
    }
    let mut predicates = vec![Vec::new(); steps.len() + 1];
    let filter = if let Some(expr) = select.filter.take() {
        distribute(&scope, &select, expr, &mut predicates)?
    } else {
        None
    };
    let mut input = |i: usize, table: &'a Table| -> Result<Input<'a>> {
        let filter = conjunction(std::mem::take(&mut predicates[i]));
        let alias = if i == 0 {
            select.relations.qualifier.clone()
        } else {
            select.relations.joins[i - 1].qualifier.clone()
        };
        Ok(Input {
            table,
            alias,
            plan: Plan::bind(table, filter, None)?,
        })
    };
    let base = input(0, first)?;
    let mut joins = Vec::new();
    for (i, (join, table)) in steps.into_iter().enumerate() {
        joins.push((join, input(i + 1, table)?));
    }
    let mut aggregate = if select.grouped() {
        Some(Aggregate::new(&scope, &select.relations.groups)?)
    } else {
        None
    };
    let mut resolve = |name: &str| match &mut aggregate {
        Some(agg) => agg.resolve(&scope, name),
        None => scope.resolve(name),
    };

    let mut columns = Vec::new();
    let mut projection = Vec::new();
    let mut expand = |field: &str, label: Option<&str>| -> Result<()> {
        let mut items = Vec::new();
        if field.ends_with('*') {
            scope.expand(&mut items, field)?;
        } else {
            items.push(field.into());
        }
        for name in items {
            let (slot, column) = resolve(&name)?;
            projection.push(slot);
            columns.push(label.unwrap_or(&column.name).to_owned());
        }
        Ok(())
    };
    if select.columns.is_empty() {
        expand("*", None)?;
    }
    for (name, label) in select.columns.iter().zip(&select.aliases) {
        expand(name, label.as_deref())?;
    }

    let having = select
        .relations
        .having
        .map(|e| {
            e.resolve(&mut |field| {
                let name = alias(field, &select.columns, &select.aliases)?.unwrap_or(field);
                resolve(name)
            })
        })
        .transpose()?;
    let order = select
        .order
        .iter()
        .chain(&select.relations.extra_order)
        .map(|(name, desc)| Ok((resolve(name)?.0, *desc)))
        .collect::<Result<Vec<_>>>()?;
    Ok(Bound {
        base,
        joins,
        filter,
        aggregate,
        having,
        order,
        columns,
        projection,
    })
}
