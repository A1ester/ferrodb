# FerroDB benchmark

## v0.7.0 planning and slotted leaves

Windows 11 x86-64, Core 9 270H, Rust 1.99.0 release. Run `cargo run --release --locked --example optimizer`. The [workload](../examples/optimizer.rs) uses one client, 64 frames, order 64 and a 64 MiB intermediate workspace. Each case measures seven calls to `Database::execute` following one warm-up. Medians include result construction. All ordered columns and rows are checked outside the timers. The first pass uses an unanalyzed catalog, the second uses the same data after ANALYZE. Collecting statistics on 4,610 rows took 16.271 ms once, excluded from both sets of query timings.

| Case | Returned | Before (ms) | After (ms) | Decision |
| --- | ---: | ---: | ---: | --- |
| Three-way join | 512 | 183.2912 | 5.6008 | Join dims to picked first |
| Frequent value | 4,080 | 12.5519 | 3.3268 | Secondary lookup to sequential scan |
| Rare value | 16 | 0.0510 | 0.0488 | Secondary lookup both times |

The 4,096 facts and 512 dimension rows share 16 keys. Joining those first produced 131,072 rows and 2,942,080 temporary bytes. The two-row selection table matches exactly two dimension rows, so joining that pair first reduced the intermediate to two rows and eliminated spill writes. The timing difference includes avoided materialization and file I/O. The skewed index covers a two-value indicator on the facts table. Caches remain warm and the before/after order is fixed. The small difference on the rare value does not establish a speedup.

### Direct point probes

Run `cargo run --release --locked --example slotted -- PATH_TO_V0_6_BINARY`. The [fixture](../examples/slotted.rs) uses the v0.6.0 binary to write a single 64-row leaf at order 128. The current binary opens that file and compacts a separate copy into BPL2. All point and range results match byte for byte. Both probes use the current implementation, four frames and a warmed leaf. Each format gets a warm-up and seven alternating rounds of 20,480 lookups, with key `(37 × i) mod 64`. The timed loops verified zero additional disk reads.

| Layout | Median of round means per get (ns) |
| --- | ---: |
| BPL1, decode complete leaf | 8,928.545 |
| BPL2, binary search slots | 337.837 |

These are direct B+ tree reads of short inline records. They exclude SQL parsing, multi-level descent, cold I/O, overflow and client transport. They do not characterize full-query latency.

## v0.6.0 local PostgreSQL clients

Run `python -B tools/pg_client.py --rounds 18` after a locked release build. Under WSL supply the Linux executable with `--exe` and optionally a psql binary with `--psql`. The [harness](../tools/pg_client.py) starts one temporary Studio process with an ephemeral PostgreSQL port, tree order 64 and 64 frames. A single persistent local psycopg2 client uses simple queries with client-side parameter adaptation. It loads 10,000 two-column rows, checkpoints and tests one key and an ordered 100-row range. Each case discards 50 warm-ups and measures 500 requests by nearest-rank percentile. Each step advances the key by 37 with wraparound.

| Host and client | One row P50 / P95 (µs) | 100 rows P50 / P95 (µs) |
| --- | ---: | ---: |
| Windows 11, psycopg2 2.9.12, libpq 18.3 | 420.100 / 583.500 | 629.800 / 801.200 |
| Ubuntu 22.04 WSL, psycopg2 2.9.2, libpq 14.24 | 147.170 / 317.257 | 208.912 / 323.409 |

Each row is one run on the Core 9 270H with Rust 1.99.0. Timing includes Python execute through fetchall, encoding, TCP, SQL execution and decoding. Equality checks, connection setup and restart checks are outside the timer. Both the client libraries and filesystem differ between runs. These single-client observations cannot isolate OS overhead, network throughput or multiuser scaling.

In the same runs the driver matched 10,422 SQLite result rows across 472 ordered queries (seed 987654). The harness also checked a long HTTP snapshot against a PostgreSQL update, the live client count, a dropped writer and recovery after server termination. psql 14.2 on Ubuntu listed the table, queried its column types and read its own change before rollback. The separate Rust TCP tests exercise Extended Query and binary values.

## v0.5.0 external operators and compaction

Windows 11 x86-64, Core 9 270H, Rust 1.99.0 release. Run `cargo run --release --locked --example spill`. The [comparison](../examples/spill.rs) uses 10,000 rows, 256 groups, a 256-row dimension, order 64 and 64 frames. Each case starts with a warm-up pair, then takes five paired measurements with alternating budget order. Times are medians for full `Database::execute` calls including result construction. Output equality is checked outside the timers.

| Query | Result rows | 64 MiB (ms) | 64 KiB (ms) | Temporary files | Bytes written |
| --- | ---: | ---: | ---: | ---: | ---: |
| Sort | 10,000 | 16.063 | 73.815 | 13 | 1,382,392 |
| Group with count and sum, ordered | 256 | 13.643 | 170.137 | 137 | 1,221,479 |
| Hash join, ordered | 10,000 | 27.058 | 187.687 | 30 | 3,539,372 |

