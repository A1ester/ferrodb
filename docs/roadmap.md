# Release ledger

Each published tag requires format checks, strict Clippy, a full test run and an optimized build on Windows 11 and Ubuntu 22.04 under WSL. Benchmark figures are host observations in [benchmark.md](benchmark.md).

| Release | Milestone | Windows / Linux | Status |
| --- | --- | ---: | --- |
| v0.3.0 | Composite indexes, joins, grouping and NULL | 84 / 84 | Released |
| v0.4.0 | Snapshot isolation, page generations and key certification | 101 / 101 | Released |
| v0.5.0 | SQL expressions, constraints, spill and compaction | 123 / 123 | Released |
| v0.6.0 | PostgreSQL wire sessions | 143 / 143 | Released |
| v0.7.0 | Statistics, slotted leaves and seeded SQL comparison | 161 / 161 | Released |

### v0.4.0

Session branches share a disk-backed page directory. A single publisher certifies write sets and syncs the WAL. Exact key merging prevents phantom retargeting. Snapshot isolation allows write skew. SQLite 3.45.3 comparison with seed 987654 matched 504 queries and 9,362 rows across CLI and two HTTP sessions.

### v0.5.0

FCT5 stores constraints. External merge sorting, partitioned join and grouping share the operator budget. VACUUM publishes a complete shorter layout through the WAL. Seed 987654 matched 634 ordered queries and 11,940 rows on both systems against SQLite 3.45.3 and 3.37.2.

### v0.6.0

Loopback v3 uses the same snapshot registry as Studio. There are 15 real TCP integration cases. Both psycopg2 clients matched 472 queries and 10,422 rows with seed 987654. psql 14.2 listed relations and read column types on Ubuntu.

### v0.7.0

FCT7 persists NDV and equi-depth buckets. Connected inner joins use subset enumeration. A rewritten primary leaf becomes BPL2 with a sorted slot directory. Both platforms passed 96 rounds with seed 20261216, matching 2,310 queries and 36,569 rows per platform against SQLite, including concurrent snapshots. Separate CLI and HTTP comparisons with seed 987654 matched 634 queries and 11,940 rows each. The PostgreSQL driver independently matched the same 472 serial queries.
