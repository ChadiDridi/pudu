#!/usr/bin/env python3
"""Kills a server in the middle of writing, again and again, and looks for lost writes.

    crash.py target/release/pudu

"Recovered" may be more than "acked": the last requests were stored, but not yet answered.
"""

import http.client
import json
import random
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time

B = sys.argv[1]
d = tempfile.mkdtemp(prefix="pudu-crash-")
acked = set()
deleted = set()
lock = threading.Lock()
rnd = random.Random(3)


def start():
    p = subprocess.Popen([B, "--data", d, "--listen", "127.0.0.1:19600"], stderr=subprocess.PIPE, text=True)
    for _ in range(200):
        try:
            c = http.client.HTTPConnection("127.0.0.1", 19600, timeout=5)
            c.request("GET", "/")
            c.getresponse().read()
            return p
        except OSError:
            time.sleep(0.05)
    raise SystemExit("no start: " + p.stderr.read())


def req(m, path, b=None):
    c = http.client.HTTPConnection("127.0.0.1", 19600, timeout=30)
    c.request(m, path, b and (b if isinstance(b, str) else json.dumps(b)), {"Content-Type": "application/json"})
    return json.loads(c.getresponse().read())


seq = [0]


def routing(i):
    """Some documents have one."""
    return f"r{i % 7}" if i % 3 == 1 else None


def writer(stop):
    while not stop.is_set():
        with lock:
            n = seq[0]
            seq[0] += 200
        ids = list(range(n, n + 200))
        body = ""
        for i in ids:
            r = f',"routing":"{routing(i)}"' if routing(i) else ""
            body += f'{{"index":{{"_id":"{i}"{r}}}}}\n{{"n":{i},"message":"line {i}"}}\n'
        dels = [i for i in ids if i % 10 == 0]
        body += "".join(f'{{"delete":{{"_id":"{i}"}}}}\n' for i in dels)
        try:
            r = req("POST", "/c/_bulk", body)
        except (OSError, http.client.HTTPException, ValueError):
            return
        assert not r["errors"], r
        with lock:
            acked.update(set(ids) - set(dels))
            deleted.update(dels)


bad = 0
p = start()
for k in range(6):
    stop = threading.Event()
    ts = [threading.Thread(target=writer, args=(stop,)) for _ in range(4)]
    [t.start() for t in ts]
    end = time.time() + rnd.uniform(0.5, 2.5)
    while time.time() < end:
        req("GET", "/c/_count") if k % 2 and acked else None
        time.sleep(0.1)
    p.send_signal(signal.SIGKILL)
    p.wait()
    stop.set()
    [t.join() for t in ts]
    p = start()
    have = set()
    after = None
    while True:
        b = {"size": 10000, "sort": [{"n": "asc"}], "_source": False, "query": {"match_all": {}}}
        if after:
            b["search_after"] = after
        h = req("POST", "/c/_search", b)["hits"]["hits"]
        if not h:
            break
        ids = [int(x["_id"]) for x in h]
        assert len(set(ids)) == len(ids) and not have & set(ids), "duplicate"
        assert all(x.get("_routing") == routing(int(x["_id"])) for x in h), "another routing"
        have.update(ids)
        after = h[-1]["sort"]
    bad += len(acked - have) + len(have & deleted)
    print(
        f"kill {k}: acked {len(acked)}, recovered {len(have)}, lost {len(acked - have)}, undeleted {len(have & deleted)}"
    )
p.terminate()
p.wait()
shutil.rmtree(d)
sys.exit(bad > 0)
