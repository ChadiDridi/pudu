#!/usr/bin/env python3
"""Sends random searches with options such as `rescore`, `collapse`, `indices_boost`, names, `explain` and scrolling to
Elasticsearch and to Pudu, and compares hits, order, scores, names, groups and reasons.

    diff_options.py http://127.0.0.1:19420 http://127.0.0.1:19430 [how many]

SEED=n makes other searches, SHOW=n shows that many differences of each kind (3). With TYPES=1, all of them are about two
indices, where some fields of the second one have another type. It cannot do some of what is asked then, which has to be
noticed in both. With RETRIEVERS=1, all of them have a `retriever`, which is `standard` or `knn`.
"""
import copy
import json
import os
import random
import re
import sys
from collections import Counter, defaultdict
from concurrent.futures import ThreadPoolExecutor

from compare import call

es, pudu = sys.argv[1:3]
MANY = int(sys.argv[3]) if len(sys.argv) > 3 else 1500
SHOW = int(os.environ.get("SHOW", "3"))
rnd = random.Random(int(os.environ.get("SEED", "1")))
WORDS = "red blue green quick slow fox dog bird house river stone cloud paper glass".split()
TYPES = bool(os.environ.get("TYPES"))
A, B = (f"typ{os.environ.get('SEED', '1')}_a", f"typ{os.environ.get('SEED', '1')}_b") if TYPES else ("opt_a", "opt_b")
MAPPING = {
    "t": {"type": "text"}, "u": {"type": "text", "analyzer": "english"}, "k": {"type": "keyword"},
    "g": {"type": "keyword"}, "n": {"type": "long"}, "x": {"type": "double"}, "d": {"type": "date"},
    "b": {"type": "boolean"}, "ip": {"type": "ip"}, "need": {"type": "long"},
    "l": {"type": "nested", "properties": {"w": {"type": "keyword"}, "n": {"type": "long"}}},
}
OTHER = {
    "t": ["long", "keyword", "date"], "u": ["keyword", "long"], "k": ["long", "text", "ip"], "g": ["text", "long", "ip"],
    "n": ["keyword", "text", "date"], "x": ["keyword", "integer", "text"], "d": ["long", "keyword"],
    "ip": ["keyword", "long"], "need": ["keyword"],
}
RETRIEVERS = bool(os.environ.get("RETRIEVERS"))
if RETRIEVERS:
    A, B = "ret_a", "ret_b"
    MAPPING["v"] = {"type": "dense_vector", "dims": 3, "similarity": "l2_norm", "index_options": {"type": "flat"}}
ODD = copy.deepcopy(MAPPING)
if TYPES:
    for f in rnd.sample(list(OTHER), rnd.randint(1, 4)):
        ODD[f] = {"type": rnd.choice(OTHER[f])}
    print("types:", {k: v["type"] for k, v in ODD.items() if v != MAPPING[k]})


def words(least, most):
    return " ".join(rnd.choice(WORDS) for _ in range(rnd.randint(least, most)))


def doc(n):
    d = {
        "t": words(1, 12), "u": words(1, 6), "k": words(1, 3).split(), "n": n, "x": round(rnd.uniform(0.1, 9), 2),
        "d": f"2026-{rnd.randint(1, 12):02}-{rnd.randint(1, 28):02}", "b": rnd.random() < 0.5,
        "ip": f"10.0.{rnd.randint(0, 3)}.{rnd.randint(0, 9)}", "need": rnd.randint(1, 3),
        "l": [{"w": rnd.choice(WORDS), "n": rnd.randint(0, 9)} for _ in range(rnd.randint(1, 3))],
    }
    if rnd.random() < 0.9:
        d["g"] = f"g{rnd.randint(0, 6)}"
    if RETRIEVERS and rnd.random() < 0.9:
        d["v"] = vector()
    return d


def vector():
    return [round(rnd.uniform(-5, 5), 3) for _ in range(3)]


