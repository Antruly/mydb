# Performance Schema

Performance Schema exposes runtime statements, waits, locks, memory, sessions,
and replication diagnostics. Its compatibility baseline is MySQL 8.0.46 Community.

## Compatibility Boundaries

- The 111 Community table definitions follow MySQL 8.0.46 across `DESCRIBE`, `SHOW CREATE`,
  and `information_schema.tables/columns/statistics`.
- 14 optional plugin/enterprise extension tables are retained by default; they are
  separate from the Community-equivalent set.
- Tables report measured data when the corresponding subsystem is available.
  Tables for unavailable subsystems return empty results, with no placeholder rows.
- Performance Schema state lives only in-process: it is cleared on restart and never
  changes persistent formats.

## Collection and Memory

- Collection is controlled by setup consumers and instruments.
- Current, history, and summary tables expose statement and wait events;
  account, host, and user summaries include retained disconnected-session data.
- Statement digests have a default total capacity of 10000. Latency histograms
  provide 95th, 99th, and 99.9th percentiles.
- Setup data, event history, digests, error summaries, and retained connection
  groups share the Performance Schema memory budget. When capacity is exhausted,
  optional collection is skipped and the relevant lost counters increase.

`WB_PERFORMANCE_SCHEMA=off` disables runtime collection. MySQL PFS sizing variables
are all exposed as GLOBAL READ ONLY variables; startup capacities can be overridden
with same-name uppercase `WB_` environment variables, for example:

```bash
WB_PERFORMANCE_SCHEMA_DIGESTS_SIZE=20000
WB_PERFORMANCE_SCHEMA_EVENTS_STATEMENTS_HISTORY_LONG_SIZE=20000
```

## Data Sources

- Sessions: connection lifecycle, session status, sysvars/user variables, prepared
  statements, connection attributes, and memory peaks.
- Statements: unified statement begin/end, scanned rows-examined, diagnostics area,
  lock waits, result row counts, digests, and histograms.
- Locks: read-only snapshots of MDL, transaction row/table locks, and the wait-for
  graph.
- Memory: allocations, frees, current values, and peaks per category from the unified
  governor.
- Logs, keyring, and replication: their respective runtime registries/snapshots.

Prepared statement execution counts, timings, errors, warnings, affected rows,
sent rows, examined rows, lock waits, sorting, temporary relations, CPU and managed
memory use runtime measurements for both SQL PREPARE and binary-protocol prepared
statements. Sent rows follow cursor consumption rather than forcing materialization.
The query context carries measurements across worker and cursor boundaries; idle
cursor time is excluded from thread CPU time. Configuration-file assignments retain
their file path in `variables_info.VARIABLE_PATH`.

### Native measurement semantics

- Statement/digest selection and sort counters describe physical execution work.
  Scan morsels, sort runs, partitioned joins and parallel workers can contribute
  multiple operations to one SQL statement. They are not optimizer estimates.
  Range-check counters observe evaluation of dynamic index join bounds;
  `NO_GOOD_INDEX_USED` observes an adaptive fallback from a planned index join.
- `CPU_TIME` is the sum of active thread CPU spans on supported Unix platforms,
  in picoseconds. It excludes queueing, lock waits and time between cursor fetches.
- Statement memory fields cover admitted query-owned governor reservations,
  including executor scratch and transient protocol buffers. They exclude shared
  buffer pages, process caches, transaction-lifetime replication buffers and PFS's
  own allocations. They are not process RSS. Prepared `MAX_TOTAL_MEMORY` also
  includes the current retained handle footprint as a lower bound.
- Optional shared work buffers are admitted to the PFS memory budget. Refusal
  increments `Wb_performance_schema_statement_work_lost`; core examined-row and lock
  wait accounting remains available. Interpret optional work totals alongside
  this lost counter.

### Table, index and file observations

`table_io_waits_summary_by_table`, `table_io_waits_summary_by_index_usage`,
`table_lock_waits_summary_by_table`, `file_summary_by_event_name`, and
`file_summary_by_instance` have native runtime producers. The registry is bounded
by 64 shards with up to 64 entries per shard; admission/capacity failures increment
`Wb_performance_schema_io_lost`. Collection observes setup instruments, table
objects, foreground actors and thread/global instrumentation controls. TRUNCATE
resets the corresponding measurements. Queries size and admit their snapshots
before copying data; telemetry does not reclaim memory under storage latches.

A native handler call can process a row batch. PFS operation counts and latency
statistics therefore describe actual handler calls, including failed attempts,
rather than an invented per-row latency distribution. `sys.schema_table_statistics`
and `sys.schema_index_statistics` use separately observed row cardinalities for
their row-labelled fields. File observations cover instrumented buffer data reads,
writes and synchronization; successful transfers contribute byte counts. They do
not imply that every filesystem operation or memory-mapped page fault is timed.
Native IS, IX, S and SIX/X requests map respectively to read-normal,
write-allow-write, read-with-shared-locks and write-normal classes. These are
monitoring aliases, not an InnoDB lock-mode implementation.

The table/index/file sys views and user/host statement summaries are derived from
these native observations. Optional per-table physical-file byte/latency fields
remain SQL NULL when the engine has no attribution source. User/host
`total_memory_allocated` sums admitted allocations from completed statements and
shares the lifetime/reset boundary of the statement identity summaries; it is not
a separate allocator-wide, cumulative memory summary. `current_memory` uses live
executor and retained-cache gauges. Views for unavailable subsystems remain empty.

### Replication workers

`replication_applier_status_by_worker` reports the serial applier and native parallel
workers with their actual background thread IDs, state, GTIDs, errors and apply
timestamps. Optional worker frames and bounded GTID/error strings are admitted to
the PFS memory budget; refusal increments `Wb_performance_schema_replication_workers_lost`
without stopping replication. Parallel workers are created for eligible waves; this is not MySQL's
fixed MTS pool. Completed row transactions are published after the native WAL
barrier and relay progress update. Runtime worker observations are not written to
the channel file and reset on server restart. Immediate-commit columns expose
the native relay event's seconds-resolution source timestamp. Original GTID
commit timestamps are not retained in that format and remain the zero datetime
(unavailable), rather than copying an immediate timestamp into an original one.
No MySQL automatic retry activity
is invented when the native applier stops on an error.

Subsystems that wodenbase does not have — Group Replication, InnoDB redo, clone, firewall,
NDB, and the enterprise thread pool — keep their exact structure and are explicitly
empty.

Use [operations troubleshooting](operations-troubleshooting.md) for symptom-based queries, counter interpretation and next actions.
