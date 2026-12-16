# FerroDB architecture

Each table has a clustered primary B+ tree and zero or more secondary B+ trees. A primary leaf stores a complete typed row or an overflow pointer. A secondary leaf stores a sortable tuple ending in the primary key. The SQL executor follows this suffix back to the clustered tree.

```text
CLI / local HTTP studio / PostgreSQL v3
          |
       Database
          |
  lexer -> parser -> binder and planner -> executor
                         |                 |
                       catalog       primary + secondary trees
                         |                 |
                         +---- BufferPool -+---- private spill file
                                   |
                                 Pager
                                   |
                         database + incremental WAL
```

The pager holds an exclusive file lock until close. A second open fails while that lock is held. Studio shares an Engine. Its owner lock serializes durable publication and checkpoint operations. Query execution uses a separate session branch.

## File format version 2

Pages are 4,096 bytes. A `PageId(u32)` maps to byte offset `u64::from(id) * 4096`. The pager owns page zero. Other pages use zero as the end of a chain or an absent link. Fixed-width page headers and primary records are little-endian. Ordered numeric key components use big-endian bytes.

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
| `BPL1` | Entry count | Next leaf | Legacy i64 key, u32 encoded length and value |
| `BPL2` | Entry count, payload start | Next leaf | Sorted 12-byte slots, gap, inline values and tail pointers |
| `BPO1` | Byte count | Next overflow page | Up to 4,084 bytes |
| `BSL1` | Entry count, prefix budget | Next leaf | Secondary tuples |
| `BSI1` | Separator count, prefix budget | Leftmost child | Secondary separators with right child IDs |
| `BSO1` | Chunk length, zero | Next suffix page | Up to 4,084 suffix bytes |
| `FREE` | Next free page | Unused | Unused |

Primary tree pages use a u16 count at offset 4. The next two bytes are reserved except on BPL2 leaves. Secondary pages use two u16 fields at offsets 4 and 6. All links are u32. Allocation pops the free-list head first, then extends the page count if needed. Freeing a page pushes it onto the list. Deleting data makes space reusable without shrinking the file.

[Catalog pages](../src/storage/catalog.rs) form a chain. Its concatenated payload holds a map from ASCII-folded table names to schemas, primary-key positions, tree orders, root IDs and row counts. Both metadata and typed rows use bincode 1.3 `DefaultOptions` with variable-length integers. The [row decoder](../src/sql/catalog.rs) checks the column count, types, finite floats and agreement between the stored primary key and the index key.

The v0.3 catalog payload begins with `ff 46 43 54 33` (0xff followed by `FCT3`). The first byte cannot begin a legacy bincode map length. A table adds a list of index names, ordered column offsets and root page IDs. Columns carry a `not_null` flag. The [catalog decoder](../src/sql/catalog.rs) loads an unmarked v0.2 map with only the primary key marked non-null and an empty index list. A successful SQL write saves the extended catalog. Reads and rolled-back transactions leave the old payload intact. Existing row tags 0–2 retain their meanings. Tag 3 represents SQL NULL and has no payload.

The [tree codec](../src/btree/page.rs) stores up to 1,000 encoded bytes inline. Larger entries store a u32 pointer to a private overflow chain. The length field always describes the complete encoded row, capped at 16 MiB. Every overflow page except the last must be full.

### Slotted primary leaves

The [BPL2 codec](../src/btree/slotted.rs) packs a 12-byte header, one 12-byte slot per key and the cell region. The u16 at byte 6 gives the absolute start of that region. Free space equals this offset minus `12 + 12 × count`. Each slot has an i64 key and a u32 descriptor.

* Bit 31 clear denotes an inline cell. Bits 0–15 hold the byte offset and bits 16–30 hold the length. Inline cells follow key order.
* Bit 31 set denotes overflow. Bits 0–23 hold the full encoded length minus one. Bits 24–30 give the ordinal of the u32 chain pointer counting backwards from byte 4096. The pointer for ordinal zero starts at 4092.

The two payload sequences meet with no gap. A rewrite repacks the leaf, coalescing all unused space between the directory and the cell region. A BPL1 leaf fits in BPL2 with exactly the same byte budget. Rewrites participate in normal WAL and snapshot rules. VACUUM converts remaining legacy leaves. Keep a checkpointed backup before upgrade.

A point lookup binary-searches the in-page keys and decodes just the chosen cell. SQL primary point intervals and secondary back-lookups use this path. Scanning, rewriting or inspecting an entire leaf validates increasing keys, offsets, lengths, pointer order and complete coverage of the cell region. A point probe only checks the header and selected slot. This layout provides structural validation. Ordinary pages do not have a full-page checksum.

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

