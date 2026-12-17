# `SHOW PROFILES / PROFILE`

## Description

Show elapsed times for completed statements retained by the current session. Enable session profiling before preparing or running either command.

## Syntax

```ebnf
<show-profiles> ::= 'SHOW PROFILES'
                    | 'SHOW PROFILE' [ <profile-type> { ',' <profile-type> } ]
                      [ 'FOR QUERY' <unsigned-integer> ]
                      [ 'LIMIT' <limit-clause> ]
```

## Behavior, Prerequisites, and Limitations

- `SET SESSION profiling = 1` starts recording. The default is off.
- `profiling_history_size` defaults to 15 and accepts 0 through 100. Setting it to zero clears the history and stops retaining samples.
- Both commands require profiling to be enabled. Disabled profiling and extended profile types return error 1235. The extended types are ALL, BLOCK IO, CONTEXT SWITCHES, CPU, IPC, MEMORY, PAGE FAULTS, SOURCE and SWAPS. Invalid syntax returns error 1064.

## Privileges, Results, and Operational Details

`SHOW PROFILES` lists query IDs, durations in seconds and query text for the current connection.
`SHOW PROFILE` selects the last recorded statement by default. Use `FOR QUERY` with a retained ID to retrieve its statement class and duration. A missing ID returns no rows.
Each statement has one measurement. LIMIT accepts count and offset. Resetting or closing the session clears its history.

## Examples

```sql
SET SESSION profiling = 1;
SELECT 42;
SHOW PROFILES;
SHOW PROFILE;
SET SESSION profiling = 0;
```

## See Also

- [Replication and binlog index](README.md)
- [Session profiling](../../performance-schema.md#runtime-metadata-and-session-profiling)
- [Syntax conventions](../syntax-conventions.md)
