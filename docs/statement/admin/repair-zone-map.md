# `REPAIR ZONE MAP`

## Description

Rebuilds Zone Map summaries for one heap or partition leaf using fresh
read-committed snapshots. Table statistics and indexes remain unchanged.
This is a wodenbase extension.

## Syntax

```ebnf
<repair-zone-map> ::= 'REPAIR ZONE MAP' <table-name>
                      [ 'PARTITION' <identifier> | 'STORAGE' <unsigned-integer> ]
                      ( [ 'ZONES' <first> 'TO' <last> ] [ 'LIMIT' <count> ]
                      | 'STATUS' | 'PAUSE' | 'RESUME' [ 'LIMIT' <count> ] | 'CANCEL' )
```

## Behavior, Privileges, and Limitations

- Run on a writable primary with Zone Maps enabled. Select a single physical
  leaf on a partitioned table. Obtain storage IDs from
  `information_schema.WB_ZONE_MAP_STORAGE`.
- Both endpoints are inclusive zero-based zone IDs. The range must fit the
  current heap. Omitting the range selects the whole heap at the start of
  the command. A positive limit pauses the operation if more work remains.
- Start and RESUME run synchronously. Another connection can inspect STATUS
  or request PAUSE or CANCEL. The server acknowledges the request at a batch
  boundary. Completed batches stay published. An old snapshot or a concurrent
  write can prevent replacement. In that case the server preserves a safe
  envelope and reports deferred zones.
- The server omits all forms of this command from the logical binary log.
  Native replication carries published summaries through WAL.
- The cursor belongs to the current storage handle. After eviction, restart
  or generation change, recheck the storage and issue a new range. See
  [maintenance and recovery](../../zone-maps.md#independent-range-repair).

## Privileges, Transaction, and Result Details

Every form requires SELECT and INSERT on the table and implicitly commits
preceding work. The result contains a single row.

| Column | Meaning |
| --- | --- |
| `Storage_id` | Physical heap identity |
| `State` | IDLE, RUNNING, PAUSING, PAUSED, CANCELLING, CANCELLED, COMPLETE, PARTIAL, FAILED or STALE |
| `First_zone` | First requested zone |
| `End_exclusive` | First zone beyond the requested range |
| `Next_zone` | First zone still to attempt |
| `Replaced` | Count of newly installed summaries |
| `Deferred` | Attempted zones that could not be replaced safely |

PARTIAL means the pass reached the end with some replacements deferred.
Retry the range once the conflicting snapshots or writes have ended.

## Examples

```sql
CREATE TABLE repair_demo(id INT, pad VARCHAR(700)) ZONE_SIZE=64K;
INSERT INTO repair_demo SELECT n, REPEAT('x',600) FROM generate_series(1,1000) AS g(n);
REPAIR ZONE MAP repair_demo ZONES 0 TO 2 LIMIT 1;
REPAIR ZONE MAP repair_demo STATUS;
REPAIR ZONE MAP repair_demo RESUME;
DROP TABLE repair_demo;
```

## See Also

- [ANALYZE TABLE](analyze-table.md)
- [Maintenance and administration index](README.md)
- [Syntax conventions](../syntax-conventions.md)
