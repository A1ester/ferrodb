use super::codec::{self, send, Columns, Payload};
use super::{metadata, params};
use crate::sql::{QueryResult, Session};
use anyhow::{bail, ensure, Context, Result};
use std::{collections::BTreeMap, io::Write};

struct Portal {
    sql: String,
    formats: Vec<u16>,
    columns: Columns,
    batch: Option<Batch>,
    pos: usize,
}
struct Batch {
    result: QueryResult,
    complete: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tx {
    Idle,
    Implicit,
    Explicit,
    Failed,
}
pub(super) struct Client {
    user: String,
    db: String,
    session: Session,
    tx: Tx,
    prepared: BTreeMap<String, params::Statement>,
    portals: BTreeMap<String, Portal>,
}
impl Drop for Client {
    fn drop(&mut self) {
        self.abort();
    }
}

impl Client {
    pub fn new(session: Session, user: String, db: String) -> Self {
        Self {
            user,
            db,
            session,
            tx: Tx::Idle,
            prepared: BTreeMap::new(),
            portals: BTreeMap::new(),
        }
    }
    //Native SQL rolls back immediately. Preserve the failure indicator on
    //the wire until the client sends a transaction-ending command.
    pub fn abort(&mut self) {
        if self.session.in_transaction() {
            let _ = self.session.execute("ROLLBACK");
        }
        self.portals.clear();
        self.tx = match self.tx {
            Tx::Explicit | Tx::Failed => Tx::Failed,
            _ => Tx::Idle,
        };
    }
    pub fn ready(&self, out: &mut impl Write) -> Result<()> {
        let status = match self.tx {
            Tx::Explicit => b'T',
            Tx::Failed => b'E',
            _ => b'I',
        };
        send(out, b'Z', &[status])?;
        out.flush()?;
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        if self.tx == Tx::Implicit {
            self.tx = Tx::Idle;
            self.session.execute("COMMIT")?;
        }
        if self.tx != Tx::Explicit {
            self.portals.clear();
        }
        Ok(())
    }

    fn run(&mut self, sql: &str, grouped: bool) -> Result<Batch> {
        let mut words = sql.split_whitespace();
        let key = words
            .next()
            .context("empty statement")?
            .to_ascii_uppercase();
        let next = words.next().unwrap_or_default().to_ascii_uppercase();
        let control = |name: &str| Batch {
            result: QueryResult::default(),
            complete: name.into(),
        };
        if matches!(key.as_str(), "COMMIT" | "END" | "ROLLBACK" | "ABORT") {
            let action = if matches!(key.as_str(), "ROLLBACK" | "ABORT") || self.tx == Tx::Failed {
                "ROLLBACK"
            } else {
                "COMMIT"
            };
            ensure!(
                next.is_empty()
                    || matches!(next.as_str(), "TRANSACTION" | "WORK") && words.next().is_none(),
                "unsupported transaction suffix"
            );
            self.tx = Tx::Idle;
            self.portals.clear();
            if self.session.in_transaction() {
                self.session.execute(action)?;
            }
            return Ok(control(action));
        }
        ensure!(
            self.tx != Tx::Failed,
            "current transaction is aborted, issue ROLLBACK"
        );
        if key == "BEGIN" || key == "START" && next == "TRANSACTION" {
            if self.tx == Tx::Idle {
                self.session.execute("BEGIN")?;
            }
            self.tx = Tx::Explicit;
            return Ok(control("BEGIN"));
        }
        if grouped && self.tx == Tx::Idle && !matches!(key.as_str(), "VACUUM" | "CHECKPOINT") {
            self.session.execute("BEGIN")?;
            self.tx = Tx::Implicit;
        }
        let result = match metadata::query(&mut self.session, sql, &self.user, &self.db)? {
            Some(result) => result,
            None => self.session.execute(&metadata::normalize(sql)?)?,
        };
        let complete = match key.as_str() {
            "SELECT" | "WITH" => format!("SELECT {}", result.rows.len()),
            "INSERT" => format!("INSERT 0 {}", result.affected),
            "UPDATE" | "DELETE" => format!("{key} {}", result.affected),
            "CREATE" | "DROP" | "ALTER" => format!("{key} {next}"),
            _ => key,
        };
        Ok(Batch { complete, result })
    }

