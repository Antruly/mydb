# `PERCENTILE_CONT`

## Description

This wodenbase aggregate computes a continuous percentile within each group.
It interpolates between adjacent non-NULL values in the requested order.

## Syntax

```sql
PERCENTILE_CONT(fraction) WITHIN GROUP (ORDER BY expr [ASC | DESC])
```

## Parameters

| Parameter | Required | Accepted Types | Description |
| --- | --- | --- | --- |
| `fraction` | Yes | Numeric literal | A value from 0 to 1, inclusive. |
| `expr` | Yes | Numeric expression | The single ordering key. The default direction is ascending. |

## Return Value

The result is a nullable DOUBLE. For N non-NULL values, the zero-based
position is `fraction * (N - 1)`. Fractions 0 and 1 select the first and
last values in sort order. An empty or all-NULL group returns NULL.

## Examples

```sql
SELECT PERCENTILE_CONT(0.25) WITHIN GROUP (ORDER BY v DESC)
FROM (SELECT 10 AS v UNION ALL SELECT 20 UNION ALL SELECT NULL) AS sample_values;
```

The result is 17.5, one quarter of the way from 20 to 10.

## Notes

The aggregate retains the numeric values in each group. Conversion to
DOUBLE can lose precision for large integers and high-precision decimals.
Window calls, DISTINCT, FILTER and multiple ordering keys are unsupported.
See [analytical queries](../../analytical-queries.md) for grouped examples.

## Related Functions

[`AVG`](avg.md), [`PERCENT_RANK`](percent_rank.md).
