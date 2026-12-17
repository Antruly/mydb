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
- Current, history and summary tables expose statement, wait, transaction
  and stage events. Account, host and user summaries can retain observations
  after a connection closes.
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

### Transaction and connection counters

The three savepoint counters in `events_transactions_current` count successful
named SAVEPOINT, ROLLBACK TO and RELEASE operations in the active transaction.
Replacing a named savepoint counts as another creation. Statement-internal
rollback boundaries are excluded. Counters are local to the process.

TRUNCATE on `accounts`, `hosts` or `users` removes disconnected contributions
for that dimension. Live connections continue to contribute. A measured table
without a reset implementation, including `memory_summary_global_by_event_name`,
rejects TRUNCATE. A reset never frees memory owned by live statements.

### Native sys projections

`sys.statement_analysis`, `statements_with_errors_or_warnings`,
`statements_with_sorting`, `statements_with_temp_tables` and
`statements_with_full_table_scans` read merged digest counters.
The scan indicator reflects the no-index and no-good-index flags.
`memory_global_by_current_bytes` lists categories with live allocations.
`memory_global_total` sums their current usage. The corresponding `x$` views
return numeric bytes and picoseconds. These views return no rows with
collection disabled. Use explicit ORDER BY for deterministic ranking.

`sys.schema_auto_increment_columns` reports the visible integer column,
its signed or unsigned maximum, the next counter value and the ratio of
the next value to the maximum. `schema_object_overview` includes public
indexes grouped by index type for stored tables.

`sys.waits_global_by_latency` and `sys.x$waits_global_by_latency` use the
same non-idle event totals as the global PFS wait summary. Only observed
events with positive counts appear. The raw times are in picoseconds.

`sys.x$schema_flattened_keys` lists column-based B-tree keys.
`sys.schema_redundant_indexes` reports visible nonunique keys covered by a
longer or equivalent key with matching column order and directions. It skips
partitioned tables, foreign-key participants, partial indexes, prefix and
expression keys, global indexes and included columns. Identical keys have one
stable preferred name. The SQL column is advisory. Check application hints,
access plans and index size before changing an index.

### Diagnosing blocking sessions

The `sys.innodb_lock_waits` view joins native storage wait edges to the
requesting and granted locks, active transactions and live connections.
Unmatched edges disappear as the underlying state changes. Row counts
reflect granted record locks. Modified-row counts use the same lower
bound as `INNODB_TRX` based on the presence of undo records.

`sys.schema_table_lock_waits` reports incompatible granted metadata tickets
blocking a named table request. It requires the MDL instrument. Anonymous
fast grants and queue ordering without a conflicting granted ticket cannot
identify a holder through this view. Missing per-statement row counters
are NULL.

Both views require visibility of other sessions through PROCESS and enabled
Performance Schema collection. The `x$` versions retain raw query text.
Any suggested KILL text is diagnostic output only. Check that the connection
still owns the blocking transaction before acting on it.

### Inspecting instrumentation

`CALL sys.ps_setup_show_enabled(1, 1)` returns the PFS switch, actors, objects,
consumers, visible threads and instruments as separate results. The first
argument controls the instruments result and the second controls threads.
`ps_setup_show_disabled` uses the same argument order. The zero-argument
variants ending in `_consumers` and `_instruments` return just the named
result. All six procedures are read-only. Clients must consume the final
CALL status after reading the results.

`performance_schema.variables_by_thread` reads the executing connection's
current settings and other connections' published session settings. Exact
thread and canonical variable names restrict the snapshot. Variable aliases
do not introduce a second row.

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

### Transaction and stage history

A completed local transaction with a storage transaction ID can publish its
outcome, access mode, isolation, timing and successful savepoint counts. A
lazy transaction that never acquired an ID has no event. Detached XA branches
and internal storage work do not enter the connection histories. Transaction
timers start at storage transaction attachment. They exclude time spent in a
lazy BEGIN before the first storage operation.

The stage collector observes foreground process state changes. It covers
starting, permissions, opening tables, preparing, optimizing, executing,
updates, supported waits and query end. Concurrent work is represented by
the effective process state. Stage collection needs enabled consumers and
corresponding instruments. For example, run the following on a test server.

