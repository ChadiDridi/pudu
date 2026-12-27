#!/usr/bin/env python3
"""Searches for words in texts, in Elasticsearch and in Pudu, and compares what is found and how much it counts.

    diff_text.py http://127.0.0.1:19420 http://127.0.0.1:19430 [only names with this]

With CACHE=file, what Elasticsearch says is kept there. KEEP=1 uses the index that is already in Pudu, SCORES=0
only compares what is found, SHOW=n shows that many differences of each kind. SEED=n makes other queries.
KNOWN=1 shows what is different on purpose. With HIGHLIGHT=whole, HIGHLIGHT=any (words of all fields) or
HIGHLIGHT=cut (fragments), what is highlighted in the best hits is compared, not the scores.

INDEX=name is the index that is made (texts). PARTS=n loads the documents in so many parts, each of them refreshed.
LOADED=1 leaves the documents of both servers as they are. With SHARDS=n the index has so many of them, where the
scores depend on which documents are together, so this needs SCORES=0.

DOCS=n makes so many documents (400). With GOLDEN=file, documents, queries of each kind and what Elasticsearch says
about them are written into a file, which `tests/texts.rs` reads. It was made with DOCS=50, with and without
HIGHLIGHT=cut.
"""
import json, re
import os
import pickle
import random
import sys
from collections import Counter
from concurrent.futures import ThreadPoolExecutor

from compare import call

es, pudu = sys.argv[1:3]
only = sys.argv[3] if len(sys.argv) > 3 else ""
scores = os.environ.get("SCORES", "1") == "1"
HIGHLIGHT = os.environ.get("HIGHLIGHT")
rnd = random.Random(7)

ANALYSIS = {
    "filter": {
        "syn": {"type": "synonym", "synonyms": ["quick,fast", "sofa => couch,settee", "tv, telly"]},
        "graph": {"type": "synonym_graph", "synonyms": ["ny,new york", "wifi,wi fi network", "quick,fast", "usa,united states of america"]},
        "parts": {"type": "word_delimiter_graph", "catenate_all": True, "preserve_original": True},
        "grams": {"type": "edge_ngram", "min_gram": 1, "max_gram": 6},
    },
    "analyzer": {
        "syn": {"tokenizer": "standard", "filter": ["lowercase", "syn"]},
        "graph": {"tokenizer": "standard", "filter": ["lowercase", "graph"]},
        "parts": {"tokenizer": "whitespace", "filter": ["parts", "lowercase", "flatten_graph"]},
        "parts_search": {"tokenizer": "whitespace", "filter": ["parts", "lowercase"]},
        "stop": {"type": "standard", "stopwords": ["the", "a", "of", "and"]},
        "grams": {"tokenizer": "standard", "filter": ["lowercase", "grams"]},
        "fold": {"tokenizer": "standard", "filter": ["lowercase", "asciifolding"]},
    },
    "normalizer": {"low": {"type": "custom", "filter": ["lowercase", "asciifolding"]}},
}
TEXT = {
    "t": {"type": "text"},
    "e": {"type": "text", "analyzer": "english"},
    "sy": {"type": "text", "analyzer": "syn"},
    "sg": {"type": "text", "analyzer": "standard", "search_analyzer": "graph"},
    "wd": {"type": "text", "analyzer": "parts", "search_analyzer": "parts_search"},
    "st": {"type": "text", "analyzer": "stop"},
    "sq": {"type": "text", "analyzer": "standard", "search_analyzer": "stop", "search_quote_analyzer": "standard"},
    "eg": {"type": "text", "analyzer": "grams", "search_analyzer": "standard"},
    "fo": {"type": "text", "analyzer": "fold"},
    "ip": {"type": "text", "index_prefixes": {}, "analyzer": "stop"},
    "ip1": {"type": "text", "index_prefixes": {"min_chars": 1, "max_chars": 3}, "index_options": "docs"},
    "iph": {"type": "text", "index_phrases": True, "analyzer": "stop"},
    "iy": {"type": "text", "index_phrases": True, "analyzer": "syn", "index_prefixes": {}},
    "s": {"type": "search_as_you_type"},
    "s4": {"type": "search_as_you_type", "analyzer": "stop", "max_shingle_size": 4},
    "m": {"type": "match_only_text"},
    "bo": {"type": "text", "similarity": "boolean"},
    "cu": {"type": "text", "similarity": "own", "analyzer": "syn"},
    "nf": {"type": "text", "index_options": "docs"},
    "fr": {"type": "text", "index_options": "freqs"},
    "nn": {"type": "text", "norms": False},
    "g0": {"type": "text", "position_increment_gap": 0},
}
WORD = {
    "k": {"type": "keyword"},
    "kn": {"type": "keyword", "normalizer": "low"},
    "kw": {"type": "keyword", "split_queries_on_whitespace": True},
}
OTHER = {"u": {"type": "text"}, "n": {"type": "long"}, "db": {"type": "double"}, "d": {"type": "date"}, "b": {"type": "boolean"}, "i": {"type": "ip"}, "c": {"type": "constant_keyword", "value": "steady"},
         "o": {"properties": {"t": {"type": "text"}, "k": {"type": "keyword"}}}, "mf": {"type": "text", "fields": {"raw": {"type": "keyword"}, "en": {"type": "text", "analyzer": "english"}}}}
MAPPINGS = {"properties": {**TEXT, **WORD, **OTHER}}
SETTINGS = {"index": {"number_of_shards": int(os.environ.get("SHARDS", 1)), "number_of_replicas": 0, "refresh_interval": -1}, "analysis": ANALYSIS, "similarity": {"own": {"type": "BM25", "k1": 0.6, "b": 0.3, "discount_overlaps": False}}}