## Ordered secondary keys

For `CREATE INDEX ix ON orders(status, amount)`, [key encoding](../src/btree/key.rs) concatenates three self-delimiting fields in the order `status, amount, id`. The final signed integer makes each key unique even when thousands of rows share the same indexed values. Fields have a fixed schema, so a byte comparison never needs to compare different numeric types.

| Field | Tag | Following bytes in lexical order |
| --- | --- | --- |
| NULL | `00` | None |
| INT | `01` | Flip the sign bit and emit eight big-endian bytes |
| FLOAT | `02` | Canonicalize signed zero, complement negative bit patterns and flip the sign bit of nonnegative ones, then emit big-endian bytes |
| TEXT | `03` | UTF-8, with each `00` escaped as `00 ff` and a final `00 00` |

Integers sort across zero and text prefixes sort before longer strings, including embedded zero bytes. SQL rejects non-finite floats. The same encoder produces composite join and group keys. NULL handling is specific to each operator.

[Secondary pages](../src/btree/secondary_page.rs) reserve `t = min(1000, floor(4084 / (m − 1)) − 12)` inline bytes per key at order `m`. Each entry holds a u32 total length, up to `t` bytes, an overflow head if longer, and a right child ID on internal pages. This bounds the largest node by one page. The leaf owns the immutable suffix chain. An internal separator borrows its reference. [Rebalancing](../src/btree/secondary.rs) repairs parent minima and forward links, merges siblings or redistributes keys, and contracts a one-child root. Inspection validates level order, subtree minima and leaf links through the cache bypass.

[CREATE INDEX](../src/sql/index.rs) builds a new tree from primary rows in batches of at most 256, ending a batch once encoded keys reach 1 MiB. It resumes at the next representable primary key, checks the source cardinality and installs the root in the catalog. The index name is unique across the database. INSERT adds every tuple. UPDATE deletes the old tuple and inserts its replacement when any indexed component or the primary key changes. DELETE removes the tuples before removing the row. DROP INDEX and DROP TABLE release leaf-owned overflow chains and tree pages to the same free list. Primary pages, secondary pages, allocation metadata and the catalog use a single commit record. Rollback restores the saved catalog together with page undo. Recovery therefore needs no separate index rebuild.

## Snapshot isolation

[Engine and Session](../src/sql/mvcc.rs) separate transaction IDs from publication order. A session pins an immutable generation and its catalog at BEGIN. Autocommit statements pin a read view for their operation. The registry tracks transaction ID, start sequence and the oldest active sequence. A view includes exactly the commits published through its start sequence plus its own changes. A reader that starts during WAL synchronization can still pin the prior generation.

The `ff 46 43 54 34` catalog stores a creator ID high-water mark. New row payloads have marker `ff 52 34`, then little-endian u64 xmin and u64 xmax, followed by typed fields. Zero xmax denotes a live version. Unmarked legacy rows have creator zero. The old page stays immutable when a writer supersedes a row. Its expiration is recorded separately as the pair of creator and expirer IDs plus the ending commit sequence. Deletes, primary-key moves and reuse of a deleted key all participate in conflict tracking. Only current rows need durable storage. Process-local intervals expire with their readers and restart begins with no active snapshots.

[Disk snapshots](../src/storage/snapshot.rs) copy the initial logical pages once into an anonymous scratch file. A two-level directory groups 256 page references per block. Subsequent commits share unchanged blocks and slots, storing only replaced pages. Slots carry CRC32 checks and return to the allocator when their last view releases them. Idle sessions retain weak frame identities. Rebinding invalidates replaced frames, including pages recycled through FREE. The scratch file can reach the database size plus the generations held by overlapping readers. Each session owns a separate LRU and private spill file.

At commit a writer certifies its exact primary-key write set against intervals published since its start. A changed schema invalidates stale writers. DDL requires an unchanged base generation. With an unchanged base, the owner installs changed pages and allocation metadata. After disjoint commits, it merges final row images by key while maintaining all affected indexes. A range update therefore cannot capture a newly inserted phantom. The owner prepares the next page view, appends a single WAL transaction, syncs it, then publishes the view and ends old intervals. On failure the private branch is discarded. A durable I/O fault fences subsequent writes.

The watermark drops conflict records once their end sequence is visible to the oldest reader. Physical scratch slots use reference reclamation independently. A checkpoint changes the durable base without invalidating any pinned view. A process restart recovers only committed WAL records. This is snapshot isolation. Transactions writing disjoint rows may still exhibit write skew.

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

