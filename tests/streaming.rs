use anyhow::Result;
use ferrodb::{
    btree::BPlusTree,
    sql::{Database, Operator},
    storage::BufferPool,
};
use serde_json::json;
use tempfile::tempdir;

fn path(mut op: &Operator) -> Vec<&str> {
    let mut names = Vec::new();
    loop {
        names.push(op.name.as_str());
        let Some(child) = op.children.first() else {
            return names;
        };
        op = child;
    }
}

#[test]
fn limit_stops_at_ten_rows_on_a_large_table_and_analyze_measures_the_pipeline() -> Result<()> {
    let dir = tempdir()?;
    let mut db = Database::open(dir.path().join("large.db"), 8, 32)?;
    db.execute_batch("BEGIN TRANSACTION; CREATE TABLE t(id INT PRIMARY KEY, flag INT)")?;
    for start in (0..12_500).step_by(500) {
        let values = (start..start + 500)
            .map(|id| format!("({id},{})", id % 10))
            .collect::<Vec<_>>()
            .join(",");
        db.execute(&format!("INSERT INTO t VALUES {values}"))?;
    }
    db.execute_batch("COMMIT; CHECKPOINT")?;
    let limited = db.execute("SELECT * FROM t LIMIT 10")?;
    assert_eq!(limited.scanned_rows, 10);
    assert_eq!(limited.rows.len(), 10);
    assert_eq!(limited.rows[9][0], 9);
    assert!(limited.visited_pages.len() < 10);
    let ordered = db.execute("SELECT * FROM t ORDER BY id ASC LIMIT 10")?;
    assert_eq!(ordered.scanned_rows, 10);
    assert_eq!(ordered.rows, limited.rows);
    assert_eq!(
        path(ordered.operator.as_ref().unwrap()),
        ["Limit", "Project", "SEQ_SCAN"]
    );

    let dry = db.execute("EXPLAIN SELECT * FROM t LIMIT 10")?;
    assert_eq!(dry.kind, "explain");
    assert!(dry.visited_pages.is_empty());
    let estimate = dry.operator.unwrap();
    assert_eq!(estimate.estimated_rows, 10);
    assert!(
        estimate.actual_rows.is_none() && estimate.pages.is_none() && estimate.elapsed_us.is_none()
    );

    let analyzed = db.execute("EXPLAIN ANALYZE SELECT * FROM t LIMIT 10")?;
    assert_eq!(analyzed.kind, "analyze");
    assert_eq!(analyzed.scanned_rows, 10);
    assert_eq!(analyzed.rows.len(), 1);
    assert_eq!(analyzed.visited_pages, limited.visited_pages);
    let mut node = analyzed.operator.as_ref();
    let mut previous_time = f64::INFINITY;
    while let Some(op) = node {
        assert_eq!(op.estimated_rows, 10);
        assert_eq!(op.actual_rows, Some(10));
        assert_eq!(op.pages, Some(analyzed.visited_pages.len() as u64));
        let elapsed = op.elapsed_us.unwrap();
        assert!(elapsed >= 0. && elapsed <= previous_time);
        previous_time = elapsed;
        node = op.children.first();
    }
    let result = db.execute(
        "EXPLAIN ANALYZE SELECT id FROM t WHERE id >= 100 AND flag=8 ORDER BY id LIMIT 3",
    )?;
    assert_eq!(result.scanned_rows, 29);
    let limit = result.operator.unwrap();
    assert_eq!(path(&limit), ["Limit", "Project", "Filter", "INDEX_SCAN"]);
    let filter = &limit.children[0].children[0];
    assert_eq!(filter.actual_rows, Some(3));
    assert_eq!(filter.children[0].actual_rows, Some(29));
    let point = db.execute("SELECT id FROM t WHERE id=3")?;
    let disjoint = db.execute("SELECT id FROM t WHERE id=3 OR id=12499 LIMIT 1")?;
    assert_eq!(point.visited_pages, disjoint.visited_pages);
    assert_eq!(disjoint.scanned_rows, 1);

    let sorted = db.execute("SELECT id FROM t ORDER BY flag DESC LIMIT 4")?;
    assert_eq!(sorted.scanned_rows, 12_500);
    assert_eq!(json!(sorted.rows), json!([[9], [19], [29], [39]]));
    assert_eq!(
        path(sorted.operator.as_ref().unwrap()),
        ["Limit", "Project", "Top-N", "SEQ_SCAN"]
    );
    let empty = db.execute("EXPLAIN ANALYZE SELECT * FROM t ORDER BY flag LIMIT 0")?;
    assert_eq!(empty.scanned_rows, 0);
    assert!(empty.visited_pages.is_empty());
    Ok(())
}

