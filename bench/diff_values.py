#!/usr/bin/env python3
"""Asks Elasticsearch and Pudu for values in every place where a request can hold one, for fields of all types.

    diff_values.py http://127.0.0.1:19420 http://127.0.0.1:19430 [only fields with this] [only requests with this]

Makes an index of its own. With CACHE=file, the answers of Elasticsearch are kept there.
"""
import json
import os
import pickle
import re
import sys
from collections import Counter
from concurrent.futures import ThreadPoolExecutor

from compare import call, close

es, pudu = sys.argv[1:3]
only = (sys.argv[3:5] + ["", ""])[:2]

NUM = [0, 1, -1, 1.5, 1.4999999, 7.9, -0.5, 5, 100, 127, 130, 40000, 70000.7, 3000000000, 2**53 + 1, 2**63 - 1, 2**63, 2**64 - 1, 1e20, 0.30000001, 1.1]
NUMQ = NUM + ["7", "1.9", " 3", "5.0", "1e2", "abc", "", True, "NaN", "Infinity", 2**64, -(2**63), 1e40]
DATE = ["2024-05-01", "2024-05-01T10:20:30Z", "2024-05-01T10:20:30.123Z", "2024-05-31T23:59:59.999Z", "2024-06-01", "2023-12-31", 1714557630000, 0, -1000, "2025-01-01T00:00:00+02:00"]
DATEQ = DATE + ["2024", 2024, "2024-05", "2024-05-01||+1M/d", "2024-05-01T10", "now", "now-1d/d", "1714557630000", "01/05/2024", "20240501", 20240501, 1714557630, "1714557630", 1714557630.5, "abc", "", True, "2024-05-01 10:20:30", "2024-5-1", "2024-05-01T10:20:30.123456789Z", "10:20"]
WORD = ["abc", "Abc", "abd", "a b c", "", "x*y", "2024", "5", "true", "\u00e9t\u00e9", "ABC-d", "zz"]
WORDQ = WORD + ["ABC", 5, 5.5, True, "a", "b", "*", "a?c", "1.2.3.4"]
IP = ["10.0.0.1", "10.0.0.2", "9.0.0.1", "192.168.1.1", "::1", "2001:db8::1", "::ffff:10.1.1.1", "fe80::1"]
IPQ = IP + ["10.0.0.0/8", "2001:db8::/32", "10.0.0.0/33", "10.0.0.300", "abc", "", 5, "10.", "::ffff:10.0.0.1", "2001:DB8::1", "0.0.0.0/0", "::/0"]
BOOL = [True, False, "true", ""]
BOOLQ = BOOL + ["false", "True", "abc", 1, 0, "1"]

FIELDS = {}
for t in ("long", "integer", "short", "byte", "double", "float", "half_float", "unsigned_long", "scaled_float"):
    more = {"scaling_factor": 100} if t == "scaled_float" else {}
    FIELDS[t] = ({"type": t, **more, "ignore_malformed": True}, NUM, NUMQ)
for name, d in {
    "date": {}, "date_slash": {"format": "dd/MM/yyyy"}, "date_plain": {"format": "yyyyMMdd"}, "date_seconds": {"format": "epoch_second"}, "date_both": {"format": "dd/MM/yyyy||strict_date_optional_time"},
    "date_year": {"format": "yyyy"}, "date_millis": {"format": "epoch_millis"}, "date_space": {"format": "yyyy-MM-dd HH:mm:ss||yyyy-MM-dd"},
}.items():
    FIELDS[name] = ({"type": "date", **d, "ignore_malformed": True}, DATE + ["01/05/2024", "02/06/2024", "20240501", "20231231", 1714557630, "2024", "2023", "2024-05-01 10:20:30"], DATEQ)
