//! Run with cargo run --release --example slotted -- PATH_TO_V0_6_BINARY.
//! The legacy executable creates only the fixture. All probes use this build.
use anyhow::{ensure, Context, Result};
use ferrodb::btree::BPlusTree;
use ferrodb::sql::Database;
use ferrodb::storage::PageId;
use serde_json::json;
use std::hint::black_box;
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Instant;

const ROWS: usize = 64;
const PROBES: usize = 20480;
const RUNS: usize = 7;

fn tree(db: &mut Database, magic: &[u8; 4]) -> Result<BPlusTree> {
    let root = PageId(u32::try_from(
        db.inspect("t")?["root"].as_u64().context("missing root")?,
    )?);
    let page = db.pool.read(root)?;
    ensure!(
        &page[..4] == magic && u16::from_le_bytes(page[4..6].try_into()?) as usize == ROWS,
        "expected a single full fixture leaf with signature {:?}",
        magic
    );
    Ok(BPlusTree::open(root, 128))
}

fn probe(db: &mut Database, tree: &BPlusTree) -> Result<f64> {
    let before = db.pool.disk_reads();
    let start = Instant::now();
    for i in 0..PROBES {
        let key = (i * 37 % ROWS) as i64;
        black_box(tree.get(&mut db.pool, key)?.context("missing row")?);
    }
    let ns = start.elapsed().as_nanos() as f64 / PROBES as f64;
    ensure!(db.pool.disk_reads() == before, "cold leaf in timed run");
    Ok(ns)
}

fn main() -> Result<()> {
    let binary = std::env::args_os()
        .nth(1)
        .context("pass the path to the v0.6 executable")?;
    let tmp = tempfile::tempdir()?;
    let old = tmp.path().join("old.db");
    let new = tmp.path().join("new.db");
    let mut child = Command::new(binary)
        .args(["--cli", "--order", "128", "--db"])
        .arg(&old)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    let values = (0..ROWS)
        .map(|k| format!("({k},'r{k}')"))
        .collect::<Vec<_>>()
        .join(",");
    writeln!(
        child.stdin.take().context("missing fixture pipe")?,
        "CREATE TABLE t(id INT PRIMARY KEY,label TEXT); INSERT INTO t VALUES {values}; CHECKPOINT;"
    )?;
    ensure!(child.wait()?.success(), "legacy fixture creation failed");
    std::fs::copy(&old, &new)?;
    let mut legacy = Database::open(old, 4, 128)?;
    let mut packed = Database::open(new, 4, 128)?;
    let t1 = tree(&mut legacy, b"BPL1")?;
    packed.execute("VACUUM")?;
    let t2 = tree(&mut packed, b"BPL2")?;
    ensure!(
        t1.range_scan(&mut legacy.pool, None, None)?
            == t2.range_scan(&mut packed.pool, None, None)?,
        "rows changed during migration"
    );
    for i in 0..ROWS as i64 {
        ensure!(
            t1.get(&mut legacy.pool, i)? == t2.get(&mut packed.pool, i)?,
            "point lookup mismatch"
        );
    }
    probe(&mut legacy, &t1)?;
    probe(&mut packed, &t2)?;
    let mut times = [Vec::with_capacity(RUNS), Vec::with_capacity(RUNS)];
    for i in 0..RUNS {
        for variant in [i % 2, 1 - i % 2] {
            times[variant].push(if variant == 0 {
                probe(&mut legacy, &t1)?
            } else {
                probe(&mut packed, &t2)?
            });
        }
    }
    for series in &mut times {
        series.sort_by(f64::total_cmp);
    }
    println!(
        "{}",
        json!({"rows":ROWS,"probes_per_run":PROBES,"runs":RUNS,
        "legacy_ns":times[0][RUNS/2],"slotted_ns":times[1][RUNS/2]})
    );
    Ok(())
}
