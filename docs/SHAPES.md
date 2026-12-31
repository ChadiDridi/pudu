# Shapes on the map

Fields of the type `geo_shape` hold areas, lines, points and collections of them. They can be found by what they touch,
grouped by the cells of a map, and looked up for other documents. Points alone are better off in a `geo_point` field, which
needs less space and is faster.

```sh
curl -XPUT localhost:9200/parks -H 'Content-Type: application/json' -d '{
  "mappings": {"properties": {"name": {"type": "keyword"}, "area": {"type": "geo_shape"}}}
}'
curl -XPOST 'localhost:9200/parks/_bulk?refresh=true' -H 'Content-Type: application/x-ndjson' -d '
{"index":{}}
{"name":"West","area":{"type":"Polygon","coordinates":[[[2.21,48.85],[2.28,48.85],[2.28,48.88],[2.21,48.88],[2.21,48.85]]]}}
{"index":{}}
{"name":"East","area":"POLYGON ((2.39 48.82, 2.47 48.82, 2.47 48.85, 2.39 48.85, 2.39 48.82))"}
'
curl -XPOST localhost:9200/parks/_search -H 'Content-Type: application/json' -d '{
  "query": {"geo_shape": {"area": {"shape": {"type": "Point", "coordinates": [2.25, 48.86]}, "relation": "contains"}}}
}'
```

## What a value can be