def load():
    for index, first, many in [(A, 0, 260), (B, 1000, 90)]:
        l = [json.dumps({"index": {"_id": str(n)}}) + "\n" + json.dumps(doc(n)) for n in range(first, first + many)]
        for url in (es, pudu):
            call(url, "DELETE", f"/{index}")
            settings = {"number_of_shards": 1, "number_of_replicas": 0}
            if TYPES:
                settings["index.mapping.ignore_malformed"] = True
            mapping = {"properties": MAPPING if index == A else ODD}
            s, r = call(url, "PUT", f"/{index}", {"settings": settings, "mappings": mapping})
            assert s == 200, r
            s, r = call(url, "POST", f"/{index}/_bulk?refresh=true", ("\n".join(l) + "\n").encode())
            assert s == 200 and not r["errors"], r


def leaf():
    w = rnd.choice(WORDS)
    n = rnd.randint(0, 260)
    return rnd.choice([
        lambda: {"match": {"t": {"query": words(1, 3)}}},
        lambda: {"match": {"u": {"query": words(1, 3), "operator": rnd.choice(["and", "or"])}}},
        lambda: {"match_phrase": {"t": {"query": words(2, 2), "slop": rnd.randint(0, 4)}}},
        lambda: {"term": {"k": {"value": w}}},
        lambda: {"terms": {"k": words(2, 4).split()}},
        lambda: {"term": {"b": {"value": rnd.random() < 0.5}}},
        lambda: {"term": {"ip": {"value": f"10.0.{rnd.randint(0, 3)}.1"}}},
        lambda: {"range": {"n": {"gte": n, "lt": n + rnd.randint(20, 200)}}},
        lambda: {"range": {"x": {"gte": rnd.randint(0, 5)}}},
        lambda: {"range": {"d": {"gte": "2026-04-01", "lt": "2026-10-01"}}},
        lambda: {"exists": {"field": "g"}},
        lambda: {"prefix": {"k": {"value": w[:2]}}},
        lambda: {"wildcard": {"k": {"value": w[0] + "*" + w[-1]}}},
        lambda: {"ids": {"values": [str(rnd.randint(0, 260)) for _ in range(5)]}},
        lambda: {"match_all": {}},
        lambda: {"multi_match": {"query": words(1, 2), "fields": ["t^2", "u"],
                                 "type": rnd.choice(["best_fields", "most_fields"]),
                                 "tie_breaker": rnd.choice([0, 0.3])}},
        lambda: {"terms_set": {"k": {"terms": words(3, 5).split(), "minimum_should_match_field": "need"}}},
        lambda: {"span_near": {"clauses": [{"span_term": {"t": w}}, {"span_term": {"t": rnd.choice(WORDS)}}],
                               "slop": 3, "in_order": False}},
        lambda: {"query_string": {"query": f"t:{w} OR (k:{rnd.choice(WORDS)} AND n:>{n})"}},
    ])()


def plain(q):
    """Without its own `boost`, which Elasticsearch forgets if the query is the `organic` one of `pinned`."""
    if isinstance(q, dict):
        return {k: plain(v) for k, v in q.items() if k != "boost"}
    return [plain(x) for x in q] if isinstance(q, list) else q


def organic(depth):
    while True:
        q = plain(query(depth))
        # Alone a filter is one more query with a boost, which is 0.
        if "bool" not in q or "must" in q["bool"] or "should" in q["bool"]:
            return q