COMMON = "the a of and quick brown fox jumps over lazy dog new york city ny wifi wi fi network sofa couch settee tv telly fast usa united states america".split()
RARE = "foxes jumping jumped cities running runner run runs Wi-Fi XL500 PowerShot2000 O'Neil's café naïve Straße quack quicker quicken quickly brow crown error errors timeout time-out connection connected 192.168.0.1 /api/v1/users john.doe@example.com 42 3.14 state stated 東京 京都 Ёлка 👍 QUICK Brown FOX".split()


def words(n):
    return [rnd.choice(COMMON) if rnd.random() < 0.75 else rnd.choice(RARE) for _ in range(n)]


def text():
    n = rnd.choice([0, 1, 1, 2, 3, 3, 4, 5, 6, 8, 10, 15, 30, 60, 41, 200, 1000] if rnd.random() < 0.3 else [1, 2, 3, 4, 5, 6, 8, 12])
    l = words(n)
    if HIGHLIGHT:
        # Sentences, brackets and quotes, and what looks like the end of a sentence but is none.
        for i in range(len(l)):
            x = rnd.random()
            if x < 0.12:
                l[i] += rnd.choice([".", ".", "!", "?", "...", ".)", ".\"", "\n", ".\n", " -", "。"])
                l[i + 1 : i + 2] = [w[:1].upper() + w[1:] for w in l[i + 1 : i + 2]]
            elif x < 0.2:
                l[i] = rnd.choice(["%s,", "(%s)", "\"%s\"", "%s:", "%s.", "<%s>", "%s & co", "'%s'", "%s;", " %s", "-%s", "e.g. %s", "%s/"]) % l[i]
    return " ".join(l)


docs, short_docs = [], []
for i in range(int(os.environ.get("DOCS", 400))):
    v = text() if rnd.random() < 0.75 else [text() for _ in range(rnd.randint(0, 4))]
    short = v if isinstance(v, list) else " ".join(v.split()[:3])
    d = {**{f: v for f in TEXT}, **{f: short for f in WORD}, "u": text(), "n": i % 50, "db": i / 4, "d": f"2024-01-{i % 28 + 1:02}", "b": i % 3 == 0, "i": f"10.0.{i % 4}.{i % 250}", "o": [{"t": text(), "k": rnd.choice(COMMON)} for _ in range(rnd.randint(0, 3))], "mf": text(), "c": "steady"}
    if rnd.random() < 0.1:
        for f in ("t", "u", "k", "b", "n"):
            if rnd.random() < 0.5:
                del d[f]
    docs.append(d)
    # Many fields have the same text, which is only written down once.
    short_docs.append({"text": v, "word": short, "more": {k: x for k, x in d.items() if k in OTHER}, "without": [k for k in TEXT | WORD if k not in d]})


INDEX, PARTS, CHANGE = os.environ.get("INDEX", "texts"), int(os.environ.get("PARTS", 1)), os.environ.get("CHANGE") == "1"


