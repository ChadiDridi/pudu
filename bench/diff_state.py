#!/usr/bin/env python3
"""Asks Elasticsearch and Pudu what there is and where, and compares the answers.

    diff_state.py http://127.0.0.1:19420 http://127.0.0.1:19430 [-v] [only requests with these words]

Both get the same indices: open, empty, closed, hidden and blocked ones, with aliases, and a data stream. Then come requests
to `_cluster/state`, `_cluster/stats`, `_segments`, `_recovery` and `_cat/recovery` with many ways to name these indices. What cannot
be the same (ids, times, sizes, names of segments, other indices) is left out. For statistics, every key that Pudu tells has
to be one of Elasticsearch, with a value of the same type. With -v all answers are shown.
"""
import itertools
import json
import sys
from concurrent.futures import ThreadPoolExecutor

from compare import call

MORE = "; for more information, see "

args = [a for a in sys.argv[1:] if not a.startswith("-")]
es, pudu, only, loud = args[0], args[1], args[2:], "-v" in sys.argv
P = "sta"
ONE = {"number_of_shards": 1, "number_of_replicas": 0}
BLOCKS = ["write", "read", "read_only", "read_only_allow_delete", "metadata"]
# Names, metrics and parameters. `+` stands for the prefix.
NAMES = ["+_a", "+_a,+_b", "+_*", "+_c", "+_h", ".+_*", "+_all", "+_ds", "+_nope", "+_a,+_nope", "+_nope*", "+_a,-+_a", "+_*,-+_a", "-+_a", "+_c,+_a",
         "+_read", "+_read_only", "+_metadata", "+_metadata,+_a", "+_closed_read_only", "*+_a", "_nope", "+_b*", "+_A"]
WAYS = ["", *(f"expand_wildcards={w}" for w in ("all", "closed", "open", "none", "open,closed", "hidden", "open,hidden", "wrong")),
        "ignore_unavailable=true", "ignore_unavailable=false", "allow_no_indices=false", "allow_no_indices=true",
        "ignore_unavailable=false&allow_no_indices=false", "ignore_unavailable=true&allow_no_indices=false", "expand_wildcards=closed&ignore_unavailable=true",
        "flat_settings=true", "local=true"]
METRICS = ["_all", "metadata", "routing_table", "routing_nodes", "blocks", "version", "nodes", "master_node", "metadata,routing_table", "nope", "nope,version", "metadata,_all"]


def drop(u):
    for p in (f"{P}_", f".{P}_"):
        send(u, "DELETE", f"/_data_stream/{p}ds")
        l = [i["name"] for i in send(u, "GET", f"/_resolve/index/{p}*?expand_wildcards=all")[1]["indices"]]
        for n in l:
            for b in ("metadata", "read_only"):
                send(u, "PUT", f"/{n}/_settings", {f"index.blocks.{b}": None})
            send(u, "DELETE", f"/{n}")
    send(u, "DELETE", f"/_index_template/{P}_t")


def send(u, m, path, body=None):
    return call(u, m, path, body)


def make(u):
    drop(u)

    def one(name, more={}, closed=False, blocks=(), docs=0):
        b = {"settings": {**ONE, **more.get("settings", {})}, **{k: v for k, v in more.items() if k != "settings"}}
        r = send(u, "PUT", f"/{name}", b)
        assert r[0] == 200, (name, r)
        for n in range(docs):
            send(u, "PUT", f"/{name}/_doc/{n}?refresh=true", {"n": n})
        if closed:
            assert send(u, "POST", f"/{name}/_close")[0] == 200
        for b in blocks:
            r = send(u, "PUT", f"/{name}/_settings", {f"index.blocks.{b}": True})
            assert r[0] == 200, (name, b, r)

    words = {"analysis": {"analyzer": {"my": {"type": "custom", "tokenizer": "standard", "filter": ["lowercase"]}}}, "refresh_interval": "30s"}
    fields = {"dynamic": "strict", "properties": {"n": {"type": "long"}, "t": {"type": "text", "analyzer": "my", "fields": {"k": {"type": "keyword"}}}, "o": {"properties": {"d": {"type": "date"}}}}}
    one(f"{P}_a", {"settings": words, "mappings": fields, "aliases": {f"{P}_all": {}, f"{P}_one": {}}}, docs=3)
    one(f"{P}_b", {"aliases": {f"{P}_all": {}}})
    one(f"{P}_b2")
    one(f"{P}_c", {"aliases": {f"{P}_all": {}}}, closed=True, docs=1)
    one(f"{P}_h", {"settings": {"hidden": True}}, docs=2)
    one(f".{P}_hc", {"settings": {"hidden": True}}, closed=True)
    for b in BLOCKS:
        one(f"{P}_{b}", blocks=[b], docs=1)
        one(f"{P}_closed_{b}", closed=True, blocks=[b])
    one(f"{P}_two", blocks=["write", "read"])
    r = send(u, "PUT", f"/_index_template/{P}_t", {"index_patterns": [f"{P}_ds"], "data_stream": {}, "priority": 500, "template": {"settings": ONE}})
    assert r[0] == 200, r
    for n in range(2):
        r = send(u, "POST", f"/{P}_ds/_doc?refresh=true", {"@timestamp": "2026-01-01T00:00:00Z", "n": n})
        assert r[0] == 201, r
    send(u, "POST", f"/{P}_ds/_rollover")


