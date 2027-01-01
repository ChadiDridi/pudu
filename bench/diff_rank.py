#!/usr/bin/env python3
"""Lets Elasticsearch and Pudu rate the same searches with `_rank_eval`, and compares the answers.

    diff_rank.py http://127.0.0.1:19420 http://127.0.0.1:19430 [SEED]

First come requests that are wrong in many ways, then 1,500 random ones. Errors are compared with their causes, but not
where in the text they are.
"""
import json
import random
import re
import sys

from compare import call, close

es, pudu = sys.argv[1:3]
rnd = random.Random(int(sys.argv[3]) if len(sys.argv) > 3 else 1)
I = "rank-diff"
n = bad = 0


def clean(v):
    """Without what nobody has to do in the same way: places in the text of a request, and names of nodes."""
    if isinstance(v, dict):
        out = {k: clean(x) for k, x in v.items() if k not in ("root_cause", "line", "col", "node")}
        # Elasticsearch packs what goes wrong in a part of an index.
        if out.get("type") == "search_phase_execution_exception" and v.get("failed_shards"):
            return clean(v["failed_shards"][0]["reason"])
        return out
    if isinstance(v, list):
        return [clean(x) for x in v]
    return re.sub(r"^\[\d+:\d+\] ", "", v) if isinstance(v, str) else v


def ask(name, body, path=f"/{I}/_rank_eval", method="POST", known=None):
    """Both have to say the same. `known` tells why they do not."""
    global n, bad
    n += 1
    (sa, a), (sb, b) = (call(u, method, path, body) for u in (es, pudu))
    d = f"status {sa} and {sb}" if sa != sb else close(clean(a), clean(b), 1e-6)
    if d and not known:
        bad += 1
        print(f"{name}: {d}\n   {json.dumps(body)[:400]}\n   {json.dumps(clean(a))[:500]}\n   {json.dumps(clean(b))[:500]}")
    if known and not d:
        print(f"{name}: no longer different ({known})")


lines = []
for i in range(60):
    words = " ".join(rnd.choices(["red", "blue", "green", "old", "new"], k=rnd.randint(1, 9)))
    lines += [{"index": {"_id": str(i)}}, {"t": words, "n": i, "k": rnd.choice("abc")}]
for u in (es, pudu):
    call(u, "DELETE", f"/{I}")
    m = {"properties": {"t": {"type": "text"}, "n": {"type": "long"}, "k": {"type": "keyword"}}}
    assert call(u, "PUT", f"/{I}", {"settings": {"number_of_replicas": 0}, "mappings": m})[0] == 200
    call(u, "POST", f"/{I}/_bulk?refresh=true", "".join(json.dumps(x) + "\n" for x in lines).encode())
    t = {"script": {"lang": "mustache", "source": {"query": {"match": {"t": "{{q}}"}}, "sort": ["n"]}}}
    call(u, "PUT", "/_scripts/rank-diff", t)

R = [{"_index": I, "_id": str(i), "rating": r} for i, r in ((2, 3), (5, 1), (8, 0), (99, 2))]
A = {"query": {"range": {"n": {"lt": 12}}}, "sort": ["n"]}


def one(req=A, ratings=R, metric=None, **x):
    return {"requests": [{"id": "a", "request": req, "ratings": ratings, **x}], "metric": metric or {"precision": {"k": 3}}}


for k, v in {
    "suggest": {"text": "x", "s": {"term": {"field": "t"}}}, "highlight": {"fields": {"t": {}}}, "explain": True,
    "profile": True, "size": 0, "from": 5, "collapse": {"field": "n"}, "_source": ["n"], "fields": ["n"],
    "version": True, "docvalue_fields": ["n"], "track_total_hits": False, "aggs": {"x": {"max": {"field": "n"}}},
    "script_fields": {"x": {"script": "1"}}, "min_score": 0, "post_filter": {"term": {"k": "a"}},
}.items():
    ask(f"with {k}", one({**A, k: v}))
ask("retriever", one({"retriever": {"standard": {"query": {"range": {"n": {"lt": 9}}}, "filter": {"term": {"k": "a"}}}}}))
KNOWN = {
    '{"precision": {"k": 99999999999}}': "another name for a number that is too large",
    '{"precision": {"k": 20000}}': "the words about too many documents",
}
NONE = {"query": {"term": {"n": 777}}}
for m in ({"dcg": {"normalize": True}}, {"dcg": {}}, {"mean_reciprocal_rank": {}}, {"recall": {}}, {"precision": {}},
          {"expected_reciprocal_rank": {"maximum_relevance": 3}}):
    ask(f"nothing found {m}", one(NONE, metric=m))
    ask(f"nothing rated {m}", one(ratings=[], metric=m))
    ask(f"zeros {m}", one(ratings=[{**R[0], "rating": 0}], metric=m))
    ask(f"below zero {m}", one(ratings=[{**R[0], "rating": -2}, R[1]], metric=m))