#[test]
fn planner_compares_both_costs_before_choosing_a_scan() -> Result<()> {
    let dir = tempdir()?;
    let mut db = Database::open(dir.path().join("cost.db"), 4, 4)?;
    db.execute_batch(
        "CREATE TABLE s(id INT PRIMARY KEY); INSERT INTO s VALUES (1),(2),(3),(4),(5),(6)",
    )?;
    let point = db.execute("EXPLAIN SELECT * FROM s WHERE id=5")?;
    assert_eq!(point.plan, "INDEX_SCAN");
    assert!(point.rows[0][6].as_f64().unwrap() < point.rows[0][5].as_f64().unwrap());
    let multiple = db.execute("EXPLAIN ANALYZE SELECT * FROM s WHERE id=1 OR id=3 OR id=5")?;
    assert_eq!(multiple.plan, "SEQ_SCAN");
    assert!(multiple.rows[0][6].as_f64().unwrap() > multiple.rows[0][5].as_f64().unwrap());
    assert_eq!(multiple.scanned_rows, 6);
    assert_eq!(multiple.operator.unwrap().actual_rows, Some(3));
    let broad = db.execute("SELECT * FROM s WHERE id>=1 AND id<=6")?;
    assert_eq!(broad.plan, "SEQ_SCAN");
    assert_eq!(broad.rows.len(), 6);
    Ok(())
}

#[test]
fn cursor_does_not_fetch_an_unused_overflow_chain() -> Result<()> {
    let dir = tempdir()?;
    let mut pool = BufferPool::open(dir.path().join("cursor.db"), 2)?;
    let mut tree = BPlusTree::create(&mut pool, 8)?;
    tree.insert(&mut pool, 1, vec![1])?;
    tree.insert(&mut pool, 2, vec![2; 25_000])?;
    let before = pool.page_visits();
    assert_eq!(
        tree.cursor(&mut pool, None, None).next().transpose()?,
        Some((1, vec![1]))
    );
    assert_eq!(pool.page_visits() - before, 1);
    assert_eq!(
        tree.cursor(&mut pool, Some(2), Some(2))
            .next()
            .transpose()?,
        Some((2, vec![2; 25_000]))
    );
    assert_eq!(tree.cursor(&mut pool, Some(3), Some(1)).count(), 0);
    Ok(())
}

#[test]
fn top_n_matches_a_full_stable_sort_in_both_directions() -> Result<()> {
    let dir = tempdir()?;
    let mut db = Database::open(dir.path().join("sort.db"), 2, 4)?;
    db.execute_batch(
        "CREATE TABLE r(k INT PRIMARY KEY, f FLOAT, name TEXT);
        INSERT INTO r VALUES(4,1.25,'B'),(1,0.0,'B'),(2,-0.0,'C'),(5,-1.0,'A'),(3,1.25,'A')",
    )?;
    for column in ["k", "f", "name"] {
        for direction in ["ASC", "DESC"] {
            let sql = format!("SELECT k FROM r ORDER BY {column} {direction}");
            let full = db.execute(&sql)?.rows;
            for n in 0..=6 {
                let actual = db.execute(&format!("{sql} LIMIT {n}"))?;
                assert_eq!(actual.rows, full[..n.min(full.len())]);
            }
        }
    }
    Ok(())
}
