# `SHOW TABLE STATUS`

## Description

Returns table-level status such as engine, row count, size, collation, timestamps, and options.

## Syntax

```ebnf
<show-table-status> ::= 'SHOW TABLE STATUS'
                        [ ( 'FROM' | 'IN' ) <identifier> ]
                        [ 'LIKE' <string-literal> | 'WHERE' <expr> ]
```

## Behavior, Privileges, and Results

- Statistics come from the catalog, storage, and current estimates, and are not guaranteed to be exactly in sync with concurrent writes at any instant.
- Unavailable physical values are NULL; compatibility fields describe the native engine catalog rather than a distinct InnoDB implementation.
- A base table's `Create_time` uses the creating statement's UTC clock,
  including `SET timestamp`, and is displayed in the reader's session time
  zone. This applies to ordinary CREATE, LIKE, and CTAS. The creation time is
  persisted across restart. wodenbase retains the logical table's original creation
  time after ALTER, including COPY, rather than adopting MySQL's ALTER-time
  replacement value. Physical generation and recovery clocks are independent.

## Result and Visibility Details

LIKE matches Name. Rows and size fields are catalog/storage estimates. Base-table lengths use the common table statistics view; a view has no heap/index statistics and returns NULL for physical fields. Missing physical timestamps/auto-increment/checksum values remain NULL. Do not treat Data_free as space guaranteed reclaimable by one OPTIMIZE.

See [ordered columns and wire types](result-columns.md#show-table-status). Reading this metadata does not itself commit user DML.

The mysql database also lists visible user-created tables and views alongside
registered system objects. Descriptor cache eviction does not remove column,
index or auto-increment metadata. A concurrent definition change during lazy
loading can return error 1412. Retry the metadata query in that case.

## Examples

```sql
SHOW TABLE STATUS FROM app LIKE 'orders%';
```

## See Also

- [Metadata and diagnostics index](README.md)
- [Syntax conventions](../syntax-conventions.md)

### Row estimates across restart

On orderly primary shutdown, wodenbase attempts to fold committed row-count
changes into existing catalog statistics before the final checkpoint.
This maintenance preserves the last ANALYZE timestamp and the stale-statistics
indicator. It skips active writers, read-only snapshots, memory durability and
physical replicas. At most 1,024 changed tables are selected and no additional
table starts after two seconds. Contended or skipped tables, older directories
and crash recovery can still have stale estimates. An ANALYZE refreshes the
baseline. Use COUNT(*) for a transaction-visible count. Metadata reads do not
perform heap scans to recover missing estimates.
