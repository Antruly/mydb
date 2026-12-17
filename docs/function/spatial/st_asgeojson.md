# `ST_ASGEOJSON`

## Description

Serializes a geometry to GeoJSON.

## Syntax

```sql
ST_ASGEOJSON(geometry [, max_dec_digits [, options]])
```

## Parameters

| Parameter | Required | Accepted Types | Description |
| --- | --- | --- | --- |
| `geometry` | Yes | GEOMETRY matching the function's requirements | The geometry to process |
| `max_dec_digits` | No | Integer | Maximum fractional digits from 0 through 2147483647. Omission preserves the coordinates. |
| `options` | No | Integer | Bit mask from 0 through 7. The default is 0. |

## Return Value

Returns a JSON document containing the GeoJSON representation; returns SQL NULL when the spatial input is SQL NULL. The protocol renders the document as JSON text.

## Examples

```sql
SELECT ST_ASGEOJSON(ST_GEOMFROMTEXT('POINT(1 2)'));
```

Result:

```text
{"type": "Point", "coordinates": [1.0, 2.0]}
```

## Notes

- See [spatial inputs and diagnostics](README.md#spatial-inputs-and-diagnostics) for encoding, SRID, empty-geometry, and geometry-type rules.
- Bit 1 adds a bounding box for each nonempty geometry using rounded coordinates. Bit 2 adds a short CRS name such as `EPSG:4326`. Bit 4 selects a long CRS name such as `urn:ogc:def:crs:EPSG::4326` and takes precedence over bit 2. SRID 0 omits the CRS.
- `ST_AsGeoJSON(POINT(1.25,-2.55),1,1)` includes `"bbox": [1.2, -2.6, 1.2, -2.6]`. Coordinate rounding uses the nearest even value at a tie.
- A NULL argument returns SQL NULL. An invalid option range raises error 1411. A decimal or floating-point option raises error 3064.

## Related Functions

[`ST_GEOMFROMTEXT`](st_geomfromtext.md), [`ST_GEOMFROMWKB`](st_geomfromwkb.md), [`ST_ASTEXT`](st_astext.md), [`ST_ASBINARY`](st_asbinary.md).
