use anyhow::Result;
use ferrodb::sql::{Database, Operator};
use serde_json::{json, Value};
use tempfile::{tempdir, TempDir};

fn database(sql: &str) -> Result<(Database, TempDir)> {
    let dir = tempdir()?;
    let mut db = Database::open(dir.path().join("queries.db"), 4, 8)?;
    db.execute_batch(sql)?;
    Ok((db, dir))
}

fn rows(db: &mut Database, sql: &str) -> Result<Value> {
    Ok(json!(db.execute(sql)?.rows))
}

fn find<'a>(node: &'a Operator, name: &str) -> Option<&'a Operator> {
    if node.name == name {
        Some(node)
    } else {
        node.children.iter().find_map(|c| find(c, name))
    }
}

#[test]
fn three_valued_truth_tables_in_where_and_having() -> Result<()> {
    let (mut db, _dir) =
        database("CREATE TABLE t(id INT PRIMARY KEY, n INT); INSERT INTO t VALUES (1,NULL)")?;
    //Negative cases distinguish False from Unknown using NOT.
    let terms = ["id=0", "n=0", "id=1"];
    let and = [[0, 0, 0], [0, 1, 1], [0, 1, 2]];
    let or = [[0, 1, 2], [1, 1, 2], [2, 2, 2]];
    for (op, table) in [("AND", and), ("OR", or)] {
        for (i, l) in terms.iter().enumerate() {
            for (j, r) in terms.iter().enumerate() {
                for (prefix, expected) in [("", 2), ("NOT", 0)] {
                    let expr = format!("{prefix} ({l} {op} {r})");
                    for clause in ["WHERE", "GROUP BY id, n HAVING"] {
                        let sql = format!("SELECT id FROM t {clause} {expr}");
                        assert_eq!(
                            !db.execute(&sql)?.rows.is_empty(),
                            table[i][j] == expected,
                            "{sql}"
                        );
                    }
                }
            }
        }
    }
    for op in ["=", "!=", "<>", "<", ">", "<=", ">="] {
        for expr in [
            format!("NULL {op} 3"),
            format!("id {op} n"),
            format!("n {op} NULL"),
            format!("NULL {op} NULL"),
        ] {
            let sql = format!("SELECT * FROM t WHERE {expr} OR NOT ({expr})");
            assert!(db.execute(&sql)?.rows.is_empty(), "{sql}");
        }
    }
    assert_eq!(
        rows(
            &mut db,
            "SELECT id FROM t WHERE NULL IS NULL AND NOT n IS NOT NULL OR id=2"
        )?,
        json!([[1]])
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT COUNT(*) FROM t HAVING SUM(n)=1 OR SUM(n) IS NULL"
        )?,
        json!([[1]])
    );
    Ok(())
}

#[test]
fn nullable_rows_persist_and_not_null_is_atomic() -> Result<()> {
    let (mut db, dir) = database(
        "CREATE TABLE t (id INT NOT NULL PRIMARY KEY, n FLOAT, s TEXT NOT NULL);
    INSERT INTO t VALUES (1,2,'x'),(2,NULL,'y'),(3,-.25,'z')",
    )?;
    for sql in [
        "INSERT INTO t VALUES (NULL,NULL,'w')",
        "INSERT INTO t VALUES (4,0,'v'),(5,0,NULL)",
        "UPDATE t SET s=NULL WHERE id=1",
        "UPDATE t SET id=NULL WHERE id=3",
    ] {
        assert!(db.execute(sql).is_err(), "{sql}");
    }
    assert_eq!(
        rows(&mut db, "SELECT q.id AS k FROM t AS q ORDER BY q.n")?,
        json!([[2], [3], [1]])
    );
    assert_eq!(
        rows(&mut db, "SELECT id FROM t ORDER BY n DESC")?,
        json!([[1], [3], [2]])
    );
    db.execute("UPDATE t SET n=NULL WHERE NOT n<0")?;
    drop(db);
    let mut db = Database::open(dir.path().join("queries.db"), 3, 8)?;
    assert_eq!(
        rows(&mut db, "SELECT id,n FROM t WHERE n IS NULL ORDER BY id")?,
        json!([[1, null], [2, null]])
    );
    assert_eq!(rows(&mut db, "SELECT id FROM t WHERE -1<n")?, json!([[3]]));
    db.execute("DELETE FROM t WHERE NOT (n=NULL OR n>0)")?;
    assert_eq!(rows(&mut db, "SELECT COUNT(*) FROM t")?, json!([[3]]));
    db.execute("DELETE FROM t WHERE n IS NOT NULL")?;
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*),COUNT(n) FROM t")?,
        json!([[2, 0]])
    );
    Ok(())
}

