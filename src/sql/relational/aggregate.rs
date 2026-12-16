//! Group keys and aggregate states occupy separate slots. Expressions used by
//! HAVING and ORDER BY share the same states as SELECT, even when not projected.
use std::collections::HashMap;

use anyhow::{bail, ensure, Result};

use crate::btree::key;
use crate::sql::catalog::{Column, Kind, Row, Scalar};
use crate::sql::spill::{fanout, sort, Rows};
use crate::sql::QueryResult;
use std::mem::size_of;

use super::bind::Scope;

#[derive(Clone, Copy, PartialEq)]
enum Function {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

#[derive(PartialEq)]
struct Call {
    function: Function,
    input: Option<usize>,
}

pub(super) struct Aggregate {
    keys: Vec<usize>,
    calls: Vec<Call>,
}

impl Aggregate {
    pub fn new(scope: &Scope, groups: &[String]) -> Result<Self> {
        let keys = groups
            .iter()
            .map(|name| scope.index(name))
            .collect::<Result<_>>()?;
        Ok(Self {
            keys,
            calls: Vec::new(),
        })
    }

    pub fn resolve(&mut self, scope: &Scope, name: &str) -> Result<(usize, Column)> {
        let Some((op, argument)) = name.split_once('(') else {
            let i = scope.index(name)?;
            let Some(position) = self.keys.iter().position(|&k| k == i) else {
                bail!("column {name} must appear in GROUP BY or an aggregate");
            };
            return Ok((position, scope.column(i).clone()));
        };
        let argument = argument.trim_end_matches(')');
        let input = (argument != "*")
            .then(|| scope.index(argument))
            .transpose()?;
        let input_kind = input.map(|i| scope.column(i).kind).unwrap_or(Kind::Int);
        let (function, kind) = match op {
            "COUNT" => (Function::Count, Kind::Int),
            "SUM" | "AVG" if input_kind == Kind::Text => bail!("{op} requires a numeric argument"),
            "SUM" => (Function::Sum, input_kind),
            "AVG" => (Function::Avg, Kind::Float),
            "MIN" => (Function::Min, input_kind),
            "MAX" => (Function::Max, input_kind),
            _ => bail!("unknown aggregate {op}"),
        };
        let call = Call { function, input };
        let position = self
            .calls
            .iter()
            .position(|other| *other == call)
            .unwrap_or_else(|| {
                self.calls.push(call);
                self.calls.len() - 1
            });
        Ok((
            self.keys.len() + position,
            Column {
                name: name.into(),
                kind,
                primary: false,
                not_null: function == Function::Count,
            },
        ))
    }

    pub fn estimate(&self, input: usize) -> usize {
        if self.keys.is_empty() {
            1
        } else {
            input.div_ceil(3)
        }
    }

    pub fn details(&self) -> String {
        format!(
            "HashAggregate • {} group keys • {} accumulators",
            self.keys.len(),
            self.calls.len()
        )
    }

    fn values(&self, row: &Row) -> Row {
        self.keys.iter().map(|&i| row[i].clone()).collect()
    }

    fn charge(&self, input: &Rows) -> usize {
        //Upper bound for distinct groups plus copied keys, hash buckets and
        //potentially repeated MIN/MAX text fields.
        let extrema = self
            .calls
            .iter()
            .filter(|call| matches!(call.function, Function::Min | Function::Max))
            .count();
        input.weight.saturating_mul(2 + extrema).saturating_add(
            input
                .count
                .saturating_mul(self.calls.len() * size_of::<State>()),
        )
    }

    pub fn run(&self, input: Rows, budget: usize, stats: &mut QueryResult) -> Result<Rows> {
        let mut out = Rows::default();
        let cap = budget / 2;
        let parts = if self.keys.is_empty() {
            1
        } else {
            fanout(self.charge(&input), cap)
        };
        if parts == 1 {
            self.hash(input, &mut out, cap, stats)?;
        } else {
            let partitions =
                input.partition(parts, |r| Some(key::encode(&self.values(r))), stats)?;
            for rows in partitions {
                if self.charge(&rows) <= cap {
                    self.hash(rows, &mut out, cap, stats)?;
                } else {
                    self.ordered(rows, &mut out, cap, stats)?;
                }
            }
        }
        Ok(out)
    }

