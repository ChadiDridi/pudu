#!/usr/bin/env python3
"""Asks Elasticsearch and Pudu random searches with `profile` and compares what is measured: the parts of the queries, the
collectors, the aggregations and the phases of showing hits, with their names, and the names of all numbers. How long
something takes is not compared.

    diff_profile.py http://127.0.0.1:19420 http://127.0.0.1:19430 [how many]

SEED=n makes other searches, SHOW=n shows that many differences of each kind (3).
"""
import json
import os
import random
import re
import sys
from collections import Counter
from concurrent.futures import ThreadPoolExecutor

from compare import call

es, pudu = sys.argv[1:3]
MANY = int(sys.argv[3]) if len(sys.argv) > 3 else 1500
SHOW = int(os.environ.get("SHOW", "3"))
rnd = random.Random(int(os.environ.get("SEED", "1")))
WORDS = "red blue green quick slow fox dog bird house river stone cloud paper glass".split()
MAPPING = {"t": {"type": "text"}, "u": {"type": "text"}, "k": {"type": "keyword"}, "n": {"type": "long"},
           "x": {"type": "double"}, "d": {"type": "date"}, "g": {"type": "geo_point"},
           "v": {"type": "dense_vector", "dims": 3, "similarity": "l2_norm", "index_options": {"type": "flat"}}}
NUMBERS = {
    "query": ["advance", "build_scorer", "compute_max_score", "count_weight", "create_weight", "match", "next_doc", "score",
              "set_min_competitive_score", "shallow_advance"],
    "aggs": ["build_aggregation", "build_leaf_collector", "collect", "initialize", "post_collection", "reduce"],
}


def words(least, most):
    return " ".join(rnd.choice(WORDS) for _ in range(rnd.randint(least, most)))


def load():
    def doc(n):
        d = {"t": words(1, 12), "u": words(1, 6), "k": rnd.choice(WORDS), "n": n, "x": round(rnd.uniform(0.1, 9), 2),
             "d": f"2026-{rnd.randint(1, 12):02}-{rnd.randint(1, 28):02}",
             "g": {"lat": rnd.randint(0, 9), "lon": rnd.randint(0, 9)}, "v": [rnd.randint(1, 9) for _ in range(3)]}
        return d if rnd.random() < 0.9 else {k: v for k, v in d.items() if k not in "xku"}
    l = [json.dumps({"index": {"_id": str(n)}}) + "\n" + json.dumps(doc(n)) for n in range(400)]
    for url in (es, pudu):
        call(url, "DELETE", "/prof_a")
        b = {"settings": {"number_of_shards": 1, "number_of_replicas": 0}, "mappings": {"properties": MAPPING}}
        s, r = call(url, "PUT", "/prof_a", b)
        assert s == 200, r
        s, r = call(url, "POST", "/prof_a/_bulk?refresh=true", ("\n".join(l) + "\n").encode())
        assert s == 200 and not r["errors"], r


def leaf():
    w, n = rnd.choice(WORDS), rnd.randint(1, 300)
    return rnd.choice([
        lambda: {"match": {"t": {"query": words(1, 3)}}},
        lambda: {"match": {"t": {"query": words(2, 3), "operator": "and"}}},
        lambda: {"match_phrase": {"t": {"query": words(2, 2)}}},
        lambda: {"term": {"k": {"value": w, **({"boost": 2} if rnd.random() < .3 else {})}}},
        lambda: {"terms": {"k": rnd.sample(WORDS, 3)}},
        lambda: {"range": {"n": {"gte": n, "lt": n + 100}}},
        lambda: {"exists": {"field": rnd.choice(["k", "x"])}},
        lambda: {"prefix": {"k": {"value": w[:2]}}},
        lambda: {"wildcard": {"k": {"value": w[0] + "*" + w[-1]}}},
        lambda: {"ids": {"values": [str(n), str(n + 1)]}},
        lambda: {"match_all": {}},
        lambda: {"multi_match": {"query": words(1, 2), "fields": ["t", "u"]}},
        lambda: {"span_near": {"clauses": [{"span_term": {"t": w}}, {"span_term": {"t": rnd.choice(WORDS)}}], "slop": 3}},
        lambda: {"query_string": {"query": f"t:{w} AND k:{rnd.choice(WORDS)}"}},
        lambda: {"script": {"script": "doc['n'].value > 20"}},
        lambda: {"combined_fields": {"query": words(2, 2), "fields": ["t", "u"]}},
        lambda: {"intervals": {"t": {"match": {"query": words(2, 2)}}}},
    ])()


