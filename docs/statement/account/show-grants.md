# `SHOW GRANTS`

## Description

Displays grants for the current authorization account or a specified account.

## Syntax

```ebnf
<show-grants> ::= 'SHOW GRANTS'
                  [ 'FOR' ( <account> | 'CURRENT_USER' [ '()' ] )
                    [ 'USING' <role-list> ] ]
```

## Behavior and Limitations

- `SHOW GRANTS` includes privileges inherited through the current account's active, applicable roles and lists mandatory roles.
- `SHOW GRANTS FOR CURRENT_USER()` shows direct assignments. Add `USING` after `FOR` to expand the selected roles and their inherited grants without changing the active roles.
- To inspect default assignments, check `IS_DEFAULT` in `information_schema.APPLICABLE_ROLES` for the current account or read `mysql.default_roles` with appropriate privileges. The output omits `SET DEFAULT ROLE`.
- Use [SHOW WB AUTH EXPORT](show-wb-auth.md#export-and-restore-assignments) for a replayable assignment graph. [SHOW WB AUTH SOURCES](show-wb-auth.md#inspect-the-current-role-graph) describes one inheritance path per source.

## Privileges and Result Details

Returns one string column named for the displayed account. Rows can include `GRANT USAGE`, object and role grants, and database restrictions. Viewing another account requires `SELECT` on `mysql.user`. A role in `USING` must be applicable to the account or the statement returns error 3530.

## Examples

```sql
SHOW GRANTS;
SHOW GRANTS FOR 'report'@'%' USING 'reader';
```

## See Also

- [Account and privilege index](README.md)
- [Syntax notation](../syntax-conventions.md)