    fn simple(&mut self, sql: &str, out: &mut impl Write) -> Result<()> {
        self.prepared.remove("");
        self.portals.remove("");
        let statements = params::split(sql)?;
        if statements.is_empty() {
            send(out, b'I', &[])?;
        }
        let grouped = statements.len() > 1;
        for stmt in statements {
            ensure!(stmt.oids.is_empty(), "parameter requires Bind");
            let batch = self.run(&stmt.sql, grouped)?;
            let result = batch.result;
            if !result.columns.is_empty() {
                let mut hint = metadata::describe(&mut self.session, &stmt.sql)?;
                //Simple Query has no earlier Describe binding its output types.
                //Correct expression hints when the engine returned a different shape.
                for (i, (_, oid)) in hint.iter_mut().enumerate() {
                    for row in &result.rows {
                        let Some(v) = row.get(i) else { break };
                        if v.is_null() {
                            continue;
                        }
                        if v.is_string() && !matches!(*oid, 16 | 18 | 19 | 25 | 1043) {
                            *oid = 25;
                            break;
                        }
                        if v.is_number() && !matches!(*oid, 16 | 26 | 700 | 701) {
                            if !v.is_i64() {
                                *oid = 701;
                            } else if *oid == 25
                                || (*oid == 23
                                    && v.as_i64().is_some_and(|n| i32::try_from(n).is_err()))
                            {
                                *oid = 20;
                            }
                        }
                    }
                }
                let fields = codec::fields(&result, &hint);
                codec::description(out, &fields, &[])?;
                codec::rows(out, &fields, &[], &result.rows)?;
            }
            send(out, b'C', format!("{}\0", batch.complete).as_bytes())?;
        }
        self.sync()
    }

    fn parse(&mut self, mut msg: Payload<'_>, out: &mut impl Write) -> Result<()> {
        let name = msg.text()?;
        ensure!(
            name.is_empty() || !self.prepared.contains_key(name),
            "statement already exists"
        );
        ensure!(
            self.prepared.len() < 256 || self.prepared.contains_key(name),
            "too many prepared statements"
        );
        let mut stmts = params::split(msg.text()?)?;
        ensure!(stmts.len() <= 1, "only one prepared statement allowed");
        let mut stmt = stmts.pop().unwrap_or_default();
        let count = msg.u16()? as usize;
        ensure!(count <= stmt.oids.len(), "too many parameter types");
        for i in 0..count {
            let oid = u32::try_from(msg.i32()?)?;
            if oid != 0 {
                stmt.oids[i] = oid
            }
        }
        msg.finish()?;
        if stmt.oids.contains(&0) {
            metadata::infer(&mut self.session, &stmt.sql, &mut stmt.oids)?;
        }
        for oid in &mut stmt.oids {
            if *oid == 0 {
                *oid = 25;
            }
        }
        if name.is_empty() {
            self.portals.remove("");
        }
        self.reserve(name, &stmt.sql)?;
        self.prepared.insert(name.into(), stmt);
        send(out, b'1', &[])
    }

    fn reserve(&self, name: &str, sql: &str) -> Result<()> {
        let bytes = self
            .prepared
            .iter()
            .map(|(k, v)| k.len() + v.sql.len())
            .sum::<usize>()
            + self
                .portals
                .iter()
                .map(|(k, v)| k.len() + v.sql.len())
                .sum::<usize>();
        ensure!(
            bytes + name.len() + sql.len() <= 4 * codec::LIMIT,
            "prepared SQL budget exceeded"
        );
        Ok(())
    }

