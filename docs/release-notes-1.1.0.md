# wodenbase 1.1.0

These notes cover changes after `v1.0.9` through source commit `c76e7f2c`.

## Downloads

| Platform | GitHub | China download acceleration |
| --- | --- | --- |
| macOS Apple Silicon | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.1.0/wodenbase-1.1.0-macos-arm64.tar.gz) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.1.0/wodenbase-1.1.0-macos-arm64.tar.gz) |
| Linux x86_64 (glibc 2.17+) | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.1.0/wodenbase-1.1.0-linux-x86_64.tar.gz) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.1.0/wodenbase-1.1.0-linux-x86_64.tar.gz) |
| Linux ARM64 (glibc 2.17+) | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.1.0/wodenbase-1.1.0-linux-arm64.tar.gz) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.1.0/wodenbase-1.1.0-linux-arm64.tar.gz) |
| Windows x64 | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.1.0/wodenbase-1.1.0-windows-x86_64.zip) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.1.0/wodenbase-1.1.0-windows-x86_64.zip) |
| Build information | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.1.0/wodenbase-1.1.0-build-info.json) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.1.0/wodenbase-1.1.0-build-info.json) |
| SHA-256 checksums | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.1.0/SHA256SUMS) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.1.0/SHA256SUMS) |

Verify the archive against `SHA256SUMS` before extracting it.

## Overview

wodenbase 1.1.0 expands graph, full-text and vector retrieval, adds optional
parallel MySQL row replication, and improves SQL correctness, concurrency
and memory accounting. New operational interfaces include targeted vector
index rebuilds, `EXPLAIN ALTER TABLE`, independent Zone Map repair,
authorization reports and offline root password recovery.

The MySQL compatibility baseline remains **8.0.46**. Applications can combine
transactional SQL, analytical queries and AI retrieval over the same business
data, using familiar MySQL clients and native REST/MCP interfaces. See
the [compatibility guide](mysql80-compatibility.md) for supported forms and
intentional differences, and the [1.0.9 release notes](release-notes-1.0.9.md)
for the preceding release.

**Moving from 1.0.9 requires logical migration into a fresh data directory.**
The catalog and vector state changes affect format admission even for
databases without FULLTEXT or vector indexes. Physical restore and native
replication do not convert the old formats.

## Graph queries and transactional indexes

- Node property indexes support composite keys of up to eight typed
  properties. Unique-key node `MERGE` supports retryable business-key
  writes. Unique edge indexes and edge `MERGE` scope identity by label,
  direction, endpoints and typed key properties.
- Directional edge range indexes can be created online. Eligible traversals
  use the range while retaining label, property and snapshot checks.
- Bounded paths support `SHORTEST` and weighted `CHEAPEST` ranking, including
  multi-step `PATH` forms and `WALK`, `TRAIL` or `ACYCLIC` repetition rules.
  `PATH_COST`, `PATH_LENGTH`, `PATH_NODE_ID` and `PATH_EDGE_ID` expose results.
  Paths are limited to 16 total hops and a literal rank count of 1–64.
  Examined edge weights must be finite, nonnegative numbers.
- Graph queries support JSON batches, per-input limits, grouped aggregates
  and independent SQL queries as traversal seeds. `SHOW GRAPHS` lists graphs
  in the current database. Planning and traversal changes reduce repeated
  probes and allow eligible scans to stop at a read-only limit.
- Graph statistics, execution counters, logical graph archive tools and an
  offline import checker help inspect and transfer graph workloads.

Graph writes share SQL transactions and require session binary logging to
be off. Online builds retain brief preparation and publication barriers.
See [graph queries and operations](graph-queries.md) and
[graph DDL and transaction rules](graph-rag.md).

## Full-text ranking and diagnostics

- Boolean search adds nested groups, operand weights, negative score
  contributions and proximity windows. Query expansion performs two
  natural-language passes in one read view with bounded feedback.