The final two columns describe the final 64 KiB execution including output ordering. All 64 MiB runs wrote zero spill bytes. File counts are cumulative creations. These figures measure the time cost of bounding intermediate buffers on this machine. They exclude setup and do not measure peak process memory.

Run `cargo run --release --locked --example vacuum`. The [compaction case](../examples/vacuum.rs) uses 16 frames, order 64, a unique text index and a checked integer default. It inserts 10,000 records, deletes 8,000 and checkpoints. One timed VACUUM reduced the main file from 2,613,248 to 278,528 bytes in 76.287 ms. Reopening verified the 2,000 surviving rows, sum, unique rejection and an indexed read. The sizes exclude temporary files and the WAL. The savings depend on the initial occupancy.

## v0.4.0 concurrent snapshots

Windows 11 x86-64, Core 9 270H, Rust 1.99.0 release. Run `cargo run --release --locked --example mvcc`. The [harness](../examples/mvcc.rs) opens an isolated database per run with 2,048 rows, tree order 32 and 16 frames per pool. A zero-capacity channel starts each pair of operations on separate threads. A pinned session probes the original secondary key while another session updates the same indexed value by primary key and commits. Timers around `Session::execute` include binding, planning, row processing and result creation, and include WAL sync for the writer. Setup, handshake and verification are outside the timers.

| Run | Read mean / P50 / P95 (µs) | Write mean / P50 / P95 (µs) | Intervals before / after reader commit |
| --- | ---: | ---: | ---: |
| 1 | 57.44 / 51.6 / 85.9 | 2513.35 / 2532.2 / 3117.9 | 36 / 0 |
| 2 | 57.48 / 57.2 / 76.3 | 2913.65 / 2830.8 / 4106.9 | 36 / 0 |
| 3 | 84.07 / 79.9 / 138.2 | 4433.15 / 3740.4 / 8047.4 | 36 / 0 |

Each run excludes four warm-up pairs and measures 32 more. The median of the run means was 57.48 µs for reads and 2913.65 µs for updates. All updates kept the long reader on its original key. After commit its next query saw the changed key. This workload measures one hot row with warmed caches. It does not estimate parallel writer throughput.

## Archived v0.3.0 benchmark

Measured on December 16, 2026 on Windows 11 (10.0.26300), Intel Core 9 270H, x86-64, Rust 1.99.0, release profile. Each of three independent runs opened a fresh temporary database per size with order 128, 64 cache frames (256 KiB) and one client. The [CLI example](../examples/benchmark.rs) and Studio use the [same harness](../src/benchmark.rs).

```sh
cargo run --release --locked --example benchmark
```

## Secondary index and primary lookup

| Rows | Scan B (µs) | Secondary + lookup (µs) | Scan B / lookup | Rows examined |
| ---: | ---: | ---: | ---: | ---: |
| 1,000 | 429.59 | 17.14 | 25.06× | 1,000 / 1 |
| 10,000 | 4,354.32 | 49.54 | 87.90× | 10,000 / 1 |
| 50,000 | 24,144.57 | 64.85 | 372.33× | 50,000 / 1 |

Each key appears once in each of `id`, `mirror` and `probe`. The harness builds `idx_events_probe ON events(probe)` and checkpoints outside the timers. It alternates `SELECT label FROM events WHERE mirror = K` (Scan B) and the same projection filtered by `probe = K`. The first must use SEQ_SCAN. The second must use SECONDARY_INDEX_SCAN, including the primary lookup for the row. Both must return exactly `event-K`. The ratio divides the two unrounded median latencies. It describes a selective equality predicate, with no claim about duplicate-heavy or broad ranges.

## Primary probes, insertion and limits

| Rows | Insert + checkpoint (ms) | PK (µs) | Scan A (µs) | LIMIT 10 (µs) | All IDs (ms) |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1,000 | 24.49 | 10.53 | 311.04 | 17.12 | 0.38 |
| 10,000 | 169.49 | 19.18 | 2,866.95 | 26.45 | 3.65 |
| 50,000 | 627.25 | 32.65 | 16,961.10 | 39.59 | 19.83 |

Before secondary construction, Scan A uses the unindexed mirror and the primary probe uses `id`. The two scan baselines belong to separate phases. Cache state and adjacent work can differ. Each phase checks its own matching result and scan counts. PK probes visit one row. Both sequential probes examine every row.

| Rows | PK P50 (µs) | PK P95 (µs) | Scan A P50 (µs) | Scan A P95 (µs) |
| ---: | ---: | ---: | ---: | ---: |
| 1,000 | 8.90 | 17.80 | 279.40 | 477.40 |
| 10,000 | 17.70 | 33.20 | 2,808.30 | 3,072.00 |
| 50,000 | 33.50 | 48.80 | 16,061.30 | 22,059.60 |

