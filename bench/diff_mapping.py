#!/usr/bin/env python3
"""Makes the same indices, with all kinds of mappings, in Elasticsearch and in Pudu, puts the same documents
into them, and compares what is refused, what is found, and how it is shown.

    diff_mapping.py http://127.0.0.1:19420 http://127.0.0.1:19430 [only names with this]

With CACHE=file, what Elasticsearch says is kept there, and only asked again if it could be different.
"""
import hashlib
import json
import os
import pickle
import re
import sys
from collections import Counter
from concurrent.futures import ThreadPoolExecutor

from compare import call, close

es, pudu = sys.argv[1:3]
only = sys.argv[3] if len(sys.argv) > 3 else ""

NUMBERS = [1, -1, 0, 1.5, 7.9, "7", "1.9", " 3", "abc", "", True, None, [], [1, "x", 3], [2, 4], {}, {"a": 1}, 130, 40000, 3000000000, 2**53 + 1, 2**63, 1e20, "1e3", "NaN", 1.1, -0.5, 0.30000001, 70000.7]
WORDS = ["abc", "Abc", "a b c", "", 5, 5.5, True, None, ["x", "y", "x"], [None], {"a": 1}, "x" * 12, "\u00e9t\u00e9", "ABC-d", "2024"]
BOOLS = [True, False, "true", "false", "", "yes", "True", 1, 0, None, [True, False], [True, "x"], {}]
IPS = ["10.0.0.1", "::1", "10.0.0.256", "", 5, None, ["10.0.0.1", "10.0.0.2"], ["x", "10.0.0.9"], "10.0.0.0/8", "::ffff:10.1.1.1", "2001:DB8::1"]
DATES = ["2024-05-01", "2024-05-01T10:20:30Z", "2024-05-01T10:20:30.123456789Z", "2024-05-01T10:20:30+02:00", "2024-05", "2024", 2024, 1714557630000, 1714557630, 1714557630.5, "1714557630000", "1714557630",
         "01/05/2024", "05/01/2024 10:20", "20240501", 20240501, "2024-05-01 10:20:30", "abc", "", True, None, ["2024-05-01", "2024-06-01"], ["2024-05-01", "x"], {}, "2024-02-30", "2024-05-01T25:00:00Z", -5, "-5", "Wed, 1 May 2024",
         "2024-W18-3", "2024-122", "10:20:30", "2024-05-01T10:20", "2024-5-1", "+12024-05-01", "now"]
POINTS = [{"lat": 1, "lon": 2}, "1,2", [2, 1], [[2, 1], [4, 3]], "POINT (2 1)", {"type": "Point", "coordinates": [2, 1]}, "s01", {"lat": 91, "lon": 0}, {"lat": 1}, "x", None, 5, [2, 1, 9], {"lat": "1", "lon": "2"}, {"lat": 0, "lon": 181}]
RANGES = [{"gte": 1, "lte": 5}, {"gt": 1, "lt": 5}, {"gte": 5, "lte": 1}, {"gte": 1}, {}, None, 5, {"gte": "1", "lte": "5"}, {"gte": 1.5, "lt": 4.5}, {"gte": 1, "x": 2}, [{"gte": 1, "lte": 2}, {"gte": 7, "lte": 9}]]
DATE_RANGES = [{"gte": "2024-05-01", "lte": "2024-06-01"}, {"gte": "2024-05", "lt": "2024-06"}, {"gte": 1714557630000}, {"gte": "01/05/2024", "lt": "02/05/2024"}, {"gte": "x"}, {"gte": "2024-05-01||/M"}, {"lte": "now"}]

VALUES = {}
for t in ("long", "integer", "short", "byte", "double", "float", "half_float", "unsigned_long", "scaled_float", "token_count"):
    # Elasticsearch stores 0 and 7766279631452241920 for these.
    VALUES[t] = [v for v in NUMBERS if not (v == "NaN" and t in ("integer", "short", "byte") or v == 1e20 and t == "unsigned_long")]
for t in ("keyword", "text", "wildcard", "constant_keyword", "match_only_text", "search_as_you_type", "version", "flattened", "binary"):
    VALUES[t] = WORDS
for t in ("date", "date_nanos"):
    VALUES[t] = DATES
VALUES |= {"boolean": BOOLS, "ip": IPS, "geo_point": POINTS, "integer_range": RANGES, "long_range": RANGES, "double_range": RANGES, "float_range": RANGES, "date_range": DATE_RANGES}

