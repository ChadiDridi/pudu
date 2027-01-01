# Searching

The body of a search is that of Elasticsearch 8.17. This page is about the parts where it helps to know how Pudu does
them. An option that is not known is an error.

## Reading everything

A scroll gives all that a search finds, page by page, as it was when the scroll began:

```sh
curl 'localhost:9200/logs/_search?scroll=1m' -H 'Content-Type: application/json' \
  -d '{"size": 1000, "sort": ["_doc"], "query": {"match": {"level": "error"}}}'
curl localhost:9200/_search/scroll -H 'Content-Type: application/json' -d '{"scroll": "1m", "scroll_id": "..."}'
```

Each page has everything that was asked for: scores, sort values, highlighting, `fields`, `inner_hits`, the names of
queries. Aggregations come with the first one.

With `"sort": ["_doc"]`, and also without `sort` if all scores are the same (`match_all`, `constant_score`, a `bool`
of filters only), the next page begins where the last one stopped, so a page always costs the same. In any
other order the search runs again every 10,000 to 50,000 hits, and those that are found then wait in memory. So use
`_doc` to copy an index.

A page that would miss something, because a script failed or a node is gone, is an error. `timeout` has no effect,
because half a page would look like the last one.

Several workers can share the work with `"slice": {"id": 0, "max": 4}`, in a scroll or in a point in time, up to
1,024 of them (`index.max_slices_per_scroll`). Without a `field`, a document belongs to a slice of a scroll by its
`_id`, and to one of a point in time by where it was written. Together the slices have every document once, but which
one has it is not the same as in Elasticsearch. `_delete_by_query`, `_update_by_query` and `_reindex` take `slice`
too, and `slices` is accepted there but does nothing: they are done by one thread.

## A second look

`rescore` asks an expensive query about the best hits only:

```json
{"query": {"match": {"title": "slow login"}},
 "rescore": {"window_size": 50, "query": {
   "rescore_query": {"match_phrase": {"title": {"query": "slow login", "slop": 2}}}, "rescore_query_weight": 2}}}
```

Each part of a divided index looks at `window_size` of its own hits, as each shard does in Elasticsearch. Several
of them in a list run one after the other. It cannot be used together with `sort` or `collapse`.

## Several ways to look for the same

Words find what is written in the same way, and vectors find what means the same. Their scores cannot be compared, but the
places of the documents in both lists can. `rrf` adds them up (reciprocal rank fusion):

```json
POST notes/_search
{
  "size": 5,
  "retriever": {
    "rrf": {
      "retrievers": [
        { "standard": { "query": { "match": { "text": "no space left" } } } },
        { "knn": { "field": "meaning", "query_vector": [0.1, 0.7, 0.2], "k": 20, "num_candidates": 50 } }
      ],
      "rank_window_size": 20,
      "rank_constant": 60
    }
  }
}
```

A document gets `1 / (rank_constant + place)` from each list that has it among its first `rank_window_size`, and the sum is
its score. So those that are near the top of several lists come first. Before, this was written as `rank` next to `query`
and `knn`, which still works.

| A `retriever` can be | with |
| --- | --- |
| `standard` | `query`, `filter` (does not change scores), `sort`, `search_after`, `min_score`, `collapse`, `terminate_after` |
| `knn` | `field`, `query_vector`, `k`, `num_candidates`, `filter`, `similarity`, `min_score` |
| `rrf` | `retrievers` (any of the three), `rank_constant` (60), `rank_window_size` (as many as `size`), `filter` for all of them |

`standard` and `knn` alone are other ways to write an ordinary search, and can do all that one can. With `rrf`:

- `from` and `size` turn the pages of the one list with `rank_window_size` documents. There is nothing after it, and no
  `scroll`, `slice`, `search_after`, `sort` or `rescore`.
- Aggregations and the total count all documents that any of the parts matched, also those that are not in the list.
- Highlighting, `inner_hits` and named queries are about the queries of all parts. `collapse` keeps the best of each
  group, and its `inner_hits` have the same scores as the list.
- `"explain": true` shows the places that a document has in the lists, and why it is there. Parts can have a `_name` for
  that.
- It takes as long as all parts one after the other, and one more search that counts.

`text_similarity_reranker` and `rule` are refused, as they need a model or stored rules.

## Which query was it?

