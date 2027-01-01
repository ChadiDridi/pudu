<p align="center"><img src="ui/logo.svg" width="72" alt=""></p>
<h1 align="center">Pudu</h1>
<p align="center">Search, log pipelines and dashboards in one small binary.<br>
Speaks the Elasticsearch API and the Logstash configuration language. No JVM.</p>

![Discover: searching access logs](docs/discover.png)

Elasticsearch, Logstash and Kibana are three servers that together want several gigabytes of
memory before the first log line arrives. Pudu does the everyday part of their work in a single
29 MB program that idles at a few megabytes, so it fits on a Raspberry Pi, a small VPS or next to
the application it watches. A pudu is the smallest deer in the world.

- **Store and search**: the Elasticsearch REST API for indexing, search and aggregations, on top of
  [Tantivy](https://github.com/quickwit-oss/tantivy). Filebeat and the official Python client work
  unmodified.
- **Collect and parse**: runs Logstash `.conf` files inside the server, with grok, dates,
  conditionals, and at-least-once delivery, and sends events on to Kafka, Redis and others.
  [Details](docs/PIPELINES.md).
- **Look**: a web UI with search, histograms, dashboards, a console and index management. Dashboards
  can be [imported from Kibana](docs/KIBANA.md), and Kibana itself can run on Pudu.

> [!IMPORTANT]
> Pudu is young (version 0.27). It covers the parts of the Elastic stack that most small setups use,
> not all of it: see [what is missing](#what-is-missing).

## Quick start

You need Rust 1.89 or later and a C compiler. Pudu is developed and tested on Linux.

```sh
cargo install --git https://github.com/ChadiDridi/pudu
pudu                                   # http://127.0.0.1:9200/_ui/
```

or with Docker:

```sh
docker build -t pudu https://github.com/ChadiDridi/pudu.git
docker run -p 127.0.0.1:9200:9200 -v pudu:/data pudu
```

Send something:

```sh
curl -XPOST localhost:9200/logs/_doc -H 'Content-Type: application/json' \
  -d '{"@timestamp":"2026-01-01T12:00:00Z","level":"error","message":"disk is full"}'
curl 'localhost:9200/logs/_search?q=level:error'
```

Or follow a web server's log with the pipeline in [examples/apache.conf](examples/apache.conf):

```sh
pudu pipeline check examples/apache.conf                               # find mistakes
head -3 access.log | pudu pipeline test examples/apache.conf           # see the events
pudu --pipeline examples/apache.conf                                   # run it
```

![A dashboard, in dark mode](docs/dashboard.png)

## How it compares

One million synthetic log events (419 MB of JSON), default mappings and settings, both servers in
containers limited to 4 CPUs and 4 GB, second run after a warm-up:

|                                    | Elasticsearch 9.2.3 |     Pudu |
| ---------------------------------- | ------------------: | -------: |
| Memory while loading, at most      |            2,783 MB |   153 MB |
| Memory afterwards                  |            2,809 MB |    47 MB |
| Documents per second               |              58,600 |   78,100 |
| CPU time for loading               |                64 s |     27 s |
| Disk                               |              319 MB |   162 MB |
| Searches per second, 8 clients     |                  91 |      398 |

On 1 CPU, Pudu loads 27,000 documents per second in a container of 128 MB, using 63 MB.

These numbers are from version 0.1. Side by side on the same data, 0.2 was about as fast and needed
as much memory. Since 0.10, which keeps the length of every text for the scores, loading takes about 15% longer than
with 0.9, and 400,000 log events need 135 MB at most and 42 MB afterwards instead of 120 and 33 MB. For several nodes, see [there](docs/CLUSTER.md#divide-the-indices).

Single searches took between the same time (phrases) and a tenth (rare words) of what
Elasticsearch needed. The numbers for each query, the method and its limits are in
[bench/RESULTS.md](bench/RESULTS.md); run it yourself with the scripts next to it.

**Are the answers the same?** The scripts in [bench](bench) send the same requests to both and compare
totals, documents, order and every bucket with Elasticsearch 8.17:

| | Requests | The same | Different |
| --- | ---: | ---: | --- |
| Searches, geo, nested, vectors, scripts ([diff.py](bench/diff.py), [diff_types.py](bench/diff_types.py)) | 956 | all | |
| Words of texts: analyzers, scores and highlighting ([diff_analyze.py](bench/diff_analyze.py), [diff_text.py](bench/diff_text.py)) | 39,248 | 38,577 | 671, of which 468 are refused, [explained](docs/ANALYSIS.md#where-the-answers-differ) |
| Options of searches, combined at random ([diff_options.py](bench/diff_options.py)) | 15,900 | 15,893 | 7, [explained](docs/SEARCH.md#where-the-answers-differ) |
| Aggregations ([diff_aggs.py](bench/diff_aggs.py)), also with an index divided over three nodes | 8,951 | 8,744 | 207, [explained](docs/AGGREGATIONS.md#where-the-answers-differ) |
| The words of documents, `_termvectors` ([diff_vectors.py](bench/diff_vectors.py)) | 16,500 | all | what is left out is [listed](docs/ANALYSIS.md#where-the-answers-differ) |
| Sets of synonyms that change, and the searches after each change ([diff_synonyms.py](bench/diff_synonyms.py)) | 18,000 | all | what differs is [listed](docs/ANALYSIS.md#where-the-answers-differ) |
| Names of indices and aliases with a date in them ([diff_names.py](bench/diff_names.py)) | 11,040 | 10,717 | 323, [explained](docs/INDICES.md#where-the-answers-differ) |
| Indices that are closed or blocked, and all ways to name them ([diff_closed.py](bench/diff_closed.py)) | 9,220 | 9,073 | 147, [explained](docs/INDICES.md#where-the-answers-differ) |
| What there is and where: `_cluster/state`, `_cluster/stats`, `_segments`, `_recovery` ([diff_state.py](bench/diff_state.py)) | 1,931 | 1,910 | 21, [explained](docs/MONITORING.md#where-the-answers-differ) |
| How good searches are, `_rank_eval` ([diff_rank.py](bench/diff_rank.py)) | 5,001 | all | what differs is [listed](docs/SEARCH.md#how-good-are-the-hits) |
| Where the time of a search goes, `profile` without the times ([diff_profile.py](bench/diff_profile.py)) | 4,500 | 4,345 | 155, [explained](docs/SEARCH.md#where-the-answers-differ) |
| Dates with nanoseconds in queries, sorting, pages and scripts ([diff_nanos.py](bench/diff_nanos.py)) | 15,300 | all | what differs is [listed](docs/SEARCH.md#dates) |
| ES\|QL and SQL ([diff_table.py](bench/diff_table.py)) | 1,417 | 1,383 | 34, [explained](docs/SQL.md#what-works) |
| Mappings: 751 of them, and what documents and searches make of them ([diff_mapping.py](bench/diff_mapping.py), [diff_values.py](bench/diff_values.py)) | 104,728 | 102,771 | 1,957, [explained](docs/MAPPINGS.md#where-the-answers-differ) |
| Templates, weights, versions, names of fields, shapes, routing, joins, stored queries, and scripts that change documents ([diff_requests.py](bench/diff_requests.py)) | 2,230 | 1,685 | 545, of which 249 only in what an error says, explained for [searches](docs/SEARCH.md#where-the-answers-differ), [shapes](docs/SHAPES.md#where-the-answers-differ), [joins and scripts](docs/JOINS.md#where-the-answers-differ) and [stored queries](docs/PERCOLATE.md#where-the-answers-differ) |

Percentiles of many values and large distinct counts are estimates in both and may differ by a few percent.

## What works

| Area | Supported |
| --- | --- |
| Documents | `_doc`, `_create`, `_update`, `_bulk`, `_mget`, `_delete_by_query`, `_update_by_query`, `_reindex`; versions and optimistic concurrency (`if_seq_no`); [`routing`](docs/JOINS.md#routing) |
| [Search](docs/SEARCH.md) | `_search`, `_msearch`, [templates](docs/SEARCH.md#searches-made-of-templates), `_count`, scroll, point in time, `slice`, `_async_search`, `search_after`, sorting, `fields`, `_source` filters, highlighting, scores as in Elasticsearch, `explain`, [`profile`](docs/SEARCH.md#where-does-the-time-go), `rescore`, `collapse`, `post_filter`, `indices_boost`, named queries, `knn`, [`retriever`](docs/SEARCH.md#several-ways-to-look-for-the-same) with `rrf`, runtime fields; [suggestions](docs/SEARCH.md#did-you-mean-) of words, sentences and `completion` fields; `_explain`, `_validate/query`, `_terms_enum`, [`_rank_eval`](docs/SEARCH.md#how-good-are-the-hits) |
| [Mappings](docs/MAPPINGS.md) | texts, `keyword`, `wildcard`, `constant_keyword`, numbers, dates in any format, booleans, `ip`, ranges, `flattened`, `nested`, `geo_point`, [`geo_shape`](docs/SHAPES.md), `dense_vector`, `sparse_vector`, `rank_feature`, `version`, `completion`, `alias`, [`join`](docs/JOINS.md), [`percolator`](docs/PERCOLATE.md), scripts as fields; `null_value`, `copy_to`, `ignore_malformed` and nearly all other parameters |
| [Text analysis](docs/ANALYSIS.md) | `analyzer`, `search_analyzer` and `normalizer`, 44 analyzers (36 of them for languages) and your own ones of tokenizers, filters, stemmers, stop words and synonyms, also [from files and sets that change](docs/ANALYSIS.md#synonyms-that-change) (`_synonyms`); `search_as_you_type`, `index_prefixes`, `similarity`, `_analyze`, [`_termvectors`, `_mtermvectors`](docs/ANALYSIS.md#the-words-of-a-document) |
| Queries | `match` (with fuzziness), `match_phrase`, `match_phrase_prefix`, `multi_match`, `query_string`, `simple_query_string`, `term`, `terms`, `range` with date math, `exists`, `prefix`, `wildcard`, `regexp`, `fuzzy`, `intervals`, all [`span_` queries](docs/ANALYSIS.md#asking-where-words-are), [`more_like_this`](docs/ANALYSIS.md#asking-with-other-documents), `ids`, `bool`, `constant_score`, `dis_max`, `boosting`, `pinned`, `terms_set`, `nested`, [`has_child`, `has_parent`, `parent_id`](docs/JOINS.md), [`percolate`](docs/PERCOLATE.md), `geo_distance`, `geo_bounding_box`, `geo_grid`, `geo_polygon`, [`geo_shape`](docs/SHAPES.md), `knn`, `script`, `script_score`, `function_score`, `distance_feature`, [`rank_feature`, `sparse_vector`](docs/SEARCH.md#words-and-pages-that-count-more) |
| ES\|QL and SQL | [`_query` and `_sql`](docs/SQL.md) as of 8.17, with `LOOKUP JOIN`, `ENRICH`, parameters, cursors, and tables as text or CSV |
| Aggregations into buckets | `terms`, `multi_terms`, `rare_terms`, `significant_terms`, `significant_text`, `composite`, `date_histogram`, `auto_date_histogram`, `histogram`, `range`, `date_range`, `ip_range`, `geo_distance`, `geohash_grid`, `geotile_grid`, `geohex_grid`, `ip_prefix`, `variable_width_histogram`, `categorize_text`, `filter`, `filters`, `adjacency_matrix`, `missing`, `global`, `nested`, `reverse_nested`, `children`, `parent`, `sampler`, `diversified_sampler`, `random_sampler`; [details](docs/AGGREGATIONS.md) |
| Aggregations into numbers | `avg`, `sum`, `min`, `max`, `stats`, `extended_stats`, `value_count`, `cardinality`, `percentiles`, `percentile_ranks`, `median_absolute_deviation`, `boxplot`, `string_stats`, `matrix_stats`, `t_test`, `rate`, `geo_line`, `weighted_avg`, `geo_bounds`, `geo_centroid`, `top_hits`, `top_metrics`, `scripted_metric` |
| Pipeline aggregations | `derivative`, `cumulative_sum`, `serial_diff`, `moving_fn`, `normalize`, `bucket_script`, `bucket_selector`, `bucket_sort`, and `avg_`, `sum_`, `min_`, `max_`, `stats_`, `extended_stats_` and `percentiles_bucket` |
| Indices | dynamic and explicit mappings, index and component templates, aliases with write indices and filters, [names with a date](docs/INDICES.md#names-with-a-date), [`_close`, `_open`, `_block`](docs/INDICES.md), data streams, rollover, lifecycle policies (ILM), `_field_caps`, `_analyze`, [`_cat`](docs/MONITORING.md), `_stats`, [`_segments`, `_recovery`, `_cluster/state`, `_cluster/stats`](docs/MONITORING.md#what-there-is-and-where) |
| [Ingest pipelines](docs/PIPELINES.md#ingest-pipelines) | `append`, `bytes`, `circle`, `community_id`, `convert`, `csv`, `date`, `date_index_name`, `dissect`, `dot_expander`, `drop`, [`enrich`](docs/ENRICH.md), `fail`, `fingerprint`, `foreach`, `geo_grid`, `geoip`, `grok`, `gsub`, `html_strip`, `ip_location`, `join`, `json`, `kv`, `lowercase`, `network_direction`, `pipeline`, `redact`, `registered_domain`, `remove`, `rename`, `reroute`, `script`, `set`, `sort`, `split`, `terminate`, `trim`, `uppercase`, `uri_parts`, `urldecode`, `user_agent`; `if`, `on_failure`, templates, default and final pipelines, `_simulate` |
| Scripts | [a subset of Painless](docs/SCRIPTS.md) in searches, aggregations, updates and ingest pipelines; stored scripts |
| Logstash inputs | [`beats`, `elasticsearch`, `exec`, `file`, `generator`, `heartbeat`, `http`, `http_poller`, `jdbc` (PostgreSQL, MySQL, MariaDB), `kafka`, `redis`, `s3`, `stdin`, `syslog`, `tcp`, `udp`](docs/PIPELINES.md#inputs); codecs `plain`, `line`, `json`, `json_lines`, `multiline` |
| Logstash filters | `cidr`, `clone`, `csv`, `date`, `dissect`, `drop`, `fingerprint`, `geoip`, `grok`, `json`, `kv`, `mutate`, `prune`, `ruby` ([a subset](docs/PIPELINES.md#ruby)), `split`, `syslog_pri`, `translate`, `truncate`, `urldecode`, `useragent` |
| Logstash outputs | `elasticsearch` (this server or others), `email`, `file`, `http`, `kafka`, `null`, `redis`, `stdout`, `syslog`, `tcp`, `udp` |
| Alerts | [rules on searches](docs/ALERTS.md), messages by webhook, Slack and mail |
| Several nodes | [full copies or divided indices](docs/CLUSTER.md), and others take over when a node fails |
| Several clusters | [one search over all of them](docs/REMOTE.md), as with cross-cluster search |
| Backups | [snapshots](docs/SNAPSHOTS.md) to a directory or S3 (`_snapshot`), by the clock (`_slm`), only what is new is copied |
| Security | HTTPS, client certificates, TLS for inputs and outputs; [users, roles, permissions for indices, documents and fields, API keys, LDAP, single sign-on (OpenID Connect), audit log](docs/SECURITY.md) |
| Web UI | login; search with filters, field statistics and live refresh; dashboards with bars, lines, top lists, tables and single numbers; console; index management; backups; alert rules; users, roles and API keys |
| Kibana | [8.17 runs on Pudu](docs/KIBANA.md); its dashboards can be imported into Pudu's own UI |

Unknown options in searches and mappings are errors, not silently ignored, so that nothing quietly means
something else. The exception are settings of indices.

### What is missing

- For [ES|QL and SQL](docs/SQL.md#what-is-missing): what came after 8.17, and drivers for JDBC and ODBC.
- In searches: queries and retrievers that need a model.
- Machine learning, APM, Fleet and Elastic's security solution.
- Inputs: `gelf`, `jdbc` with other databases, and all that is not in the list above.
- SAML and Kerberos.
- Field types: `shape`, `histogram`, `aggregate_metric_double`, and those of plugins.
- Processors: `attachment`, `inference`, `set_security_user`.
- Text analysis: `hunspell`, plugins such as `icu`, `kuromoji` and `phonetic`, and
  [a few filters](docs/ANALYSIS.md#what-there-is-not).
- Nanoseconds in ES|QL and SQL, where a `date_nanos` has milliseconds.
- Aggregations: `frequent_item_sets`, `time_series`, and a few options, see
  [there](docs/AGGREGATIONS.md#what-is-missing).

### Small differences

- Fields that hold long text by convention (`message`, `stack_trace`, ...) get no `.keyword`
  subfield, which saves a lot of space. Map them explicitly if you need one.
- Vectors are compared one by one, there is no HNSW index. That is exact and needs no memory, but its
  time grows with the number of documents: 50,000 vectors of 384 dimensions take about 25 ms.
  From 384 dimensions on, they are kept with 8 bits per number, and the best candidates are compared
  again with the exact ones.
- Sorted by score, documents that match equally well may come in another order.
- The documents of all answers that are put together at the same time may take a quarter of the memory
  (`storage.search_memory_mb`). A search that needs more is refused with 429 instead of ending the server.
- A search ends when its client hangs up. Elasticsearch does the same. Writes are always done to the end.
- Decimals are kept in 64 bits, totals are always exact, and a value that does not fit the type of
  its field is stored but not indexed instead of rejecting the document. That
  [can be changed](docs/MAPPINGS.md#values-that-do-not-fit).

## Configuration

Pudu reads `pudu.toml` in the current directory, or the file given with `--config`. All settings
with their defaults are in [pudu.example.toml](pudu.example.toml). The most useful ones:

```toml
listen = "0.0.0.0:9200"
data = "/var/lib/pudu"
pipelines = ["/etc/pudu/nginx.conf"]

[[retention]]
pattern = "logs-*"
max_age = "30d"
max_size_mb = 2000

[[auth.users]]
name = "filebeat"
password_hash = "pbkdf2-sha256$..."   # from: pudu hash-password
role = "write"                 # admin, write, read or one of your own

[tls]
cert = "/etc/pudu/server.pem"
key = "/etc/pudu/server.key"
```

Without users, Pudu only listens on this machine. With one, more can be made in the web interface, see
[docs/SECURITY.md](docs/SECURITY.md). Every write is on disk before it is acknowledged;
`storage.durability = "async"` trades that for speed on slow disks such as SD cards.

### Filebeat

```yaml
output.elasticsearch:
  hosts: ["http://127.0.0.1:9200"]
```

Filebeat then writes to a data stream and installs a lifecycle policy that starts a new index every
30 days or 50 GB, but never deletes one. To delete old logs, add a `delete` phase:

```sh
curl -XPUT localhost:9200/_ilm/policy/filebeat -H 'Content-Type: application/json' -d '{"policy":
  {"phases": {"hot": {"actions": {"rollover": {"max_age": "1d", "max_primary_shard_size": "2gb"}}},
              "delete": {"min_age": "14d", "actions": {"delete": {}}}}}}'
```

Policies can roll over, delete, merge (`forcemerge`) and make indices read-only. They leave those alone that somebody has
[blocked](docs/INDICES.md#block-some-things-only). Actions that move
data between kinds of machines do nothing here. A user whose role is `write` cannot install
templates and policies (`manage_index_templates` and `manage_ilm` can). Let an admin run `filebeat setup` once, or use one index per day:

```yaml
output.elasticsearch:
  hosts: ["http://127.0.0.1:9200"]
  index: "filebeat-%{+yyyy.MM.dd}"
setup.ilm.enabled: false
setup.template.enabled: false
```

## How it stays small

- **Columns instead of duplicates.** Numbers and dates are only stored as compressed columns, which
  serve both filters and aggregations. Documents are compressed with Zstandard.
- **Commits on demand.** New documents become searchable when somebody searches, not every second.
  Until then they are safe in a write-ahead log. Nobody watching means fewer, larger segments.
- **Bounded memory.** Queues, request bodies and merges are limited by the memory of the machine or
  container, and freed memory goes back to the system at once.
- **One process.** Pipelines hand events to the index directly, without HTTP or JSON in between.

## Development

```sh
cargo test                       # unit tests, and end-to-end tests over HTTP
cargo clippy --all-targets
bench/servers.sh up              # Elasticsearch and Pudu side by side (Docker)
bench/gen.py bulk 20000 > /tmp/docs.ndjson
bench/diff.py http://127.0.0.1:9201 http://127.0.0.1:9202 /tmp/docs.ndjson
bench/diff_types.py http://127.0.0.1:9201 http://127.0.0.1:9202
bench/diff_text.py http://127.0.0.1:9201 http://127.0.0.1:9202   # also diff_analyze.py, diff_mapping.py ...
bench/crash.py target/release/pudu   # kill -9 while writing: is anything lost?
bench/snapshot_crash.py target/release/pudu  # the same with snapshots
bench/cluster_crash.py target/release/pudu   # the same with a cluster: are all nodes equal?
bench/cluster_speed.py target/release/pudu /tmp/docs.ndjson 3 2   # 3 nodes, 2 copies
```

The UI in [ui/](ui) is plain JavaScript without a build step and is compiled into the binary.

Bug reports are most useful with the request, what Elasticsearch answers and what Pudu answers.

## Alternatives

[Quickwit](https://github.com/quickwit-oss/quickwit) and
[OpenObserve](https://github.com/openobserve/openobserve) are for much larger volumes on object
storage, and [Vector](https://github.com/vectordotdev/vector) is a mature pipeline with its own
language. [ZincSearch](https://github.com/zincsearch/zincsearch), a light search server with part of
the Elasticsearch API, is no longer maintained. Pudu is for running existing Elasticsearch clients and Logstash files on small
machines.

## License

[Apache 2.0](LICENSE). Elasticsearch, Logstash, Kibana, Filebeat and Beats are trademarks of
Elasticsearch B.V. This project is not affiliated with Elastic and contains none of its code.
Where others deserve credit is in [NOTICE](NOTICE).
