# Mappings

A mapping says what is in the fields of an index. Without one, fields get their type from the first
document that has them. The [documentation of
Elasticsearch](https://www.elastic.co/guide/en/elasticsearch/reference/8.17/mapping.html) applies to both;
here is what to know beyond it.

```sh
curl -XPUT localhost:9200/orders -H 'Content-Type: application/json' -d '{
  "mappings": {"properties": {
    "ordered": {"type": "date", "format": "dd/MM/yyyy HH:mm||epoch_second"},
    "country": {"type": "keyword", "null_value": "unknown", "copy_to": "all"},
    "city": {"type": "keyword", "copy_to": "all", "ignore_above": 100},
    "all": {"type": "text"},
    "price": {"type": "scaled_float", "scaling_factor": 100},
    "raw": {"type": "object", "enabled": false}
  }}
}'
```

## Types

| | |
| --- | --- |
| Texts | `text`, `match_only_text`, `search_as_you_type`, `keyword`, `constant_keyword`, `wildcard`, `version`, `token_count` |
| Numbers | `long`, `integer`, `short`, `byte`, `unsigned_long`, `double`, `float`, `half_float`, `scaled_float` |
| Others | `date`, `date_nanos`, `boolean`, `ip`, `binary`, `geo_point`, [`geo_shape`](SHAPES.md), `dense_vector`, `flattened`, `alias`, [`completion`](SEARCH.md#while-somebody-is-typing) |
| Weights | [`rank_feature`, `rank_features`, `sparse_vector`](SEARCH.md#words-and-pages-that-count-more) |
| Ranges | `integer_range`, `long_range`, `float_range`, `double_range`, `date_range`, `ip_range` |
| Objects | `object`, `nested` |
| Other documents | [`join`](JOINS.md) |
| Queries | [`percolator`](PERCOLATE.md) |

A type that is not in the list is an error in a mapping. In a template it is passed over, because those that
come with Beats use every type there is, and the field gets its type from the documents.

## Parameters

These work as in Elasticsearch, for all types that have them there: `format`, `null_value`, `copy_to`,
`fields`, `ignore_above`, `ignore_malformed`, `coerce`, `index`, `doc_values`, `store`, `enabled`, `dynamic`,
`subobjects`, `include_in_parent`, `include_in_root`, `script` with `on_script_error`, `depth_limit`,
`split_queries_on_whitespace`, `scaling_factor`, `orientation`, `ignore_z_value`, `meta`, and for texts `analyzer`, `search_analyzer`,
`search_quote_analyzer`, `normalizer`, `similarity`, `norms`, `index_options`, `index_prefixes`, `index_phrases`,
`position_increment_gap` and `fielddata`, see [text analysis](ANALYSIS.md). For the whole index: `dynamic`, `dynamic_templates`,
`date_detection`, `dynamic_date_formats`, `numeric_detection`, `runtime`, `_source` with `enabled`, `includes`
and `excludes`, and [`_routing`](JOINS.md#routing) with `required`.

`term_vector` and `eager_global_ordinals` are kept and shown. They change no answers, except which fields
[`_termvectors`](ANALYSIS.md#the-words-of-a-document) shows if it is not told.

A parameter that a type does not have is an error, as is a value that makes no sense.

### Dates

`format` takes the [patterns](AGGREGATIONS.md#how-values-are-written) of Java and the names that Elasticsearch
has for some, with `||` between several. It says how documents are read and, unless the request has a `format` of
its own, how requests are read and answers are written: in queries, sorting, aggregations and `fields`.

- A number without quotes in a query is milliseconds, whatever the format says. With quotes, it is read in the
  format. Elasticsearch does the same.
- `date_nanos` counts nanoseconds in queries, `sort`, `search_after`, `fields` and scripts. Aggregations count milliseconds, as
  in Elasticsearch, and so do ES|QL and SQL, which is different there. It can hold what is from 1970 to
  2262-04-11T23:47:16.854775807. An index from before version 0.27 stays at milliseconds, until it is copied with `_reindex`:
  the documents have all digits.
- A `date` has milliseconds, and what comes after them is cut off.
- [Here](SEARCH.md#dates) is what a `time_zone` does, and how to sort `date` and `date_nanos` together.
- `locale` says in which language names of days and months are. There are 58, others are an error.
- In SQL and ES|QL, a date is written as ISO 8601 (`'2026-05-01'`), also if the field has another format.

### Versions

A `version` is sorted, compared and grouped as one: `1.9.0` comes before `1.10.0`, and `2.0.0-rc.1` before `2.0.0`. What
is no version comes after all others. This goes for `sort`, `range`, aggregations, ES|QL and SQL. In indices from before 0.16
they are still in the order of texts, new documents included, until the index is copied as shown
[below](#indices-from-before-09).

### Scripts

A field with a `script` is calculated when it is asked for, not when the document comes in. That needs no space
and more time, see [there](SCRIPTS.md#in-searches). When the script fails for a document, the field is empty.
Only the document filter of a role is stricter, since nobody may see too much because of an error: then the search
fails.

## Values that do not fit

By default, Pudu keeps every document. A value that does not fit the type of its field stays in the document,
is not indexed, and the name of the field is in `_ignored`, as with `ignore_malformed` in Elasticsearch:

```sh
curl 'localhost:9200/orders/_search?q=_exists_:_ignored'
```

Three more things are possible that way: a number with decimals turns a `long` into a `double`, an object can be next to
a value of the same name, and a new field beyond `index.mapping.total_fields.limit` is stored without being indexed.

The first of these is for fields that are `long` only because of the first document. Where a mapping or a template says
`long`, the field stays that way, and `5.7` counts as 5, as in Elasticsearch. Before version 0.15.1, such a field became
`double` too. In indices from that time it still does, unless it has a parameter such as `"ignore_malformed": true` or is
sent with `PUT <index>/_mapping` again.

Names count as they are, even an empty one: `{"": {"level": 1}}` has nothing to do with the field `level`. Up to version
0.17.0, both together with `{"level": {"x": 1}}` kept the server from starting again (`cannot open index`). Such an index
opens again with 0.17.1, and nothing in it is lost.

A name with dots leads to the same field as objects in each other, so `{"a.b": 1}` is `{"a": {"b": 1}}`, also below `nested`
and `flattened` and in objects that are turned off (`"enabled": false`). Before 0.18, it was not so in these three. Dots at
the end do not count. Names that consist of nothing but dots or blanks, or have two dots in a row, are only refused in
indices that refuse other mistakes too, see below.

If mistakes should rather be noticed at once, make the index with the setting
`"index.mapping.ignore_malformed": false`, in a template for example. Such documents are then refused with the
errors of Elasticsearch. `ignore_malformed` in the mapping of a field goes before both.

Values are also changed as in Elasticsearch: `"5"` and `5.7` are 5 in a `long`, unless `coerce` is `false`.
Too long texts are not in a `keyword` (`ignore_above`), and never if they have more than 32,766 bytes.

## Without the document

With `_source` turned off or with parts left out, the document cannot be updated or copied with `_reindex`, and
highlighting has nothing to show. A snapshot of such an index can only be restored to a single node, not to a
cluster.

## Indices from before 0.9

Until version 0.8, most parameters were accepted and did nothing. What is in such an index was written like
that, so it stays the way it was, new documents included. Indices that are made from now on, also by templates and
rollover, follow all of the above. The same goes for [analyzers](ANALYSIS.md#indices-from-before-010), which came with 0.10.
To change an old index, make a new one and copy it:

```sh
curl -XPOST localhost:9200/_reindex -H 'Content-Type: application/json' \
  -d '{"source": {"index": "orders"}, "dest": {"index": "orders-2"}}'
```

## Where the answers differ

[diff_mapping.py](../bench/diff_mapping.py) makes 751 mappings in Pudu and in Elasticsearch 8.17.4, sends both the
same documents, 68,938 requests in all, and compares which are refused, what the mapping looks like after, and what
searches find. [diff_values.py](../bench/diff_values.py) asks fields of every type in every way for values that fit
and others that do not, which are 35,790 requests. Of the first 1,143 differ, of the second 814. Each has its reason
in the scripts. [diff_nanos.py](../bench/diff_nanos.py) makes up documents and searches about `date_nanos`, and there is none that
differs without a reason. Those that matter most:

| | Elasticsearch | Pudu |
| --- | --- | --- |
| `date_nanos` in ES\|QL and SQL | nanoseconds | milliseconds |
| `version` with `missing` in a `sort` | the value for `missing` is not taken as a version | it is |
| `string_stats` of a `version` | closes the connection | an error |
| `unsigned_long` | values are shifted or doubled in sorting and some aggregations | the numbers themselves |
| Sorting by a range | sorts and shows raw bytes | not useful either |
| Sorting by a field that no index has | an error | all documents, as if they had no value |
| A number in `terms` that the type cannot hold | an error | finds nothing |
| `ip` with `prefix` or `wildcard` | an error | compares the text of the address |
| Settings of an index that nobody knows | an error | accepted |
| `strict_date` and February 30 | March 1 | an error |
| Sub-fields and copies of a `geo_point` | get the geohash or a part of the point | get nothing |
