# `SHOW BINARY LOG STATUS`

## Description

Shows the current MySQL row binlog file, position, and GTID state; SHOW MASTER STATUS is a deprecated alias.

## Syntax

```ebnf
<show-binlog-status> ::= 'SHOW BINARY LOG STATUS'
                         | 'SHOW MASTER STATUS'
```

## Behavior, Prerequisites, and Limitations

- The default build can already serve as a binlog source; an active file status exists only after binlog is enabled/initialized.
- Returns compatibility columns such as File, Position, Binlog_Do_DB, Binlog_Ignore_DB, and Executed_Gtid_Set.

## Privileges, Results, and Operational Details

Requires REPLICATION CLIENT. All five columns and types are in [status fields](status-fields.md#binlog-and-relay-event-listings). With binary logging disabled, both spellings return the same five columns and zero rows. The deprecated alias currently emits no warning.

The file, position and Executed_Gtid_Set describe published logical source history. On a server that also receives replication, `@@GLOBAL.gtid_executed` can include additional upstream GTIDs. A consistent snapshot pins the source coordinates together for the lifetime of the snapshot.

## Examples

```sql
SHOW BINARY LOG STATUS;
```

## See Also

- [Replication and binlog index](README.md)
- [Native replication deployment](../../native-replication.md)
- [Syntax conventions](../syntax-conventions.md)
