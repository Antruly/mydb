# `ST_DIFFERENCE`

Removes the second geometry from the first.

## Syntax

```sql
ST_DIFFERENCE(geometry1, geometry2)
```

## Parameters

Both arguments must be valid geometries with the same planar SRID. The first argument is the geometry from which the second is subtracted.

## Return Value

Returns a geometry with the input SRID or SQL NULL. See [supported combinations and workspace limits](README.md#planar-constructive-functions).

## Examples

```sql
SELECT ST_AsText(ST_DIFFERENCE(POINT(1,1),POINT(1,1)));
```
