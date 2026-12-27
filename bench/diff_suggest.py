#!/usr/bin/env python3
"""Sends random `term`, `phrase` and `completion` suggestions to Elasticsearch and to Pudu, and compares the options, their
order and their scores.

    diff_suggest.py http://127.0.0.1:19420 http://127.0.0.1:19430 [how many]

SEED=n makes other suggestions, SHOW=n shows that many differences of each kind (3), ONLY=term asks for one kind.
"""
import json
import os
import random
import sys
from collections import Counter, defaultdict
from concurrent.futures import ThreadPoolExecutor

from compare import call

es, pudu = sys.argv[1:3]
MANY = int(sys.argv[3]) if len(sys.argv) > 3 else 1500
SHOW = int(os.environ.get("SHOW", "3"))
ONLY = os.environ.get("ONLY")
rnd = random.Random(int(os.environ.get("SEED", "1")))
INDEX = "sug_a"
FILTERS = {"three": {"type": "shingle", "min_shingle_size": 2, "max_shingle_size": 3},
           "two": {"type": "shingle", "min_shingle_size": 2, "max_shingle_size": 2}}
ANALYZERS = {"tri": {"tokenizer": "standard", "filter": ["lowercase", "three"]},
             "bi": {"tokenizer": "standard", "filter": ["lowercase", "two"]},
             "rev": {"tokenizer": "standard", "filter": ["lowercase", "reverse"]}}
CAT, GEO = {"name": "cat", "type": "category"}, {"name": "loc", "type": "geo", "precision": 5}
MAPPING = {
    "t": {"type": "text", "fields": {n: {"type": "text", "analyzer": n} for n in ANALYZERS}},
    "k": {"type": "keyword"},
    "c": {"type": "completion"},
    "w": {"type": "completion", "analyzer": "whitespace", "max_input_length": 14},
    "e": {"type": "completion", "analyzer": "english", "preserve_separators": False},
    "p": {"type": "completion", "analyzer": "stop", "preserve_position_increments": False},
    "x": {"type": "completion", "contexts": [CAT, GEO]},
}
PARTS = "ba be bo ca co da de di fa fi ga go ha ho ka la le li lo ma mi mo na ne no pa pe ra re ri ro sa se so ta te ti to va vi".split()
VOCABULARY = ["".join(rnd.choice(PARTS) for _ in range(rnd.randint(2, 4))) for _ in range(160)]
VOCABULARY += ["the", "of", "and", "running", "houses", "Été", "naïve", "straße", "日本", "x1", "42"]
PLACES = [(48 + rnd.random() / 5, 2 + rnd.random() / 5) for _ in range(12)]


def typo(w):
    for _ in range(rnd.choice([0, 1, 1, 1, 2])):
        i = rnd.randrange(len(w)) if w else 0
        letter = rnd.choice("abdeilmnorst")
        w = rnd.choice([w[:i] + w[i + 1:], w[:i] + letter + w[i:], w[:i] + letter + w[i + 1:],
                        w[:i] + w[i + 1:i + 2] + w[i:i + 1] + w[i + 2:]])
    return w


def word():
    # Some words are much more frequent than others.
    return VOCABULARY[min(int(rnd.expovariate(0.04)), len(VOCABULARY) - 1)]


def words(least, most):
    return " ".join(word() for _ in range(rnd.randint(least, most)))


def point():
    lat, lon = rnd.choice(PLACES)
    return {"lat": round(lat, 5), "lon": round(lon, 5)}


def some(l, most=2):
    return rnd.sample(l, rnd.randint(1, most))


def doc(n):
    title = lambda: rnd.choice([str, str.title, str.upper])(words(1, 3))
    d = {"t": words(3, 14), "k": word()}
    for f in "cwep":
        if rnd.random() < 0.8:
            i = [title() for _ in range(rnd.randint(1, 3))]
            # The weights are different, since which of equal ones comes first depends on how files were merged.
            d[f] = {"input": i if len(i) > 1 else i[0], "weight": n * 7 % 1009}
    if rnd.random() < 0.8:
        c = {"cat": some(["one", "two", "three", "on"])}
        if rnd.random() < 0.8:
            c["loc"] = [point() for _ in range(rnd.randint(1, 2))]
        d["x"] = {"input": title(), "weight": n * 11 % 1013, "contexts": c}
    return d


def load():
    l = [json.dumps({"index": {"_id": str(n)}}) + "\n" + json.dumps(doc(n)) for n in range(1, 700)]
    for url in (es, pudu):
        call(url, "DELETE", f"/{INDEX}")
        s, r = call(url, "PUT", f"/{INDEX}", {
            "settings": {"number_of_shards": 1, "number_of_replicas": 0, "max_shingle_diff": 3,
                         "analysis": {"filter": FILTERS, "analyzer": ANALYZERS}},
            "mappings": {"properties": MAPPING}})
        assert s == 200, r
        s, r = call(url, "POST", f"/{INDEX}/_bulk?refresh=true", ("\n".join(l) + "\n").encode())
        assert s == 200 and not r["errors"], json.dumps(r)[:500]
        # Files with the same documents, so that both count the same.
        s, r = call(url, "POST", f"/{INDEX}/_forcemerge?max_num_segments=1&flush=true")
        assert s == 200, r


