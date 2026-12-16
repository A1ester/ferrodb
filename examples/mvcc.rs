//! Concurrent indexed reads against a stable snapshot while a writer commits.
//! Run with cargo run --release --locked --example mvcc.
use anyhow::{ensure, Result};
use ferrodb::sql::{Database, Engine};
use serde_json::{json, Value};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Instant;

const ROWS: usize = 2048;
const WARMUPS: usize = 4;
const SAMPLES: usize = 32;
const FRAMES: usize = 16;
const ORDER: usize = 32;
const PROBE: &str = "SELECT id FROM events WHERE code=0";

fn latency(mut values: Vec<f64>) -> Value {
    values.sort_by(f64::total_cmp);
    let n = values.len();
    json!({"n":n,"mean_us":values.iter().sum::<f64>()/n as f64,
        "p50_us":values[(n*50).div_ceil(100)-1],"p95_us":values[(n*95).div_ceil(100)-1]})
}

fn main() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let db = Database::open(temp.path().join("bench.db"), FRAMES, ORDER)?;
    let engine = Engine::new(Arc::new(Mutex::new(db)));
    let mut writer = engine.session()?;
    let mut reader = engine.session()?;
    let rows = (0..ROWS)
        .map(|i| format!("({i},{i})"))
        .collect::<Vec<_>>()
        .join(",");
    writer.execute_batch(&format!(
        "BEGIN; CREATE TABLE events (id INT PRIMARY KEY,code INT);
         INSERT INTO events VALUES {rows}; CREATE INDEX probe ON events(code); COMMIT; CHECKPOINT"
    ))?;
    reader.execute("BEGIN")?;
    //A zero-capacity channel synchronizes the start of each pair outside the timers.
    let (ready, peer) = mpsc::sync_channel(0);
    let probe = thread::spawn(move || -> Result<_> {
        let mut samples = Vec::new();
        for i in 0..WARMUPS + SAMPLES {
            peer.recv()?;
            let start = Instant::now();
            let result = reader.execute(PROBE);
            let us = start.elapsed().as_secs_f64() * 1e6;
            if i >= WARMUPS {
                samples.push(us);
            }
            let result = result?;
            ensure!(
                result.plan == "SECONDARY_INDEX_SCAN" && result.rows == [[json!(0)]],
                "stale reader failed"
            );
        }
        Ok((reader, samples))
    });
    let mut updates = Vec::new();
    for i in 0..WARMUPS + SAMPLES {
        let sql = format!("UPDATE events SET code=-{} WHERE id=0", i + 1);
        ready.send(())?;
        let start = Instant::now();
        let result = writer.execute(&sql)?;
        let us = start.elapsed().as_secs_f64() * 1e6;
        if i >= WARMUPS {
            updates.push(us);
        }
        ensure!(result.affected == 1, "missing target");
    }
    let (mut reader, reads) = probe.join().expect("reader failed")?;
    ensure!(
        reader.execute(PROBE)?.rows == [[json!(0)]] && writer.execute(PROBE)?.rows.is_empty(),
        "snapshot mismatch"
    );
    let pinned = engine.status();
    reader.execute("COMMIT")?;
    let released = engine.status();
    ensure!(
        reader.execute(PROBE)?.rows.is_empty() && released["retained_versions"] == 0,
        "view retained after COMMIT"
    );
    println!(
        "{}",
        json!({"rows":ROWS,"frames":FRAMES,"order":ORDER,"warmup_pairs":WARMUPS,
        "snapshot_probe":latency(reads),"indexed_autocommit":latency(updates),
        "pinned_versions":pinned["retained_versions"],"after_commit":released["retained_versions"]})
    );
    Ok(())
}
