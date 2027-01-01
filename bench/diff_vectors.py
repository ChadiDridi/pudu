#!/usr/bin/env python3
"""Asks Elasticsearch and Pudu for the words of random documents (`_termvectors`, `_mtermvectors`) and compares every word,
place and count.

    diff_vectors.py http://127.0.0.1:19420 http://127.0.0.1:19430 [how many]

SEED=n makes other documents and requests, SHOW=n shows that many differences (5). What is known to differ is not asked, or
left out of the answers: payloads, fields of the type `flattened`, `null_value` and `ignore_above`, objects of `nested`
fields of documents in no index or with a `term_vector`, places after stop words at the end of a value, and how well words
in no document fit a `filter`, see docs/ANALYSIS.md.
"""
import json
import os
import random
import sys
from collections import Counter
from concurrent.futures import ThreadPoolExecutor

from compare import call

es, pudu = sys.argv[1:3]
MANY = int(sys.argv[3]) if len(sys.argv) > 3 else 1500
SHOW = int(os.environ.get("SHOW", "5"))
rnd = random.Random(int(os.environ.get("SEED", "1")))
WORDS = ("red blue Green QUICK slow fox-trot dog's houses running naïve €uro 😀 日本語 3.14 10.0.0.1 foo_bar a@b.de the and "
         "Straße ÉTÉ x1y2 wi-fi Wi.Fi o'clock to be or not running-dogs").split()
GAPS = [" ", " ", " ", "  ", ", ", ". ", "\n", " - ", "... ", "/"]
ANALYZERS = ["standard", "simple", "whitespace", "stop", "keyword", "english", "german", "french", "cjk", "pattern", "syn", "gram",
             "edge", "shing", "path", "strip"]
ANALYSIS = {
    "analyzer": {
        "syn": {"tokenizer": "whitespace", "filter": ["lowercase", "syn"]},
        "gram": {"tokenizer": "standard", "filter": ["lowercase", "gram"]},
        "edge": {"tokenizer": "edge"}, "shing": {"tokenizer": "standard", "filter": ["shingle"]},
        "path": {"tokenizer": "path_hierarchy"}, "strip": {"tokenizer": "standard", "char_filter": ["html_strip"]},
    },
    "filter": {"syn": {"type": "synonym", "synonyms": ["quick,fast", "dog's => hound, dog"]},
               "gram": {"type": "ngram", "min_gram": 2, "max_gram": 3}},
    "tokenizer": {"edge": {"type": "edge_ngram", "min_gram": 1, "max_gram": 4, "token_chars": ["letter"]}},
}
VECTORS = ["no", "yes", "with_positions", "with_offsets", "with_positions_offsets"]


def text(kept=True, **more):
    d = {"type": "text", "analyzer": rnd.choice(ANALYZERS), **more}
    if rnd.random() < 0.3 and kept:
        d["term_vector"] = rnd.choice(VECTORS)
    if rnd.random() < 0.2:
        d["position_increment_gap"] = rnd.choice([0, 1, 7])
    elif rnd.random() < 0.2 and "term_vector" not in d:
        d["index_options"] = rnd.choice(["docs", "freqs", "positions", "offsets"])
    return d


TEXTS = {f"t{i}": text(fields={"raw": {"type": "keyword"}, "std": {"type": "text"}}) for i in range(8)}
AGAIN = [t for t, d in TEXTS.items() if d.get("term_vector", "no") == "no"]
PROPERTIES = {
    **TEXTS, "k": {"type": "keyword"}, "low": {"type": "keyword", "normalizer": "lowercase"},
    "say": {"type": "search_as_you_type"}, "mot": {"type": "match_only_text"}, "n": {"type": "integer"},
    "from": {"type": "text", "copy_to": "to"}, "to": {"type": "text"},
    "o": {"properties": {"t": text(), "k": {"type": "keyword"}}},
    "l": {"type": "nested", "properties": {"t": text(kept=False), "k": {"type": "keyword"}}},
}
FIELDS = [f"{t}{s}" for t in TEXTS for s in ("", ".raw", ".std")] + [
    "k", "low", "say", "say._2gram", "say._index_prefix", "mot", "from", "to", "o.t", "o.k", "l.t", "l.k"]


def words(most):
    l = [rnd.choice(WORDS) for _ in range(rnd.randint(1, most))]
    return "".join(w + rnd.choice(GAPS) for w in l).strip() if rnd.random() < 0.8 else "".join(w + rnd.choice(GAPS) for w in l)


def some(most=8, kept=False):
    """One or more values. Where Elasticsearch has to cut them up again, it forgets what is after the last word of a value."""
    if rnd.random() < 0.6:
        return words(most)
    return [words(most) + ("" if kept else " at end") for _ in range(rnd.randint(1, 3))]


def doc(alone=False):
    d = {t: some(kept=not alone and TEXTS[t].get("term_vector", "no") != "no") for t in TEXTS if rnd.random() < 0.7}
    for f in ("k", "low", "say", "mot", "from", "n"):
        if rnd.random() < 0.6:
            d[f] = rnd.randint(1, 9) if f == "n" else some(3)
    for f in ("o", "l"):
        if rnd.random() < 0.6:
            d[f] = [{"t": words(4) + " at end", "k": some(1)} for _ in range(rnd.randint(1, 3))]
    return d


