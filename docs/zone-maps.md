# Automatic Zone Maps

Zone Maps summarize blocks of persistent user tables so eligible scans can skip
regions that cannot match a predicate. They are enabled by default and require
no CREATE INDEX statement. The benefit depends on data layout and selectivity;
a small table, randomly mixed values, or a broad predicate can still need a full
scan. B-trees remain useful for selective point lookups and ordered access.

Zone Map predicates use the current column identity. Dropping a column and reusing its name does not transfer the old column's summary to the new column. If no usable summary exists for the live column, the scan keeps the region.

## Query normally

This disposable example verifies query behavior; its few rows do not demonstrate
a pruning speedup:

```sql
DROP TABLE IF EXISTS test.zone_map_demo;
CREATE TABLE test.zone_map_demo(id INT PRIMARY KEY, region INT, amount INT);
INSERT INTO test.zone_map_demo VALUES (1, 1, 10), (2, 2, 20), (3, 2, 30);

EXPLAIN SELECT id, amount FROM test.zone_map_demo WHERE region = 2;
SELECT id, amount FROM test.zone_map_demo WHERE region = 2 ORDER BY id;
```

The result is `(2, 20)` and `(3, 30)`. Use EXPLAIN on representative data to
inspect the chosen path; the optimizer may prefer a B-tree or ordinary scan.
Typed min/max, NULL, string-prefix, and Exact/Bloom membership summaries can
reduce the candidate pages. Every surviving row still evaluates the original
SQL predicate. Bloom membership can admit extra candidates without admitting
incorrect final rows.

## Predicate and cost boundaries

A bound must have a comparison order compatible with the stored summary.
For example, a string bound in a numeric `BETWEEN` can force floating-point
comparison, and a decimal number compared with `TIME` can use numeric order.
These cases retain the ordinary row comparison. An expression such as
`RAND(1)` varies across rows and cannot supply a single bound. An independent
safe conjunct can still prune pages. With `OR`, both branches need safe bounds.

For integer and DECIMAL columns, exact `NOT BETWEEN` bounds can exclude a
zone contained within the interval. `NOT IN` can exclude a zone whose
complete bounds prove a single non-NULL value equal to a listed constant.
Lists over 1,024 entries skip this optional optimization. Single-key runtime
join filters can also use exact integer domains, including unsigned keys,
and small sets of exact DECIMAL values. A filtered batch scan probes each
physical partition independently. A missing summary keeps that partition's
tasks. A row ID without a physical storage ID cannot use a partition's page
ranges. NULL-safe and composite join keys skip this optional optimization.

The optimizer prices statically selected partitions and explicit
`PARTITION(...)` lists. It inspects at most 4,096 zones per heap. Larger
heaps use staggered windows of four adjacent zones to estimate selectivity
and fragmentation. A cost sample never authorizes skipping a page. Execution
recomputes candidates from the current bindings and visible snapshot.

## Transactions and fallback

Serial, parallel and vectorized scans preserve MVCC visibility and
read-your-writes. A transaction's own INSERT/UPDATE must remain visible even
when an older persisted summary would exclude its new values. Snapshot reads
must likewise not lose older visible versions. The engine combines applicable
transaction changes with summaries or chooses a conservative scan.

After the setup above, this query must see the writer's updated region:

```sql
START TRANSACTION;
UPDATE test.zone_map_demo SET region = 2 WHERE id = 1;
SELECT id FROM test.zone_map_demo WHERE region = 2 ORDER BY id;
ROLLBACK;
```

The SELECT returns `1`, `2`, and `3`. After rollback, only `2` and `3` match.
Conservative summaries can retain the rolled-back value until a safe rebuild.

Missing, stale, type-incompatible, untrusted, or inadmissible optional summaries
cannot authorize pruning. AS OF queries do not treat current summaries as
historical evidence. This fallback policy does not mean incompatible storage
formats or arbitrary physical corruption are ignored; storage admission and
recovery checks still apply.

