# SHOW WB AUTH

Use these read-only wodenbase extensions to trace the current account's grants,
export direct assignments, or inspect authorization activity. They leave the
current transaction and active roles unchanged.

| Statement | Required privilege | Result columns |
| --- | --- | --- |
| `SHOW WB AUTH SOURCES` | Current authorization context | `Kind`, `Principal`, `Role_path`, `Statement` |
| `SHOW WB AUTH EXPORT FOR account [, account] ...` | `SELECT` on the `mysql` schema | `Phase`, `Principal`, `Statement` |
| `SHOW WB AUTH STATUS` | `PROCESS` | `Variable_name`, `Value` |

## Inspect the current role graph

```sql
SELECT CURRENT_USER(), CURRENT_ROLE();
SHOW WB AUTH SOURCES;
```

`SOURCES` starts with the current authorization account. It intersects the
session's active roles with the roles currently applicable to that account,
then follows inherited memberships. Each principal appears through one
shortest path. When several paths are equally short the traversal uses account
name and host order. A role reached through two parents contributes its grants
once. A principal with no object grants can appear with `USAGE`.

Each statement describes a stored grant or restriction at its source.
An operation can depend on several sources, the scope of each grant, and
additional checks such as row policies. Use [SHOW GRANTS](show-grants.md)
to inspect combined grants with a selected set of roles.

## Export and restore assignments

```sql
SHOW WB AUTH EXPORT FOR 'report'@'%', 'analyst'@'localhost';
```

Use exact stored account names. An omitted host defaults to `%`. The result
includes the named accounts and their explicit role dependencies. Each row
contains one SQL statement without a trailing delimiter. Execute the
`Statement` column in the returned order on a target with the required
schemas, objects, routines and models already in place. Use a target account
authorized to execute each statement. Set the target's partial-revoke policy
to match the source before replaying restrictions.

| Phase | Contents |
| --- | --- |
| `IDENTITY` | Creates missing identities using `CREATE ROLE` or `CREATE USER … ACCOUNT LOCK`. An existing name produces the ordinary duplicate-account error. |
| `GRANT` | Direct privileges and delegation options, including column grants |
| `RESTRICTION` | Database-level partial revokes |
| `MEMBERSHIP` | All direct role edges including `WITH ADMIN OPTION` where present |
| `DEFAULT` | Explicit default roles, applied after memberships |

The export preserves the assignment graph. It does not export passwords,
authentication strings, API keys, login policies, grant timestamps, grantor
history or global settings. Configure authentication and account policies
separately before enabling logins. Roles start locked even when a source role
was unlocked. Each replay statement has its usual commit semantics. For a
complete instance restore, see [backup and recovery](../../backup-and-recovery.md).

An unknown target, a legacy proxy grant, an unresolved model or a default
role that depends on an implicit membership causes an error. The reports stop
with an error when traversal exceeds 64 edges, 4,096 principals, 65,536
result rows or a 32 MiB working budget. The query memory budget also applies.
The server constructs the report before returning rows.

## Monitor authorization

```sql
SHOW WB AUTH STATUS;
```

The result contains aggregate values. Catalog counts and the epoch describe
the current database. Runtime counters accumulate across the process until
restart. Each metric is read independently during concurrent activity. A CREATE USER or CREATE ROLE statement that skips every target with IF NOT EXISTS retains its normal commit and logging behavior without publishing a new authorization generation. FLUSH PRIVILEGES explicitly advances the generation.

| Names | Meaning |
| --- | --- |
| `default_auth_plugin`, `authentication_factors` | Startup plugin and number of authentication factors supported |
| `password_policy_configured`, `password_policy_effective`, `password_dictionary` | Configured component policy, effective composition checks and dictionary support. The effective level is `OFF` while uninstalled. `STRONG` currently performs `MEDIUM` checks. |
| `catalog_epoch`, `accounts`, `grants`, `role_edges`, `default_roles`, `restrictions` | Published catalog version and row counts, including roles in the account count |
| `account_matches`, `account_candidates` | Account lookup calls and rows examined. A single connection can perform multiple lookups. |
| `role_cache_hits`, `role_cache_misses`, `column_bindings` | Role closure cache accesses and column binding work |
| `credential_cache_evictions`, `index_admission_fallbacks` | Capacity evictions and catalog index builds that fell back to scans |
| `catalog_publications` | Successful authorization catalog mutations published through the account writer |

Each of `writer_wait`, `validation`, `dd_commit` and `publish` has a count,
total microseconds and estimated P50, P95 and P99 upper bounds in microseconds.
For example, `dd_commit_p95_upper_us` covers the dictionary transaction
including its logging work. `writer_wait` measures acquisition of the catalog
writer mutex after metadata locks. The validation stage includes candidate
construction, index work and admission. Timers include failed attempts that
entered the stage. Bounds use power-of-two buckets starting at 1 microsecond.
A zero bound indicates no samples.
