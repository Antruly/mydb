# `FLUSH BINARY LOGS`

## Description

Rotates the current binlog file.

## Syntax

```ebnf
<flush-binary-logs> ::= 'FLUSH BINARY LOGS'
```

## Behavior, Prerequisites, and Limitations

- Rotation happens under the commit gate, ensuring that transaction events are not torn apart.
- The server implicitly commits the current transaction before rotation. A failed rotation does not undo that commit. The outgoing ROTATE and new file prefix are published only after the directory change is durable.

## Privileges, Results, and Operational Details

Requires global RELOAD. Disabled binlogging returns error 1381. On success, use SHOW BINARY LOG STATUS to check the new file and position. If rotation reports an I/O error, stop writes and verify the index, manifest and file sequence before relying on downstream coordinates.

## Examples

```sql
FLUSH BINARY LOGS;
SHOW BINARY LOG STATUS;
```

## See Also

- [Replication and binlog index](README.md)
- [Native replication deployment](../../native-replication.md)
- [Syntax conventions](../syntax-conventions.md)