fn dataset(db: &mut Database, name: &str, n: usize, salt: usize) -> Result<Vec<Option<usize>>> {
    let keys: Vec<_> = (0..n)
        .map(|i| (!(i + salt).is_multiple_of(5)).then_some((i * 11 + salt) % 7))
        .collect();
    if n > 0 {
        let data = keys
            .iter()
            .enumerate()
            .map(|(id, key)| {
                let value = key.map_or_else(|| "NULL".into(), |k| k.to_string());
                format!("({id},{value},{})", id % 3)
            })
            .collect::<Vec<_>>()
            .join(",");
        db.execute(&format!("INSERT INTO {name} VALUES {data}"))?;
    }
    Ok(keys)
}

#[test]
fn hash_and_nested_loops_match_a_naive_reference_row_by_row() -> Result<()> {
    for (n, m) in [(0, 0), (0, 7), (5, 0), (8, 31), (49, 13), (26, 26)] {
        let (mut db, _dir) = database(
            "CREATE TABLE a(id INT PRIMARY KEY,k INT,p INT);
            CREATE TABLE b(id INT PRIMARY KEY,k INT,p INT)",
        )?;
        let left = dataset(&mut db, "a", n, 1)?;
        let right = dataset(&mut db, "b", m, 4)?;
        for kind in ["INNER", "LEFT OUTER"] {
            for (condition, on) in [
                "x.k=y.k",
                "y.k=x.k AND x.p=y.p AND y.id>x.id",
                "x.k<y.k",
                "x.k=y.k OR x.id=y.id",
            ]
            .iter()
            .enumerate()
            {
                let mut expected = Vec::new();
                for (i, l) in left.iter().enumerate() {
                    let start = expected.len();
                    for (j, r) in right.iter().enumerate() {
                        let equal = l.is_some() && l == r;
                        let ok = match condition {
                            0 => equal,
                            1 => equal && i % 3 == j % 3 && j > i,
                            2 => matches!((l,r),(Some(x),Some(y)) if x<y),
                            _ => equal || i == j,
                        };
                        if ok {
                            expected.push(json!([i, j]));
                        }
                    }
                    if kind == "LEFT OUTER" && expected.len() == start {
                        expected.push(json!([i, null]));
                    }
                }
                let sql=format!("SELECT x.id AS a_id,y.id AS b_id FROM a AS x {kind} JOIN b y ON {on} ORDER BY a_id, b_id");
                let result = db.execute(&sql)?;
                assert_eq!(
                    json!(result.rows),
                    json!(expected),
                    "{n} rows x {m} rows, {sql}"
                );
                assert_eq!(result.columns, ["a_id", "b_id"]);
                let hash = condition < 2;
                let operator = find(
                    result.operator.as_ref().unwrap(),
                    if hash { "HashJoin" } else { "NestedLoopJoin" },
                )
                .unwrap();
                assert_eq!(operator.actual_rows, Some(expected.len()));
                if hash {
                    assert!(operator.details.as_deref().unwrap().contains(if n < m {
                        "build left"
                    } else {
                        "build right"
                    }));
                }
            }
        }
    }
    Ok(())
}

const PEOPLE: &str = "
    CREATE TABLE people(id INT PRIMARY KEY,name TEXT,dept INT);
    CREATE TABLE departments(id INT PRIMARY KEY,region INT);
    CREATE TABLE regions(id INT PRIMARY KEY,zone TEXT);
    INSERT INTO people VALUES (1,'A',10),(2,'B',10),(3,'C',20),(4,'D',NULL),(5,'E',90);
    INSERT INTO departments VALUES (10,100),(20,NULL),(30,300);
    INSERT INTO regions VALUES (100,'west'),(300,'east');
