# `ST_INTERSECTION`

Returns the part shared by both geometries.

## Syntax

```sql
ST_INTERSECTION(geometry1, geometry2)
```

## Parameters

Both arguments must be valid geometries with the same planar SRID.

## Return Value

Returns a geometry with the input SRID or SQL NULL. See [supported combinations and workspace limits](README.md#planar-constructive-functions).

## Examples

```sql
SELECT ST_AsText(ST_INTERSECTION(POINT(1,1),ST_GeomFromText('LINESTRING(0 0,2 2)')));
```
