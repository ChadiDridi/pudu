#!/usr/bin/env python3
"""Kills and freezes the nodes of a cluster at random while it is written to, then checks that
every acknowledged document is there exactly once and that all nodes hold the same.

Usage: cluster_crash.py <pudu binary> [seconds] [nodes] [seed] [copies]

With a number of copies, indices are divided. A node looks into its own parts first, so that all
copies are compared here too.
"""
import collections, http.client, json, os, random, shutil, signal, subprocess, sys, tempfile, threading, time

args = dict(enumerate(sys.argv[2:]))
BINARY, SECONDS, NODES = sys.argv[1], int(args.get(0, 40)), int(args.get(1, 3))
SEED = int(args.get(2, time.time()))
COPIES = int(args.get(3, 0))
PORT = 19310 + SEED % 100 * 10
R = random.Random(SEED)
DIR = tempfile.mkdtemp(prefix="pudu-cluster-", dir=os.environ.get("TMPDIR"))
NAMES = [f"n{i}" for i in range(NODES)]


class Node:
    def __init__(self, i):
        self.port, self.data, self.proc = PORT + i, f"{DIR}/{NAMES[i]}", None
        nodes = ", ".join(f'{n} = "http://127.0.0.1:{PORT + j}"' for j, n in enumerate(NAMES))
        self.conf = f"{DIR}/{NAMES[i]}.toml"
        with open(self.conf, "w") as f:
            f.write(f'listen = "127.0.0.1:{self.port}"\ndata = "{self.data}"\n[cluster]\nname = "{NAMES[i]}"\n'
                    f'secret = "for this test only"\ntimeout_ms = 500\nlog_mb = 1\n{f"copies = {COPIES}" if COPIES else ""}\nnodes = {{ {nodes} }}\n')

    def start(self):
        self.log = open(f"{self.conf}.log", "a")
        self.proc = subprocess.Popen([BINARY, "--config", self.conf], stdout=self.log, stderr=self.log)

    def kill(self):
        self.proc.kill()
        self.proc.wait()
        self.proc = None

    def req(self, method, path, body=None, timeout=60):
        c = http.client.HTTPConnection("127.0.0.1", self.port, timeout=timeout)
        try:
            c.request(method, path, body, {"Content-Type": "application/json"})
            r = c.getresponse()
            return r.status, json.loads(r.read() or b"null")
        finally:
            c.close()


nodes = [Node(i) for i in range(NODES)]
acked, unknown, lock, done = set(), set(), threading.Lock(), threading.Event()
count = collections.Counter()


def writer(w):
    r, n = random.Random(SEED + w), 0
    while not done.is_set():
        ids, lines = [], []
        for _ in range(r.randint(1, 60)):
            k = f"{w}-{n}"
            n += 1
            index = f"logs-{r.randint(0, 4)}"
            # Every other one gets its id from the server.
            action = {"_index": index, "_id": k} if n % 2 else {"_index": index}
            routing = f"r{n % 5}" if n % 4 > 1 else None
            if routing:
                action["routing"] = routing
            doc = {"k": k, "text": "x" * r.randint(0, 900), "v": r.random(), "r": routing}
            lines += [json.dumps({"index": action}), json.dumps(doc)]
            ids.append(k)
        path = "/_bulk?refresh=true" if r.random() < 0.05 else "/_bulk"
        try:
            st, v = r.choice(nodes).req("POST", path, "\n".join(lines) + "\n")
            results = [i["index"] for i in v["items"]] if st == 200 else []
            odd = [i for i in results if i["status"] >= 300 and not (COPIES and i["status"] in (429, 503))]
            if odd:
                print("unexpected:", odd[:1])
        except (OSError, http.client.HTTPException):
            results = []
        # Parts of a request can fail when an index is divided.
        there = {k for k, i in zip(ids, results) if i["status"] < 300}
        good = len(there) == len(ids)
        with lock:
            acked.update(there)
            unknown.update(set(ids) - there)
            count["ok" if good else "failed"] += 1
        if not good:
            time.sleep(0.05)


def changer():
    """Changes that are not documents, and deletions."""
    r, n = random.Random(SEED + 99), 0
    while not done.is_set():
        n += 1
        what = r.choice([
            ("PUT", f"/_index_template/t{n % 7}", {"index_patterns": [f"x{n}*"], "priority": n}),
            ("PUT", f"/logs-{r.randint(0, 4)}/_mapping", {"properties": {f"f{n % 50}": {"type": "keyword"}}}),
            ("PUT", f"/logs-{r.randint(0, 4)}/_settings", {"index": {"note": str(n)}}),
            ("PUT", f"/tmp-{n}", {"aliases": {"tmp": {}}}),
            ("DELETE", f"/tmp-{n - r.randint(1, 9)}", None),
            ("POST", "/logs-0/_forcemerge", None),
        ])
        try:
            r.choice(nodes).req(what[0], what[1], json.dumps(what[2]) if what[2] else None)
        except (OSError, http.client.HTTPException):
            pass
        time.sleep(0.05)