```sql
UPDATE performance_schema.setup_instruments
   SET ENABLED='YES', TIMED='YES' WHERE NAME LIKE 'stage/sql/%';
UPDATE performance_schema.setup_consumers
   SET ENABLED='YES' WHERE NAME LIKE 'events_stages%';
SELECT EVENT_NAME, COUNT_STAR, SUM_TIMER_WAIT
  FROM performance_schema.events_stages_summary_global_by_event_name;
```

Short histories retain the latest observations of each connected thread.
Long histories retain a separate server-wide window across disconnects.
The default limits are 10 and 10,000 events respectively. For each of
`STAGES` and `TRANSACTIONS`, the corresponding
`WB_PERFORMANCE_SCHEMA_EVENTS_<kind>_HISTORY_SIZE` and
`WB_PERFORMANCE_SCHEMA_EVENTS_<kind>_HISTORY_LONG_SIZE` settings control
these windows. Zero disables retention in the selected window. Enable the
current consumer and the desired history consumers to collect history.
`Wb_performance_schema_activity_overwritten` counts ring replacements.
`Wb_performance_schema_activity_lost` counts missed admissions, including
bounded disconnected identity summaries. Summary tables support independent
TRUNCATE by thread, user, host, account and global scope.

### Per-session retained memory

The four `memory_summary_by_*_by_event_name` tables measure published
protocol prepared statement, SQL prepared statement and CTE cache footprints.
Each nonempty published cache counts as one retained allocation. A size
change retires the old footprint and publishes its replacement. These
measurements exclude transient query memory and shared buffers. A group
peak represents simultaneous retained bytes. Disconnect releases the
thread footprint and preserves group counters. TRUNCATE resets the chosen
dimension to its live baseline. `Wb_performance_schema_retained_lost` counts
missed admissions. The user, host and thread `sys.memory_by_*_by_current_bytes`
views expose these same counters. Raw `x$` views use bytes.

### Additional sys diagnostics and setup

- `session_ssl_status` reports negotiated session values and whether a TLS
  session was resumed. Cleartext connections have empty version and cipher.
- The user and host stage and wait summaries use the corresponding PFS
  summaries. Global wait classes group non-idle timed events by the first
  three path components. Global file wait summaries use file event counters.
- The user and host `*_summary_by_file_io` and `*_summary_by_file_io_type`
  views aggregate file operations charged to completed statements. They
  follow the statement summaries' collection and reset windows. The native
  file instrument currently reports one data file class. Its maximum
  latency is the longest individual timed operation in that window.
  Unattributed background I/O is excluded from these account totals.
- `schema_tables_with_full_table_scans` reports observed handler reads
  without an index. Its lifetime follows the PFS table I/O counters.
- `statements_with_runtimes_in_95th_percentile` ranks digest averages rounded
  to microseconds. The threshold is the first bucket with cumulative share
  above 95 percent. This distribution gives each digest one vote, irrespective
  of execution count.
- `ps_check_lost_instrumentation` lists positive lost counters from PFS and
  its native extensions.

`sys.ps_setup_save(timeout_seconds)` reserves a session-owned in-memory copy
of actors, objects, thread classes, consumers and instruments. Zero requests
an immediate attempt. A competing caller may wait up to the requested timeout.
`sys.ps_setup_reload_saved()` restores and consumes that session's copy.
Disconnect and session reset release the reservation. A missing copy or
an expired wait returns error 1644. `sys.ps_setup_reset_to_default(verbose)`
restores the five configuration tables. A true argument emits one status
result per table. `sys.ps_setup_enable_thread(connection_id)` and
`sys.ps_setup_disable_thread(connection_id)` toggle foreground activity
collection. The thread class, actor and global collection gates still apply.
Connection switches remain separate from the saved configuration tables.

### Native system diagnostics

See [system metadata coverage](system-metadata-coverage.md) for procedure
arguments and the list of permanently empty objects.

