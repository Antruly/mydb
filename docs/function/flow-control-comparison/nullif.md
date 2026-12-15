# `NULLIF`

## Description

Returns `NULL` when the two arguments are equal, otherwise returns the first argument.

## Syntax

```sql
NULLIF(expr1, expr2)
```

## Parameters

| Parameter | Required | Accepted Types | Description |
| --- | --- | --- | --- |
| `expr1` | Yes | Any SQL expression | First input expression. |
| `expr2` | Yes | Any SQL expression | Second input expression. |

## Return Value

Returns SQL NULL if the arguments compare equal; otherwise returns the first argument with its type. Equality follows the common comparison/coercion rules.

## Examples

```sql
SELECT NULLIF('example', 'example');
```

Result:

```text
NULL
```

## Notes

String operands use their resolved comparison collation. For example,
a column declared with `utf8mb4_bin` distinguishes `'A'` from `'a'`
in `NULLIF(s,'a')` even with an accent-insensitive connection collation.
The first expression can be evaluated twice when the operands differ.

When migrating a database that used the preceding expression semantics in stored
generated columns, CHECK constraints or functional keys, validate existing
rows against the base columns on a copy. Check for duplicate computed keys
before rebuilding affected columns and indexes. Reopening an existing
database does not recompute its stored generated columns.

- Argument-count errors and invalid argument types are SQL errors; consult the function-specific rules above.

## Related Functions

[`COALESCE`](coalesce.md), [`IFNULL`](ifnull.md), [`ISNULL`](isnull.md), [`IF`](if.md).
