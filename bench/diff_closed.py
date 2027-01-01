#!/usr/bin/env python3
"""Asks Elasticsearch and Pudu for the same things about indices that are closed or blocked, and compares the answers.

    diff_closed.py http://127.0.0.1:19420 http://127.0.0.1:19430 [-v] [-o] [-sFILE] [only requests with these words]

Two indices `a` and `b` have one document each. `a` is closed or has one or two blocks, `b` is as usual. Every kind of request
is sent for several ways to name them. Compared are the status, the error with its reason, and which indices are named in
the answer. With -v all answers are shown, and with -o only Elasticsearch is asked. With -s its answers are
kept in a file, and taken from there if it is there already, because it needs some minutes for them.
"""
import json
import os
import re
import sys
from concurrent.futures import ThreadPoolExecutor

from compare import call

args = [a for a in sys.argv[1:] if not a.startswith("-")]
es, pudu, only = args[0], args[1], args[2:]
loud, alone = "-v" in sys.argv, "-o" in sys.argv
store = next((a[2:] for a in sys.argv[1:] if a.startswith("-s")), None)

BLOCKS = ["write", "read", "read_only", "read_only_allow_delete", "metadata"]
STATES = ["closed", *BLOCKS, "read_only+write", "read+read_only_allow_delete", "closed+read", "closed+read_only", "closed+metadata"]