Give queries a `_name`, and every hit has a list `matched_queries`, or with `?include_named_queries_score=true` how
much each of them counts. That also works in `post_filter`, `rescore`, `knn` and for `inner_hits`.

`"explain": true` shows with every hit how its score came about: how often a word is in it, how rare the word is,
how long the text is, and how that was put together. `GET /logs/_explain/<id>` with a query does that for one
document, also if the query does not match it, and says why not. The values are those of Elasticsearch. Texts are the
same for words, phrases, spans and what combines them, and shorter for scripts, functions and shapes.

`GET /logs/_validate/query?explain=true` tells whether a query is right and how it was understood, without running it.

If you may only see some of the documents (by a role or an alias), numbers such as how many documents have a
word are about all of them, as in Elasticsearch. Which words others have is not shown: queries that would tell, such as
prefixes, are explained as they were written.

## Where does the time go?

`"profile": true` shows how long the parts of a search take, in nanoseconds, for every index and every part of a divided one:

```sh
curl 'localhost:9200/logs/_search' -H 'Content-Type: application/json' -d '{"profile": true,
  "query": {"bool": {"must": {"match": {"message": "timeout"}}, "filter": {"script": {"script": "doc['"'"'ms'"'"'].value > 9"}}}}}'
```

| `profile.shards[]` | |
| --- | --- |
| `id`, `node_id`, `shard_id`, `index`, `cluster` | where it was |
| `searches[].query` | each query with those inside of it (`children`), as [`explain`](#which-query-was-it) writes them. `breakdown` says what it did and how often: `score_count` is how many documents got a score, `next_doc_count` and `advance_count` how often it went on to the next one |
| `searches[].collector` | what it took to keep the best hits, and all aggregations together |
| `aggregations` | the same for each aggregation. Every segment has its own buckets, so `total_buckets` is the sum of them |
| `dfs.knn` | the comparing of vectors, how many there were (`vector_operations_count`), and the `filter` |
| `fetch` | the showing of hits, by `_source`, highlighting, `fields` and so on. Without hits it is not there |

The time of a query has the time of its children in it. Reading a clock for every document costs time as well: a search that
finds 37,000 of 60,000 lines takes 11 ms with `profile` and 2 ms without. So the times are good to compare the parts with each
other, and not with a search that is not measured. The hits are the same.

The names are those of Elasticsearch, so what shows its profiles can show these. What this server does not do takes no time
there, such as `set_min_competitive_score`. Queries have the parts that they were written with: Elasticsearch writes some of them
in another way before it looks. Suggestions, `top_hits`, `inner_hits` of `collapse` and the queries that
[`percolate`](PERCOLATE.md) asks are not taken apart.

An index is missing in there if you may only see some of its documents, by a role or the `filter` of an alias, or not all of
its `nested` fields: times and numbers would tell about what is hidden.

## Values that begin with something

`POST /logs/_terms_enum` with `{"field": "host.name", "string": "web"}` lists the values of a `keyword` and similar
fields that begin so, in their order, for the search box of an application. `case_insensitive`, `size` (at most
10,000), `index_filter`, `search_after` and `timeout` are known. Only values of documents that the user may see
are listed.

## Did you mean …?

`suggest` in the body of a search, alone (with `"size": 0`) or next to a query, proposes other words:

```json
{"suggest": {
  "words": {"text": "conection refused", "term": {"field": "message"}},
  "whole": {"text": "conection refussed", "phrase": {"field": "message.trigram", "confidence": 1,
    "direct_generator": [{"field": "message", "suggest_mode": "always"}],
    "highlight": {"pre_tag": "<b>", "post_tag": "</b>"}}}
}}
```

- `term` looks at each word alone and lists similar ones that documents have, by how similar and how frequent they are.
- `phrase` looks at all words together. It works best with a sub-field whose analyzer has a `shingle` filter, so that it
  knows which words follow each other. `collate` drops sentences that would find nothing.

All options of both are there, and the answers have the same scores as those of Elasticsearch.
`GET /logs/_search?suggest_field=message&suggest_text=conection&suggest_mode=always` does the first without a body.

## While somebody is typing

A field of the type `completion` holds whole inputs that are found by how they begin:

```sh
curl -XPUT localhost:9200/songs -H 'Content-Type: application/json' -d '{
  "mappings": {"properties": {"title": {"type": "completion", "contexts": [{"name": "genre", "type": "category"}]}}}
}'
curl -XPUT 'localhost:9200/songs/_doc/1?refresh=true' -H 'Content-Type: application/json' -d '{
  "title": {"input": ["Nevermind", "Nirvana"], "weight": 10, "contexts": {"genre": "rock"}}
}'
curl 'localhost:9200/songs/_search' -H 'Content-Type: application/json' -d '{"suggest": {"song": {
  "prefix": "nev", "completion": {"field": "title", "size": 5, "contexts": {"genre": "rock"}, "skip_duplicates": true}
}}}'
```

`fuzzy` allows for typing errors, `regex` instead of `prefix` takes a pattern, and contexts are categories or places
(`geo`). Pudu keeps the inputs next to the other values of the index and not in memory of their own, so they cost nothing
until somebody asks.

[diff_suggest.py](../bench/diff_suggest.py) compares random suggestions of all three kinds, with their order and scores,
with Elasticsearch 8.17.4. At least 99.8 % of them are the same. Others come from words with exactly the same score, and
from how far Elasticsearch looks before it stops.

**With a document filter.** `completion` only gives inputs of documents that somebody may see. `term` and `phrase` would
tell which words others have, and are refused for those who see only some of the documents, by a role or by an alias.

## Some first, or some of them

- `pinned` puts up to 100 documents, by `ids` or `docs`, before all others.
- `terms_set` finds documents with at least as many of the words as a number, a field of the document or a script says.
- `collapse` shows the best hit for each value of a field, with `inner_hits` for the others.
- `indices_boost` lets the hits of some indices count more.
- `index.query.default_field` says where `query_string`, `simple_query_string` and `multi_match` look if they do not
  say it.
- `max_docs` limits how many documents `_delete_by_query` and `_update_by_query` change.

## Words and pages that count more

Some things about a document make it a better answer, whatever was asked: how often it is read, how short its address is.
Such a number goes into a field of the type `rank_feature`, and a query next to the others adds to the score:

```sh
curl -XPUT localhost:9200/pages -H 'Content-Type: application/json' -d '{"mappings": {"properties": {
  "text": {"type": "text"}, "rank": {"type": "rank_feature"}, "topics": {"type": "rank_features"},
  "words": {"type": "sparse_vector"}}}}'
curl localhost:9200/pages/_search -H 'Content-Type: application/json' -d '{"query": {"bool": {
  "must": {"match": {"text": "login"}},
  "should": [{"rank_feature": {"field": "rank", "saturation": {"pivot": 8}}},
             {"rank_feature": {"field": "topics.security", "boost": 2}}]}}}'
```

`saturation`, `log`, `sigmoid` and `linear` say how the number becomes a score. `rank_features` has many of them by name,
and where less is better, the mapping says `"positive_score_impact": false`.

A `sparse_vector` has the words of a text with a weight each, as models such as SPLADE or ELSER make them. Pudu runs no
models: calculate the weights elsewhere, and send them with the document and with the query:

```json
{"query": {"sparse_vector": {"field": "words", "query_vector": {"login": 1.8, "password": 0.7}, "prune": true}}}
```

`prune` leaves out words that nearly every document has and that weigh little, by the same rules as in Elasticsearch.
`weighted_tokens` works as well. `inference_id` and `text_expansion` need a model, and are errors.

Weights are kept with 9 bits of precision, as in Elasticsearch, so scores are the same: `3.1415` counts as `3.140625`.

## Dates

```sh
curl -XPOST 'localhost:9200/logs-*/_search' -H 'Content-Type: application/json' -d '{
  "query": {"range": {"@timestamp": {"gte": "now-7d/d", "lt": "now/d", "time_zone": "Europe/Paris"}}},
  "sort": [{"@timestamp": {"order": "desc", "numeric_type": "date_nanos", "format": "strict_date_optional_time_nanos"}}]}'
```

- With a `time_zone`, days, weeks, months and years begin when they do there, and a day can have 23 or 25 hours. Hours, minutes
  and seconds are always as long as they are. So `||-1d` and `||-24h` are not the same when clocks change.
- A time that was left out when clocks went forward is as much later as they were put forward. One that was there twice is the
  first of them.
- Numbers in `epoch_millis` or `epoch_second` are moved by the `time_zone` as well. Nobody expects that, but Elasticsearch does
  the same. Leave it out, or write such moments as `2024-05-01T10:00:00Z`.
- If a date leaves something out, `lte` and `gt` mean the end of it: `"lte": "2024-05-01"` is the whole day, to the last
  nanosecond. After a `/`, the end is the last millisecond, so that `"lte": "now/d"` on a `date_nanos` leaves out the last
  999,999 nanoseconds of the day, as in Elasticsearch. `"lt": "now+1d/d"` does not.

**Sorting.** `numeric_type` says what the numbers of a field are taken as: `long`, `double`, `date` or `date_nanos`. It is for
indices where the same field has different types. A cluster needs version 0.27 on all nodes for that. If a field is a `date` in some
of the indices and a `date_nanos` in others, and nothing is said, Pudu takes all of them as `date_nanos`. In Elasticsearch, all
dates of one kind come before all of the other then. What is after the year 2262 is at the same place as what has no date. With several values in a document, `mode` takes `min`, `max`, `avg`, `sum` or
`median` of them.

`search_after` takes the values of `sort` as they were shown, as numbers or as dates. Numbers of nanoseconds have more digits than
JavaScript can count. With the `format` from above they are texts, which nobody can round.

## Searches made of templates

A program can store its searches as [mustache](https://mustache.github.io) templates and only send what changes:

```sh
curl -XPUT localhost:9200/_scripts/by-level -H 'Content-Type: application/json' -d '{"script": {"lang": "mustache",
  "source": {"query": {"term": {"level": "{{level}}"}}, "size": "{{size}}{{^size}}10{{/size}}"}}}'
curl localhost:9200/logs/_search/template -H 'Content-Type: application/json' \
  -d '{"id": "by-level", "params": {"level": "error"}}'
```

`source` in place of `id` has the template in the request. As a text, it need not be JSON before the values are in it, and
`{{#toJson}}list{{/toJson}}`, `{{#join}}list{{/join}}` and `{{#url}}text{{/url}}` write values in other ways. Values are escaped:
none of them can become a part of the query, unless it is written with three braces.

`_render/template` shows the search without running it, and `_msearch/template` runs several. In the URL, parameters such as
`size` and `q` do nothing, as in Elasticsearch: the template says what is searched. The limits of roles apply to what comes
out, so a template shows nobody more than a search.

## How good are the hits?

Somebody has looked at the documents for some questions and rated them: 0 is useless, and more is better. `_rank_eval` says how
good the hits of a search are compared with that, as one number. So a change of a query can be measured before others see it:

```sh
curl localhost:9200/shop/_rank_eval -H 'Content-Type: application/json' -d '{
  "requests": [{"id": "red shoes", "request": {"query": {"match": {"name": "red shoes"}}},
    "ratings": [{"_index": "shop", "_id": "1", "rating": 3}, {"_index": "shop", "_id": "7", "rating": 0}]}],
  "metric": {"dcg": {"k": 10, "normalize": true}}}'
```

| `metric` | of the first `k` hits (10) |
| --- | --- |
| `precision` | the share that is good. `relevant_rating_threshold` says from which rating on (1), and with `ignore_unlabeled` those without a rating do not count |
| `recall` | the share of all good documents that is there |
| `mean_reciprocal_rank` | 1 if the first hit is good, 1/2 if it is the second one, 1/3, and so on |
| `dcg` | the sum of all ratings, where a later place counts less. With `normalize`, 1 is the best order of these documents. `unknown_doc_rating` is for those without a rating |
| `expected_reciprocal_rank` | how soon somebody finds what they look for. Needs the best possible rating as `maximum_relevance` |

`metric_score` is the average of all `requests`, and `details` has the number, the hits and the `unrated_docs` of each. A search that
fails is in `failures`, and does not count. With `templates` and `template_id`, several questions can share
[a template](#searches-made-of-templates). Aggregations, `suggest`, `highlight`, `explain` and `profile` are refused, as in Elasticsearch.
Everybody is told about the documents that they may see, whatever the ratings say.

[diff_rank.py](../bench/diff_rank.py) sent 5,001 random and wrong requests to both, and all answers were the same. It leaves out two kinds: what is
wrong inside of a query can have other words here, and `"stored_fields": "_none_"` works, while Elasticsearch never answers it.

## How much at once

An answer has at most 10,000 hits (`index.max_result_window`), which can still be a lot if documents are large. All
answers that are put together at the same time share a quarter of the memory of the machine or container, or what
`storage.search_memory_mb` says. What needs more is refused with the status 429 and `circuit_breaking_exception`. The
same goes for `_msearch`, `_mget`, `_mtermvectors`, `top_hits` and `inner_hits`. Pages of a scroll with a smaller `size`, or only the
fields that are needed with `_source`, are the way out.

## Several indices that differ

A search over several indices can be about a field that is a number in one of them and a text in another. If an index
cannot answer because of that, the others do, as in Elasticsearch. `_shards` then says which one failed and why, and
scrolls, `_count` and `_msearch` do the same. Only if no index can answer, the search is an error. With
`allow_partial_search_results=false` it always is one.

SQL, ES|QL, `_reindex`, `_update_by_query` and `_delete_by_query` do not go on with a part of the indices.
[Other clusters](REMOTE.md) can be searched as well.

`TYPES=1` makes [diff_options.py](../bench/diff_options.py) ask for two indices with different types: of 2,400 random
searches, 2,289 had the same hits, numbers and failed indices as in Elasticsearch, and the others are explained below or
[with the types](MAPPINGS.md#where-the-answers-differ).

## Where the answers differ

[diff_options.py](../bench/diff_options.py) asks Elasticsearch 8.17.4 and Pudu random searches that combine these options
and compares hits, order, scores, sort values, names, groups, reasons and all pages of scrolls. Of 8,000, 6 differ, for
the first two reasons in this table. With `RETRIEVERS=1`, all of them have a `standard` or `knn` retriever, and 1 of 7,900
differs, for the first reason. It leaves out most of what is known to differ:

| | Elasticsearch | Pudu |
| --- | --- | --- |
| A `boost` of the `organic` query of `pinned` | is forgotten, also the one of a word that is asked for twice | counts |
| Scores that become infinite in `function_score` and `script_score` | no order | an error |
| A `slice` without `max` or `id`, `indices_boost` below 0 | something is guessed, or an error later | an error |
| `collapse` on a date | an error | works |
| `explain` with a `filter` | says that it matched | also what it would count |
| `explain` with a `rescore` by `min` or `max` | knows whether a hit was looked at again | assumes that it was if both scores fit |
| Several `knn` at once, and vectors with 8 bits | finds other neighbours, because it does not compare all | the closest ones |
| `min_score` in a `knn` retriever | is ignored | counts |
| [`profile`](#where-does-the-time-go) | has the queries as they were after writing them in another way | has them as they were written, and says less in `debug` |
| Sorting by a field that some of the indices do not have | these indices count as failed | their hits come last, unless `missing` says otherwise |
| Sorting by a field that has another type in another index | an error, also for `long` and `double` | works |
| Aggregations over a number here and a date there | show numbers or dates, whichever index is first | show both |
| `inner_hits` of `collapse` that some of the indices cannot search | are left out without a word | `_shards` tells about it |
| An index that cannot answer, but where another part of the query finds nothing anyway | may not be noticed | counts as failed |
| `terminate_after` | stops early | is accepted, and everything is looked at |
| `track_total_hits` with a number | counts up to there | always counts all |

`rrf` needs a paid license in Elasticsearch, so it follows the examples in the documentation of Elasticsearch, and is not
compared.

[diff_requests.py](../bench/diff_requests.py) sends 931 requests about templates, `_msearch`, weights, versions, names of
fields and fields such as `_id` to both. 73 answers differ, for reasons that are here or
[there](MAPPINGS.md#where-the-answers-differ), or because Pudu does not refuse unknown parameters in the URL. 124 more are
errors in both, with other words. The ones about [routing, joins and scripts](JOINS.md#where-the-answers-differ) and about
[stored queries](PERCOLATE.md#where-the-answers-differ) are counted there.

[diff_profile.py](../bench/diff_profile.py) sends 4,500 random searches with `profile` to both and compares everything but the
times. Places, collectors, aggregations, the phases of showing hits and the comparing of vectors are always the same. In 4,345,
all kinds of queries that Elasticsearch shows are here as well. In nearly all others, the query is `combined_fields`: here its
words are measured together and not one by one.

## Changes in version 0.27

- **[`date_nanos`](MAPPINGS.md#dates) counts nanoseconds**, and `sort` has a [`numeric_type`](#dates).
- **Pages could leave out hits** if they were sorted by a field that is a `date` in some indices and a `date_nanos` in others, because
  the numbers for `search_after` were milliseconds from some and nanoseconds from others. Now all are nanoseconds.
- **Times in a `time_zone` were wrong by an hour or more around the change of clocks**, and some others with them: math on dates
  like `||-1M` was done in UTC, where another day or month could already have begun. Numbers in `epoch_millis` were not moved by
  the `time_zone`, and now are, as in Elasticsearch.
- **Sorting by several values of an `unsigned_long`** with the `mode` `avg`, `sum` or `median` had useless numbers. Booleans can
  be sorted with these modes too.
- Values of the types `float` and `half_float` in `sort` are shown with the digits that they have: `0.1` instead of
  `0.10000000149011612`. Both are understood in `search_after`.
- Several dates in `docvalue_fields` are in their order, no matter how they were written.
- Offsets of more than 18 hours, like `+99:00`, are an error, as in Java.

## Changes in version 0.26

- [`_rank_eval`](#how-good-are-the-hits) measures how good the hits of searches are.
- **`logs-1,-logs-2` is an error**, and `logs-1,-logs-1` too, as in Elasticsearch: [only what follows a pattern](INDICES.md#which-indices-a-request-means)
  can be left out. Before, it was fewer indices than asked for, or none, without a word. Names that begin with `_` are an error
  even with `ignore_unavailable`.

## Changes in version 0.23

- [`profile`](#where-does-the-time-go) shows where the time of a search goes. Before, it was accepted and showed nothing. A value
  that is not `true` or `false` is an error, as in Elasticsearch.
- **`explain` with highlighting** lost the highlights if the index had a `nested` field.

## Changes in version 0.22

- `_termvectors` and `_mtermvectors` show [the words of documents](ANALYSIS.md#the-words-of-a-document).

## Changes in version 0.21

- There are [retrievers](#several-ways-to-look-for-the-same): `standard`, `knn` and `rrf`.
- **`collapse` with `inner_hits` showed nothing in them if a search only had `knn`.** Now they have all documents of the
  group, as in Elasticsearch.
- `knn` in a search is checked as in Elasticsearch: `k` has to be at least 1 and at most `num_candidates`, which has to be
  at most 10,000. `k` can be a text, and a vector with one dimension a number. Before, such values were ignored.
- `search_after` without `sort` is an error, as in Elasticsearch.

## Changes in version 0.20

- Roles can [hide fields](SECURITY.md#some-fields-only).
- `range` on a field of the type `boolean` adds 1 to the score of every match, as in Elasticsearch. Before, it depended on how
  many documents had the value.
- `random_score` with a `seed` and a `field` gives the same scores as long as the values are the same. Before, documents
  without a value got other ones when segments were merged. An unknown field or a `seed` that is no whole number and no
  text is an error, as in Elasticsearch.
- **`reverse_nested` with a `path` that is not around the objects** was an internal error. Now it finds nothing.

## Changes in version 0.19

- There are fields for [shapes on the map](SHAPES.md).
- A `geo_shape` query on points adds nothing to the score if it has no `boost`, as in Elasticsearch. Before, it added 1.
- Shapes in queries are read more strictly: rings with fewer than four points, unknown types and coordinates that are no
  numbers are errors.
- In ES|QL, `ST_INTERSECTS` and the functions like it look at all values of a list, and use the index. Tables can be grouped
  by places.
- **Long searches held up all others.** A few of them took all threads, and quick searches had to wait for them, also those
  on other indices. An index that was written to during a long `global` aggregation did not answer at all until that was
  done. Now every search has a thread of its own, and those that have nothing to do help. With eight clients at once, a mix
  of searches got about a third more done. `storage.search_threads` says how many threads may work on one search.

## Changes in version 0.18

- **`match`, `multi_match` and `query_string` on `_id` found nothing**, and neither did filters on `_id` in Kibana, which are
  made of them. Now they find the documents. `prefix`, `wildcard`, `range` and `fuzzy` on `_id` are an error, as in
  Elasticsearch.
- **Sorting by `_version` had a wrong number for documents that were never changed**, and so had aggregations and scripts.
  It is 1.
- Sorting by `_id` and aggregations over it are an error, as in Elasticsearch, and so are queries on `_source` and
  `_version`, except `exists`. Before, the answer was empty. For an order that never changes, use a point in time and
  `_shard_doc`, or keep the id in a field of its own.
- [Names with dots](MAPPINGS.md#values-that-do-not-fit) are found below `nested` and `flattened`. Documents that were written
  before are not changed by that: copy the index with `_reindex` if it has such names.
- [Queries can be stored](PERCOLATE.md), and `percolate` asks which of them match a document.

## Changes in version 0.17

- **`"query": {}` meant all documents, and `_delete_by_query` with it deleted them all.** Now it is an error, as in
  Elasticsearch, and so is an empty clause anywhere in a query. Use `match_all`. Filters of roles, aliases and alert rules
  that are stored like that still mean everything.
- **Scripts and runtime fields in a query were also asked about documents that the rest of the query leaves out**, and about
  deleted ones. A script could fail because of these, and it took longer. Not any more.
- [`routing`](JOINS.md#routing) is kept and used. Before, it was forgotten.
- `_bulk`, `_mget` and `_update` refuse what they do not know. `op_type`, `version`, `if_seq_no` and `stored_fields` were
  ignored in some places, so `_bulk?op_type=create` could replace a document. They count now.
- `_reindex` that finds newer documents in its way ends with status 409 and says which. Before, it left them alone without
  a word; ask for that with `"conflicts": "proceed"`. It follows `max_docs`, also in the URL.
- A script of `_update`, `_update_by_query` or `_reindex` that sets something in `ctx` that cannot be changed there fails.
  Before, that had no effect.
- A search in a cluster or in another cluster could go on for a while on other nodes after its client had hung up.

## Changes in version 0.16

- **The lines of `_msearch` that say where to search were ignored but for `index`.** `ignore_unavailable`, `indices`,
  `allow_no_indices` and the others now count, and what is not known is an error. A request with a mistake in one of its
  searches is refused as a whole, as in Elasticsearch. Whether an index is there or a script works still only matters for
  its own search.
- A search with a `pit` and the name of an index is an error. Before, the name was ignored.
- `search_type`, `expand_wildcards` and stored scripts without a `lang` are checked.
- `POST _scripts/painless/_execute` stored a script with the name `painless`. Now it runs it.
- `version` fields of new indices are in the [order of versions](MAPPINGS.md#versions).

## Changes in version 0.15

- **`match_all`, `range` and others that match every document of a part of the index counted 0 instead of 1** behind an
  alias or role with a filter, and in a `slice`. That could change the order of hits.
- A search over several indices failed as a whole if one of them could not answer. Now it gives what the others have, see
  [above](#several-indices-that-differ). Programs that must not miss anything should look at `_shards.failed`.
- `fields` can have `_index`, `_id`, `_version`, `_tier` and `_ignored`.
- Aggregations that do not work with the type of a field say so in the words of Elasticsearch.

## Changes in version 0.13

- `_count` is as strict as `_search`: keys that it does not know are errors, and not ignored any more.
- `typed_keys` puts the kind in front of the names of aggregations and suggestions (`sterms#hosts`), as clients for
  Java and .NET expect it. It was ignored before.
- `GET /<index>/_source/<id>` follows `_source_includes` and `_source_excludes`.
- `GET /_mapping/field/<fields>` is there.

## Changes in version 0.12

- **`_delete_by_query` did not know `max_docs` before, and deleted everything that matched.** It now follows it, and
  options that are not known are errors, there and in `_update_by_query`.
- **Scripts could be asked about documents that a role or the filter of an alias hides.** Whether such a script failed told
  something about their content: up to 0.9 in scripts next to other queries, up to 0.11 in scripts within `nested`.
  They are not asked any more. Update if you use document filters with users you do not trust.
- Scrolls ignored `min_score`, `post_filter`, `_source`, highlighting and scores after the first page. They do not any more.
- `from` together with `search_after` is an error, and so is a `search_after` that does not fit the `sort`, as in
  Elasticsearch.
- `term` on a field of type `ip` counts 1, as in Elasticsearch, instead of more for rare addresses.
- While the nodes of a cluster have different versions, scrolls through [divided indices](CLUSTER.md#divide-the-indices)
  with more than 10,000 hits, `_explain` and `_terms_enum` can fail, and the options above are refused where an old node
  has a part of the index.
