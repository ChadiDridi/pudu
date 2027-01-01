# Scripts

Pudu has an interpreter for a subset of Painless. It walks the script for every document, where
Elasticsearch compiles it to machine code: fine for updates, ingest pipelines and an occasional
search, slow for scoring many millions of documents.

What works: `def` and typed variables, `if`, `for`, `for ... in`, `while`, `do`, `try`/`catch`,
`throw`, functions, lambdas and method references, `?:`, `?.`, `?[]`, list and map literals,
regular expressions, `String`, `List`, `Map`, `Math`,
`StringBuilder`, `Collections`, streams, and `java.time`: `ZonedDateTime`, `LocalDateTime`, `LocalDate`, `LocalTime`, `Instant`,
`Duration`, `ZoneId`, `ChronoUnit` and `DateTimeFormatter`, with nanoseconds.

What does not: your own classes, arrays with more than one dimension, digests (`md5()`, `sha1()`),
`Debug.explain`, and languages other than Painless. Integers have 64 bits while they are calculated
with, also `int`: a hash function that relies on overflow needs `(int)` around each step. Unknown methods are errors that name the method.

A script can take 5 million steps and build 64 MB. It sees only what its place hands to it.

| Where | What it gets |
| --- | --- |
| `_update`, `_bulk` updates, `_update_by_query`, `_reindex` | `ctx._source`, `ctx.op`, `ctx._id`, `ctx._index`, `ctx._version`, `ctx._routing`, `params` |
| `script` processor, `if` of any processor | `ctx`, `params` |
| `script` query, `script_fields` | `doc`, `params`, `_source` |
| `script_score`, `function_score` | `doc`, `params`, `_score`, `saturation`, `sigmoid`, `randomScore`, the decay functions, `cosineSimilarity`, `dotProduct`, `l1norm`, `l2norm` |
| `_script` sort | `doc`, `params`, `_score` |
| `runtime_mappings`, `runtime` in a mapping, `script` of a field in a mapping | `doc`, `params`, `emit` |
| Aggregations, instead of a `field` or for its values | `doc`, `params`, `_score`, `_value` |
| `scripted_metric` | `state`, `states`, `doc`, `params` |
| `bucket_script`, `bucket_selector`, `moving_fn` | `params`, `values`, `MovingFunctions` |

Scripts stored with `PUT _scripts/{id}` can be used by their id everywhere. They need a `lang`: `painless`, or `mustache`
for [templates of searches](SEARCH.md#searches-made-of-templates). Whether a script can be read shows when it is used. Say
what it is for, and it is checked at once:

```sh
curl -XPUT localhost:9200/_scripts/double/score -H 'Content-Type: application/json' \
  -d '{"script": {"lang": "painless", "source": "doc[\u0027price\u0027].value * params.by"}}'
```

`POST _scripts/painless/_execute` runs a script with `params` and shows what comes out. It has no document: of the contexts of
Elasticsearch, only `painless_test` works.

In `_reindex`, `_id`, `_index`, `_version` and `_routing` can be changed as well, in the others only `_source` and `op`.
Anything else is an error.

## In searches

A script in a query is only asked about documents that the rest of the query matches, wherever it stands. So with
`{"bool": {"filter": [{"exists": {"field": "price"}}, {"script": …}]}}` it can rely on a `price`.

`doc['field'].value` reads columns, which is fast. `params._source` and `_source` fetch and parse
the document, which is not. `doc['message']` does not work, because full text has no column: use its
`.keyword` field if it has one. With [`fielddata`](ANALYSIS.md#counting-words-of-a-text) it gives the words.

A runtime field is calculated for every document that is looked at, and so is a field with a `script` in the
mapping, for which Elasticsearch keeps the values. If it is used often, calculate
it once instead, with the `script` processor or the `ruby` filter.

When a script fails, the whole search fails with the message and the position in the script. Only a
[field with a `script`](MAPPINGS.md#scripts) is empty then. The
scores of vectors with 384 or more dimensions are approximate in scripts (see the README), because
they are kept with 8 bits per number. With `"index_options": {"type": "flat"}` they are exact.
