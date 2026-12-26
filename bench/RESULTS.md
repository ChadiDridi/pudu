# Benchmark

2026-12-25, Pudu 0.1.0 and Elasticsearch 9.2.3, on a laptop with 12 CPU threads, 31 GB of memory
and an NVMe disk.

## Setup

- The data is one million events from `gen.py bulk`: a message of random words, status, path,
  address, duration, user agent. 419 MB of JSON.
- Default settings and dynamic mappings for both. For Elasticsearch: single node, security off, and
  the two checks off that stop writes and merges on a nearly full disk (the disk of the test machine
  was). It chose a heap of half the container's memory.
- One server runs at a time, in a container with 4 CPUs and 4 GB. The client runs outside of it.
- Loading: 4 connections, 5,000 documents per request. The time includes making everything
  searchable. Each request is synced to disk by both.
- Searching: one connection, median of 30 runs after 15 to warm up, without Elasticsearch's request
  cache. Then 240 mixed searches from 8 connections.
- Memory is what the process holds itself (`anon` of the control group), without the file cache.
- The table shows the second run in the same process. For Elasticsearch this matters: its first run
  after starting loaded only 25,500 documents per second.

## Results

|                                 | Elasticsearch |     Pudu |
| ------------------------------- | ------------: | -------: |
| Documents per second            |        58,552 |   78,100 |
| CPU time for loading            |        64.4 s |   27.3 s |
| Memory while loading, at most   |      2,783 MB |   153 MB |
| Memory 10 s after the searches  |      2,809 MB |    47 MB |
| Disk after loading              |      318.6 MB | 162.1 MB |
| Disk after `_forcemerge`        |      275.5 MB | 160.5 MB |
| Searches per second, 8 clients  |            91 |      398 |
| CPU time for all single searches|        15.0 s |    5.6 s |

| Search, milliseconds                    | Elasticsearch | Pudu |
| --------------------------------------- | ------------: | ---: |
| Newest 50                               |          19.6 |  9.9 |
| Newest 50 with a term                   |           7.4 |  1.8 |
| Two words, best 10                      |           4.9 |  3.3 |
| Phrase                                  |           6.4 |  6.4 |
| One rare word                           |           3.2 |  0.4 |
| Wildcard                                |           3.0 |  3.0 |
| Histogram over time                     |          14.4 |  6.8 |
| Histogram split by level                |          20.1 |  8.1 |
| Top 10 of 3,000 paths                   |          15.1 |  5.7 |
| Average and 95th percentile by host     |          20.7 |  5.0 |
| Unique visitors                         |           7.3 |  3.3 |

### A small machine

200,000 documents, 1 CPU, first run after starting. Pudu had 128 MB, Elasticsearch 1 GB.

|                                 | Elasticsearch |    Pudu |
| ------------------------------- | ------------: | ------: |
| Ready after starting            |          29 s |  < 1 s  |
| Documents per second            |         6,973 |  27,343 |
| Memory while loading, at most   |        980 MB |   63 MB |
| Disk after loading              |       73.9 MB | 33.0 MB |
| Searches per second, 8 clients  |            47 |     510 |

Loading three million documents into the 128 MB container (with 4 CPUs) stayed below 80 MB.

## Version 0.2

Version 0.2 adds clusters, alerts, scripts, nested and geo fields, vectors and what Kibana needs. To
see what that costs those who do not use it, both versions ran at the same time on the same machine,
bound to the same 4 CPUs. Each got the million documents, merged them into one segment, and then
answered the same searches in turn: median of 50. The laptop was on battery, so only compare the
columns with each other, not with the tables above.

|                                    |    0.1 |    0.2 |
| ---------------------------------- | -----: | -----: |
| Documents per second               | 74,864 | 71,291 |
| CPU time for loading               | 27.2 s | 27.8 s |
| Newest 50, ms                      |    7.0 |    7.2 |
| Newest 50 with a term, ms          |    1.5 |    1.6 |
| Two words, best 10, ms             |    4.7 |    4.9 |
| Phrase, ms                         |    9.6 |    9.6 |
| One rare word, ms                  |    0.4 |    0.4 |
| Wildcard, ms                       |    1.2 |    1.3 |
| Histogram over time, ms            |    7.1 |    6.7 |
| Histogram split by level, ms       |   15.6 |   13.0 |
| Top 10 of 3,000 paths, ms          |    5.8 |    5.9 |
| Average and 95th percentile by host, ms | 9.9 | 10.3 |
| Unique visitors, ms                |    5.7 |    6.1 |
| Searches per second, 8 clients     |    417 |    424 |
| Memory 12 s after the searches     |  34 MB |  33 MB |
| Size of the program                |  11 MB |  21 MB |

The program itself has doubled in size.

## Version 0.3

Version 0.3 adds divided indices. On one CPU with 300,000 documents, a single server loads as fast as
version 0.2 (47,000 and 48,000 documents per second), needs as much memory and disk, and counts the values
of a field (`terms`) about a fifth faster. For clusters with and without divided indices, see
[docs/CLUSTER.md](../docs/CLUSTER.md#divide-the-indices); the numbers come from
[cluster_speed.py](cluster_speed.py). There is no comparison with a cluster of Elasticsearch.

## What this does not show

- The data is synthetic, fits into memory, and one laptop is one sample. Differences of a few
  milliseconds are noise.
- Elasticsearch does more per document: version numbers, sequence numbers for replication, a
  `.keyword` field for messages. It is also built to spread over many machines, where it goes on
  long after Pudu has reached the limits of one.
- Elasticsearch's memory is mostly the heap it reserves. It can be told to use less, at the cost of
  speed.

## Run it

Needs Docker and Python 3. Set `PUDU` to a release binary if it is not in `target/release`.

```sh
cargo build --release
bench/gen.py bulk 1000000 > /tmp/docs.ndjson
bench/servers.sh up                      # CPUS=1 MEMORY=1g to change the limits
docker stop pudu-bench-pudu
bench/run.py elasticsearch http://127.0.0.1:9201 /tmp/docs.ndjson pudu-bench-es
docker stop pudu-bench-es && docker start pudu-bench-pudu
bench/run.py pudu http://127.0.0.1:9202 /tmp/docs.ndjson pudu-bench-pudu
bench/servers.sh down
```
