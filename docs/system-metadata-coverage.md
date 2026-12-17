# System metadata coverage

The default catalog exposes four system schemas. A producer reads native
state, a static definition or a documented subset of the corresponding
MySQL data. Its presence does not imply field-by-field equivalence. A
query can return no rows when the underlying data is absent, the relevant
instrument is disabled or the current user cannot see the object.

| Schema | Public objects | With a producer | Compatibility-only |
| --- | ---: | ---: | ---: |
| `information_schema` | 107 | 90 | 17 |
| `mysql` | 38 | 29 | 9 |
| `performance_schema` | 125 | 103 | 22 |
| `sys` | 101 | 101 | 0 |

## Reading the results

- [Information Schema matrix](mysql80-metadata-compat-matrix.json) covers
  registration, visibility and scan behavior. Keep predicates on schema,
  table and column names in the query. Narrow projections and small
  limits can reduce work for catalog scans. Concurrent DDL can invalidate
  a snapshot and return a table-definition-changed error.
- [Table status](statement/metadata/show-table-status.md) reports estimates.
  Use `COUNT(*)` for a visible row count. Native `FILES` names, sizes and
  timestamps can have values where a MySQL expression always returns NULL.
- [Performance Schema](performance-schema.md) describes sampling, reset
  behavior, history sizes, retained memory and diagnostic views. Its
  observations are local to the running process. An empty history is
  not evidence that a transaction or wait never occurred.
- [SQL help tables](statement/metadata/README.md) contain the versioned
  wodenbase SQL reference. For replication activity use Performance Schema
  connection and applier tables. The three `mysql.slave_*_info` tables
  also expose a read-only subset of channel, position and observed worker
  information to authorized readers with REPLICATION CLIENT or SUPER.
  Credentials, repository headers and untracked worker positions are NULL.
- [SHOW CREATE TABLE](statement/metadata/show-create-table.md) documents
  which native metadata definitions can be exported as SQL.

## Compatibility-only objects

The following registered objects always return empty results. They have
no corresponding producer. Their column definitions support metadata
inspection. No public `sys` view is permanently empty.

### `information_schema`

The native heap has no InnoDB compressed-page accounting, pending FTS
queues or session tablespaces. The listed optional MySQL
extensions are unavailable.

- `INNODB_CMP`
- `INNODB_CMPMEM`
- `INNODB_CMPMEM_RESET`
- `INNODB_CMP_PER_INDEX`
- `INNODB_CMP_PER_INDEX_RESET`
- `INNODB_CMP_RESET`
- `INNODB_FT_BEING_DELETED`
- `INNODB_FT_DELETED`
- `INNODB_FT_INDEX_CACHE`
- `INNODB_SESSION_TEMP_TABLESPACES`
- `connection_control_failed_login_attempts`
- `mysql_firewall_users`
- `mysql_firewall_whitelist`
- `ndb_transid_mysql_connection_map`
- `tp_thread_group_state`
- `tp_thread_group_stats`
- `tp_thread_state`

### `mysql`

The corresponding plugins, server definitions and group management
repositories are unavailable. The UTC model has no leap corrections.

- `func`
- `ndb_binlog_index`
- `plugin`
- `replication_asynchronous_connection_failover`
- `replication_asynchronous_connection_failover_managed`
- `replication_group_configuration_version`
- `replication_group_member_actions`
- `servers`
- `time_zone_leap_second`

### `performance_schema`

The listed optional components and replication services have no matching producers. Channel filtering is
reported separately from global filters.

- `binary_log_transaction_compression_stats`
- `clone_progress`
- `clone_status`
- `component_scheduler_tasks`
- `firewall_group_allowlist`
- `firewall_groups`
- `firewall_membership`
- `innodb_redo_log_files`
- `ndb_sync_excluded_objects`
- `ndb_sync_pending_objects`
- `replication_applier_global_filters`
- `replication_asynchronous_connection_failover`
- `replication_asynchronous_connection_failover_managed`
- `replication_group_communication_information`
- `replication_group_configuration_version`
- `replication_group_member_actions`
- `replication_group_member_stats`
- `replication_group_members`
- `tp_thread_group_state`
- `tp_thread_group_stats`
- `tp_thread_state`
- `user_defined_functions`

## Native sys procedure support

The 26 registered procedures have execution paths. The following ten
procedures provide native subsets. Clients must drain every result set
and the final status. Unsupported modes return an error.