- `socket_instances` reports authenticated live TCP peers. The object ID
  is the connection ID. Enable `wait/io/socket/sql/client_connection`
  for transfer counts. With timing enabled, socket summaries measure
  successful protocol reads, buffered consumption and writes. They exclude
  waiting between polls and TLS overhead on the wire. Instance totals end
  on disconnect. Event totals retain disconnected transfers. Their reset
  windows are independent. `tls_channel_status` reports whether the main
  listener has a TLS acceptor.
- `events_statements_summary_by_program` tracks up to 1024 distinct stored
  procedure and function identities between resets. It measures calls,
  durations and failures. Untracked nested-statement counters are NULL.
  `replication_applier_filters` reports configured per-channel rule lists.
- `file_instances` reports cached buffer file handles. `table_handles`
  describes granted table metadata locks. `objects_summary_global_by_type`
  uses table handler operations. The latter shares its reset with table
  I/O summaries. Detailed socket, program and storage views require PROCESS.
- The `sys` buffer views group physical pages by catalog storage ID.
  Unmeasured payload, hash and cached row counts remain NULL. Statistics
  with buffer data combine handler observations and physical file I/O.
  `schema_unused_indexes` means no observed secondary-index operations
  during the current window. Check instrumentation coverage before making
  any index decision. `io_by_thread_by_latency` includes live sessions.
  `latest_file_io` requires waits current and long history collection.
- Physical scans read digest histogram buckets, per-thread variables and
  buffer page diagnostics in batches of at most 64 rows. A scan retains
  digest identities, thread IDs or a compact page snapshot. Each digest
  uses one histogram across batch boundaries. Live values can change
  between identities. A sort or aggregate can still require the full input.

### Runtime metadata and session profiling

Set `SESSION profiling = 1` to retain completed statements on this
connection. `profiling_history_size` defaults to 15 and accepts 0 to 100.
Zero clears the history and stops retention. Reducing the limit drops
older entries first. `SHOW PROFILES` lists retained query IDs, elapsed
seconds and text. `SHOW PROFILE [FOR QUERY n] [LIMIT ...]` reports one
statement-level measurement using the statement class as the state.
`information_schema.PROFILING` exposes the same measurement, with sequence
number 1. The OS and source-location fields are NULL. There is no separate
CPU, memory or stage breakdown. SHOW requires profiling to be on. Session
reset and disconnect remove the history.

```sql
SET SESSION profiling_history_size = 10;
SET SESSION profiling = 1;
SELECT 42;
SHOW PROFILES;
SHOW PROFILE;
SELECT query_id, seq, state, duration FROM information_schema.profiling;
SET SESSION profiling = 0;
```

The following diagnostic surfaces require PROCESS unless indicated.

- `host_cache` keeps up to 128 recent peer IPs per listener registry.
  It counts unsuccessful handshake completions, tracks first and last
  timestamps and resets the consecutive count after success.
  `TRUNCATE TABLE performance_schema.host_cache` clears observations.
  No DNS, blocking or fine-grained authentication classification is inferred.
- `cond_instances` identifies the shared lock-wait and commit-frontier
  signals. `mutex_instances` describes the retired status lock.
  `rwlock_instances` describes variable provenance with current reader
  count and any attributable writer. IDs are opaque and local to this
  process. An owner outside statement context can have a NULL thread ID.
- `replication_applier_status_by_coordinator` appears after parallel
  dispatch starts. The coordinator is the SQL runner. Its last processed
  transaction records a successful handoff to a worker. A handoff does
  not establish durable apply. Serial-only channels have no coordinator
  observation. Original commit times unavailable in the relay are NULL.
- `log_status` requires BACKUP_ADMIN. It reports the local executed GTID
  set, published binary log position when enabled, relay positions and
  native WB WAL reservation and durability counters. Two consecutive
  samples must agree within three retries. This read does not drain commits
  or hold a global backup barrier. Use the backup API for recovery boundaries.
- Digest summaries preserve the count ordering of captured identities.
  The physical scan formats up to 64 rows at a time. Numeric bucket and
  canonical hex digest equality filters reduce histogram work. A query
  still evaluates its residual predicates. Concurrent completions can
  change counters after identities have been ordered.