def load(base, name=None):
    """Makes the index, in that many parts. With CHANGE some documents are written again and some deleted."""
    name = name or INDEX
    call(base, "DELETE", f"/{name}")
    s, r = call(base, "PUT", f"/{name}", {"settings": SETTINGS, "mappings": MAPPINGS})
    assert s == 200, r
    lines = [json.dumps({"index": {"_id": str(i)}}) + "\n" + json.dumps(d) + "\n" for i, d in enumerate(docs)]
    if CHANGE:
        # Every seventh gets the text of another one, every eleventh is deleted.
        lines += [json.dumps({"index": {"_id": str(i)}}) + "\n" + json.dumps(docs[-i - 1]) + "\n" for i in range(0, len(docs), 7)]
        lines += [json.dumps({"delete": {"_id": str(i)}}) + "\n" for i in range(0, len(docs), 11)]
    n = -(-len(lines) // PARTS)
    for i in range(0, len(lines), n):
        s, r = call(base, "POST", f"/{name}/_bulk?refresh=true", "".join(lines[i : i + n]).encode())
        assert s == 200 and not r["errors"], [x for x in r["items"] if next(iter(x.values()))["status"] > 299][:2]
    if CHANGE:
        s, r = call(base, "POST", f"/{name}/_forcemerge?max_num_segments=1", b"")
        assert s == 200, r
        call(base, "POST", f"/{name}/_refresh", b"")


rnd = random.Random(int(os.environ.get("SEED", 1)))
queries = []


def q(name, body):
    queries.append((name, body))


def one():
    return rnd.choice(COMMON) if rnd.random() < 0.7 else rnd.choice(RARE)


def some(a=1, b=4):
    """Words that are together in one of the texts, or any."""
    n = rnd.randint(a, b)
    if rnd.random() < 0.6:
        d = rnd.choice(docs)
        t = d.get("t") or d["mf"]
        l = (rnd.choice(t) if isinstance(t, list) and t else t if isinstance(t, str) else "").split()
        if l:
            i = rnd.randrange(len(l))
            return " ".join(l[i : i + n])
    return " ".join(words(n))


def cut(s):
    return s[: max(1, len(s) - rnd.randint(1, 4))]


def typo(w):
    i = rnd.randrange(len(w))
    return rnd.choice([w[:i] + w[i + 1 :], w[:i] + "x" + w[i:], w[:i] + w[i + 1 : i + 2] + w[i : i + 1] + w[i + 2 :], w[:i] + "q" + w[i + 1 :]]) or "x"


def opts(**o):
    """Some of the options with one of their values."""
    return {k: rnd.choice(v) for k, v in o.items() if rnd.random() < 0.3}


T, W = list(TEXT), list(WORD)
MSM = [1, 2, -1, "50%", "-25%", "2<75%", "1<-1 4<50%", 9, 0, "100%"]
BOOST = [2, 0.5, 1.5, 3]
for f in T + ["u", "o.t", "mf", "mf.en"]:
    for _ in range(14):
        q(f"match {f}", {"match": {f: some()}})
        q(f"match {f} options", {"match": {f: {"query": some(1, 5), **opts(operator=["and", "or", "AND"], minimum_should_match=MSM, boost=BOOST, zero_terms_query=["all", "none"], auto_generate_synonyms_phrase_query=[True, False], analyzer=["whitespace", "standard", "graph", "syn", "stop", "keyword"])}}})
        q(f"match_phrase {f}", {"match_phrase": {f: some(1, 5)}})
        q(f"match_phrase {f} options", {"match_phrase": {f: {"query": some(2, 5), **opts(slop=[1, 2, 3, 10, 50], boost=BOOST, analyzer=["whitespace", "standard", "graph", "syn", "stop"], zero_terms_query=["all"])}}})
        q(f"match_phrase_prefix {f}", {"match_phrase_prefix": {f: cut(some(1, 5))}})
    for _ in range(6):
        q(f"match_phrase_prefix {f} options", {"match_phrase_prefix": {f: {"query": cut(some(1, 4)), **opts(slop=[1, 2, 5], max_expansions=[1, 2, 10], boost=BOOST, analyzer=["graph", "syn", "stop"])}}})
        q(f"match_bool_prefix {f}", {"match_bool_prefix": {f: {"query": cut(some(1, 4)), **opts(operator=["and"], minimum_should_match=MSM, boost=BOOST, fuzziness=[1, "AUTO"], analyzer=["syn", "stop"])}}})
        q(f"match {f} fuzzy", {"match": {f: {"query": " ".join(typo(w) for w in some(1, 3).split()), "fuzziness": rnd.choice([0, 1, 2, "AUTO", "AUTO:2,4"]), **opts(prefix_length=[1, 2], max_expansions=[1, 2, 5], fuzzy_transpositions=[False], operator=["and"])}}})
        q(f"term {f}", {"term": {f: {"value": rnd.choice([one(), some(2, 3)]), **opts(boost=BOOST, case_insensitive=[True])}}})
for f in T + W + ["mf.raw", "o.k"]:
    for _ in range(5):
        q(f"terms {f}", {"terms": {f: [rnd.choice([one(), some(2, 3)]) for _ in range(rnd.randint(1, 3))]}})
        q(f"prefix {f}", {"prefix": {f: {"value": cut(rnd.choice([one(), some(1, 2)])), **opts(case_insensitive=[True], boost=BOOST)}}})
        w = one()
        p = rnd.choice([w[:2] + "*", "*" + w[-2:], w[:1] + "?" + w[2:], w[:1] + "*" + w[-1:], "?" * len(w)])
        q(f"wildcard {f}", {"wildcard": {f: {"value": p, **opts(case_insensitive=[True], boost=BOOST)}}})
        p = rnd.choice([w[:2] + ".*", ".*" + w[-2:], w[:1] + "." + w[2:], f"({w}|fox)", w[:1] + "[a-z]+", w[:2] + ".{2,3}", "~(" + w + ")", "qu.*&.*ck"])
        q(f"regexp {f}", {"regexp": {f: {"value": p, **opts(case_insensitive=[True], boost=BOOST, flags=["ALL", "NONE", "INTERSECTION|COMPLEMENT"])}}})
        q(f"fuzzy {f}", {"fuzzy": {f: {"value": typo(w), **opts(fuzziness=[0, 1, 2, "AUTO"], prefix_length=[1, 2], max_expansions=[1, 3], transpositions=[False], boost=BOOST)}}})
        a, b = sorted([one(), one()])
        q(f"range {f}", {"range": {f: {rnd.choice(["gt", "gte"]): a, rnd.choice(["lt", "lte"]): b}}})
for f in W + ["mf.raw", "o.k", "n", "db", "d", "b", "i", "c", "nope"]:
    v = {"n": lambda: rnd.choice([5, "7", 3.0]), "db": lambda: 2.5, "d": lambda: "2024-01-05", "b": lambda: rnd.choice([True, "false"]), "i": lambda: "10.0.1.1", "c": lambda: "steady"}.get(f, lambda: rnd.choice([one(), some(1, 3)]))
    for _ in range(6):
        q(f"match {f}", {"match": {f: {"query": v(), **opts(boost=BOOST, operator=["and"], fuzziness=[1], minimum_should_match=[1, 2])}}})
        q(f"match_phrase {f}", {"match_phrase": {f: v()}})
        q(f"term {f}", {"term": {f: {"value": v(), **opts(boost=BOOST, case_insensitive=[True])}}})
        q(f"match_bool_prefix {f}", {"match_bool_prefix": {f: v()}})
        q(f"match_phrase_prefix {f}", {"match_phrase_prefix": {f: v()}})
for f in T:
    q(f"exists {f}", {"exists": {"field": f}})


def fields(more=[]):
    l = rnd.sample(T + ["u", "o.t", "mf"] + more, rnd.randint(1, 4))
    return [f + (f"^{rnd.choice(BOOST)}" if rnd.random() < 0.3 else "") for f in l]


KINDS = ["best_fields", "most_fields", "cross_fields", "phrase", "phrase_prefix", "bool_prefix"]
for kind in KINDS + [None]:
    for _ in range(120):
        o = opts(operator=["and"], tie_breaker=[0.3, 1, 0], boost=BOOST, zero_terms_query=["all"])
        if kind in ("phrase", "phrase_prefix"):
            o |= opts(slop=[1, 3])
        else:
            o |= opts(minimum_should_match=MSM, **({} if kind == "cross_fields" else {"fuzziness": [1, "AUTO"]}))
        if rnd.random() < 0.1:
            o |= {"analyzer": rnd.choice(["stop", "syn", "graph"])}
        t = some(1, 4)
        q(f"multi_match {kind}", {"multi_match": {"query": cut(t) if kind in KINDS[4:] else t, "fields": fields(["k", "kn", "kw"] if rnd.random() < 0.3 else []), **({"type": kind} if kind else {}), **o}})
for _ in range(60):
    q("multi_match s", {"multi_match": {"query": cut(some(1, 4)), "type": "bool_prefix", "fields": ["s", "s._2gram", "s._3gram"], **opts(operator=["and"])}})
    q("multi_match lenient", {"multi_match": {"query": rnd.choice([some(1, 2), "5", "true", "10.0.1.1", "2024-01-05"]), "fields": rnd.sample(["t", "k", "n", "db", "d", "b", "i", "c", "u"], 4), "lenient": True, **opts(type=["most_fields", "phrase"], tie_breaker=[0.5])}})
    q("multi_match all", {"multi_match": {"query": some(1, 2), "fields": rnd.choice([["*"], ["s*"], ["m*", "u"], ["o.*"], ["nope", "t"], ["n*"]]), "lenient": True}})
    q("combined_fields", {"combined_fields": {"query": some(1, 4), "fields": [f + rnd.choice(["", "", "^2", "^3.5"]) for f in rnd.sample(["t", "u", "sg", "o.t", "mf", "fr"], rnd.randint(1, 3))], **opts(operator=["and"], minimum_should_match=MSM, boost=BOOST, zero_terms_query=["all"], auto_generate_synonyms_phrase_query=[False])}})


def clause(deep=0):
    x = rnd.random()
    w = lambda: rnd.choice([one(), some(1, 1), "wi-fi", "ny"]).replace("/", "\\/").replace(":", "\\:")
    if x < 0.5:
        c = w()
    elif x < 0.6:
        c = '"' + some(2, 3).replace('"', "") + '"' + rnd.choice(["", "~2"])
    elif x < 0.66:
        c = cut(one()).replace("/", "\\/").replace(":", "\\:") + "*"
    elif x < 0.7:
        c = typo(rnd.choice(COMMON)) + rnd.choice(["~", "~1", "~2", "~0"])
    elif x < 0.74:
        c = "/" + rnd.choice(["qu.*k", "f[ao].*", "n(y|ew)", "dog"]) + "/"
    elif x < 0.84:
        c = rnd.choice(["t:", "u:", "k:", "sg:", "e:", "n:>", "u:>="]) + rnd.choice(["quick", "fox", "ny", "5", "foxes"])
    elif x < 0.88:
        c = rnd.choice(["n:[5 TO 9]", "t:{a TO fox]", "k:[a TO *]", "_exists_:t", "t:*", "*:*", "b:true"])
    elif deep < 2:
        c = rnd.choice(["", "", "t:"]) + "(" + line(deep + 1) + ")"
    else:
        c = w()
    return rnd.choice(["", "", "", "", "", "+", "-", "NOT "]) + c + (rnd.choice(["^2", "^0.5"]) if rnd.random() < 0.1 else "")


def line(deep=0):
    out = clause(deep)
    for _ in range(rnd.randint(0, 4)):
        out += rnd.choice([" ", " ", " ", " AND ", " OR ", " && ", " || "]) + clause(deep)
    return out


def simple_line(deep=0):
    out = ""
    for _ in range(rnd.randint(1, 5)):
        x = rnd.random()
        c = one() if x < 0.6 else '"' + some(2, 3) + '"' + rnd.choice(["", "~2"]) if x < 0.7 else cut(one()) + "*" if x < 0.8 else typo(one()) + "~1" if x < 0.87 else "(" + simple_line(deep + 1) + ")" if deep < 2 else "ny"
        out += rnd.choice(["", " ", " ", " ", " + ", " | ", " -", " +", "|"]) + c
    return out


for _ in range(700):
    f = {} if rnd.random() < 0.1 else {"default_field": rnd.choice(T)} if rnd.random() < 0.4 else {"fields": fields(["k", "kn"] if rnd.random() < 0.2 else [])}
    if not f:
        f = {"fields": ["t", "u"]}
    q("query_string", {"query_string": {"query": line(), **f, **opts(default_operator=["AND", "and", "OR"])}})
    q("query_string options", {"query_string": {"query": line(), **f, **opts(default_operator=["AND"], minimum_should_match=MSM, tie_breaker=[0.4], type=["most_fields", "cross_fields", "phrase", "best_fields", "phrase_prefix", "bool_prefix"], analyzer=["stop", "syn"], phrase_slop=[1, 3], analyze_wildcard=[True], fuzziness=["AUTO", 1], fuzzy_prefix_length=[1], boost=BOOST, auto_generate_synonyms_phrase_query=[False], lenient=[True], quote_analyzer=["stop"], quote_field_suffix=[".en"])}})
    q("simple_query_string", {"simple_query_string": {"query": simple_line(), **f}})
    q("simple_query_string options", {"simple_query_string": {"query": simple_line(), **f, **opts(default_operator=["AND"], minimum_should_match=MSM, analyzer=["stop", "syn"], flags=["ALL", "NONE", "OR|AND", "PREFIX|PHRASE", "WHITESPACE|FUZZY|SLOP|NOT", "PRECEDENCE|ESCAPE|OR"], analyze_wildcard=[True], boost=BOOST, auto_generate_synonyms_phrase_query=[False], lenient=[True], fuzzy_prefix_length=[1], quote_field_suffix=[".en"])}})


def leaf():
    f = rnd.choice(T[:4] + ["u", "bo", "nn"])
    return rnd.choice([{"match": {f: some(1, 3)}}, {"term": {f: one()}}, {"match_phrase": {f: some(2, 2)}}, {"term": {"b": True}}, {"range": {"n": {"gte": 10, "lt": 30}}}, {"term": {"k": one()}}, {"prefix": {f: cut(one())}}, {"match_all": {}}, {"terms": {"n": [1, 2, 3]}}, {"exists": {"field": "u"}}])


def tree(deep=0):
    if deep > 1 or rnd.random() < 0.3:
        return leaf()
    x = rnd.random()
    l = lambda n: [tree(deep + 1) for _ in range(rnd.randint(1, n))]
    if x < 0.7:
        b = {k: l(3) for k in ("must", "should", "filter", "must_not") if rnd.random() < 0.5}
        return {"bool": {**b, **opts(minimum_should_match=MSM, boost=BOOST)}}
    if x < 0.85:
        return {"dis_max": {"queries": l(3), **opts(tie_breaker=[0.3, 1], boost=BOOST)}}
    if x < 0.92:
        return {"constant_score": {"filter": tree(deep + 1), **opts(boost=BOOST)}}
    return {"boosting": {"positive": tree(deep + 1), "negative": leaf(), "negative_boost": 0.3}}


for _ in range(500):
    q("tree", tree())
for bad in (
    {"match": {"t": {"query": "x", "nope": 1}}}, {"match": {"t": {"query": "x", "analyzer": "nope"}}}, {"match": {"t": {"query": "x", "operator": "nope"}}}, {"match": {"t": {"query": "x", "fuzziness": "nope"}}}, {"match": {"t": {"query": "x", "zero_terms_query": "nope"}}}, {"match": {"t": {"query": "x", "prefix_length": -1}}},
    {"match": {"t": {"query": "x", "max_expansions": 0}}}, {"match_phrase": {"t": {"query": "x", "slop": -1}}}, {"match_phrase": {"t": {"query": "x", "operator": "and"}}}, {"match_phrase_prefix": {"t": {"query": "x", "max_expansions": -1}}}, {"match": {}}, {"match": {"t": {}}}, {"match": {"t": "x", "u": "y"}}, {"match": {"t": ["x"]}}, {"match": {"t": None}},
    {"multi_match": {"query": "x", "type": "nope"}}, {"multi_match": {"fields": ["t"]}}, {"multi_match": {"query": "x", "fields": ["t"], "type": "phrase", "fuzziness": 1}}, {"multi_match": {"query": "x", "fields": ["t"], "type": "cross_fields", "fuzziness": 1}}, {"multi_match": {"query": "x", "fields": ["t^x"]}}, {"multi_match": {"query": "x", "fields": ["t"], "slop": 1, "type": "bool_prefix"}},
    {"combined_fields": {"query": "x", "fields": ["t", "e"]}}, {"combined_fields": {"query": "x", "fields": ["t", "k"]}}, {"combined_fields": {"query": "x", "fields": ["t^0.5"]}}, {"combined_fields": {"query": "x"}}, {"combined_fields": {"query": "x", "fields": []}}, {"combined_fields": {"query": "x", "fields": ["t", "bo"]}},
    {"query_string": {"query": "a AND"}}, {"query_string": {"query": "(a"}}, {"query_string": {"query": "a:"}}, {"query_string": {"query": "\"a"}}, {"query_string": {"query": "[a TO"}}, {"query_string": {"query": "a", "nope": 1}}, {"query_string": {"query": "*a", "allow_leading_wildcard": False}}, {"query_string": {"fields": ["t"]}}, {"query_string": {"query": "a", "default_operator": "x"}}, {"query_string": {"query": "a", "type": "x"}},
    {"simple_query_string": {"query": "a", "flags": "NOPE"}}, {"simple_query_string": {"query": "a", "nope": 1}}, {"simple_query_string": {"fields": ["t"]}}, {"fuzzy": {"t": {"value": "a", "fuzziness": 3}}}, {"fuzzy": {"n": {"value": "1"}}}, {"prefix": {"n": "1"}}, {"wildcard": {"n": "1*"}}, {"regexp": {"t": {"value": "["}}}, {"regexp": {"t": {"value": "a", "flags": "NOPE"}}}, {"regexp": {"n": "1.*"}},
    {"bool": {"must": {"match": {"t": "fox"}}, "nope": 1}}, {"bool": {}}, {"bool": {"minimum_should_match": "x", "should": [{"match_all": {}}]}}, {"dis_max": {}}, {"dis_max": {"queries": []}}, {"terms": {"t": "x"}}, {"term": {"t": ["x"]}}, {"match_bool_prefix": {"t": {"query": "x", "slop": 1}}}, {"match_phrase": {"n": "x"}}, {"match_phrase_prefix": {"n": 1}},
):
    q("wrong " + json.dumps(bad), bad)

for _ in range(60):
    # Without a list of fields, words that start with such a sign are a range.
    f = rnd.choice([{"default_field": rnd.choice(T)}, {"default_field": rnd.choice(T)}, {"fields": fields()}])
    signs = rnd.choice(["", "", "", "a ", "NOT "]) + rnd.choice(["<", ">", "<=", ">=", "< "])
    q("query_string signs", {"query_string": {"query": signs + some(1, 3).replace("/", "\\/") + rnd.choice(["", "", "", "~", "^2", " AND ny", " -fox"]), **f}})

# Queries that were answered wrongly at some time.
for line in open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "texts.ndjson")):
    q("again " + line.strip()[:60], json.loads(line))

