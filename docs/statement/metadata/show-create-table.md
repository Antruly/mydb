# `SHOW CREATE TABLE / VIEW`

## Description

Returns the canonical DDL to recreate a table, temporary table, or view.

## Syntax

```ebnf
<show-create-table> ::= 'SHOW CREATE'
                         ( 'TABLE' | 'VIEW' ) <qualified-name>
```

## Behavior, Privileges, and Results

- Table output includes columns, constraints, indexes, partitions, and saved table options; saved compatibility metadata is rendered in normalized DDL.
- View output includes algorithm, definer, SQL SECURITY, column names, and check option.
- Requires the privilege to view the object definition.

## Result and Visibility Details

Requires SELECT on the resolved object. Definitions are normalized and quoted; saved options are rendered as catalog DDL, not original input text. Views have the distinct four-column SHOW CREATE VIEW shape. Session temporary tables take precedence for table lookup. Temporary definitions include an explicit ON COMMIT DELETE ROWS or ON COMMIT DROP policy when selected. Omission means PRESERVE ROWS. This statement copies no data.

See [ordered columns and wire types](result-columns.md#show-create-table). Reading this metadata does not itself commit user DML.

In `sys`, the version, session and x$session views have SQL definitions.
For native views without a portable SQL definition, both SHOW CREATE forms
return error 1235. Their `information_schema.VIEWS.VIEW_DEFINITION` is NULL
when the user may inspect the definition. Exclude native views when exporting
application DDL. Their column metadata remains available through DESCRIBE.

## Examples

```sql
SHOW CREATE TABLE orders;
SHOW CREATE VIEW active_customer;
```

## See Also

- [Metadata and diagnostics index](README.md)
- [Syntax conventions](../syntax-conventions.md)