FORMATS = ["dd/MM/yyyy", "MM/dd/yyyy HH:mm", "yyyyMMdd", "basic_date", "epoch_second", "epoch_millis", "yyyy", "strict_date", "date", "strict_date_optional_time", "date_optional_time", "yyyy-MM-dd HH:mm:ss||epoch_second", "epoch_second||epoch_millis",
           "strict_date_optional_time||epoch_second", "EEE, d MMM yyyy", "hour_minute_second", "strict_date_optional_time_nanos", "yyyy-MM-dd'T'HH:mm:ssX", "ordinal_date", "week_date", "date_hour_minute", "yyyy-MM||dd/MM/yyyy", "uuuu-MM-dd"]

# What goes with every type, as the parameters of the field.
COMMON = [{}, {"index": False}, {"doc_values": False}, {"index": False, "doc_values": False}, {"store": True}, {"copy_to": "other"}, {"copy_to": ["other", "b.c"]}, {"fields": {"raw": {"type": "keyword"}, "t": {"type": "text"}}},
          {"meta": {"unit": "ms"}}, {"meta": {"unit": 5}}, {"nope": 1}, {"boost": 2}, {"index": "x"}, {"index": "false"}, {"doc_values": None}, {"ignore_malformed": True}, {"ignore_malformed": False}, {"fields": {"n": {"type": "long", "ignore_malformed": True}}}]
OWN = {
    "keyword": [{"ignore_above": 5}, {"ignore_above": 0}, {"ignore_above": -1}, {"null_value": "none"}, {"normalizer": "lowercase"}, {"normalizer": "nope"}, {"norms": True}, {"index_options": "freqs"}, {"index_options": "positions"}, {"split_queries_on_whitespace": True},
                {"eager_global_ordinals": True}, {"similarity": "boolean"}, {"analyzer": "standard"}, {"script": "emit('s' + doc['n'].value)"}, {"fields": {"raw": {"type": "keyword", "ignore_above": 2, "null_value": "x"}}}, {"null_value": 5}],
    "text": [{"fielddata": True}, {"norms": False}, {"index_options": "docs"}, {"index_options": "freqs"}, {"index_options": "offsets"}, {"index_options": "x"}, {"position_increment_gap": 0}, {"index_prefixes": {}}, {"index_phrases": True}, {"term_vector": "with_positions_offsets"},
             {"similarity": "boolean"}, {"null_value": "x"}, {"ignore_above": 5}, {"fields": {"keyword": {"type": "keyword", "ignore_above": 4}}}, {"fields": {"keyword": {"type": "keyword", "null_value": "none"}}}, {"fields": {"keyword": {"type": "long", "ignore_malformed": True}}}],
    "date": [{"format": f} for f in FORMATS] + [{"format": f, "ignore_malformed": True} for f in FORMATS] + [{"null_value": "2020-01-01"}, {"null_value": 5}, {"null_value": "x"}, {"format": "nope"}, {"format": "dd/MM/yyyy", "null_value": "01/01/2020"}, {"format": "d MMM yyyy", "locale": "de"}, {"locale": "xx_yy_zz"}],
    "date_nanos": [{"format": "epoch_second"}, {"format": "strict_date_optional_time_nanos", "ignore_malformed": True}, {"null_value": "2020-01-01"}],
    "boolean": [{"null_value": True}, {"null_value": "false"}, {"null_value": "x"}],
    "ip": [{"null_value": "1.2.3.4"}, {"null_value": "x"}],
    "geo_point": [{"null_value": "3,4"}, {"ignore_z_value": False}, {"null_value": {"lat": 1, "lon": 2}, "ignore_malformed": True}],
    "flattened": [{"ignore_above": 3}, {"null_value": "none"}, {"depth_limit": 1}, {"depth_limit": 0}],
    "scaled_float": [{"scaling_factor": 100}, {"scaling_factor": 100, "null_value": 5.555}, {"scaling_factor": 0}, {"scaling_factor": 10, "ignore_malformed": True}, {"scaling_factor": 10, "coerce": False, "ignore_malformed": True}],
    "wildcard": [{"ignore_above": 5}, {"null_value": "none"}], "constant_keyword": [{"value": "abc"}, {"value": 5}], "token_count": [{"analyzer": "standard"}, {"analyzer": "standard", "null_value": 3}],
    "search_as_you_type": [{"max_shingle_size": 2}, {"max_shingle_size": 9}],
    "date_range": [{"format": "dd/MM/yyyy"}, {"coerce": False}], "integer_range": [{"coerce": False}],
}
for t in ("long", "integer", "short", "byte", "double", "float", "half_float", "unsigned_long"):
    OWN[t] = [{"null_value": 5}, {"null_value": "5"}, {"null_value": "x"}, {"null_value": 1.5}, {"coerce": False}, {"coerce": True, "ignore_malformed": True}, {"coerce": False, "ignore_malformed": True}, {"script": "emit(doc['n'].value * 2)"}, {"scaling_factor": 5}]