GeoJSON or WKT: `Point`, `MultiPoint`, `LineString`, `MultiLineString`, `Polygon` with holes, `MultiPolygon`,
`GeometryCollection`, and `envelope` (in WKT `BBOX (left, right, top, bottom)`). A list of them is one shape of several
parts. A circle cannot be stored, but [a pipeline can make a polygon of it](#circles-and-cells).

A shape that crosses the date line is cut there. A polygon that is wider than 180 degrees is taken for one that goes the
other way around the world if its outline goes clockwise, as in Elasticsearch.

These parameters work as there: `orientation`, `coerce` (closes rings that are open), `ignore_z_value`,
`ignore_malformed`, `index`, `doc_values`.

Coordinates are rounded to a grid of about a centimetre, for what is stored and for what is asked.

## Queries

`geo_shape` works on `geo_shape` and `geo_point` fields. `relation` is `intersects`, `disjoint`, `within` or `contains`. The
shape can also come from another document (`indexed_shape`). `geo_distance`, `geo_bounding_box`, `geo_grid` and `exists` work on
shapes too.

Without a `boost`, a `geo_shape` query adds nothing to the score, as in Elasticsearch.

## Aggregations and scripts

`geo_bounds`, `geo_centroid`, `geohash_grid`, `geotile_grid` and `geohex_grid` work on shapes. In a grid, a shape counts for
every cell that it touches. One that touches more than 65,536 cells makes the search fail: use a smaller `precision`, or a
query that leaves it out. In Elasticsearch, all but the first need a paid license.

In scripts, `doc['area']` has `getCentroid()`, `getBoundingBox()`, `getDimensionalType()`, `getMercatorWidth()` and
`getMercatorHeight()`. `fields` shows shapes as GeoJSON, or as text with `"format": "wkt"`.

## In tables

[ES|QL](SQL.md) shows shapes as WKT. `ST_INTERSECTS`, `ST_DISJOINT`, `ST_WITHIN` and `ST_CONTAINS` compare them, and use the
index where one of the two is a constant.

```sh
curl -XPOST 'localhost:9200/_query?format=txt' -H 'Content-Type: application/json' -d '{
  "query": "FROM parks | WHERE ST_INTERSECTS(area, TO_GEOSHAPE(\"BBOX (2.2, 2.3, 48.9, 48.8)\")) | KEEP name"
}'
```

## Which area is this in?

An [enrich policy](ENRICH.md) of the type `geo_match` adds what is known about an area to documents with a place in it.

```sh
curl -XPUT localhost:9200/_enrich/policy/parks -H 'Content-Type: application/json' -d '{
  "geo_match": {"indices": "parks", "match_field": "area", "enrich_fields": ["name"]}
}'
curl -XPOST localhost:9200/_enrich/policy/parks/_execute
curl -XPUT localhost:9200/_ingest/pipeline/in-park -H 'Content-Type: application/json' -d '{
  "processors": [{"enrich": {"policy_name": "parks", "field": "at", "target_field": "park"}}]
}'
curl -XPUT 'localhost:9200/walks/_doc/1?pipeline=in-park' -H 'Content-Type: application/json' -d '{"at": "48.86,2.25"}'
curl -XPOST 'localhost:9200/_query?format=txt' -H 'Content-Type: application/json' -d '{
  "query": "ROW at = TO_GEOPOINT(\"POINT (2.4 48.83)\") | ENRICH parks ON at"
}'
```

`field` can hold a point in any way that `geo_point` fields know, or a shape. `shape_relation` says how the areas of the
policy are to it, and is `intersects` if it is not given.

## Circles and cells

The processor `circle` makes a polygon of a circle. No side of it is more than `error_distance` metres away from the circle,
as long as 1,000 sides are enough for that. The processor `geo_grid` makes a shape of the name of a cell of a map, and can add
the cells around it: `parent_field`, `children_field`, `non_children_field` and `precision_field`.

```sh
curl -XPOST localhost:9200/_ingest/pipeline/_simulate -H 'Content-Type: application/json' -d '{
  "pipeline": {"processors": [
    {"circle": {"field": "near", "shape_type": "geo_shape", "error_distance": 100}},
    {"geo_grid": {"field": "tile", "tile_type": "geotile", "target_format": "wkt", "parent_field": "parent"}}
  ]},
  "docs": [{"_source": {"near": "CIRCLE (2.35 48.85 500)", "tile": "4/8/5"}}]
}'
```

## How fast it is

A million random polygons with 4 to 30 corners in one part, on the same computer:

| | Elasticsearch 8.17 | Pudu |
| --- | --- | --- |
| Indexing | 65 s | 36 s |
| On the disk | 902 MB | 279 MB |
| Memory of the process | 1.9 GB | 200 MB |
| Those that touch a small area (621 in 15 searches) | 6.5 ms | 20 ms |
| Those that contain a small area | 3.4 ms | 20 ms |
| Those that touch a large area (19,000 each) | 21 ms | 39 ms |
| Those within a large area | 39 ms | 48 ms |

Pudu looks at the box around every shape, one after the other, and Elasticsearch has a tree of them. So the time grows with the
number of shapes: with 100,000 of them, the same searches take 3 to 6 ms in Pudu and 3 to 12 ms in Elasticsearch. A filter next
to the query helps, since only the documents that it leaves are looked at.

## Where the answers differ

Random shapes were asked for with random shapes in both, and what was not the same was checked with
[GEOS](https://libgeos.org). Of 479 other requests about shapes ([diff_requests.py](../bench/diff_requests.py)), 46 have
another answer than in Elasticsearch 8.17.4 with its free license, and 57 only other words in an error.

| | Elasticsearch | Pudu |
| --- | --- | --- |
| Two edges on one line that do not reach each other | count as touching at times | do not touch |
| `within`, where only several shapes of the query together cover an area | depends on how the area was cut into triangles | the area is not within them |
| `POINT EMPTY` | is stored as the place 0, 0 | is stored as nothing |
| `geo_grid` query with `geotile`, points beyond 85.05° | are in no tile | are in the first or last row, as in the aggregation |
| `geo_centroid` | may be one step of the grid away | |
| Rings that were cut at the date line, shown by `fields` | may start at another corner | |
| A policy whose `match_field` is not a `geo_shape` | cannot be executed | cannot be made |
| An unknown `shape_relation` | fails with every document | is refused with the pipeline |
| An answer of `enrich` that is still remembered from the same value with another `shape_relation` | is given again | is not |
| `NOT ST_INTERSECTS(…)` in ES\|QL, rows without a shape | are there | are not, as with other functions |
| Shapes compared with `==`, `!=` or `IN` in ES\|QL, `COUNT_DISTINCT` of them, and `ST_EXTENT_AGG` | are refused | work |
| `circle` with the text `CIRCLE EMPTY` | never ends | an error |
| `circle` | is off by up to 0.1 m | is exact |

What is missing: the type `shape` for plans and drawings that are not on a map, `getLabelPosition()` in scripts, and
`ST_DISTANCE` between shapes, which Elasticsearch does not have either.
