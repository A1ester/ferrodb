use crate::sql::QueryResult;
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::io::{Read, Write};

pub(super) const LIMIT: usize = 16 * 1024 * 1024;
pub(super) type Columns = Vec<(String, u32)>;

pub(super) struct Payload<'a>(pub &'a [u8]);
impl<'a> Payload<'a> {
    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (v, rest) = self
            .0
            .split_at_checked(n)
            .context("truncated protocol message")?;
        self.0 = rest;
        Ok(v)
    }
    pub fn text(&mut self) -> Result<&'a str> {
        let n = self
            .0
            .iter()
            .position(|&b| b == 0)
            .context("missing string terminator")?;
        Ok(std::str::from_utf8(&self.take(n + 1)?[..n])?)
    }
    pub fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into()?))
    }
    pub fn i32(&mut self) -> Result<i32> {
        Ok(i32::from_be_bytes(self.take(4)?.try_into()?))
    }
    pub fn formats(&mut self) -> Result<Vec<u16>> {
        (0..self.u16()?)
            .map(|_| {
                let f = self.u16()?;
                ensure!(f <= 1, "unsupported protocol format code");
                Ok(f)
            })
            .collect()
    }
    pub fn finish(self) -> Result<()> {
        ensure!(self.0.is_empty(), "trailing protocol bytes");
        Ok(())
    }
}
pub(super) fn read_frame(r: &mut impl Read, limit: usize) -> Result<Vec<u8>> {
    let mut n = [0; 4];
    r.read_exact(&mut n)?;
    let n = u32::from_be_bytes(n) as usize;
    ensure!((4..=limit).contains(&n), "invalid protocol length");
    let mut body = vec![0; n - 4];
    r.read_exact(&mut body)?;
    Ok(body)
}

pub(super) fn send(out: &mut impl Write, kind: u8, body: &[u8]) -> Result<()> {
    out.write_all(&[kind])?;
    out.write_all(&i32::try_from(body.len() + 4)?.to_be_bytes())?;
    out.write_all(body)?;
    Ok(())
}

pub(super) fn failure(out: &mut impl Write, why: &str, fatal: bool) -> Result<()> {
    let msg = why.replace('\0', "?");
    let level = if fatal { "FATAL" } else { "ERROR" };
    let low = msg.to_ascii_lowercase();
    let code = if low.contains("write conflict") {
        "40001"
    } else if low.contains("transaction is aborted") {
        "25P02"
    } else if low.contains("duplicate") || low.contains("unique") {
        "23505"
    } else if low.contains("not null") {
        "23502"
    } else if low.contains("foreign key") {
        "23503"
    } else if low.contains("check constraint") {
        "23514"
    } else if low.contains("unknown table") {
        "42P01"
    } else if low.contains("unknown column") {
        "42703"
    } else if low.contains("protocol") || fatal {
        "08P01"
    } else {
        "42601"
    };
    send(
        out,
        b'E',
        format!("S{level}\0V{level}\0C{code}\0M{msg}\0\0").as_bytes(),
    )?;
    out.flush()?;
    Ok(())
}

pub(super) fn format(formats: &[u16], i: usize, n: usize) -> Result<u16> {
    ensure!(
        formats.len() <= 1 || formats.len() == n,
        "wrong number of protocol format codes"
    );
    Ok(formats.get(i).or(formats.first()).copied().unwrap_or(0))
}

pub(super) fn description(out: &mut impl Write, fields: &Columns, formats: &[u16]) -> Result<()> {
    if fields.is_empty() {
        return send(out, b'n', &[]);
    }
    let mut buf = u16::try_from(fields.len())?.to_be_bytes().to_vec();
    for (i, (name, oid)) in fields.iter().enumerate() {
        buf.extend_from_slice(name.as_bytes());
        buf.extend([0u8; 7]);
        buf.extend(oid.to_be_bytes());
        let size: i16 = match oid {
            16 => 1,
            21 => 2,
            23 | 26 | 700 => 4,
            20 | 701 => 8,
            _ => -1,
        };
        buf.extend(size.to_be_bytes());
        buf.extend((-1i32).to_be_bytes());
        buf.extend(format(formats, i, fields.len())?.to_be_bytes());
    }
    send(out, b'T', &buf)
}

pub(super) fn fields(result: &QueryResult, described: &Columns) -> Columns {
    result
        .columns
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let oid = described.get(i).map(|d| d.1).unwrap_or_else(|| {
                match result
                    .rows
                    .iter()
                    .filter_map(|row| row.get(i))
                    .find(|v| !v.is_null())
                {
                    Some(Value::Bool(_)) => 16,
                    Some(Value::Number(n)) if n.is_i64() => 20,
                    Some(Value::Number(_)) => 701,
                    _ => 25,
                }
            });
            (name.clone(), oid)
        })
        .collect()
}

fn value(buf: &mut Vec<u8>, v: &Value, oid: u32, binary: bool) -> Result<()> {
    if v.is_null() {
        buf.extend((-1i32).to_be_bytes());
        return Ok(());
    }
    let pos = buf.len();
    buf.extend([0; 4]);
    let raw = v
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| v.to_string());
    if binary {
        match oid {
            16 => buf.push(u8::from(matches!(raw.as_str(), "t" | "true" | "1"))),
            20 => buf.extend(raw.parse::<i64>()?.to_be_bytes()),
            21 => buf.extend(raw.parse::<i16>()?.to_be_bytes()),
            23 => buf.extend(raw.parse::<i32>()?.to_be_bytes()),
            26 => buf.extend(raw.parse::<u32>()?.to_be_bytes()),
            700 => buf.extend(raw.parse::<f32>()?.to_be_bytes()),
            701 => buf.extend(raw.parse::<f64>()?.to_be_bytes()),
            18 | 19 | 25 | 1043 => buf.extend(raw.as_bytes()),
            _ => bail!("binary output type {oid} is unsupported"),
        }
    } else if oid == 16 {
        buf.push(if matches!(raw.as_str(), "t" | "true" | "1") {
            b't'
        } else {
            b'f'
        });
    } else {
        buf.extend(raw.as_bytes());
    }
    let n = i32::try_from(buf.len() - pos - 4)?;
    buf[pos..pos + 4].copy_from_slice(&n.to_be_bytes());
    Ok(())
}

pub(super) fn rows(
    out: &mut impl Write,
    fields: &Columns,
    formats: &[u16],
    rows: &[Vec<Value>],
) -> Result<()> {
    let mut data = Vec::new();
    for row in rows {
        ensure!(fields.len() == row.len(), "protocol row width mismatch");
        data.clear();
        data.extend(u16::try_from(row.len())?.to_be_bytes());
        for (i, (_, oid)) in fields.iter().enumerate() {
            value(
                &mut data,
                &row[i],
                *oid,
                format(formats, i, fields.len())? == 1,
            )?;
        }
        send(out, b'D', &data)?;
    }
    Ok(())
}
