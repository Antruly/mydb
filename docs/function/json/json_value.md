# `JSON_VALUE`

## Description

Extracts and converts a scalar value from a JSON path.

## Syntax

```sql
JSON_VALUE(json_doc, path [RETURNING type] [on_empty] [on_error])
```

## Parameters

| Parameter | Required | Accepted Types | Description |
| --- | --- | --- | --- |
| `json_doc` | Yes | JSON document | The source document |
| `path` | Yes | constant JSON path | Must locate a single scalar |
| `RETURNING type` | No | supported return types | Defaults to CHAR(512) |
| `ON EMPTY` | No | NULL, ERROR, or DEFAULT | Handling when the path does not match |
| `ON ERROR` | No | NULL, ERROR, or DEFAULT | Handling when the conversion fails |

## Return Value

Returns the selected scalar converted to RETURNING type, default CHAR(512). No match uses ON EMPTY (default NULL); non-scalar/conversion failures use ON ERROR (default NULL). SQL NULL document returns NULL. Invalid document/path and SQL errors are not all caught by ON ERROR.

A malformed literal path raises error 3143 before document evaluation,
including for SQL NULL, an invalid document or a query that returns no rows.
The `ON ERROR` clause cannot suppress this syntax error.

## Examples

```sql
SELECT JSON_VALUE('{"a":1}', '$.a' RETURNING UNSIGNED);
```

Result: 1

## Notes

An invalid JSON document handled by `NULL ON ERROR` or `DEFAULT ... ON ERROR`
retains warning 3141. A valid JSON value that fails conversion to the
requested scalar type uses the selected error policy. For example,
`JSON_VALUE('"x"', '$' RETURNING SIGNED DEFAULT 7 ON ERROR)` returns 7
without a conversion warning.

- See [JSON values and paths](README.md#json-values-and-paths) for conversion, path support and invalid-input diagnostics.

- `NULL ON EMPTY`, `ERROR ON EMPTY`, or `DEFAULT literal ON EMPTY` select missing-path handling. The corresponding ON ERROR forms control scalar-conversion failures. Place ON EMPTY before ON ERROR.
- RETURNING accepts the supported JSON_VALUE scalar targets (CHAR, SIGNED/UNSIGNED, DECIMAL, FLOAT/DOUBLE, DATE, TIME, DATETIME, YEAR and JSON). Specify sizes/precision when needed; unsupported targets and nonconstant paths are rejected.
- RETURNING TIME requires an in-range time-shaped string, such as `"12:34:56"`.
  Numeric JSON scalars and compact strings such as `"123"` use ON ERROR;
  the general `CAST('123' AS TIME)` conversion remains supported separately.
- RETURNING JSON preserves JSON result metadata even for SQL NULL or missing
  values. JSON_ARRAYAGG and JSON_OBJECTAGG likewise retain JSON result metadata
  in ordinary, empty and windowed aggregates.

The parser validates RETURNING before evaluating the document. DECIMAL
precision cannot exceed 65. Its scale cannot exceed 30 or the precision.
TIME and DATETIME allow 0 through 6 fractional digits. SIGNED and UNSIGNED
do not accept a width. Each response clause may occur once. The internal
seven-field representation is not a SQL calling convention.

An empty string converted to FLOAT or DOUBLE follows ON ERROR. A date-only
string can convert to DATETIME at midnight. Out-of-range unsigned numbers
follow the error policy without wrapping to a signed negative number.

## Related Functions

[`JSON_EXTRACT`](json_extract.md), [`JSON_KEYS`](json_keys.md), [`JSON_LENGTH`](json_length.md), [`JSON_DEPTH`](json_depth.md).