";

#[test]
fn chained_and_self_joins_preserve_outer_rows_and_bind_aliases() -> Result<()> {
    let (mut db, _dir) = database(PEOPLE)?;
    assert_eq!(
        rows(
            &mut db,
            "SELECT p.name,d.id,r.zone FROM people p LEFT JOIN departments AS d
            ON d.id=p.dept LEFT JOIN regions r ON d.region=r.id ORDER BY p.name"
        )?,
        json!([
            ["A", 10, "west"],
            ["B", 10, "west"],
            ["C", 20, null],
            ["D", null, null],
            ["E", null, null]
        ])
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT p.name FROM people p LEFT JOIN departments d
        ON p.dept=d.id WHERE d.region IS NULL AND p.id>1 ORDER BY p.id"
        )?,
        json!([["C"], ["D"], ["E"]])
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT q.name AS peer, p.* FROM people p JOIN people q
        ON q.dept=p.dept AND p.id<q.id"
        )?,
        json!([["B", 1, "A", 10]])
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT * FROM people p INNER JOIN departments d
        ON d.id=p.dept WHERE p.id=d.region OR p.id=3"
        )?,
        json!([[3, "C", 20, 20, null]])
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT * FROM people p LEFT JOIN departments d ON 1=0 WHERE p.id=1"
        )?,
        json!([[1, "A", 10, null, null]])
    );
    let q = db.execute("SELECT p.name AS n FROM people p WHERE 3>=P.id ORDER BY n DESC LIMIT 2")?;
    assert_eq!(q.columns, ["n"]);
    assert_eq!(json!(q.rows), json!([["C"], ["B"]]));
    Ok(())
}

#[test]
fn text_float_keys_use_null_safe_grouping_but_never_join_nulls() -> Result<()> {
    let (mut db,_dir)=database("CREATE TABLE t(id INT PRIMARY KEY,k FLOAT,s TEXT);
        INSERT INTO t VALUES (1,-0.0,'x'),(2,0.0,'x'),(3,0,'x\0'),(4,NULL,'x'),(5,NULL,'x'),(6,0,NULL)")?;
    assert_eq!(
        rows(
            &mut db,
            "SELECT a.id,b.id FROM t a JOIN t b ON a.s=b.s AND a.k=b.k ORDER BY a.id,b.id"
        )?,
        json!([[1, 1], [1, 2], [2, 1], [2, 2], [3, 3]])
    );
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM t GROUP BY k,s ORDER BY k,s")?,
        json!([[2], [1], [2], [1]])
    );
    Ok(())
}

const NUMBERS: &str = "
    CREATE TABLE t(id INT PRIMARY KEY,a TEXT,b INT,n INT,x FLOAT);
    INSERT INTO t VALUES (1,'A',1,10,1.5),(2,'A',1,5,-.5),(3,'A',2,NULL,1.5),
      (4,'B',1,NULL,NULL),(5,NULL,1,5,0),(6,NULL,1,NULL,NULL);
";

#[test]
fn grouped_and_hidden_aggregates_obey_null_and_alias_rules() -> Result<()> {
    let (mut db, _dir) = database(NUMBERS)?;
    let sql = "SELECT a, b, COUNT(*), COUNT(n), SUM(n), AVG(n), MIN(n), MAX(n), SUM(x), AVG(x)
        FROM t GROUP BY a,b ORDER BY a,b";
    assert_eq!(
        rows(&mut db, sql)?,
        json!([
            [null, 1, 2, 1, 5, 5.0, 5, 5, 0.0, 0.0],
            ["A", 1, 2, 2, 15, 7.5, 5, 10, 1.0, 0.5],
            ["A", 2, 1, 0, null, null, null, null, 1.5, 1.5],
            ["B", 1, 1, 0, null, null, null, null, null, null],
        ])
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT a,COUNT(*) AS hits FROM t GROUP BY a
        HAVING SUM(n)>0 AND hits>=2 ORDER BY AVG(n) DESC"
        )?,
        json!([["A", 3], [null, 2]])
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT g.a AS label FROM t g GROUP BY g.a HAVING COUNT(g.n)=0"
        )?,
        json!([["B"]])
    );
    assert_eq!(
        rows(&mut db, "SELECT a FROM t GROUP BY a ORDER BY SUM(n) DESC")?,
        json!([["A"], [null], ["B"]])
    );
    assert_eq!(
        rows(&mut db, "SELECT MIN(a),MAX(a),MIN(x),MAX(x) FROM t")?,
        json!([["A", "B", -0.5, 1.5]])
    );
    assert_eq!(
        rows(&mut db, "SELECT b FROM t GROUP BY b ORDER BY b")?,
        json!([[1], [2]])
    );
    Ok(())
}

