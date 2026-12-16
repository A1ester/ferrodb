//! Reproduce a trace with FERRO_FUZZ_SEED and FERRO_FUZZ_ROUNDS (decimal).
//! Python's standard sqlite3 module is only used in the independent child.
use anyhow::{ensure, Context, Result};
use ferrodb::sql::{Database, Engine, Session};
use serde_json::{json, Value};
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::{Arc, Barrier, Mutex},
    thread,
};

//SplitMix64 keeps the trace stable across platforms and compiler releases.
struct Generator(u64);

impl Generator {
    fn draw(&mut self, bound: u64) -> i64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut n = self.0;
        n = (n ^ (n >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        n = (n ^ (n >> 27)).wrapping_mul(0x94d049bb133111eb);
        ((n ^ (n >> 31)) % bound) as i64
    }

    fn nullable(&mut self, n: u64, offset: i64) -> String {
        match self.draw(n + 1) {
            0 => "NULL".into(),
            i => (i - 1 + offset).to_string(),
        }
    }

    fn tag(&mut self) -> &'static str {
        ["NULL", "'red'", "'μ'", "'red'", "'a''b'", "''"][self.draw(6) as usize]
    }

    fn fact(&mut self, id: i64) -> String {
        format!(
            "({id},{},{},{})",
            self.nullable(9, -3),
            self.nullable(17, -8),
            self.tag()
        )
    }

    fn predicate(&mut self, depth: usize) -> String {
        if depth > 0 {
            match self.draw(4) {
                0 => return format!("NOT ({})", self.predicate(depth - 1)),
                i @ (1 | 2) => {
                    let op = if i == 1 { "AND" } else { "OR" };
                    return format!(
                        "({}) {op} ({})",
                        self.predicate(depth - 1),
                        self.predicate(depth - 1)
                    );
                }
                _ => {}
            }
        }
        let cmp = ["=", "<", ">", "<=", ">=", "!="][self.draw(6) as usize];
        match self.draw(6) {
            0 => "grp IS NULL".into(),
            1 => "qty IS NOT NULL".into(),
            2 => format!("tag {cmp} {}", self.tag()),
            3 => format!("id {cmp} {}", self.draw(70) - 4),
            4 => format!("qty {cmp} {}", self.nullable(17, -8)),
            _ => format!("grp {cmp} {}", self.nullable(9, -3)),
        }
    }
}

fn config() -> Result<(u64, usize)> {
    let seed = std::env::var("FERRO_FUZZ_SEED")
        .unwrap_or_else(|_| "739391".into())
        .parse()?;
    let rounds = std::env::var("FERRO_FUZZ_ROUNDS")
        .unwrap_or_else(|_| "8".into())
        .parse()?;
    ensure!(rounds > 0, "FERRO_FUZZ_ROUNDS must be positive");
    Ok((seed, rounds))
}

struct Run {
    engine: Engine,
    writer: Session,
    reader: Session,
    trace: Vec<Value>,
}

impl Run {
    fn new(path: &Path) -> Result<Self> {
        let db = Database::open(path, 4, 6)?;
        let engine = Engine::new(Arc::new(Mutex::new(db)));
        Ok(Self {
            writer: engine.session()?,
            reader: engine.session()?,
            engine,
            trace: Vec::new(),
        })
    }

    fn write(&mut self, sql: &str) -> Result<()> {
        let step = execute(&mut self.writer, 0, sql)?;
        self.trace.push(step);
        Ok(())
    }
    fn read(&mut self, sql: &str) -> Result<()> {
        let step = execute(&mut self.reader, 1, sql)?;
        self.trace.push(step);
        Ok(())
    }
    //The reader has already established its snapshot. The two operations
    //must commute, even when the writer's operation publishes new pages.
    fn pair(&mut self, write: &str, read: &str) -> Result<()> {
        let gate = Barrier::new(2);
        let (writer, reader) = (&mut self.writer, &mut self.reader);
        let (w, r) = thread::scope(|scope| {
            let job = scope.spawn(|| {
                gate.wait();
                execute(reader, 1, read)
            });
            gate.wait();
            (execute(writer, 0, write), job.join().unwrap())
        });
        self.trace.extend([w?, r?]);
        Ok(())
    }
    fn setup(&mut self, gen: &mut Generator) -> Result<()> {
        self.write("BEGIN")?;
        self.write("CREATE TABLE facts(id INT PRIMARY KEY, grp INT, qty INT, tag TEXT)")?;
        self.write("CREATE TABLE links(id INT PRIMARY KEY, grp INT, zone INT)")?;
        self.write("CREATE TABLE zones(id INT PRIMARY KEY, label TEXT)")?;
        self.write("INSERT INTO zones VALUES (0,'north'),(1,NULL),(2,'south')")?;
        let mut links = vec!["(0,0,0)".to_string(), "(1,0,1)".into(), "(2,NULL,2)".into()];
        links.extend(
            (3..17).map(|i| format!("({i},{},{})", gen.nullable(7, -3), gen.nullable(5, 0))),
        );
        self.write(&format!("INSERT INTO links VALUES {}", links.join(",")))?;
        let mut facts = vec!["(0,0,NULL,NULL)".to_string(), "(1,NULL,2,'red')".into()];
        facts.extend((2..64).map(|id| gen.fact(id)));
        self.write(&format!("INSERT INTO facts VALUES {}", facts.join(",")))?;
        self.write("CREATE INDEX group_qty ON facts(grp,qty)")?;
        self.write("CREATE INDEX by_tag ON facts(tag)")?;
        self.write("CREATE INDEX by_zone ON links(zone)")?;
        self.write("COMMIT")?;
        self.write("ANALYZE")?;
        let probe = "SELECT id,tag FROM facts WHERE grp=0 AND qty IS NULL ORDER BY id";
        let result = self.writer.execute(probe)?;
        ensure!(
            result.plan == "SECONDARY_INDEX_SCAN",
            "index probe took {} for {probe}",
            result.plan
        );
        self.trace.push(json!([0, probe, result.rows]));
        Ok(())
    }

