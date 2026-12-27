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