def requests(t, values):
    """What is asked about the field `f`."""
    l = [{"query": {"exists": {"field": "f"}}}, {"query": {"exists": {"field": "other"}}}, {"query": {"exists": {"field": "f.raw"}}}, {"query": {"exists": {"field": "_ignored"}}}, {"query": {"term": {"_ignored": "f"}}},
         {"fields": ["*"], "_source": False}, {"docvalue_fields": ["f"], "_source": False}, {"stored_fields": ["f", "_source"]}, {"sort": [{"f": "asc"}, "n"]}, {"sort": [{"f": {"order": "desc", "missing": "_first"}}, "n"]},
         {"query": {"prefix": {"f": "a"}}}, {"query": {"wildcard": {"f": "*b*"}}}, {"query": {"query_string": {"query": "f:1"}}}, {"query": {"simple_query_string": {"query": "abc", "fields": ["f", "other"]}}}, {"query": {"multi_match": {"query": "abc"}}}]
    # Some of the values, and what is not one.
    for v in [v for v in values if not isinstance(v, (list, dict, type(None)))][:14]:
        l += [{"query": {"term": {"f": v}}}, {"query": {"match": {"f": v}}}, {"query": {"range": {"f": {"gte": v}}}}, {"query": {"terms": {"f": [v, v]}}}]
    l += [{"query": {"range": {"f": {"lt": "now"}}}}] if t.startswith("date") else []
    ag = {"terms": {"terms": {"field": "f", "size": 50}}, "raw": {"terms": {"field": "f.raw", "size": 50}}, "other": {"terms": {"field": "other.keyword", "size": 50}}, "missing": {"missing": {"field": "f"}}, "count": {"value_count": {"field": "f"}}, "distinct": {"cardinality": {"field": "f"}},
          "stats": {"stats": {"field": "f"}}, "max": {"max": {"field": "f"}}, "months": {"date_histogram": {"field": "f", "calendar_interval": "month", "min_doc_count": 1}}, "with": {"terms": {"field": "f", "missing": "2024-05-01" if t.startswith("date") else "7", "size": 50}}}
    return l + [{"size": 0, "aggs": {k: a}} for k, a in ag.items()]


# Elasticsearch has this as its default, and Pudu keeps documents that are not quite right.
SETTINGS = {"number_of_shards": 1, "number_of_replicas": 0, "index.mapping.ignore_malformed": False}


def body(t, extra):
    f = {"type": t, **({"scaling_factor": 100} if t == "scaled_float" and "scaling_factor" not in extra else {}), **({"analyzer": "standard"} if t == "token_count" and "analyzer" not in extra else {}), **extra}
    return {"settings": SETTINGS, "mappings": {"properties": {"n": {"type": "long"}, "f": f}}}


cases = []
for t, values in VALUES.items():
    for extra in COMMON + OWN.get(t, []):
        cases.append((f"{t} {json.dumps(extra)}", body(t, extra), values, requests(t, values)))


def top(mapping=None, **settings):
    return {"settings": {**SETTINGS, **settings}, "mappings": {**(mapping or {})}}


