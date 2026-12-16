//! SQL lexer. Positions are UTF-8 byte offsets into the original statement.
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(super) enum Op {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) enum Token {
    Word(String),
    Number(String),
    Text(String),
    Compare(Op),
    Left,
    Right,
    Star,
    Dot,
    Comma,
    Semi,
    Plus,
    Minus,
    Slash,
    Percent,
    Concat,
}

pub(super) fn lex(input: &str) -> Result<Vec<(usize, Token)>> {
    let mut tokens = Vec::new();
    let mut it = input.char_indices().peekable();
    while let Some((start, ch)) = it.next() {
        let token = match ch {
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
                let mut closed = false;
                while let Some((_, c)) = it.next() {
                    if c == '*' && it.next_if(|(_, c)| *c == '/').is_some() {
                        closed = true;
                        break;
                    }
                }
                ensure!(closed, "unterminated comment at byte {start}");
                continue;
            }
            '(' => Token::Left,
            ')' => Token::Right,
            '*' => Token::Star,
            '.' if !it.peek().is_some_and(|(_, c)| c.is_ascii_digit()) => Token::Dot,
            ',' => Token::Comma,
            ';' => Token::Semi,
            '=' => Token::Compare(Op::Eq),
            '<' if it.next_if(|(_, c)| *c == '>').is_some() => Token::Compare(Op::Ne),
            '<' if it.next_if(|(_, c)| *c == '=').is_some() => Token::Compare(Op::Le),
            '>' if it.next_if(|(_, c)| *c == '=').is_some() => Token::Compare(Op::Ge),
            '!' if it.next_if(|(_, c)| *c == '=').is_some() => Token::Compare(Op::Ne),
            '<' => Token::Compare(Op::Lt),
            '>' => Token::Compare(Op::Gt),
            '\'' => {
                let mut value = String::new();
                loop {
                    let (_, c) = it
                        .next()
                        .with_context(|| format!("unterminated string at byte {start}"))?;
                    if c == '\'' && it.next_if(|(_, c)| *c == '\'').is_none() {
                        break;
                    }
                    value.push(c);
                }
                Token::Text(value)
            }
            c if c == '_' || c.is_alphabetic() => {
                while it
                    .next_if(|(_, c)| *c == '_' || c.is_alphanumeric())
                    .is_some()
                {}
                let end = it.peek().map_or(input.len(), |v| v.0);
                Token::Word(input[start..end].to_owned())
            }
            '+' => Token::Plus,
            '-' => Token::Minus,
            '/' => Token::Slash,
            '%' => Token::Percent,
            '|' if it.next_if(|(_, c)| *c == '|').is_some() => Token::Concat,
            '0'..='9' | '.' => {
                while it.next_if(|(_, c)| c.is_ascii_digit()).is_some() {}
                if ch != '.' && it.next_if(|(_, c)| *c == '.').is_some() {
                    while it.next_if(|(_, c)| c.is_ascii_digit()).is_some() {}
                }
                if it.next_if(|(_, c)| matches!(c, 'e' | 'E')).is_some() {
                    it.next_if(|(_, c)| matches!(c, '+' | '-'));
                    while it.next_if(|(_, c)| c.is_ascii_digit()).is_some() {}
                }
                let end = it.peek().map_or(input.len(), |v| v.0);
                Token::Number(input[start..end].to_owned())
            }
            _ => bail!("unexpected character {ch:?} at byte {start}"),
        };
        tokens.push((start, token));
    }
    Ok(tokens)
}
