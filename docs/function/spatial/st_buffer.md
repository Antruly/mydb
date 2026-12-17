# `ST_BUFFER`

Builds the region within a distance of a planar geometry.

## Syntax

```sql
ST_BUFFER(geometry, distance [, strategy ...])
```

## Parameters

Use a point, multipoint, line, multiline, polygon or multipolygon. Zero returns the input. A negative distance erodes a polygon or multipolygon. Other negative distances are errors. Use [ST_BUFFER_STRATEGY](st_buffer_strategy.md) to choose one point strategy (`point_circle` or `point_square`), one line cap (`end_round` or `end_flat`) and one line or polygon join (`join_round` or `join_miter`) as applicable. Circular resolution defaults to 32 and accepts integers from 1 to 65536 with a minimum of three vertices for a circle. A miter limit must be finite and positive.

## Return Value

Returns a geometry with the input SRID or SQL NULL. See [supported combinations and workspace limits](README.md#planar-constructive-functions).

## Examples

```sql
SELECT ST_AsText(ST_BUFFER(POINT(0,0),2,ST_BUFFER_STRATEGY('point_square')));
```