queries = [x for x in queries if only in x[0]]
file = os.environ.get("CACHE")
cache = pickle.load(open(file, "rb")) if file and os.path.exists(file) else {}
if not cache and not os.environ.get("LOADED"):
    load(es)
    call(es, "POST", f"/{INDEX}/_forcemerge?max_num_segments=1")
if not os.environ.get("KEEP"):
    load(pudu)

SIZE = 10 if HIGHLIGHT else 500


def shown(x):
    """What is to be highlighted for a query, always the same for the same one."""
    r = random.Random(json.dumps(x) + str(HIGHLIGHT))
    o = {"fields": {"*": {}, "s": {}, "s4": {}}, "number_of_fragments": 0}
    if HIGHLIGHT == "any":
        o["require_field_match"] = False
    if HIGHLIGHT == "cut":
        o["number_of_fragments"] = r.choice([1, 1, 2, 3, 5, 5, 100])
        o["fragment_size"] = r.choice([100, 100, 1, 10, 20, 30, 50, 150, 400, 0])
        for k, v in dict(order=["score"], boundary_scanner=["word", "sentence"], require_field_match=[False], no_match_size=[1, 20, 100], max_analyzed_offset=[10, 100], encoder=["html"]).items():
            if r.random() < 0.15:
                o[k] = r.choice(v)
    return o