The [parser](../src/sql/parser.rs) uses recursive descent. Precedence is parentheses, `NOT`, `AND`, then `OR`. The [predicate binder](../src/sql/predicate.rs) checks every branch before execution. Any comparison involving NULL yields Unknown. Negation preserves Unknown. False dominates AND and True dominates OR. WHERE, HAVING and ON accept only True. IS NULL and IS NOT NULL always give a definite answer. Sorting places NULL first ascending and last descending. The [planner](../src/sql/plan.rs) resolves columns and coerces literals before deriving inclusive integer intervals. Equality and ordered primary-key comparisons create bounds. `AND` intersects usable bounds. `OR` requires a bound in every branch and merges overlapping or adjacent intervals. An isolated `!=` yields no usable bounds.

The planner compares a sequential traversal with direct probes or range descents. A descent costs `max(1, ceil(log_order(max(1, N))))` logical units. Sequential cost adds the expected input prefix to one descent. Index cost adds estimated candidates to the cost of the expected interval descents. A finite interval is capped by its integer width and table cardinality. Without usable statistics a one-sided range or residual-only predicate uses a one-third heuristic. A nonblocking limit reduces expected work. Point probes win ties.

For each secondary index the planner intersects conjuncts on the leftmost equality prefix (including `IS NULL`) and accepts one range dimension after it. The half-open bound for a prefix `p` ends at its shortest bytewise successor. Strict lower and inclusive upper limits use the same successor rule. A comparison excludes the NULL run. Conditions under OR or NOT stay residual. For instance, `status = 'Paid' AND amount >= 100` seeks to the encoded pair and stops at the successor of the Paid prefix. A predicate on amount alone cannot seek this index.

Without statistics the secondary estimate divides cardinality by 16 per equality and by 3 or 8 for a one-sided or two-sided range, rounding up at each step. For depth `h`, estimated candidates `r` and index width `k` in columns, the score is `h + r × (1.2 + 0.2h) + 0.01k`. The candidate pays for a seek and primary lookups, with a small width penalty. The optimizer picks the cheapest eligible path. These fixed selectivities can mispredict skewed data. A fully fixed tuple is ordered by the primary suffix. For other secondary ranges, `ORDER BY pk ASC` needs a sort and the scan cannot claim early termination. An ordered primary scan can still win for a short limit.

### Statistics and join enumeration

[ANALYZE](../src/sql/statistics.rs) reads the primary tree once per table in the transaction snapshot. It spools rows subject to the workspace budget, projects one non-NULL column at a time and sorts values, spilling if necessary. Equal-depth buckets differ in size by at most one row. There are up to 32 per column, reduced for short inputs and wide text. The catalog stores row and NULL counts, exact non-NULL distinct counts, extrema, per-bucket distinct counts and endpoint frequencies. A repeated boundary value can occupy several buckets. The rank estimator sums all its endpoint counts. Inside a bucket, remaining distinct values share its remaining frequency. Numeric ranks use linear interpolation, other interior values use a midpoint. Conjunctive bounds intersect in rank space on each column. Combining columns assumes independence.

FCT7 reads the FCT5, FCT4, FCT3 and legacy v2 payloads with absent statistics. Statistics publish in the catalog transaction. Row mutations, including merged writes, invalidate the affected distribution. Adding or dropping a column invalidates it as well. Immutable statistics are shared across snapshot catalogs. Refresh them with `ANALYZE table_name` or `ANALYZE`. The Statistics tab reads these values from the current session and never collects them automatically.

The [join search](../src/sql/relational/reorder.rs) uses dynamic programming for two through ten inputs when statistics are present. The binder resolves column references in the original SQL scope first. For each connected subset, the search considers extending the cheapest left-deep prefix along an equality edge. On columns A and B the estimated pair fraction is the product of their non-NULL fractions divided by the larger nonzero distinct count. If neither side contains a non-NULL value the fraction is zero. Missing per-column counts fall back to primary cardinality or a square-root heuristic. Cost accumulates hash input and output rows. Correlated columns can bias the product of multiple estimates.

Every conjunct runs as soon as all referenced sources are available. The final join restores logical column offsets by a precomputed permutation so wildcard projections, residual filters, groups and ordering retain their original meanings. The operation tree exposes physical aliases in order. Outer joins, disconnected equality graphs, larger joins and the separate extended expression path keep their original order.

### Query execution

