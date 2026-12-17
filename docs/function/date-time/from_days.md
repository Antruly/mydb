# `FROM_DAYS`

## Description

Converts a day number to a date.

## Syntax

```sql
FROM_DAYS(day_number)
```

## Parameters

| Parameter | Required | Accepted Types | Description |
| --- | --- | --- | --- |
| `day_number` | Yes | Integer | MySQL day number; not a DATE or a Unix timestamp. |

## Return Value

Returns a DATE derived from the MySQL day number. Day numbers from 366 through
3,652,424 map to `0001-01-01` through `9999-12-31`. From 3,652,425 through
3,652,499 the function returns NULL with warning 1441. Inputs at or below
365 or at least 3,652,500 map to the zero date `0000-00-00`.
SQL NULL in a required input returns NULL.

## Examples

```sql
SELECT FROM_DAYS(740223);
```

Result:

```text
2026-08-30
```

## Notes

- See [temporal inputs and precision](README.md#temporal-inputs-and-precision) for SQL mode, input conversion, fractional seconds, and range diagnostics.

## Related Functions

[`TO_DAYS`](to_days.md), [`TO_SECONDS`](to_seconds.md).