def ask(base, l):
    more = lambda x: {"highlight": shown(x)} if HIGHLIGHT else {}
    b = "".join("{}\n" + json.dumps({"size": SIZE, "_source": False, "track_total_hits": True, "query": x, **more(x)}) + "\n" for x in l)
    s, r = call(base, "POST", f"/{INDEX}/_msearch", b.encode())
    if s != 200 and len(l) > 1:
        # One that cannot be read spoils all.
        return [x for q in l for x in ask(base, [q])]
    if s != 200 and "root_cause" in r.get("error", {}):
        c = r["error"]["root_cause"][0]
        return [(s, c["type"], c["reason"])]
    if s != 200:
        return [(s, json.dumps(r)[:300], "")] * len(l)
    out = []
    for x in r["responses"]:
        if "error" in x:
            e = x["error"]
            c = e.get("root_cause") or [e]
            out.append((x.get("status", 0), c[0]["type"], c[0]["reason"]))
        elif HIGHLIGHT:
            out.append((200, 0, [(h["_id"], h.get("highlight", {})) for h in x["hits"]["hits"]]))
        else:
            out.append((200, x["hits"]["total"]["value"], [(h["_id"], h["_score"]) for h in x["hits"]["hits"]]))
    return out


def batch(l):
    new = [x for _, x in l if json.dumps(x) not in cache]
    for x, a in zip(new, ask(es, new) if new else []):
        cache[json.dumps(x)] = a
    return list(zip(l, [cache[json.dumps(x)] for _, x in l], ask(pudu, [x for _, x in l])))


