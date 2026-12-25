# Several nodes

One node is enough for most of what Pudu is made for, and it is the fastest way to write. Several
nodes are for when a machine may fail without anybody noticing, or when one is not enough to answer
all searches.

**Every node holds all data.** There are no shards: a cluster does not hold more than its smallest
disk, and it does not write faster than one node. What it gives you:

| Nodes | May fail while writes go on | |
| --- | --- | --- |
| 1 | 0 | |
| 2 | 0 | A second copy. If one node is away, the other answers searches but takes no writes. |
| **3** | **1** | What you usually want. The third can be a small machine, but needs as much disk. |
| 5 | 2 | |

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

## Look at it

`GET /_pudu/cluster`, `GET /_cat/nodes?v`, or the page *Manage* of the web UI. `GET /_cluster/health`
is `green` when all nodes are there, `yellow` when some are missing, and `red` when there is no
leader, so nothing can be written.

## When something is wrong

**A node was away.** Start it again. It gets what it missed, from the log or, if that was more than
`log_mb`, as a copy of everything. The copy needs as much free disk space as the data takes.

**A disk is lost.** Start the node with an empty data directory. It copies everything. Do not do this
with several nodes at once: those that are left must be more than half of them.

**A disk is full.** The node stops by itself, because it cannot do what the others did. The others go
on. It has to be started again when there is space, so let systemd or Docker restart it.

**More than half of the nodes are lost for good.** Stop those that are left. On the one with the
highest `applied` in `GET /_pudu/cluster`, delete the directory `cluster` in its data directory, and
delete the whole data directories of the others. Then start all of them.

## Change it

**Another node.** Start the new one with an empty data directory and the new list of nodes. Then
restart the others with the new list, one after the other, and wait for a leader in between. Add or
remove only one node at a time.

**A new version of Pudu.** Restart one node after the other, and wait for `green` in between.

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

This was tested in three ways:

- The decision making alone, in simulated clusters whose messages get lost, repeated and delayed and
  whose nodes crash and lose their disks: tens of thousands of random runs
  ([raft.rs](../src/cluster/raft.rs)).
- Whole nodes in one process ([tests/cluster.rs](../tests/cluster.rs)).
- Separate processes that are killed and frozen at random while they are written to, with a
  comparison of every document on every node at the end
  ([bench/cluster_crash.py](../bench/cluster_crash.py)).

What is not tested: real power cuts, and clusters of more than five nodes.