def query(depth=0):
    if depth > 1 or rnd.random() < 0.5:
        q = leaf()
    else:
        some = lambda most: [query(depth + 1) for _ in range(rnd.randint(1, most))]
        q = rnd.choice([
            lambda: {"bool": {k: some(2) if k != "must_not" else [x for x in some(2) if "match_all" not in x] for k in rnd.sample(["must", "should", "filter", "must_not"], rnd.randint(1, 3))}},
            lambda: {"bool": {"should": some(3), "minimum_should_match": 1}},
            lambda: {"dis_max": {"queries": some(3), "tie_breaker": rnd.choice([0.0, 0.5])}},
            lambda: {"constant_score": {"filter": query(depth + 1)}},
            lambda: {"function_score": {"query": query(depth + 1), "field_value_factor": {"field": "x"},
                                        "boost_mode": rnd.choice(["multiply", "sum", "replace"])}},
            lambda: {"boosting": {"positive": query(depth + 1), "negative": query(depth + 1), "negative_boost": 0.4}},
            lambda: {"script_score": {"query": query(depth + 1), "script": {"source": "_score + doc['x'].value"}}},
            lambda: {"nested": {"path": "l", "query": {"term": {"l.w": rnd.choice(WORDS)}},
                                "score_mode": rnd.choice(["avg", "max", "sum", "min", "none"])}},
            lambda: {"pinned": {"ids": [str(rnd.randint(0, 260)) for _ in range(2)], "organic": organic(depth + 1)}},
        ])()
    k, b = next(iter(q.items()))
    if rnd.random() < 0.25:
        inner = b
        if k in ("match", "match_phrase", "term", "range", "prefix", "wildcard"):
            inner = next(iter(b.values()))
        if isinstance(inner, dict) and k not in ("match_all", "terms", "terms_set", "script_score", "pinned"):
            inner[rnd.choice(["boost", "_name"])] = None
            if "boost" in inner and inner["boost"] is None:
                inner["boost"] = rnd.choice([0.5, 2, 3.5])
            if "_name" in inner:
                inner["_name"] = f"q{rnd.randint(0, 5)}"
    return q


def request():
    b = {"query": query(), "size": rnd.randint(1, 30), "_source": False}
    kinds, path = [], f"/{A},{B}/_search" if TYPES else f"/{A}/_search"

    def on(kind, chance):
        if rnd.random() < chance:
            kinds.append(kind)
            return True
        return False

    if on("boosts", 0.2):
        path = f"/{A},{B}/_search"
        # These are forgotten too for the `organic` query of `pinned`.
        while '"pinned"' in json.dumps(b["query"]):
            b["query"] = query()
        b["indices_boost"] = [{rnd.choice([A, B, A[:-1] + "*"]): rnd.choice([0.5, 2, 10])}]
    if on("sort", 0.25):
        b["sort"] = [{rnd.choice(["n", "x", "g", "ip", "_score"]): rnd.choice(["asc", "desc"])}, {"n": "desc"}]
        b["track_scores"] = rnd.random() < 0.5
    elif not RETRIEVERS and on("rescore", 0.3):
        one = lambda: {"window_size": rnd.randint(5, 60), "query": {
            "rescore_query": query(1), "query_weight": rnd.choice([0.5, 1, 2]),
            "rescore_query_weight": rnd.choice([0.7, 1, 3]),
            "score_mode": rnd.choice(["total", "multiply", "avg", "max", "min"])}}
        b["rescore"] = one() if rnd.random() < 0.7 else [one(), one()]
    if TYPES and on("aggs", 0.4):
        kind, more = rnd.choice([
            ("terms", {"order": {"_key": "asc"}}), ("histogram", {"interval": 10}), ("min", {}), ("sum", {}),
            ("date_histogram", {"calendar_interval": "month"}), ("cardinality", {}), ("value_count", {}), ("stats", {}),
        ])
        b["aggs"] = {"r": {kind: {"field": rnd.choice(["n", "x", "d", "g", "k", "ip", "t"]), **more}}}
    if on("post_filter", 0.2):
        b["post_filter"] = query(1)
        b["aggs"] = {"g": {"terms": {"field": "g", "order": {"_key": "asc"}}}}
    if "rescore" not in kinds and on("collapse", 0.2):
        b["collapse"] = {"field": rnd.choice(["g", "n"])}
        if rnd.random() < 0.6:
            b["collapse"]["inner_hits"] = {"name": "i", "size": rnd.randint(0, 4), "sort": [{"n": "asc"}], "_source": False}
    if "rescore" not in kinds and on("min_score", 0.15):
        b["min_score"] = rnd.choice([0.5, 1, 2])
    if "collapse" not in kinds and "rescore" not in kinds and on("scroll", 0.25):
        path += "?scroll=1m"
        b["size"] = rnd.randint(7, 40)
    else:
        if on("scores of names", 0.2):
            path += "?include_named_queries_score=true"
        # If the better of two scores counts, it is not known whether the other one was looked at.
        l = b.get("rescore", [])
        modes = [r["query"]["score_mode"] for r in (l if isinstance(l, list) else [l])]
        if not {"min", "max"} & set(modes) and on("explain", 0.4):
            b["explain"] = True
    return kinds, path, b


