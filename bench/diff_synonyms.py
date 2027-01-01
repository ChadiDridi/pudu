#!/usr/bin/env python3
"""Changes sets of synonyms at random, in Elasticsearch and in Pudu, and compares what searches make of them.

    diff_synonyms.py http://127.0.0.1:19420 http://127.0.0.1:19430 [how many changes] [seed]

After every change, all analyzers of an index that needs these sets have to give the same words, and searches the same
documents with the same scores.
"""
import json
import random
import sys
from collections import Counter

from compare import call, close

es, pudu = sys.argv[1:3]
count = int(sys.argv[3]) if len(sys.argv) > 3 else 300
dice = random.Random(int(sys.argv[4]) if len(sys.argv) > 4 else 1)
WORDS = "red green blue fast slow car bike the of big Small road-trip café running".split()
SETS = ["diff_a", "diff_b"]


def both(m, path, body=None):
    return [call(u, m, path, body) for u in (es, pudu)]


def phrase(most=3):
    return " ".join(dice.choices(WORDS, k=dice.choice([1, 1, 1, 2, 2, most])))


def rule():
    k = dice.random()
    if k < 0.04:
        return dice.choice(["", " ", "a, ,b", "a => b => c", "a => ", "# no", "red,,blue", "=>red", "red=>", "\\", "red\\,blue, green"])
    side = lambda: dice.choice([", ", ",", " ,"]).join(phrase() for _ in range(dice.randint(1, 3)))
    return f"{side()} => {side()}" if k < 0.4 else ", ".join(phrase() for _ in range(dice.randint(1, 4)))


def change():
    s, k = dice.choice(SETS), dice.random()
    path, one = f"/_synonyms/{s}", dice.choice("abcdefg")
    if k < 0.35:
        l = [{"id": i, "synonyms": rule()} for i in dice.sample("abcdefg", dice.randint(0, 5))]
        return "PUT", path, {"synonyms_set": l}
    if k < 0.75:
        return "PUT", f"{path}/{one}", {"synonyms": rule()}
    return "DELETE", dice.choice([path, f"{path}/{one}", f"{path}/{one}", f"{path}/{one}"]), None


def f(name, s):
    return {"type": name, "synonyms_set": s, "updateable": True}


index = {
    "settings": {"number_of_shards": 1, "number_of_replicas": 0, "analysis": {
        "filter": {"ga": f("synonym_graph", SETS[0]), "fa": f("synonym", SETS[0]), "gb": f("synonym_graph", SETS[1]),
                   "one": {**f("synonym_graph", SETS[1]), "expand": False}, "en": {"type": "stop", "stopwords": ["the", "of"]}},
        "analyzer": {
            "graph": {"tokenizer": "standard", "filter": ["lowercase", "ga"]},
            "flat": {"tokenizer": "whitespace", "filter": ["lowercase", "fa"]},
            "after": {"tokenizer": "standard", "filter": ["lowercase", "en", "asciifolding", "gb"]},
            "stems": {"tokenizer": "standard", "filter": ["lowercase", "gb", "porter_stem"]},
            "first": {"tokenizer": "standard", "filter": ["lowercase", "one"]},
            # Not `ga` before `gb`: there, Elasticsearch leaves out the rules of `gb` with words that `ga` knows.
            "two": {"tokenizer": "standard", "filter": ["lowercase", "fa", "gb"]},
        }}},
    "mappings": {"properties": {a: {"type": "text", "search_analyzer": a} for a in ("graph", "flat", "after", "stems", "first")}},
}
ANALYZERS = list(index["settings"]["analysis"]["analyzer"])
FIELDS = list(index["mappings"]["properties"])


def query():
    f, t = dice.choice(FIELDS), phrase(5)
    return dice.choice([
        lambda: {"match": {f: t}},
        lambda: {"match": {f: {"query": t, "operator": "and"}}},
        lambda: {"match": {f: {"query": t, "minimum_should_match": dice.choice(["2", "75%", "-1"])}}},
        lambda: {"match_phrase": {f: t}},
        lambda: {"match_phrase": {f: {"query": t, "slop": 2}}},
        lambda: {"match_phrase_prefix": {f: t}},
        lambda: {"match_bool_prefix": {f: t}},
        lambda: {"multi_match": {"query": t, "fields": dice.sample(FIELDS, 2), "type": dice.choice(["best_fields", "most_fields", "phrase"])}},
        lambda: {"query_string": {"query": f'{t.replace("-", " ")} "{phrase()}"', "default_field": f}},
        lambda: {"simple_query_string": {"query": t, "fields": [f]}},
    ])()


both("DELETE", "/diff_syn")
for s in SETS:
    both("DELETE", f"/_synonyms/{s}")
    both("PUT", f"/_synonyms/{s}", {"synonyms_set": []})
for st, r in both("PUT", "/diff_syn", index):
    assert st == 200, r
docs = "".join(f'{{"index":{{"_id":"{i}"}}}}\n' + json.dumps({a: t for a in FIELDS}) + "\n"
               for i, t in ((i, " ".join(dice.choices(WORDS, k=dice.randint(1, 8)))) for i in range(200)))
for st, r in both("POST", "/diff_syn/_bulk?refresh=true", docs.encode()):
    assert st == 200 and not r["errors"], r

seen, bad = Counter(), 0


def differs(what, a, b):
    global bad
    seen[what, "different"] += 1
    bad += 1
    if bad <= 15:
        print(f"{what}\n  es   {str(a)[:600]}\n  pudu {str(b)[:600]}")


for n in range(count):
    m, path, body = change()
    (s1, a), (s2, b) = both(m, path, body)
    seen["change", s1] += 1
    about = lambda s, r: (s, r.get("result") if s < 300 else r["error"]["reason"].split(":")[0])
    if about(s1, a) != about(s2, b):
        differs(f"{m} {path} {body}", (s1, a), (s2, b))
    for s in SETS:
        x, y = both("GET", f"/_synonyms/{s}")
        if x != y:
            differs(f"set {s} after {m} {path} {body}", x, y)
    for a in ANALYZERS:
        t = phrase(6)
        x, y = both("POST", "/diff_syn/_analyze", {"analyzer": a, "text": t})
        seen["words", "all"] += 1
        # Those in the same place have no order.
        place = lambda r: sorted((t["position"], t.get("positionLength", 1), t["token"], t["type"], t["start_offset"], t["end_offset"]) for t in r[1].get("tokens", []))
        if x[0] != y[0] or place(x) != place(y):
            differs(f"{a} of {t!r} after {m} {path} {body}", x, y)
    for _ in range(6):
        q = query()
        x, y = both("POST", "/diff_syn/_search", {"query": q, "size": 300, "_source": False})
        seen["searches", "all"] += 1
        if x[0] != y[0]:
            differs(q, x, y)
        elif x[0] == 200:
            p, q2 = ({h["_id"]: h["_score"] for h in r[1]["hits"]["hits"]} for r in (x, y))
            seen["searches", "that find something"] += bool(p)
            if p.keys() != q2.keys() or any(close(p[i], q2[i], 1e-5) for i in p):
                left = {i: (p.get(i), q2.get(i)) for i in p.keys() | q2.keys() if i not in p or i not in q2 or close(p[i], q2[i], 1e-5)}
                differs(f"{q} ({len(p)} and {len(q2)} documents)", dict(list(left.items())[:5]), both("GET", f"/_synonyms/{SETS[0]}")[1])
both("DELETE", "/diff_syn")
for s in SETS:
    both("DELETE", f"/_synonyms/{s}")
for k, v in sorted(seen.items(), key=str):
    print(*k, v)
sys.exit(bad > 0)
