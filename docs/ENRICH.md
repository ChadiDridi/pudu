# Enrich: adding what is known elsewhere

A log line has the address of a machine, and another index knows whose machine that is. An enrich policy brings the
two together, for documents as they come in or for the rows of a query. All of it works as in Elasticsearch 8.17.

## Policies

First say where to look, by which field, and what is wanted:

```sh
curl -XPUT localhost:9200/_enrich/policy/machines -H 'Content-Type: application/json' -d '{
  "match": {"indices": "inventory", "match_field": "ip", "enrich_fields": ["owner", "room"]}
}'
curl -XPUT localhost:9200/_enrich/policy/machines/_execute
```

The second request copies the fields of all documents into a hidden index `.enrich-machines-<time>`. **What changes in
the first index after that is not known until the policy is executed again**, for example every night by cron.
The new copy takes the place of the old one at once, and nothing stops in between.

| | |
| --- | --- |
| `match` | finds documents that have the same value. Values are compared as they are written, so `30` and `"30"` are the same, and `30` and `30.0` are not |
| `range` | finds documents whose range has the value in it. The field has to be a `date_range`, `ip_range` or a range of numbers |
| `geo_match` | finds documents with a [shape](SHAPES.md#which-area-is-this-in) that the value touches, or with `shape_relation` those that are `within`, `contains` or `disjoint` |
| `query` | next to `match_field`: copies only the documents that match |

A policy cannot be changed, only deleted and made again, and not deleted as long as a pipeline uses it.
`GET /_enrich/policy` shows all of them, `GET /_enrich/_stats` what is being executed and how often something was
looked up. `_execute?wait_for_completion=false` returns a task.

## In an ingest pipeline

```sh
curl -XPUT localhost:9200/_ingest/pipeline/owners -H 'Content-Type: application/json' -d '{
  "processors": [{"enrich": {"policy_name": "machines", "field": "host.ip", "target_field": "machine"}}]
}'
```

A document with `host.ip` now gets a field `machine` with `ip`, `owner` and `room`. If nothing is found it stays as it
is. With `max_matches` above 1 (at most 128), `machine` is a list. `override: false` leaves alone what is there already,
`ignore_missing` passes over documents without the field, and both names can be templates such as `{{kind}}.ip`.

A copy of up to 4 MB is kept in memory while it is used. Of a larger one, only what was looked up lately is: up to 1,000
values or 4 MB for each policy.

## In a query

```
FROM logs-* | ENRICH machines ON host.ip WITH owner | STATS errors = COUNT(*) BY owner
```

Without `ON` the column has the name of the `match_field`, without `WITH` all fields come along, and `WITH who = owner`
gives them another name. New columns replace old ones of the same name. What several documents say comes together
in one row as a list, unlike with `LOOKUP JOIN`. The copy is read into memory for each such query, so it may have at most
1,000,000 documents.

## Speed

With a policy about 50,000 or 300,000 addresses, Elasticsearch 8.17.4 and Pudu on the same machine:

| | Elasticsearch | Pudu |
| --- | ---: | ---: |
| Execute the policy | 1.2 s, 4.9 s | 0.2 s, 1.8 s |
| Write 40,000 documents without a pipeline | 1.3 s | 0.5 s |
| Write them with `enrich` | 2.4 s, 2.6 s | 0.7 s, 1.5 s |
| `FROM` 100,000 rows, `ENRICH`, `STATS … BY` | 650 ms, 610 ms | 80 ms, 290 ms |
| `SORT`, `LIMIT 10`, then `ENRICH` | 6 ms, 9 ms | 40 ms, 285 ms |

The last line is the price of reading all of the copy even if only a few rows need it.

## Who may do it

| | |
| --- | --- |
| Make, execute and delete policies | `manage_enrich` or `manage`, and `read` and `view_index_metadata` on the indices |
| See policies, use `ENRICH` in ES\|QL | `monitor_enrich`, which the roles `read` and `viewer` have |
| Write through a pipeline with `enrich` | the rights to write, nothing else |

The role `enrich_user` is there for the first line; it still needs a role for the indices.

**A copy knows no document filters.** Who only sees some documents of an index can therefore not make or execute a
policy about it. But whoever may use `ENRICH` sees what others had copied, and whoever may write through a pipeline and
read the result can look things up with it. Do not copy fields that are not for everybody. The indices `.enrich-*`
themselves are only open to roles that name them: `*` in a role does not mean them.

## Several nodes

All nodes have a whole copy, also if [indices are divided](CLUSTER.md#divide-the-indices), so that nothing is asked over
the network. Policies need all nodes of a cluster to have version 0.13, and those of the type
`geo_match` version 0.19. As long as one is older, they are refused.

[Snapshots](SNAPSHOTS.md) with the global state contain the policies, and the copies if they are among the indices
(`"indices": "*,.enrich-*"`). Without them, execute the policies again after restoring.

## Where the answers differ

| | Elasticsearch | Pudu |
| --- | --- | --- |
| A `match_field` that is missing or has different types, or an `enrich_field` below `nested` | is noticed when the policy is executed, with the status 500 | is noticed when the policy is made if the index is there, with the status 400 |
| An alias or an object as `match_field` | is accepted, and nothing is ever found | an error |
| `scaled_float` in `enrich_fields` | cannot be executed | works |
| A list with `null` in it as the value to look for | an error | `null` is passed over |
| `ENRICH … ON` with a list of texts in ES\|QL | finds nothing | finds what any of them finds |
| `ENRICH` with a range of another type than the column | the status 500 | the status 400 |
