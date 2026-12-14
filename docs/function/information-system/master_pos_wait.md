# `MASTER_POS_WAIT`

## Description

Waits until the selected replica SQL thread has applied the requested source coordinate.

## Syntax

```sql
MASTER_POS_WAIT(log_name, log_position[, timeout[, channel]])
```

## Parameters

| Parameter | Required | Accepted Types | Description |
| --- | --- | --- | --- |
| `log_name` | Yes | String | Source binary log name with a numeric suffix. |
| `log_position` | Yes | Integer | Source byte position. Positions below 4 start at the first event. |
| `timeout` | No | Numeric | Seconds including fractions. Zero or omitted means no timeout. Negative values raise error 1210. |
| `channel` | No | String | Channel name. Empty or omitted selects the default channel. |

## Return Value

Returns the number of relay events applied during the wait, or 0 if the target is already reached. A timeout returns -1. An absent channel, stopped SQL thread, invalid coordinate or NULL argument returns NULL.

## Examples

```sql
SELECT MASTER_POS_WAIT('wodenbase-bin.000001', 4, 0.5);
```

## Notes

The function checks the executed source coordinate. Receiving events into the relay log alone does not complete a wait. Use a positive timeout when the SQL thread may be delayed. This deprecated spelling emits warning 1287. Use [SOURCE_POS_WAIT](source_pos_wait.md). Query cancellation interrupts the wait.

## Related Functions

[Category reference](README.md).
