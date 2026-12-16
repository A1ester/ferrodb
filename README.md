# FerroDB

FerroDB is an embedded relational database written in Rust. Run it inside an application, open a terminal shell, or start the offline SQL workbench. An optional PostgreSQL v3 listener shares the executor and snapshots with Studio.

**v0.7.0** adds persistent column statistics, cost-based inner join ordering and slotted primary leaves. In Studio, open **Statistics**, choose **Analyze all** and select a column to inspect its histogram. Compare the join order and row estimates in **Execution Plan** before and after collection.

**v0.6.0** introduced a loopback PostgreSQL wire listener. Connect a local client, query the active schema and watch its transaction alongside Studio in **Transactions / WAL**.

**v0.5.0** introduced scalar expressions and subqueries, CTEs, constraints and ALTER TABLE. Large sorts, joins and groups can spill to disk. `VACUUM` repacks live rows and secondary indexes into a shorter file.

**v0.4.0** introduced snapshot isolation. Studio sessions A and B can query different committed versions of the same primary and secondary trees. In **Transactions / WAL**, watch active views, the oldest snapshot, retained intervals and write conflicts. A changed row has one winning writer. A losing transaction must restart from BEGIN.

**v0.3.0** introduced persistent composite secondary indexes, SQL NULL semantics, inner and left joins, and grouped aggregates. Run `EXPLAIN ANALYZE` to see which input builds the hash table, how many rows survive HAVING, and which index pages the engine reads. Primary and secondary changes share the same write-ahead log (WAL) transaction.

![FerroDB Studio tracing a lookup through the orders composite index](docs/studio.png)

## Quick start

FerroDB uses Rust 2021. The repository pins Rust 1.99.0 for reproducible builds. Install Rust with rustup and a native linker for your platform. The first build downloads crate dependencies.

```sh
git clone https://github.com/A1ester/ferrodb.git
cd ferrodb
cargo build --release --locked
```

**Windows 10/11** — Double-click `target\release\ferrodb.exe`. You can also copy just that executable into a writable folder and launch it there.

**Linux** — Run `./target/release/ferrodb` in a terminal. On a machine without a graphical session, use `--cli` or `--no-browser`.

With no arguments, FerroDB opens or creates `ferrodb.db` beside the executable, binds to `127.0.0.1:8080` and opens your default browser. When the port is busy, it tries the next port. The terminal prints the selected URL. Keep the process running while you work. Press **Ctrl+C** in the terminal to checkpoint and exit.

HTML, CSS, JavaScript, icons and charts ship inside the binary. The workbench runs offline without a package manager, CDN or separate web server.

### Opening an earlier database

Back up a closed, checkpointed v0.3–v0.6 file before opening it in v0.7. A catalog-changing commit saves FCT7. Legacy BPL1 leaves remain readable alongside slotted BPL2 leaves. Rewriting a leaf converts it in the same WAL transaction. Run `VACUUM;` for a full rewrite and reopen the database to verify it. Keep the backup for downgrades.

#### v0.2 files

Close and checkpoint the old instance, then back up the database. Open it directly with v0.3. The first committed write saves a new catalog, keeping existing records and the v2 page header. Primary keys are non-null. Other columns in existing tables allow NULL. Keep the backup for downgrades because v0.2 cannot read the new catalog.

### Opening a v0.1 database

The file format changed in v0.2. Close the old server after a successful checkpoint. Back up the file and keep any pending `.journal` with it. If a journal remains, use v0.1 to finish recovery first. From a directory containing the new executable and your old database, run the following commands (use `./ferrodb` on Linux).

```powershell
.\ferrodb.exe --upgrade-v1 inventory.db
.\ferrodb.exe --db inventory.db.v2.db
```

The converter validates the v1 header and file length, assigns a fresh database identity and copies pages to a new file. It leaves the original untouched and refuses to overwrite an existing destination. Keep the original until you have checked the copy. A regular open rejects v1 files and foreign WALs.

### Try a query

1. Choose **Load Sample DB** to create the [sample tables](examples/sample.sql). Loading again opens the existing orders without resetting edits. Conflicting table names stop the import.
2. Paste the query below and press **Ctrl+Enter**. The grid shows four orders and the status bar reports `INDEX_SCAN`.
3. Choose **Explain** to see the estimated work. Replace the predicate with `amount > 100` and compare the `SEQ_SCAN` plan.
4. Open **B+Tree Inspector** to see the pages visited. Search for a key or a page such as `P7`. Click a node or an occupied **Buffer Pool** frame to inspect its header, fields, hex and ASCII. Inspection bypasses cache admission and counters.