The [cursor](../src/btree/cursor.rs) retains a decoded leaf and visits its successor only on demand. It loads overflow values for requested records. The [executor](../src/sql/executor.rs) rechecks predicates, reuses ascending primary-key order and stops after the requested number of matches. Other single-column orders on simple scans use a bounded top-N heap with a limit or a full sort otherwise. The secondary cursor reads one tuple and fetches its primary row per pull. Input position breaks ties. Updates and deletes first collect matching keys to prevent rebalancing from revisiting records. Client results are still collected for transport.

`EXPLAIN` only binds and estimates. `EXPLAIN ANALYZE` consumes the same pipeline with per-operator clocks and discards projected data after measuring it. Each node reports estimated and actual rows, cumulative logical page visits and cumulative microseconds including its child. Join nodes sum page visits from both input branches. Timings at parent operators include work below them. Ancestor totals must not be added together. Regular queries skip per-row timers. `visited_pages` records first visits in execution order. `page_reads` counts storage fetches separately from logical accesses.

## Joins and aggregation

The [binder](../src/sql/relational/bind.rs) resolves each table alias in join order. Unqualified names must have exactly one source. A WHERE conjunct confined to the base table or an inner input can enter its access plan. Predicates on a nullable right input of LEFT JOIN stay above the join so that filtering cannot invent null-extended matches.

[HashJoin](../src/sql/relational/join.rs) extracts cross-input equalities from AND terms and builds a hash table over the smaller actual input. Each key references a list of row positions. A NULL component disqualifies the key. Probe hits are checked against the complete ON expression. Per-left-row match lists preserve duplicates and permit a left build even for LEFT JOIN. Only unmatched left rows receive NULL padding. With no usable equality, NestedLoopJoin tests every pair. Join order follows the SQL text. Estimated work is the sum of input sizes for hashing or their product for nested loops.

[HashAggregate](../src/sql/relational/aggregate.rs) maps encoded group keys to accumulator slots. NULL values group together. Projection, HAVING and ORDER BY share aggregate calls, including expressions absent from the select list. COUNT(*) counts rows. Column aggregates skip NULL inputs. Integer SUM uses an i128 accumulator and checks the final i64 result. AVG produces FLOAT. An ungrouped aggregate starts with one group even on empty input. Both counts return zero and other aggregates return NULL on an empty group. GROUP BY creates no groups for an empty input.

The [relational executor](../src/sql/relational.rs) can materialize input rows, join matches and grouped results in anonymous scratch files. HAVING precedes ordering and limiting. Multi-column sorts use each field’s own direction. Large joins can exceed the page cache budget because operator storage is separate. A session reads each input from the same transaction snapshot.

## Studio inspection

| Endpoint | Purpose |
| --- | --- |
| `GET /api/btree/{table}` | Primary topology and leaf links |
| `GET /api/btree/{table}?index={name}` | Secondary topology with decoded key tuples |
| `GET /api/tree?table={table}&index={name}` | Query-parameter variant of the tree endpoint |
| `GET /api/page/{id}` | Current logical image, metadata and contiguous half-open byte ranges |
| `GET /api/wal` | Health, owner flag, transaction ID, LSNs, file size and up to 128 recent events |
| `POST /api/transaction` | JSON action of `begin`, `commit`, `rollback` or `checkpoint` |
| `POST /api/checkpoint` | Checkpoint and return buffer statistics |
| `GET /api/next-key?table=orders` | Suggested key from the rightmost leaf |

Tree and page inspection use `BufferPool::peek` without admission, eviction, counter increments or recency changes. [Page Inspector](../src/web/page.rs) parses the same 4 KiB bytes shown in the hex and ASCII panes. Page zero shows an encoded view of the current header. A dirty page can differ from the base file. Page LSN identifies its most recent committed WAL image while indexed. A missing value means no such image is currently indexed. Buffer inspection shows current frame state, while tree highlights use the query's captured page visits.

## Expressions, constraints and DDL

Simple statements retain the original [bound access paths](../src/sql/plan.rs). The [expression parser](../src/sql/expr/parse.rs) handles arithmetic, concatenation, CASE, predicates, aliases, nonrecursive WITH, subqueries, DISTINCT and OFFSET. The [runtime](../src/sql/expr/run.rs) evaluates scalar expressions in row scopes that can reference enclosing queries. CASE evaluates the selected branch. Division by zero produces NULL. Extended joins can use a nested loop over rewindable buffers. Simple equijoins continue to use the smaller-side hash path.

