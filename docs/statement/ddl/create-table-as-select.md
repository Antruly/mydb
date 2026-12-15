# `CREATE TABLE AS SELECT`

## Description

Creates a table and loads the query result into it; columns, constraints, table options, and partitions can be declared explicitly.

## Syntax

```ebnf
<ctas> ::= 'CREATE' [ 'TEMPORARY' ] 'TABLE'
           [ 'IF NOT EXISTS' ] <qualified-name>
           [ '(' <table-element> { ',' <table-element> } ')' ]
           [ <table-option> { <table-option> } ]
           [ <partition-clause> ]
           [ 'IGNORE' | 'REPLACE' ]
           [ 'AS' ] <query-expression>
```

## Behavior and Limitations

- Bare CTAS infers column names, types, origin, and nullability from the query projection; explicit definitions follow MySQL column-merge rules.
- A direct column projection uses the current live definition, including its default expression where applicable. Project columns referenced by that expression with their original names and in dependency order. An invalid inherited expression can prevent publication. An outer join can make a projected column nullable.
- A persistent partitioned target can declare local and GLOBAL indexes. A GLOBAL UNIQUE key covers every partition during the load. With the default duplicate handling, a conflict aborts the creation and leaves no visible target. Temporary targets cannot declare GLOBAL indexes.
- A regular SELECT source is loaded in streamed chunks; persistent CTAS uses intents and a deferred dictionary generation to guarantee crash atomicity.
- For persistent CTAS, the CREATE and the row events enter the same GTID/XID binlog transaction.
- IGNORE/REPLACE control load conflicts; on query or write failure, no half-built visible table is left behind.

The server checks explicit column names for duplicates before merging the
projection. The resulting table must have at least one visible column.
These checks apply to persistent and session temporary targets.

## Privileges, Transactions, and Dependencies

AS is optional. Query result names drive explicit-definition merging: declared matching columns use their specified types/constraints; unmatched declared columns use defaults and unmatched query columns are added. Use explicit SELECT aliases when a declared target name is intended, as in day/amount below. Query rows do not imply inheritance of every source index, constraint or AUTO_INCREMENT property.

Persistent CTAS requires CREATE+INSERT on target and SELECT on sources; a temporary target instead needs CREATE TEMPORARY TABLES plus source SELECT. If the target exists, IF NOT EXISTS checks source relation names and returns a Note for a valid source. A missing table still raises 1146. The skipped path does not evaluate SELECT expressions, read source rows or check the complete projection. A persistent CTAS implicitly commits preceding DML and publishes its definition/data atomically; that does not make the preceding transaction rollbackable. The inserted-row count is returned after success.

## Examples

```sql
CREATE TABLE active_customer AS
SELECT id, email FROM customer WHERE disabled = 0;

CREATE TABLE event_copy (UNIQUE KEY uk (event_id) GLOBAL)
  PARTITION BY HASH (tenant_id) PARTITIONS 4
  AS SELECT tenant_id, event_id FROM event;

CREATE TABLE daily_total (
  day DATE PRIMARY KEY,
  amount DECIMAL(20,2) NOT NULL
) AS
SELECT DATE(created_at) AS day, SUM(total) AS amount
FROM orders GROUP BY DATE(created_at);
```

## See Also

- [DDL category index](README.md)
- [Syntax notation](../syntax-conventions.md)
- [SHOW CREATE TABLE](../metadata/show-create-table.md)