for m in (
    {"precision": {"k": -1}}, {"precision": {"k": "5"}}, {"precision": {"k": "x"}}, {"precision": {"k": 2.5}},
    {"precision": {"k": 20000}}, {"precision": {"relevant_rating_threshold": -1}}, {"precision": {"k": 99999999999}},
    {"recall": {"relevant_rating_threshold": -1}}, {"mean_reciprocal_rank": {"relevant_rating_threshold": -1}},
    {"mean_reciprocal_rank": {"k": 0}}, {"dcg": {"k": 0}}, {"recall": {"k": 0}}, {"dcg": {"k": -1}},
    {"expected_reciprocal_rank": {"k": 0, "maximum_relevance": 3}}, {"expected_reciprocal_rank": {}},
    {"expected_reciprocal_rank": {"k": 3, "maximum_relevance": -3}}, {"precision": {"ignore_unlabeled": "true"}},
    {"precision": {"ignore_unlabeled": "x"}}, {"precision": {"ignore_unlabeled": 1}}, {"precision": {"k": None}},
    {"dcg": {"unknown_doc_rating": "2", "k": 3}}, {"dcg": {"unknown_doc_rating": None, "k": 3}}, {"precision": 5},
    {"precision": None}, {"precision": []}, {"nix": {}}, {"precision": {"z": 1}}, {"dcg": {"maximum_relevance": 1}},
    {"dcg": {"normalize": "x"}}, {"precision": {}, "recall": {}}, {"precision": {"k": True}},
):
    ask(f"metric {json.dumps(m)}", one(metric=m), known=KNOWN.get(json.dumps(m)))
for m in ({}, [], "precision", None, 5):
    ask(f"metric {json.dumps(m)}", {**one(), "metric": m})
for r in (
    {"_index": I, "_id": "2"}, {"_index": I, "rating": 2}, {"_id": "2", "rating": 2}, {"_index": I, "_id": "2", "rating": "3"},
    {"_index": I, "_id": "2", "rating": 2.7}, {"_index": I, "_id": 2, "rating": 2}, {"_index": I, "_id": "2", "rating": None},
    {"_index": I, "_id": "2", "rating": 1, "x": 1}, {"_index": I, "_id": "2", "rating": "x"}, {"_index": I, "_id": "2", "rating": []},
):
    ask(f"rating {json.dumps(r)}", one(ratings=[r]))
ask("one rating", one(ratings=R[0]))
ask("the same twice", one(ratings=[R[0], R[1], R[0]]))
ask("ratings null", one(ratings=None))
ask("ratings text", one(ratings="x"))
for x in ({"x": 1}, {"summary_fields": "n"}, {"summary_fields": ["t*", "_id"]}, {"summary_fields": [1]}, {"summary_fields": None},
          {"summary_fields": []}, {"params": {"a": 1}}, {"params": {}}, {"params": 1}, {"template_id": "T"}, {"id": 5}, {"id": None}):
    ask(f"with {json.dumps(x)}", {"requests": [{**one()["requests"][0], **x}], "metric": {"precision": {"k": 2}}})
for r in (None, [], "x", 1, {"foo": 1}, {"query": {"foo": {}}}, {"query": {}}, {"size": -5}, {"query": {"match": {"t": "a", "k": "b"}}}):
    ask(f"request {json.dumps(r)}", one(r), known="other words for wrong searches" if isinstance(r, dict) else None)
P = {"precision": {"k": 2}}
for b in (
    None, {}, [], "x", 5, {"metric": P}, {"requests": one()["requests"]}, {"requests": [], "metric": P},
    {"requests": one()["requests"][0], "metric": P}, {"requests": None, "metric": P}, {"requests": "x", "metric": P},
    {**one(), "x": 1}, {**one(), "max_concurrent_searches": "x"}, {**one(), "max_concurrent_searches": 2.5},
    {**one(), "max_concurrent_searches": 0}, {**one(), "max_concurrent_searches": None}, {**one(), "templates": None},
    {**one(), "templates": []}, {"requests": one()["requests"] * 2, "metric": P}, {"requests": [{}], "metric": P},
    {"requests": [{"id": "a"}], "metric": P}, {"requests": [{"id": "a", "ratings": []}], "metric": P},
    {"requests": [{"id": "a", "request": {}}], "metric": P}, {"requests": [{"request": {}, "ratings": []}], "metric": P},
    {"requests": [{"id": "a", "ratings": [], "params": {"a": 1}}], "metric": P},
    {"requests": [{"id": "a", "ratings": [], "template_id": "T"}], "metric": P},
    {"requests": [one()["requests"][0], {"id": "z", "request": {"sort": ["t"]}, "ratings": R}], "metric": P},
):
    ask(f"body {json.dumps(b)[:200]}", b)


