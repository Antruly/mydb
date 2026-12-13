# `SHOW BINARY LOGS`

## Description

Lists available binlog files with their sizes; SHOW MASTER LOGS is an alias.

## Syntax

```ebnf
<show-binary-logs> ::= 'SHOW BINARY LOGS' | 'SHOW MASTER LOGS'
```

## Behavior, Prerequisites, and Limitations

- Results come from the binlog manager's file catalog. Both spellings return error 1381 (`You are not using binary logging`) when binary logging is disabled.
- File_size is the published size in bytes.

## History and purge preview

The wodenbase extension `SHOW BINLOG HISTORY` lists published files, sizes, reader counts, possible purge actions and the GTIDs physically present in each file. `SHOW BINLOG HISTORY TO 'file'` previews the contiguous prefix eligible for `PURGE BINARY LOGS TO 'file'`. The target and later files are retained. A pinned file protects the rest of the prefix. These commands do not remove files or reserve a future purge decision.

`SHOW BINLOG HISTORY VERIFY` also checks the index, published manifest, sealed lengths, rotation links, event boundaries and enabled checksums. It reads the published prefix of the active file. It never repairs files. Scans pin the oldest file temporarily and may delay retention. Results are limited to 100,000 files and a 64 MiB result budget.

The output fields are `Log_name`, `File_size`, `Readers`, `Purge_action`, `Gtid_set` and `Verification`. Actions are `PURGE`, `PINNED`, `BLOCKED`, `RETAIN` or `ACTIVE`. Verification returns `OK` on a successful check and `UNCHECKED` for previews. An inconsistency raises an error.

## Privileges, Results, and Operational Details

Requires REPLICATION CLIENT. Log_name is a source filename and Encrypted is currently No. Check each consumer's progress separately before purging files.

## Examples

```sql
SHOW BINARY LOGS;
```

## See Also

- [Replication and binlog index](README.md)
- [Native replication deployment](../../native-replication.md)
- [Syntax conventions](../syntax-conventions.md)