```sql
SELECT id, amount, status
FROM orders
WHERE id >= 4 AND id <= 7
ORDER BY amount DESC;
```

Try the composite index and a grouped join on the same data. The first query on a fresh sample reads five matching orders. Select `idx_orders_status_amount` in **B+Tree Inspector** to see the range. Switch to **PRIMARY** to view the lookups. The second query retains customers who have no paid orders. Their order count is zero and their total is NULL.

```sql
EXPLAIN ANALYZE
SELECT id, amount FROM orders
WHERE status = 'Paid' AND amount >= 100
ORDER BY amount DESC;

SELECT c.id, c.name, COUNT(o.id) AS paid_count, SUM(o.amount) AS total
FROM customers c LEFT JOIN orders o
  ON c.id = o.customer_id AND o.status = 'Paid'
GROUP BY c.id, c.name
HAVING COUNT(o.id) <= 2
ORDER BY total DESC, c.id;
```

To build another access path over existing rows, run `CREATE INDEX idx_customer ON orders(customer_id)`. Use `DROP INDEX idx_customer` to release its pages. Sample loading preserves edited rows and adds the status/amount index on older sample databases.

Run the following statements one at a time. Check **Execution Plan** for actual row counts and cumulative operator timings. In **Transactions / WAL**, observe the active writer and compare the LSN and WAL size before and after a checkpoint.

```sql
EXPLAIN ANALYZE SELECT * FROM orders ORDER BY id ASC LIMIT 10;
BEGIN TRANSACTION;
UPDATE orders SET status = 'Review' WHERE id = 1;
SELECT * FROM orders WHERE id = 1;
ROLLBACK;
CHECKPOINT;
```

Editor tabs keep independent output and error state. The session selector chooses which transaction an editor uses. Tabs targeting the same session share its snapshot. The schema explorer opens table previews. Studio also supports resizable panes and columns, multiple editor tabs, query snippets, result filtering, local history and light or dark themes. Query history is stored in your browser for each database path. Use **History → Clear** to remove it.

### Command line

```sh
cargo run --release -- --cli --db inventory.db --cache 64 --order 8
```

```sql
CREATE TABLE stock (id INT PRIMARY KEY, name TEXT, price FLOAT);
INSERT INTO stock VALUES (1, 'Keyboard', 119.00), (2, 'Stand', 69.50);
EXPLAIN SELECT name FROM stock WHERE id = 2;
SELECT * FROM stock WHERE id >= 1 AND id <= 2 ORDER BY price DESC;
```

End SQL with a semicolon. Piped input stops at the first error with a nonzero status. Closing the shell with an active transaction rolls it back. The shell also accepts `.tables`, `.schema stock`, `.checkpoint`, `.help` and `.quit`.

| Flag | Default | Effect |
| --- | --- | --- |
| `--upgrade-v1 FILE` | off | Write a new v2 copy to `FILE.v2.db` and exit |
| `--cli` | off | Start the terminal shell |
| `--db FILE` | `ferrodb.db` beside executable | Use a specific file. Relative arguments start in the current directory |
| `--work-mem BYTES` | 8388608 | Workspace target per blocking operator, in bytes |
| `--cache N` | 64 | Allocate 1–65,536 cache frames |
| `--order N` | 6 | Set the maximum child count for new trees, from 4 to 128 |
| `--pg-port PORT` | off | Serve PostgreSQL v3 on this exact loopback port. Zero selects a free port |
| `--port PORT` | 8080 | Select the first loopback port to try. Zero asks the OS to choose |
| `--no-browser` | off | Start Studio without opening a browser |

### Connecting a local SQL client

Start the server in one terminal and connect from another. Replace the executable path as needed on Windows.

```sh
./target/release/ferrodb --db inventory.db --pg-port 5433 --no-browser
psql -X -h 127.0.0.1 -p 5433 -U local -d ferrodb
```