    fn finish(&self, mut keys: Row, states: Vec<State>) -> Result<Row> {
        for (state, call) in states.into_iter().zip(&self.calls) {
            keys.push(state.finish(call.function)?);
        }
        Ok(keys)
    }

    fn hash(&self, input: Rows, out: &mut Rows, cap: usize, stats: &mut QueryResult) -> Result<()> {
        let mut slots: HashMap<Vec<u8>, usize> = HashMap::new();
        let mut groups = Vec::new();
        let group = |key: Row| (key, vec![State::default(); self.calls.len()]);
        //One global group exists even for zero input rows.
        if self.keys.is_empty() {
            groups.push(group(Vec::new()));
        }
        for item in input.stream()? {
            let row = item?;
            let slot = if self.keys.is_empty() {
                0
            } else {
                let values = self.values(&row);
                *slots.entry(key::encode(&values)).or_insert_with(|| {
                    groups.push(group(values));
                    groups.len() - 1
                })
            };
            for (state, call) in groups[slot].1.iter_mut().zip(&self.calls) {
                state.update(call, &row)?;
            }
        }
        drop(slots);
        for (keys, states) in groups {
            out.push(self.finish(keys, states)?, cap / 4, stats)?;
        }
        Ok(())
    }

    //Oversized or skewed partitions use stable external ordering. Only the
    //current group remains in memory, even when every row shares a key.
    fn ordered(
        &self,
        input: Rows,
        out: &mut Rows,
        cap: usize,
        stats: &mut QueryResult,
    ) -> Result<()> {
        let order = self.keys.iter().map(|&i| (i, false)).collect::<Vec<_>>();
        let mut previous = None;
        let mut states = vec![State::default(); self.calls.len()];
        for item in sort(input.stream()?, &order, None, cap, stats)? {
            let row = item?;
            let keys = self.values(&row);
            if previous.as_ref() != Some(&keys) {
                if let Some(old) = previous.replace(keys) {
                    out.push(self.finish(old, states)?, cap / 4, stats)?;
                    states = vec![State::default(); self.calls.len()];
                }
            }
            for (state, call) in states.iter_mut().zip(&self.calls) {
                state.update(call, &row)?;
            }
        }
        if let Some(keys) = previous {
            out.push(self.finish(keys, states)?, cap / 4, stats)?;
        }
        Ok(())
    }
}
#[derive(Default, Clone)]
struct State {
    count: i64,
    integer: i128,
    float: f64,
    extremum: Option<Scalar>,
    floating: bool,
}

impl State {
    fn update(&mut self, call: &Call, row: &Row) -> Result<()> {
        let Some(i) = call.input else {
            self.count += 1;
            return Ok(());
        };
        let value = &row[i];
        if matches!(value, Scalar::Null) {
            return Ok(());
        }
        self.count += 1;
        match call.function {
            Function::Count => {}
            Function::Sum | Function::Avg => match value {
                Scalar::Int(n) => self.integer += i128::from(*n),
                Scalar::Float(n) => {
                    self.floating = true;
                    self.float += n;
                    ensure!(self.float.is_finite(), "FLOAT aggregate overflow");
                }
                _ => bail!("non-numeric input to aggregate"),
            },
            Function::Min | Function::Max => {
                if self.extremum.as_ref().is_none_or(|v| {
                    let cmp = value.compare(v);
                    if call.function == Function::Min {
                        cmp.is_lt()
                    } else {
                        cmp.is_gt()
                    }
                }) {
                    self.extremum = Some(value.clone());
                }
            }
        }
        Ok(())
    }

    fn finish(self, function: Function) -> Result<Scalar> {
        Ok(match function {
            Function::Count => Scalar::Int(self.count),
            _ if self.count == 0 => Scalar::Null,
            Function::Min | Function::Max => self.extremum.unwrap_or(Scalar::Null),
            Function::Avg => {
                let total = if self.floating {
                    self.float
                } else {
                    self.integer as f64
                };
                Scalar::Float(total / self.count as f64)
            }
            Function::Sum if self.floating => Scalar::Float(self.float),
            Function::Sum => Scalar::Int(
                self.integer
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("INT SUM overflow"))?,
            ),
        })
    }
}