def retriever():
    """A search in which the query and what belongs to it are in a `retriever`."""
    kinds, path, b = request()
    q = b.pop("query")
    some = lambda: query(1) if rnd.random() < 0.5 else [query(1) for _ in range(rnd.randint(1, 2))]
    if rnd.random() < 0.3 and not {"sort", "track_scores"} & b.keys():
        k = rnd.randint(1, 40)
        o = {"field": "v", "query_vector": vector(), "k": k, "num_candidates": 300}
        if rnd.random() < 0.3:
            o["similarity"] = rnd.randint(2, 6)
        kinds.append("knn")
        kind = "knn"
    else:
        o, kind = {}, "standard"
        if rnd.random() < 0.9:
            o["query"] = q
        for k in ("sort", "min_score", "collapse"):
            if k in b and (k == "sort" or rnd.random() < 0.6):
                o[k] = b.pop(k)
        # Both are not the same as the one inside alone.
        if "min_score" in o and rnd.random() < 0.3:
            b["min_score"] = 1.5
        if "sort" in o and "scroll" not in path and "collapse" not in {**b, **o} and rnd.random() < 0.3:
            o["search_after"] = [rnd.choice([3, 100]) if x != "g" and x != "ip" else {"g": "g3", "ip": "10.0.1.5"}[x]
                                 for s in o["sort"] for x in s]
    if rnd.random() < 0.3:
        o["filter"] = some()
    b["retriever"] = {kind: o}
    return kinds, path, b


NUMBER = re.compile(r" in \d+\)")


def near(a, b):
    """Whether two values are the same, but for rounding."""
    if isinstance(a, float) or isinstance(b, float):
        return isinstance(a, (int, float)) and isinstance(b, (int, float)) and abs(a - b) <= 2e-5 * max(1, abs(a), abs(b))
    if type(a) is not type(b):
        return False
    if isinstance(a, list):
        return len(a) == len(b) and all(map(near, a, b))
    if isinstance(a, dict):
        return a.keys() == b.keys() and all(near(a[k], b[k]) for k in a)
    return a == b


def parts(e, out):
    """What the reasons say about words, wherever they are. The rest is written in another way on purpose."""
    d = NUMBER.sub(" in x)", e["description"])
    if d.startswith("match on required clause"):
        # What a filter would count if it counted. Elasticsearch has simplified that before.
        return
    if d.startswith(("weight(t:", "weight(u:", "weight(k:", "idf,", "tf,", "dl,", "avgdl", "n, number", "N, total")):
        out[d] += 1
        if not d.startswith("weight(k:"):
            out[f"{d} = {e['value']:.3g}"] += 1
    for x in e["details"]:
        parts(x, out)