```python
import psycopg2

conn = psycopg2.connect(host="127.0.0.1", port=5433, dbname="ferrodb", user="local")
try:
    with conn, conn.cursor() as cursor:
        cursor.execute("SELECT column_name, data_type FROM information_schema.columns "
                       "WHERE table_name = %s ORDER BY ordinal_position", ("stock",))
        print(cursor.fetchall())
finally:
    conn.close()
```

Use only on a trusted computer. Every local client that can reach this port can read and change the opened file. Startup names label a connection to the same file. There is no password challenge or TLS. The service stays disabled unless requested. Studio shows the actual port and live client count and can copy a psql command. The listener cannot be combined with `--cli`.

The wire subset supports simple queries, prepared statements with positional parameters, text and basic binary values, and transaction status. Use FerroDB SQL and the supported metadata views described in [architecture](docs/architecture.md). PostgreSQL extensions, full catalog introspection, COPY and asynchronous cancellation are outside this subset.

### Embed the engine

Add the repository as a local Cargo dependency, for example `ferrodb = { path = "../ferrodb" }`.

```rust
use ferrodb::sql::Database;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut db = Database::open("inventory.db", 64, 8)?;
    let result = db.execute("SHOW TABLES")?;
    println!("{:?}", result.rows);
    db.checkpoint()?;
    Ok(())
}
```

Use `execute_batch` for a script. The parser checks the full script first. Outside an explicit transaction each successful write commits separately. Within a transaction a SQL error aborts the entire transaction. `COMMIT` syncs the WAL. `db.checkpoint()` copies committed changes to the main file.

### Concurrent sessions

```rust
use ferrodb::sql::{Database, Engine};
use std::sync::{Arc, Mutex};

fn main() -> anyhow::Result<()> {
    let engine = Engine::new(Arc::new(Mutex::new(Database::open("shared.db", 64, 8)?)));
    let mut a = engine.session()?;
    let mut b = engine.session()?;
    a.execute_batch("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1)")?;
    b.execute("BEGIN")?;
    a.execute("DELETE FROM t")?;
    assert_eq!(b.execute("SELECT * FROM t")?.rows.len(), 1);
    b.execute("COMMIT")?;
    assert!(b.execute("SELECT * FROM t")?.rows.is_empty());
    engine.checkpoint()
}
```

Create one Engine per open file. Route shared operations through its sessions. An explicit transaction starts its snapshot at BEGIN. Conflicting writes abort at commit. Disjoint updates merge without re-evaluating predicates. Snapshot isolation permits write skew across separate keys. Dropping a session discards private writes.

### Expressions and integrity

```sql
CREATE TABLE teams (id INT PRIMARY KEY, name TEXT UNIQUE);
CREATE TABLE jobs (id INT PRIMARY KEY, team INT REFERENCES teams(id),
                   qty INT DEFAULT 2 CHECK(qty >= 0));
INSERT INTO teams VALUES (1, 'west');
INSERT INTO jobs(id, team) VALUES (10, 1), (11, 1);
UPDATE jobs SET qty = qty + 3 WHERE id IN (10, 11);
WITH q AS (SELECT id, qty FROM jobs WHERE qty BETWEEN 1 AND 8)
SELECT DISTINCT CASE WHEN qty >= 5 THEN 'ready' ELSE 'wait' END AS stage
FROM q ORDER BY stage LIMIT 10 OFFSET 0;
ALTER TABLE jobs ADD COLUMN note TEXT DEFAULT 'queued';
SELECT id, note || '!' FROM jobs WHERE note LIKE 'q%'
  AND qty = (SELECT MAX(qty) FROM jobs);
VACUUM;
```

Use **Buffer Pool → Vacuum**, `.vacuum` in the shell, or SQL `VACUUM` outside an explicit transaction. The result reports the original and compacted byte lengths. Compression needs temporary space for the read image, new layout and WAL. Run `cargo run --release --example vacuum` to measure a rebuild, or `cargo run --release --example spill` to compare workspace settings.

## SQL support

