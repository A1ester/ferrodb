//! Compare fixed data and ordered output before and after ANALYZE.
use anyhow::{ensure, Result};
use ferrodb::sql::{Database, QueryResult};
use serde_json::{json, Value};
use std::time::Instant;

const JOIN:&str="SELECT f.id,d.id FROM facts f JOIN dims d ON f.k=d.k JOIN picked p ON p.ref=d.id ORDER BY f.id,d.id";
const COMMON: &str = "SELECT id FROM facts WHERE hot=1 ORDER BY id";
const RARE: &str = "SELECT id FROM facts WHERE hot=0 ORDER BY id";

fn measure(db: &mut Database, sql: &str) -> Result<(Value, QueryResult)> {
    let baseline = db.execute(sql)?;
    let mut times = vec![];
    for _ in 0..7 {
        let begin = Instant::now();
        let r = db.execute(sql)?;
        times.push(begin.elapsed().as_secs_f64() * 1000.);
        ensure!(
            baseline.rows == r.rows && baseline.columns == r.columns,
            "unstable output"
        );
    }
    times.sort_by(f64::total_cmp);
    let mut joins = vec![];
    let mut op = baseline.operator.as_ref().unwrap();
    while let Some(first) = op.children.first() {
        if op.name == "HashJoin" {
            joins.push(op.actual_rows);
        }
        op = first;
    }
    Ok((
        json!({"median_ms":times[3],"plan":baseline.plan,"rows":baseline.rows.len(),
        "first_join":joins.last(),"spill_bytes":baseline.spill_bytes}),
        baseline,
    ))
}

fn main() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut db = Database::open(tmp.path().join("optimizer.db"), 64, 64)?;
    db.set_work_mem(64 << 20)?;
    db.execute_batch(
        "BEGIN; CREATE TABLE facts(id INT PRIMARY KEY,k INT,hot INT);
        CREATE TABLE dims(id INT PRIMARY KEY,k INT);CREATE TABLE picked(id INT PRIMARY KEY,ref INT);
        INSERT INTO picked VALUES(1,11),(2,42)",
    )?;
    for i in (0..4096).step_by(256) {
        let rows = (i..i + 256)
            .map(|v| format!("({v},{},{})", v % 16, usize::from(v >= 16)))
            .collect::<Vec<_>>()
            .join(",");
        db.execute(&format!("INSERT INTO facts VALUES {rows}"))?;
    }
    let dim = (0..512)
        .map(|v| format!("({v},{})", v % 16))
        .collect::<Vec<_>>()
        .join(",");
    db.execute(&format!("INSERT INTO dims VALUES {dim}"))?;
    db.execute_batch("CREATE INDEX by_hot ON facts(hot);COMMIT;CHECKPOINT")?;
    let queries = [("join", JOIN), ("common", COMMON), ("rare", RARE)];
    let mut before = vec![];
    for (kind, sql) in queries {
        let (sample, result) = measure(&mut db, sql)?;
        println!("before {kind} {sample}");
        before.push(result);
    }
    let start = Instant::now();
    let stats = db.execute("ANALYZE")?;
    println!(
        "analyze {} rows in {:.3} ms",
        stats.scanned_rows,
        start.elapsed().as_secs_f64() * 1000.
    );
    for ((kind, sql), old) in queries.into_iter().zip(before) {
        let (sample, new) = measure(&mut db, sql)?;
        ensure!(
            old.columns == new.columns && old.rows == new.rows,
            "result mismatch for {kind}"
        );
        println!("after  {kind} {sample}");
    }
    Ok(())
}