    fn bind(&mut self, mut msg: Payload<'_>, out: &mut impl Write) -> Result<()> {
        let name = msg.text()?;
        ensure!(
            name.is_empty() || !self.portals.contains_key(name),
            "portal already exists"
        );
        ensure!(
            self.portals.len() < 64 || self.portals.contains_key(name),
            "too many portals"
        );
        let stmt = self
            .prepared
            .get(msg.text()?)
            .context("unknown prepared statement")?;
        let sql = stmt.bind(&mut msg)?;
        let formats = msg.formats()?;
        msg.finish()?;
        self.reserve(name, &sql)?;
        let mut columns = metadata::describe(&mut self.session, &sql)?;
        stmt.direct_types(&mut columns);
        ensure!(
            formats.len() <= 1 || formats.len() == columns.len(),
            "wrong number of result formats"
        );
        self.portals.insert(
            name.into(),
            Portal {
                sql,
                formats,
                columns,
                batch: None,
                pos: 0,
            },
        );
        send(out, b'2', &[])
    }

    fn describe(&mut self, kind: u8, name: &str, out: &mut impl Write) -> Result<()> {
        match kind {
            b'S' => {
                let stmt = self
                    .prepared
                    .get(name)
                    .context("unknown prepared statement")?;
                let mut columns = metadata::describe(&mut self.session, &stmt.preview()?)?;
                stmt.direct_types(&mut columns);
                let mut data = (stmt.oids.len() as u16).to_be_bytes().to_vec();
                for oid in &stmt.oids {
                    data.extend(oid.to_be_bytes());
                }
                send(out, b't', &data)?;
                codec::description(out, &columns, &[])
            }
            b'P' => {
                let p = self.portals.get(name).context("unknown portal")?;
                codec::description(out, &p.columns, &p.formats)
            }
            _ => bail!("invalid protocol object type"),
        }
    }

    fn execute(&mut self, name: &str, n: usize, out: &mut impl Write) -> Result<()> {
        let mut p = self.portals.remove(name).context("unknown portal")?;
        if p.sql.is_empty() {
            return send(out, b'I', &[]);
        }
        if p.batch.is_none() {
            let batch = self.run(&p.sql, true)?;
            p.columns = codec::fields(&batch.result, &p.columns);
            p.batch = Some(batch);
        }
        let batch = p.batch.as_ref().unwrap();
        let len = batch.result.rows.len();
        let end = if n == 0 {
            len
        } else {
            len.min(p.pos.saturating_add(n))
        };
        codec::rows(out, &p.columns, &p.formats, &batch.result.rows[p.pos..end])?;
        if end < len {
            p.pos = end;
            self.portals.insert(name.into(), p);
            send(out, b's', &[])
        } else {
            send(out, b'C', format!("{}\0", batch.complete).as_bytes())
        }
    }

    pub fn message(&mut self, tag: u8, mut msg: Payload<'_>, out: &mut impl Write) -> Result<()> {
        match tag {
            b'Q' => {
                let sql = msg.text()?;
                msg.finish()?;
                self.simple(sql, out)
            }
            b'P' => self.parse(msg, out),
            b'B' => self.bind(msg, out),
            b'D' | b'C' => {
                let kind = msg.take(1)?[0];
                let name = msg.text()?;
                msg.finish()?;
                if tag == b'D' {
                    return self.describe(kind, name, out);
                }
                match kind {
                    b'S' => {
                        self.prepared.remove(name);
                    }
                    b'P' => {
                        self.portals.remove(name);
                    }
                    _ => bail!("invalid protocol object type"),
                }
                send(out, b'3', &[])
            }
            b'E' => {
                let name = msg.text()?;
                let n = usize::try_from(msg.i32()?)?;
                msg.finish()?;
                self.execute(name, n, out)
            }
            b'S' => {
                msg.finish()?;
                self.sync()
            }
            b'H' => {
                msg.finish()?;
                out.flush()?;
                Ok(())
            }
            _ => bail!("unsupported protocol message"),
        }
    }
}