- The `mixed` parser combines word tokenization with CJK ngrams. Per-index
  tokenizer settings are persisted and reused during maintenance.
- `BM25F` provides field-weighted ranking. `FT_EXPLAIN` exposes score
  contributions, `FT_TOKENS` and `FT_TOKEN_TRACE` inspect tokenization, and
  `FT_HIGHLIGHT` produces escaped HTML snippets with marked matches.
- Fixes cover transactional corpus counters, lossless counter keys,
  segmented position lists, collation-aware stopwords, partial-index
  membership, partition-local postings and online build consistency.
  Persistent builds can use external merge for high-cardinality inputs.
- Extended consistency checks compare visible documents, postings and
  corpus statistics.

BM25/BM25F scoring, query expansion and boolean weights follow documented
wodenbase semantics. Query expansion on RLS-enabled tables returns error
1235. A partial index does not restrict the logical scoring corpus.
See [full-text search](fulltext-search.md).

## Vector and hybrid retrieval

- `ALTER TABLE ... ALTER INDEX ... REBUILD` replaces one HNSW or IVF index.
  A partitioned table requires exactly one physical leaf target. This
  synchronous operation requires exclusive metadata access and supports
  `ALGORITHM=INPLACE, LOCK=EXCLUSIVE`.
- Persisted vector state includes build populations, calibration exceptions
  and initial raw-record state. Background maintenance can retrain growing
  IVF indexes and recode initial raw entries after model installation.
- HNSW and IVF fixes preserve NULL probe behavior, filter and snapshot
  semantics, independent scan limits and ordering at tied distance
  boundaries. A unique secondary key can require exact SQL completion.
  Pending quantizers retain exact completion even with an algorithm hint.
- Eligible unquantized IVF scans use conservative distance bounds to avoid
  scoring candidates that cannot enter the retained pool. DOT assignment
  includes a safeguard against severely imbalanced lists.
- `EXPLAIN ANALYZE` reports actual vector work, including list probes,
  candidates, heap reranks and exact fallbacks.
  `information_schema.WB_VECTOR_INDEXES` adds training, list occupancy and
  maintenance diagnostics.
- RRF fixes cover branch binding, alias resolution, zero-sized windows,
  branch-local materialization and score explanations. Vector branches
  apply distance and identity ordering before their limit and can avoid an
  ANN search when exact completion is already required. Branch diagnostics
  report execution status, duplicates and elapsed work.

Approximate recall remains workload-dependent. Compare with
`NO_VECTOR_INDEX` on the same snapshot and distinguish exact fallbacks
when evaluating ANN. See [vector indexes](vector-indexes.md),
[vector search](vector-search.md) and [hybrid search](hybrid-search.md).

## MySQL replication and binary logs

- Optional parallel workers execute independent GTID row transactions with
  source-ordered commits. Configure `WB_REPL_APPLY_WORKERS` from 1 to 16.
  The default remains one worker. Unsupported or dependent transactions
  use serial execution, including DDL, XA and changes requiring triggers,
  foreign keys, generated columns, expression indexes or partitioned tables.
- Segmented relay storage supports rotation and reclamation of consumed,
  unpinned segments. `WB_REPL_RELAY_SEGMENT_BYTES` defaults to 32 MiB.
  Rotation occurs at synchronized transaction boundaries, so a large
  transaction can exceed the threshold. Missing or truncated sealed
  segments fail recovery.
- The receiver negotiates zlib, zstd or uncompressed connections. Semi-sync
  reception requires uncompressed transport to be allowed. Retry limits,
  heartbeat handling and deterministic source error handling are tightened.
- `WAIT_FOR_EXECUTED_GTID_SET`, `SOURCE_POS_WAIT` and `MASTER_POS_WAIT`
  observe applied progress. Relay backlog diagnostics expose queued
  transactions and bytes.
