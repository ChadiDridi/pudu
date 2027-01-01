# Close indices, block them, and give them other names

- [Close an index](#close-an-index) that nobody needs for now
- [Change what cannot be changed](#change-what-cannot-be-changed): analyzers and similarities
- [Block](#block-some-things-only) writes, reads or changes
- [Several names](#other-names): aliases
- [Which indices a request means](#which-indices-a-request-means)
- [Where the answers differ](#where-the-answers-differ) from Elasticsearch

## Close an index

```sh
curl -XPOST 'localhost:9200/logs-2026.11/_close'
curl -XPOST 'localhost:9200/logs-2026.11/_open'
```

A closed index keeps its documents on the disk, but nobody can search it, read a document or write one. That is an error,
`index_closed_exception`, if a request names it. Patterns such as `logs-*` leave it out. The same is on the page *Manage* of the
web interface.

`_cat/indices` and `GET /logs-2026.11` still show it. Mappings, settings and aliases can be seen and changed, and it can be
deleted. Several names can be given with commas, but patterns are refused, so that nobody closes everything by mistake.

What was written before is on the disk when the answer comes. A closed index stays closed when the server starts again, and in a
cluster it is closed on all nodes. It can also be closed while searches go on: these end as if nothing had happened, and
the next page of a scroll still comes.

## Change what cannot be changed

Words are cut when a document is written. So an index that is open does not accept another analyzer: searches would look for words
that are not there. Close it first:

```sh
curl -XPOST localhost:9200/shop/_close
curl -XPUT localhost:9200/shop/_settings -H 'Content-Type: application/json' -d '{
  "analysis": {"analyzer": {"names": {"tokenizer": "standard", "filter": ["lowercase", "asciifolding"]}}}
}'
curl -XPOST localhost:9200/shop/_open
```

or all at once, with `PUT shop/_settings?reopen=true`. This is for `analysis.*`, `similarity.*`, `codec` and `store.*`.

- New analyzers can then be used by new fields. If you change one that a field has already, the documents that are there keep their
  old words until they are written again, for example with `POST shop/_update_by_query`.
- If the new settings do not fit the mapping, nothing changes. Of several indices, either all change or none.
- Opening an index reads its [sets of synonyms and files of words](ANALYSIS.md#synonyms-that-change) again, also those that are not
  `updateable`. What cannot be read then stays as it was.
- `number_of_shards`, `mode` and `sort.*` never change.

With `?preserve_existing=true`, settings that an index has already stay as they are.

## Block some things only

```sh
curl -XPUT localhost:9200/logs-2026.11/_block/write
curl -XPUT localhost:9200/logs-2026.11/_settings -H 'Content-Type: application/json' -d '{"index.blocks.write": null}'
```

| `index.blocks.` | Documents can be read | written | The index can be changed | deleted |
| --- | --- | --- | --- | --- |
| `write` | yes | no | yes | yes |
| `read` | no | yes | yes | yes |
| `read_only` | yes | no | no | no |
| `metadata` | yes | yes | no, and not seen either | no |
| `read_only_allow_delete` | yes | no | yes | yes |

What is blocked is answered with `cluster_block_exception` and the status 403, or 429 for `read_only_allow_delete`, which
Elasticsearch sets by itself when a disk is full. Programs such as Filebeat try again after a 429. Pudu never sets it.

When `_block` or `_close` has answered, no write is on its way any more, on any node. After a change of `index.blocks.write` with
`_settings`, one that was sent before can still get in.

Lifecycle policies and data streams leave an index alone that cannot be changed, and `_ilm/explain` says so. Retention in
`pudu.toml` does not delete it either. An index that is only closed gets old like any other, and is deleted.

## Other names

An alias is a name for one or several indices. All changes of one request are made together, so that nobody sees the time between:

```sh
curl -XPOST localhost:9200/_aliases -H 'Content-Type: application/json' -d '{"actions": [
  {"remove": {"index": "shop-1", "alias": "shop"}},
  {"add": {"index": "shop-2", "alias": "shop"}}
]}'
```

- If one of several aliases to remove does not exist, the others are changed, and the answer has `"errors": true` and says for each
  action what became of it. With `"must_exist": true`, nothing changes then.
- Aliases are for indices, not for other aliases: `PUT shop/_alias/x` is an error if `shop` is an alias.
- Who writes to an alias of several indices needs one with `"is_write_index": true`.
- A single document can only be read, changed or explained through an alias that stands for one index.

## Which indices a request means

| | |
| --- | --- |
| `logs-1,logs-2` | these. It is an error if one does not exist or is closed |
| `logs-*`, `_all`, `*,-logs-1` | those that fit and are open, without hidden ones (`index.hidden`). Only what follows a pattern can be left out: `logs-1,-logs-2` is an error, because no index has the name `-logs-2` |
| `?ignore_unavailable=true` | leaves out what does not exist or is closed |
| `?allow_no_indices=false` | a pattern that fits nothing is an error |
| `?expand_wildcards=` | what patterns stand for: `open`, `closed`, `hidden`, several of them with commas, or `all`. With `none`, a pattern is only a name that does not exist |

Changes of settings, mappings and aliases, `_cat/indices` and `_recovery` take closed ones as well. `_cluster/state` leaves out what
does not exist, unless it has `?ignore_unavailable=false`.

`DELETE /logs-1,logs-2` deletes both or none. Before version 0.26, it deleted those before the first one that was missing or
blocked, and an index after a `-` was left out without a pattern too.

A name can have a date in it, also where an index is made or deleted: `<logs-{now/d}>`, in a path `%3Clogs-%7Bnow%2Fd%7D%3E`, is
`logs-2027.01.01` on that day.

## Together with

- **[Snapshots](SNAPSHOTS.md):** Closed indices are part of them. An index that is restored takes the place of a closed one with
  its name, and is open.
- **[Security](SECURITY.md#roles):** Closing, opening and blocking need `manage`.
- **[Several clusters](REMOTE.md):** A closed or blocked index of another cluster is like one that does not answer there.
- **[Several nodes](CLUSTER.md#change-it):** All of them need version 0.25. Before that, `_close` is refused, and the older ones know no block
  but `write`. Other blocks that somebody set in an older version, where they did nothing, count from then on.

## Where the answers differ

[bench/diff_closed.py](../bench/diff_closed.py) sends every kind of request about closed and blocked indices to both, for several ways
to name them. Of 9,220 requests, 9,073 have the same answer as with Elasticsearch 8.17: the same status, the same error, the same
indices. The others are all of one of these kinds:

- The error of an `_async_search` is not wrapped in another one. These are 116.
- With `expand_wildcards` and the block `metadata`, `_cat/indices` in Elasticsearch fails although the blocked index was not
  asked for.
- `_delete_by_query` and `_update_by_query` over several indices tell about the first one that is blocked, not about all.
- `_reindex` from a blocked index says that it is blocked. Elasticsearch tells something else first.
- Changes of aliases for a pattern fail if one of the indices cannot be changed. Elasticsearch does not notice it then.

Not compared there: a single document can be read through the name of a data stream with one index. `wait_for_active_shards` changes
nothing, because `_close` and `_open` are answered when they are done.
