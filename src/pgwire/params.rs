//! Split scripts and locate markers only in SQL code. A bound value is never
//! rescanned for markers. Its literal must be valid for the native SQL lexer.
use super::codec::{format, Payload, LIMIT};
use anyhow::{bail, ensure, Context, Result};

#[derive(Default)]
pub(super) struct Statement {
    pub sql: String,
    pub oids: Vec<u32>,
    markers: Vec<(usize, usize, usize)>,
}
fn cast(name: &str) -> Option<u32> {
    Some(match name.to_ascii_lowercase().as_str() {
        "smallint" | "int2" => 21,
        "integer" | "int" | "int4" => 23,
        "bigint" | "int8" => 20,
        "float4" | "real" => 700,
        "float" | "float8" => 701,
        "text" | "varchar" | "name" => 25,
        "bool" | "boolean" => 16,
        "oid" => 26,
        _ => return None,
    })
}

pub(super) fn split(sql: &str) -> Result<Vec<Statement>> {
    let bytes = sql.as_bytes();
    let mut statements = Vec::new();
    let mut stmt = Statement::default();
    let mut p = 0;
    let mut count = 0;
    while p < bytes.len() {
        let start = p;
        let c = bytes[p];
        p += 1;
        match c {
            b'\'' | b'"' => {
                loop {
                    let next = bytes[p..]
                        .iter()
                        .position(|&x| x == c)
                        .context("unterminated quoted token")?;
                    p += next + 1;
                    if bytes.get(p) != Some(&c) {
                        break;
                    }
                    p += 1;
                }
                stmt.sql.push_str(&sql[start..p]);
            }
            b'-' if bytes.get(p) == Some(&b'-') => {
                p += bytes[p..]
                    .iter()
                    .position(|&x| x == b'\n')
                    .unwrap_or(bytes.len() - p);
                stmt.sql.push(' ');
            }
            b'/' if bytes.get(p) == Some(&b'*') => {
                p += 1;
                p += sql[p..].find("*/").context("unterminated block comment")? + 2;
                stmt.sql.push(' ');
            }
            b';' => {
                if !stmt.sql.trim().is_empty() {
                    statements.push(std::mem::take(&mut stmt));
                }
                ensure!(statements.len() < 16384, "too many statements");
            }
            b'$' => {
                while bytes.get(p).is_some_and(u8::is_ascii_digit) {
                    p += 1;
                }
                let index = sql[start + 1..p]
                    .parse::<usize>()
                    .context("invalid parameter marker")?;
                ensure!((1..=4096).contains(&index), "invalid parameter number");
                count += 1;
                ensure!(count <= 65536, "too many parameter references");
                if stmt.oids.len() < index {
                    stmt.oids.resize(index, 0);
                }
                let pos = stmt.sql.len();
                stmt.sql.push_str(&sql[start..p]);
                stmt.markers.push((pos, stmt.sql.len(), index - 1));
            }
            b':' if bytes.get(p) == Some(&b':') => {
                p += 1;
                let ty = p;
                while bytes.get(p).is_some_and(u8::is_ascii_alphanumeric) {
                    p += 1;
                }
                if let Some(oid) = cast(&sql[ty..p]) {
                    if let Some(&(_, end, idx)) = stmt.markers.last() {
                        if end == stmt.sql.trim_end().len() {
                            stmt.oids[idx] = oid
                        }
                    }
                } else {
                    stmt.sql.push_str(&sql[start..p]);
                }
            }
            _ => {
                let ch = sql[start..].chars().next().unwrap();
                stmt.sql.push(ch);
                p = start + ch.len_utf8();
            }
        }
    }
    if !stmt.sql.trim().is_empty() {
        statements.push(stmt)
    }
    Ok(statements)
}

fn literal(oid: u32, bytes: &[u8], binary: bool) -> Result<String> {
    let text = || std::str::from_utf8(bytes);
    let float = |x: f64| -> Result<String> {
        ensure!(x.is_finite(), "expected finite parameter");
        Ok(format!("{x:e}"))
    };
    macro_rules! number {
        ($ty:ty) => {
            if binary {
                <$ty>::from_be_bytes(bytes.try_into()?)
            } else {
                text()?.parse::<$ty>()?
            }
        };
    }
    Ok(match oid {
        20 => number!(i64).to_string(),
        21 => number!(i16).to_string(),
        23 => number!(i32).to_string(),
        26 => number!(u32).to_string(),
        700 => return float(f64::from(number!(f32))),
        701 => return float(number!(f64)),
        16 => match bytes {
            b"\x01" | b"true" | b"t" | b"1" => "1".into(),
            b"\x00" | b"false" | b"f" | b"0" => "0".into(),
            _ => bail!("invalid boolean"),
        },
        0 | 18 | 19 | 25 | 1043 | 705 => {
            let s = text()?;
            ensure!(!s.contains('\0'), "embedded zero in text parameter");
            format!("'{}'", s.replace('\'', "''"))
        }
        _ => bail!("unsupported parameter type {oid}"),
    })
}