def turned(q):
    """The same query with its words in the opposite order, if it is only a list of words."""
    (name, body), = q.items()
    if name not in ("match", "multi_match", "query_string", "simple_query_string"):
        return None
    inner = body if "query" in body else next(iter(body.values()))
    words = inner["query"] if isinstance(inner, dict) else inner
    if not isinstance(words, str) or not re.fullmatch(r"[\w~.' ]+", words) or re.search(r"\b(AND|OR|NOT)\b", words):
        return None
    words = " ".join(reversed(words.split()))
    if inner is body:
        return {name: {**body, "query": words}}
    f = next(iter(body))
    return {name: {f: {**inner, "query": words} if isinstance(inner, dict) else words}}


expected = Counter()


def known(q, a, b):
    """Why this is not the same on purpose, if it is."""
    s = json.dumps(q, ensure_ascii=False)
    if HIGHLIGHT and a[0] == 400 and b[0] == 200 and "was indexed without offsets, cannot highlight" in a[2]:
        return "not highlighted by Elasticsearch: what fields for starts and phrases found"
    if a[0] == 500 and b[0] != 500:
        return "Elasticsearch fails with 500"
    if a[0] == b[0] == 400 and '"fields"' in s and all(x[2].startswith("failed to create query") for x in (a, b)):
        return "another one of the fields is complained about"
    if a[0] == b[0] == 400 and "is never closed" in b[2] and a[2].startswith("failed to create query"):
        return "two things are wrong, and the other one is complained about"
    if a[0] == 200 and b[0] == 400 and '\\"' in s and '"syn"' in s and "without position data" in b[2]:
        return "a phrase with synonyms is only refused there if a document comes that far"
    if a[0] == 400 and b[0] == 200 and "cross_fields" in s and re.search("without position data|Can only use phrase queries", a[2]):
        return "cross_fields over fields with and without places, where names decide there"
    if a[0] == 400 and b[0] == 200 and "Can only use span prefix queries on text fields" in a[2] and "[match_only_text]" in a[2]:
        return "starts of words after several words for one in match_only_text, which fails there"
    if "👍" in s and ("prefix" in s or "👍*" in s):
        return "the length of a start is counted in the units of Java there"
    if a[0] != 200 or b[0] != 200:
        return None
    x, y = ({i for i, _ in r[2]} for r in (a, b))
    if '"s4' in s and x <= y and ("phrase" in s or '\\"' in s) and re.search(r"\b(the|of|and|a)\W*\"", s, re.I):
        return "a phrase in search_as_you_type that ends with a stop word is not found there"
    # The same word found by two fuzzy words counts as often as one of them says. Which one that is changes there
    # when Elasticsearch is started again. Here it is the first one.
    if x == y and re.search("fuzziness|~", s) and (other := turned(q)) and not differ(q, a, ask(pudu, [other])[0]):
        return "a word found by two fuzzy words, where chance decides there"
    return None