def tidy(r):
    if "error" in r:
        return {"error": True}
    out = {"total": r["hits"].get("total"), "max": r["hits"].get("max_score"), "hits": []}
    for h in r["hits"]["hits"]:
        x = {k: h[k] for k in ("_index", "_id", "_score", "sort", "matched_queries", "fields") if k in h}
        if isinstance(x.get("matched_queries"), list):
            x["matched_queries"].sort()
        if "inner_hits" in h:
            x["inner"] = {k: tidy(v) for k, v in h["inner_hits"].items()}
        if "_explanation" in h:
            x["why"] = h["_explanation"]["value"]
            x["words"] = Counter()
            parts(h["_explanation"], x["words"])
        out["hits"].append(x)
    if TYPES and "_shards" in r:
        l = r["_shards"].get("failures", [])
        out["failed"] = [r["_shards"]["failed"], sorted((f["index"], f["reason"]["type"]) for f in l)]
    if "aggregations" in r:
        out["aggs"] = r["aggregations"]
    return out


def ask(url, path, b):
    s, r = call(url, "POST", path, b)
    out = tidy(r)
    if s != 200:
        return {"error": s}, r
    pages, last = 1, r
    while "_scroll_id" in last and last["hits"]["hits"]:
        s, last = call(url, "POST", "/_search/scroll", {"scroll": "1m", "scroll_id": last["_scroll_id"]})
        if s != 200:
            return {"error": s}, last
        pages += 1
        p = tidy(last)
        out["hits"] += p["hits"]
        assert p["total"] == out["total"]
    if "_scroll_id" in last:
        call(url, "DELETE", "/_search/scroll", {"scroll_id": last["_scroll_id"]})
        out["pages"] = pages
    return out, r


def where(a, b, said):
    if "error" in b and "invalid score: inf" in json.dumps(said):
        # Multiplying what `pinned` counts can be too much. Elasticsearch has no order for such documents.
        return "infinite"
    if ("error" in a) != ("error" in b):
        return "one of them refuses it"
    if "error" in a:
        return None
    for k in ("failed", "total", "max", "aggs", "pages"):
        if not near(a.get(k), b.get(k)):
            return k
    if len(a["hits"]) != len(b["hits"]):
        return "number of hits"
    for k in ("_index", "_id", "_score", "sort", "matched_queries", "fields", "inner", "why", "words"):
        for x, y in zip(a["hits"], b["hits"]):
            if not near(x.get(k), y.get(k)):
                return k
    return None


load()
wanted = [retriever() if RETRIEVERS else request() for _ in range(MANY)]
with ThreadPoolExecutor(6) as pool:
    answers = list(pool.map(lambda r: (ask(es, *r[1:]), ask(pudu, *r[1:])), wanted))
same, refused, infinite, by = 0, 0, 0, defaultdict(list)
options = Counter()
for (kinds, path, b), ((x, raw_x), (y, raw_y)) in zip(wanted, answers):
    options.update(kinds or ["nothing else"])
    w = where(x, y, raw_y)
    if w is None:
        same += 1
        refused += "error" in x
    elif w == "infinite":
        infinite += 1
    else:
        by[w].append((path, b, x, y, raw_x, raw_y))
for w, l in by.items():
    print(f"== {w}: {len(l)}")
    for path, b, x, y, raw_x, raw_y in l[:SHOW]:
        print("  ", path, json.dumps(b))
        if "error" in x or "error" in y:
            print("     E", json.dumps(raw_x)[:300], "\n     P", json.dumps(raw_y)[:300])
            continue
        if w in ("failed", "total", "max", "aggs"):
            print("     E", json.dumps(x.get(w))[:300], "\n     P", json.dumps(y.get(w))[:300])
            continue
        for h, i in zip(x["hits"], y["hits"]):
            if not near(h, i):
                print("     E", json.dumps(h, default=str)[:700], "\n     P", json.dumps(i, default=str)[:700])
                break
        print("     E", x["total"], x["max"], len(x["hits"]), "\n     P", y["total"], y["max"], len(y["hits"]))
print(dict(options))
print(f"{MANY} searches, {same} the same ({refused} refused by both), {infinite} refused for infinite scores,",
      f"{MANY - same - infinite} different")
