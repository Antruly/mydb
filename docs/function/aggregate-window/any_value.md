# `ANY_VALUE`

## Description

Returns its argument in a scalar query. In a grouped query, it allows a
value from an unspecified row of the group under `ONLY_FULL_GROUP_BY`.

## Syntax

```sql
ANY_VALUE(expr)
```

## Parameters

| Parameter | Required | Accepted Types | Description |
| --- | --- | --- | --- |
| `expr` | Yes | Any SQL expression | Expression to evaluate. |

## Return Value

In a query without grouping or aggregates, `ANY_VALUE(expr)` preserves the
value of `expr`, including SQL NULL. An empty source produces no rows.
In a query with `GROUP BY` or an aggregate, the planner can select a sample
value for an ungrouped column inside `ANY_VALUE`. The sample can be NULL.
An aggregate inside the argument still operates on the group. There is no
window form.

## Examples

```sql
SELECT ANY_VALUE(42), ANY_VALUE(NULL);
```

Result:

```text
42	NULL
```

## Notes

- Use `ANY_VALUE` when any row in the group is acceptable. An outer
  `ORDER BY` sorts the results after selection. Use `MIN` or `MAX` when
  the choice must follow the value's ordering.

## Related Functions

[`MIN`](min.md), [`MAX`](max.md).
