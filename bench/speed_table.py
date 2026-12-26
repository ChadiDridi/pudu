#!/usr/bin/env python3
"""Times the same ES|QL and SQL queries on Elasticsearch and on Pudu, one after the other.

    speed_table.py http://127.0.0.1:9201 http://127.0.0.1:9202 index

The index has to be there on both, with the documents that bench/gen.py makes. Shown is the median of ten
runs, in milliseconds, after three that do not count. To compare what it takes to find an answer and not to
remember one, turn off the cache of Elasticsearch: `index.requests.cache.enable: false`.
"""
import json
import statistics
import sys
import time
import urllib.request

es, pudu, index = sys.argv[1:4]
ESQL = [
    "STATS COUNT(*)",
    "STATS COUNT(*) BY level.keyword",
    "STATS AVG(duration_ms), MAX(http.bytes) BY host.name.keyword",
    "WHERE http.status >= 500 | STATS c = COUNT(*) BY http.path.keyword | SORT c DESC | LIMIT 10",
    "STATS COUNT(*) BY BUCKET(@timestamp, 1 hour)",
    "STATS COUNT_DISTINCT(client.ip.keyword)",
    "EVAL kb = http.bytes / 1024.0 | STATS SUM(kb), MEDIAN(duration_ms) BY http.method.keyword",
    "SORT @timestamp DESC | LIMIT 100",
    "WHERE message LIKE \"*timeout*\" | STATS COUNT(*)",
    "DISSECT message \"%{verb} %{path} %{}\" | STATS COUNT(*) BY verb",
]
SQL = [
    "SELECT COUNT(*) FROM {}",
    "SELECT level.keyword, COUNT(*) FROM {} GROUP BY level.keyword",
    "SELECT host.name.keyword, AVG(duration_ms), MAX(http.bytes) FROM {} GROUP BY host.name.keyword",
    "SELECT http.path.keyword, COUNT(*) c FROM {} WHERE http.status >= 500 GROUP BY 1 ORDER BY c DESC LIMIT 10",
    "SELECT COUNT(DISTINCT client.ip.keyword) FROM {}",
    "SELECT * FROM {} ORDER BY \"@timestamp\" DESC LIMIT 100",
    "SELECT COUNT(*) FROM {} WHERE LENGTH(host.name.keyword) = 5",
]


def ask(url, path, q):
    r = urllib.request.Request(f"{url}/{path}", json.dumps({"query": q}).encode(), {"Content-Type": "application/json"})
    t = time.perf_counter()
    with urllib.request.urlopen(r, timeout=60) as f:
        f.read()
    return (time.perf_counter() - t) * 1000


print("| Query | Elasticsearch | Pudu |\n| --- | ---: | ---: |")
for path, l in (("_query", ESQL), ("_sql", SQL)):
    for q in l:
        full = q.format(index) if path == "_sql" else f"FROM {index} | {q}"
        took = []
        for url in (es, pudu):
            for _ in range(3):
                ask(url, path, full)
            took.append(statistics.median(ask(url, path, full) for _ in range(10)))
        shown = q.replace(" FROM {}", "").replace("|", "\\|")
        print(f"| `{shown}` | {took[0]:.1f} | {took[1]:.1f} |")
