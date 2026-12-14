# `WEEKOFYEAR`

## Description

Returns the ISO-style week number of the year for a date.

## Syntax

```sql
WEEKOFYEAR(date)
```

## Parameters

| Parameter | Required | Accepted Types | Description |
| --- | --- | --- | --- |
| `date` | Yes | date, time, datetime, or the corresponding text/numeric value | Date or datetime to process. |

## Return Value

Returns the mode-3 week number (Monday first, range 1 through 53, first
week has at least four days). SQL NULL input returns NULL. Invalid dates
follow the SQL-mode diagnostic rules. Passing a second argument raises
error 1582. Use `WEEK(date, mode)` to choose the mode.

## Examples

```sql
SELECT WEEKOFYEAR('2026-08-30 12:34:56');
```

Result:

```text
35
```

## Notes

- See [temporal inputs and precision](README.md#temporal-inputs-and-precision) for SQL mode, input conversion, fractional seconds, and range diagnostics.

- See [week modes](README.md#week-modes) for the first-day/first-week rules and cross-year behavior.

## Related Functions

[`DAYOFWEEK`](dayofweek.md), [`WEEKDAY`](weekday.md), [`WEEK`](week.md), [`YEARWEEK`](yearweek.md).
