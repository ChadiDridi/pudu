# Documents that belong together

Orders and their items, machines and what they reported: a `join` field says which document is the parent of which.
Each stays a document of its own, so a child can be added or changed without touching the parent or the other children.
If they are always written together, [`nested`](MAPPINGS.md#types) objects are simpler and faster.

## Parents and children

```sh
curl -XPUT localhost:9200/shop -H 'Content-Type: application/json' -d '{
  "mappings": {"properties": {
    "customer": {"type": "keyword"}, "product": {"type": "keyword"}, "price": {"type": "double"},
    "kind": {"type": "join", "relations": {"order": ["item", "note"]}}
  }}
}'
curl -XPUT 'localhost:9200/shop/_doc/o1' -H 'Content-Type: application/json' \
  -d '{"customer": "Ada", "kind": "order"}'
curl -XPUT 'localhost:9200/shop/_doc/i1?routing=o1&refresh=true' -H 'Content-Type: application/json' \
  -d '{"product": "lamp", "price": 30, "kind": {"name": "item", "parent": "o1"}}'
```

A child needs the `routing` of its parent, because both have to be in the same part of the index. That is the `_id` of
the parent, or for grandchildren the one of the first in the row. Without it the document is refused.

Then ask for one by the other:

```sh
curl localhost:9200/shop/_search -H 'Content-Type: application/json' -d '{
  "query": {"has_child": {"type": "item", "query": {"term": {"product": "lamp"}}, "inner_hits": {}}},
  "aggs": {"items": {"children": {"type": "item"}, "aggs": {"paid": {"sum": {"field": "price"}}}}}
}'
```

| | |
| --- | --- |
| `has_child` | parents by their children, with `min_children`, `max_children`, `score_mode` (`none`, `avg`, `max`, `min`, `sum`) and `inner_hits` |
| `has_parent` | children by their parent, with `score` and `inner_hits` |
| `parent_id` | the children of one parent, the fastest of all |
| `children`, `parent` | aggregations of those on the other side |

An index has one `join` field at most, and it cannot be inside of an object. Kinds and children can be added to it later
with `PUT <index>/_mapping`, but not taken away. `ignore_unmapped` makes the queries find nothing in indices without such
a field instead of failing.

Children are not deleted together with their parent. `_delete_by_query` with `parent_id` does that.

Roles and aliases with a filter count here too: `has_child` does not tell about children that somebody may not see, and
`inner_hits` and aggregations do not show them.

### How fast

One million parents with three million children in one index, on one machine of 12 cores, everything in memory, in
milliseconds (the median of several runs):

| | Elasticsearch 8.17.4 | Pudu |
| --- | ---: | ---: |
| `parent_id` | 1.8 | 0.6 |
| `has_child`, 20 parents match | 9 | 9 |
| `has_child`, 30,000 match | 18 | 14 |
| `has_child`, 950,000 match | 68 | 120 |
| the same with `score_mode: sum` | 210 | 301 |
| `has_parent`, 30,000 children match | 33 | 22 |
| `has_parent`, all children match | 62 | 95 |
| `children` below all parents, with a `sum` | 2,853 | 201 |
| Memory while it answers (Elasticsearch in a container of 3 GB) | 2,400 MB | 190 MB |

So it is slower if nearly all documents match, up to twice, and as fast or faster otherwise. Writing took both about a
minute. The first question after new documents that matches very many of them takes longer, here by 0.2 s: the ids of all
parents get numbers then, which are kept until something changes. Elasticsearch does that when documents become visible
(`eager_global_ordinals`, which is accepted here and changes nothing).

## Routing

`?routing=<text>` says which documents of a [divided index](CLUSTER.md#divide-the-indices) are kept in the same part. It
works for writing (`routing` in `_bulk`, too), for `GET`, and for searches, which then only ask these parts:

```sh
curl -XPUT 'localhost:9200/tickets/_doc/7?routing=ada' -H 'Content-Type: application/json' -d '{"title": "It is dark"}'
curl 'localhost:9200/tickets/_doc/7?routing=ada'
curl 'localhost:9200/tickets/_search?routing=ada,grace'
```

It is kept with the document and shown as `_routing`, and can be searched for like any other field. What was written with
a routing has to be read, changed and deleted with it. `"_routing": {"required": true}` in a mapping makes sure that
nobody forgets it.

- Aliases can bring their own, with `routing`, `index_routing` and `search_routing`.
- `_update_by_query` and `_delete_by_query` use the one that each document has, and `_reindex` takes it along. With
  `"dest": {"routing": "discard"}` it does not, and `"=text"` sets another one. `ctx._routing` can be changed in a script
  of `_reindex`, and `_routing` in an [ingest pipeline](PIPELINES.md#ingest-pipelines).
- The `_id` is only unique within a part. If two documents get the same one with different routings, they may both be
  there, as in Elasticsearch.
- **An index that is not divided has only one part**, and on a single server that is all of them. There, a routing is kept
  and shown, but the `_id` is unique, and nothing has to be read with it.
- `GET <index>/_search_shards?routing=…` shows which parts and nodes are asked.

## What indices from before 0.17 do

Until 0.16, `routing` was accepted and forgotten, and `join` was refused. In an index from then, a new document keeps its
routing, but the `_id` still decides on the part, because the old documents were divided like that. Such an index gets no
`join` field either. Copy it into a new one with `_reindex` for both.

In a cluster, both begin when all nodes have 0.17, see [there](CLUSTER.md#change-it).

## Where the answers differ

[diff_requests.py](../bench/diff_requests.py) sends 621 requests about routing, joins, scripts in queries and scripts that
change documents to Elasticsearch 8.17.4 and to Pudu, those about routing with indices that are divided in both. 139
answers differ, and 65 more only in what an error says. Most are numbers of parts and changes, such as `_seq_no`, and
which documents happen to be in the same part. The others:

| | Elasticsearch | Pudu |
| --- | --- | --- |
| Sorting by `_routing`, or aggregations of it | an error | works |
| Queries for parents and children in the filter of a role | an error | work, with `ignore_unmapped` |
| An empty `routing=` in a search | finds nothing | is as if it was not there |
| The `script` of `_reindex` as a text and not as an object | an error | works |
| A script of `_update` that sets `_id` or `_routing` to what it is already | an error | works |
| `inner_hits` with a `from` beyond the last one | says that there were 0 | the right total |
| More than 100 `inner_hits` (`index.max_inner_result_window`) | an error | works |
| `_reindex` with `source.remote`, `source.sort` or `source.runtime_mappings` | works | an error |