- Forwarding preserves upstream GTIDs for row transactions and supported
  DDL, including atomic CTAS. Auto-position requests needing unavailable
  history fail with error 1236 and identify missing intervals.
- Restoring an exact full backup with a valid GTID baseline can bootstrap
  auto-positioned replication. A later PITR target has no automatic baseline.
- Binlog recovery and history validation are hardened. Row encoding and
  checksum work move outside the ordered commit section where eligible,
  and large pending row bodies can use quota-controlled temporary storage.
  New status counters expose preparation and commit-gate work.

The source must still use ROW/FULL. Parallel apply uses wodenbase storage-key
dependencies. MySQL `LOGICAL_CLOCK` and `DATABASE` scheduler selection remain
unsupported. See [MySQL replication](statement/replication/README.md) and
[replication resources](configuration-resources.md).

## SQL, B-tree and DDL correctness

- Expression and operator fixes cover SQL mode precedence, lazy `CASE`,
  NULL handling, source-free `LIMIT 0`, row-valued subqueries, `IGNORE`
  recovery, charset conversion and result metadata. Batch execution retains
  scalar diagnostics where required. Prepared long-data parameters take
  precedence over the execute packet's NULL bitmap.
- B-tree changes preserve composite key and range semantics, bound repeated
  probes and ordered scans, and improve hot routing and dense integer-pair
  lookups. Functional indexes persist their creation environment so later
  sessions use the recorded expression settings.
- Transaction fixes address visibility, row-lock admission, waiters,
  deadlock detection and locking reads through supported views and joins.
  Supported window queries lock contributing inputs before ranking.
- `EXPLAIN ALTER TABLE` previews the selected plan, algorithm, lock and
  estimated work without executing the DDL. It does not validate existing
  data or guarantee that execution will succeed.
- DDL fixes cover publication, clause-ordered row conversions, temporary
  table rewrites, CTAS metadata and binlog replay. Invalid combinations and
  unsupported clauses receive explicit errors. DROP, TRUNCATE and partition
  recovery journals now carry explicit versions.
- `CHECK TABLE ... EXTENDED` validates local index contents against an MVCC
  heap snapshot and retries invalidated scans within bounded limits.

See [SQL compatibility](mysql80-compatibility.md),
[ALTER TABLE](statement/ddl/alter-table.md),
[CHECK TABLE](statement/admin/check-table.md) and
[transaction and locking semantics](mvcc-and-locking.md).

## Zone Maps and memory governance

- Zone Map changes extend conservative pruning, bound composite probes and
  select membership filters using recent equality and `IN` feedback during
  full rebuilds. Unsafe comparisons retain ordinary row evaluation.
- `REPAIR ZONE MAP` rebuilds one heap or a selected zone range independently
  of optimizer statistics. It supports progress, pause, resume and cancel.
  Completed batches remain published and unsafe replacements are deferred.
  These heap-local commands are omitted from the logical binlog. Native
  replication carries published summaries through WAL.
- `ANALYZE PARTITION` rebuilds enabled Zone Maps only for selected leaves.
  Background repair uses bounded batches and rotates past hot zones.
- Memory governance accounts for additional SQL caches, indexed writes,
  materialized responses and protocol buffers. Materialized rows retain
  their charge through delivery. Linux capacity detection considers cgroup
  ancestors and their available headroom.
- Ordinary SQL admission stops at 80% of effective memory. Rollback can use
  up to 90%, including required page reads for statement and savepoint
  compensation. Optional cache work stays within ordinary admission.
- `WB_SESSION_RESULT_LIMIT` optionally caps retained materialized read
  responses per connection. The default is `0`, disabling this additional
  cap. Streaming cursors, protocol buffers and pre-admitted DML `RETURNING`
  results retain their separate reservations. Admission failure can return
  1037/HY001.

See [Zone Maps](zone-maps.md), [range repair](statement/admin/repair-zone-map.md)
and [resource configuration](configuration-resources.md).

