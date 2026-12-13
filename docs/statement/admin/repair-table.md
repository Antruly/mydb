# `REPAIR TABLE`

## Description

Rebuilds GLOBAL B-tree indexes on partitioned tables and reports repair support per table.

## Syntax

```ebnf
<repair-table> ::= 'REPAIR TABLE' <table-list>
                   { 'QUICK' | 'EXTENDED'
                     | 'LOCAL' | 'NO_WRITE_TO_BINLOG' }
```

## Behavior, Privileges, and Limitations

- For a partitioned table with GLOBAL indexes, the server rebuilds each global B-tree online from the heap. Each validated tree is published separately with a new physical generation and the same logical index identity. A successful operation returns a status row. Use [CHECK TABLE](check-table.md) to verify the indexes.
- Tables without GLOBAL indexes return a `Msg_type=note` row indicating that the storage engine does not support repair. This is a result row, so SHOW WARNINGS can be empty.
- This statement does not repair arbitrary heap or local index damage. The accepted trailing options do not select a different repair algorithm. Trailing LOCAL and NO_WRITE_TO_BINLOG do not suppress the logical binlog event.

## Privileges, Transaction, and Result Details

Requires SELECT and INSERT and implicitly commits preceding DML. Use [CHECK TABLE](check-table.md) for the supported invariants and a verified restore/reseed for damage recovery.

## Examples

```sql
REPAIR TABLE orders;
```

## See Also

- [Maintenance and administration index](README.md)
- [Syntax conventions](../syntax-conventions.md)