def marks(v):
    """A text without tags, and where there are any."""
    out, at = set(), 0
    for i, part in enumerate(re.split("</?em>", v)):
        if i % 2:
            out.add((at, at + len(part)))
        at += len(part)
    return re.sub("</?em>", "", v), out


def within(l, m):
    """Whether all that is marked in some values is so in others as well."""
    m = iter([marks(v) for v in m or []])
    fits = lambda s, a, t, b: s == t and all(any(x[0] <= y[0] and y[1] <= x[1] for x in b) for y in a)
    return all(any(fits(*marks(v), *w) for w in m) for v in l or [])


def twice_not(q, inside=False):
    """Whether something must not match in what must not match."""
    if isinstance(q, dict):
        return any(inside and k == "must_not" or twice_not(v, inside or k == "must_not") for k, v in q.items())
    if isinstance(q, list):
        return any(twice_not(v, inside) for v in q)
    return isinstance(q, str) and bool(re.search(r"(NOT |[-!]) ?\(.*(NOT |[ (][-!])", q))


def whole(base, q, i, f):
    """The whole texts of a field of one document with what is highlighted when only pieces were asked for."""
    o = {k: v for k, v in shown(q).items() if k in ("require_field_match", "max_analyzed_offset")}
    body = {"query": {"bool": {"must": [q], "filter": [{"ids": {"values": [i]}}]}}, "_source": False, "highlight": {**o, "number_of_fragments": 0, "fields": {f: {}}}}
    s, r = call(base, "POST", f"/{INDEX}/_search", json.dumps(body).encode())
    assert s == 200, r
    return r["hits"]["hits"][0].get("highlight", {}).get(f)


def other_marks(q, f, m, n, loose):
    """Why something else is highlighted in a field, if that is on purpose. `loose` if words of all fields are."""
    if "\\u0000" in json.dumps([m, n]):
        return "a phrase that goes from one value of a list to the next"
    parts, asked = ("ip", "ip1", "iph", "iy", "s", "s4"), json.dumps(q)
    asks = lambda names: re.search(rf'"({names})[."^]|\\b({names}):|"\\*"', asked)
    if within(m, n) and (f in parts or loose and asks("|".join(parts))):
        return "not highlighted by Elasticsearch: what fields for starts and phrases found"
    if within(n, m) and loose and asks("m") and re.search(r'phrase|\\"', asked):
        return "phrases in match_only_text, of which each word is marked everywhere there"
    if within(m, n) and loose and re.search(r'cross_fields|/|"regexp"', asked):
        return "blended words and patterns beside a phrase, which are not seen there"
    if within(m, n) and shown(q).get("max_analyzed_offset"):
        return "a query that matches the whole text, but not the start that alone is read there"
    if within(m, n) and twice_not(q):
        return "words are not seen there in what must not match, so that nothing or less seems to match"
    if within(n, m) and re.search(r"prefix|fuzz|~|\*|max_expansions", asked):
        return "starts and similar words that the text has, but that are not among the first ones of the index"
    return None


def other_cut(q, f, values, loose):
    """Why other pieces of a field are shown although the same words are highlighted, if that is on purpose."""
    asked = json.dumps(q)
    if any(re.search(r"\.\W*👍", re.sub("</?em>", "", v)) for v in values or []):
        return "a sentence that starts with a symbol, where Java has the break before the last full stop"
    if re.search("fuzz|~", asked):
        return "similar words, which are looked for in the text once more there and then count differently"
    if f == "wd" and re.search(r"prefix|range|\*|[\[{].* TO ", asked):
        return "words that start in the same place, where chance decides which one comes first there"
    if loose and re.search(r'phrase_prefix|\*\\"', asked):
        return "a start at the end of a phrase, which counts twice there if each word is marked"
    if loose and re.search(r'"(ip|ip1|iph|iy|s|s4)[."^]', asked):
        return "what fields for starts and phrases found, looked for in others"
    return None


