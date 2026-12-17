# SHOW STATUS and Compatibility

This document records how wodenbase `SHOW [GLOBAL|SESSION|LOCAL] STATUS` is
collected, aggregated, and mapped to the Performance Schema. The compatibility baseline is MySQL Community 8.0.46.

## Counters and Reset Behavior

Status variables report measured values from active server subsystems.
Unsupported counters are omitted rather than filled with placeholder zeros.
An implemented but disabled subsystem may report `0` or `OFF`.

| Counter family | Reset behavior |
| --- | --- |
| Session statement, protocol, byte, and execution counters | `FLUSH STATUS` resets session counters and merges them into global totals |
| Connections, aborts, peak usage, and uptime | Reset behavior follows the corresponding MySQL counter |
| Buffer pool, WAL, undo, transaction, lock, and DML totals | Engine cumulative values are not reset by `FLUSH STATUS` |
| Binlog, semi-sync, and replica totals | Cumulative over the subsystem lifetime |
| Native `Wb_*` counters | Reset behavior depends on the subsystem |

Account, host, and user aggregation retains disconnected-session totals within
a bounded memory budget and a maximum of 4096 groups. When optional groups
cannot be retained, `Wb_status_aggregation_dropped` increases.

Audit logging exposes `Audit_log_enabled` (0 or 1),
`Audit_log_dropped_events` (serialization or write failures), and
`Audit_log_open_errors` (failed attempts to open the configured log).
These process-lifetime counters are not reset by `FLUSH STATUS`. Auditing
remains fail-open: SQL continues on audit IO errors, so monitor the failure
counters as well as the enabled state when `WB_AUDIT_LOG` is configured.

## Scope and Related Surfaces

- `SHOW SESSION/LOCAL STATUS`: Both-scope variables use the current
  connection's value, Global-scope variables use the global value.
  `Ssl_cipher`/`Ssl_version` are Both-scope in MySQL 8.0.46, so GLOBAL
  also returns the current connection's value.
- `SHOW GLOBAL STATUS`: disconnected-session cardinality plus all active
  sessions, without missing or double-counting disconnecting connections.
- `performance_schema.global_status/session_status` reuse the same
  snapshot but, following MySQL rules, do not collect SQL/protocol
  `Com_*` command counters; `Com_stmt_reprepare` is a special MySQL
  global variable, and wodenbase has no reprepare subsystem yet, so it is not
  provided.
- `status_by_thread` contains only active foreground connections;
  `status_by_account/host/user` merge active connections with
  disconnected-session cardinality. host does not carry the client
  ephemeral port.
- `sys.metrics` uses the PFS global-status visible set, then merges
  global variables.

## Implemented MySQL Core Families

- Connections/threads: `Connections`, `Aborted_*`,
  `Connection_errors_max_connections`, `Threads_*`,
  `Max_used_connections`, `Uptime*`.
- Protocol/statements: network bytes, Questions/Queries, all classified
  DML/transaction/DDL/SHOW/admin `Com_*`, plus prepared protocol
  commands.
- Storage: buffer pool requests/pages/I/O, data OS calls, WAL
  logical/physical/fsync, row lock current/waits/total/avg/max/deadlocks,
  InnoDB rows.
- Execution: Handler write/update/delete/commit/rollback/read-rnd-next,
  Slow_queries, Prepared_stmt_count, external sort
  `Created_tmp_files`/`Sort_merge_passes`,
  `Table_locks_{immediate,waited}`. Set operation external sorts are
  reported through
  `Wb_setop_spill_{count,bytes_written,bytes_read,partitions,repartitions,max_depth,file_opens,merge_passes}`;
  these are process-lifetime cumulative values that share their source
  of truth with the lowercase items of the same names in
  `information_schema.WB_ENGINE_STATUS`.
- Replication: source/master semi-sync compatible names, replica/slave
  status, and stable `Wb_*` channel/binlog metrics.

`Sort_rows`, `Select_*`, the remaining Handler read breakdowns, and
complete temporary-table counters are not implemented; they are omitted
rather than padded with constant zeros.

## Filtering and Result Metadata

Result names are sorted and unique. Use `LIKE` or `WHERE` to select variables.
An invalid `WHERE` expression returns an error rather than silently excluding
rows. Results have the fixed columns `Variable_name` and `Value`, including
when the statement is prepared.

Ordinary comments and active versioned comments in SHOW commands preserve the
same live storage context as the uncommented form. Text-protocol requests such
as `SHOW /*!50000 GLOBAL*/ STATUS` expose runtime counters, just as prepared
requests do; version gates still determine whether a commented scope is active.

Use [operations troubleshooting](operations-troubleshooting.md) for symptom-based queries, counter interpretation and next actions.

## Native operator and monitoring aliases

`Com_prepare_sql`, `Com_execute_sql`, and `Com_dealloc_sql` count SQL-level prepared
commands independently of binary `Com_stmt_*` commands. Sort, selection and handler
read families use actual operator/storage activity. Parallel scan morsels, spill
runs and native batch cursor requests can contribute multiple operations per SQL
statement; these counters are not guaranteed to equal InnoDB's per-row handler
counts. See [Performance Schema](performance-schema.md) for the measurement scope
and loss indicators.

`Innodb_page_size` reports the native data-page byte size, consistent with
`@@innodb_page_size`. `Open_tables` counts native cached heap handles, including
opened partition heaps.
The advisory `table_open_cache` compatibility variable is not a hard capacity for
these handles and must not be used as a native cache-utilization denominator.

`SHOW ENGINE INNODB STATUS` includes exporter-compatible text for native admitted
active tasks, queued tasks and pinned MVCC snapshots. `SHOW ENGINE WB STATUS`
retains the native monitor without those legacy text aliases. MyISAM key-cache,
TokuDB, RocksDB and Group Replication metrics have no native subsystem behind them;
third-party tools must disable those collectors/sections. For example,
`pt-mysql-summary` may warn in its unconditional MyISAM section even when the
supported database diagnostics complete successfully.

## Performance Schema collection counters

`SHOW GLOBAL STATUS` and `performance_schema.global_status` expose the
same three process-lifetime counters for the new observations.
`Wb_performance_schema_activity_overwritten` counts replacements in short
and long transaction and stage history buffers. A single observation can
replace a row in each buffer. `Wb_performance_schema_activity_lost` and
`Wb_performance_schema_retained_lost` count failed admissions for activity
and retained cache memory observations respectively. Truncating an
individual history or summary does not reset these counters.
