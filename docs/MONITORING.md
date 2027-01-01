# How is it doing?

## Tables: `_cat`

`GET /_cat` lists them, and `GET /_cat/indices?help` the columns of one. They are those of Elasticsearch 8.17,
with the same names and short names.

```sh
curl 'localhost:9200/_cat/indices/logs-*?v&h=index,docs.count,store.size&s=store.size:desc'
curl 'localhost:9200/_cat/nodes?format=json&h=name,cpu,heap.percent,disk.avail'
```

| Option | |
| --- | --- |
| `v` | names of the columns |
| `h` | which columns, `*` too |
| `s` | sorted by what, `:desc` behind it for the other way round |
| `bytes`, `time` | one unit for all, for example `bytes=b` |
| `format` | `json` or `yaml` instead of text |

What Pudu shows in them:

- `indices`, `shards`, `segments`, `recovery`, `count`, `aliases`, `templates`, `component_templates`, `nodes`,
  `allocation`, `master`, `health`, `thread_pool`, `tasks`, `repositories`, `snapshots`. The others are empty.
- In `nodes`, `heap.current` is the memory of the process without the files it has mapped, and `heap.max` that of the
  machine, because there is no heap. In a cluster, two more columns say whether a node is there and where.
- In `shards`, an index that is not divided has one part, and each node a copy of it. `group` is the
  [group of nodes](CLUSTER.md) that a part belongs to.
- `recovery` shows [how each copy got its data](#what-there-is-and-where), with `active_only=true` only those that still get some.
- How often something was searched or written is not counted, so columns such as `search.query_total` are missing.
  Asking for them is no error.

## Health

`GET /_cluster/health` is `green` when all is there, `yellow` when a copy is missing, and `red` when something
cannot be read or written. `level=indices` and `level=shards` say more. Scripts can wait for it:

```sh
curl 'localhost:9200/_cluster/health/logs?wait_for_status=yellow&timeout=30s'
```

`wait_for_status`, `wait_for_nodes` (also `>=2`), `wait_for_active_shards` and an index that does not exist yet are
waited for. If the time is up, the answer has the status 408 and `"timed_out": true`.

## Numbers for programs

`GET /_nodes/stats` has processor, memory, disk and documents of all nodes, `GET /_stats` sizes of indices,
`GET /_pudu/node` all about the one that is asked. The first and the last need the right `monitor`.

## What there is, and where

Programs that watch a cluster ask for more than tables:

| Request | |
| --- | --- |
| `GET /_cluster/state` | nodes, indices with their settings, mappings and aliases, what is blocked, where each copy is, templates, pipelines, policies, stored scripts, repositories |
| `GET /_cluster/stats` | sums over all nodes: documents, sizes, how many fields of which type and which analyzers there are, memory, processors and disks |
| `GET /logs/_segments` | the files that each copy of an index is made of, and how many documents are in them |
| `GET /logs/_recovery` | how each copy got its data, when, and how long that took |

```sh
curl 'localhost:9200/_cluster/state/metadata,routing_table/logs-*'
curl 'localhost:9200/_cluster/stats/nodes/_local?human'
curl 'localhost:9200/_cluster/state/version?wait_for_metadata_version=1700&wait_for_timeout=30s'
```

- `_cluster/state` can be asked for some parts only: `version`, `master_node`, `nodes`, `blocks`, `metadata`, `routing_table`,
  `routing_nodes`, and then for some indices. `version` is larger after each change of anything but documents, so a program only
  has to read all of it again when this is another number. In a cluster where every node has everything, documents count as
  well.
- `wait_for_metadata_version` waits until the node that is asked knows that change, and so all that was done before.
- `_cluster/stats/nodes/…` is only about some nodes: names, `_local`, `_master`, or `data:true`.
- In `_recovery`, `type` says where the data comes from: `EMPTY_STORE` is a new index, `EXISTING_STORE` was read from disk when the
  server started, `SNAPSHOT` was restored, and `PEER` is a copy that gets everything from the first one.
- With `?human`, all of these and `_stats` also write sizes and times for people: `"size": "4.7kb"` next to `"size_in_bytes": 4835`.

Who asks for the state or the numbers of the cluster needs the right `monitor` for it, and for `_segments` and `_recovery` that of the index
([there](SECURITY.md#roles)). The state only tells about indices that somebody may use with `monitor` or `view_index_metadata`, and
names of fields need the last one. Pipelines, policies and repositories are only in there for those who may read them. Users, roles and
keys never are.

## Where the answers differ

[bench/diff_state.py](../bench/diff_state.py) sends 1,931 requests about open, closed, hidden and blocked indices and a data stream to both,
with many ways to name them. 1,910 have the same answer as with Elasticsearch 8.17, apart from ids, sizes and times. The other 21 use a
wrong method, and get another error. What is not the same:

- There is no Java here. In `jvm`, `heap_used_in_bytes` is the memory of the processes without the files they have mapped, and `heap_max_in_bytes`
  what they may use, and `versions` is empty.
- Left out are numbers that nobody counts here or that say nothing: how often which query was used, caches, how long scripts are,
  `ingest.processor_stats`, and in the state `nodes_versions`, `nodes_features` and `persistent_tasks`.
- A copy gets the same changes as the first one, and [only after a long absence](CLUSTER.md#when-something-is-wrong) all files at once. Nobody counts
  these, so `recovered_in_bytes` is always 0, and `reused_in_bytes` is what was on disk when the index was opened.
- Nodes before version 0.26 do not know when they opened their indices. For them, the time is the one when the index was made.
