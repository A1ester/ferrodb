use super::*;
use std::cmp::Ordering;
use Scalar::{Float, Int, Null, Text};

pub(super) trait Scope {
    fn field(&mut self, name: &str) -> Result<Scalar>;
    fn aggregate(&mut self, _name: &str, _arg: &Node) -> Result<Scalar> {
        bail!("aggregate outside grouped query")
    }
    fn subquery(&mut self, _query: &Query) -> Result<Vec<Scalar>> {
        bail!("subquery not permitted here")
    }
}

fn flag(v: bool) -> Scalar {
    Int(i64::from(v))
}
pub(super) fn truth(v: &Scalar) -> Option<bool> {
    match v {
        Null => None,
        Int(i) => Some(*i != 0),
        Float(f) => Some(*f != 0.),
        Text(s) => Some(s.parse::<f64>().unwrap_or(0.) != 0.),
    }
}
fn boolean(a: Scalar, b: Scalar, and: bool) -> Scalar {
    match (truth(&a), truth(&b)) {
        (Some(x), Some(y)) => flag(if and { x && y } else { x || y }),
        (Some(x), _) | (_, Some(x)) if x != and => flag(x),
        _ => Null,
    }
}
fn int_float(x: i64, y: f64) -> Ordering {
    if y >= 9223372036854775808.0 {
        return Ordering::Less;
    }
    x.cmp(&(y as i64))
        .then_with(|| (x as f64).partial_cmp(&y).unwrap())
}
pub(in crate::sql) fn order(a: &Scalar, b: &Scalar) -> Ordering {
    match (a, b) {
        (Int(x), Float(y)) => int_float(*x, *y),
        (Float(x), Int(y)) => int_float(*y, *x).reverse(),
        (Text(_), Int(_) | Float(_)) => Ordering::Greater,
        (Int(_) | Float(_), Text(_)) => Ordering::Less,
        _ => a.compare(b),
    }
}
fn compare(a: &Scalar, op: Op, b: &Scalar) -> Scalar {
    if matches!(a, Null) || matches!(b, Null) {
        return Null;
    }
    let cmp = order(a, b);
    flag(match op {
        Op::Eq => cmp.is_eq(),
        Op::Ne => cmp.is_ne(),
        Op::Lt => cmp.is_lt(),
        Op::Le => cmp.is_le(),
        Op::Gt => cmp.is_gt(),
        Op::Ge => cmp.is_ge(),
    })
}

fn text(s: Scalar) -> String {
    match s {
        Text(t) => t,
        Float(v) => format!("{v:?}"),
        Int(i) => i.to_string(),
        Null => String::new(),
    }
}

//Backtrack to the last percent wildcard only. Underscore consumes one
//Unicode scalar and case folding follows SQLite's default ASCII rules.
fn like(s: String, p: String) -> bool {
    let s = s.chars().collect::<Vec<_>>();
    let p = p.chars().collect::<Vec<_>>();
    let (mut i, mut j) = (0, 0);
    let mut last = None;
    while i < s.len() {
        match p.get(j) {
            Some('%') => {
                j += 1;
                last = Some((i, j));
            }
            Some(&c) if c == '_' || c.eq_ignore_ascii_case(&s[i]) => {
                i += 1;
                j += 1;
            }
            _ => {
                if let Some((start, next)) = last {
                    i = start + 1;
                    j = next;
                    last = Some((i, j));
                } else {
                    return false;
                }
            }
        }
    }
    p[j..].iter().all(|&c| c == '%')
}

pub(super) fn numeric(a: &Scalar) -> Result<f64> {
    match a {
        Int(x) => Ok(*x as f64),
        Float(x) => Ok(*x),
        _ => bail!("expected numeric operand"),
    }
}
pub(super) fn finite(x: f64) -> Result<Scalar> {
    ensure!(x.is_finite(), "FLOAT overflow");
    Ok(Float(x))
}
fn binary(op: Binary, a: Scalar, b: Scalar) -> Result<Scalar> {
    use Binary::*;
    Ok(match op {
        And | Or => boolean(a, b, matches!(op, And)),
        _ if a == Null || b == Null => Null,
        Compare(test) => compare(&a, test, &b),
        Like => flag(like(text(a), text(b))),
        Concat => Text(text(a) + &text(b)),
        _ => {
            if let (Int(x), Int(y)) = (&a, &b) {
                let val = match op {
                    Add => x.checked_add(*y),
                    Sub => x.checked_sub(*y),
                    Mul => x.checked_mul(*y),
                    Div if *y == 0 => return Ok(Null),
                    Div => x.checked_div(*y),
                    Rem => {
                        return Ok(if *y == 0 {
                            Null
                        } else {
                            Int(x.wrapping_rem(*y))
                        })
                    }
                    _ => unreachable!(),
                };
                if let Some(v) = val {
                    return Ok(Int(v));
                }
            }
            let (x, y) = (numeric(&a)?, numeric(&b)?);
            match op {
                Add => finite(x + y)?,
                Sub => finite(x - y)?,
                Mul => finite(x * y)?,
                Div if y == 0. => Null,
                Div => finite(x / y)?,
                Rem if y as i64 == 0 => Null,
                Rem => Float((x as i64).wrapping_rem(y as i64) as f64),
                _ => unreachable!(),
            }
        }
    })
}