def maybe(chance, d, key, make):
    if rnd.random() < chance:
        d[key] = make()


def spelling(d):
    maybe(0.5, d, "suggest_mode", lambda: rnd.choice(["missing", "popular", "always"]))
    maybe(0.3, d, "max_edits", lambda: rnd.randint(1, 2))
    maybe(0.3, d, "prefix_length", lambda: rnd.randint(0, 3))
    maybe(0.3, d, "min_word_length", lambda: rnd.randint(1, 6))
    maybe(0.2, d, "min_doc_freq", lambda: rnd.choice([0, 1, 3, 10, 0.01]))
    maybe(0.2, d, "max_term_freq", lambda: rnd.choice([1, 5, 40, 0.01, 0.1]))
    maybe(0.1, d, "max_inspections", lambda: rnd.randint(1, 8))


def term():
    d = {"field": rnd.choice(["t", "t", "t", "k", "t.rev"]), "size": rnd.randint(1, 8)}
    spelling(d)
    maybe(0.4, d, "sort", lambda: rnd.choice(["score", "frequency"]))
    maybe(0.4, d, "string_distance", lambda: rnd.choice(["internal", "damerau_levenshtein", "levenshtein", "jaro_winkler", "ngram"]))
    maybe(0.2, d, "analyzer", lambda: rnd.choice(["standard", "whitespace", "keyword", "simple"]))
    maybe(0.2, d, "shard_size", lambda: rnd.randint(1, 20))
    return {"text": " ".join(typo(word()) for _ in range(rnd.randint(1, 4))), "term": d}


def generator():
    g = {"field": rnd.choice(["t", "t", "t.rev"])}
    if g["field"] == "t.rev":
        g["pre_filter"] = g["post_filter"] = "rev"
    maybe(0.3, g, "size", lambda: rnd.randint(1, 8))
    spelling(g)
    return g


def phrase():
    d = {"field": rnd.choice(["t.tri", "t.tri", "t.bi", "t"]), "size": rnd.randint(1, 8)}
    maybe(0.6, d, "max_errors", lambda: rnd.choice([0.3, 0.7, 1, 2, 3, 0.99]))
    maybe(0.5, d, "confidence", lambda: rnd.choice([0, 0, 0.3, 1, 2]))
    maybe(0.3, d, "gram_size", lambda: rnd.randint(1, 3))
    maybe(0.3, d, "real_word_error_likelihood", lambda: rnd.choice([0.5, 0.8, 0.99]))
    maybe(0.2, d, "force_unigrams", lambda: rnd.random() < 0.5)
    maybe(0.1, d, "token_limit", lambda: rnd.randint(1, 5))
    maybe(0.2, d, "separator", lambda: rnd.choice([" ", "_"]))
    maybe(0.3, d, "highlight", lambda: {"pre_tag": "<b>", "post_tag": "</b>"})
    maybe(0.2, d, "analyzer", lambda: rnd.choice(["standard", "whitespace", "simple"]))
    maybe(0.6, d, "direct_generator", lambda: [generator() for _ in range(rnd.randint(1, 2))])
    if rnd.random() < 0.5:
        l = sorted((rnd.randint(1, 8) for _ in range(3)), reverse=True)
        a = [round(n / sum(l), 3) for n in l]
        d["smoothing"] = rnd.choice([
            {"stupid_backoff": {"discount": rnd.choice([0.2, 0.6])}}, {"laplace": {"alpha": rnd.choice([0.3, 0.9])}},
            {"linear": {"trigram_lambda": a[0], "bigram_lambda": a[1], "unigram_lambda": 1 - a[0] - a[1]}}])
    if rnd.random() < 0.15:
        d["collate"] = {"query": {"source": {"match": {"t": {"query": "{{suggestion}}", "operator": rnd.choice(["and", "or"])}}}},
                        "prune": rnd.random() < 0.7}
    return {"text": " ".join(typo(word()) for _ in range(rnd.randint(1, 5))), "phrase": d}


def category():
    one = lambda: rnd.choice([
        lambda: rnd.choice(["one", "two", "three", "on"]),
        lambda: {"context": rnd.choice(["one", "two", "on", "t"]), "boost": rnd.randint(1, 4), "prefix": rnd.random() < 0.5}])()
    return one() if rnd.random() < 0.4 else [one() for _ in range(rnd.randint(1, 2))]


def place():
    if rnd.random() < 0.4:
        return point()
    d = {"context": point(), "precision": rnd.randint(3, 6)}
    maybe(0.4, d, "boost", lambda: rnd.randint(1, 4))
    maybe(0.4, d, "neighbours", lambda: some([3, 4, 5]))
    return d