def everything(n):
    """All documents of a node with their ids and numbers, and what else there is."""
    out = {}
    st, about = n.req("GET", "/_all?expand_wildcards=all")
    for i in sorted(about):
        n.req("POST", f"/{i}/_refresh" + ("" if COPIES else "?pudu_here"))
        after, l = None, []
        while True:
            q = {"size": 5000, "sort": ["_seq_no", "k.keyword"], "seq_no_primary_term": True, "version": True}
            if after is not None:
                q["search_after"] = after
            path = f"/{i}/_search?allow_partial_search_results=false"
            hits = n.req("POST", path, json.dumps(q))[1]["hits"]["hits"]
            if not hits:
                break
            after = hits[-1]["sort"]
            if any(h.get("_routing") != h["_source"].get("r") for h in hits):
                fail(f"another routing in {i}")
            l += [(h["_id"], h["_seq_no"], h["_version"], json.dumps(h["_source"])) for h in hits]
        out[i] = l
    return {"about": about, "docs": out, "templates": n.req("GET", "/_index_template")[1]}


def fail(m):
    print(f"FAILED: {m}\nseed {SEED}, data and logs in {DIR}", flush=True)
    [n.proc and n.proc.kill() for n in nodes]
    os._exit(1)


def settled():
    l = []
    for n in nodes:
        if n.proc.poll() is not None:
            fail(f"node on port {n.port} ended by itself")
        try:
            l.append(n.req("GET", "/_pudu/cluster?pudu_here", timeout=5)[1])
        except OSError:
            return False
    same = len({(s["applied"], s["commit"], s["leader"]) for s in l}) == 1
    if same and COPIES:
        g = nodes[0].req("GET", "/_pudu/cluster")[1].get("groups") or []
        same = g and all(g["status"] == "green" and all(n["behind"] == 0 for n in g["nodes"]) for g in g)
    return same and l[0]["leader"] and any(s["status"] == "green" for s in l)


def wait(f, what, seconds=60):
    end = time.time() + seconds
    while not f():
        if time.time() > end:
            fail(f"timed out: {what}")
        time.sleep(0.1)


try:
    [n.start() for n in nodes]
    wait(settled, "the first leader", 30)
    threads = [threading.Thread(target=writer, args=(w,)) for w in range(4)] + [threading.Thread(target=changer)]
    [t.start() for t in threads]
    end, kills, freezes, wipes = time.time() + SECONDS, 0, 0, 0
    while time.time() < end:
        time.sleep(R.uniform(0.2, 2.5))
        n = R.choice(nodes)
        what = R.random()
        if what < 0.2:
            n.proc.send_signal(signal.SIGSTOP)
            time.sleep(R.uniform(0.1, 3))
            n.proc.send_signal(signal.SIGCONT)
            freezes += 1
            continue
        n.kill()
        kills += 1
        other = R.choice(nodes)
        # Now and then all of them, as in a power cut.
        both = other is not n and R.random() < 0.25
        if both:
            other.kill()
            kills += 1
        elif COPIES != 1 and R.random() < 0.15 and all(m is n or m.proc for m in nodes):
            # A new disk, if anybody else has what was on it. All others must be there for good first, or too few remember.
            wait(lambda: all(m is n or m.req("GET", "/_pudu/cluster?pudu_here")[1]["leader"] for m in nodes), "others")
            shutil.rmtree(n.data)
            wipes += 1
        time.sleep(R.uniform(0, 2.5))
        n.start()
        if both:
            other.start()
        for m in nodes:
            if m.proc.poll() is not None:
                fail(f"node on port {m.port} ended by itself")
    done.set()
    [t.join() for t in threads]
    wait(settled, "all nodes to be the same", 120)
    all_ = [everything(n) for n in nodes]
    for n, a in zip(nodes[1:], all_[1:]):
        for part in ("about", "templates"):
            if a[part] != all_[0][part]:
                fail(f"{part} is not the same on {n.port}")
        for i, l in all_[0]["docs"].items():
            if a["docs"].get(i) != l:
                other = a["docs"].get(i) or []
                diff = [(x, y) for x, y in zip(l, other) if x != y][:1]
                fail(f"{i} is not the same on {n.port}: {len(l)} and {len(other)} documents, first difference {str(diff)[:400]}")
    seen = collections.Counter(json.loads(d[3])["k"] for l in all_[0]["docs"].values() for d in l)
    twice = [k for k, c in seen.items() if c > 1]
    lost = acked - set(seen)
    if lost or twice:
        fail(f"{len(lost)} acknowledged documents lost ({sorted(lost)[:3]}), {len(twice)} there twice ({twice[:3]})")
    print(f"ok: {len(acked)} documents acknowledged, {len(unknown & set(seen))} of {len(unknown)} others there too, "
          f"{count['ok']} requests done, {count['failed']} failed, {kills} kills, {freezes} freezes, {wipes} new disks, seed {SEED}")
finally:
    done.set()
    [n.proc and n.proc.poll() is None and n.proc.kill() for n in nodes]
shutil.rmtree(DIR)