def differ(q, a, b):
    if a[0] != b[0]:
        return f"status {a[0]} and {b[0]}: {str((b if b[0] != 200 else a)[1:])[:300]}"
    if a[0] != 200:
        # Pudu does not say where in the request something is wrong.
        said = re.sub(r"^\[\d+:\d+\] |at \d+:\d+ ", "", a[2])
        return None if a[1] == b[1] and b[2].startswith(said) else f"error {a[1:]} and {b[1:]}"
    x, y = dict(a[2]), dict(b[2])
    if HIGHLIGHT:
        for i in sorted(x.keys() & y.keys(), key=int):
            for f in sorted(x[i].keys() | y[i].keys()):
                m, n = x[i].get(f), y[i].get(f)
                if m == n:
                    continue
                loose = shown(q).get("require_field_match") is False
                if HIGHLIGHT == "cut" and (l := whole(es, q, i, f)) != (o := whole(pudu, q, i, f)):
                    why = other_marks(q, f, l, o, loose)
                    if not why:
                        return f"other marks in document {i}, field {f}:\n    E {l}\n    P {o}"
                else:
                    why = other_marks(q, f, m, n, loose) if HIGHLIGHT != "cut" else None
                    if HIGHLIGHT == "cut":
                        why = other_cut(q, f, l, loose)
                if why:
                    expected[why] += 1
                    continue
                k = next((k for k, (v, w) in enumerate(zip(m or [], n or [])) if v != w), None)
                if k is not None:
                    at = next((j for j, (v, w) in enumerate(zip(m[k], n[k])) if v != w), min(len(m[k]), len(n[k])))
                    m, n = m[k][max(0, at - 60) : at + 80], n[k][max(0, at - 60) : at + 80]
                show = lambda v: json.dumps(v, ensure_ascii=False)[:500]
                return f"document {i}, field {f}{'' if k is None else f' at {k}'}:\n    E {show(m)}\n    P {show(n)}"
        return None
    if a[1] != b[1] or x.keys() != y.keys():
        less, more = sorted(x.keys() - y.keys(), key=int), sorted(y.keys() - x.keys(), key=int)
        return f"{a[1]} and {b[1]} found, missing {less[:6]}, too many {more[:6]}"
    if not scores:
        return None
    bad = [i for i in x if abs(x[i] - y[i]) > 2e-6 * max(1e-9, abs(x[i]))]
    if bad:
        i = max(bad, key=lambda i: abs(x[i] - y[i]) / max(1e-9, abs(x[i])))
        return f"scores of {len(bad)} in {len(x)}: {i} has {x[i]} and {y[i]}"
    if not CHANGE and [i for i, _ in a[2]] != [i for i, _ in b[2]]:
        # Neighbours in one that are not in order in the other, although their scores are not the same.
        at = {i: n for n, (i, _) in enumerate(b[2])}
        for (i, s), (j, t) in zip(a[2], a[2][1:]):
            if s == t and at[i] > at[j]:
                return f"order of {i} and {j} with the score {s}"
    return None


sys.stdout.reconfigure(errors="backslashreplace")
kinds, total, bad, other, same = Counter(), Counter(), 0, set(), {}
golden = os.environ.get("GOLDEN")
parts = [queries[i : i + 50] for i in range(0, len(queries), 50)]
with ThreadPoolExecutor(6) as pool:
    for l in pool.map(batch, parts):
        for (name, body), a, b in l:
            total[name] += 1
            d = differ(body, a, b)
            if golden and HIGHLIGHT and a[0] == b[0] == 200:
                same[json.dumps(body)] = {i: {f: l for f, l in h.items() if dict(b[2]).get(i, {}).get(f) == l} for i, h in a[2]}
            if d:
                other.add(json.dumps(body))
            why = known(body, a, b) if d and not (HIGHLIGHT and a[0] == b[0] == 200) else None
            if why:
                expected[why] += 1
                if os.environ.get("KNOWN"):
                    print(f"ON PURPOSE {json.dumps(body, ensure_ascii=False)}\n    {why}\n    {d}")
            elif d:
                bad += 1
                kinds[name] += 1
                if kinds[name] <= int(os.environ.get("SHOW", 1)):
                    print(f"DIFFERENT {name}: {json.dumps(body, ensure_ascii=False)}\n    {d}")
if golden:
    pick, had, l = random.Random(5), Counter(), []
    for name, body in pick.sample(queries, len(queries)):
        a = cache[json.dumps(body)]
        if json.dumps(body) in other or had[name] >= (1 if name.split()[0] in ("again", "wrong") else 2) or known(body, a, a) or HIGHLIGHT and len(l) >= 400:
            continue
        if HIGHLIGHT:
            # A few fields of one document. All of them would be a lot of text.
            i, h = max((same.get(json.dumps(body)) or {0: {}}).items(), key=lambda x: len(x[1]))
            if not h:
                continue
            a = (200, a[1], [(i, {f: h[f] for f in sorted(pick.sample(sorted(h), min(3, len(h))))})])
        had[name] += 1
        more = {"highlight": shown(body)} if HIGHLIGHT else {}
        said = [a[0], a[1], re.sub(r"^\[\d+:\d+\] |at \d+:\d+ ", "", a[2])] if a[0] != 200 else [200, a[1], a[2][:5]]
        l.append([{"query": body, **more}, *said])
    l = [json.dumps(x, ensure_ascii=False, separators=(",", ":")) for x in l]
    d = [json.dumps(x, ensure_ascii=False, separators=(",", ":")) for x in short_docs]
    top = json.dumps({"settings": SETTINGS, "mappings": MAPPINGS}, ensure_ascii=False)
    with open(golden, "w") as f:
        f.write(f'{{"index": {top},\n"text": {json.dumps(list(TEXT))}, "word": {json.dumps(list(WORD))},\n"docs": [\n' + ",\n".join(d) + '\n],\n"asked": [\n' + ",\n".join(l) + "\n]}\n")
    print(len(l), "written to", golden)
if file:
    pickle.dump(cache, open(file, "wb"))
for k, n in kinds.most_common(int(os.environ.get("KINDS", 0))):
    print(f"{n:5} of {total[k]:4} {k[:100]}")
for k, n in expected.most_common():
    print(f"{n:5} on purpose: {k}")
print(f"{len(queries)} queries compared, {expected.total()} different on purpose, {bad} different ({len(kinds)} of {len(total)} kinds)")
sys.exit(bad > 0)