    fn verify(self, path: &Path) -> Result<()> {
        ensure!(
            !self.writer.in_transaction() && !self.reader.in_transaction(),
            "unclosed transaction"
        );
        ensure!(
            self.engine.status()["active"] == json!([]),
            "retained snapshot"
        );
        let trace = self.trace;
        drop((self.writer, self.reader, self.engine));
        let mut fresh = Self::new(path)?;
        fresh.trace = trace;
        fresh.write("SELECT * FROM facts ORDER BY id")?;
        fresh.write("SELECT id,qty FROM facts WHERE grp=0 AND qty>=-7 ORDER BY id")?;
        compare(&path.with_extension("sqlite"), &fresh.trace)
    }
}

fn execute(s: &mut Session, actor: u8, sql: &str) -> Result<Value> {
    let result = s
        .execute(sql)
        .with_context(|| format!("actor {actor} failed on {sql}"))?;
    Ok(json!([actor, sql, result.rows]))
}

//Each query uses a total order. Compare decoded values in Python to avoid
//rounding either side when an AVG passes through a decimal JSON encoding.
const ORACLE: &str = r#"
import json, sqlite3, sys
source = json.load(sys.stdin)
conns = [sqlite3.connect(sys.argv[1], isolation_level=None) for _ in range(2)]
if conns[0].execute("PRAGMA journal_mode=WAL").fetchone()[0] != "wal":
    raise RuntimeError("SQLite WAL unavailable")
queries = rows = 0
for step, (actor, sql, actual) in enumerate(source):
    try:
        cursor = conns[actor].execute(sql)
        if cursor.description is None:
            continue
        expected = [list(row) for row in cursor]
        queries += 1
        rows += len(expected)
        if expected != actual:
            line = next((i for i, (a, b) in enumerate(zip(actual, expected)) if a != b),
                        min(len(actual), len(expected)))
            raise AssertionError(f"row {line}, FerroDB {actual[line:line+1]}, SQLite {expected[line:line+1]}")
    except Exception as exc:
        raise RuntimeError(f"step {step}, actor {actor}: {sql}") from exc
for conn in conns:
    conn.close()
print(f"SQLite {sqlite3.sqlite_version}: {queries} queries, {rows} rows, {len(source)} statements")
"#;

fn compare(path: &Path, trace: &[Value]) -> Result<()> {
    let python = if cfg!(windows) { "python" } else { "python3" };
    let mut child = Command::new(python)
        .args(["-I", "-B", "-X", "utf8", "-c", ORACLE])
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("SQLite comparison requires {python} and its sqlite3 module"))?;
    let input = child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(trace)?);
    let out = child.wait_with_output()?;
    ensure!(
        out.status.success(),
        "SQLite comparison failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    input?;
    eprint!("{}", String::from_utf8(out.stdout)?);
    Ok(())
}

const CHAIN: &str = "FROM facts f JOIN links l ON f.grp=l.grp JOIN zones z ON l.zone=z.id";
const OUTER: &str =
    "FROM facts f LEFT JOIN links l ON f.grp=l.grp LEFT JOIN zones z ON l.zone=z.id";

fn run(label: &str, body: impl Fn(&mut Run, &mut Generator, usize) -> Result<()>) -> Result<()> {
    let (seed, rounds) = config()?;
    let info = format!("{label} FERRO_FUZZ_SEED={seed} FERRO_FUZZ_ROUNDS={rounds}");
    eprintln!("{info}");
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("trace.db");
    let mut gen = Generator(seed);
    let mut db = Run::new(&path)?;
    db.setup(&mut gen).context(info.clone())?;
    for step in 0..rounds {
        body(&mut db, &mut gen, step).with_context(|| format!("{info} round {step}"))?;
    }
    db.verify(&path).context(info)
}

