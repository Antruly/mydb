# Metadata, SHOW, and Diagnostics Statements

| Group | Statements |
| --- | --- |
| Session and schema | [USE](use.md) · [SHOW DATABASES](show-databases.md) · [SHOW TABLES](show-tables.md) · [SHOW TABLE STATUS](show-table-status.md) |
| Table definitions | [SHOW COLUMNS](show-columns.md) · [SHOW INDEX](show-index.md) · [SHOW CREATE DATABASE](show-create-database.md) · [SHOW CREATE TABLE/VIEW](show-create-table.md) |
| Sequence | [SHOW SEQUENCES](show-sequences.md) · [SHOW CREATE SEQUENCE](show-create-sequence.md) |
| Program objects | [SHOW CREATE ROUTINE](show-create-routine.md) · [ROUTINE STATUS](show-routine-status.md) · [SHOW CREATE TRIGGER](show-create-trigger.md) · [SHOW TRIGGERS](show-triggers.md) · [SHOW CREATE EVENT](show-create-event.md) · [SHOW EVENTS](show-events.md) |
| Character sets and variables | [SHOW CHARACTER SET](show-character-set.md) · [SHOW COLLATION](show-collation.md) · [SHOW VARIABLES](show-variables.md) · [SHOW STATUS](show-status.md) |
| Diagnostics | [SHOW WARNINGS/ERRORS](show-diagnostics.md) · [SHOW ENGINES](show-engines.md) · [SHOW ENGINE](show-engine.md) · [SHOW WB MEMORY](show-wb-memory.md) · [Session memory](show-wb-memory-sessions.md) |
| Server status | [SHOW PLUGINS](show-plugins.md) · [SHOW OPEN TABLES](show-open-tables.md) · [SHOW PROCESSLIST](show-processlist.md) |

Account-related SHOW statements are listed under [Accounts and privileges](../account/README.md); replication and backup status are in their respective categories.

Extension metadata: [AI objects](../integration/README.md), [API credentials](../account/README.md), [SHOW CREATE POLICY](../security/show-create-policy.md), and [SHOW HTTP STATUS](../integration/show-http-status.md). Enable session profiling to inspect elapsed times with [SHOW PROFILE](../replication/show-profiles.md). [Result columns](result-columns.md) provides the exact column order and wire types for core SHOW output.

## Local SQL help catalog

`mysql.help_category`, `mysql.help_topic`, `mysql.help_keyword` and
`mysql.help_relation` expose the SQL reference packaged with the server.
Topic URLs are repository-relative document paths. IDs link the four tables
within a build and may change when the reference changes. A function that
shares a name with a statement has a trailing pair of parentheses in its
topic name. An empty example means the article has no SQL example section.

```sql
SELECT t.name, t.description, t.url
FROM mysql.help_topic AS t
JOIN mysql.help_relation AS r USING (help_topic_id)
JOIN mysql.help_keyword AS k USING (help_keyword_id)
WHERE k.name = 'ABS';
```

Regenerate the catalog with `python3 scripts/generate_system_help.py` after
updating the statement or function reference. The `--check` option reports
stale output without writing files.