| Procedure | Supported behavior and limits |
| --- | --- |
| `create_synonym_db(source, target)` | Creates a new schema with invoker-security views over the source. Requires standalone DDL and the corresponding object privileges. Each DDL commits independently. A runtime failure can leave a partially populated target. |
| `execute_prepared_stmt(sql)` | Runs one SQL prepared statement in the current session. No parameter bindings, nested dynamic CALL or EXECUTE. The temporary statement is removed on completion or error. |
| `ps_setup_enable_background_threads()`, `ps_setup_disable_background_threads()` | SUPER changes instrumentation of registered background threads. Newly registered threads use their own defaults. |
| `ps_truncate_all_tables(verbose)` | SUPER resets supported history, histogram and summary windows. Live state, setup and the global memory gauge are preserved. Each reset is independent. |
| `ps_statement_avg_latency_histogram()` | PROCESS returns 16 buckets of mean latency in microseconds. Each digest contributes one observation. |
| `statement_performance_analyzer(action, table_name, views)` | PROCESS supports `snapshot`, `overall`, `delta`, `create_tmp`, `create_table`, `save` and `cleanup` with the six built-in reports. See below for snapshot lifetimes and privileges. |
| `diagnostics(seconds, interval, mode)` | PROCESS samples global status. Use `current`, `medium` or `full`. Medium and full add cumulative measurements for statements completed during sampling. |
| `ps_trace_statement_digest(digest, seconds, interval, fresh, auto_enable)` | PROCESS returns completed statements matching a digest. Set automatic collection to 1 to subscribe to new events even with history consumers disabled. |
| `ps_trace_thread(id, outfile, seconds, interval, fresh, auto_setup, debug)` | PROCESS returns sampled statements. Pass NULL for the file. Automatic collection uses a private subscription. Debug includes the first sample number. |

Sampling accepts 0.001 to 3600 seconds and at most 64 intervals. A fresh
trace excludes events present in its first sample. Trace windows track up
to 1024 unique thread and event pairs, including that baseline. Events
evicted between samples can be missed. No procedure writes a server-side
trace file. Privileges and replica read-only restrictions still apply.

For example, enable statement history before collecting a trace.

```sql
CALL sys.ps_setup_enable_consumer('events_statements_history');
SELECT 1;
CALL sys.ps_trace_thread(CONNECTION_ID(), NULL, 1, 0.25, 0, 0, 1);
CALL sys.statement_performance_analyzer('snapshot', NULL, NULL);
CALL sys.statement_performance_analyzer('overall', 'tmp_digests', 'analysis');
CALL sys.statement_performance_analyzer('cleanup', NULL, NULL);
```

### Statement snapshots and sampling

A NULL source or `'NOW()'` captures live counters for `snapshot` or
`overall`. Use `'tmp_digests'` to read the connection's saved baseline.
`delta` compares live counters with that baseline or a named snapshot.
The baseline is preserved across repeated delta reports. Counter resets,
missing identities and regressing counters invalidate the comparison.
Interval maxima and first-seen times cannot be reconstructed and return
NULL. The six built-in views accept a comma-separated selection or NULL
for all. Custom SQL views are unsupported.

`create_tmp` and `create_table` issue standalone DDL in the caller's
schema or a specified user schema. The destination must be new.
`save` writes a local capture to an empty target in a single INSERT.
It refuses to overwrite existing rows. Ordinary DDL and table privileges
apply in addition to PROCESS. The snapshot schema uses text timestamps
with six fractional digits. Named tables are user objects. `cleanup`
releases the private baseline and leaves those tables intact.

```sql
CALL sys.statement_performance_analyzer('create_tmp', 'sample_start', NULL);
CALL sys.statement_performance_analyzer('snapshot', NULL, NULL);
CALL sys.statement_performance_analyzer('save', 'sample_start', NULL);
SELECT 42;
CALL sys.statement_performance_analyzer('delta', 'sample_start', 'analysis');
DROP TEMPORARY TABLE sample_start;
CALL sys.statement_performance_analyzer('cleanup', NULL, NULL);
```

Medium reports statement counts, elapsed picoseconds, errors and warnings.
Full also reports rows affected, sent and examined, plus lock picoseconds.
Automatic traces and both enhanced diagnostic modes use up to 16 concurrent
subscriptions per registry. They respect instrumentation, actor and thread
settings and leave global setup unchanged. A fresh automatic trace collects
only new completions. Without automatic collection a trace polls shared
history and can miss evicted events.
