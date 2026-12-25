#!/usr/bin/env python3
"""Loads documents into an Elasticsearch-compatible server and times searches.

    run.py <name> <url> <docs.ndjson> <container> [--rounds 30]

Prints one JSON object. Memory comes from the container's cgroup: `anon` is what the
program itself holds, without the page cache that the kernel can drop at any time.
"""
import argparse
import http.client
import json
import statistics
import subprocess
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from urllib.parse import urlparse

p = argparse.ArgumentParser()
p.add_argument("name"), p.add_argument("url"), p.add_argument("docs"), p.add_argument("container")
p.add_argument("--rounds", type=int, default=30)
a = p.parse_args()
u = urlparse(a.url)
local = threading.local()


def call(method, path, body=None):
    c = getattr(local, "c", None)
    if c is None:
        c = local.c = http.client.HTTPConnection(u.hostname, u.port, timeout=90)
    if body is not None and not isinstance(body, bytes):
        body = json.dumps(body).encode()
    c.request(method, path, body, {"Content-Type": "application/json"})
    r = c.getresponse()
    data = r.read()
    if r.status >= 300:
        raise RuntimeError(f"{method} {path}: {r.status} {data[:500]!r}")
    return data


cid = subprocess.check_output(["docker", "inspect", "-f", "{{.Id}}", a.container], text=True).strip()
cg = f"/sys/fs/cgroup/system.slice/docker-{cid}.scope"


def stat(file, key):
    with open(f"{cg}/{file}") as f:
        return next(int(line.split()[1]) for line in f if line.split()[0] == key)


def anon():
    return round(stat("memory.stat", "anon") / 1e6)


def cpu():
    return stat("cpu.stat", "usage_usec") / 1e6


def disk():
    return int(json.loads(call("GET", "/_cat/indices/bench?format=json&bytes=b"))[0]["store.size"])


out = {"name": a.name, "idle_mb": anon()}
try:
    call("DELETE", "/bench")
except RuntimeError:
    pass  # the first run
peak = [0]
done = threading.Event()


def watch():
    while not done.wait(0.1):
        peak[0] = max(peak[0], anon())


threading.Thread(target=watch, daemon=True).start()


def bodies():
    with open(a.docs, "rb") as f:
        buf = []
        for line in f:
            buf += (b'{"index":{}}\n', line)
            if len(buf) == 10000:
                yield b"".join(buf)
                buf = []
        if buf:
            yield b"".join(buf)


def send(b):
    r = call("POST", "/bench/_bulk", b)
    assert b'"errors":false' in r[:200], r[:500]
    return b.count(b"\n") // 2


# Four senders; bodies are read ahead so that the file is not what is measured.
work = list(bodies())
c0, t0 = cpu(), time.time()
with ThreadPoolExecutor(4) as ex:
    docs = sum(ex.map(send, work))
call("POST", "/bench/_refresh")
el = time.time() - t0
del work
out |= {"docs": docs, "ingest_s": round(el, 1), "docs_per_s": round(docs / el), "ingest_cpu_s": round(cpu() - c0, 1), "ingest_peak_mb": peak[0]}

# Merges go on after the last write: wait until the size stays the same.
last = -1
for _ in range(20):
    time.sleep(1)
    if (now := disk()) == last:
        break
    last = now
out["disk_mb"] = round(disk() / 1e6, 1)

last_day = {"range": {"@timestamp": {"gte": "2024-12-31T12:00:00Z", "lt": "2024-12-31T18:00:00Z"}}}
hour = {"date_histogram": {"field": "@timestamp", "fixed_interval": "30m"}}
searches = {
    "newest 50": {"size": 50, "sort": [{"@timestamp": "desc"}]},
    "term, newest 50": {"size": 50, "query": {"term": {"level.keyword": "error"}}, "sort": [{"@timestamp": "desc"}]},
    "words, best 10": {"size": 10, "query": {"match": {"message": "timeout database"}}},
    "phrase": {"size": 10, "query": {"match_phrase": {"message": "cache miss"}}},
    "one rare word": {"size": 10, "query": {"match": {"message": "id=424242"}}},
    "wildcard": {"size": 10, "query": {"wildcard": {"http.path.keyword": "/products/*42*"}}},
    "histogram": {"size": 0, "aggs": {"t": hour}},
    "histogram by level": {"size": 0, "aggs": {"t": {**hour, "aggs": {"l": {"terms": {"field": "level.keyword"}}}}}},
    "top paths": {"size": 0, "aggs": {"p": {"terms": {"field": "http.path.keyword"}}}},
    "stats by host": {"size": 0, "query": last_day, "aggs": {"h": {"terms": {"field": "host.name.keyword"}, "aggs": {
        "avg": {"avg": {"field": "duration_ms"}}, "p": {"percentiles": {"field": "duration_ms", "percents": [95]}}}}}},
    "unique visitors": {"size": 0, "aggs": {"c": {"cardinality": {"field": "client.ip.keyword"}}}},
}
c0 = cpu()
out["search_ms"] = {}
for name, body in searches.items():
    times = []
    for i in range(a.rounds + a.rounds // 2):
        t = time.perf_counter()
        r = call("POST", "/bench/_search?request_cache=false", body)
        if i >= a.rounds // 2:  # the first third only warms up
            times.append((time.perf_counter() - t) * 1000)
    out["search_ms"][name] = round(statistics.median(times), 1)
out["search_cpu_s"] = round(cpu() - c0, 1)

c0, t0, n = cpu(), time.time(), a.rounds * 8
with ThreadPoolExecutor(8) as ex:
    list(ex.map(lambda i: call("POST", "/bench/_search?request_cache=false", list(searches.values())[i % len(searches)]), range(n)))
out["searches_per_s_8_clients"] = round(n / (time.time() - t0))
out["after_searches_mb"] = anon()
time.sleep(10)
out["settled_mb"] = anon()
print(json.dumps(out, indent=1))
call("POST", "/bench/_forcemerge?max_num_segments=1")
time.sleep(2)
call("POST", "/bench/_refresh")
print(json.dumps({"name": a.name, "disk_merged_mb": round(disk() / 1e6, 1)}))
done.set()