| Operation | Supported forms |
| --- | --- |
| Schema | `CREATE TABLE`, `DROP TABLE`, `CREATE INDEX name ON table (col, …)`, `DROP INDEX`, `SHOW TABLES`, `DESCRIBE` |
| Schema changes | `ALTER TABLE … ADD COLUMN`, `DROP COLUMN`, `RENAME COLUMN … TO`, `RENAME TO`, `VACUUM` |
| Integrity | `UNIQUE`, `CREATE UNIQUE INDEX`, `DEFAULT`, `CHECK` and immediate `FOREIGN KEY` references |
| Expressions | `+ - * / %`, `\|\|`, `CASE WHEN`, `LIKE`, `IN`, `BETWEEN`, `NOT`, `DISTINCT`, `OFFSET`, scalar subqueries, nonrecursive `WITH` |
| Types | `INT` (signed 64-bit), `FLOAT` (finite 64-bit), `TEXT` (UTF-8). Optional column `NOT NULL` and exactly one non-null integer primary key |
| Writes | `INSERT INTO … VALUES` with optional target columns and default values, `UPDATE … SET` with expression assignments, `DELETE FROM` |
| Reads | `SELECT *`, qualified wildcards and columns, `AS` aliases, `WHERE`, multi-column `ORDER BY … ASC/DESC`, `LIMIT` |
| Joins | Table aliases, chained `[INNER] JOIN` and `LEFT [OUTER] JOIN` with `ON`. Equality keys use hashing. Other joins use nested loops |
| Groups | `GROUP BY` one or more columns, `HAVING`, `COUNT(*)`, `COUNT(col)`, `SUM`, `AVG`, `MIN`, `MAX`. HAVING and ORDER BY accept aggregate expressions and projection aliases |
| Predicates | `=`, `!=`, `<>`, `<`, `<=`, `>`, `>=`, `IS NULL`, `IS NOT NULL`, parentheses, `NOT`, `AND`, `OR` |
| Transactions | `BEGIN [TRANSACTION]`, `COMMIT`, `ROLLBACK`, `CHECKPOINT` |
| Statistics | `ANALYZE` collects every table, `ANALYZE orders` targets one. After row changes refresh the affected tables |
| Plans | `EXPLAIN SELECT` estimates work without executing. `EXPLAIN ANALYZE SELECT` executes and measures the operator tree |

Keywords and ASCII identifiers are case-insensitive. Enclose strings in single quotes and escape apostrophes by doubling them. The parser accepts line and block comments.

Comparisons with NULL return Unknown, including `NULL = NULL`. WHERE, HAVING and ON require True. NULL sorts **first in ascending order** and **last in descending order**. GROUP BY puts all NULLs for a key in the same group. Column aggregates ignore NULL. On empty input without GROUP BY, counts are zero and the other aggregates return NULL. Column comparisons require matching types. A FLOAT column accepts an INT literal.

## Internals

```mermaid
flowchart TD
    Studio[Embedded web assets] --> HTTP[Axum on loopback]
    HTTP --> Engine[MVCC sessions]
    PG[PostgreSQL v3 on loopback] --> Engine
    Engine --> DB[Database]
    CLI[Terminal shell] --> DB
    API[Rust caller] --> DB
    DB --> SQL[Lexer / Parser / Planner / Executor]
    SQL --> Catalog[Catalog]
    SQL --> Index[Primary and secondary B+ trees]
    Index --> Pool[LRU buffer pool]
    Catalog --> Pool
    Pool --> Pager[4096-byte pager]
    Pager --> WAL[Append and sync WAL]
    WAL --> Checkpoint[Validate and checkpoint]
    Checkpoint --> Files[(Database file)]
```

The planner compares `SEQ_SCAN`, `INDEX_SCAN` and `SECONDARY_INDEX_SCAN` using the table size, tree order, candidate ranges and limit. An index on `(status, amount)` can seek by status or by status plus an amount range. An amount-only predicate has no usable prefix. Each secondary tuple ends in the integer primary key. The cursor fetches that row and checks the full predicate. Simple scans can stop at a limit when input order suffices. Blocking single-column sorts with a limit use a bounded heap. Each result includes plan type, rows visited, affected rows, page reads and elapsed time. See [architecture](docs/architecture.md) for the page layout, splitting, deletion, cache and recovery algorithms.

### Scope and durability