#[test]
fn empty_inputs_and_left_join_count_star_have_distinct_semantics() -> Result<()> {
    let (mut db, _dir) = database(PEOPLE)?;
    assert_eq!(
        rows(
            &mut db,
            "SELECT d.id,COUNT(*),COUNT(p.id),SUM(p.id) FROM departments d
        LEFT JOIN people p ON d.id=p.dept GROUP BY d.id ORDER BY d.id"
        )?,
        json!([[10, 2, 2, 3], [20, 1, 1, 3], [30, 1, 0, null]])
    );
    db.execute("DELETE FROM people")?;
    assert_eq!(
        rows(
            &mut db,
            "SELECT COUNT(*),COUNT(name),SUM(id),AVG(id),MIN(id),MAX(name) FROM people"
        )?,
        json!([[0, 0, null, null, null, null]])
    );
    assert_eq!(
        rows(&mut db, "SELECT dept,COUNT(*) FROM people GROUP BY dept")?,
        json!([])
    );
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM people HAVING SUM(id)>0")?,
        json!([])
    );
    assert_eq!(
        rows(&mut db, "SELECT MIN(id) FROM people HAVING COUNT(*)=0")?,
        json!([[null]])
    );
    Ok(())
}

#[test]
fn aggregates_preserve_integer_precision_and_report_overflow() -> Result<()> {
    let (mut db, _dir) = database(
        "CREATE TABLE t(id INT PRIMARY KEY,n INT);
        INSERT INTO t VALUES (1,9223372036854775807),(2,2),(3,-9223372036854775808)",
    )?;
    assert_eq!(rows(&mut db, "SELECT SUM(n) FROM t")?, json!([[1]]));
    assert!(db.execute("SELECT SUM(n) FROM t WHERE id<3").is_err());
    assert_eq!(
        rows(&mut db, "SELECT AVG(n) FROM t WHERE id<3")?,
        json!([[4611686018427387904.0]])
    );
    Ok(())
}

#[test]
fn invalid_names_and_aggregate_scopes_fail_on_empty_tables() -> Result<()> {
    let (mut db, _dir) = database(
        "CREATE TABLE a(id INT PRIMARY KEY,k INT); CREATE TABLE b(id INT PRIMARY KEY,s TEXT)",
    )?;
    for (sql, reason) in [
        ("SELECT id FROM a JOIN b ON a.id=b.id", "ambiguous"),
        ("SELECT a.id FROM a JOIN b ON id=b.id", "ambiguous"),
        (
            "SELECT a.id FROM a JOIN b ON a.id=b.id WHERE id=1",
            "ambiguous",
        ),
        (
            "SELECT COUNT(*) FROM a JOIN b ON a.id=b.id GROUP BY id",
            "ambiguous",
        ),
        ("SELECT a.id FROM a x JOIN b x ON x.id=x.id", "duplicate"),
        ("SELECT a.id FROM a x JOIN b y ON x.id=y.id", "unknown"),
        ("SELECT * FROM a JOIN b ON a.id=b.s", "incompatible"),
        ("SELECT COUNT(*) FROM a WHERE COUNT(*)>1", "unknown"),
        ("SELECT MIN(unknown) FROM a", "unknown"),
        ("SELECT SUM(s) FROM b", "numeric"),
        ("SELECT MAX(k),id FROM a", "GROUP BY"),
        ("SELECT COUNT(*) FROM a HAVING k=1", "GROUP BY"),
        ("SELECT * FROM a GROUP BY id", "GROUP BY"),
        ("SELECT COUNT(*) FROM a ORDER BY id", "GROUP BY"),
        ("SELECT id AS n,k AS n FROM a ORDER BY n", "ambiguous"),
        (
            "SELECT k FROM a JOIN b ON a.id=b.id ORDER BY id",
            "ambiguous",
        ),
        ("SELECT missing.* FROM a JOIN b ON a.id=b.id", "unknown"),
    ] {
        let error = db.execute(sql).unwrap_err().to_string();
        assert!(error.contains(reason), "{sql}: {error}");
    }
    for sql in [
        "SELECT COUNT(SUM(k)) FROM a",
        "SELECT SUM(*) FROM a",
        "SELECT a.* AS n FROM a",
        "SELECT * FROM a RIGHT JOIN b ON a.id=b.id",
        "SELECT a.id FROM a JOIN b",
    ] {
        assert!(db.execute(sql).is_err(), "{sql}");
    }
    Ok(())
}

