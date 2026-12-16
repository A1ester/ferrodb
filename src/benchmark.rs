//! A repeatable comparison on equivalent predicates over an isolated database.
use crate::sql::Database;
use crate::storage::DEFAULT_CAPACITY;
use anyhow::{ensure, Result};
use serde::Serialize;
use std::fmt::Write;
use std::time::Instant;

#[derive(Debug, Serialize)]
pub struct Measurement {
    pub rows: usize,
    pub write_ms: f64,
    pub index_us: f64,
    pub seq_us: f64,
    pub speedup: f64,
    pub index_scanned: usize,
    pub seq_scanned: usize,
    pub iterations: usize,
    pub index_p50_us: f64,
    pub index_p95_us: f64,
    pub seq_p50_us: f64,
    pub seq_p95_us: f64,
    pub limit_us: f64,
    pub full_us: f64,
    pub limit_scanned: usize,
    pub full_scanned: usize,
    pub secondary_us: f64,
    pub secondary_seq_us: f64,
    pub secondary_scanned: usize,
    pub secondary_seq_scanned: usize,
    pub join_us: Option<f64>,
    pub group_us: Option<f64>,
}

pub fn run(rows: usize) -> Result<Measurement> {
    ensure!(
        matches!(rows, 1000 | 10000 | 50000),
        "choose 1000, 10000 or 50000 rows"
    );
    let dir = tempfile::tempdir()?;
    let mut db = Database::open(dir.path().join("bench.db"), DEFAULT_CAPACITY, 128)?;
    db.execute(
        "CREATE TABLE events (id INT PRIMARY KEY, mirror INT, probe INT, bucket INT, label TEXT)",
    )?;
    db.checkpoint()?;
    let mut batches = Vec::new();
    for start in (0..rows).step_by(500) {
        let mut sql = String::from("INSERT INTO events VALUES ");
        for id in start..start + 500 {
            if id > start {
                sql.push(',');
            }
            write!(sql, "({id},{id},{id},{},'event-{id}')", id % 100)?;
        }
        batches.push(sql);
    }

    let start = Instant::now();
    for sql in batches {
        ensure!(db.execute(&sql)?.affected == 500, "incomplete batch");
    }
    db.checkpoint()?;
    let write_ms = start.elapsed().as_secs_f64() * 1000.;
    let iterations = 32;
    let mut latency = [Vec::new(), Vec::new()];
    let mut range_counts = [0; 2];
    let mut ranges = [0.0; 2];
    let mut elapsed = [0.0; 2];
    let mut scanned = [0; 2];
    //Two warm-up pairs; alternate which plan runs first on subsequent pairs.
    for i in 0..iterations + 2 {
        let key = (i * 7919 + 37) % rows;
        let mut results = Vec::new();
        for j in [i % 2, 1 - i % 2] {
            let col = ["id", "mirror"][j];
            let query = format!("SELECT label FROM events WHERE {col} = {key}");
            let start = Instant::now();
            let output = db.execute(&query)?;
            let us = start.elapsed().as_secs_f64() * 1e6;
            ensure!(
                output.plan == ["INDEX_SCAN", "SEQ_SCAN"][j],
                "unexpected execution plan"
            );
            scanned[j] = output.scanned_rows;
            ensure!(scanned[j] == [1, rows][j], "incorrect scan cardinality");
            ensure!(
                output.rows.len() == 1 && output.rows[0][0] == format!("event-{key}"),
                "unexpected row"
            );
            if i >= 2 {
                latency[j].push(us);
                elapsed[j] += us;
            }
            results.push(output.rows);
        }
        ensure!(
            results[0] == results[1] && results[0].len() == 1,
            "query mismatch"
        );
    }
    //Measure a complete result against an early stop, including projection.
    for i in 0..iterations + 2 {
        for j in [i % 2, 1 - i % 2] {
            let sql = ["SELECT id FROM events LIMIT 10", "SELECT id FROM events"][j];
            let start = Instant::now();
            let output = db.execute(sql)?;
            let us = start.elapsed().as_secs_f64() * 1e6;
            range_counts[j] = output.scanned_rows;
            let count = [10, rows][j];
            ensure!(
                output.scanned_rows == count
                    && output.rows.len() == count
                    && output.rows[9][0] == 9
                    && output.rows[count - 1][0] == count - 1,
                "incorrect LIMIT scan"
            );
            if i >= 2 {
                ranges[j] += us;
            }
        }
    }
    for v in &mut latency {
        v.sort_by(f64::total_cmp);
    }
    let pct = |j: usize, p: usize| latency[j][(p * iterations).div_ceil(100) - 1];
    let [index_us, seq_us] = elapsed.map(|v| v / iterations as f64);
    //A second matched pair compares the same table and projection with
    //identical non-key values. Keep index construction out of both timers.
    db.execute("CREATE INDEX idx_events_probe ON events(probe)")?;
    db.checkpoint()?;
    let mut secondary = [0.0; 2];
    let mut visits = [0; 2];
    for i in 0..iterations + 2 {
        let key = (i * 7919 + 37) % rows;
        for j in [i % 2, 1 - i % 2] {
            let col = ["probe", "mirror"][j];
            let sql = format!("SELECT label FROM events WHERE {col} = {key}");
            let start = Instant::now();
            let output = db.execute(&sql)?;
            let us = start.elapsed().as_secs_f64() * 1e6;
            visits[j] = output.scanned_rows;
            ensure!(
                output.plan == ["SECONDARY_INDEX_SCAN", "SEQ_SCAN"][j]
                    && visits[j] == [1, rows][j]
                    && output.rows.len() == 1
                    && output.rows[0][0] == format!("event-{key}"),
                "secondary lookup mismatch"
            );
            if i >= 2 {
                secondary[j] += us;
            }
        }
    }
    let [secondary_us, secondary_seq_us] = secondary.map(|v| v / iterations as f64);
    let [join_us, group_us] = if rows == 10_000 {
        relations(&mut db, iterations)?
    } else {
        [None, None]
    };
    Ok(Measurement {
        secondary_us,
        secondary_seq_us,
        secondary_scanned: visits[0],
        secondary_seq_scanned: visits[1],
        join_us,
        group_us,
        rows,
        write_ms,
        index_us,
        seq_us,
        speedup: seq_us / index_us,
        index_scanned: scanned[0],
        seq_scanned: scanned[1],
        iterations,
        index_p50_us: pct(0, 50),
        index_p95_us: pct(0, 95),
        seq_p50_us: pct(1, 50),
        seq_p95_us: pct(1, 95),
        limit_us: ranges[0] / iterations as f64,
        full_us: ranges[1] / iterations as f64,
        limit_scanned: range_counts[0],
        full_scanned: range_counts[1],
    })
}