# Kind, method, path, body. `%T` is how the indices are named. What changes something gets indices of its own.
LINE = "\n".join
BULK = LINE(['{"index":{"_index":"%T","_id":"3"}}', '{"n":1}', '{"delete":{"_index":"%T","_id":"1"}}', '{"update":{"_index":"%T","_id":"1"}}', '{"doc":{"n":5}}', '{"index":{"_index":"P_b","_id":"3"}}', '{"n":1}', ""])
SEE = [
    ("search", "GET", "/%T/_search", None), ("search some", "GET", "/%T/_search?ignore_unavailable=true", None),
    ("count", "GET", "/%T/_count", None), ("msearch", "POST", "/_msearch", '{"index":"%T"}\n{}\n{"index":"P_b"}\n{}\n'),
    ("template", "POST", "/%T/_search/template", {"source": "{}"}), ("async", "POST", "/%T/_async_search?wait_for_completion_timeout=9s", {}),
    ("scroll", "GET", "/%T/_search?scroll=5s", None), ("pit", "POST", "/%T/_pit?keep_alive=5s", None),
    ("caps", "GET", "/%T/_field_caps?fields=n", None), ("validate", "GET", "/%T/_validate/query", None),
    ("terms enum", "POST", "/%T/_terms_enum", {"field": "k"}), ("search shards", "GET", "/%T/_search_shards", None),
    ("get", "GET", "/%T/_doc/1", None), ("head", "HEAD", "/%T/_doc/1", None), ("source", "GET", "/%T/_source/1", None),
    ("mget", "POST", "/_mget", {"docs": [{"_index": "%T", "_id": "1"}, {"_index": "P_b", "_id": "1"}]}), ("mget ids", "POST", "/%T/_mget", {"ids": ["1"]}),
    ("explain", "GET", "/%T/_explain/1", {"query": {"match_all": {}}}), ("vectors", "GET", "/%T/_termvectors/1?fields=t", None),
    ("many vectors", "POST", "/%T/_mtermvectors", {"ids": ["1"], "parameters": {"fields": ["t"]}}), ("analyze", "POST", "/%T/_analyze", {"text": "a"}),
    ("sql", "POST", "/_sql", {"query": 'SELECT n FROM "%T"'}), ("esql", "POST", "/_query", {"query": "FROM %T | LIMIT 9"}),
    ("lookup", "GET", "/P_b/_search", {"query": {"terms": {"n": {"index": "%T", "id": "1", "path": "n"}}}}),
    ("rank eval", "POST", "/%T/_rank_eval", {"requests": [{"id": "q", "request": {"query": {"match_all": {}}}, "ratings": []}], "metric": {"precision": {}}}),
    ("refresh", "POST", "/%T/_refresh", None), ("flush", "POST", "/%T/_flush", None), ("clear cache", "POST", "/%T/_cache/clear", None),
    ("stats", "GET", "/%T/_stats", None), ("segments", "GET", "/%T/_segments", None), ("recovery", "GET", "/%T/_recovery", None),
    ("mapping", "GET", "/%T/_mapping", None), ("field mapping", "GET", "/%T/_mapping/field/n", None),
    ("settings", "GET", "/%T/_settings", None), ("about", "GET", "/%T", None), ("there", "HEAD", "/%T", None),
    ("aliases", "GET", "/%T/_alias", None), ("alias", "GET", "/%T/_alias/P_all", None), ("alias there", "HEAD", "/_alias/P_all", None), ("who has it", "GET", "/_alias/P_all", None),
    ("cat indices", "GET", "/_cat/indices/%T?format=json", None), ("cat shards", "GET", "/_cat/shards/%T?format=json", None),
    ("cat segments", "GET", "/_cat/segments/%T?format=json", None), ("cat count", "GET", "/_cat/count/%T?format=json", None),
    ("cat recovery", "GET", "/_cat/recovery/%T?format=json", None), ("cat aliases", "GET", "/_cat/aliases/P_all?format=json", None),
    ("health", "GET", "/_cluster/health/%T?level=indices", None), ("resolve", "GET", "/_resolve/index/%T", None),
    ("ilm", "GET", "/%T/_ilm/explain", None), ("reload", "POST", "/%T/_reload_search_analyzers", None),
]
CHANGE = [
    ("write", "PUT", "/%T/_doc/2", {"n": 2}), ("write again", "PUT", "/%T/_doc/1", {"n": 2}), ("write any", "POST", "/%T/_doc", {"n": 2}), ("create", "PUT", "/%T/_create/2", {"n": 2}),
    ("delete doc", "DELETE", "/%T/_doc/1", None), ("delete none", "DELETE", "/%T/_doc/7", None), ("update", "POST", "/%T/_update/1", {"doc": {"n": 5}}), ("bulk", "POST", "/_bulk", BULK),
    ("update by query", "POST", "/%T/_update_by_query", None), ("delete by query", "POST", "/%T/_delete_by_query", {"query": {"match_all": {}}}),
    ("reindex from", "POST", "/_reindex", {"source": {"index": "%T"}, "dest": {"index": "P_b"}}), ("reindex to", "POST", "/_reindex", {"source": {"index": "P_b"}, "dest": {"index": "%T"}}),
    ("merge", "POST", "/%T/_forcemerge", None),
    ("put mapping", "PUT", "/%T/_mapping", {"properties": {"z": {"type": "long"}}}), ("put settings", "PUT", "/%T/_settings", {"refresh_interval": "5s"}),
    ("put codec", "PUT", "/%T/_settings", {"codec": "best_compression"}), ("reopen codec", "PUT", "/%T/_settings?reopen=true", {"codec": "best_compression"}),
    ("put analysis", "PUT", "/%T/_settings", {"analysis.analyzer.x.type": "keyword"}), ("put both", "PUT", "/%T/_settings", {"refresh_interval": "5s", "codec": "best_compression"}),
    ("put parts", "PUT", "/%T/_settings", {"number_of_shards": 3}), ("block writes", "PUT", "/%T/_settings", {"index.blocks.write": True}), ("unblock", "PUT", "/%T/_settings", {"index.blocks.write": None}),
    ("block read only", "PUT", "/%T/_settings", {"index.blocks.read_only": True}), ("lift read only", "PUT", "/%T/_settings", {"index.blocks.read_only": None}), ("lift read only text", "PUT", "/%T/_settings", {"index.blocks.read_only": "false"}),
    ("lift metadata", "PUT", "/%T/_settings", {"index.blocks.metadata": False}), ("lift metadata and more", "PUT", "/%T/_settings", {"index.blocks.metadata": False, "refresh_interval": "5s"}),
    ("lift allow delete", "PUT", "/%T/_settings", {"index.blocks.read_only_allow_delete": None}), ("lift all", "PUT", "/%T/_settings", {f"index.blocks.{b}": None for b in BLOCKS}),
    ("lift two", "PUT", "/%T/_settings", {"index.blocks.read_only": None, "index.blocks.metadata": None}), ("lift read", "PUT", "/%T/_settings", {"index.blocks.read": None}), ("block wrong", "PUT", "/%T/_settings", {"index.blocks.write": "maybe"}), ("verified", "PUT", "/%T/_settings", {"index.verified_before_close": False}),
    ("block", "PUT", "/%T/_block/write", None), ("block read", "PUT", "/%T/_block/read", None), ("block ro", "PUT", "/%T/_block/read_only", None), ("block meta", "PUT", "/%T/_block/metadata", None),
    ("block allow delete", "PUT", "/%T/_block/read_only_allow_delete", None), ("block nothing", "PUT", "/%T/_block/nope", None),
    ("put alias", "PUT", "/%T/_alias/P_new", None), ("drop alias", "DELETE", "/%T/_alias/P_all", None),
    ("actions", "POST", "/_aliases", {"actions": [{"add": {"index": "%T", "alias": "P_new"}}]}), ("actions drop", "POST", "/_aliases", {"actions": [{"remove": {"index": "%T", "alias": "P_all"}}]}),
    ("actions delete", "POST", "/_aliases", {"actions": [{"remove_index": {"index": "%T"}}]}),
    ("close", "POST", "/%T/_close", None), ("open", "POST", "/%T/_open", None), ("delete", "DELETE", "/%T", None),
    ("rollover", "POST", "/P_w/_rollover/P_w-000002", None), ("rollover when", "POST", "/P_w/_rollover/P_w-000002", {"conditions": {"max_docs": 1}}), ("rollover not yet", "POST", "/P_w/_rollover/P_w-000002", {"conditions": {"max_docs": 9}}),
    ("make", "PUT", "/P_a", None),
]
NAMES = ["P_a", "P_*", "P_a*", "P_a,P_b", "P_all", "P_one"]
WAYS = ["ignore_unavailable=true", "allow_no_indices=false", *(f"expand_wildcards={w}" for w in ("all", "closed", "open", "none", "open,closed", "hidden"))]


