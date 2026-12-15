# `RESET BINARY LOGS AND GTIDS`

## Description

Resets binlog files and GTID execution state; RESET MASTER is a deprecated alias.

## Syntax

```ebnf
<reset-binlogs> ::= 'RESET BINARY LOGS AND GTIDS' | 'RESET MASTER'
```

## Behavior, Prerequisites, and Limitations

- On Windows, close tools reading the binlog files, index or manifest before resetting. A sharing conflict detected before the reset intent is written leaves the history intact. Close the reader before retrying. If the server reports an incomplete reset, release the files and restart to complete recovery.
- High-impact operation: deletes/rebuilds the source's binlog history and resets GTID state; existing replicas may have to be reconfigured.
- The source retains its UUID and next local GTID number. A durable reset intent preserves the allocation watermark and WAL cutoff across an interrupted reset. Recovery completes the reset before restoring imported and receiver history.
- Stop receiver threads and disconnect downstream readers first. The command refuses active dump leases or pending binlog transactions. Rebuild affected consumers from a consistent snapshot before resuming replication.
- A configured auto-position receiver loses the GTID proof that would prevent old transactions from being applied to retained data. It stays stopped across restarts and reports error 1236. A plain `RESET REPLICA` or a retry-option change keeps this protection. Resume from verified matching file coordinates with `SOURCE_AUTO_POSITION=0`. For GTID auto-position, rebuild the baseline from a consistent snapshot and recreate the channel using `RESET REPLICA ALL` and `CHANGE REPLICATION SOURCE TO`. A channel reset alone cannot rebuild missing GTID history.
- The command runs under the commit gate. The deprecated alias currently emits no warning.

## Privileges, Results, and Operational Details

Requires global RELOAD. Disabled binlogging returns error 1381. This command clears source logical history and GTID state. Replica channel configuration and native WAL timelines and slots have separate reset commands. Plan how to reinitialize consumers before executing this command. ROLLBACK cannot recover deleted files.

## Examples

```sql
RESET BINARY LOGS AND GTIDS;
```

## See Also

- [Replication and binlog index](README.md)
- [Native replication deployment](../../native-replication.md)
- [Syntax conventions](../syntax-conventions.md)
