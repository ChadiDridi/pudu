# Aggregations

They work as in Elasticsearch, whose
[documentation](https://www.elastic.co/guide/en/elasticsearch/reference/8.17/search-aggregations.html) applies.
The [list of all](../README.md#what-works) is in the README. Here is what to know beyond it.

All of an index is looked at, also if it is divided over several nodes. So `doc_count_error_upper_bound` is
always 0, and `shard_size` changes nothing, except for samplers.

## How values are written

`format` works for numbers (`#,##0.00`, `0.0%`, `0.00E0`) and for dates (`yyyy-MM-dd`, `epoch_second`,
`strict_date_hour`, or several with `||` between them), with the patterns of Java, for which see
[there](https://docs.oracle.com/en/java/javase/21/docs/api/java.base/java/text/DecimalFormat.html). Names of days
and months are English ones. In a `date_range`, `format` also says how the ends are read:

```sh
curl 'localhost:9200/logs-*/_search' -H 'Content-Type: application/json' -d '{
  "size": 0, "aggs": {"may": {"date_range": {"field": "@timestamp", "format": "dd/MM/yyyy",
    "time_zone": "Europe/Berlin", "ranges": [{"from": "01/05/2026", "to": "01/06/2026"}]}}}
}'
```

## Those that compare

`significant_terms` and `significant_text` find what is more frequent in some documents than in others:

```sh
curl 'localhost:9200/logs-*/_search' -H 'Content-Type: application/json' -d '{
  "size": 0, "query": {"range": {"status": {"gte": 500}}},
  "aggs": {"unusual": {"significant_terms": {"field": "host.name"}}}
}'
```

They compare with the whole index, or with what `background_filter` finds. The score is `jlh`,
`mutual_information`, `chi_square`, `gnd`, `percentage` or a `script_heuristic`. Those who may only see
[some documents](SECURITY.md#some-documents-only) compare with these.

## Texts that say the same

`categorize_text` puts messages together that differ only in a few words, and leaves out what is a number, a
date or an address. With a field of logs, that tells what kinds of messages there are:

```sh
curl 'localhost:9200/logs-*/_search' -H 'Content-Type: application/json' -d '{
  "size": 0, "aggs": {"kinds": {"categorize_text": {"field": "message"}}}
}'
```

The method is Pudu's own, so categories can differ from those of Elasticsearch. At most 10,000 are kept
at a time. Texts that fit none of them are not counted after that.

## Samplers

`sampler` and `diversified_sampler` take the best `shard_size` documents of each part of an index and hand
only these on. `random_sampler` is there for compatibility: it looks at every document, whatever its
`probability`, so its numbers are exact and it saves no time.

## Limits on time

With `"timeout": "2s"` in a search, the answer is what was found until then, and has `"timed_out": true`.
Without it, a search ends when it is done, or when its client hangs up.

Aggregations can be 10 levels deep, and all buckets of an answer together at most 65,536. An `order` can have 100 parts.

## Where the answers differ

[bench/diff_aggs.py](../bench/diff_aggs.py) sends 8,951 aggregations to Elasticsearch 8.17.4 and to Pudu and
compares every number. All are the same, on one node and with an index that is divided over three, except for 207
in these cases:

| | Elasticsearch | Pudu |
| --- | --- | --- |
| `boxplot` of values that are all the same | `lower` is `NaN` | the value |
| `percentile_ranks` of 7 where all values are 7 | 50 | 100: that many are not larger |
| Buckets without a value, sorted by it | come first in one of the two directions | come last in both |
| `doc_count_error_upper_bound` | can be -1, for "not known" | always 0, since counts are exact |
| `hard_bounds` of a `histogram` with an `offset` | compares without the `offset`, so one bucket too many or too few | compares where the buckets begin |
| A `format` for numbers that is none, and no such field | an error | the answer for no values, since another index may have the field as a date |
| An `order` by something that is not there, and no buckets | nothing | an error, as with buckets |
| `_score` in `top_hits` | depends on the length of the text, and on how many documents have the field | on how many documents and `nested` objects there are |
| Aggregations in a `variable_width_histogram` | can be about other documents than those in the bucket | are about those in the bucket |
| `significant_terms` of a boolean | `key_as_string` is `true` | is `"true"`, as in `terms` |
| `significant_text` below other buckets | an error if nothing is in the first of them | works |

Others that the comparison leaves out:

| | Elasticsearch | Pudu |
| --- | --- | --- |
| Percentiles, `boxplot`, `median_absolute_deviation` | estimates | exact as long as there are not more than about 1,000 different values, estimates with an error below 1 % for more |
| `variable_width_histogram` | the cuts depend on the order of the documents | they do not, and may be elsewhere |
| `string_stats` with empty texts | wrong lengths (1, or -2147483648) | they have the length 0 |
| `ip_prefix` without `is_ipv6` | shows IPv6 addresses as `0.0.0.0` | leaves them out |
| `diversified_sampler`, documents with several values | refused | the first one counts |
| `t_test` with `paired`, documents with several values | refused | the first one counts |
| `reverse_nested` with the `path` of `nested` objects that are not around these | counts objects of other documents | finds nothing |
| `rate` | must be right below a `date_histogram` for `month`, `quarter` and `year` | can be deeper |

Not compared at all: `geo_line`, `geohex_grid` and `categorize_text`, because the free version of
Elasticsearch does not have them. They are made from its documentation, and have [tests](../tests/aggs.rs). The
cells of `geohex_grid` were checked with the query `geo_grid`, which the free version has.

## What is missing

- `frequent_item_sets` and `time_series`.
- `p_value` as the score of `significant_terms`.
- `categorization_analyzer` of `categorize_text`. `categorization_filters` work.
- Aggregations on ranges and vectors. On [shapes](SHAPES.md#aggregations-and-scripts), there are those of Elasticsearch.