#[test]
fn seeded_relational_queries_and_rollback() -> Result<()> {
    run("serial", |db, gen, i| {
        let n = gen.draw(15) - 7;
        let key = gen.draw(9) - 3;
        let take = 3 + gen.draw(22);
        let order = if gen.draw(2) == 0 { "DESC" } else { "ASC" };
        let expr = gen.predicate(2);
        let where_clause = format!("WHERE {expr} ORDER BY qty {order},id LIMIT {take}");
        db.write("BEGIN")?;
        db.write(&format!(
            "UPDATE facts SET grp={},tag={} WHERE id={}",
            gen.nullable(9, -3),
            gen.tag(),
            gen.draw(62) + 2
        ))?;
        db.write(&format!("UPDATE facts SET qty=qty+({n}) WHERE grp={key}"))?;
        db.write(&format!(
            "INSERT INTO facts VALUES {}",
            gen.fact(-1 - (i as i64))
        ))?;
        db.write(&format!(
            "DELETE FROM facts WHERE id={} AND qty IS NOT NULL",
            gen.draw(62) + 2
        ))?;
        db.write(&format!("SELECT * FROM facts {where_clause}"))?;
        db.write(&format!(
            "SELECT * FROM facts WHERE grp={key} AND qty>={n} ORDER BY id"
        ))?;
        db.write("SELECT id FROM facts WHERE tag IS NULL ORDER BY id")?;
        let finish = match i {
            0 => "ROLLBACK",
            1 => "COMMIT",
            _ if gen.draw(3) == 0 => "ROLLBACK",
            _ => "COMMIT",
        };
        db.write(finish)?;
        db.write("ANALYZE facts")?;
        db.write("SELECT * FROM facts ORDER BY id")?;
        db.write(&format!("SELECT * FROM facts {where_clause}"))?;
        db.write(&format!("SELECT * {CHAIN} ORDER BY f.id, l.id, z.id"))?;
        db.write(&format!(
            "SELECT z.*,f.id,l.grp,f.tag {CHAIN} WHERE l.zone={} AND f.qty<={n}
            ORDER BY f.id,l.id,z.id",
            gen.draw(3)
        ))?;
        db.write(&format!(
            "SELECT f.grp,z.label,COUNT(*),COUNT(f.qty),SUM(f.qty),AVG(f.qty),MIN(l.id),MAX(l.id)
            {CHAIN} GROUP BY f.grp,z.label HAVING COUNT(*)>{}
            ORDER BY SUM(f.qty) {order},f.grp,z.label",
            gen.draw(4)
        ))?;
        db.write(&format!(
            "SELECT f.id,l.id,z.id {OUTER} WHERE z.label IS NULL OR f.qty>{n}
            ORDER BY f.id {order},l.id,z.id LIMIT {take}"
        ))?;
        db.write(&format!(
            "SELECT f.id,(SELECT MAX(l.zone) FROM links l WHERE l.grp=f.grp) FROM facts f
            WHERE f.id<={take} OR f.qty IS NULL ORDER BY f.id"
        ))?;
        db.write(&format!(
            "SELECT id,tag FROM facts WHERE qty>(SELECT MIN(grp) FROM links WHERE zone>={})
            AND grp IN(SELECT grp FROM links WHERE id<{take}) ORDER BY id",
            gen.draw(5)
        ))?;
        db.write(&format!(
            "WITH c AS (SELECT grp,tag FROM facts WHERE qty BETWEEN -8 AND {n})
            SELECT DISTINCT grp,tag FROM c ORDER BY grp,tag {order} LIMIT {take} OFFSET {}",
            gen.draw(4)
        ))?;
        Ok(())
    })
}

#[test]
fn seeded_parallel_writer_and_snapshot_reader() -> Result<()> {
    run("parallel", |db, gen, i| {
        let key = gen.draw(62) + 2;
        let bucket = gen.draw(7) - 3;
        let match_rows = format!("SELECT id,qty FROM facts WHERE grp={bucket} ORDER BY qty,id");
        let grouped =
            format!("SELECT f.grp,COUNT(*),SUM(f.qty) {OUTER} GROUP BY f.grp ORDER BY f.grp");
        let value = format!("SELECT * FROM facts WHERE id={key}");
        db.read("BEGIN")?;
        //SQLite pins a deferred snapshot on the first read.
        db.read(&value)?;
        db.write("BEGIN")?;
        db.pair(
            &format!(
                "UPDATE facts SET grp={bucket},qty={},tag={} WHERE id={key}",
                gen.nullable(15, -7),
                gen.tag()
            ),
            &value,
        )?;
        db.pair(
            &format!("INSERT INTO facts VALUES {}", gen.fact(-1 - (i as i64))),
            &match_rows,
        )?;
        db.pair(&match_rows, &grouped)?;
        let finish = match i {
            0 => "COMMIT",
            1 => "ROLLBACK",
            _ if gen.draw(2) == 0 => "ROLLBACK",
            _ => "COMMIT",
        };
        db.pair(finish, &value)?;
        db.pair(&grouped, &grouped)?;
        db.read(&match_rows)?;
        db.read(if gen.draw(2) == 0 {
            "ROLLBACK"
        } else {
            "COMMIT"
        })?;
        db.read(&value)?;
        db.read(&grouped)?;
        db.read(&match_rows)?;
        Ok(())
    })
}