def completion():
    f = rnd.choice("ccwepxx")
    d = {"field": f, "size": rnd.randint(1, 12)}
    w = rnd.choice([str, str.title])(words(1, 2))
    start = w[:rnd.randint(1, len(w))]
    maybe(0.25, d, "skip_duplicates", lambda: True)
    if f == "x":
        d["contexts"] = {"cat": category()} if rnd.random() < 0.5 else {"loc": place()}
    if rnd.random() < 0.2:
        i = rnd.randrange(len(start))
        start = start.lower()
        start = rnd.choice([start[:i] + "." + start[i + 1:], f"({start}|{word()[:3]})", start[:i] + "[a-m]" + start[i + 1:],
                            start + ".*" + rnd.choice("aeio"), start[:i] + ".?" + start[i:]])
        return {"regex": start, "completion": d}
    if rnd.random() < 0.5:
        start = typo(start)
        d["fuzzy"] = {}
        maybe(0.6, d["fuzzy"], "fuzziness", lambda: rnd.choice([0, 1, 2, "AUTO"]))
        maybe(0.3, d["fuzzy"], "min_length", lambda: rnd.randint(1, 5))
        maybe(0.3, d["fuzzy"], "prefix_length", lambda: rnd.randint(0, 3))
        maybe(0.3, d["fuzzy"], "transpositions", lambda: rnd.random() < 0.5)
        maybe(0.3, d["fuzzy"], "unicode_aware", lambda: rnd.random() < 0.5)
    maybe(0.1, d, "analyzer", lambda: rnd.choice(["simple", "whitespace", "standard"]))
    return {"prefix": start, "completion": d}


KINDS = {"term": term, "phrase": phrase, "completion": completion}


def near(a, b):
    """Whether two values are the same, but for rounding."""
    if isinstance(a, float) or isinstance(b, float):
        return isinstance(a, (int, float)) and isinstance(b, (int, float)) and abs(a - b) <= 2e-5 * max(1e-9, abs(a), abs(b))
    if type(a) is not type(b):
        return False
    if isinstance(a, list):
        return len(a) == len(b) and all(map(near, a, b))
    if isinstance(a, dict):
        return a.keys() == b.keys() and all(near(a[k], b[k]) for k in a)
    return a == b


def ask(url, b):
    s, r = call(url, "POST", f"/{INDEX}/_search", {"_source": False, "suggest": {"x": b}})
    if s != 200:
        return s, r
    for e in r["suggest"]["x"]:
        for o in e["options"]:
            if isinstance(o.get("contexts"), dict):
                for l in o["contexts"].values():
                    l.sort()
    return s, r["suggest"]["x"]


FEWER = []


def where(kind, a, b):
    (sa, a), (sb, b) = a, b
    if sa != sb:
        return "one of them refuses it"
    if sa != 200 or near(a, b):
        return None
    if [(e["text"], e["offset"], e["length"]) for e in a] != [(e["text"], e["offset"], e["length"]) for e in b]:
        return "words"
    for x, y in zip(a, b):
        x, y = x["options"], y["options"]
        if near(x, y):
            continue
        if kind == "completion" and len(x) < len(y):
            # Elasticsearch looks for as many inputs as options are wanted, and leaves documents and texts that come
            # again out after that.
            FEWER.append(1)
            y = y[:len(x)]
        if all(set(l) <= set(q.get("contexts", {}).get(k, [])) for o, q in zip(x, y) for k, l in o.get("contexts", {}).items()):
            # It only tells the contexts that it came across before it had enough.
            x, y = ([{k: v for k, v in o.items() if k != "contexts"} for o in l] for l in (x, y))
        if near(x, y):
            continue
        texts = [[(o["text"], o.get("_id")) for o in l] for l in (x, y)]
        if texts[0] == texts[1]:
            return "what is said about options"
        return "order of options" if sorted(map(str, texts[0])) == sorted(map(str, texts[1])) else "options"


load()
wanted = [(k, KINDS[k]()) for k in (ONLY or rnd.choice(list(KINDS)) for _ in range(MANY))]
with ThreadPoolExecutor(6) as pool:
    answers = list(pool.map(lambda r: (ask(es, r[1]), ask(pudu, r[1])), wanted))
same, refused, empty, by = 0, 0, 0, defaultdict(list)
for (kind, b), (x, y) in zip(wanted, answers):
    w = where(kind, x, y)
    if w is None:
        same += 1
        refused += x[0] != 200
        empty += x[0] == 200 and not any(e["options"] for e in x[1])
    else:
        by[f"{kind}: {w}"].append((b, x, y))
for w, l in sorted(by.items()):
    print(f"== {w}: {len(l)}")
    for b, x, y in l[:SHOW]:
        print("  ", json.dumps(b, ensure_ascii=False))
        for n, (s, r) in (("E", x), ("P", y)):
            print("    ", n, json.dumps(r, ensure_ascii=False)[:900])
print(dict(Counter(k for k, _ in wanted)))
print(f"{MANY} suggestions, {same} the same ({refused} refused by both, {empty} without options, {len(FEWER)} with more in",
      f"Pudu), {MANY - same} different")
