# `SHOW WB MEMORY SESSIONS`

## Description

Shows per-connection execution, retained cache and in-flight response memory.

## Syntax

```ebnf
<show-wb-memory-sessions> ::= 'SHOW WB MEMORY SESSIONS'
```

## Behavior, Privileges, and Results

- Results come from the session registry and the unified governor and may change with concurrent execution.
- Without the PROCESS privilege, only the current connection is returned (other connections of the same account are not returned either); with the PROCESS privilege, all sessions are returned. Connections that have already ended are not retained.
- STATE prefers the actual execution/wait state shown by SHOW PROCESSLIST; when the registry provides no state, it returns RUNNING if a query is active and IDLE otherwise.

## Result and Visibility Details

Byte quantities are accounted observations, not independently summable process RSS. EXEC_CURRENT_BYTES tracks active execution and RETAINED_CACHE_BYTES tracks session caches. TOTAL_CURRENT_BYTES also includes retained materialized read responses attributed to the connection. The excess over the two named components can remain visible while the client reads. This estimate excludes socket buffers and independently charged protocol encoding scratch. NULL means the corresponding measurement is unavailable. QUERY_ID/state can change concurrently.

See [ordered columns and wire types](result-columns.md#show-wb-memory-sessions). Reading this metadata does not itself commit user DML.

## Examples

```sql
SHOW WB MEMORY SESSIONS;
```

## See Also

- [Metadata and diagnostics index](README.md)
- [Syntax conventions](../syntax-conventions.md)