FIELDS |= {
    "nanos": ({"type": "date_nanos", "ignore_malformed": True}, [d for d in DATE if d != -1000], DATEQ),
    "keyword": ({"type": "keyword"}, WORD, WORDQ), "short_keyword": ({"type": "keyword", "ignore_above": 3}, WORD, WORDQ), "lower": ({"type": "keyword", "normalizer": "lowercase"}, WORD, WORDQ),
    "text": ({"type": "text"}, WORD, WORDQ), "flat": ({"type": "flattened"}, [{"a": w} for w in WORD], WORDQ), "wild": ({"type": "wildcard"}, WORD, WORDQ), "constant": ({"type": "constant_keyword", "value": "abc"}, [], WORDQ),
    "ip": ({"type": "ip"}, IP, IPQ), "boolean": ({"type": "boolean"}, BOOL, BOOLQ), "missing": (None, [], WORDQ[:8] + [1, "2024-05-01"]),
    "integer_range": ({"type": "integer_range"}, [{"gte": 1, "lte": 5}, {"gt": 5, "lt": 9}, {"gte": 100}], NUMQ),
    "date_range": ({"type": "date_range"}, [{"gte": "2024-05-01", "lt": "2024-06-01"}, {"gte": "2024-06-01"}, {"lt": "2024"}], DATEQ),
}
for base in ("long", "double", "date", "keyword", "ip", "boolean", "text"):
    d, stored, asked = FIELDS[base]
    for name, p in {"noindex": {"index": False}, "nocolumn": {"doc_values": False}, "neither": {"index": False, "doc_values": False}}.items():
        if base != "text" or name == "noindex":
            FIELDS[f"{base}_{name}"] = ({**d, **p}, stored[:5], asked[:3])


def places(f, v):
    """Everything that is asked about the value `v` of the field `f`."""
    s = v if isinstance(v, str) else json.dumps(v)
    q = {
        "term": {"term": {f: v}}, "match": {"match": {f: v}}, "terms": {"terms": {f: [v]}}, "match_phrase": {"match_phrase": {f: v}}, "prefix": {"prefix": {f: v}},
        "wildcard": {"wildcard": {f: f"{s}*"}}, "regexp": {"regexp": {f: re.sub(r"[^A-Za-z0-9 :]", ".", s)}}, "fuzzy": {"fuzzy": {f: v}}, "ci": {"term": {f: {"value": v, "case_insensitive": True}}},
        "gte": {"range": {f: {"gte": v}}}, "gt": {"range": {f: {"gt": v}}}, "lte": {"range": {f: {"lte": v}}}, "lt": {"range": {f: {"lt": v}}}, "between": {"range": {f: {"gte": v, "lte": v}}},
        "zone": {"range": {f: {"gte": v, "time_zone": "+02:00"}}}, "format": {"range": {f: {"gte": v, "format": "yyyy-MM-dd||epoch_millis"}}},
        "multi_match": {"multi_match": {"query": v, "fields": [f, "n"]}}, "multi_match lenient": {"multi_match": {"query": v, "fields": [f, "n"], "lenient": True}},
        "match lenient": {"match": {f: {"query": v, "lenient": True}}}, "exists": {"exists": {"field": f}},
    }
    w = re.sub(r"[^\w.:-]", "", s) or "x"
    q |= {
        "query_string": {"query_string": {"query": f'{f}:"{w}"'}}, "query_string range": {"query_string": {"query": f'{f}:["{w}" TO *]'}}, "query_string gt": {"query_string": {"query": f"{f}:>{w}".replace(":", "\\:").replace("\\:", ":", 1)}},
        "query_string field": {"query_string": {"query": f'"{w}"', "default_field": f}}, "query_string lenient": {"query_string": {"query": f'"{w}"', "default_field": f, "lenient": True}},
        "simple": {"simple_query_string": {"query": f'"{w}"', "fields": [f]}}, "simple lenient": {"simple_query_string": {"query": f'"{w}"', "fields": [f], "lenient": True}},
    }
    for k, x in q.items():
        yield k, {"query": x}
    for k, x in {
        "sort": {"sort": [{f: "asc"}, "n"]}, "sort desc": {"sort": [{f: {"order": "desc", "missing": "_first"}}, "n"]}, "sort missing": {"sort": [{f: {"order": "asc", "missing": v}}, "n"]},
        "search_after": {"sort": [{f: "asc"}, "n"], "search_after": [v, 5]}, "search_after desc": {"sort": [{f: "desc"}, "n"], "search_after": [v, 5]},
    }.items():
        yield k, x
    for k, a in {
        "terms agg": {"terms": {"field": f, "size": 50}}, "terms missing": {"terms": {"field": f, "size": 50, "missing": v}}, "terms include": {"terms": {"field": f, "size": 50, "include": [v]}}, "terms exclude": {"terms": {"field": f, "size": 50, "exclude": [v]}},
        "cardinality": {"cardinality": {"field": f}}, "value_count": {"value_count": {"field": f}}, "missing": {"missing": {"field": f}},
        "stats": {"stats": {"field": f}}, "avg missing": {"avg": {"field": f, "missing": v}}, "min": {"min": {"field": f}}, "range": {"range": {"field": f, "ranges": [{"to": v}, {"from": v}]}},
        "date_range": {"date_range": {"field": f, "ranges": [{"to": v}, {"from": v}]}}, "date_range missing": {"date_range": {"field": f, "missing": v, "format": "yyyy", "ranges": [{"from": "2024"}]}},
        "ip_range": {"ip_range": {"field": f, "ranges": [{"to": v}, {"from": v}]}}, "histogram": {"histogram": {"field": f, "interval": 10**15, "min_doc_count": 1, "missing": v}}, "months": {"date_histogram": {"field": f, "calendar_interval": "year", "min_doc_count": 1}},
        "bounds": {"date_histogram": {"field": f, "calendar_interval": "year", "min_doc_count": 1, "hard_bounds": {"min": v}}}, "months missing": {"date_histogram": {"field": f, "calendar_interval": "year", "min_doc_count": 1, "missing": v}},
        "composite": {"composite": {"size": 50, "sources": [{"a": {"terms": {"field": f}}}]}}, "after": {"composite": {"size": 50, "after": {"a": v}, "sources": [{"a": {"terms": {"field": f}}}]}},
        "significant": {"significant_terms": {"field": f, "min_doc_count": 1}}, "rare": {"rare_terms": {"field": f}}, "top": {"top_metrics": {"metrics": {"field": "n"}, "sort": {f: "desc"}}}, "multi_terms": {"multi_terms": {"terms": [{"field": f}, {"field": "n"}], "size": 50}},
        "auto": {"auto_date_histogram": {"field": f, "buckets": 3}}, "string_stats": {"string_stats": {"field": f}}, "boxplot": {"boxplot": {"field": f}},
    }.items():
        # Elasticsearch runs out of memory over the years up to the largest numbers.
        if k not in ("auto", "bounds", "months missing") or f.startswith(("date", "nanos", "missing", "key")):
            yield k, {"size": 0, "aggs": {"a": a}}


