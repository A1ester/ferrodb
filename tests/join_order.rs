use anyhow::Result;
use ferrodb::sql::{Database, Operator, QueryResult};
use tempfile::tempdir;

fn setup(path: &std::path::Path) -> Result<Database> {
    let mut db = Database::open(path, 6, 16)?;
    db.execute_batch(
        "BEGIN; CREATE TABLE wide(id INT PRIMARY KEY,k INT);
        CREATE TABLE mid(id INT PRIMARY KEY,f INT,k INT);
        CREATE TABLE tags(id INT PRIMARY KEY,mid INT);
        INSERT INTO tags VALUES(7,14)",
    )?;
    let rows = |n, extra: &str| {
        (0..n)
            .map(|i| format!("({i},{extra}{})", i % 8))
            .collect::<Vec<_>>()
            .join(",")
    };
    db.execute(&format!("INSERT INTO wide VALUES {}", rows(256, "")))?;
    db.execute(&format!("INSERT INTO mid VALUES {}", rows(64, "1,")))?;
    db.execute_batch(
        "INSERT INTO wide VALUES(400,NULL); INSERT INTO mid VALUES(401,0,NULL); COMMIT",
    )?;
    Ok(db)
}

fn joins(out: &QueryResult) -> Vec<&Operator> {
    let mut joins = Vec::new();
    let mut op = out.operator.as_ref().unwrap();
    loop {
        if op.name == "HashJoin" {
            joins.push(op);
        }
        let Some(first) = op.children.first() else {
            return joins;
        };
        op = first;
    }
}

#[test]
fn reordered_inputs_preserve_original_slots_and_reduce_intermediate_rows() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("cost.db");
    let mut db = setup(&path)?;
    let from = "FROM wide w JOIN mid m ON w.k=m.k JOIN tags t ON t.mid=m.id";
    let query = format!("SELECT * {from} ORDER BY w.id");
    let trace = format!("EXPLAIN ANALYZE {query}");
    let before = db.execute(&query)?;
    assert_eq!(before.rows.len(), 32);
    assert_eq!(joins(&db.execute(&trace)?)[1].actual_rows, Some(2048));
    db.execute("ANALYZE")?;
    drop(db);
    let mut db = Database::open(&path, 6, 16)?;
    let after = db.execute(&query)?;
    assert_eq!(before.columns, after.columns);
    assert_eq!(before.rows, after.rows);
    let plan = db.execute(&trace)?;
    let nodes = joins(&plan);
    assert_eq!(nodes[1].actual_rows, Some(1));
    assert_eq!(nodes[0].actual_rows, Some(32));
    assert!(nodes[0].details.as_ref().unwrap().contains("m → t → w"));
    let dry = db.execute(&format!("EXPLAIN {query}"))?;
    assert_eq!(dry.scanned_rows, 0);
    assert_eq!(joins(&dry)[0].estimated_rows, nodes[0].estimated_rows);
    Ok(())
}

#[test]
fn reordered_conjuncts_filters_groups_and_self_joins_keep_their_meaning() -> Result<()> {
    let dir = tempdir()?;
    let mut db = setup(&dir.path().join("bound.db"))?;
    let queries=[
        "SELECT w.id,m.*,t.id FROM wide w JOIN mid m ON w.k=m.k AND (m.f=1 OR w.id=6) JOIN tags t ON m.id=t.mid AND t.id>0 WHERE NOT(w.id=m.id) ORDER BY w.id",
        "SELECT m.k,COUNT(*),SUM(w.id),MIN(t.id) FROM wide w JOIN mid m ON w.k=m.k JOIN tags t ON m.id=t.mid WHERE w.id>t.id GROUP BY m.k HAVING COUNT(*)>1 ORDER BY m.k",
        "SELECT m.id,t.id,w.id FROM mid m JOIN mid w ON m.k=w.k JOIN tags t ON t.mid=m.id AND w.id!=t.id ORDER BY w.id",
        "SELECT w.id,m.id,t.id FROM wide w JOIN mid m ON w.k=m.k LEFT JOIN tags t ON t.mid=m.id ORDER BY w.id,m.id",
        "SELECT w.id,m.id,t.mid FROM wide w JOIN mid m ON w.id>m.id JOIN tags t ON t.mid=m.id ORDER BY w.id,m.id",
        "SELECT * FROM wide w JOIN mid m ON w.k=m.k JOIN tags t ON m.id=t.mid AND t.mid IS NULL ORDER BY w.id",
    ];
    let original: Vec<_> = queries
        .iter()
        .map(|q| db.execute(q))
        .collect::<Result<_>>()?;
    db.execute("ANALYZE")?;
    for (q, old) in queries.iter().zip(original) {
        let new = db.execute(q)?;
        assert_eq!(new.columns, old.columns, "{q}");
        assert_eq!(new.rows, old.rows, "{q}");
    }
    let outer = db.execute(&format!("EXPLAIN {}", queries[3]))?;
    assert!(joins(&outer)[0]
        .details
        .as_ref()
        .unwrap()
        .starts_with("LEFT"));
    assert!(db
        .execute("SELECT * FROM wide w JOIN mid m ON t.id=m.id JOIN tags t ON t.mid=m.id")
        .is_err());
    Ok(())
}

#[test]
fn direct_slot_probes_are_lazy_sorted_and_recheck_residual_terms() -> Result<()> {
    let dir = tempdir()?;
    let mut db = setup(&dir.path().join("points.db"))?;
    db.execute("ANALYZE wide")?;
    let result=db.execute("SELECT id FROM wide WHERE (id=10 OR id=-4 OR id=2 OR id=2 OR id=8 OR id=400) AND k=0 ORDER BY id LIMIT 1")?;
    assert_eq!(result.rows, [[serde_json::json!(8)]]);
    assert_eq!(result.scanned_rows, 2);
    assert_eq!(result.plan, "INDEX_SCAN");
    let mut op = result.operator.as_ref().unwrap();
    while let Some(child) = op.children.first() {
        op = child;
    }
    assert_eq!(op.details.as_deref(), Some("Primary key point lookup"));
    assert_eq!(
        db.execute("SELECT id FROM wide WHERE id=400 LIMIT 0")?
            .scanned_rows,
        0
    );
    Ok(())
}
