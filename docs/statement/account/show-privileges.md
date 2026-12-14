# `SHOW PRIVILEGES`

## Description

Lists privilege names, contexts, and descriptions for client compatibility.

## Syntax

```ebnf
<show-privileges> ::= 'SHOW PRIVILEGES'
```

## Behavior and Limitations

- The dynamic rows come from the built-in privilege registry, including wodenbase extensions. Individual model grants appear in [SHOW GRANTS](show-grants.md) using their model names.
- Consult the [GRANT scope rules](grant.md#privileges-and-scope) and the relevant feature documentation when configuring a privilege. A listed name alone does not establish feature support.

## Dynamic privilege index

The following groups organize the names returned by this server. For example,
Group Replication and resource groups remain unsupported even though the
registry includes related names. Check the [compatibility guide](../../mysql80-compatibility.md)
and each statement's privilege requirements before using the index.

| Area | Registered names |
| --- | --- |
| Roles and account administration | `APPLICATION_PASSWORD_ADMIN`, `CONNECTION_ADMIN`, `ROLE_ADMIN`, `SET_USER_ID`, `SYSTEM_USER` |
| System variables, routines and transactions | `PERSIST_RO_VARIABLES_ADMIN`, `SESSION_VARIABLES_ADMIN`, `SHOW_ROUTINE`, `SYSTEM_VARIABLES_ADMIN`, `XA_RECOVER_ADMIN` |
| Backup, binary logging and replication | `BACKUP_ADMIN`, `BINLOG_ADMIN`, `REPLICATION_SLAVE_ADMIN` |
| wodenbase row policies | `BYPASS_RLS`, `RLS_CONTEXT_ADMIN`, `ROW_SECURITY_ADMIN` |
| wodenbase services and objects | `AI_ADMIN`, `AI_USE`, `API_KEY_ADMIN`, `HTTP_ADMIN`, `HTTP_USE`, `RECYCLEBIN_ADMIN` |
| Additional compatibility registrations | `AUDIT_ABORT_EXEMPT`, `AUDIT_ADMIN`, `AUTHENTICATION_POLICY_ADMIN`, `BINLOG_ENCRYPTION_ADMIN`, `CLONE_ADMIN`, `ENCRYPTION_KEY_ADMIN`, `FIREWALL_EXEMPT`, `FLUSH_OPTIMIZER_COSTS`, `FLUSH_STATUS`, `FLUSH_TABLES`, `FLUSH_USER_RESOURCES`, `GROUP_REPLICATION_ADMIN`, `GROUP_REPLICATION_STREAM`, `INNODB_REDO_LOG_ARCHIVE`, `INNODB_REDO_LOG_ENABLE`, `PASSWORDLESS_USER_ADMIN`, `REPLICATION_APPLIER`, `RESOURCE_GROUP_ADMIN`, `RESOURCE_GROUP_USER`, `SENSITIVE_VARIABLES_OBSERVER`, `SERVICE_CONNECTION_ADMIN`, `TABLE_ENCRYPTION_ADMIN`, `TELEMETRY_LOG_ADMIN` |

## Privileges and Result Details

The columns are `Privilege`, `Context` and `Comment`, all VARCHAR metadata. Use [SHOW GRANTS](show-grants.md) for assignments and `CURRENT_ROLE()` for the session's active roles. `SHOW PRIVILEGES` does not commit or change privileges.

## Examples

```sql
SHOW PRIVILEGES;
```

## See Also

- [Account and privilege index](README.md)
- [Syntax notation](../syntax-conventions.md)