def query(depth=0):
    if depth > 1 or rnd.random() < 0.4:
        return leaf()
    some = lambda most: [query(depth + 1) for _ in range(rnd.randint(1, most))]
    return rnd.choice([
        lambda: {"bool": {k: some(2) for k in rnd.sample(["must", "should", "filter"], rnd.randint(1, 3))}},
        lambda: {"bool": {"must": some(2), "must_not": {"term": {"k": {"value": rnd.choice(WORDS)}}}}},
        lambda: {"dis_max": {"queries": some(3)}},
        lambda: {"constant_score": {"filter": query(depth + 1)}},
        lambda: {"function_score": {"query": query(depth + 1), "field_value_factor": {"field": "n"}}},
        lambda: {"function_score": {"query": query(depth + 1), "functions": [{"filter": leaf(), "weight": 2}, {"weight": 3}]}},
        lambda: {"script_score": {"query": query(depth + 1), "script": {"source": "_score + 1"}}},
        lambda: {"boosting": {"positive": query(depth + 1), "negative": leaf(), "negative_boost": 0.5}},
    ])()


AGGS = [
    lambda: {"terms": {"field": "n"}, "aggs": {"m": {"max": {"field": "x"}}}},
    lambda: {"histogram": {"field": "n", "interval": 100}, "aggs": {"t": {"top_hits": {"size": 1}}}},
    lambda: {"date_histogram": {"field": "d", "calendar_interval": "month"}, "aggs": {"c": {"cardinality": {"field": "k"}}}},
    lambda: {"range": {"field": "x", "ranges": [{"to": 3}, {"from": 3}]}, "aggs": {"s": {"stats": {"field": "n"}}}},
    lambda: {"filter": {"term": {"k": {"value": rnd.choice(WORDS)}}}, "aggs": {"a": {"avg": {"field": "x"}}}},
    lambda: {"missing": {"field": "x"}},
    lambda: {"global": {}, "aggs": {"c": {"value_count": {"field": "x"}}}},
    lambda: {"percentiles": {"field": "x"}},
    lambda: {"percentile_ranks": {"field": "x", "values": [3]}},
    lambda: {"extended_stats": {"field": "x"}},
    lambda: {"weighted_avg": {"value": {"field": "x"}, "weight": {"field": "n"}}},
    lambda: {"median_absolute_deviation": {"field": "x"}},
    lambda: {"geo_bounds": {"field": "g"}},
    lambda: {"geo_centroid": {"field": "g"}},
    lambda: {"geohash_grid": {"field": "g", "precision": 3}},
    lambda: {"geotile_grid": {"field": "g", "precision": 3}},
    lambda: {"composite": {"sources": [{"k": {"terms": {"field": "k"}}}]}},
    lambda: {"sampler": {"shard_size": 50}, "aggs": {"k": {"cardinality": {"field": "n"}}}},
    lambda: {"auto_date_histogram": {"field": "d", "buckets": 5}},
    lambda: {"rare_terms": {"field": "k"}},
    lambda: {"sum": {"field": "nothing"}},
    lambda: {"scripted_metric": {"init_script": "state.n = 0", "map_script": "state.n += 1", "combine_script": "return state.n",
                                 "reduce_script": "return states.size()"}},
]


