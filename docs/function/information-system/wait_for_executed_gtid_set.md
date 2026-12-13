# `WAIT_FOR_EXECUTED_GTID_SET`

## Description

Waits for every transaction in the requested GTID set to appear in the executed history.

## Syntax

```sql
WAIT_FOR_EXECUTED_GTID_SET(gtid_set[, timeout])
```

## Parameters

| Parameter | Required | Accepted Types | Description |
| --- | --- | --- | --- |
| `gtid_set` | Yes | String | A GTID set or the empty string. A malformed set or NULL raises error 1772. |
| `timeout` | No | Numeric | Seconds including fractions. Zero or omitted means no timeout. Negative values raise error 1210. |

## Return Value

Returns 0 when the set has been executed, including for an empty set. Returns 1 on timeout. A NULL timeout raises error 1210.

## Examples

```sql
SELECT WAIT_FOR_EXECUTED_GTID_SET('');
```

## Notes

The executed set includes published local history, imported GTIDs and active or retired receiver history. A retrieved transaction alone does not satisfy the wait. Query cancellation interrupts the wait.

## Related Functions

[Category reference](README.md).
