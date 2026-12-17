# Analytical queries

These SQL extensions can be used with the MySQL protocol. Applications that also target MySQL 8.0 should use equivalent standard MySQL queries on that server.

## Grouping and filtering

```sql
SELECT department, COUNT(*) FILTER (WHERE amount > 0) AS credits,
       SUM(amount) FILTER (WHERE amount < 0) AS debits
FROM ledger
GROUP BY ALL
ORDER BY department;
```

`GROUP BY ALL` groups by the distinct, explicit, column-dependent projection expressions outside aggregates and windows. It skips literal constants. Specify grouping columns explicitly for wildcard projections, grouping modifiers, and expressions that mix aggregates and ordinary columns. A projection consisting of aggregates needs no grouping columns.

`FILTER` includes an input only when the predicate is true. False and unknown predicates do not contribute. This form supports COUNT(*) and single-argument COUNT, SUM, AVG, MIN, MAX, bit and variance/standard-deviation aggregates. It accepts DISTINCT where the underlying aggregate supports it. It does not apply to window calls, multi-argument COUNT, GROUP_CONCAT or JSON aggregates. Group membership is independent of the filter.

`GROUPING_ID(a,b)` is an alias for `GROUPING(a,b)`. The rightmost argument is the low bit. A set bit identifies an omitted grouping key, so an actual NULL can be distinguished from a subtotal. The existing limit of 64 grouping keys applies.

## Ordered aggregates

```sql
SELECT department,
       JSON_ARRAYAGG(amount) WITHIN GROUP (ORDER BY booked_at, id) AS history,
       PERCENTILE_CONT(0.5) WITHIN GROUP (ORDER BY amount) AS median
FROM ledger
GROUP BY department;
```

The JSON array preserves SQL NULL as JSON null. Use a unique final ordering key for deterministic ties. The MySQL spelling with ORDER BY inside the JSON_ARRAYAGG argument list is rejected. GROUP_CONCAT continues to accept its own inline ORDER BY and SEPARATOR syntax.

PERCENTILE_CONT accepts one numeric literal between 0 and 1 and one numeric ordering expression, ascending or descending. It skips NULL inputs and returns NULL if no non-NULL values remain. For N values it interpolates linearly at zero-based position `p * (N - 1)` using DOUBLE precision. Large integers and high-precision decimals may lose precision. Window calls, DISTINCT and FILTER are unsupported for these ordered-set forms.

## Window filtering and ties

```sql
SELECT department, id, amount,
       ROW_NUMBER() OVER (PARTITION BY department ORDER BY amount DESC, id) AS rn
FROM ledger
QUALIFY rn <= 3
ORDER BY department, rn;

SELECT id, amount FROM ledger
ORDER BY amount DESC FETCH FIRST 10 ROWS WITH TIES;
```

QUALIFY filters projected window results before DISTINCT, final ordering and pagination. Reference projected names in the predicate. Give computed expressions unique aliases. A window expression must appear in the projection. A window or aggregate call directly in the predicate is unsupported.

FETCH FIRST or NEXT accepts an unsigned integer literal, defaulting to one row. ONLY caps the output. WITH TIES requires ORDER BY and includes all rows tied with the last selected row on the complete user ordering. A unique final key therefore removes ties. The ranking stage runs after DISTINCT. Percentages, combining FETCH with LIMIT/OFFSET, and FETCH on a set operation are unsupported.

QUALIFY and WITH TIES require an explicit projection with unique output names and projected ordering keys. They do not support locking reads or SQL_CALC_FOUND_ROWS. These forms can materialize intermediate results.

## Execution and resource limits

For a proven ordered prefix, incremental sorting can stream consecutive groups and sort only their suffixes. The batch optimization requires direct column keys. Computed batch keys can use a full sort. EXPLAIN ANALYZE reports `sort_segments` and `largest_segment_rows` when segment sorting ran. `sort_runs` and `sort_merge_passes` describe external runs and merge passes. A single large prefix group can still spill.

Large DISTINCT concatenations in bound aggregation paths can spill candidates to temporary files, then deduplicate in input order before ordering the retained representatives. Truncation still uses `group_concat_max_len`. Other variable-size aggregate states, including percentiles and JSON arrays, can require memory proportional to group size. Queries that cannot obtain sufficient memory or temporary storage can fail with a resource error.