- A database file has one exclusive owner. Studio serializes requests within a session. Sessions use private caches over immutable disk generations. Publication is serialized. Studio retires idle sessions on subsequent requests after ten minutes.
- A write transaction appends changed pages once and syncs its commit record. Checkpoints run automatically at 8 MiB of WAL or 1,024 distinct committed dirty pages. Checkpoint and close the database before copying it. During recovery keep `FILE.wal` with its matching `FILE`.
- A rollback or publication failure fences the database. Stop the process, preserve both files, resolve the I/O error and reopen. Check committed state before retrying an uncertain commit. A damaged header or complete WAL frame stops recovery. [Recovery details](docs/architecture.md) describe the failure boundaries.
- Studio binds only to loopback and checks browser origins. Local programs can access the service without credentials. Use it on a trusted machine. The HTTP request limit is 2 MiB.
- Rows can occupy up to 16 MiB. Set `--work-mem` or `Database::set_work_mem` to control intermediate work outside the page cache. The result arrays, individual decoded rows and I/O buffers use additional memory. Studio reports spill file counts and bytes written. Index builds are synchronous. Concurrent DDL conflicts conservatively with intervening writes. Join enumeration covers connected inner equijoins of up to ten sources in the relational path. Outer joins retain input order. Recursive CTEs and cascading referential actions are outside this release.

## Statistics and query planning

```sql
ANALYZE;
EXPLAIN ANALYZE SELECT c.name, o.id AS first_id, p.id AS second_id
FROM orders o JOIN orders p ON o.customer_id=p.customer_id
JOIN customers c ON o.customer_id=c.id
WHERE c.tier='Gold' AND o.id<p.id
ORDER BY o.id, p.id;
```

The histogram stores up to 32 equal-depth buckets per column. NDV counts distinct non-NULL values. A table change invalidates obsolete distributions. **Statistics** displays stored ranges, NULL counts and per-bucket frequencies for the selected session. Both statistics and index choices follow the transaction snapshot.

## Performance

Run `cargo run --release --locked --example optimizer` to compare the same ordered queries before and after collecting statistics. The [benchmark notes](docs/benchmark.md) include the data distribution, intermediate counts, elapsed times and a separate hot-leaf comparison against a database created by v0.6.0.

Run `cargo run --release --example mvcc` for concurrent read/write measurements. The [measurement notes](docs/benchmark.md) describe the workload. Reproduce the query and snapshot differential with `python tools/sqlite_diff.py` after building the release binary. The engine itself requires neither Python nor SQLite.

### Historical v0.3.0 baseline

| Rows | Insert + checkpoint (ms) | PK (µs) | Unindexed (µs) | Secondary + lookup (µs) | LIMIT 10 (µs) |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1,000 | 24.49 | 10.53 | 429.59 | 17.14 | 17.12 |
| 10,000 | 169.49 | 19.18 | 4,354.32 | 49.54 | 26.45 |
| 50,000 | 627.25 | 32.65 | 24,144.57 | 64.85 | 39.59 |

With 10,000 events and 100 buckets, an inner hash join returned 10,000 rows in 10.230 ms. Grouping the events by bucket with `COUNT(*)` and `SUM(id)` returned 100 rows in 5.616 ms.

These are medians of three Windows 11 release runs, with one client, 64 frames and order 128. The unindexed and secondary probes read the same label by equal-valued non-key columns. The write timer ends before building the index. The [benchmark notes](docs/benchmark.md) report the separate primary baseline, raw timings, percentiles and cache conditions.

## Development

The integration suite uses Python 3 with the standard sqlite3 module as a separate reference process. Provide `python` on Windows or `python3` on Linux. The generator uses a fixed seed by default. To replay a longer workload set `FERRO_FUZZ_SEED=20261216` and `FERRO_FUZZ_ROUNDS=96` in the environment and run `cargo test --test fuzz_diff -- --nocapture`. Each failure reports its seed and statement.

```sh
rustup component add rustfmt clippy
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
cargo run --release --locked --example benchmark
```

The tests compare indexed queries with sequential scans and hash joins with nested loops. They cover NULL truth tables, empty groups, v0.2 catalog reads, index rebalancing and process exit before checkpoint, foreign WALs, partial writes, CRC failures, rollback I/O faults, early scan termination, ordered and shuffled inserts, tree balancing, query planning, CLI scripts and HTTP routes. The HTTP suite sends requests directly to the router without opening a port. Protocol tests bind ephemeral loopback ports for real TCP sessions, malformed frames, visibility, rollback and restart. Run `python -B tools/pg_client.py` with psycopg2 installed for the separate driver and SQLite comparison. Pass `--psql /path/to/psql` to include a psql table listing.

## License

[MIT](LICENSE)
