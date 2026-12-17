# wodenbase 1.1.2

These notes cover changes since [v1.1.1](release-notes-1.1.1.md) through
source commit `c1497a79`. The MySQL compatibility baseline remains **8.0.46**.

You can now compute continuous percentiles, filter window results with
`QUALIFY`, import SQL dumps that declare MyISAM tables and run wodenbase
as a native Windows service. Review the [upgrade checklist](#moving-from-111-to-112)
for resource requirements and changes that can affect existing workloads.

## Downloads

| Platform | GitHub | China download acceleration |
| --- | --- | --- |
| macOS Apple Silicon | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.1.2/wodenbase-1.1.2-macos-arm64.tar.gz) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.1.2/wodenbase-1.1.2-macos-arm64.tar.gz) |
| Linux x86_64 (glibc 2.17+) | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.1.2/wodenbase-1.1.2-linux-x86_64.tar.gz) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.1.2/wodenbase-1.1.2-linux-x86_64.tar.gz) |
| Linux ARM64 (glibc 2.17+) | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.1.2/wodenbase-1.1.2-linux-arm64.tar.gz) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.1.2/wodenbase-1.1.2-linux-arm64.tar.gz) |
| Windows x64 | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.1.2/wodenbase-1.1.2-windows-x86_64.zip) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.1.2/wodenbase-1.1.2-windows-x86_64.zip) |
| Build information | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.1.2/wodenbase-1.1.2-build-info.json) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.1.2/wodenbase-1.1.2-build-info.json) |
| SHA-256 checksums | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.1.2/SHA256SUMS) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.1.2/SHA256SUMS) |

Verify the selected archive against `SHA256SUMS` before extracting it.

## Moving from 1.1.1 to 1.1.2

The [recorded format versions](storage-format-versions.md) match 1.1.1,
including catalog 80, WAL 45, backup bundle 4 and native replication
protocol 5. For older versions, follow [changing versions](changing-versions.md).

1. Complete pending DDL and recovery on 1.1.1. Take and verify a full
   backup. Keep the original binary, configuration and keys. Rehearse the
   upgrade on a separate copy before switching writers.
