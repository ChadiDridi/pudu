<p align="center"><img src="ui/logo.svg" width="72" alt=""></p>
<h1 align="center">Pudu</h1>
<p align="center">Search, log pipelines and dashboards in one small binary.<br>
Speaks the Elasticsearch API and the Logstash configuration language. No JVM.</p>

![Discover: searching access logs](docs/discover.png)

Elasticsearch, Logstash and Kibana are three servers that together want several gigabytes of
memory before the first log line arrives. Pudu does the everyday part of their work in a single
11 MB program that idles at a few megabytes, so it fits on a Raspberry Pi, a small VPS or next to
the application it watches. A pudu is the smallest deer in the world.

- **Store and search**: the Elasticsearch REST API for indexing, search and aggregations, on top of
  [Tantivy](https://github.com/quickwit-oss/tantivy). Filebeat and the official Python client work
  unmodified.
- **Collect and parse**: runs Logstash `.conf` files inside the server, with grok, dates,
  conditionals, and at-least-once delivery.
- **Look**: a web UI with search, histograms, dashboards, a console and index management.

> [!IMPORTANT]
> Pudu is young (version 0.1) and runs on one node. It covers the parts of the Elastic stack that
> most small setups use, not all of it: see [what is missing](#what-is-missing).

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

Single searches took between the same time (phrases) and a tenth (rare words) of what
Elasticsearch needed. The numbers for each query, the method and its limits are in
[bench/RESULTS.md](bench/RESULTS.md); run it yourself with the scripts next to it.

**Are the answers the same?** [bench/diff.py](bench/diff.py) sends 200 searches and aggregations to
both and compares totals, documents, order and every bucket. All 200 agree. Percentiles and large
distinct counts are estimates in both and may differ by a few percent.

## What works

| Area | Supported |
| --- | --- |
| Documents | `_doc`, `_create`, `_update` (partial documents), `_bulk`, `_mget`, `_delete_by_query`, `_reindex` |
| Search | `_search`, `_msearch`, `_count`, scroll, point in time, `search_after`, sorting, `_source` filters, highlighting |
| Queries | `match` (with fuzziness), `match_phrase`, `match_phrase_prefix`, `multi_match`, `query_string`, `simple_query_string`, `term`, `terms`, `range` with date math, `exists`, `prefix`, `wildcard`, `regexp`, `fuzzy`, `ids`, `bool`, `constant_score`, `dis_max` |
| Aggregations | `terms`, `date_histogram`, `histogram`, `range`, `date_range`, `filter`, `filters`, `missing`, `global`, `avg`, `sum`, `min`, `max`, `stats`, `extended_stats`, `value_count`, `cardinality`, `percentiles`; pipeline: `derivative`, `cumulative_sum`, `avg_bucket`, `sum_bucket`, `min_bucket`, `max_bucket` |
| Indices | dynamic and explicit mappings, index and component templates, aliases, `_field_caps`, `_analyze`, `_cat`, `_stats` |
| Ingest pipelines | `append`, `convert`, `date`, `dissect`, `drop`, `grok`, `gsub`, `join`, `json`, `kv`, `lowercase`, `remove`, `rename`, `set`, `split`, `trim`, `uppercase`; `on_failure` and `_simulate` |
| Logstash inputs | `beats`, `file`, `http`, `syslog`, `tcp`, `udp`, `stdin`, `generator`; codecs `plain`, `line`, `json`, `json_lines`, `multiline` |
| Logstash filters | `cidr`, `clone`, `csv`, `date`, `dissect`, `drop`, `fingerprint`, `grok`, `json`, `kv`, `mutate`, `prune`, `split`, `syslog_pri`, `translate`, `truncate`, `urldecode` |
| Logstash outputs | `elasticsearch` (this server), `file`, `stdout`, `null` |
| Web UI | search with filters, field statistics and live refresh; dashboards with bars, lines, top lists, tables and single numbers; console; index management |

Unknown options are errors, not silently ignored, so a query never quietly means something else.

### What is missing

- **More than one node.** No replicas, no sharding. Back up the data directory.
- **TLS.** Put a reverse proxy such as Caddy in front.
- **Lifecycle policies** are accepted, because Filebeat insists, but not applied. Use
  [retention rules](#configuration).
- **Kibana itself** does not run on Pudu, and its saved dashboards cannot be imported.
- Alerting, `nested` and geo types, scripts, `composite` and `top_hits` aggregations, vector
  search, SQL, optimistic concurrency (`if_seq_no`), named time zones (offsets like `+02:00` work).
- Logstash: `geoip`, `useragent` and `ruby` filters, outputs to other systems, conditions on
  ingest processors.

### Small differences

- Text is split at everything that is not a letter or digit. `10.0.0.1` or `/api/v1` in a full-text
  query searches for its parts as a phrase.
- Fields that hold long text by convention (`message`, `stack_trace`, ...) get no `.keyword`
  subfield, which saves a lot of space. Map them explicitly if you need one.
- Decimals are kept in 64 bits, totals are always exact, and a value that does not fit the type of
  its field is stored but not indexed instead of rejecting the document.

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
role = "write"                 # admin, write or read
```

Without users, Pudu only listens on this machine. Every write is on disk before it is acknowledged;
`storage.durability = "async"` trades that for speed on slow disks such as SD cards.

### Filebeat

```yaml
output.elasticsearch:
  hosts: ["http://127.0.0.1:9200"]
```

To have retention rules delete old logs, write to one index per day instead of a data stream:

```yaml
output.elasticsearch:
  hosts: ["http://127.0.0.1:9200"]
  index: "filebeat-%{+yyyy.MM.dd}"
setup.ilm.enabled: false
setup.template.enabled: false
```

The second form also works with a user whose role is `write`.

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
bench/crash.py target/release/pudu   # kill -9 while writing: is anything lost?
```

The UI in [ui/](ui) is plain JavaScript without a build step and is compiled into the binary.

Bug reports are most useful with the request, what Elasticsearch answers and what Pudu answers.

## Alternatives

[Quickwit](https://github.com/quickwit-oss/quickwit) and
[OpenObserve](https://github.com/openobserve/openobserve) are for much larger volumes on object
storage, and [Vector](https://github.com/vectordotdev/vector) is a mature pipeline with its own
language. [ZincSearch](https://github.com/zincsearch/zincsearch), a light search server with part of
the Elasticsearch API, is no longer maintained. Pudu is for running existing Elasticsearch clients and Logstash files on one small
machine.

## License

[Apache 2.0](LICENSE). Elasticsearch, Logstash, Kibana, Filebeat and Beats are trademarks of
Elasticsearch B.V. This project is not affiliated with Elastic and contains none of its code.