MANY = [1, 1.5, "abc", "2024-05-01", "01/05/2024", "2024/05/01", "2024/05/01 10:20:30", "7", "1.5", True, {"a": "2024-05-01"}, ["7", "x"], "10.0.0.1", "", None, "2024", 2024]
for name, b in {
    "plain": top(), "date_detection": top({"date_detection": False}), "date formats": top({"dynamic_date_formats": ["dd/MM/yyyy"]}), "numeric_detection": top({"numeric_detection": True}), "both": top({"numeric_detection": True, "date_detection": False}),
    "dynamic false": top({"dynamic": False}), "dynamic strict": top({"dynamic": "strict"}), "dynamic runtime": top({"dynamic": "runtime"}), "dynamic x": top({"dynamic": "x"}), "bad key": top({"nope": 1}), "source off": top({"_source": {"enabled": False}}),
    "source excludes": top({"_source": {"excludes": ["f*"]}}), "source includes": top({"_source": {"includes": ["n"]}}), "routing": top({"_routing": {"required": True}}), "ignore all": top({"properties": {"f": {"type": "long"}}}, **{"index.mapping.ignore_malformed": True}),
    "coerce none": top({"properties": {"f": {"type": "long"}}}, **{"index.mapping.coerce": False}), "limit": top(None, **{"index.mapping.total_fields.limit": 1}), "limit ignore": top(None, **{"index.mapping.total_fields.limit": 2, "index.mapping.total_fields.ignore_dynamic_beyond_limit": True}),
    "templates": top({"dynamic_templates": [{"a": {"match_mapping_type": "string", "mapping": {"type": "keyword", "ignore_above": 3}}}, {"b": {"match_mapping_type": "long", "mapping": {"type": "integer", "coerce": False}}}]}),
    "template date": top({"dynamic_templates": [{"a": {"match": "f", "mapping": {"type": "date", "format": "dd/MM/yyyy", "ignore_malformed": True}}}]}), "template bad": top({"dynamic_templates": [{"a": {"match": "f", "mapping": {"type": "nope"}}}]}),
    "template runtime": top({"dynamic_templates": [{"a": {"match": "f", "runtime": {"type": "keyword"}}}]}), "subobjects": top({"subobjects": False}), "object off": top({"properties": {"f": {"type": "object", "enabled": False}}}),
    "object x": top({"properties": {"f": {"type": "object", "x": 1}}}), "object": top({"properties": {"f": {"type": "object"}}}), "object dynamic": top({"properties": {"f": {"properties": {"b": {"type": "long"}}, "dynamic": "strict"}}}), "nested": top({"properties": {"f": {"type": "nested"}}}),
    "meta": top({"_meta": {"a": 1}}), "type none": top({"properties": {"f": {"index": True}}}), "type x": top({"properties": {"f": {"type": "nope"}}}), "no object": top({"properties": {"f": 5}}), "alias": top({"properties": {"n": {"type": "long"}, "f": {"type": "alias", "path": "n"}}}),
    "alias none": top({"properties": {"f": {"type": "alias", "path": "zz"}}}), "size": top({"_size": {"enabled": True}}), "runtime": top({"runtime": {"f": {"type": "keyword"}}}), "runtime date": top({"runtime": {"f": {"type": "date", "format": "dd/MM/yyyy"}}}),
    "sort": top({"properties": {"n": {"type": "long"}}}, **{"index.sort.field": "n", "index.sort.order": "desc"}), "sort nope": top(None, **{"index.sort.field": "zz"}), "setting x": top(None, **{"index.nope": 1}), "window": top(None, **{"index.max_result_window": 3}),
}.items():
    cases.append((f"index {name}", b, MANY, requests("date", MANY)))

cases = [c for c in cases if only in c[0]]