2. **Check free disk space.** On persistent read-write Linux and macOS
   instances with [disk protection](configuration.md#low-disk-space) enabled,
   online cleanup reserves two WAL segments plus 32 MiB in addition to the
   startup recovery reserve. With default settings this adds **544 MiB**.
   Ordinary writes resume once both reserves are in place and free space
   exceeds the low watermark by the required margin. Check `Wb_disk_cleanup_reserved_bytes`
   and `Wb_disk_write_limited` with `SHOW GLOBAL STATUS LIKE 'Wb_disk_%'`.
3. **Check memory under load.** The new [`memory_limit`](configuration-resources.md#sql-memory-limit)
   startup option caps ordinary SQL allocations across sessions, including
   the buffer pool. An explicit pool must fit this limit and 80% of stable
   capacity. The server now accounts for retained write candidates, scan
   batches and JSON work buffers. Under pressure, queries that previously
   succeeded can return `1037/HY001` even with automatic settings.
4. **Schedule busy table rebuilds.** After three unsuccessful catch-up
   passes, [online COPY](online-column-type-change.md) can block new writes
   even with `LOCK=NONE`. Ordinary reads can continue during
   `DRAINING_WRITES`. Final publication requires exclusive access.
5. **Review stored expressions and JSON.** Compare generated columns,
   functional indexes, partition keys and check constraints against fresh
   evaluations on the copy. Startup leaves stored values in place. Check
   [JSON key lengths and conversions](#json-and-expression-compatibility)
   before enabling row logging or rebuilding affected objects.
6. Stop the old instance cleanly before switching. Check `SELECT VERSION()`,
   representative queries and writes, replica progress and backup status.
   Keep the original instance stopped for rollback. Reconcile any writes
   made after cutover before returning to that instance.

## Analytical SQL

These [SQL extensions](analytical-queries.md) work over the MySQL protocol.
Applications that also run on MySQL 8.0 need separate queries for these forms.

- Grouped queries support `GROUP BY ALL`,
  `GROUPING_ID` and `FILTER (WHERE ...)` on selected aggregates. Use
  `WITHIN GROUP (ORDER BY ...)` to order `JSON_ARRAYAGG` or compute a
  [continuous percentile](function/aggregate-window/percentile_cont.md).
- `QUALIFY` filters projected window results before `DISTINCT` and final
  ordering. `FETCH FIRST ... ROWS WITH TIES` includes all rows tied on the
  complete ordering key at the cutoff.
- [Window functions](function/aggregate-window/README.md) support
  `IGNORE NULLS` for `LAG`, `LEAD`, `FIRST_VALUE`, `LAST_VALUE` and
  `NTH_VALUE`. Windowed `COUNT`, `SUM`, `AVG`, `MIN` and `MAX` accept
  `DISTINCT` on a single argument.

For example, this query returns a median of 15. The aggregate skips NULL
values and interpolates between 10 and 20 using double precision.

```sql
SELECT PERCENTILE_CONT(0.5) WITHIN GROUP (ORDER BY amount) AS median
FROM (SELECT 10 AS amount UNION ALL SELECT 20 UNION ALL SELECT NULL) AS sales;
```

## MySQL imports, routines and accounts

- Logical imports now convert [`ENGINE=MyISAM`](statement/ddl/create-table.md#engine-conversion-for-logical-imports)
  to native transactional storage by default. Each conversion raises
  warning 1235. Table metadata and binlog DDL report `InnoDB`. Native
  rollback, locking and foreign keys apply. Physical MyISAM files and
  MyISAM-specific storage behavior remain unsupported.
- For single-target `UPDATE` or `DELETE` with `LIMIT`, an
  [updatable view](statement/ddl/create-view.md) supplies the ordering
  unless the outer statement overrides it. Stored functions in view writes
  and `CHECK OPTION` retain the view's original database bindings.
- [Procedures](statement/programmatic/create-procedure.md) can use integer
  parameters and locals in static `LIMIT` and `OFFSET` clauses. Cursors read
  values from their declaration scope at `OPEN`. All `AFTER` triggers see
  the same final generated values. [Event workers](statement/programmatic/create-event.md)
  recheck queued definitions and scheduler state before execution.
- [`CREATE USER`](statement/account/create-user.md) preserves explicit
  default roles in binlog events and validates shared account options
  before creating users. Generated passwords follow the installed password
  policy. [`ALTER USER`](statement/account/alter-user.md) applies nested
  JSON attribute patches recursively.

## JSON and expression compatibility

- New writes to JSON columns reject object keys longer than **65,535 UTF-8
  bytes** with error 3151, including nested keys. Existing documents remain
  readable, but an oversized key can prevent row logging of an update or
  delete. Use the [read-only key scanner](function/json/README.md#column-writes-and-upgrades)
  to find affected rows.
- JSON constructors preserve SQL predicates as booleans. Earlier stored
  results can still contain 0 or 1. [Multi-valued index probes](statement/ddl/create-index.md#json-index-selection)
  preserve numeric matches such as `1` and `1.0`, falling back to a scan
  when a text index cannot cover both spellings.
- [`JSON_VALUE`](function/json/json_value.md) rejects malformed literal paths
  with error 3143 even with `ON ERROR`. [`JSON_TABLE`](json-table.md) checks
  nested paths even for empty input. A matched JSON null yields SQL NULL,
  while `EXISTS` still reports a match.
- Review [mixed signed and unsigned comparisons and decimal division](operators-and-expressions.md#mixed-integer-comparison-domains).
  Rounding at the precision limit can change an `AVG` or `HAVING` result.
  The optional [`mysql80_expression_compat`](configuration.md#mysql-80-expression-compatibility)
  setting changes Unix timestamp bounds, large integer casts to JSON,
  decimal formatting and some string conversion warnings. It defaults to
  off, requires a restart and should be consistent across nodes.
- [Planar geometry functions](function/spatial/README.md#planar-constructive-functions)
  now include `ST_Buffer`, `ST_Union`, `ST_Intersection`, `ST_Difference`
  and `ST_SymDifference` for supported inputs with a common non-geographic SRID.

## Query execution and vector search

- Grouped and aggregate queries ignore the output ordering of a mergeable
  derived table. An inner `LIMIT` or `OFFSET` still uses that ordering.
  To select the latest row per group, use `ROW_NUMBER()` with a unique
  tie-breaker and `QUALIFY` on the projected rank.
- The optimizer can discard unused derived columns and push eligible
  filters below materialization. Join fixes preserve comparison collations,
  mixed decimal and floating-point equality, and unmatched outer rows.
  A dependent right side of a full lateral join returns error 1235.
- [Incremental sorts](analytical-queries.md#execution-and-resource-limits)
  can sort one group at a time when input is already ordered by a prefix.
  `EXPLAIN ANALYZE` reports segment sizes, external sort runs and merge
  passes. Large heap scans can reuse compact column projections within
  buffer pool and temporary disk budgets.
- [HNSW](vector-indexes.md) builds can use per-coordinate centering for
  eligible FLOAT32 cosine indexes while retaining the original vectors for
  reranking. Repeated text queries can reuse a parsed vector probe and
  still bind and validate each new vector.

## Operations and diagnostics

- The server limits ordinary SQL memory to the lower of 80% of dynamic
  capacity and the optional `memory_limit` (`WB_MEMORY_LIMIT`) setting.
  Rollback retains additional headroom. `memory_target` remains a sizing
  goal. Process RSS can exceed the cap.
  Check [`SHOW WB MEMORY`](statement/metadata/show-wb-memory.md) and
  `information_schema.WB_MEMORY_ADVISOR` for current usage and limits.
- Online COPY, including [`OPTIMIZE TABLE`](statement/admin/optimize-table.md),
  now accepts up to 100,000 change-log entries and 16 MiB of estimated row
  values in final replay. The default `WB_DDL_COPY_MAX_FINAL_MS` rises from
  1,000 to 5,000 ms. The preceding write drain, lock waits and storage I/O
  can extend the pause beyond this budget.
- Idle buffer pool workers can wait up to 200 ms when there is no prefetch
  work. The first dirty page can wait for the next poll. With dirty pages
  pending, the cleaner keeps its 25 ms interval.
- [System metadata](system-metadata-coverage.md) adds SQL help in
  `mysql.help_*`, statement and socket diagnostics, and `sys` views for
  memory and I/O. Enable [session profiling](statement/replication/show-profiles.md)
  with `SET SESSION profiling = 1` to see elapsed times in `SHOW PROFILES`
  and `SHOW PROFILE`. The default history holds 15 statements.
- The [Windows service installer](windows-service.md) creates a virtual
  account, configuration and data directory for each instance. Installation
  defaults to manual startup and leaves the service stopped. Use
  `Restart-Service` in service mode. To use existing data, stop the old
  server and configure the service account's access to the data directory.

## Distribution

All four platform packages use profile-guided optimization (PGO) for the server,
CLI, backup launcher and their Rust dependencies. Builds use Rust 1.95.0 and
the existing release profile, with separate training on an isolated SQL workload.
Each archive contains the server, CLI, backup launcher, runtime README and
license materials in one top-level directory. Linux packages include the systemd
installer. Windows packages include the native service installer.

Linux x86_64 and ARM64 packages are built on the designated Ubuntu x86_64
test server for glibc 2.17 or newer. ARM64 runtime validation uses user-mode
emulation. macOS Apple Silicon and Windows x64 packages are built and checked
on their native platforms. Build information records source identity, compiler
flags, PGO profiles, archive contents and validation results. GitHub and the
OSS China download links serve identical files.
