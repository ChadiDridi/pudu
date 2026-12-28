# Queries that wait for documents

A search looks for documents that match a query. `percolate` turns that around: queries are kept in an index, and a
document asks which of them match it. That is how a shop tells its customers that something they were looking for has
arrived, or how a message gets its labels.

```sh
curl -XPUT localhost:9200/wishes -H 'Content-Type: application/json' -d '{
  "mappings": {"properties": {
    "wish": {"type": "percolator"}, "who": {"type": "keyword"},
    "name": {"type": "text"}, "price": {"type": "double"}
  }}
}'
curl -XPUT 'localhost:9200/wishes/_doc/1?refresh=true' -H 'Content-Type: application/json' -d '{
  "who": "ada",
  "wish": {"bool": {"must": {"match": {"name": "lamp"}}, "filter": {"range": {"price": {"lt": 40}}}}}
}'
curl localhost:9200/wishes/_search -H 'Content-Type: application/json' -d '{
  "query": {"percolate": {"field": "wish", "document": {"name": "A green lamp", "price": 30}}},
  "highlight": {"fields": {"name": {}}}
}'
```

The mapping needs all fields that the queries ask about, as they are in the documents. A query about a field that is not
there is refused when it is written.

- `documents` takes a list instead. `_percolator_document_slot` then says which of them a query matches.
- `index` and `id`, with `routing` and `version` if needed, take a document that is in an index already. Whoever asks has
  to be allowed to read it.
- `highlight` shows where the query matched in the document. With `documents`, the number of the document is in front of
  the name of the field, as in `0_name`.
- Queries [with a name](SEARCH.md) are listed in `_percolator_document_slot_0_matched_queries`.
- `name` tells several `percolate` in one search apart. It is a query like any other, so it can be combined with filters,
  sorted and counted. Documents with queries that a role hides are not asked.
- The score is the one that the query gives the document, the best one if there are several. Use it in a `filter` if you
  do not need that, which is faster.

`has_child`, `has_parent`, `knn` and `percolate` cannot be kept, nor can `terms` that are looked up in another document.
Scripts can, and are the slowest.

## How it works, and how fast

When a query is written, Pudu works out which words and numbers a document needs to match it, and keeps them in the
index. A document only asks the queries that need nothing it does not have, and if no score is wanted, often not even
those. Queries that nothing is known about, such as `wildcard`, `exists` of an object or a `range` relative to `now`, are
asked each time, unless they are combined with others by `must` or `filter`.

What is kept depends on the mapping and the analyzers at that time. After a change of synonyms, write the queries again,
with `_update_by_query`.

100,000 queries for two words, a phrase, a word with a filter, and one in ten for nothing but a range of numbers, on one
machine of 12 cores, in milliseconds (the median of several runs):

| | Elasticsearch 8.17.4 | Pudu |
| --- | ---: | ---: |
| A document of 10 words, 13,600 queries match | 88 | 97 |
| A document of 200 words, 36,000 match | 199 | 236 |
| 10 words, without scores | 40 | 27 |
| 100 documents at once | 862 | 557 |
| Space on the disk | 7.4 MB | 5.2 MB |

## Where the answers differ

[diff_requests.py](../bench/diff_requests.py) sends 199 requests about stored queries to Elasticsearch 8.17.4 and Pudu.
34 answers differ, for these reasons or in numbers such as `_shards.total`. 20 more are errors in both, with other words.

| | Elasticsearch | Pudu |
| --- | --- | --- |
| `percolate`, or `terms` of another document, in a query that is kept | works | an error |
| `exists` of the field with the queries | does not find some of them | finds all |
| Values that do not fit in `document` | an error | are [left out](MAPPINGS.md#values-that-do-not-fit), unless the index refuses them |
| `_field_caps` | shows two hidden fields | does not |
