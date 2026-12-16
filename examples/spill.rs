//! Measure the same ordered results with and without external execution.
use anyhow::{ensure, Result};
use ferrodb::sql::Database;
use serde_json::json;
use std::time::Instant;

fn main() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = Database::open(dir.path().join("spill.db"), 64, 64)?;
    db.execute_batch(
        "BEGIN; CREATE TABLE facts(id INT PRIMARY KEY,g INT,v INT);
       CREATE TABLE dimension(id INT PRIMARY KEY,label TEXT)",
    )?;
    let dim = (0..256)
        .map(|i| format!("({i},'key-{i}')"))
        .collect::<Vec<_>>()
        .join(",");
    db.execute(&format!("INSERT INTO dimension VALUES {dim}"))?;
    for start in (0..10000).step_by(500) {
        let rows = (start..start + 500)
            .map(|i| format!("({i},{},{})", i % 256, i * 37 % 1000))
            .collect::<Vec<_>>()
            .join(",");
        db.execute(&format!("INSERT INTO facts VALUES {rows}"))?;
    }
    db.execute_batch("COMMIT; CHECKPOINT")?;
    for (name, sql) in [
        ("sort", "SELECT id FROM facts ORDER BY v DESC"),
        (
            "group",
            "SELECT g,COUNT(*),SUM(v) FROM facts GROUP BY g ORDER BY g",
        ),
        (
            "join",
            "SELECT f.id,d.label FROM facts f JOIN dimension d ON f.g=d.id ORDER BY f.id",
        ),
    ] {
        let mut elapsed = [Vec::new(), Vec::new()];
        let mut io = (0, 0);
        let mut count = 0;
        for i in 0..6 {
            let mut expected = None;
            for j in [i % 2, 1 - i % 2] {
                db.set_work_mem([64 << 20, 64 << 10][j])?;
                let start = Instant::now();
                let r = db.execute(sql)?;
                let ms = start.elapsed().as_secs_f64() * 1000.;
                if i > 0 {
                    elapsed[j].push(ms);
                }
                ensure!(
                    (j == 0) == (r.spill_bytes == 0),
                    "unexpected spill for {name}"
                );
                if j == 1 {
                    io = (r.spill_files, r.spill_bytes);
                }
                count = r.rows.len();
                if let Some(rows) = expected.take() {
                    ensure!(r.rows == rows, "different outputs for {name}");
                } else {
                    expected = Some(r.rows);
                }
            }
        }
        ensure!(
            count == if name == "group" { 256 } else { 10000 },
            "bad output count"
        );
        for samples in &mut elapsed {
            samples.sort_by(f64::total_cmp);
        }
        println!(
            "{}",
            json!({"name":name,"result_rows":count,"memory_ms":elapsed[0][2],"external_ms":elapsed[1][2],"files":io.0,"bytes":io.1})
        );
    }
    Ok(())
}