# Differences that are meant to be, or that come from errors of Elasticsearch: field, request and
# value (as JSON) as patterns, and the reason.
QUERIES = r"(term|terms|match|match_phrase|multi_match|query_string|simple|gte?|lte?|between|zone|format)( .*)?"
KNOWN = [
    (r".*", r".*", r'"-?(NaN|Infinity)"', "there is no such number in JSON: Pudu refuses these words or finds nothing"),
    (r".*", r".*", r'"now.*"', "the answer depends on the time of the question"),
    (r"ip.*", r"ci|prefix|wildcard|regexp|query_string.*|simple.*", r".*", "Pudu compares addresses with patterns, Elasticsearch refuses to"),
    (r"ip.*", r"sort missing", r".*", "Elasticsearch fails or shows raw bytes"),
    (r"missing", r"sort.*|search_after.*|top", r".*", "a field that no index has does not stop a sort"),
    (r"missing", r"significant", r".*", "`bg_count` is there for a field that no index has"),
    (r".*", r"terms", r"-?[\d.e+]+", "a number that the field cannot hold is not found, instead of refused"),
    (r"unsigned_long", QUERIES, r'" 3"|"5\.0"|"1e2"', "Elasticsearch looks for unsigned_long in ways of its own"),
    (r"unsigned_long", r"min|max|rare|multi_terms|boxplot|terms missing|avg missing|histogram|months|range|date_range.*|sort.*|search_after.*|top|stats|.*missing", r".*", "Elasticsearch shifts, wraps or doubles the values of unsigned_long"),
    (r"long|integer|short|byte|date.*|boolean.*", r"(sort|terms) missing", r"9223372036854775808|1844674407370955161[56]|1e\+?\d+", "Elasticsearch wraps numbers from 2^63 on"),
    (r".*", r"histogram", r"1e\+40", "steps are counted up to 2^63"),
    (r".*", r"months|auto", r".*", "Pudu has no years after 262142"),
    (r"date.*|nanos", r"zone", r".*", "Elasticsearch moves numbers of milliseconds by the time zone"),
    (r"date.*|nanos", QUERIES, r"1714557630\.5", "Elasticsearch writes large decimals as 1.7E9 before it reads them"),
    (r"date_millis", r".*", r"-1000", "Elasticsearch is one off for negative epoch_millis"),
    (r"date_millis|date_seconds", r"search_after.*|sort.*", r".*", "Elasticsearch cannot write -2^63 as a date"),
    (r"nanos", r".*", r"-1000", "Pudu can store dates before 1970 in date_nanos"),
    (r"nanos", r".*", r'".*\.123456789Z"|"?\d+"?|\d+\.5', "Pudu keeps milliseconds of date_nanos"),
    (r"nanos", r"top", r".*", "Elasticsearch takes nanoseconds for milliseconds"),
    (r".*_range", r"sort.*|search_after.*", r".*", "Elasticsearch sorts ranges by how it stores them"),
    (r"date_neither", QUERIES, r".*", "Elasticsearch finds nothing where Pudu says why"),
    (r"boolean_noindex", r"ci|lt", r".*", "Elasticsearch gets booleans that are not indexed wrong"),
    (r"text", r"match.*|multi_match.*", r'"(ABC-d|a\?c)"', "a word that is indexed as several has to match with all of them"),
    (r"wild", r".*", r'""', "Elasticsearch does not find the empty text in a wildcard field"),
    (r"wild", r".*", r'"\\u00e9t\\u00e9"', "Elasticsearch compares bytes instead of characters in a wildcard field"),
]


