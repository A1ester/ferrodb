# FerroDB architecture

Each table has one clustered B+ tree. Its leaves hold complete rows or links to overflow pages, eliminating a separate heap lookup.

```text
CLI / local HTTP studio
          |
       Database
          |
  lexer -> parser -> bound predicate -> executor
                         |                 |
                       catalog       one B+ tree per table
                         |                 |
                         +---- BufferPool -+---- private spill file
                                   |
                                 Pager
                                   |
                         database + incremental WAL
```

The pager holds an exclusive file lock until close. A second open fails while that lock is held. The studio shares a single database behind a mutex.

## File format version 2

Pages are 4,096 bytes. A `PageId(u32)` maps to byte offset `u64::from(id) * 4096`. The pager owns page zero. Other pages use zero as the end of a chain or an absent link. Fixed-width fields use little-endian byte order.

| Header byte offset | Type | Meaning |
| ---: | --- | --- |
| 0 | 8 bytes | ASCII `FERRODB` followed by a zero byte |
| 8 | u32 | Format version, currently 2 |
| 12 | u32 | Page size, currently 4,096 |
| 16 | u32 | First catalog page |
| 20 | u32 | Total page count, including the header and free pages |
| 24 | u32 | Head of the free list |
| 28 | 16 bytes | Random database identity from the OS |
| 44 | u64 | Checkpoint LSN |
| 52 | u32 | IEEE CRC32 of all 4,096 bytes with this field zeroed |

The [pager](../src/storage/pager.rs) locks the database and validates the header before replay. The unused tail is zero-filled. Legacy files require an explicit `--upgrade-v1 FILE` copy. The converter keeps page IDs and the v1 data layout, assigns a fresh UUID and starts at checkpoint LSN zero.

| Page tag at offset 0 | Offset 4 | Offset 8 | Payload from offset 12 |
| --- | --- | --- | --- |
| `CAT1` | Next catalog page | Byte count | Catalog fragment |
| `BPI1` | Separator count | Leftmost child | Repeated i64 separator and u32 right child |
| `BPL1` | Entry count | Next leaf | Repeated i64 key, u32 encoded length and value |
| `BPO1` | Byte count | Next overflow page | Up to 4,084 bytes |
| `FREE` | Next free page | Unused | Unused |

Tree pages use a u16 count followed by two reserved zero bytes at offset 4. All other link and count fields in the table are u32. Allocation pops the free-list head first, then extends the page count if needed. Freeing a page pushes it onto the list. Deleting data makes space reusable without shrinking the file.

[Catalog pages](../src/storage/catalog.rs) form a chain. Its concatenated payload holds a map from ASCII-folded table names to schemas, primary-key positions, tree orders, root IDs and row counts. Both metadata and typed rows use bincode 1.3 `DefaultOptions` with variable-length integers. The [row decoder](../src/sql/catalog.rs) checks the column count, types, finite floats and agreement between the stored primary key and the index key.

The [tree codec](../src/btree/page.rs) stores up to 1,000 encoded bytes inline. Larger entries store a u32 pointer to a private overflow chain. The length field always describes the complete encoded row, capped at 16 MiB. Every overflow page except the last must be full.

## Tree navigation and balancing

Each table retains its original order `m` in the catalog. The supported range is 4–128. An internal node has at most `m` children. A leaf holds at most `m − 1` entries and must also fit in 4,084 payload bytes.

Every separator equals the minimum key of its right subtree. A search follows the child after all separators less than or equal to the requested key. A range scan descends once to its lower bound, then follows the forward leaf links through the inclusive upper bound.

```text
Order 4, inserting 30 into a full leaf

       [10 20 40]                  [30]
                                  /    \
                          [10 20] ---> [30 40]
```

The [balancer](../src/btree/balance.rs) considers every feasible leaf split. It measures each half by the larger of its entry-count fraction and byte-usage fraction, then minimizes the difference. The right leaf inherits the previous successor. Its first key stays in the leaf and is copied into the parent. Internal splits divide the child array at its midpoint and promote the intervening separator. A split can propagate up the saved search path and allocate a new root.

Deletion and shrinking updates repair a leaf when both occupancy fractions fall below half. An internal node needs repair when it has fewer than half the maximum children. The balancer combines adjacent siblings, merging into the left page if they fit or redistributing over the pair otherwise. It repairs separator minima and leaf links, frees surplus pages and replaces a single-child root with its child. An empty table keeps one leaf. The inspector walks levels breadth-first, checking key bounds, repeated page IDs and leaf links as it emits JSON.