Insert batches contain 500 rows each with integer ID, two copies, `bucket = id % 100` and a text label. Timing starts after building the SQL strings and includes parsing, execution, a WAL commit and sync per batch, and the final checkpoint. It excludes schema setup and secondary-index construction. The two ID queries visit and return ten or all rows respectively, including result allocation. Their output sizes differ.

## Joins and groups

| Operator | Input rows | Result rows | Elapsed (ms) |
| ---: | ---: | ---: | ---: |
| HashJoin | 10,000 + 100 | 10,000 | 10.230 |
| HashAggregate | 10,000 | 100 | 5.616 |

```sql
SELECT e.id, b.id FROM events e INNER JOIN buckets b ON e.bucket = b.id;
SELECT bucket, COUNT(*), SUM(id) FROM events GROUP BY bucket;
```

The 100 dimension rows are created and checkpointed outside the timers. The harness checks the physical plan, alternates the two statements and validates every returned key after timing. For bucket `b`, each group must have 100 rows and a sum of `495000 + 100b`. The join builds its hash table on the smaller input and returns pairs for all 10,000 events. Both figures include materializing the result. These queries perform different work, so their timings are reported separately.

## Measurement boundaries

Each read pair has two discarded warm-up pairs followed by 32 measured pairs, alternating the first query. Point keys follow `(7919i + 37) mod N`. A monotonic Rust `Instant` surrounds `Database::execute`. It includes parsing, planning, page access, filtering and output construction. Assertions, HTTP serialization and rendering are outside the interval. P50 and P95 are nearest ranks 16 and 31 of 32 observations. Summary cells are medians across three per-run means, per-run percentiles or batch write totals as appropriate.

Neither the buffer pool nor the OS file cache is cleared between probes. These are warmed, single-client measurements. They do not measure cold device latency, concurrent workloads, index maintenance during the bulk load or sustained throughput. The data schema differs from v0.2. Absolute times across versions are not directly comparable.

## Per-run measurements

Values below are rounded to two decimal places. A dash marks an operator measured only at 10,000 rows.

| Run | Rows | Insert (ms) | PK (µs) | Scan A (µs) | LIMIT (µs) | All (µs) |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 1,000 | 24.49 | 11.43 | 311.04 | 20.52 | 382.89 |
| 1 | 10,000 | 138.59 | 18.65 | 2,866.95 | 26.77 | 3,495.07 |
| 1 | 50,000 | 626.72 | 30.88 | 16,961.10 | 39.59 | 19,827.17 |
| 2 | 1,000 | 26.47 | 10.53 | 314.14 | 17.12 | 423.72 |
| 2 | 10,000 | 169.49 | 20.29 | 2,831.59 | 25.44 | 3,645.92 |
| 2 | 50,000 | 839.70 | 44.14 | 22,564.80 | 44.38 | 25,346.79 |
| 3 | 1,000 | 18.25 | 8.80 | 268.79 | 13.73 | 333.32 |
| 3 | 10,000 | 187.15 | 19.18 | 2,913.27 | 26.45 | 3,797.24 |
| 3 | 50,000 | 627.25 | 32.65 | 16,254.11 | 37.16 | 19,738.98 |

| Run | Rows | Scan B (µs) | Secondary (µs) | Join (µs) | Group (µs) |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 1,000 | 429.59 | 17.14 | — | — |
| 1 | 10,000 | 4,902.59 | 49.54 | 10,229.52 | 5,414.72 |
| 1 | 50,000 | 24,560.12 | 64.85 | — | — |
| 2 | 1,000 | 440.71 | 20.55 | — | — |
| 2 | 10,000 | 4,354.32 | 49.87 | 10,935.41 | 6,071.17 |
| 2 | 50,000 | 24,144.57 | 68.31 | — | — |
| 3 | 1,000 | 368.22 | 15.13 | — | — |
| 3 | 10,000 | 4,335.06 | 43.60 | 10,037.97 | 5,616.19 |
| 3 | 50,000 | 23,016.60 | 60.57 | — | — |

| Run | Rows | PK P50 (µs) | PK P95 (µs) | Scan A P50 (µs) | Scan A P95 (µs) |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 1,000 | 8.90 | 17.80 | 279.40 | 477.40 |
| 1 | 10,000 | 17.70 | 30.60 | 2,808.30 | 3,072.00 |
| 1 | 50,000 | 33.50 | 48.80 | 16,012.60 | 22,059.60 |
| 2 | 1,000 | 10.50 | 18.30 | 297.40 | 546.00 |
| 2 | 10,000 | 17.50 | 44.10 | 2,796.20 | 3,024.40 |
| 2 | 50,000 | 37.10 | 103.60 | 20,935.50 | 36,445.30 |
| 3 | 1,000 | 8.00 | 13.80 | 246.30 | 358.80 |
| 3 | 10,000 | 17.70 | 33.20 | 2,859.80 | 3,460.00 |
| 3 | 50,000 | 33.50 | 46.80 | 16,061.30 | 17,615.30 |