FLOATS = r"(double|float|half_float|scaled_float) .*"
WHOLE = r"(long|integer|short|byte|token_count) .*"
# Differences that are meant or do not matter: which mapping, which difference, and why.
KNOWN = [
    (r"index .*", r"No mapping found for \[\w+\] in order to sort on", "sorting by a field that no document has is no error"),
    (WHOLE + "|half_float .*", r'"terms": \{"f".* 400 and 200: .*(out of range|supports only finite)', "a number that the field cannot hold is not found, instead of refused"),
    (r"unsigned_long .*", r'^ask \| .*(" 3"|"max"|"months"|"stats"|"with"|"sort"|"1\.9"|"abc"|1\.5|7\.9|"range"|"docvalue_fields"|"terms")', "Elasticsearch shifts, wraps or doubles the values of unsigned_long, and reads what is asked about them in ways of its own"),
    (r"(unsigned_long|flattened|\w+_range) .*", r'400 and 200: .*Cannot search on field \[f|"query": "f:1"', "Pudu can search these without an index of their own"),
    (r"(date|date_nanos|date_range) .*", r"200 and 400: .*Cannot search on", "Pudu says why a field without an index and columns has no answer, Elasticsearch finds nothing"),
    (r"\w+_range .*", r'^ask \| \{("sort"|"docvalue_fields"|"size": 0, "aggs": \{"(months|max|stats|with|terms)")', "Elasticsearch sorts and shows ranges as raw bytes"),
    (r'\w+_range .*"index": "?false.*', r'^doc \| \{"gte": 5, "lte": 1\}', "Elasticsearch looks at the ends of a range only for its index"),
    (r'(date|date_nanos) .*"strict_date".*', r'"2024-02-30"|^ask \| ', "Elasticsearch reads 2024-02-30 as March 1 in this format"),
    (r"wildcard .*", r'"f": \[?""', "an empty text is found like any other"),
    (r"constant_keyword .*", r'"multi_match"', "a search in all fields leaves out those that are the same everywhere"),
    (r"(double|float|scaled_float) .*\"n\": .*", r'_ignored: only in Pudu: \["f\.n"\]', "a number too large for a sub-field is listed in _ignored"),
    (r"index (template )?runtime.*", r"^doc \| .*object mapping for", "a runtime field can have a value in the source, which Elasticsearch takes for an object once it has seen one"),
    (r"date(_nanos)? .*|ip .*", r"^mapping.*ignore_malformed: only in Pudu: false", "Pudu shows what was asked for, though it is the default"),
    (r'(float|half_float|double|scaled_float) .*("copy_to"|"n":).*', r"^doc \| .*|^ask .*exists", "a decimal that is copied into a long: Elasticsearch takes it or not, depending on the type it comes from"),
    (r"\w+_range .*", r'"stored_fields"|^mapping after .*"type": "object"', "Elasticsearch writes stored ranges as texts, and leaves an object behind for a copy it refuses"),
    (r"geo_point .*\"(fields|copy_to)\".*", r".*", "Elasticsearch gives sub-fields of points the geohash or parts of the point"),
    (r"geo_point .*", r"ignored_field_values: only in Pudu", "Pudu shows ignored points like other ignored values"),
    (r"(flattened|boolean) .*\"index\": false, \"doc_values\": false.*", r"^doc", "Elasticsearch does not look at values that nobody can ask for"),
    (r"flattened .*\"doc_values\": false.*", r'"raw"', "a field that is not there has no buckets"),
    (r"binary .*", r".*", "Elasticsearch counts, copies and shows lists of base64 texts in odd ways"),
    (r"(half_float|unsigned_long) .*\"store\".*", r'"stored_fields"', "stored values are shown like others"),
    (r"(double|float|scaled_float|date|geo_point) .*\"raw\".*", r"fields\.f\.raw", "large numbers as texts are written the way they came"),
    (r"date .*\"date(_optional_time)?\".*", r"\"stats\"", "a sum of far away dates is not exact to the millisecond"),
    (r"date .*\"locale\": \"de\".*", r"^create", "names of days and months are English ones"),
    (r"keyword .*\"nope\".*", r"^create", "analyzers and normalizers are not checked yet"),
    (r"text .*fielddata.*", r"Fielddata is disabled", "texts have no columns"),
    (r"index setting x", r"^create", "Pudu passes over settings it does not know"),
    (r"index runtime date", r"failed to parse date field \[\d+\]", "a number is milliseconds, whatever the format of a runtime field says"),
    (r"index template date", r"failed to parse date field \[1\.5\]", "there are no parts of a millisecond in what is asked"),
    (r"index (template )?runtime.*", r'"multi_match"', "a search in all fields leaves out runtime fields"),
    (r"index ignore all", r".*", "with ignore_malformed, a plain long grows into a double, and an object beside it is kept"),
    (r"scaled_float .*", r"hits\[22\]\.fields\.f: only in Elasticsearch: \[0\.0\]", "Elasticsearch shows 0 for the text NaN"),
    (r"(text|search_as_you_type) .*\"index\": \"?false.*", r"200 and 400: .*Cannot search on", "Pudu says that a text without an index has no answer in more cases"),
    (r"index subobjects", r"ignored_field_values", "Elasticsearch shows an object that it took apart as an ignored value"),
    (r"date_nanos .*", r"^ask \| ", "Pudu keeps milliseconds, and shows more digits only from the source"),
    (r"ip .*", r"Can only use (prefix|wildcard) queries", "Pudu compares addresses with patterns, Elasticsearch refuses to"),
    (r"version .*", r'^ask \| .*"(range|sort|term|match|terms|max)"', "Pudu compares versions as texts"),
    (r"(text|match_only_text|search_as_you_type|token_count) .*", r'^ask \| .*(hits|total|entries|fields\.f|buckets|value|avg|max|sum)', "words are not cut the way Elasticsearch does it yet"),
]


