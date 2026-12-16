//! PG-facing token boundaries for schema qualification and type hints.
//! The executor still parses and checks the entire resulting SQL statement.
use anyhow::{bail, ensure, Result};

pub(super) fn tokens(sql: &str) -> Result<Vec<String>> {
    let mut out = vec![];
    let mut it = sql.char_indices().peekable();
    while let Some((start, c)) = it.next() {
        match c {
            c if c.is_whitespace() => continue,
            '-' if it.next_if(|(_, c)| *c == '-').is_some() => {
                for (_, c) in it.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
                continue;
            }
            '/' if it.next_if(|(_, c)| *c == '*').is_some() => {
                loop {
                    let Some((_, c)) = it.next() else {
                        bail!("unterminated comment")
                    };
                    if c == '*' && it.next_if(|(_, c)| *c == '/').is_some() {
                        break;
                    }
                }
                continue;
            }
            '\'' | '"' => loop {
                let Some((_, next)) = it.next() else {
                    bail!("unterminated string or identifier")
                };
                if next == c && it.next_if(|(_, n)| *n == c).is_none() {
                    break;
                }
            },
            c if c == '_' || c == '$' || c.is_alphabetic() => {
                while it
                    .next_if(|(_, c)| *c == '_' || c.is_alphanumeric())
                    .is_some()
                {}
            }
            c if c.is_ascii_digit()
                || c == '.' && it.peek().is_some_and(|(_, n)| n.is_ascii_digit()) =>
            {
                while it.next_if(|(_, n)| n.is_ascii_digit()).is_some() {}
                if c != '.' && it.next_if(|(_, n)| *n == '.').is_some() {
                    while it.next_if(|(_, n)| n.is_ascii_digit()).is_some() {}
                }
                if it.next_if(|(_, n)| matches!(n, 'e' | 'E')).is_some() {
                    it.next_if(|(_, n)| matches!(n, '+' | '-'));
                    while it.next_if(|(_, n)| n.is_ascii_digit()).is_some() {}
                }
            }
            _ => {
                it.next_if(|(_, n)| {
                    matches!(
                        (c, *n),
                        ('<', '=' | '>') | ('>', '=') | ('!', '=' | '~') | ('|', '|') | (':', ':')
                    )
                });
            }
        }
        let end = it.peek().map_or(sql.len(), |(i, _)| *i);
        let t = &sql[start..end];
        if c == '"' {
            let name = &t[1..t.len() - 1];
            ensure!(
                name.starts_with(|c: char| c == '_' || c.is_alphabetic())
                    && name.chars().all(|c| c == '_' || c.is_alphanumeric()),
                "unsupported quoted identifier {t}"
            );
            out.push(name.to_owned());
        } else {
            out.push(t.to_owned());
        }
    }
    if out.last().is_some_and(|t| t == ";") {
        out.pop();
    }
    ensure!(!out.iter().any(|t| t == ";"), "expected one statement");
    let mut v = Vec::new();
    let mut i = 0;
    while i < out.len() {
        if out[i].eq_ignore_ascii_case("public") && at(&out, i + 1) == "." {
            i += 2;
        } else {
            v.push(std::mem::take(&mut out[i]));
            i += 1;
        }
    }
    Ok(v)
}
pub(super) fn at(v: &[String], i: usize) -> &str {
    v.get(i).map(String::as_str).unwrap_or("")
}

pub(super) fn is(t: &str, expected: &str) -> bool {
    t.eq_ignore_ascii_case(expected)
}
pub(super) fn fields(v: &[String]) -> Vec<&[String]> {
    let mut parts = vec![];
    let mut depth = 0;
    let mut start = 0;
    for (i, t) in v.iter().enumerate() {
        match t.as_str() {
            "(" => depth += 1,
            ")" => depth -= 1,
            "," if depth == 0 => {
                parts.push(&v[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&v[start..]);
    parts
}
pub(super) fn position(v: &[String], name: &str) -> usize {
    let mut depth = 0;
    for (i, t) in v.iter().enumerate() {
        if depth == 0 && is(t, name) {
            return i;
        }
        if t == "(" {
            depth += 1;
        }
        if t == ")" {
            depth -= 1;
        }
    }
    v.len()
}