def send(u, m, path, body):
    return call(u, m, path, body.encode() if isinstance(body, str) else body)


def drop(u, p):
    """Deletes all indices whose names begin like that."""
    l = [i["name"] for i in send(u, "GET", f"/_resolve/index/{p}*?expand_wildcards=all", None)[1]["indices"]]
    for n in range(0, len(l), 100):
        some = ",".join(l[n:n + 100])
        for b in ("metadata", "read_only"):
            send(u, "PUT", f"/{some}/_settings", {f"index.blocks.{b}": None})
        send(u, "DELETE", f"/{some}", None)


def make(u, p, state):
    for i in "ab":
        ali = {f"{p}_all": {}, **({f"{p}_one": {}, f"{p}_w": {}} if i == "a" else {})}
        props = {"n": {"type": "long"}, "k": {"type": "keyword"}, "t": {"type": "text"}}
        send(u, "PUT", f"/{p}_{i}", {"settings": {"number_of_shards": 1, "number_of_replicas": 0}, "aliases": ali, "mappings": {"properties": props}})
        send(u, "PUT", f"/{p}_{i}/_doc/1?refresh=true", {"n": 1, "k": "x", "t": "y"})
    for s in sorted(state.split("+"), key=lambda s: s in ("read_only", "metadata")):  # Nothing can be changed after these.
        r = send(u, "POST", f"/{p}_a/_close", None) if s == "closed" else send(u, "PUT", f"/{p}_a/_settings", {f"index.blocks.{s}": True})
        assert r[0] == 200, r


def errors(v):
    """All errors in an answer, with their reasons."""
    if isinstance(v, dict):
        if isinstance(v.get("reason"), str) and "type" in v:
            yield f"{v['type']}: {v['reason']}" + (" " + str(v["index"]) if "index" in v else "") + (f" {v['status']}" if "status" in v else "")
            return
        for k, x in v.items():
            yield from errors(x)
    elif isinstance(v, list):
        for x in v:
            yield from errors(x)


# Blocks and characters in an order that can be another one each time, and where to read more.
ORDER = [
    (re.compile(r"blocked by: \[(.*?)\];"), lambda m: f"blocked by: [{', '.join(sorted(m[1].split(', ')))}];"),
    (re.compile(r"characters \[.*\]"), lambda m: "characters [..]"),
    (re.compile(r"; for more information, see [^\]]*"), lambda m: ""),
]


# Differences that are fine: part of a request, of the state and of the names, and why.
FINE = [
    ("async", "", "", "the error of a search is inside of another one there"),
    ("cat recovery", "", "", "Pudu only tells about what goes on"),
    ("many vectors", "", "P_all", "the same error in other words"),
    ("cat indices", "metadata", "expand_wildcards=", "it asks again for all of them there, however they were named"),
    ("by query", "", "P_", "the parts are changed at the same time there, so there can be more errors"),
    ("reindex from", "read", "P_", "it says something else first"),
    ("alias", "", "P_*", "a block is not seen behind a pattern there"),
    ("actions", "", "P_*", "the same"),
]


def is_fine(req, state, t, a, b):
    """Whether two answers that are not the same are fine."""
    known = any(r in req[0] and s in state and n in t for r, s, n, _ in FINE)
    # Those that are blocked have another error, or none.
    return known and (a[0] == b[0] or "blocked by" in a + b)


def tidy(t):
    for what, how in ORDER:
        t = what.sub(how, t)
    return t


def about(p, answer):
    """What is compared of an answer."""
    s, r = answer
    text = json.dumps(r)
    if r is None:
        return str(s)
    mine = lambda t: re.sub(r"/[\w-]{13,24}\]", "/U]", t.replace(f"{p}_", "P_"))
    if l := [tidy(mine(e)) for e in errors(r)]:
        # Some requests are about all indices, and so about those of the others that ask at the same time.
        l = [re.sub(r"index \[dc\w+\] blocked by: \[.*?\];", "", e) for e in l]
        # The same error can be told several times.
        return f"{s} " + " | ".join(dict.fromkeys(l)) + (" + more" if "responses" in text or "items" in text or "docs" in text else "")
    return f"{s} {sorted(set(mine(n) for n in re.findall(rf'{p}_(?:a|b|w-0+[12])(?![\w-])', text)))}"