fn relations(db: &mut Database, iterations: usize) -> Result<[Option<f64>; 2]> {
    let groups = (0..100)
        .map(|n| format!("({n})"))
        .collect::<Vec<_>>()
        .join(",");
    db.execute_batch(&format!("CREATE TABLE buckets (id INT PRIMARY KEY); INSERT INTO buckets VALUES {groups}; CHECKPOINT;"))?;
    let queries = [
        "SELECT e.id,b.id FROM events e INNER JOIN buckets b ON e.bucket=b.id",
        "SELECT bucket,COUNT(*),SUM(id) FROM events GROUP BY bucket",
    ];
    for (sql, name) in queries.iter().zip(["HashJoin", "Aggregate"]) {
        let plan = db.execute(&format!("EXPLAIN {sql}"))?;
        ensure!(
            plan.operator
                .as_ref()
                .and_then(|root| root.children.first())
                .is_some_and(|node| node.name == name),
            "unexpected operator for {sql}"
        );
    }
    let mut total = [0.0; 2];
    for i in 0..iterations + 2 {
        for j in [i % 2, 1 - i % 2] {
            let start = Instant::now();
            let output = db.execute(queries[j])?;
            let us = start.elapsed().as_secs_f64() * 1e6;
            let count = [10_000, 100][j];
            ensure!(
                output.rows.len() == count,
                "unexpected relational cardinality"
            );
            let mut seen = vec![false; count];
            for row in &output.rows {
                let key = row[0].as_u64().unwrap_or(u64::MAX) as usize;
                ensure!(key < count && !seen[key], "missing or duplicate result");
                seen[key] = true;
                if j == 0 {
                    ensure!(row[1] == key % 100, "join mismatch");
                } else {
                    ensure!(
                        row[1] == 100 && row[2] == 495000 + key * 100,
                        "aggregate mismatch"
                    );
                }
            }
            if i >= 2 {
                total[j] += us;
            }
        }
    }
    Ok(total.map(|v| Some(v / iterations as f64)))
}
