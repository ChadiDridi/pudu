# Searching in other clusters

One search can cover indices of several Pudu servers or clusters. The data stays where it is: each cluster looks
through its own indices, and only hits, sums and counts travel. That suits many small devices that keep their own logs,
and one place from which all of them can be searched.

## Set it up

Say in `pudu.toml` which other clusters there are, on every node that should be asked:

```toml
[remote.berlin]
url = "https://berlin.example.com:9200"     # or a list, with several nodes of that cluster
api_key = "..."                             # or user and password

[remote.oslo]
url = ["https://10.1.0.1:9200", "https://10.1.0.2:9200"]
api_key = "..."
ca = "/etc/pudu/oslo-ca.pem"                # trust only this authority
skip_unavailable = false                    # searches fail if oslo does not answer
```

The API key is one of the other cluster. Make it there, for no more than is needed:

```sh
curl -u admin -XPOST https://berlin.example.com:9200/_security/api_key -H 'Content-Type: application/json' -d '{
  "name": "from-oslo",
  "role_descriptors": {"r": {"indices": [
    {"names": ["logs-*"], "privileges": ["read", "read_cross_cluster", "view_index_metadata"]}
  ]}}
}'
```

`encoded` in the answer is what belongs into `api_key`. Then restart, and look whether it works:

```sh
curl localhost:9200/_remote/info
curl 'localhost:9200/_resolve/cluster/berlin:logs-*'
```

If the other cluster only lets in who has a certificate (`tls.client_ca`), this server shows its own, that of `tls.cert`.

Both sides need Pudu 0.15 or later. What is new only works if both have it: [`profile`](SEARCH.md#where-does-the-time-go) says
nothing about a cluster before 0.23. Clusters of Elasticsearch cannot be asked, and cannot ask Pudu: they talk to each
other in a language of their own. To get data out of Elasticsearch, use the input `elasticsearch`.

## Use it

Write the name of the cluster in front of the index:

```sh
curl 'localhost:9200/logs-*,berlin:logs-*,oslo:logs-*/_search?q=error'
curl 'localhost:9200/*:logs-*/_count'                      # all other clusters
curl 'localhost:9200/logs-*,*:logs-*,-oslo:*/_search'      # all but one
curl localhost:9200/_query -H 'Content-Type: application/json' \
  -d '{"query": "FROM logs-*,*:logs-* METADATA _index | STATS n = COUNT(*) BY _index"}'
```

Hits have the cluster in their `_index`, such as `berlin:logs-web`. Queries for `_index` can use it as well.

This works in `_search` with all it can do (aggregations, sorting, `collapse`, suggestions, `knn`, `inner_hits`, scroll,
point in time), `_msearch`, `_async_search`, `_count`, `_field_caps`, `_terms_enum`, `_resolve/index`,
`_resolve/cluster`, SQL, ES|QL, and as the source of `_reindex`. The answers are the same as if all indices were in one
place, including scores and the exact values of aggregations. In SQL, names with a cluster are written as
`berlin:"logs-web"` or `"berlin:logs-*"`.

Nothing can be written to another cluster, and single documents (`_doc`, `_mget`, `_termvectors`) cannot be read from there. Such
requests are errors.

## When a cluster does not answer

The search goes on without it, and says so:

```json
"_clusters": {
  "total": 2, "successful": 1, "skipped": 1, "running": 0, "partial": 0, "failed": 0,
  "details": {"berlin": {"status": "skipped", "failures": [...]}}
}
```

With `skip_unavailable = false` it fails instead. SQL, ES|QL and `_reindex` always fail, because their answers have no
place to say that something is missing.

The same happens when the indices that are asked for are [closed or blocked](INDICES.md) there.

A cluster that refuses connections is noticed at once. One that is silent holds a search up for at most
`timeout_secs`, five minutes by default. If a client hangs up, the search ends in all clusters.

## Who may do it

Both sides decide:

- **The other cluster** gives what the API key or user in `pudu.toml` may do there. That needs `read` and
  `read_cross_cluster` for the indices. Filters for documents and
  [hidden fields](SECURITY.md#some-fields-only) in its roles count.
- **This cluster** decides who of its own users gets there. Those with all rights may see what the API key can. Others
  need a role with `remote_indices`:

```sh
curl -u admin -XPUT localhost:9200/_security/role/web-everywhere -H 'Content-Type: application/json' -d '{
  "indices": [{"names": ["logs-web"], "privileges": ["read"]}],
  "remote_indices": [{
    "clusters": ["berlin", "o*"], "names": ["logs-web"], "privileges": ["read", "read_cross_cluster"],
    "query": {"term": {"public": true}}, "field_security": {"grant": ["*"], "except": ["client.ip"]}
  }]
}'
```

The other cluster applies these rules itself, before anything leaves it. It has to trust this one to say honestly who
asks, but never gives more than the API key may see. Who can change `pudu.toml` or steal the key can read all that the
key can, so give it only the indices that are meant to be seen.

If nobody has to log in at the other cluster, it answers everybody who reaches it. That is only good for networks where
everybody may read everything.

## Where it differs from Elasticsearch

| | Elasticsearch | Pudu |
| --- | --- | --- |
| Configuration | `PUT /_cluster/settings` with `cluster.remote.*` | `pudu.toml` |
| `ccs_minimize_roundtrips` | chooses between two ways | is accepted, there is one way |
| A cluster is missing in ES\|QL, SQL and `_reindex` | it can be left out without a word | an error |
| `_count` without some cluster | says nothing | has `_clusters` |
| `no*:logs` when no cluster is called so | searches all local indices | finds nothing |
| `berlin:logs/_delete_by_query` and `_update_by_query` | changes the **local** index `logs` | an error |
| Cross-cluster replication | with a licence | does not exist |

## How long it takes

A search over many clusters is as slow as the slowest of them. Most searches need two requests to each cluster, one after
the other, and a third one after a mapping changed. On top of the delay of the network, that took 0.5 to 1.5 ms more than
asking the same server directly, and 3 ms with 500 documents in the answer. The server that asks keeps nothing but the
mappings of the others, and needed 4 MB of memory for that.

## How this was tested

[tests/remote.rs](../tests/remote.rs) has the rights on both sides, clusters that are gone or silent, HTTPS, and questions
that somebody made up. [far.py](../bench/far.py) sends the random searches of the other comparisons through a second
server: 4,600 searches and suggestions, 8,951 aggregations and 1,417 queries in ES|QL and SQL gave the same as when they
were asked directly, except for 13 of the last: there the name of the cluster shows in the answer, or the script changed
the query wrongly. About 180 requests were compared by hand with Elasticsearch 8.17.4. Not tested: more than two clusters at the same time under load, and real
lines between cities.