impl Node {
    pub(super) fn evaluate(&self, scope: &mut dyn Scope) -> Result<Scalar> {
        Ok(match self {
            Self::Name(name) => scope.field(name)?,
            Self::Star(_) => bail!("wildcard in scalar expression"),
            Self::Value(v) => v.clone(),
            Self::Query(q) => scope.subquery(q)?.into_iter().next().unwrap_or(Null),
            Self::Call(name, arg) => scope.aggregate(name, arg)?,
            Self::Unary(op, node) => {
                let v = node.evaluate(scope)?;
                match op {
                    Unary::IsNull(neg) => flag((v == Null) != *neg),
                    Unary::Not => truth(&v).map_or(Null, |x| flag(!x)),
                    Unary::Plus => v,
                    Unary::Minus => binary(Binary::Sub, Int(0), v)?,
                }
            }
            Self::Binary(op, a, b) => {
                let a = a.evaluate(scope)?;
                match (op, truth(&a)) {
                    (Binary::And, Some(false)) => Int(0),
                    (Binary::Or, Some(true)) => Int(1),
                    _ => binary(*op, a, b.evaluate(scope)?)?,
                }
            }
            Self::Between(x, lo, hi) => {
                let v = x.evaluate(scope)?;
                boolean(
                    compare(&v, Op::Ge, &lo.evaluate(scope)?),
                    compare(&v, Op::Le, &hi.evaluate(scope)?),
                    true,
                )
            }
            Self::In(x, items) => {
                let v = x.evaluate(scope)?;
                let mut found = Int(0);
                if let [Self::Query(q)] = items.as_slice() {
                    for partner in scope.subquery(q)? {
                        found = boolean(found, compare(&v, Op::Eq, &partner), false);
                        if found == Int(1) {
                            break;
                        }
                    }
                } else {
                    for item in items {
                        found = boolean(found, compare(&v, Op::Eq, &item.evaluate(scope)?), false);
                        if found == Int(1) {
                            break;
                        }
                    }
                }
                found
            }
            Self::Case(base, arms, other) => {
                let base = base.as_ref().map(|test| test.evaluate(scope)).transpose()?;
                for (test, output) in arms {
                    let test = test.evaluate(scope)?;
                    let matches = if let Some(v) = &base {
                        compare(v, Op::Eq, &test) == Int(1)
                    } else {
                        truth(&test) == Some(true)
                    };
                    if matches {
                        return output.evaluate(scope);
                    }
                }
                if let Some(value) = other {
                    value.evaluate(scope)?
                } else {
                    Null
                }
            }
        })
    }
    pub(super) fn visit(&self, f: &mut impl FnMut(&Node) -> Result<bool>) -> Result<()> {
        if !f(self)? {
            return Ok(());
        }
        match self {
            Self::Unary(_, a) | Self::Call(_, a) => a.visit(f)?,
            Self::Binary(_, a, b) => {
                a.visit(f)?;
                b.visit(f)?;
            }
            Self::In(a, items) => {
                a.visit(f)?;
                for i in items {
                    i.visit(f)?;
                }
            }
            Self::Between(a, b, c) => {
                a.visit(f)?;
                b.visit(f)?;
                c.visit(f)?;
            }
            Self::Case(base, arms, other) => {
                if let Some(v) = base {
                    v.visit(f)?;
                }
                for (a, b) in arms {
                    a.visit(f)?;
                    b.visit(f)?;
                }
                if let Some(v) = other {
                    v.visit(f)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

struct Simple<'a> {
    names: &'a [String],
    row: &'a [Scalar],
}
impl Scope for Simple<'_> {
    fn field(&mut self, name: &str) -> Result<Scalar> {
        let i = self
            .names
            .iter()
            .position(|n| n.eq_ignore_ascii_case(name))
            .with_context(|| format!("unknown column {name}"))?;
        Ok(self.row.get(i).cloned().unwrap_or(Null))
    }
}
pub(super) fn simple(tokens: &[Token], names: &[String], row: &[Scalar]) -> Result<Scalar> {
    let node = super::parse::scalar(tokens)?;
    let mut scope = Simple { names, row };
    node.visit(&mut |n| {
        match n {
            Node::Name(name) => {
                scope.field(name)?;
            }
            Node::Call(..) | Node::Query(_) | Node::Star(_) => {
                bail!("invalid constant or CHECK expression")
            }
            _ => {}
        }
        Ok(true)
    })?;
    if row.is_empty() && !names.is_empty() {
        return Ok(Null);
    }
    node.evaluate(&mut scope)
}