def options():
    b = {}
    if rnd.random() < 0.9:
        b["fields"] = rnd.choice([["*"], ["t*"], ["*.raw", "k"], rnd.sample(FIELDS, 3), rnd.sample(FIELDS, 6)])
    for k in ("offsets", "positions", "field_statistics", "term_statistics"):
        if rnd.random() < 0.4:
            b[k] = rnd.random() < 0.6
    if rnd.random() < 0.15 and len(AGAIN) > 1 and "fields" in b:
        b["per_field_analyzer"] = {f: rnd.choice(ANALYZERS) for f in rnd.sample(AGAIN, 2)}
    if rnd.random() < 0.3:
        b["filter"] = {k: rnd.randint(1, 4) for k in rnd.sample(
            ["min_term_freq", "max_term_freq", "min_doc_freq", "max_doc_freq", "min_word_length", "max_word_length"], 2)}
        if rnd.random() < 0.7:
            b["filter"]["max_num_terms"] = rnd.choice([1, 3, 10, 1000])
        # Words in no document are left out of the answers below, and those of other analyzers can be such words.
        b["term_statistics"] = True
        if "per_field_analyzer" in b:
            b["filter"]["max_num_terms"] = 1000
    return b


def request():
    if rnd.random() < 0.15:
        l = [{"_id": str(rnd.randint(1, DOCS + 5)), **options()} for _ in range(rnd.randint(1, 5))]
        b = {"docs": l}
        if rnd.random() < 0.4:
            b["ids"] = [str(rnd.randint(1, DOCS)) for _ in range(3)]
            b["parameters"] = options()
        return "/tvr/_mtermvectors", b
    if rnd.random() < 0.3:
        b = {"doc": doc(alone=True), "fields": rnd.sample(FIELDS, 6), **options()}
        if "filter" in b:
            b["filter"]["max_num_terms"] = 1000
        return "/tvr/_termvectors", b
    return f"/tvr/_termvectors/{rnd.randint(1, DOCS + 2)}", options()


def plain(v):
    if isinstance(v, dict):
        # Elasticsearch answers ids in any order.
        if "docs" in v:
            v["docs"].sort(key=lambda d: (d["_id"], json.dumps(d.get("term_vectors"), sort_keys=True)))
        return {k: plain(x) for k, x in v.items() if k not in ("took", "payload")}
    return [plain(x) for x in v] if isinstance(v, list) else v


def known(q, r):
    """An answer without what is known to differ."""
    asked = [*q["docs"], *([q.get("parameters", {})] * 3)] if "docs" in q else [q]
    for d, o in zip(r.get("docs", [r]), asked):
        fields = d.get("term_vectors", {})
        if "doc" in o:
            for f in ("l.t", "l.k"):
                fields.pop(f, None)
        if "filter" in o:
            for f in fields.values():
                f["terms"] = {w: x for w, x in f["terms"].items() if "doc_freq" in x}
    return r


def differ(a, b, at=""):
    """The first place where two answers differ."""
    if isinstance(a, dict) and isinstance(b, dict):
        for k in [*a, *(k for k in b if k not in a)]:
            if k not in a or k not in b:
                return f"{at}/{k}: only in {'Pudu' if k not in a else 'Elasticsearch'}"
            if d := differ(a[k], b[k], f"{at}/{k}"):
                return d
    elif isinstance(a, list) and isinstance(b, list) and len(a) == len(b):
        return next(filter(None, (differ(x, y, f"{at}[{i}]") for i, (x, y) in enumerate(zip(a, b)))), None)
    elif a != b:
        return f"{at}: {json.dumps(a, ensure_ascii=False)[:200]} | {json.dumps(b, ensure_ascii=False)[:200]}"


DOCS = 60
body = {"settings": {"number_of_shards": 1, "number_of_replicas": 0, "analysis": ANALYSIS}, "mappings": {"properties": PROPERTIES}}
lines = "".join(f'{{"index":{{"_id":"{i}"}}}}\n{json.dumps(doc())}\n' for i in range(1, DOCS + 1))
for u in (es, pudu):
    call(u, "DELETE", "/tvr")
    st, r = call(u, "PUT", "/tvr", body)
    assert st == 200, r
    st, r = call(u, "POST", "/tvr/_bulk?refresh=true", lines.encode())
    assert not r["errors"], [i for i in r["items"] if i["index"]["status"] > 201][:2]
asks = [request() for _ in range(MANY)]
with ThreadPoolExecutor(8) as pool:
    a, b = (list(pool.map(lambda x, u=u: call(u, "POST", *x), asks)) for u in (es, pudu))
seen, shown, empty = Counter(), 0, 0
for (path, q), (s1, x), (s2, y) in zip(asks, a, b):
    x, y = plain(known(q, x)), plain(known(q, y))
    empty += x.get("term_vectors") == {}
    d = f"status {s1} | {s2} {str(y)[:200]}" if s1 != s2 else differ(x, y)
    seen["differ" if d else "same"] += 1
    if d and shown < SHOW:
        shown += 1
        print(f"{path} {json.dumps(q, ensure_ascii=False)[:600]}\n    {d}")
print(f"{MANY} requests, {dict(seen)}, {empty} without any words, {Counter(s for s, _ in a)}")
