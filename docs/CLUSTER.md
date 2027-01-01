# Several nodes

One node is enough for most of what Pudu is made for, and it is the simplest. Several nodes are for
when a machine may fail without anybody noticing, or when one is not enough to answer all searches, to
keep all data, or to write it fast enough.

There are two ways to spread the data:

- **Every node has everything.** This is what you get without further settings. It is simple, every
  node can answer every search alone, and nothing is lost as long as one disk is left. But the cluster
  holds no more than its smallest disk, and it does not write faster than one node.
- **[Indices are divided](#divide-the-indices)** into parts, and each part is on as many nodes as you
  say. Every further node then makes the cluster hold more and write faster.

| Nodes | May fail while writes go on | |
| --- | --- | --- |
| 1 | 0 | |
| 2 | 0 | A second copy. If one node is away, the other answers searches but takes no writes. |
| **3** | **1** | What you usually want. |
| 5 | 2 | With divided indices, that takes 4 or 5 copies. With 2 or 3 it is 1. |

## Set it up

Give each node the same configuration, except for its `name`:

```toml
listen = "10.0.0.1:9200"
data = "/var/lib/pudu"

[tls]
cert = "/etc/pudu/server.pem"
key = "/etc/pudu/server.key"

[cluster]
name = "a"                                    # which one this is
secret = "at least 16 characters, the same everywhere"
ca = "/etc/pudu/ca.pem"                       # who signed the certificates of the nodes

[cluster.nodes]
a = "https://10.0.0.1:9200"
b = "https://10.0.0.2:9200"
c = "https://10.0.0.3:9200"
```

Start them in any order. The first time, all of them have to be there. If one already has data, the
cluster begins with that, and the others copy it. If more than one has data, they do not start to
work together: decide which one is right, and delete the data directory of the others.

`[auth]`, `[smtp]`, `[[retention]]` and `storage.dynamic_strings` have to be the same on all nodes.
Nodes use the port that clients use.

> [!WARNING]
> The secret lets nodes do everything. With `http://` addresses it can be read on the way, like the
> data itself, so use that only in a network where nobody else listens.

## Use it

Send any request to any node. Shippers and clients take a list of addresses and go on with the next
when one does not answer:

```yaml
output.elasticsearch:
  hosts: ["https://10.0.0.1:9200", "https://10.0.0.2:9200", "https://10.0.0.3:9200"]
```

- A write is answered when most nodes have it on disk. It is then not lost, whichever node fails.
- Every node finds a write once it is answered, whichever node took it. A node that is not the leader
  asks the leader how far it is before it answers a search, and catches up first. If it is too far
  behind, the leader answers in its place.
- While there is no leader, and on a node that is cut off, searches are answered from what that node
  has, which may be a little old.
- When the leader fails, the others elect another one, which takes 2 to 4 seconds. Requests wait for
  it, for up to 30 seconds.
- An answer with status 503 and `timeout_exception` means that nobody knows whether the write will
  happen. Shippers send it again. Give documents an `_id` if they must not be there twice.
- Scrolls, points in time and asynchronous searches live on the node where they began, and end with
  it. Any node can be asked for them.
- [Pipelines](PIPELINES.md) run on the nodes that have them in their configuration. A pipeline that
  reads files belongs on the node with the files, one that others connect to can be on all of them.
  GeoIP databases have to be on every node that takes documents.
- [Alerts](ALERTS.md), lifecycle policies and retention are the work of the leader. If it fails just
  after sending a message, the next one may send it once more.

## Divide the indices

```toml
[cluster]
copies = 2      # how many nodes have each document
shards = 3      # into how many parts an index is divided at most; by default as many as there are nodes
```

Both have to be the same on all nodes. With three nodes and two copies, each node has two thirds of
the data:

| 300,000 log lines, 1 CPU per node | Documents/s | Searches/s | Disk per node | Memory, at most |
| --- | ---: | ---: | ---: | ---: |
| 1 node                      | 47,000 | 530 | 48 MB | 44 MB |
| 3 nodes, everything on each | 36,000 | 1,050 | 67 MB | 53 MB |
| 3 nodes, `copies = 1`       | 87,000 | 620 | 23 MB | 66 MB |
| 3 nodes, `copies = 2`       | 43,000 | 780 | 52 MB | 95 MB |
| 6 nodes, `copies = 2`       | 77,000 | 820 | 27 MB | 89 MB |

These are averages of two runs of [bench/cluster_speed.py](../bench/cluster_speed.py) with all nodes on one
laptop, so only compare them with each other. The disk includes a log of the last changes, which is
small next to more data.

So divide when the data does not fit on one node, or when you have enough nodes to write faster: with two
copies, that begins with more than three, because every document is written twice. If all of it fits and
you search a lot, let every node have everything. A search of a divided index is work for several nodes.

**How many copies?**

- `copies = 1`: nothing is there twice. While a node is away, its part is missing, and if its disk
  dies, that part is lost.
- `copies = 2` is what you usually want. With three nodes or more, each part gets a third node that
  has no data of it and only keeps the last changes, to decide who is right when the other two cannot
  see each other. One node may fail.
- `copies = 3` still has everything when two disks die at once, but only one node may fail without
  anybody noticing.

What to know:

- **New indices are divided, old ones stay as they are**: whole, on every node. Copy one with
  `_reindex` to divide it. Indices whose names begin with a dot, such as those of Kibana, are always
  whole.
- An index has as many parts as `number_of_shards` says, and at most `cluster.shards`. Filebeat asks for
  1, so each of its indices ends up in one part, and the next one in another. To write one index faster,
  set `setup.template.settings: {index.number_of_shards: 3}` there. `number_of_replicas` changes nothing.
- More parts than nodes only help if nodes will be added: the number of parts of an index never changes,
  and a part is on one node or on another. Each part that is written to needs memory of its own.
- While a node is missing that has the only copy of something, searches answer with what there is, and
  say so in `_shards.failed`, like Elasticsearch. Ask with `allow_partial_search_results=false` to get an
  error instead. New documents without an `_id` go to the parts that are there.
- The part of a document follows from its `_id`, or from its [`routing`](JOINS.md#routing) if it has one. So documents that
  belong together can be kept in one part, and searches for them ask only that.
- A bulk request may be done in part, because its documents go to several groups of nodes. The answer
  says so for every document.
- Every part counts words by itself, so scores differ a little from those of an undivided index, and
  `knn` finds `k` candidates in each part, as in Elasticsearch. Everything else is the same: of the
  620 requests in [bench/](../bench), only the two with `knn` queries find something else than on a single
  server.
- A scroll or point in time ends if a node fails that keeps a part of it.
- A new node, or one less, moves parts by itself, see [below](#change-it).

`GET /_cat/shards?v` shows where the parts are, and [other tables](MONITORING.md) how big they are.

## Look at it

`GET /_pudu/cluster`, `GET /_cat/nodes?v`, or the page *Manage* of the web UI. `GET /_cluster/health`
is `green` when all nodes are there, `yellow` when some are missing, and `red` when there is no
leader, so nothing can be written. With divided indices it is `red` as well when a part has no leader,
and `yellow` while a copy is missing or on its way. Scripts [can wait for it](MONITORING.md#health).

## When something is wrong

**A node was away.** Start it again. It gets what it missed, from the log or, if that was more than
`log_mb`, as a copy of everything. The copy needs as much free disk space as the data takes.

**A disk is lost.** Start the node with an empty data directory, and with the same name. It copies
what it should have. Do not do this with several nodes at once: those that are left must be more than
half of them. With divided indices, wait until the status is `green` before the next one.

**A disk is full.** The node stops by itself, because it cannot do what the others did. The others go
on. It has to be started again when there is space, so let systemd or Docker restart it.

**More than half of the nodes are lost for good.** Stop those that are left. On the one with the
highest `applied` in `GET /_pudu/cluster`, delete the directory `cluster` in its data directory, and
delete the whole data directories of the others. Then start all of them.

**A part of divided indices has lost too many nodes for good.** `GET /_pudu/cluster` shows a group as
`red`, although all machines that still exist are running. It does not go on by itself, because the
missing nodes might know something that the others do not. If they will never come back, say so for each
red group, with the button on the page *Manage* or with

```sh
curl -XPOST 'localhost:9200/_pudu/cluster/groups/2/restart?accept_data_loss=true&without=c'
```

`without` names the nodes that are lost, with commas between several. If another one does not answer, or has not
started completely, nothing happens and the error says which one it is, because it may be the one that
has the data. Otherwise another group takes its place, with the newest data that any running node still has. `data_from` in the
answer says which node that was, or `null` if nothing was left. The indices stay, without what is lost.

## Change it

**Another node.** Start the new one with an empty data directory and the new list of nodes. Then
restart the others with the new list, one after the other, and wait for a leader in between. Add or
remove only one node at a time.

With divided indices, start the new node last. It then gets its share, and the status is `green` when
that is done. Before a node goes, let it give its parts to the others:

```sh
curl -XPUT localhost:9200/_cluster/settings -H 'Content-Type: application/json' \
  -d '{"persistent": {"cluster.routing.allocation.exclude._name": "c"}}'
```

Take it out of the configurations when `GET /_pudu/cluster` does not show it in any group any more and
everything is `green`. With `copies = 1`, its data would be lost otherwise. Then set the same to `null`,
or a new node of that name will not get anything.

**Other copies or parts.** Change `cluster.copies` on all nodes, one after the other. Copies are made or
deleted when all of them have the same settings. More `shards` are for new indices only.

**A new version of Pudu.** Restart one node after the other, and wait for `green` in between. From 0.2 to
0.3, from 0.8 to 0.9 and from 0.9 to 0.10, do not wait for `green`: old and new nodes do not talk to each other, so
the first new one is alone until most of the others are new as well. Give it a moment to start, then go on with the
next one. Writes wait until most nodes are new.

From 0.14 to 0.15: roles that only have `read_cross_cluster` for some indices could read them until now, as with `read`.
From 0.15 on, this only counts for requests from [other clusters](REMOTE.md). While some nodes still have 0.14, searches
over several indices of which one cannot answer are errors, as they were before.

What a new version brings may only work when all nodes have it. With 0.13 that is so for fields of the type `completion`
and for [enrich policies](ENRICH.md): both are refused until every node of the cluster was seen with 0.13. With 0.16 it is
so for `rank_feature`, `rank_features` and `sparse_vector`, and an index that is made before that sorts
[versions](MAPPINGS.md#versions) like texts. With 0.17 it is so for [`join`](JOINS.md) fields and `routing`, and an index
that is made before that stays like [those of older versions](JOINS.md#what-indices-from-before-017-do). With 0.18 it is so
for [`percolator`](PERCOLATE.md) fields and for names with dots below `nested`, with 0.19 for
[`geo_shape`](SHAPES.md) fields, enrich policies about them, and the processors `circle` and `geo_grid`, and with 0.20 for roles that
[hide fields](SECURITY.md#some-fields-only). Do not add an older node after that. With 0.22, `_termvectors` of a divided index
can be an error until all nodes have it, unless it is asked without statistics. With 0.23, [`profile`](SEARCH.md#where-does-the-time-go)
says nothing about what older nodes search. [Sets of synonyms and words in files](ANALYSIS.md#synonyms-that-change) are refused
until all nodes have 0.24. Before all of them have 0.25, [`_close`](INDICES.md) is refused, and older ones know no block but
`index.blocks.write`. Until all of them have 0.27, [names with a date](INDICES.md#names-with-a-date) work as before, a new index keeps
[milliseconds](MAPPINGS.md#dates) of `date_nanos`, and searches should not use [`numeric_type`](SEARCH.md#dates).

Up to 0.16, a node that came back with an empty disk could write what it was asked in the first second as an old version
would. An index that was made like that does not know everything that others do. Copy it with `_reindex` if, for example, it
refuses the type `rank_feature`.

## Settings

```toml
[cluster]
timeout_ms = 2000      # how long nobody may hear from the leader before there is an election
log_mb = 256           # how much of the log is kept for nodes that were away
insecure = false       # accept any certificate
```

A larger `timeout_ms` helps with slow disks, such as SD cards, and networks between cities. If the
server asks for client certificates (`tls.client_ca`), nodes show their own to each other.

## How it works

Every change is an entry in a log, a bulk request or a new template alike. The nodes agree on its
order with the [Raft](https://raft.github.io/) algorithm: one of them leads, adds entries, and
counts an entry as decided when most nodes have it on disk. Each node then carries out the entries
one after the other. Ids, times and random numbers come from the entry, so all nodes end up with the
same documents, down to their `_seq_no`.

The parts of divided indices belong to `cluster.shards` groups of nodes. Each group is such a cluster of
its own, with a leader and a log, and has one part of every index. Names, settings and mappings are still
known to all nodes. The node that gets a request sends each document to the leader of its group, and
asks one node of each group when something is searched. A node that lost its disk does not vote until
it has everything again, so it cannot confirm what it forgot.

This was tested in three ways:

- The decision making alone, in simulated clusters whose messages get lost, repeated and delayed and
  whose nodes crash and lose their disks: tens of thousands of random runs
  ([raft.rs](../src/cluster/raft.rs)).
- Whole nodes in one process ([tests/cluster.rs](../tests/cluster.rs) and
  [tests/shards.rs](../tests/shards.rs)).
- Separate processes that are killed and frozen at random while they are written to, with a
  comparison of every document on every node at the end
  ([bench/cluster_crash.py](../bench/cluster_crash.py)).

What is not tested: real power cuts, crashes in clusters of more than five nodes, and large amounts of
data. The largest divided index so far had 300,000 documents.
