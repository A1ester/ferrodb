//! Memcomparable fields for typed index columns, followed by an INT row ID.
//! Each field is self-delimiting so a partial tuple defines one prefix range.

use crate::sql::Scalar;
use anyhow::{bail, ensure, Context, Result};

const SIGN: u64 = 1 << 63;
const NULL: u8 = 0;
const INT: u8 = 1;
const FLOAT: u8 = 2;
const TEXT: u8 = 3;

///NULL sorts first. Numeric casts to the indexed column type precede encoding.
pub fn encode(values: &[Scalar]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(9 * values.len());
    for value in values {
        match value {
            Scalar::Null => bytes.push(NULL),
            Scalar::Int(i) => {
                bytes.push(INT);
                bytes.extend_from_slice(&((*i as u64) ^ SIGN).to_be_bytes());
            }
            Scalar::Float(f) => {
                bytes.push(FLOAT);
                //Map both signed zeroes to the same search key.
                let bits = if *f == 0.0 { 0 } else { f.to_bits() };
                let ordered = if bits & SIGN == 0 { bits ^ SIGN } else { !bits };
                bytes.extend_from_slice(&ordered.to_be_bytes());
            }
            Scalar::Text(s) => {
                bytes.push(TEXT);
                for &b in s.as_bytes() {
                    bytes.push(b);
                    if b == 0 {
                        bytes.push(255);
                    }
                }
                bytes.extend_from_slice(&[0, 0]);
            }
        }
    }
    bytes
}

///Smallest exclusive bound above all byte strings beginning with prefix.
pub fn successor(prefix: &[u8]) -> Option<Vec<u8>> {
    let last = prefix.iter().rposition(|b| *b != 255)?;
    let mut end = prefix[..=last].to_vec();
    end[last] += 1;
    Some(end)
}

fn number(bytes: &mut &[u8]) -> Result<u64> {
    let raw = bytes.get(..8).context("truncated numeric key")?;
    *bytes = &bytes[8..];
    Ok(u64::from_be_bytes(raw.try_into()?))
}

pub(super) fn primary_key(bytes: &[u8]) -> Result<i64> {
    let suffix = &bytes[bytes.len().saturating_sub(9)..];
    ensure!(
        suffix.len() == 9 && suffix[0] == INT,
        "missing INT key suffix"
    );
    Ok((number(&mut &suffix[1..])? ^ SIGN) as i64)
}

pub fn decode(mut bytes: &[u8]) -> Result<Vec<Scalar>> {
    let mut values = vec![];
    while let Some((&tag, tail)) = bytes.split_first() {
        bytes = tail;
        values.push(match tag {
            NULL => Scalar::Null,
            INT => Scalar::Int((number(&mut bytes)? ^ SIGN) as i64),
            FLOAT => {
                let encoded = number(&mut bytes)?;
                let f = f64::from_bits(if encoded & SIGN == 0 {
                    !encoded
                } else {
                    encoded ^ SIGN
                });
                ensure!(f.is_finite(), "nonfinite FLOAT key");
                Scalar::Float(f)
            }
            TEXT => {
                let mut text = vec![];
                loop {
                    let zero = bytes
                        .iter()
                        .position(|b| *b == 0)
                        .context("unterminated TEXT key")?;
                    text.extend_from_slice(&bytes[..zero]);
                    let (&marker, rest) = bytes[zero + 1..]
                        .split_first()
                        .context("truncated TEXT escape")?;
                    bytes = rest;
                    match marker {
                        0 => break,
                        255 => text.push(0),
                        _ => bail!("invalid TEXT escape"),
                    }
                }
                Scalar::Text(String::from_utf8(text)?)
            }
            _ => bail!("invalid key tag {tag}"),
        });
    }
    Ok(values)
}

pub(super) fn display(bytes: &[u8]) -> Result<String> {
    let fields: Vec<_> = decode(bytes)?
        .into_iter()
        .map(|v| match v {
            Scalar::Null => "NULL".to_owned(),
            Scalar::Int(i) => i.to_string(),
            Scalar::Float(f) => format!("{f:?}"),
            Scalar::Text(s) => format!("'{}'", s.replace('\'', "''")),
        })
        .collect();
    Ok(format!("({})", fields.join(", ")))
}
