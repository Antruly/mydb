# `SHOW CREATE USER`

## Description

Displays the account's authentication plugin and policy attributes as `CREATE USER` text.

## Syntax

```ebnf
<show-create-user> ::= 'SHOW CREATE USER'
                       ( <account> | 'CURRENT_USER' [ '()' ] )
```

## Behavior and Limitations

- Viewing another account requires `SELECT` on the `mysql` schema. You can view your own matched account without that privilege.
- The authentication field contains the plugin-format authentication string when the viewer has `SELECT` on `mysql.user`. Otherwise it displays `<secret>`, a placeholder that cannot be replayed. The statement never returns a plaintext password.

## Privileges and Result Details

Returns one VARCHAR column named `CREATE USER for <user>@<host>` for the exact account. Protect the result as credential metadata. An absent account returns an error. Reading this definition does not commit or change the account.

Inspect role grants with [SHOW GRANTS](show-grants.md). Default assignments are stored separately in `mysql.default_roles`. Replay the definition using the same NO_BACKSLASH_ESCAPES setting. For outgoing binary logging, CREATE USER preserves its explicit DEFAULT ROLE clause separately from this display format. For your own applicable roles, check `IS_DEFAULT` in `information_schema.APPLICABLE_ROLES`.

## Examples

```sql
SHOW CREATE USER CURRENT_USER();
SHOW CREATE USER 'app'@'10.%';
```

## See Also

- [Account and privilege index](README.md)
- [Syntax notation](../syntax-conventions.md)
