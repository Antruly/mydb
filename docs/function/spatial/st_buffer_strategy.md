# `ST_BUFFER_STRATEGY`

## Description

Constructs a 12-byte token for [ST_BUFFER](st_buffer.md).

## Syntax

```sql
ST_BUFFER_STRATEGY(strategy [, parameter])
```

## Parameters

| Parameter | Required | Accepted Types | Description |
| --- | --- | --- | --- |
| `strategy` | Yes | Strategy name | The buffer join or end-point strategy |
| `parameter` | Depends on strategy | Positive finite number | Required for end_round, join_round, point_circle, or join_miter; omitted for end_flat or point_square |

## Return Value

Returns a 12-byte binary token (`strategy_id:u32 LE + parameter:f64 LE`), or SQL NULL for SQL NULL input. Invalid strategy/argument combinations return 1210.

## Examples

```sql
SELECT HEX(ST_BUFFER_STRATEGY('point_circle', 32));
```

Result:

```text
050000000000000000004040
```

## Notes

- `end_flat` and `point_square` accept exactly one argument. `end_round`, `join_round`, `point_circle`, and `join_miter` accept exactly two. No form accepts both a circle parameter and a miter limit. ST_BUFFER checks the geometry type and rejects duplicate strategies.

## Related Functions

[Category reference](README.md).