def filled(template, params={"q": "red"}, name="T", **x):
    return {"templates": [{"id": "T", "template": template}],
            "requests": [{"id": "a", "template_id": name, "ratings": R, "params": params}], "metric": P, **x}


ask("template", filled({"source": {"query": {"match": {"t": "{{q}}"}}, "sort": ["n"]}}))
ask("template as text", filled({"source": '{"query":{"match":{"t":"{{q}}"}},"sort":["n"]}'}))
ask("template is text", filled('{"query":{"match":{"t":"{{q}}"}},"sort":["n"]}'))
ask("template is stored", filled({"id": "rank-diff"}))
ask("template is mustache", filled({"lang": "mustache", "source": '{"query":{"match":{"t":"{{q}}"}},"sort":["n"]}'}))
ask("template is not stored", filled({"id": "nix"}))
ask("template of another name", filled({"id": "rank-diff"}, name="rank-diff"), known="Elasticsearch trips over it")
ask("no values", filled({"id": "rank-diff"}, {}))
ask("template with more", filled({"source": '{"aggs":{"x":{"max":{"field":"n"}}}}'}))
ask("template with suggest", filled({"source": '{"suggest":{"text":"x","s":{"term":{"field":"t"}}}}'}))
for t in (None, 5, [], {"id": "nix", "x": 1}):
    ask(f"template {t}", filled(t))
ask("template is not used", {"templates": [{"id": "T", "template": {"id": "nix"}}], **one()})
ask("template without id", {"templates": [{"template": {"id": "nix"}}], **one()})
ask("template without template", {"templates": [{"id": "T"}], **one()})
ask("template with more keys", {"templates": [{"id": "T", "x": 1, "template": {"id": "nix"}}], **one()})
for p in ("/nix/_rank_eval", "/nix*/_rank_eval", "/nix*/_rank_eval?allow_no_indices=false", f"/nix,{I}/_rank_eval?ignore_unavailable=true",
          f"/{I}/_rank_eval?search_type=nix", f"/{I}/_rank_eval?search_type=dfs_query_then_fetch", f"/{I}/_rank_eval?filter_path=metric_score",
          f"/{I}*/_rank_eval?expand_wildcards=none", f"/{I}*/_rank_eval"):
    ask(p, one(), p)
ask("GET", one(), method="GET")

METRICS = [
    lambda: {"precision": {"relevant_rating_threshold": rnd.randint(0, 3), "ignore_unlabeled": rnd.random() < 0.5}},
    lambda: {"recall": {"relevant_rating_threshold": rnd.randint(0, 3)}},
    lambda: {"mean_reciprocal_rank": {"relevant_rating_threshold": rnd.randint(0, 3)}},
    lambda: {"dcg": {"normalize": rnd.random() < 0.5, **({"unknown_doc_rating": rnd.randint(-1, 3)} if rnd.random() < 0.5 else {})}},
    lambda: {"expected_reciprocal_rank": {"maximum_relevance": rnd.randint(1, 4), **({"unknown_doc_rating": rnd.randint(0, 3)} if rnd.random() < 0.5 else {})}},
]
QUERIES = [
    lambda: {"range": {"n": {"gte": rnd.randint(0, 40), "lt": rnd.randint(20, 60)}}}, lambda: {"term": {"k": rnd.choice("abcd")}},
    lambda: {"match": {"t": rnd.choice(["red", "blue old", "green new red", "nix"])}}, lambda: {"match_all": {}}, lambda: {"foo": 1},
]
for i in range(1500):
    m = rnd.choice(METRICS)()
    if rnd.random() < 0.7:
        next(iter(m.values()))["k"] = rnd.randint(1, 30)
    l = []
    for k in range(rnd.randint(1, 4)):
        # Sorted, because documents that fit equally well may come in any order.
        r = {"query": rnd.choice(QUERIES[:4])(), "sort": [{"t" if rnd.random() < 0.1 else "n": rnd.choice(["asc", "desc"])}]}
        ids = rnd.sample(range(70), rnd.randint(0, 30))
        q = {"id": f"q{k}", "request": r, "ratings": [{"_index": rnd.choice([I, I, I, "other"]), "_id": str(x), "rating": rnd.randint(-1, 4)} for x in ids]}
        if rnd.random() < 0.2:
            q["summary_fields"] = rnd.choice([["n"], ["k", "t"], ["nix"]])
        l.append(q)
    ask(f"random {i}", {"requests": l, "metric": m})
print(f"{n} requests, {bad} different")
for u in (es, pudu):
    call(u, "DELETE", f"/{I}")
    call(u, "DELETE", "/_scripts/rank-diff")
sys.exit(bad > 0)