## Cache and private writes

The [buffer pool](../src/storage/mod.rs) defaults to 64 frames. Its hash map locates resident pages. A hit updates a logical clock. A miss takes an empty frame or scans for the oldest timestamp. Full-page overwrites can miss without reading the previous bytes. Page counters describe engine transfers, including private spill traffic. They do not measure operating-system disk requests or every byte of log I/O.

Only one writer can own a database. A transaction keeps a copy of the catalog and header together with a set of changed page IDs. Evicted private images go to scratch space. Before commit, the previous versions remain reachable through the **committed** WAL offset index or the base file. This avoids retaining one 4 KiB undo image for every modified page. Reads try the resident frame, private spill, committed WAL and main file in that order.

## Transaction state and publication

```text
Idle --> Active                         BEGIN or implicit write
Active --> Idle                         COMMIT synced or ROLLBACK complete
Active --> Faulted                      publication or rollback I/O failure
Idle --> Faulted                        checkpoint failure
Faulted --> closed --> recovery --> Idle
```

1. `BEGIN` appends a marker. The transaction ID is its LSN. The owner sees its writes, including schema changes. Nested transactions are rejected.
2. A write outside an explicit transaction receives its own transaction. SQL scripts parse in full before execution. A SQL error aborts the open transaction, preserving previously committed statements. A read outside a transaction creates no WAL traffic.
3. At commit, serialize the changed catalog if necessary. Append each touched page once in page-ID order, then append `COMMIT` and call `sync_data()`. Only then install staged page offsets, release rollback state and acknowledge success. Earlier committed pages remain indexed without being copied to each subsequent transaction.
4. Rollback discards modified frames and private spill data, restores the old header and catalog and appends `ROLLBACK`. A missing terminal record also leaves the transaction invisible during recovery.
5. A publication or rollback failure fences the pool. Reads of database contents, writes, flushes and drop-time publication stop. Monitoring remains available. A failed commit sync triggers an attempt to trim the commit marker. If the trim cannot be confirmed, the outcome is unknown until reopen. A maintenance failure after durable commit leaves that commit successful and fences further work.

The HTTP layer checks ownership under the database mutex. Use a distinct `X-Ferro-Session` value per client and send `X-Ferro-Tx` with an expected active transaction ID to reject stale writes. Clients omitting the session header share an anonymous session. Other sessions receive HTTP 409 on conflicting operations. WAL and buffer monitoring remain available. After ten minutes without owner activity the next database access rolls back the idle transaction. This local coordination mechanism provides no user authentication.

## WAL format

[wal.rs](../src/storage/wal.rs) appends frames to `FILE.wal`. Each frame has a 52-byte prefix, a type-specific body and a four-byte trailing checksum. Integers use little-endian encoding. LSNs count records, starting at 1.

| Offset | Type | Field |
| ---: | --- | --- |
| 0 | 4 bytes | `FW02` |
| 4 | u32 | Record kind |
| 8 | 16 bytes | Database UUID |
| 24 | u64 | LSN |
| 32 | u64 | Transaction ID, zero for a checkpoint |
| 40 | u32 | Page ID, zero for control frames |
| 44 | u32 | Body length |
| 48 | u32 | IEEE CRC32 of prefix bytes 0 through 47 |
| 52 | variable | Body |
| 52 + length | u32 | IEEE CRC32 of the first 48 bytes concatenated with the body |

| Kind | Value | Body |
| --- | ---: | --- |
| BEGIN | 1 | Empty |
| PAGE_WRITE | 2 | Complete 4,096-byte page image |
| COMMIT | 3 | Three u32 values for catalog root, total page count and free-list head |
| ROLLBACK | 4 | Empty |
| CHECKPOINT | 5 | Empty |

The cost in WAL bytes for a successful transaction touching D distinct pages is `56 + 4,152 × D + 68`, excluding any separate checkpoint marker. Writing a page several times within a transaction produces one final image. A second transaction that changes one page appends 4,276 bytes regardless of how many other pages remain in the WAL.

## Checkpoint and recovery

