use anyhow::Result;
use ferrodb::sql::Database;
use serde_json::{json, Value};
use tempfile::{tempdir, TempDir};

fn fixture() -> Result<(Database, TempDir)> {
    let dir = tempdir()?;
    let mut db = Database::open(dir.path().join("expr.db"), 2, 4)?;
    db.execute_batch("CREATE TABLE t(id INT PRIMARY KEY,grp INT,n INT,s TEXT);
        INSERT INTO t VALUES(1,1,4,'Pa'),(2,1,8,'Pine'),(3,2,-9,'αβ'),(4,NULL,NULL,NULL),(5,2,2,'pA');
        CREATE INDEX by_group ON t(grp,n)")?;
    Ok((db, dir))
}
fn result(db: &mut Database, query: &str) -> Result<Value> {
    Ok(json!(db.execute(query)?.rows))
}
#[test]
fn arithmetic_precedence_and_sql_nulls() -> Result<()> {
    let (mut db, _dir) = fixture()?;
    assert_eq!(
        result(
            &mut db,
            "SELECT 7-2*3,-7/2,-7%2,7/0,7%0,3/2.0,-.125e+2,'a'||3,NULL||'!'"
        )?,
        json!([[1, -3, -1, null, null, 1.5, -12.5, "a3", null]])
    );
    assert_eq!(result(&mut db,"SELECT id, CASE grp WHEN 1 THEN s||'!' WHEN 2 THEN 'two' ELSE 'none' END FROM t ORDER BY id")?,
        json!([[1,"Pa!"],[2,"Pine!"],[3,"two"],[4,"none"],[5,"two"]]));
    assert_eq!(
        result(
            &mut db,
            "SELECT CASE WHEN 2>1 THEN 1 ELSE 'err'*1 END,CASE WHEN NULL=1 THEN 4 END"
        )?,
        json!([[1, null]])
    );
    assert_eq!(
        result(
            &mut db,
            "SELECT n, n IN(2,NULL), n NOT IN(2,NULL) FROM t WHERE id>=4 ORDER BY id"
        )?,
        json!([[null, null, null], [2, 1, 0]])
    );
    Ok(())
}
#[test]
fn pattern_ranges_distinct_ordering_and_offset() -> Result<()> {
    let (mut db, _dir) = fixture()?;
    assert_eq!(
        result(
            &mut db,
            "SELECT id FROM t WHERE s LIKE 'p_' OR s LIKE 'α_' ORDER BY id DESC LIMIT 2 OFFSET 1"
        )?,
        json!([[3], [1]])
    );
    assert_eq!(
        result(
            &mut db,
            "SELECT DISTINCT grp FROM t WHERE id BETWEEN 1 AND 5 ORDER BY grp ASC"
        )?,
        json!([[null], [1], [2]])
    );
    assert_eq!(
        result(
            &mut db,
            "SELECT id FROM t WHERE grp NOT IN(0,3) AND n NOT BETWEEN -1 AND 3 ORDER BY grp,n DESC"
        )?,
        json!([[2], [1], [3]])
    );
    assert_eq!(
        result(
            &mut db,
            "SELECT id,CASE WHEN n>2 THEN 0 ELSE s END AS k FROM t ORDER BY k,id DESC"
        )?,
        json!([[4, null], [2, 0], [1, 0], [5, "pA"], [3, "αβ"]])
    );
    Ok(())
}
#[test]
fn common_tables_scalar_and_correlated_subqueries() -> Result<()> {
    let (mut db, _dir) = fixture()?;
    assert_eq!(result(&mut db,"WITH q(x,y) AS(SELECT grp,n*2 FROM t WHERE n>0), totals AS(SELECT x,SUM(y) AS amt FROM q GROUP BY x) SELECT x,amt FROM totals ORDER BY amt DESC")?,json!([[1,24],[2,4]]));
    assert_eq!(
        result(
            &mut db,
            "SELECT a.id,(SELECT MAX(b.n) FROM t b WHERE b.grp=a.grp) FROM t a ORDER BY a.id"
        )?,
        json!([[1, 8], [2, 8], [3, 2], [4, null], [5, 2]])
    );
    assert_eq!(
        result(
            &mut db,
            "SELECT id FROM t WHERE n>(SELECT AVG(n) FROM t) ORDER BY id"
        )?,
        json!([[1], [2], [5]])
    );
    assert_eq!(
        result(
            &mut db,
            "SELECT id FROM t WHERE grp IN (SELECT grp FROM t WHERE n<0) ORDER BY id"
        )?,
        json!([[3], [5]])
    );
    assert_eq!(
        result(
            &mut db,
            "SELECT (SELECT id FROM t WHERE id=999),(SELECT id FROM t ORDER BY id DESC)"
        )?,
        json!([[null, 5]])
    );
    assert!(db.execute("SELECT (SELECT id,n FROM t)").is_err());
    Ok(())
}
#[test]
fn expression_update_delete_and_rollback_are_statement_atomic() -> Result<()> {
    let (mut db, _dir) = fixture()?;
    db.execute_batch("BEGIN; UPDATE t SET id=id+10,n=n*2,grp=n WHERE id IN(1,2); DELETE FROM t WHERE s NOT LIKE 'p%'")?;
    assert_eq!(
        result(&mut db, "SELECT id,grp,n FROM t ORDER BY id")?,
        json!([[4, null, null], [5, 2, 2], [11, 4, 8], [12, 8, 16]])
    );
    db.execute("ROLLBACK")?;
    assert!(db
        .execute("UPDATE t SET id=id+1 WHERE id BETWEEN 1 AND 4")
        .is_err());
    assert_eq!(
        result(&mut db, "SELECT id FROM t WHERE grp=1 ORDER BY id")?,
        json!([[1], [2]])
    );
    db.execute("UPDATE t SET n=(SELECT MAX(n) FROM t)-n WHERE n IS NOT NULL")?;
    assert_eq!(
        result(&mut db, "SELECT n FROM t ORDER BY id")?,
        json!([[4], [0], [17], [null], [6]])
    );
    Ok(())
}
#[test]
fn extended_plan_and_failures() -> Result<()> {
    let (mut db, _dir) = fixture()?;
    let dry = db.execute("EXPLAIN SELECT id*3 FROM t WHERE id BETWEEN 1 AND 3")?;
    assert_eq!(dry.scanned_rows, 0);
    let report = db.execute("EXPLAIN ANALYZE SELECT id*3 FROM t WHERE id BETWEEN 1 AND 3")?;
    assert_eq!(report.scanned_rows, 3);
    assert_eq!(report.operator.unwrap().actual_rows, Some(3));
    for sql in [
        "SELECT 1+",
        "SELECT CASE WHEN 1 THEN 2",
        "SELECT * FROM t WHERE n BETWEEN 1",
        "SELECT n|| FROM t",
        "SELECT id FROM t OFFSET -1",
        "WITH q AS (DELETE FROM t) SELECT * FROM q",
        "SELECT COUNT(SUM(id)) FROM t",
        "SELECT CASE WHEN 1 THEN 3 ELSE missing END FROM t",
    ] {
        assert!(db.execute(sql).is_err(), "{sql}");
    }
    Ok(())
}