def shown(r):
    if "hits" not in r:
        return "error"
    if a := r.get("aggregations"):
        return a
    return [[h["_id"], *h.get("sort", [])] for h in r["hits"]["hits"]]


def ask(x, q):
    s, a = call(x, "POST", "/dv/_search", {"size": 100, "sort": ["n"], "_source": False, **q})
    a = a or {}
    why = (a.get("error", {}).get("root_cause") or [a.get("error", {})])[0].get("reason", "") if s >= 300 else ""
    return shown(a), (why if why is not None else "no reason")[:160]


cache = {}
if (path := os.environ.get("CACHE")) and os.path.exists(path):
    cache = pickle.load(open(path, "rb"))
docs, n = [], 0
for f, (d, stored, _) in FIELDS.items():
    for v in stored:
        if f == "unsigned_long" and v == 1e20:
            # Elasticsearch takes it, and has 2^63 - 1 then.
            v = 7
        docs += [json.dumps({"index": {"_id": str(n)}}), json.dumps({"n": n, f: v})]
        n += 1
body = {"settings": {"number_of_shards": 1, "number_of_replicas": 0, "index.mapping.ignore_malformed": False}, "mappings": {"properties": {"n": {"type": "integer"}, **{f: d[0] for f, d in FIELDS.items() if d[0]}}}}
print(n, "documents")
for x in (es, pudu):
    call(x, "DELETE", "/dv")
    s, a = call(x, "PUT", "/dv", body)
    assert s == 200, a
    s, a = call(x, "POST", "/dv/_bulk?refresh=true", ("\n".join(docs) + "\n").encode())
    assert not a["errors"], [i["index"]["error"] for i in a["items"] if i["index"]["status"] >= 300][:3]

jobs = []
for f, (_, _, asked) in FIELDS.items():
    if only[0] in f:
        seen = set()
        for v in asked:
            for k, q in places(f, v):
                key = json.dumps(q)
                if only[1] in k and key not in seen:
                    seen.add(key)
                    jobs.append((f, k, v, q, key))


def run(j):
    f, k, v, q, key = j
    if key not in cache:
        try:
            cache[key] = ask(es, q)
        except OSError as e:
            return f"FAILED {f} | {k} | {v}: {e}"
    a, p = cache[key], ask(pudu, q)
    d = close(a[0], p[0], 1e-6)
    if not d:
        return None
    for i, (field, request, value, _) in enumerate(KNOWN):
        if re.fullmatch(field, f) and re.fullmatch(request, k) and re.fullmatch(value, json.dumps(v)):
            return i
    return f"DIFFERENT {f} | {k} | {json.dumps(v)}: {d[:200]} | {a[1]} | {p[1]}"


with ThreadPoolExecutor(12) as pool:
    all = [d for d in pool.map(run, jobs) if d is not None]
out = [d for d in all if isinstance(d, str)]
if path:
    pickle.dump(cache, open(path, "wb"))
print("\n".join(out))
for i, (*_, why) in enumerate(KNOWN):
    if n := all.count(i):
        print(f"known {n:4} {why}")
    elif not any(only):
        print(f"no longer needed: {why}")
print(f"{len(jobs)} requests compared, {len(out)} different, {len(all) - len(out)} known")
sys.exit(bool(out))