def mine(n):
    return f"{P}_" in n


def plain(n):
    """The name of an index behind a data stream has the day in it."""
    return n if "ds-" not in n else n.split("-")[0] + n[-7:]


def error(v):
    if isinstance(v, dict) and "error" in v:
        e = v["error"]
        return e if isinstance(e, str) else {k: e.get(k) for k in ("type", "reason", "index", "resource.id")}


def settings(s):
    s = json.loads(json.dumps(s))
    for k in list(s):
        if k.startswith("index."):
            if any(w in k for w in ("uuid", "creation_date", "version.created", "routing.allocation")):
                del s[k]
            elif k == "index.provided_name":
                s[k] = plain(s[k].strip("<>"))
    i = s.get("index", {})
    for k in ("uuid", "creation_date", "version", "routing"):
        i.pop(k, None)
    if "provided_name" in i:
        i["provided_name"] = plain(i["provided_name"].strip("<>"))
    return s


def index(i):
    v = {k: i.get(k) for k in ("state", "system", "routing_num_shards")}
    i["mappings"].get("_doc", {}).pop("_data_stream_timestamp", None)
    return {**v, "aliases": sorted(i["aliases"]), "settings": settings(i["settings"]), "mappings": i["mappings"], "terms": list(i["primary_terms"]), "sync": list(i["in_sync_allocations"])}


def copy(c):
    return [c["state"], c["primary"], c["shard"], plain(c["index"]), c["relocating_node"], sorted(c)]


def state(v):
    """What is the same in the state of two clusters."""
    out = {"keys": sorted(k for k in v if not k.startswith("nodes_") and k != "health")}
    if "blocks" in v:
        for l in v["blocks"].get("indices", {}).values():
            for b in l.values():
                b["description"] = b["description"].split(MORE)[0]
        out["blocks"] = {plain(k): b for k, b in v["blocks"].get("indices", {}).items() if mine(k)}
    if "metadata" in v:
        m = v["metadata"]
        out["indices"] = {plain(k): index(i) for k, i in m["indices"].items() if mine(k)}
        few = ("cluster_coordination", "cluster_uuid", "cluster_uuid_committed", "data_stream", "index-graveyard", "index_template", "indices", "templates", "ingest", "component_template", "index_lifecycle")
        out["metadata"] = sorted(k for k in few if k in m)
        out["committed"] = m["cluster_uuid_committed"]
        out["streams"] = {k: [sorted(d), len(d["indices"]), d["generation"]] for k, d in m.get("data_stream", {}).get("data_stream", {}).items() if mine(k)}
    if "routing_table" in v:
        out["routing_table"] = {plain(k): {n: [copy(c) for c in l] for n, l in t["shards"].items()} for k, t in v["routing_table"]["indices"].items() if mine(k)}
    if "routing_nodes" in v:
        r = v["routing_nodes"]
        out["routing_nodes"] = [sorted((copy(c) for c in l if mine(c["index"])), key=str) for l in [r["unassigned"], *(r["nodes"].values() or [[]])]]
    if "nodes" in v:
        out["nodes"] = [sorted(n) for n in v["nodes"].values()]
        out["master"] = v.get("master_node", "") in ["", *v["nodes"]]
    return out


def segments(v):
    def one(c):
        l = list(c["segments"].values())
        r = {k: c["routing"][k] for k in ("state", "primary")}
        return [r, sum(s["num_docs"] for s in l), sorted({k for s in l for k in s} - {"attributes"}), c["num_search_segments"] == len(l)]
    return {"shards": sorted(v["_shards"]), "indices": {plain(k): {n: [one(c) for c in l] for n, l in i["shards"].items()} for k, i in v["indices"].items() if mine(k)}}


def recovery(v):
    def keys(c):
        return {k: keys(x) if isinstance(x, dict) and k not in ("source", "target") else type(x).__name__ if k != "percent" else 0 for k, x in c.items()}

    def one(c):
        # Closing an index opens it again there.
        return [c["id"], c["stage"], c["primary"], sorted(c["target"]), keys(c)]
    return {plain(k): [one(c) for c in i["shards"]] for k, i in v.items() if mine(k)}


def kinds(a, b, at=""):
    """What Pudu tells in another way, or what Elasticsearch does not tell."""
    if isinstance(b, dict) and isinstance(a, dict):
        for k, x in b.items():
            if k not in a:
                if k not in ("pudu_versions", "http"):
                    yield f"{at}.{k} is new"
            else:
                yield from kinds(a[k], x, f"{at}.{k}")
    elif isinstance(a, list) and isinstance(b, list):
        if a and b:
            yield from kinds(a[0], b[0], f"{at}[]")
    elif type(a) is not type(b) and not (type(a) in (int, float) and type(b) in (int, float)):
        yield f"{at}: {a!r} {b!r}"