## Accounts and operations

- Account and default-role fixes improve authorization consistency and grant
  lookups. `SHOW WB AUTH SOURCES` reports role paths,
  `SHOW WB AUTH EXPORT FOR ...` exports credential-free assignments, and
  `SHOW WB AUTH STATUS` reports authorization activity. Exported assignments
  require separate authentication and account-policy configuration.
- `wodenbase admin reset-root-password --data-dir ...` recovers an existing
  root account offline. It requires a stopped server, supported Unix
  ownership checks and valid recovery metadata. It preserves password
  policy and durability checks. Replicas, configured upstream MySQL channels
  and fenced or remote-acknowledged deployments are refused.
- Automatic failed-SQL diagnostics remain off by default. When enabled,
  diagnostic frequency and text length are bounded.
- Deployment documentation clarifies Windows Server 2022 and POPCNT
  requirements. Linux build tooling adds an isolated two-pass
  profile-guided build with symbol checks.

See [authorization reports](statement/account/show-wb-auth.md),
[password recovery](password-recovery.md) and
[platform requirements](hardware-and-os-requirements.md).

## Moving from 1.0.9 to 1.1.0

The recorded format changes relative to `v1.0.9` include the following.

| Format | 1.0.9 | 1.1.0 |
| --- | --- | --- |
| Catalog | 77 | 80 |
| Vector state envelope | 2 | 3 |
| Binlog manifest | 2 | 3 |
| MySQL channel / relay record | 2 / 3 | 4 / 4 |
| DROP, TRUNCATE and partition DDL journals | Unversioned | 1 |

WAL remains 45, storage control remains 3, and native replication protocol
remains 5. These unchanged markers do not establish physical compatibility
across the catalog and vector state changes. See the complete
[format registry](storage-format-versions.md).

1. Finish outstanding DDL and recovery with the original compatible binary.
   Preserve that binary, the original directory, configuration, keys and a
   verified backup. Keep pending recovery journals intact.
2. Quiesce source writes and export reviewed logical schema and typed data
   using the matching source build. Recreate grants, routines, events,
   policies and native objects deliberately. Review functional unique keys
   for conflicts under the destination time zone, week mode, collation and
   SQL settings.
3. Import into a fresh destination directory. Reconcile counts and content,
   run `CHECK TABLE ... EXTENDED`, and verify indexed versus scan results,
   representative transactions and permissions.
4. Recreate physical backups and native replicas with the destination build.
   Reinitialize MySQL receiver state from a consistent snapshot. Validate
   GTID history and the intended filtered data set before auto-positioning.
5. Switch writers after validation. Preserve the original stopped instance
   for the planned rollback window. Returning after new writes requires an
   independently validated reconciliation procedure.

Pre-rename MyDB upgrades also require the
[namespace migration](wodenbase-renaming.md). The default isolation level
remains READ COMMITTED. REPEATABLE READ uses snapshot isolation without
InnoDB gap or next-key locks. Native promotion requires external fencing.
See [changing versions](changing-versions.md).

## Distribution

Each package contains the server, CLI, backup launcher and license materials in
one top-level directory. Linux packages also include `install-systemd.sh`.
All four platform packages use profile-guided optimization (PGO), trained on an
isolated SQL application workload with reads, writes, joins, aggregation, NULLs,
commits and rollbacks. No benchmark dataset or profile is used for training.
The build information records per-platform compiler flags, training checks,
profile hashes, source identity and package validation. PGO does not establish
a workload-independent performance improvement.

Linux x86_64 and ARM64 packages are built on the designated Linux build server
for glibc 2.17 or newer. ARM64 is cross-compiled and its training and package
checks run under ARM64 user-mode emulation. macOS and Windows packages are
built and checked natively on their respective architectures.

GitHub and the OSS China download links provide identical files. Verify downloads
against `SHA256SUMS` and use the documentation for this exact release.
