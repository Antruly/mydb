# `REPAIR TABLE`

## Description

Rebuilds GLOBAL B-tree indexes on partitioned tables or rebuilds tables with FULLTEXT indexes. Reports repair support per table.

## Syntax

```ebnf
<repair-table> ::= 'REPAIR TABLE' <table-list>
                   { 'QUICK' | 'EXTENDED'
                     | 'LOCAL' | 'NO_WRITE_TO_BINLOG' }
```

## Behavior, Privileges, and Limitations

- For a partitioned table with GLOBAL indexes, the server rebuilds each global B-tree online from the heap. Each validated tree is published separately with a new physical generation and the same logical index identity. A successful operation returns a status row. Use [CHECK TABLE](check-table.md) to verify the indexes.
- For a persistent table with FULLTEXT indexes on a durable backend, online
  COPY builds a new heap, indexes and corpus counters from the source rows,
  replays concurrent writes, then publishes the replacement atomically.
  The engine checks FULLTEXT contents after publication. A post-publication
  verification failure reports an error and leaves the published copy in
  place. Allow space for both copies and for the verification pass. Temporary
  tables and tables combining FULLTEXT and GLOBAL indexes are unsupported.
  A damaged source heap or an active corruption fence may require a restore.
- Tables without GLOBAL or FULLTEXT indexes return a `Msg_type=note` row indicating that the storage engine does not support repair. This is a result row, so SHOW WARNINGS can be empty.
- This statement does not repair arbitrary heap or local index damage. The accepted trailing options do not select a different repair algorithm. Trailing LOCAL and NO_WRITE_TO_BINLOG suppress the logical binlog event.

## Privileges, Transaction, and Result Details

Requires SELECT and INSERT and implicitly commits preceding DML. Use [CHECK TABLE](check-table.md) for the supported invariants and a verified restore/reseed for damage recovery.

## Examples

```sql
REPAIR TABLE orders;
```

## See Also

- [REPAIR ZONE MAP](repair-zone-map.md) for summary maintenance
- [Maintenance and administration index](README.md)
- [Syntax conventions](../syntax-conventions.md)