SHAPES = {"state": state, "segments": segments, "recovery": recovery}
# Differences that are fine, by a word of the request and by what Elasticsearch says.
FINE = [(f"{m} /", "", "another error for a wrong method") for m in ("PUT", "POST", "DELETE")]


def requests():
    for m in METRICS:
        yield "state", f"/_cluster/state/{m}"
    yield "state", "/_cluster/state"
    for m, n, w in itertools.product(METRICS[:5], NAMES + ["_all", "*", ""], WAYS):
        if m in ("metadata", "blocks") or (w in WAYS[:3] and n in NAMES[:12]):
            yield "state", f"/_cluster/state/{m}/{n.replace('+', P)}" + (f"?{w}" if w else "")
    for k in ("segments", "recovery"):
        for n, w in itertools.product(NAMES, WAYS[:-2]):
            yield k, f"/{n.replace('+', P)}/_{k}" + (f"?{w}" if w else "")
    for w in ("detailed=true", "active_only=true", "human=true", "detailed=true&human=true"):
        yield "recovery", f"/{P}_a/_recovery?{w}"
    yield "segments", f"/{P}_a/_segments?human=true"
    for m in ("PUT", "POST", "DELETE"):
        for p in ("/_cluster/state", "/_cluster/state/version", "/_cluster/stats", f"/{P}_a/_segments", "/_recovery", "/_segments", f"/{P}_a/_recovery"):
            yield "error", f"{m} {p}"
    for p in ("/_cluster/state/version?wait_for_metadata_version=0", "/_cluster/state/version?wait_for_metadata_version=x", "/_cluster/state/version?wait_for_metadata_version=-3",
              "/_cluster/state/version?wait_for_metadata_version=99999999999999&wait_for_timeout=50ms", "/_cluster/state/version?wait_for_metadata_version=1&wait_for_timeout=7",
              "/_cluster/state/metadata?wait_for_metadata_version=99999999999999&wait_for_timeout=10ms"):
        yield "wait", p
    for n in ("", "/nodes/_all", "/nodes/_local", "/nodes/_master", "/nodes/nope", "/nodes/nope,_local", "/nodes/*", "/nodes/data:true", "/nodes/data:false", "/nodes/ingest:true",
              "/nodes/master:true", "/nodes/master:false", "/nodes/voting_only:true", "/nodes/coordinating_only:true", "/nodes/x:y", "/nodes/_all,data:false", "/nodes/_all,_master:false", "/nodes/data:false,_all", "/nodes/_local,master:false"):
        yield "stats", f"/_cluster/stats{n}"
        yield "stats", f"/_cluster/stats{n}?human=true"


def ask(kind, path):
    m, p = path.split(" ", 1) if " " in path else ("GET", path)
    a, b = send(es, m, p), send(pudu, m, p)
    if kind in ("error", "wait") or a[0] != 200 or b[0] != 200:
        def short(r):
            v = r[1]
            if r[0] == 200 and isinstance(v, dict):
                v = sorted(v)
            e = error(v) or v
            if isinstance(e, dict) and "blocked by" in str(e.get("reason")):
                e["reason"] = sorted(e["reason"].split(";"))
            if r[0] == 400 and isinstance(e, dict) and e["type"] == "index_closed_exception" and "*" in p:
                e["index"] = ""  # It can be any of them.
            return [r[0], e]
        return short(a), short(b)
    if kind == "stats":
        return [], [*([f"{x['_nodes']}" for x in (a[1], b[1]) if a[1]["_nodes"] != b[1]["_nodes"]]), *([] if ("status" in a[1]) == ("status" in b[1]) else ["status"]), *kinds(a[1], b[1])]
    f = SHAPES[kind]
    return f(a[1]), f(b[1])


def split(a, b, at=""):
    """Where two answers are different."""
    if isinstance(a, dict) and isinstance(b, dict):
        for k in {**a, **b}:
            if a.get(k) != b.get(k):
                yield from split(a.get(k), b.get(k), f"{at}.{k}")
    else:
        yield f"{at}: {json.dumps(a)[:300]}  |  {json.dumps(b)[:300]}"


with ThreadPoolExecutor(2) as pool:
    list(pool.map(make, (es, pudu)))
todo = [r for r in requests() if all(w in " ".join(r) for w in only)]
known = bad = 0
with ThreadPoolExecutor(4) as pool:
    for (kind, path), (a, b) in zip(todo, pool.map(lambda r: ask(*r), todo)):
        if loud:
            print(path, json.dumps(a)[:900], json.dumps(b)[:900], sep="\n  ")
        if a != b:
            why = next((w for p, said, w in FINE if p in path and said in json.dumps(a)), None)
            known, bad = known + bool(why), bad + (not why)
            if not why:
                print(path, *list(split(a, b))[:8], sep="\n    ")
for u in (es, pudu):
    drop(u)
print(f"{len(todo)} requests, {bad} different, {known} known")
sys.exit(bad > 0)
