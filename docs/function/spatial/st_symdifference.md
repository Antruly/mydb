# `ST_SYMDIFFERENCE`

Returns the parts that belong to only one input.

## Syntax

```sql
ST_SYMDIFFERENCE(geometry1, geometry2)
```

## Parameters

Both arguments must be valid geometries with the same planar SRID.

## Return Value

Returns a geometry with the input SRID or SQL NULL. See [supported combinations and workspace limits](README.md#planar-constructive-functions).

## Examples

```sql
SELECT ST_AsText(ST_SYMDIFFERENCE(POINT(1,1),POINT(2,2)));
```