fn assert_stats(node: &Operator, executed: bool) {
    assert_eq!(node.actual_rows.is_some(), executed, "{}", node.name);
    assert_eq!(node.pages.is_some(), executed, "{}", node.name);
    assert_eq!(node.elapsed_us.is_some(), executed, "{}", node.name);
    if executed && !node.children.is_empty() {
        assert_eq!(
            node.pages.unwrap(),
            node.children.iter().map(|c| c.pages.unwrap()).sum::<u64>()
        );
        assert!(
            node.elapsed_us.unwrap()
                >= node
                    .children
                    .iter()
                    .map(|c| c.elapsed_us.unwrap())
                    .sum::<f64>()
        );
    }
    for child in &node.children {
        assert_stats(child, executed);
    }
}

#[test]
fn explain_analyze_measures_secondary_scan_and_both_join_branches() -> Result<()> {
    let (mut db, _dir) = database(PEOPLE)?;
    db.execute("CREATE INDEX people_dept ON people(dept)")?;
    let query = "SELECT d.region,COUNT(*) AS total FROM people p JOIN departments d ON d.id=p.dept
        WHERE p.dept=10 GROUP BY d.region HAVING COUNT(*)>1 ORDER BY total LIMIT 1";
    let dry = db.execute(&format!("EXPLAIN {query}"))?;
    assert_eq!(dry.kind, "explain");
    assert_eq!(dry.scanned_rows, 0);
    assert!(dry.visited_pages.is_empty());
    assert_stats(dry.operator.as_ref().unwrap(), false);
    let result = db.execute(&format!("EXPLAIN ANALYZE {query}"))?;
    assert_eq!(result.kind, "analyze");
    assert_eq!(result.scanned_rows, 5);
    let op = result.operator.unwrap();
    assert_stats(&op, true);
    assert!(op.pages.unwrap() > 0);
    for (name, count) in [
        ("SECONDARY_INDEX_SCAN", 2),
        ("SEQ_SCAN", 3),
        ("Filter", 2),
        ("HashJoin", 2),
        ("Aggregate", 1),
        ("Having", 1),
        ("Sort", 1),
        ("Project", 1),
        ("Limit", 1),
    ] {
        assert_eq!(find(&op, name).unwrap().actual_rows, Some(count), "{name}");
    }
    assert_eq!(rows(&mut db, query)?, json!([[100, 2]]));
    let nested =
        db.execute("EXPLAIN ANALYZE SELECT * FROM people p JOIN departments d ON p.dept<d.id")?;
    let op = nested.operator.unwrap();
    assert_eq!(find(&op, "NestedLoopJoin").unwrap().actual_rows, Some(5));
    assert_stats(&op, true);
    let result = db.execute("EXPLAIN ANALYZE SELECT COUNT(*) FROM people p WHERE p.dept=10")?;
    assert_eq!(result.plan, "SECONDARY_INDEX_SCAN");
    assert_eq!(result.scanned_rows, 2);
    Ok(())
}