The `FCT5` catalog persists default values, CHECK tokens, foreign key definitions and the unique-index registry. Legacy catalogs load with no added constraints. [Index maintenance](../src/sql/index.rs) checks a unique prefix before inserting its primary-key suffix. A tuple containing NULL bypasses the uniqueness probe. CHECK rejects False and permits Unknown. [Foreign keys](../src/sql/ddl.rs) require primary or unique parent keys. Immediate MATCH SIMPLE checks skip a reference containing NULL. A statement scans referencing tables in batches, probing their parent trees. The same validation runs again when the publisher merges disjoint key updates, preventing a concurrent parent delete from leaving a dangling child.

Adding or dropping a column rewrites the clustered records in the current transaction. Index definitions track retained column positions. Renames update dependent definitions. Unsupported dependent drops fail before publication. A constraint failure uses normal transaction undo.

## Bounded external operators

The default workspace target is 8 MiB per operator. [Row buffers](../src/sql/spill.rs) charge estimated row storage, including text and hash overhead. Anonymous temporary files contain length-prefixed rows. Operator drops close files on normal completion and errors. Stable external sorting forms ordered runs and alternates pairs of input and output tapes for each merge pass. LIMIT can stop the final output stream. A hash join partitions both inputs consistently. A skewed partition is processed in blocks with rescans of the other side. Aggregation can sort an oversized partition and fold equal adjacent keys. The cost of skew is additional I/O.

`spill_bytes` counts bytes written including run framing, and `spill_files` counts file creations. These totals exclude the storage engine's private WAL staging. The budget is an intermediate working target, not a process RSS cap. The current decoded row, an oversized value, minimum accumulator state, OS and I/O buffers and final client results require additional memory.

## Physical compaction

[Vacuum](../src/sql/vacuum.rs) checkpoints the base and pins a disk snapshot. It resets a private page layout, packs sorted primary records into leaves, balances the final split and builds parent levels from subtree minima. [Secondary construction](../src/btree/bulk.rs) follows the prior ordered leaf chain, fetches each primary row and regenerates sorted tuples, including overflow suffixes. A fresh catalog records all new roots. The result has no FREE chain.

Shortening a file requires a committed WAL image for every surviving non-header page. Replay validates that coverage before rewriting or truncating the base file. It syncs the shortened data, publishes the new header and only then recycles the log. A crash between truncation and header replacement replays from the old header and full WAL. Existing readers keep their pinned generation. Stale writers must restart after the physical layout changes.

## PostgreSQL v3 on loopback

The [listener](../src/pgwire/mod.rs) binds exactly one requested IPv4 loopback port. The accept thread admits up to 64 worker connections. The listener is opt-in. The startup deadline is 10 seconds, the startup frame limit is 10,000 bytes and ordinary message bodies are limited to 16 MiB. SSL and GSS encryption requests receive a negative response. The server accepts UTF-8 clients without a password. The process owns one database, regardless of the user and database labels in StartupMessage.

Each socket owns a separate MVCC session. HTTP and TCP publish into the same registry. A disconnect drops its private transaction. The listener shuts sockets and joins workers before the process checkpoints the file. The Studio WAL panel polls the listener counter and refreshes idle schema views when another client publishes.

The [message handler](../src/pgwire/query.rs) keeps prepared statements and bound portals per session. Parse locates positional markers outside literals, identifiers and comments. Bind validates formats, decodes typed parameters and quotes text before a single substitution pass. Describe reports result metadata without executing the statement. Execute can suspend a portal at a row boundary. The portal retains its materialized result until the client consumes or releases it. A connection can hold up to 256 statements and 64 portals with a combined 64 MiB budget for their SQL text and names. This limit excludes results. Sync ends an extended cycle. An extended error discards subsequent messages through Sync. ReadyForQuery reports idle (I), active (T) or failed (E). A failed explicit transaction requires a rollback or a transaction end before further queries.

Metadata reflects the current snapshot through read-only virtual relations. Use `information_schema.tables`, `information_schema.columns` and `information_schema.schemata` for the public schema. The [catalog adapter](../src/pgwire/metadata/catalog.rs) exposes a subset of pg_class, pg_attribute, pg_type, pg_namespace, pg_index, pg_indexes, pg_tables, pg_am and pg_database. Synthetic object identifiers are local to a schema snapshot. INT, FLOAT and TEXT map to int8, float8 and text. The PostgreSQL version string selects client protocol conventions. SQL syntax, storage and visibility follow FerroDB. psql 14.2 supports `\dt` here. For a table definition query `information_schema.columns` ordered by `ordinal_position`. The full `\d name` sequence requires additional PostgreSQL-specific casts and catalogs. Parameter and projection types are inferred for native scalars and common field expressions. Supply explicit parameter OIDs when preparing more complex expressions.