def ask(u, p, state, req, t):
    _, m, path, body = req
    t, _, more = t.partition("?")
    if more:
        path += ("&" if "?" in path else "?") + more
    fill = lambda x: x.replace("%T", t).replace("P_", f"{p}_")
    b = fill(body) if isinstance(body, str) else json.loads(fill(json.dumps(body))) if body is not None else None
    got = send(u, m, fill(path), b)
    a = about(p, got)
    # Nobody else here can have more than some of these.
    if m == "GET" and "scroll=" in path and got[0] == 200:
        send(u, "DELETE", "/_search/scroll", {"scroll_id": got[1]["_scroll_id"]})
    if "/_pit" in path and got[0] == 200:
        send(u, "DELETE", "/_pit", {"id": got[1]["id"]})
    return a


def names_of(req):
    in_path = "%T" in req[2]
    many = in_path and not any(w in req[2] for w in ("/_doc", "/_create", "/_update/", "/_source", "/_explain", "/_termvectors"))
    if "%T" not in req[2] + json.dumps(req[3]):
        return ["P_a"]
    return NAMES + [f"{n}?{w}" for w in WAYS if "wildcards" not in w or not any(x in req[2] for x in ("_cat/shards", "_cat/segments", "_cat/count", "_terms_enum", "_analyze", "_mget", "_mtermvectors")) for n in (["P_a", "P_*"] if many else ["P_a"] if in_path else [])]


def wanted(req):
    return not only or any(w in req[0] for w in only)


def changes(where, p, state):
    """Everything that could change something, for one state. Indices are made anew when something did."""
    out, old = [], True
    for r in filter(wanted, CHANGE):
        if "allow_delete" in state and r[0] in ("update by query", "delete by query", "reindex to"):
            # Elasticsearch tries again for a minute before it says so.
            continue
        for t in [t for t in names_of(r) if t in (["P_a"] if "+" in state else ["P_a", "P_*", "P_all"])]:
            if old:
                for u in where:
                    drop(u, p)
                    make(u, p, state)
            l = [ask(u, p, state, r, t) for u in where]
            old = any(x[0] in "23" for x in l)
            out.append((state, r, t, l))
    return out


def sights(where, p, state):
    """Everything that changes nothing, for one state."""
    for u in where:
        make(u, p, state)
    return [(state, r, t, [ask(u, p, state, r, t) for u in where]) for r in SEE if wanted(r) for t in names_of(r)]


def main():
    known = json.load(open(store)) if store and os.path.exists(store) else None
    where, run = [es] if alone else [pudu] if known else [es, pudu], f"dc{os.getpid()}"
    try:
        with ThreadPoolExecutor(2 * len(STATES)) as pool:
            l = [pool.submit(f, where, f"{run}{k}{n}x", s) for k, f in (("s", sights), ("c", changes)) for n, s in enumerate(STATES)]
            jobs = [j for x in l for j in x.result()]
    finally:
        for u in where:
            drop(u, run)
    key = lambda s, r, t: f"{r[0]}/{s}/{t}"
    if known:
        jobs = [(s, r, t, [known.get(key(s, r, t), "not asked"), *l]) for s, r, t, l in jobs]
    elif store and not only:
        json.dump({key(s, r, t): l[0] for s, r, t, l in jobs}, open(store, "w"))
    jobs.sort(key=lambda j: ([r[0] for r in SEE + CHANGE].index(j[1][0]), STATES.index(j[0])))
    bad, fine_ones, left, last = 0, 0, 0, None
    for s, r, t, l in jobs:
        if "unrecognized parameter" in l[0] or not alone and "no handler found" in l[1] or r[1] == "HEAD" and "?" in t:
            # Pudu does not look for parameters that it does not know, and does not have everything.
            left += 1
            continue
        fine = alone or l[0] == l[1] or is_fine(r, s, t, *l)
        bad += not fine
        fine_ones += fine and not alone and l[0] != l[1]
        if loud or alone or not fine:
            if last != (r[0], s):
                print(f"{r[0]} ({s})")
                last = (r[0], s)
            print(f"   {t:38} {l[0]}" + ("" if fine else f"\n   {'':28} Pudu says {l[1]}"))
    print(f"{len(jobs) - left} requests, {bad} different, and {fine_ones} where that is known. {left} were not compared.")
    return bad > 0


if __name__ == "__main__":
    sys.exit(main())