## Maintenance and controls

Writes maintain summaries and bounded changes; background maintenance repairs
eligible zones. Work is incremental and budgets scratch memory and worker
capacity. A hot zone need not block maintenance of other zones. `ANALYZE TABLE`
can explicitly rebuild summaries while refreshing statistics, subject to its
locking and resource boundaries. For a partitioned table, use
`ALTER TABLE events ANALYZE PARTITION p0` to refresh statistics and enabled
summaries on the selected leaves. Unselected leaves keep their existing
summaries. A failed or interrupted rebuild can leave partial progress.
Review the storage view before retrying.

The node switch `wb_zone_map_enabled` defaults to ON and supports GLOBAL and
persistence operations. `wb_zone_map_maintenance` controls automatic
maintenance separately. Turning off the master switch preserves stored files
and subordinate settings. Writes while it is off invalidate affected summaries.
Unchanged, trusted summaries can be used immediately after re-enabling it.
`wb_buffer_pool_quota_zone_map_pct` defaults to `0`, meaning no special category
eviction preference. Zone Map pages still use the shared buffer pool; the quota
is not a separate memory reservation or hard cap.

Use `ZONE_MAP(table)` and `NO_ZONE_MAP(table)` hints only within their documented
semantic and conflict rules. See [hints](hints.md) and the full
[maintenance configuration](configuration-resources.md#automatic-zone-maps) for ranges,
startup names, quiet/retry periods, and rebuild thresholds.

### Membership column selection

Bounds and NULL flags remain independent of optional membership filters.
After statistics collection, full rebuilds select up to 32 eligible columns
per physical heap. A leading index column, a column without a usable distinct
count, and a constant column are ineligible. The target budget per zone is
the larger of 8 KiB and one sixteenth of the zone size.

Actual equality and IN probes that reach membership tests provide feedback.
After eight such scans for a column, the next full rebuild can prefer a
frequently useful filter or replace a filter that never rejects a zone.
Missing filters get partial credit for in-range opportunities. Selection
accounts for filter bytes and favors the current layout in close decisions.
Cost samples and plain EXPLAIN do not count. Feedback ages over time as more
queries run. Each probe tracks up to eight columns and each heap tracks up to
64. Contention can drop a sample. No query values are stored.

In `information_schema.WB_ZONE_MAPS`, `MEMBERSHIP_SELECTED` describes the
target layout. `MEMBERSHIP_PROBE_SCANS` reports the decayed scan count.
Both describe a heap column and repeat across zones. `MEMBERSHIP_KIND`
describes the actual filter in one zone. After a restart, handle eviction
or schema change, selection starts from statistics again. Existing valid
filters can still be read. Writes widen or withdraw filters conservatively.

### Independent range repair

Use `REPAIR ZONE MAP` to rebuild summaries without collecting statistics.
The command runs synchronously on writable primary storage. It requires
SELECT and INSERT privileges, commits the current transaction implicitly,
and works with automatic maintenance disabled. Both the node and the
persistent user table must have Zone Maps enabled.

```text
REPAIR ZONE MAP [database.]table [PARTITION leaf | STORAGE id]
    [ZONES first TO last] [LIMIT count]
REPAIR ZONE MAP [database.]table [PARTITION leaf | STORAGE id]
    {STATUS | PAUSE | RESUME [LIMIT count] | CANCEL}
```

Specify exactly one physical leaf for partitioned tables. Find its name or
storage ID in `information_schema.WB_ZONE_MAP_STORAGE`. Zone IDs start at
zero. Both endpoints of `ZONES` are inclusive. Omitting the range selects
the current heap. A positive `LIMIT` bounds the number of zones attempted
by this invocation. For example, on a heap with at least 100 zones, run
`REPAIR ZONE MAP events ZONES 0 TO 99 LIMIT 10`, inspect
`REPAIR ZONE MAP events STATUS`, then run `REPAIR ZONE MAP events RESUME`.

Each result reports the storage ID, state, first zone, exclusive end,
next zone, replacements and deferred zones. The next zone advances only
after a batch publishes. A concurrent writer or older snapshot can require
a conservative union or a deferred replacement. A finished pass with any
deferred zones reports `PARTIAL`. Retry the affected range after the
conflict clears. A trusted root retains summaries outside the range.
Repairing an untrusted root first establishes an Unknown baseline.
Omitted zones then stay eligible for an ordinary scan.

Another connection can request PAUSE or CANCEL. A request takes effect at a
batch boundary. Batches cover at most 64 zones and 64 MiB of nominal heap
space. CANCEL retains published batches. RESUME requires a paused job on
the same handle and generation. Progress is local to the handle. After a
restart, eviction, table replacement or full rebuild, check the current
storage ID and zone extent and start a fresh range. The logical binary log
omits all forms of `REPAIR ZONE MAP` because zone IDs and cursors depend
on the local heap. Published summaries use the existing WAL, recovery
and native replication paths.

## Verify and diagnose

```sql
SELECT @@GLOBAL.wb_zone_map_enabled;
SELECT * FROM information_schema.WB_ZONE_MAP_STORAGE;
SELECT * FROM information_schema.WB_ZONE_MAPS;
SELECT METRIC_NAME, METRIC_VALUE FROM information_schema.WB_ENGINE_STATUS
WHERE METRIC_NAME LIKE 'zone_map_%';
```

`PENDING` can indicate incomplete coverage or stale changes below the repair
threshold. Check the individual column states as well. An unordered
`LIMIT` on a direct, unfiltered `WB_ZONE_MAPS` batch scan can stop metadata
production after the requested rows and offset. A filter, sort, join,
aggregate or DISTINCT must see its required input before that limit applies.
Inspect `WB_ZONE_MAP_STORAGE.LAST_ERROR` and the maintenance settings before
assuming a table has useful pruning. Metadata queries are diagnostic snapshots,
not catch-up barriers.

Compare identical ordered results with and without eligible pruning, then
compare EXPLAIN ANALYZE and counter deltas under equivalent cache conditions.
TREE plans show the columns used for pruning, inspected zones, storage count
and exact or sampled estimates. EXPLAIN ANALYZE attributes candidate time,
scheduled pages, skipped pages, tasks and fallbacks to the scan operator.
An empty candidate set is successful pruning. TREE and JSON runtime plans
include nonzero diagnostic counters where available.

| Counters | Unit and interpretation |
| --- | --- |
| `zone_bounds_rejects`, `zone_null_rejects`, `zone_member_rejects` | Predicate leaves rejected for a zone by the range, NULL flags, or membership test. Several branches of an OR may inspect one zone, so these counts cannot be summed to get skipped zones. |
| `zone_unknown_zones`, `zone_snapshot_zones` | Zones retained because zone metadata is missing or unusable, or because a rebuild is newer than the read horizon. |
| `zone_memory_fallbacks`, `zone_untrusted_fallbacks`, `zone_unsupported_fallbacks`, `zone_read_fallbacks` | Heap probes that fell back due to a budget refusal, loss of trust, unsupported predicate or read mode, or metadata access error. |

The engine status counters
remain process-wide. Use an isolated workload for their before/after deltas.
`TRUSTED_LSN` is NULL because the mutable tree has no single durable watermark.
`zone_map_zones_skipped` and `zone_map_scan_pages_skipped` have different units.
Buffer-pool read counters measure database page reads, which can hit the OS
cache; they are not physical disk I/O counts or a direct measure of wall time.

Zone Map `.zm` files use shared 16 KiB pages and participate in WAL, checkpoints,
backups and native replication. Do not remove them manually. See
[storage and recovery](storage-format.md), [optimizer access paths](optimizer-and-operators.md),
and [resource diagnostics](configuration-resources.md#zone-map-maintenance-and-diagnostics-supplement).
