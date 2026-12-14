# `LOCATE`

## Description

Returns the position of a substring within a string, optionally from a given starting position.

## Syntax

```sql
LOCATE(substr, str [, pos])
```

## Parameters

| Parameter | Required | Accepted Types | Description |
| --- | --- | --- | --- |
| `substr` | Yes | String | Substring to locate. |
| `str` | Yes | String | Source string; numeric scalar input is converted to text where accepted. |
| `pos` | No | Numeric or integer | One-based starting position; negative positions are supported only by SUBSTRING and its aliases. |

## Return Value

Returns the one-based match position in str, searching from pos (default 1). No match or a start below 1 returns 0; SQL NULL input returns NULL. Text positions count characters and binary positions count bytes.

## Examples

```sql
SELECT LOCATE('base', 'wodenbase');
```

Result: 6

## Notes

For an empty substring, the returned position is the one-based byte
offset corresponding to the requested character position. For example,
`LOCATE('', '中文', 2)` returns 4 in utf8mb4. Nonempty searches follow the
resolved collation, including accent folding and expansions. This can
match more text than MySQL 8.0.46 when the byte lengths differ.

- See [text and binary semantics](README.md#text-and-binary-semantics) for encoding, indexing and result-size limits.

## Related Functions

[`INSTR`](instr.md), [`POSITION`](position.md), [`FIND_IN_SET`](find_in_set.md), [`STRCMP`](strcmp.md).
