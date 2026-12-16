//! Left-deep enumeration on a bound inner-join graph. A state represents a
//! connected subset. Logical offsets were resolved before any reordering.
use super::bind::{Bound, Input};
use super::join::Join;
use crate::sql::{lexer::Op, parser::Expr};

struct Term {
    expr: Expr<usize>,
    sources: usize,
    equality: Option<f64>,
}

fn slots(expr: &mut Expr<usize>, f: &mut impl FnMut(&mut usize)) {
    match expr {
        Expr::Compare(a, ..) | Expr::IsNull(a, _) => f(a),
        Expr::Columns(a, _, b) => {
            f(a);
            f(b);
        }
        Expr::And(parts) | Expr::Or(parts) => {
            for part in parts {
                slots(part, f);
            }
        }
        Expr::Not(arg) => slots(arg, f),
        Expr::Literal(..) | Expr::LiteralNull(..) => {}
    }
}

fn split(expr: &Expr<usize>, terms: &mut Vec<Expr<usize>>) {
    if let Expr::And(children) = expr {
        for e in children {
            split(e, terms);
        }
    } else {
        terms.push(expr.clone());
    }
}

struct Field {
    owner: usize,
    local: usize,
    ndv: usize,
    present: f64,
}

fn fields(inputs: &[&Input<'_>]) -> Vec<Field> {
    let mut fields = vec![];
    for (owner, input) in inputs.iter().enumerate() {
        let t = input.table;
        for local in 0..t.columns.len() {
            let stats = t.stats.as_ref().and_then(|s| s.columns.get(local));
            let (ndv, present) = match stats {
                Some(col) => (
                    col.ndv,
                    t.rows.saturating_sub(col.nulls) as f64 / t.rows.max(1) as f64,
                ),
                None if local == t.key => (t.rows, 1.),
                None => ((t.rows as f64).sqrt().ceil() as usize, 1.),
            };
            fields.push(Field {
                owner,
                local,
                ndv,
                present,
            });
        }
    }
    fields
}

impl Term {
    fn bind(mut expr: Expr<usize>, fields: &[Field]) -> Self {
        let mut sources = 0;
        slots(&mut expr, &mut |i| sources |= 1 << fields[*i].owner);
        let equality = match expr {
            Expr::Columns(i, Op::Eq, j) if fields[i].owner != fields[j].owner => {
                let (a, b) = (&fields[i], &fields[j]);
                Some(a.present * b.present / a.ndv.max(b.ndv).max(1) as f64)
            }
            _ => None,
        };
        Self {
            expr,
            sources,
            equality,
        }
    }
}

#[derive(Clone, Copy)]
struct Step {
    cost: f64,
    rows: f64,
    last: usize,
}

//Only extend connected prefixes. A table scan is paid once in every
//permutation. Compare hash input and output work, retaining fractional rows
//until the physical operator receives its integer estimate.
fn search(inputs: &[&Input<'_>], terms: &[Term]) -> Option<Vec<(usize, usize)>> {
    let size = 1 << inputs.len();
    let mut best = vec![None; size];
    for (i, src) in inputs.iter().enumerate() {
        best[1 << i] = Some(Step {
            cost: 0.,
            rows: src.plan.filtered_rows as f64,
            last: i,
        });
    }
    for mask in 1..size {
        let Some(state) = best[mask] else { continue };
        for (i, input) in inputs.iter().enumerate() {
            let next = mask | 1 << i;
            if next == mask {
                continue;
            }
            let Some(factor) = terms
                .iter()
                .filter(|term| term.sources & mask != 0 && term.sources & (1 << i) != 0)
                .filter_map(|term| term.equality)
                .reduce(|a, b| a * b)
            else {
                continue;
            };
            let rhs = input.plan.filtered_rows as f64;
            let rows = (state.rows * rhs * factor).min(usize::MAX as f64);
            let cost = state.cost + state.rows + rhs + rows;
            if best[next].is_none_or(|prev| cost < prev.cost) {
                best[next] = Some(Step {
                    cost,
                    rows,
                    last: i,
                });
            }
        }
    }
    let mut path = vec![];
    let mut mask = size - 1;
    while mask != 0 {
        let step = best[mask]?;
        path.push((step.last, step.rows.ceil() as usize));
        mask ^= 1 << step.last;
    }
    path.reverse();
    Some(path)
}

//Compute swaps once. Applying them as the final join emits a row keeps
//wildcards, aggregate arguments, remaining predicates and ORDER BY in
//their original layout without allocating a second copy of the row.
fn restore(mut positions: Vec<usize>) -> Vec<(usize, usize)> {
    let mut swaps = vec![];
    for i in 0..positions.len() {
        while positions[i] != i {
            let j = positions[i];
            swaps.push((i, j));
            positions.swap(i, j);
        }
    }
    swaps.reverse();
    swaps
}

pub(super) fn optimize(bound: &mut Bound<'_>) {
    let count = bound.joins.len() + 1;
    if !(2..=10).contains(&count) || bound.joins.iter().any(|(j, _)| j.outer) {
        return;
    }
    let inputs: Vec<_> = std::iter::once(&bound.base)
        .chain(bound.joins.iter().map(|(_, i)| i))
        .collect();
    if inputs.iter().all(|i| i.table.stats.is_none()) {
        return;
    }
    let fields = fields(&inputs);
    let mut conjuncts = vec![];
    for (join, _) in &bound.joins {
        split(&join.predicate, &mut conjuncts);
    }
    let mut terms: Vec<_> = conjuncts
        .into_iter()
        .map(|e| Term::bind(e, &fields))
        .collect();
    let Some(path) = search(&inputs, &terms) else {
        return;
    };
    let sequence = path
        .iter()
        .map(|&(i, _)| inputs[i].alias.as_str())
        .collect::<Vec<_>>()
        .join(" → ");
    let mut offsets = vec![0; count];
    let mut boundary = 0;
    for &(i, _) in &path {
        offsets[i] = boundary;
        boundary += inputs[i].table.columns.len();
    }
    let physical: Vec<_> = fields.iter().map(|f| offsets[f.owner] + f.local).collect();
    let mut remaining: Vec<_> = std::mem::take(&mut bound.joins)
        .into_iter()
        .map(|(_, input)| Some(input))
        .collect();
    let first = path[0].0;
    let mut initial = if first == 0 {
        None
    } else {
        Some(std::mem::replace(
            &mut bound.base,
            remaining[first - 1].take().unwrap(),
        ))
    };
    let mut seen = 1 << first;
    for &(i, rows) in &path[1..] {
        seen |= 1 << i;
        let (available, later): (Vec<_>, Vec<_>) =
            terms.into_iter().partition(|t| t.sources & !seen == 0);
        terms = later;
        let mut predicate = Expr::And(available.into_iter().map(|t| t.expr).collect());
        slots(&mut predicate, &mut |slot| *slot = physical[*slot]);
        let input = if i == 0 {
            initial.take().unwrap()
        } else {
            remaining[i - 1].take().unwrap()
        };
        let mut join = Join::new(predicate, false, offsets[i], input.table.columns.len());
        join.cardinality = Some(rows);
        bound.joins.push((join, input));
    }
    debug_assert!(terms.is_empty());
    let final_join = &mut bound.joins.last_mut().unwrap().0;
    final_join.layout = restore(physical);
    final_join.sequence = Some(sequence);
}
