# `START REPLICA`

## Description

Starts the IO/SQL threads of a MySQL→wodenbase channel; START SLAVE is a deprecated alias.

## Syntax

```ebnf
<start-replica> ::= ( 'START REPLICA' | 'START SLAVE' )
                    [ <thread-selector> ]
                    [ 'UNTIL' <until-condition> ]
                    [ 'FOR CHANNEL' <string-literal> ]
<thread-selector> ::= 'IO_THREAD' | 'SQL_THREAD'
                      | 'IO_THREAD' ',' 'SQL_THREAD'
                      | 'SQL_THREAD' ',' 'IO_THREAD'
<until-condition> ::= ( 'SOURCE_LOG_FILE' '=' <string-literal> ','
                        'SOURCE_LOG_POS' '=' <unsigned-integer> )
                      | 'SQL_BEFORE_GTIDS' '=' <string-literal>
                      | 'SQL_AFTER_GTIDS' '=' <string-literal>
                      | 'SQL_AFTER_MTS_GAPS'
```

## Behavior, Prerequisites, and Limitations

- Omitting the selector starts both threads. UNTIL is meaningless for IO_THREAD and is rejected.
- Returns an explicit error when the channel is not configured, or the relay state requires a resync. The receiver is compiled into every build; there is no receiver Cargo feature to enable.
- The legacy SLAVE spelling produces a deprecation warning.
- Starting only IO_THREAD preserves a pending UNTIL condition. Stopping and restarting SQL apply also preserves an unsatisfied target unless a new UNTIL is supplied. Once the target has stopped apply, a subsequent SQL start without UNTIL resumes normal apply.

A retained auto-position channel whose history was cleared by [RESET BINARY LOGS AND GTIDS](reset-binary-logs.md) stays stopped on restart. Explicit START fails with error 1236 until the channel has been reconfigured from a matching baseline.

## Transaction retries

`replica_transaction_retries` (legacy alias `slave_transaction_retries`) is a dynamic global unsigned integer. The default allows 10 retries after the initial attempt. Set it to 0 to stop on the first error. A change applies to retry decisions on all running channels.

```sql
SHOW GLOBAL VARIABLES LIKE 'replica_transaction_retries';
SET GLOBAL replica_transaction_retries = 5;
SET GLOBAL replica_transaction_retries = DEFAULT;
```

On a deadlock (1213) or lock wait timeout (1205) during row apply, the SQL thread rolls back the failed transaction and rereads it from the relay log. Parallel workers finish the successful prefix in source order and roll back uncommitted successors before retrying. The delay starts at 10 ms and doubles up to one second. STOP REPLICA can interrupt this wait.

The same rule covers row changes before XA prepare. The applier does not automatically replay DDL, XA decisions, failed rollbacks, commit or durability failures. In STRICT mode duplicate keys and missing rows stop apply immediately. Once the retry limit is exhausted, check `Last_SQL_Errno` and `Last_SQL_Error` in [SHOW REPLICA STATUS](show-replica-status.md). After correcting the cause, use `START REPLICA SQL_THREAD` to resume. The [IO reconnect interval](change-replication-source.md#source-options) is independent.

## Privileges, Results, and Operational Details

Requires REPLICATION_SLAVE_ADMIN. Omitted FOR CHANNEL means `default`, not every configured channel. IO_THREAD and SQL_THREAD can be selected in either comma-separated order. UNTIL is a SQL-apply condition and is invalid with IO_THREAD alone. SQL_BEFORE/AFTER_GTIDS use valid UUID interval sets. UNTIL conditions use serial apply even when parallel workers are configured. SQL_AFTER_MTS_GAPS stops at the first transaction boundary, including anonymous transactions.

START returns after starting/requesting the configured threads. Check SHOW REPLICA STATUS for actual IO connection, SQL apply, errors and target GTID attainment. The source must provide ROW/FULL, a consistent initialized dataset, and a readable nonempty `@@global.server_uuid`. Source identity is required for crash-safe row receipts; an unavailable identity stops IO with error 1236 instead of accepting transactions that cannot be safely deduplicated after a crash. Older relay row transactions without a source UUID are rejected before replay; reinitialize such a channel from a consistent snapshot. Invalid GTID sequence numbers and row events without a preceding TABLE_MAP also stop IO with error 1236.

## Examples

```sql
START REPLICA FOR CHANNEL 'main';
START REPLICA SQL_THREAD UNTIL SQL_AFTER_GTIDS='11111111-1111-4111-8111-111111111111:1-100'
FOR CHANNEL 'main';
```

## See Also

- [Replication and binlog index](README.md)
- [Native replication deployment](../../native-replication.md)
- [Syntax conventions](../syntax-conventions.md)
