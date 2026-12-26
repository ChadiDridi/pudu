#!/usr/bin/env python3
"""Measures a cluster on one machine: every node gets one CPU of its own.

    cluster_speed.py <pudu binary> <documents.ndjson> [nodes] [copies]

Without a number of copies, every node has everything. The clients use the other CPUs, so the
machine should have clearly more CPUs than there are nodes. bench/gen.py makes the documents.
"""
import http.client, json, os, shutil, statistics, subprocess, sys, tempfile, threading, time

BINARY, DOCS = sys.argv[1:3]
NODES, COPIES = (int(x) for x in (sys.argv[3:] + ["1", "0"][len(sys.argv) - 3:]))
PORT = 19400
DIR = tempfile.mkdtemp(prefix="pudu-speed-", dir=os.environ.get("TMPDIR"))
SEARCHES = {
    "newest 50": {"size": 50, "sort": [{"@timestamp": "desc"}]},
    "text": {"size": 10, "query": {"match": {"message": "error timeout"}}},
    "histogram and terms": {"size": 0, "aggs": {
        "t": {"date_histogram": {"field": "@timestamp", "fixed_interval": "1h"}},
        "l": {"terms": {"field": "level.keyword"}}}},
    "unique": {"size": 0, "aggs": {"c": {"cardinality": {"field": "client.ip.keyword"}}}},
}


def request(conn, method, path, body=None):
    conn.request(method, path, body, {"content-type": "application/json"})
    r = conn.getresponse()
    v = json.loads(r.read())
    assert r.status == 200, v
    return v


def connect(i):
    return http.client.HTTPConnection("127.0.0.1", PORT + i, timeout=120)


def memory(p):
    """What only this process has, in MB."""
    lines = [l.split() for l in open(f"/proc/{p.pid}/smaps_rollup")]
    return sum(int(l[1]) for l in lines if l[0] == "Private_Dirty:") // 1024


def disk(d):
    files = (os.path.join(r, f) for r, _, l in os.walk(d) for f in l)
    return sum(os.path.getsize(f) for f in files) // 10**6


def parallel(n, work):
    l = [threading.Thread(target=work, args=(i,)) for i in range(n)]
    begin = time.time()
    [t.start() for t in l]
    [t.join() for t in l]
    return time.time() - begin


def load(lines):
    bodies = iter([b"".join(b'{"index":{}}\n' + l for l in lines[i:i + 1000]) for i in range(0, len(lines), 1000)])
    lock = threading.Lock()

    def work(i):
        c = connect(i % NODES)
        while True:
            with lock:
                b = next(bodies, None)
            if b is None:
                return
            assert not request(c, "POST", "/logs/_bulk", b)["errors"]

    return len(lines) / parallel(4 * NODES, work)


def search(seconds):
    done, end = [0] * 4 * NODES, time.time() + seconds

    def work(i):
        c, l = connect(i % NODES), [json.dumps(q) for q in SEARCHES.values()]
        while time.time() < end:
            request(c, "POST", "/logs/_search", l[(done[i] + i) % len(l)])
            done[i] += 1

    took = parallel(len(done), work)
    return sum(done) / took


procs = []
try:
    nodes = ", ".join(f'n{i} = "http://127.0.0.1:{PORT + i}"' for i in range(NODES))
    for i in range(NODES):
        with open(f"{DIR}/n{i}.toml", "w") as f:
            f.write(f'listen = "127.0.0.1:{PORT + i}"\ndata = "{DIR}/n{i}"\n')
            if NODES > 1:
                f.write(f'[cluster]\nname = "n{i}"\nsecret = "only for this benchmark"\nnodes = {{ {nodes} }}\n')
                f.write(f"copies = {COPIES}\n" if COPIES else "")
        log = open(f"{DIR}/n{i}.log", "w")
        procs.append(subprocess.Popen(["taskset", "-c", str(i), BINARY, "--config", f"{DIR}/n{i}.toml"], stdout=log, stderr=log))
    for _ in range(300):
        try:
            v = request(connect(0), "GET", "/_cluster/health")
            if v["status"] == "green" and v["number_of_nodes"] == NODES:
                break
        except OSError:
            pass
        time.sleep(0.1)
    time.sleep(3)
    idle = max(map(memory, procs))
    speed = load(open(DOCS, "rb").readlines())
    loaded = max(map(memory, procs))
    c = connect(0)
    request(c, "POST", "/logs/_forcemerge?max_num_segments=1")
    size = 0
    while size != (size := disk(DIR)):
        time.sleep(3)
    took = {}
    for name, q in SEARCHES.items():
        l = []
        for _ in range(30):
            begin = time.time()
            request(c, "POST", "/logs/_search", json.dumps(q))
            l.append((time.time() - begin) * 1000)
        took[name] = round(statistics.median(l), 1)
    print(f"{NODES} nodes, {COPIES or 'full'} copies: {speed:,.0f} documents/s, {search(8):,.0f} searches/s with {4 * NODES} "
          f"clients, {max(disk(f'{DIR}/n{i}') for i in range(NODES))} MB on the fullest disk; memory of the largest node "
          f"{idle} MB idle, {loaded} MB after loading; ms: {took}")
finally:
    [p.kill() for p in procs]
    [p.wait() for p in procs]
    shutil.rmtree(DIR)
