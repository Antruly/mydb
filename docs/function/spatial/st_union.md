# `ST_UNION`

Combines the points covered by either input.

## Syntax

```sql
ST_UNION(geometry1, geometry2)
```

## Parameters

Both arguments must be valid geometries with the same planar SRID.

## Return Value

Returns a geometry with the input SRID or SQL NULL. See [supported combinations and workspace limits](README.md#planar-constructive-functions).

## Examples

```sql
SELECT ST_AsText(ST_UNION(POINT(0,0),POINT(1,1)));
```
