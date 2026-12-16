//! Run with cargo run --release --locked --example vacuum.
use anyhow::{ensure, Result};
use ferrodb::sql::Database;
use serde_json::json;
use std::time::Instant;

fn main() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("dense.db");
    let mut db = Database::open(&path, 16, 64)?;
    db.execute_batch("CREATE TABLE t(id INT PRIMARY KEY, code TEXT UNIQUE, qty INT DEFAULT 1 CHECK (qty>0));BEGIN")?;
    for i in (0..10000).step_by(500) {
        let values = (i..i + 500)
            .map(|id| format!("({id},'ref-{id}')"))
            .collect::<Vec<_>>()
            .join(",");
        db.execute(&format!("INSERT INTO t(id,code) VALUES {values}"))?;
    }
    db.execute_batch("COMMIT;CHECKPOINT;DELETE FROM t WHERE id>=2000;CHECKPOINT")?;
    let before = path.metadata()?.len();
    let start = Instant::now();
    let result = db.execute("VACUUM")?;
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.;
    let after = path.metadata()?.len();
    ensure!(
        result.scanned_rows == 2000 && before > after,
        "compaction did not reclaim space"
    );
    drop(db);
    let mut db = Database::open(&path, 16, 64)?;
    ensure!(
        db.execute("SELECT COUNT(*),SUM(qty) FROM t")?.rows == [[json!(2000), json!(2000)]],
        "incorrect totals"
    );
    ensure!(
        db.execute("INSERT INTO t VALUES(12000,'ref-99',2)")
            .is_err(),
        "lost uniqueness"
    );
    ensure!(
        db.execute("SELECT id FROM t WHERE code='ref-99'")?.rows == [[json!(99)]],
        "lost lookup"
    );
    println!(
        "{}",
        json!({"before":before,"after":after,"elapsed_ms":elapsed_ms,"rows":2000})
    );
    Ok(())
}