def shown(r):
    """What of an answer has to be the same."""
    if "hits" not in r:
        return {"error": True}
    # Scores have a comparison of their own.
    hits = [{k: v for k, v in h.items() if k in ("_id", "_source", "fields", "sort", "ignored", "_ignored", "ignored_field_values")} for h in r["hits"]["hits"]]
    for h in hits:
        if "_ignored" in h:
            h["_ignored"] = sorted(h["_ignored"])
    return {"total": r["hits"]["total"]["value"], "hits": hits, "aggs": r.get("aggregations")}


cache = {}
if (path := os.environ.get("CACHE")) and os.path.exists(path):
    cache = pickle.load(open(path, "rb"))


def make(x, index, b, values):
    """Makes an index with the documents it takes: the answers to that."""
    r = call(x, "PUT", f"/{index}", b)
    if r[0] != 200:
        return r, None, []
    return r, call(x, "GET", f"/{index}/_mapping")[1][index]["mappings"], [call(x, "PUT", f"/{index}/_doc/{n}", {"n": n, "f": v}) for n, v in enumerate(values)]


def ask(x, index, gone, asked):
    """What is found without some of the documents."""
    for n in gone:
        call(x, "DELETE", f"/{index}/_doc/{n}")
    call(x, "POST", f"/{index}/_refresh")
    l = [call(x, "POST", f"/{index}/_search", {"size": 50, "sort": ["n"], "track_total_hits": True, **q}) for q in asked]
    return call(x, "GET", f"/{index}/_mapping")[1][index]["mappings"], [(s, shown(a), a.get("error", {}).get("root_cause", "") if s >= 300 else "") for s, a in l]


def run(job):
    i, (name, b, values, asked) = job
    out, index, live = [], f"dm-{i}", False
    key = hashlib.sha256(json.dumps([b, values]).encode()).hexdigest()
    if key not in cache:
        cache[key], live = make(es, index, b, values), True
    r = [cache[key], make(pudu, index, b, values)]
    if r[0][0][0] != r[1][0][0]:
        out.append(("create", f"{r[0][0][0]} and {r[1][0][0]}: {json.dumps((r[0] if r[0][0][0] != 200 else r[1])[0][1])[:300]}"))
    if r[0][0][0] == r[1][0][0] == 200:
        if d := close(r[0][1], r[1][1], 0):
            out.append(("mapping", d))
        taken = [[n for n, s in enumerate(x[2]) if s[0] < 300] for x in r]
        for n in sorted(set(taken[0]) ^ set(taken[1])):
            s = [x[2][n] for x in r]
            out.append(("doc", f"{json.dumps(values[n])}: {s[0][0]} and {s[1][0]}: {json.dumps((s[0] if s[0][0] >= 300 else s[1])[1])[:260]}"))
        # From here on with the same documents.
        gone = [sorted(set(taken[k]) - set(taken[1 - k])) for k in (0, 1)]
        more = key + hashlib.sha256(json.dumps([gone[0], asked]).encode()).hexdigest()
        if more not in cache:
            if not live:
                make(es, index, b, values)
                live = True
            cache[more] = ask(es, index, gone[0], asked)
        a, p = cache[more], ask(pudu, index, gone[1], asked)
        if d := close(a[0], p[0], 0):
            out.append(("mapping after", d))
        for q, a, p in zip(asked, a[1], p[1]):
            if d := close(a[1], p[1], 1e-6):
                out.append(("ask", f"{json.dumps(q)}: {a[0]} and {p[0]}: {d[:200]} {json.dumps(a[2] or p[2])[:200] if a[2] or p[2] else ''}"))
    for x in (es, pudu) if live else (pudu,):
        call(x, "DELETE", f"/{index}")
    return name, len(values) + len(asked) + 1, out


with ThreadPoolExecutor(12) as pool:
    done = list(pool.map(run, enumerate(cases)))
if path:
    pickle.dump(cache, open(path, "wb"))
n = sum(d[1] for d in done)
bad, why = 0, Counter()
for name, _, out in done:
    for what, d in out:
        reason = next((r for f, d2, r in KNOWN if re.fullmatch(f, name) and re.search(d2, f"{what} | {d}")), None)
        if reason:
            why[reason] += 1
        else:
            bad += 1
            print(f"DIFFERENT {name} | {what} | {d}")
for reason, k in why.most_common():
    print(f"{k:6} known: {reason}")
if not only:
    for r in {k[2] for k in KNOWN} - set(why):
        print(f"no longer needed: {r}")
print(f"{len(done)} mappings, {n} requests compared, {bad} different and {sum(why.values())} known differences")
sys.exit(bad > 0)