impl Statement {
    //A projected parameter keeps its declared type even when NULL or small
    //enough to fit in a shorter integer than its declared wire representation.
    pub fn direct_types(&self, columns: &mut [(String, u32)]) {
        if self.markers.is_empty() {
            return;
        }
        let Some((keyword, body)) = self.sql.trim().split_once(char::is_whitespace) else {
            return;
        };
        if !keyword.eq_ignore_ascii_case("select") || body.split(',').count() != columns.len() {
            return;
        }
        for (item, (_, oid)) in body.split(',').zip(columns) {
            let mut words = item.split_whitespace();
            let Some(index) = words
                .next()
                .and_then(|w| w.strip_prefix('$'))
                .and_then(|s| s.parse::<usize>().ok())
                .and_then(|n| n.checked_sub(1))
            else {
                continue;
            };
            if words
                .next()
                .is_some_and(|w| !w.eq_ignore_ascii_case("as") && !w.eq_ignore_ascii_case("from"))
            {
                continue;
            }
            if let Some(typed) = self.oids.get(index) {
                *oid = *typed;
            }
        }
    }
    pub fn preview(&self) -> Result<String> {
        let params = self
            .oids
            .iter()
            .map(|oid| {
                match oid {
                    20 | 21 | 23 | 26 | 16 => "0",
                    700 | 701 => "0.0",
                    _ => "''",
                }
                .to_string()
            })
            .collect::<Vec<_>>();
        self.substitute(&params)
    }
    pub fn bind(&self, msg: &mut Payload<'_>) -> Result<String> {
        let formats = msg.formats()?;
        let count = msg.u16()? as usize;
        ensure!(self.oids.len() == count, "wrong number of bind parameters");
        ensure!(
            formats.len() <= 1 || formats.len() == count,
            "wrong number of parameter formats"
        );
        let mut values = Vec::with_capacity(count);
        for (i, &oid) in self.oids.iter().enumerate() {
            let n = msg.i32()?;
            values.push(if n == -1 {
                "NULL".to_string()
            } else {
                literal(
                    oid,
                    msg.take(usize::try_from(n)?)?,
                    format(&formats, i, count)? == 1,
                )?
            });
        }
        self.substitute(&values)
    }
    fn substitute(&self, values: &[String]) -> Result<String> {
        let mut out = String::with_capacity(self.sql.len());
        let mut last = 0;
        for &(start, end, index) in &self.markers {
            out.push_str(&self.sql[last..start]);
            ensure!(
                out.len() + values[index].len() <= LIMIT,
                "expanded statement exceeds limit"
            );
            out.push(' ');
            out.push_str(&values[index]);
            out.push(' ');
            last = end;
        }
        out.push_str(&self.sql[last..]);
        ensure!(out.len() <= LIMIT, "expanded statement exceeds limit");
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn markers_skip_literals_identifiers_and_comments() -> Result<()> {
        let statements = split("SELECT '$2'';$1', \"$3\", $1::int8;-- $9\n SELECT $1 /* $2 */;")?;
        assert_eq!(statements.len(), 2);
        assert_eq!(statements[0].oids, [20]);
        assert_eq!(statements[1].oids, [0]);
        let mut fields = vec![("n".into(), 23), ("p".into(), 25)];
        split("SELECT $1::bigint AS n, $2::float8 AS p")?[0].direct_types(&mut fields);
        assert_eq!((fields[0].1, fields[1].1), (20, 701));
        assert_eq!(
            statements[0].preview()?.trim(),
            "SELECT '$2'';$1', \"$3\",  0"
        );
        assert!(split("SELECT $0").is_err());
        assert!(split("SELECT $4097").is_err());
        assert!(split("SELECT 'unfinished").is_err());
        assert_eq!(literal(25, b"a'b$1;--", false)?, "'a''b$1;--'");
        assert!(literal(20, b"1;DROP TABLE a", false).is_err());
        Ok(())
    }
}