def body():
    b = {"query": query(), "size": rnd.choice([0, 3, 10])}
    some = lambda often: rnd.random() < often
    if some(.4):
        b["aggs"] = {f"a{i}": a() for i, a in enumerate(rnd.sample(AGGS, rnd.randint(1, 3)))}
    if some(.2):
        b["sort"] = [rnd.choice(["n", "_score", "_doc", {"x": "desc"}])]
    if some(.2):
        b["highlight"] = {"fields": {"t": {}}}
    if some(.2):
        b["fields"] = ["k"]
    if some(.2):
        b["docvalue_fields"] = ["n"]
    if some(.2):
        b["_source"] = rnd.choice([False, ["k"]])
    if some(.2):
        b["version"] = True
    if some(.2):
        b["seq_no_primary_term"] = True
    if some(.1):
        b["explain"] = True
    if some(.1) and b["size"]:
        b["collapse"] = {"field": "k"}
    elif some(.1) and "sort" not in b and b["size"]:
        b["rescore"] = {"window_size": 5, "query": {"rescore_query": leaf()}}
    if some(.1):
        b["post_filter"] = {"term": {"k": {"value": rnd.choice(WORDS)}}}
    if some(.1):
        b["min_score"] = 0.1
    if some(.1):
        b["knn"] = {"field": "v", "query_vector": [1, 2, 3], "k": 5, "num_candidates": 20}
    return b


def tree(l, numbers, told):
    """The types of parts, the texts of aggregations, and whether all numbers are there."""
    out = []
    for p in l:
        names = sorted(k for k in p["breakdown"] if not k.endswith("_count") or k == "count_weight_count")
        names = [n for n in names if n != "count_weight_count"]
        kind = {"IndexOrDocValuesQuery": "PointRangeQuery"}.get(p["type"], p["type"])
        if told:
            # Some have a second name for a way that is taken if the values allow it.
            kind = re.search(r"\w+Aggregator\b(?!\.Filter)", kind)[0]
        text = [p["description"]] if told else []
        out.append([kind, *text, names == numbers or names, tree(p.get("children", []), numbers, told)])
    return out


# Elasticsearch writes queries in another way before it looks, and then these come and go.
WRAPPERS = {"BooleanQuery", "ConstantScoreQuery", "BoostQuery", "DisjunctionMaxQuery"}
WORDS_OF = {"MultiTermQueryConstantScoreBlendedWrapper": "TermQuery", "MatchNoDocsQuery": "TermQuery"}


def kinds(l):
    """The types of queries that are there, and whether all their numbers are."""
    own = {(WORDS_OF.get(k, k), n if n is True else "numbers") for k, n, _ in l if k not in WRAPPERS}
    return own.union(*(kinds(parts) for *_, parts in l))


def parts(r):
    shards = r["profile"]["shards"]
    out = {"shards": [(s["shard_id"], s["index"], s["cluster"], sorted(set(s) - {"dfs", "fetch"})) for s in shards]}
    l = lambda f: [f(s) for s in shards]
    search = lambda s: s["searches"][0]
    name = lambda n: ", ".join(sorted(re.findall(r"\w+", n)))
    names = lambda c: [[name(x["name"]), x["reason"], names(x.get("children", []))] for x in c]
    out["queries"] = l(lambda s: kinds(tree(search(s)["query"], NUMBERS["query"], False)))
    out["collectors"] = l(lambda s: names(search(s)["collector"]))
    out["aggregations"] = l(lambda s: sorted(tree(s["aggregations"], NUMBERS["aggs"], True), key=str))
    out["phases"] = l(lambda s: sorted(c["type"] for c in s.get("fetch", {}).get("children", [])))
    out["vectors"] = l(lambda s: sorted(s.get("dfs", {}).get("knn", [{}])[0]))
    return out


load()
ask = [body() for _ in range(MANY)]
send = lambda b: [call(url, "POST", "/prof_a/_search", {"profile": True, **b}) for url in (es, pudu)]
same, asked, shown = Counter(), Counter(), Counter()
with ThreadPoolExecutor(4) as pool:
    for b, ((s, a), (t, o)) in zip(ask, pool.map(send, ask)):
        if s != 200 or t != 200:
            asked["status"] += 1
            same["status"] += s == t
            if s != t:
                print("status", s, t, json.dumps(b)[:400], json.dumps(a if s != 200 else o)[:300])
            continue
        a, o = parts(a), parts(o)
        for k in a:
            asked[k] += 1
            # Queries that cannot matter are left out there.
            fits = all(x <= y for x, y in zip(a[k], o[k])) if k == "queries" else a[k] == o[k]
            same[k] += fits
            if not fits:
                shown[k] += 1
                if shown[k] <= SHOW:
                    print(f"{k}: {json.dumps(b)[:700]}\n  es   {a[k]}\n  pudu {o[k]}")
for k, n in asked.items():
    print(f"{k}: {same[k]} of {n} the same")