A manual SQL `CHECKPOINT`, CLI `.checkpoint`, API checkpoint or a clean close can apply the log. Automatic maintenance runs at transaction boundaries when the WAL reaches 8 MiB or has 1,024 distinct committed page images. Embedded callers can change either limit with `BufferPool::set_checkpoint_limits`. A large active transaction can exceed these thresholds until it ends.

1. A live checkpoint appends and syncs its marker. Startup uses the existing log. Recovery checks the main header first and validates every complete frame, including its UUID, both checksums, type, length, page ID and LSN sequence. It verifies transaction boundaries and coverage of newly allocated pages before changing the database.
2. Maintain a temporary index of page offsets per open transaction. Only a complete valid commit publishes that index into the recovery plan. Discard unfinished work, a physically short final prefix or body, and rolled-back images. Reject complete corrupt frames. Already checkpointed LSNs cannot overwrite newer data.
3. Apply the last committed image of each page, sync page data, write the checksummed header with the consumed LSN, then sync the database. Truncate and sync the WAL last. An interrupted apply with the old valid header replays the same images. If the new header is already durable, the same WAL is skipped.
4. Restart with an empty WAL and the next LSN. Keep a database and its WAL together. Copy a closed, checkpointed database for a portable backup.

The recovery contract assumes a valid main header and a filesystem that honors synchronization. A torn main header is detected and requires a trusted backup. Per-frame integrity covers logged images. After checkpoint, ordinary data pages retain their original layout without permanent per-page CRCs or historical LSNs. The crash tests exercise process exit, simulated partial files and I/O failures. Hardware power loss and media repair are outside those tests.

## Planning and streaming

The [parser](../src/sql/parser.rs) uses recursive descent. Parentheses precede `AND`, which precedes `OR`. The [planner](../src/sql/plan.rs) resolves columns and coerces literals before deriving inclusive integer intervals. Equality and ordered primary-key comparisons create bounds. `AND` intersects usable bounds. `OR` requires a bound in every branch and merges overlapping or adjacent intervals. An isolated `!=` yields no usable bounds.

The planner compares a sequential traversal with direct probes or range descents. A descent costs `max(1, ceil(log_order(max(1, N))))` logical units. Sequential cost adds the expected input prefix to one descent. Index cost adds estimated candidates to the cost of the expected interval descents. A finite interval is capped by its integer width and table cardinality. A one-sided range or residual-only predicate uses a one-third heuristic. A nonblocking limit reduces expected work. Point probes win ties. These estimates use no histograms.

The [cursor](../src/btree/cursor.rs) retains a decoded leaf and visits its successor only on demand. It loads overflow values for requested records. The [executor](../src/sql/executor.rs) rechecks predicates, reuses ascending primary-key order and stops after the requested number of matches. Other orders use a bounded top-N heap with a limit or a full sort otherwise. Input position breaks ties. Updates and deletes first collect matching keys to prevent rebalancing from revisiting records. Client results are still collected for transport.

`EXPLAIN` only binds and estimates. `EXPLAIN ANALYZE` consumes the same pipeline with per-operator clocks and discards projected data after measuring it. Each node reports estimated and actual rows, cumulative logical page visits and cumulative microseconds including its child. All I/O occurs at the scan in this unary pipeline. Ancestor totals must not be added together. Regular queries skip per-row timers. `visited_pages` records first visits in execution order. `page_reads` counts storage fetches separately from logical accesses.

## Studio inspection

| Endpoint | Purpose |
| --- | --- |
| `GET /api/btree/{table}` | Validated topology and leaf links |
| `GET /api/page/{id}` | Current logical image, metadata and contiguous half-open byte ranges |
| `GET /api/wal` | Health, owner flag, transaction ID, LSNs, file size and up to 128 recent events |
| `POST /api/transaction` | JSON action of `begin`, `commit`, `rollback` or `checkpoint` |
| `POST /api/checkpoint` | Checkpoint and return buffer statistics |
| `GET /api/next-key?table=orders` | Suggested key from the rightmost leaf |

Tree and page inspection use `BufferPool::peek` without admission, eviction, counter increments or recency changes. [Page Inspector](../src/web/page.rs) parses the same 4 KiB bytes shown in the hex and ASCII panes. Page zero shows an encoded view of the current header. A dirty page can differ from the base file. Page LSN identifies its most recent committed WAL image while indexed. A missing value means no such image is currently indexed. Buffer inspection shows current frame state, while tree highlights use the query's captured page visits.
