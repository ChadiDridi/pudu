#!/usr/bin/env python3
"""Compares the less common aggregations with Elasticsearch.

    diff_aggs.py http://127.0.0.1:9201 http://127.0.0.1:9202

Makes its own documents. With SHARDS=3 the index of Pudu is divided, and what looks at each part for
itself is left out. `geohex_grid`, `geo_line` and `categorize_text` are not here, because
Elasticsearch only runs them with a licence that costs money.
"""
import json
import os
import random
import sys
from concurrent.futures import ThreadPoolExecutor

from compare import call, close

es, pudu = sys.argv[1:3]
rnd = random.Random(11)
INDEX = os.environ.get("INDEX", "diff-aggs")
SHARDS = int(os.environ.get("SHARDS", 1))
WORDS = "user login failed timeout from remote host session expired retry upstream closed reset by peer".split()
T0 = 1_704_067_200_000
DAY = 86_400_000

MAPPING = {"properties": {
    "at": {"type": "date"}, "kind": {"type": "keyword"}, "word": {"type": "keyword"}, "tags": {"type": "keyword"}, "msg": {"type": "text"},
    "a": {"type": "double"}, "b": {"type": "double"}, "c": {"type": "integer"}, "many": {"type": "long"}, "n": {"type": "integer"}, "ok": {"type": "boolean"},
    "ip": {"type": "ip"}, "ip6": {"type": "ip"}, "place": {"type": "geo_point"}, "same": {"type": "integer"},
    "parts": {"type": "nested", "properties": {"size": {"type": "integer"}, "color": {"type": "keyword"}}}}}


def document(n):
    a = rnd.gauss(50, 12)
    d = {
        "at": T0 + rnd.randrange(400 * DAY), "kind": rnd.choice(["error", "warn", "info", "info", "info"]), "n": n, "a": round(a, 3), "b": round(a * 0.8 + rnd.gauss(3, 5), 3),
        "c": rnd.randrange(40), "many": [rnd.randrange(100) for _ in range(rnd.randrange(1, 5))], "ok": rnd.random() < 0.3, "same": 7,
        "word": rnd.choice(["ä", "été", "zebra", "zoo", "a b c", "ANTENNA", "x" * 30]), "tags": rnd.sample(["red", "green", "blue", "grey"], rnd.randrange(1, 4)),
        "ip": f"10.{rnd.randrange(4)}.{rnd.randrange(3)}.{rnd.randrange(250)}", "ip6": f"2001:db8:{rnd.randrange(4):x}:{rnd.randrange(3):x}::{rnd.randrange(999):x}",
        "parts": [{"size": rnd.randrange(9), "color": rnd.choice(["red", "blue"])} for _ in range(rnd.randrange(3))],
    }
    words = rnd.sample(WORDS, 5)
    if d["kind"] == "error":
        words += rnd.choices(["disk", "full", "broken"], k=2)
        d["tags"] = sorted({*d["tags"], "red"})
    d["msg"] = " ".join(words)
    if n % 9 == 0:
        del d["a"]
    if n % 7 == 0:
        del d["word"]
    if n % 50 == 0:
        del d["ip"]
    return d


docs = [document(n) for n in range(3000)]
for base in (es, pudu):
    call(base, "DELETE", f"/{INDEX}")
    settings = {"number_of_shards": SHARDS if base == pudu else 1, "number_of_replicas": 0}
    s, r = call(base, "PUT", f"/{INDEX}", {"settings": settings, "mappings": MAPPING})
    assert s == 200, r
    for i in range(0, len(docs), 1000):
        lines = "".join(json.dumps({"index": {"_id": str(d["n"])}}) + "\n" + json.dumps(d) + "\n" for d in docs[i:i + 1000])
        s, r = call(base, "POST", f"/{INDEX}/_bulk", lines.encode())
        assert s == 200 and not r["errors"], json.dumps(r)[:500]
    # One segment, so that what depends on their number is the same.
    call(base, "POST", f"/{INDEX}/_forcemerge?max_num_segments=1")
    call(base, "POST", f"/{INDEX}/_refresh")


def tidy(v):
    """Lists and objects in an order that does not depend on who made them."""
    if isinstance(v, dict):
        v = {k: tidy(x) for k, x in v.items()}
        if isinstance(v.get("fields"), list):
            v["fields"] = {f["name"]: f for f in v["fields"]}
        # Which of several equal ones comes first is up to the server.
        if isinstance(v.get("buckets"), list) and v["buckets"] and "score" in v["buckets"][0]:
            v["buckets"].sort(key=lambda b: (-round(b["score"], 9), str(b["key"])))
        return v
    return [tidy(x) for x in v] if isinstance(v, list) else v


ALL = {"match_all": {}}
SOME = {"range": {"n": {"lt": 700}}}
FEW = {"range": {"n": {"gte": 10, "lt": 13}}}
ONE = {"term": {"n": 10}}
NONE = {"term": {"n": -1}}
ERRORS = {"term": {"kind": "error"}}
BY_A = {"function_score": {"query": ALL, "field_value_factor": {"field": "a", "missing": 0}, "boost_mode": "replace"}}
SCRIPT = {"script": "doc['a'].size() == 0 ? 0 : doc['a'].value + 1"}


def months(unit, **more):
    return {"date_histogram": {"field": "at", "calendar_interval": "month"}, "aggs": {"r": {"rate": {"unit": unit, **more}}}}


def split(kind, sub):
    return {"terms": {"field": "kind"}, "aggs": {"s": {kind: sub}}}


rises = [{}, {"jlh": {}}, {"percentage": {}}, {"gnd": {}}, {"gnd": {"background_is_superset": False}}] + [
    {k: {"include_negatives": a, "background_is_superset": b}} for k in ("chi_square", "mutual_information") for a in (True, False) for b in (True, False)]
rises += [{"script_heuristic": {"script": "1.0 * params._subset_freq / (params._superset_freq + params._superset_size - params._subset_size)"}}]
sources = [{"m": {"date_histogram": {"field": "at", "calendar_interval": "month"}}}, {"k": {"terms": {"field": "kind"}}}]

aggs = {
    # Everything that is made from a query with these names is the same for few and many documents.
    "string_stats": {"string_stats": {"field": "kind"}}, "string_stats spread": {"string_stats": {"field": "word", "show_distribution": True}},
    "string_stats missing": {"string_stats": {"field": "word", "missing": "nothing", "show_distribution": True}}, "string_stats list": {"string_stats": {"field": "tags"}},
    "string_stats script": {"string_stats": {"script": "doc['kind'].value + '!'"}}, "string_stats nowhere": {"string_stats": {"field": "nope"}},
    "string_stats number": {"string_stats": {"field": "c"}}, "string_stats text": {"string_stats": {"field": "msg"}}, "string_stats by": split("string_stats", {"field": "word"}),
    "~boxplot": {"boxplot": {"field": "a"}}, "~boxplot list": {"boxplot": {"field": "many"}}, "~boxplot missing": {"boxplot": {"field": "a", "missing": 400}},
    "~boxplot script": {"boxplot": SCRIPT}, "boxplot keyword": {"boxplot": {"field": "kind"}}, "boxplot date": {"boxplot": {"field": "at"}}, "boxplot nowhere": {"boxplot": {"field": "nope"}},
    "~boxplot by": split("boxplot", {"field": "c"}), "~boxplot order": {"terms": {"field": "tags", "order": {"s.q1": "asc"}}, "aggs": {"s": {"boxplot": {"field": "a"}}}},
    "matrix_stats": {"matrix_stats": {"fields": ["a", "b", "c"]}}, "matrix_stats one": {"matrix_stats": {"fields": ["b"]}},
    "matrix_stats missing": {"matrix_stats": {"fields": ["a", "b"], "missing": {"a": 12}}}, "matrix_stats nowhere": {"matrix_stats": {"fields": ["nope"]}},
    "matrix_stats partly": {"matrix_stats": {"fields": ["a", "nope"]}}, "matrix_stats keyword": {"matrix_stats": {"fields": ["a", "kind"]}}, "matrix_stats by": split("matrix_stats", {"fields": ["a", "c"]}),
    "matrix_stats same": {"matrix_stats": {"fields": ["same", "a"]}},
    **{f"matrix_stats {m}": {"matrix_stats": {"fields": ["many", "a"], "mode": m}} for m in ("avg", "sum", "min", "max", "median", "nope")},
    **{f"t_test {t}": {"t_test": {"a": {"field": "a"}, "b": {"field": "b"}, "type": t}} for t in ("paired", "homoscedastic", "heteroscedastic", "nope")},
    **{f"t_test close {t}": {"t_test": {"a": SCRIPT, "b": {"script": "(doc['a'].size() == 0 ? 0 : doc['a'].value) + doc['c'].value % 3"}, "type": t}} for t in ("paired", "homoscedastic", "heteroscedastic")},
    **{f"t_test groups {t}": {"t_test": {"a": {"field": "a", "filter": ERRORS}, "b": {"field": "a", "filter": {"term": {"kind": "info"}}}, "type": t}} for t in ("paired", "homoscedastic", "heteroscedastic")},
    "t_test half": {"t_test": {"a": {"field": "a", "filter": ERRORS}, "b": {"field": "a"}}}, "t_test same": {"t_test": {"a": {"field": "a"}, "b": {"field": "a"}}},
    "t_test missing": {"t_test": {"a": {"field": "a", "missing": 50}, "b": {"field": "b"}, "type": "paired"}}, "t_test nowhere": {"t_test": {"a": {"field": "nope"}, "b": {"field": "b"}}},
    "t_test keyword": {"t_test": {"a": {"field": "kind"}, "b": {"field": "b"}}}, "t_test by": split("t_test", {"a": {"field": "a"}, "b": {"field": "c"}, "type": "homoscedastic"}),
    "t_test list": {"t_test": {"a": {"field": "many"}, "b": {"field": "c"}}}, "t_test constant": {"t_test": {"a": {"field": "same"}, "b": {"field": "b"}}},
    **{f"rate {u}": months(u) for u in ("second", "minute", "hour", "day", "week", "month", "quarter", "year", "nope")}, "rate": {"date_histogram": {"field": "at", "calendar_interval": "month"}, "aggs": {"r": {"rate": {}}}},
    "rate sum": months("day", field="c"), "rate count": months("week", field="many", mode="value_count"), "rate script": months("day", **SCRIPT), "rate nowhere": months("day", field="nope"),
    "rate keyword": months("day", field="kind"), "rate mode": months("day", mode="sum"), "rate alone": {"rate": {"unit": "day"}}, "rate in terms": split("rate", {"unit": "day"}),
    "rate fixed": {"date_histogram": {"field": "at", "fixed_interval": "10d"}, "aggs": {"r": {"rate": {"unit": "hour", "field": "c"}}}},
    "rate fixed month": {"date_histogram": {"field": "at", "fixed_interval": "10d"}, "aggs": {"r": {"rate": {"unit": "month"}}}}, "rate week month": {"date_histogram": {"field": "at", "calendar_interval": "week"}, "aggs": {"r": {"rate": {"unit": "month"}}}},
    "rate zone": {"date_histogram": {"field": "at", "calendar_interval": "month", "time_zone": "Europe/Paris"}, "aggs": {"r": {"rate": {"unit": "hour"}}}},
    "rate below": {"date_histogram": {"field": "at", "calendar_interval": "quarter"}, "aggs": {"k": {"terms": {"field": "kind", "order": {"r": "desc"}}, "aggs": {"r": {"rate": {"unit": "month", "field": "c"}}}}}},
    "rate week": {"date_histogram": {"field": "at", "calendar_interval": "week", "min_doc_count": 1}, "aggs": {"k": {"terms": {"field": "kind"}, "aggs": {"r": {"rate": {"unit": "day"}}}}}},
    "rate composite": {"composite": {"sources": sources, "size": 20}, "aggs": {"r": {"rate": {"unit": "day", "field": "c"}}}}, "rate derivative": {"date_histogram": {"field": "at", "calendar_interval": "month"}, "aggs": {"r": {"rate": {"unit": "day"}}, "d": {"derivative": {"buckets_path": "r"}}}},
    "derivative gaps": {"date_histogram": {"field": "at", "calendar_interval": "month"}, "aggs": {"r": {"avg": {"field": "c"}}, "d": {"derivative": {"buckets_path": "r", "unit": "day"}}, "y": {"derivative": {"buckets_path": "r", "unit": "1y"}}, "h": {"derivative": {"buckets_path": "_count", "unit": "month"}}, "e": {"serial_diff": {"buckets_path": "r", "lag": 2}}, "m": {"moving_fn": {"buckets_path": "r", "window": 3, "script": "MovingFunctions.max(values)"}}}},
    **{f"ip_prefix {n}": {"ip_prefix": {"field": "ip", "prefix_length": n}, "aggs": {"x": {"max": {"field": "c"}}}} for n in (0, 1, 8, 15, 16, 24, 32, 33, -1)},
    **{f"ip_prefix six {n}": {"ip_prefix": {"field": "ip6", "prefix_length": n, "is_ipv6": True, "min_doc_count": 2}} for n in (0, 16, 47, 48, 64, 128, 129)},
    "ip_prefix keyed": {"ip_prefix": {"field": "ip", "prefix_length": 16, "keyed": True, "append_prefix_length": True}}, "ip_prefix keyword": {"ip_prefix": {"field": "kind", "prefix_length": 16}},
    "ip_prefix by": split("ip_prefix", {"field": "ip", "prefix_length": 14}), "ip_prefix no length": {"ip_prefix": {"field": "ip"}}, "ip_prefix nowhere": {"ip_prefix": {"field": "nope", "prefix_length": 4}},
    "sampler": {"sampler": {"shard_size": 50}, "aggs": {"x": {"stats": {"field": "a"}}, "k": {"terms": {"field": "kind"}}}}, "sampler default": {"sampler": {}, "aggs": {"x": {"max": {"field": "n"}}}},
    "sampler none": {"sampler": {"shard_size": 0}}, "sampler by": {"terms": {"field": "tags"}, "aggs": {"s": {"sampler": {"shard_size": 7}, "aggs": {"x": {"sum": {"field": "a"}}}}}},
    "sampler order": {"terms": {"field": "tags", "order": {"s>x": "asc"}}, "aggs": {"s": {"sampler": {"shard_size": 7}, "aggs": {"x": {"sum": {"field": "a"}}}}}},
    "sampler in sampler": {"sampler": {"shard_size": 60}, "aggs": {"s": {"sampler": {"shard_size": 9}, "aggs": {"x": {"stats": {"field": "a"}}}}}}, "sampler nested": {"sampler": {"shard_size": 30}, "aggs": {"p": {"nested": {"path": "parts"}, "aggs": {"c": {"terms": {"field": "parts.color"}}}}}},
    **{f"diversified {f} {m}": {"diversified_sampler": {"shard_size": 60, "field": f, "max_docs_per_value": m}, "aggs": {"x": {"stats": {"field": "a"}}, "k": {"terms": {"field": f, "size": 40}}}} for f in ("kind", "c", "at") for m in (1, 5, 1000)},
    "diversified script": {"diversified_sampler": {"shard_size": 30, "script": "doc['c'].value % 4", "max_docs_per_value": 3}, "aggs": {"x": {"stats": {"field": "a"}}}}, "diversified nothing": {"diversified_sampler": {"shard_size": 30}},
    "random_sampler": {"random_sampler": {"probability": 1, "seed": 5}, "aggs": {"x": {"stats": {"field": "a"}}}}, "random_sampler much": {"random_sampler": {"probability": 0.8}}, "random_sampler nothing": {"random_sampler": {}},
    "random_sampler inside": split("random_sampler", {"probability": 0.1}),
    "variable one": {"variable_width_histogram": {"field": "a", "buckets": 1}, "aggs": {"x": {"sum": {"field": "c"}}}}, "variable all": {"variable_width_histogram": {"field": "c", "buckets": 100}, "aggs": {"x": {"sum": {"field": "c"}}, "k": {"terms": {"field": "kind"}}}},
    "variable nowhere": {"variable_width_histogram": {"field": "nope", "buckets": 3}}, "variable keyword": {"variable_width_histogram": {"field": "kind", "buckets": 3}}, "variable none": {"variable_width_histogram": {"field": "a", "buckets": 0}}, "variable date": {"variable_width_histogram": {"field": "at", "buckets": 3}},
    "~percentiles": {"percentiles": {"field": "a"}}, "~percentiles list": {"percentiles": {"field": "many", "percents": [0, 5, 33.3, 66, 98.9, 100]}}, "~deviation": {"median_absolute_deviation": {"field": "a"}},
}
for n, r in enumerate(rises):
    aggs[f"significant_terms {n}"] = {"significant_terms": {"field": "tags", **r}}
    aggs[f"significant_text {n}"] = {"significant_text": {"field": "msg", "size": 30, **r}}
aggs |= {
    "significant number": {"significant_terms": {"field": "c", "min_doc_count": 2, "size": 50}}, "significant bool": {"significant_terms": {"field": "ok", "min_doc_count": 1}},
    "significant others": {"significant_terms": {"field": "tags", "background_filter": {"term": {"kind": "info"}}}}, "significant text others": {"significant_text": {"field": "msg", "size": 30, "background_filter": {"range": {"n": {"lt": 2000}}}}},
    "significant number others": {"significant_terms": {"field": "c", "min_doc_count": 2, "background_filter": SOME}}, "significant include": {"significant_text": {"field": "msg", "include": "[a-f].*", "exclude": "disk"}},
    "significant copies": {"significant_text": {"field": "msg", "size": 30, "filter_duplicate_text": True}}, "significant from": {"significant_text": {"field": "msg", "source_fields": ["kind", "msg"], "size": 30}},
    "significant keyword": {"significant_text": {"field": "kind"}}, "significant text by": {"filters": {"filters": {"x": ERRORS, "y": {"term": {"ok": True}}}}, "aggs": {"s": {"significant_text": {"field": "msg", "size": 30}}}},
    "significant in sampler": {"sampler": {"shard_size": 300}, "aggs": {"s": {"significant_text": {"field": "msg", "size": 30}}}}, "significant sub": {"significant_terms": {"field": "tags"}, "aggs": {"x": {"avg": {"field": "a"}}}}, "significant nope": {"significant_terms": {"field": "tags", "nope": {}}},
}
BY = lambda order, body: {"terms": {"field": "tags", "order": {order: "desc"}}, "aggs": {"x": {"extended_stats": {"field": "a", **body}}, "y": {"bucket_script": {"buckets_path": {"u": "x.std_upper", "l": "x.std_lower"}, "script": "params.u - params.l"}}}}
aggs |= {
    **{f"sigma {s}": {"extended_stats": {"field": "a", "sigma": s}} for s in (0, 1, 2.5, 3, "3", -1, "x", None)},
    "sigma order": BY("x.std_upper", {"sigma": 3}), "sigma order lower": BY("x.std_lower", {}), "sigma order nope": BY("x.std_upper_sampling", {}), "sigma avg": {"avg": {"field": "a", "sigma": 2}},
}
# Options that are whole numbers, and what can be written instead.
for n in (0, -1, 1, 3, "3", 2.7, "x", None, [], {}, True, 2147483648, 1e300):
    aggs |= {
        f"whole terms {n}": {"terms": {"field": "tags", "size": n}}, f"whole least {n}": {"terms": {"field": "tags", "min_doc_count": n}}, f"whole shard {n}": {"terms": {"field": "tags", "size": 1, "shard_size": n}},
        f"whole rare {n}": {"rare_terms": {"field": "c", "max_doc_count": n}}, f"whole histogram {n}": {"histogram": {"field": "a", "interval": 10, "min_doc_count": n}},
        f"whole month {n}": {"date_histogram": {"field": "at", "calendar_interval": "month", "min_doc_count": n}}, f"whole auto {n}": {"auto_date_histogram": {"field": "at", "buckets": n}},
        f"whole top {n}": {"top_hits": {"size": n, "sort": ["n"], "_source": False}}, f"whole composite {n}": {"composite": {"size": n, "sources": sources}},
        f"whole variable {n}": {"variable_width_histogram": {"field": "nope", "buckets": n}}, f"whole variable shard {n}": {"variable_width_histogram": {"field": "nope", "buckets": 2, "shard_size": n}},
        f"whole variable buffer {n}": {"variable_width_histogram": {"field": "nope", "buckets": 2, "initial_buffer": n}}, f"whole diversified {n}": {"diversified_sampler": {"field": "kind", "shard_size": 50, "max_docs_per_value": n}, "aggs": {"x": {"sum": {"field": "a"}}}},
        f"whole prefix {n}": {"ip_prefix": {"field": "ip", "prefix_length": n}}, f"whole significant {n}": {"significant_terms": {"field": "tags", "size": n}},
    }

# What buckets are sorted by, how numbers and dates are written, and options that are easy to forget.
AVG = {"x": {"avg": {"field": "c"}}}
MONTH = {"field": "at", "calendar_interval": "month"}
TENS = {"field": "a", "interval": 20}
RANGES = [{"to": "2024-06-01"}, {"from": "2024-06-01", "to": "2024-09-15T10:00:00"}, {"from": "2024-09-15||/M"}]
TWO = {"i": {"term": {"kind": "info"}}, "e": {"term": {"kind": "error"}}}
ORDERS = [{"_key": "desc"}, {"_key": "asc"}, {"_count": "desc"}, {"_count": "asc"}, {"x": "asc"}, {"x.value": "desc"}, [{"_count": "asc"}, {"_key": "desc"}], [{"x": "desc"}, {"_count": "asc"}],
          {"nope": "asc"}, "x", {"_key": "up"}, {"_key": "ASC"}, [], {}, {"_key": "asc", "_count": "asc"}, {"": "asc"}, 5, ["_key"]]
for n, o in enumerate(ORDERS):
    aggs |= {
        f"order histogram {n}": {"histogram": {**TENS, "order": o, "min_doc_count": 1}, "aggs": AVG}, f"order histogram keyed {n}": {"histogram": {**TENS, "order": o, "keyed": True}, "aggs": {"x": {"sum": {"field": "c"}}}},
        f"order month {n}": {"date_histogram": {**MONTH, "order": o, "min_doc_count": 1}, "aggs": AVG}, f"order zone {n}": {"date_histogram": {**MONTH, "order": o, "time_zone": "America/New_York"}, "aggs": {"x": {"sum": {"field": "c"}}}},
        f"order terms {n}": {"terms": {"field": "tags", "order": o}, "aggs": AVG}, f"order multi_terms {n}": {"multi_terms": {"terms": [{"field": "tags"}, {"field": "kind"}], "order": o, "size": 5}, "aggs": AVG},
        f"order number {n}": {"terms": {"field": "c", "order": o, "size": 7}, "aggs": AVG},
        f"order pipes {n}": {"date_histogram": {**MONTH, "order": o}, "aggs": {"x": {"sum": {"field": "c"}}, "d": {"derivative": {"buckets_path": "x"}}, "c": {"cumulative_sum": {"buckets_path": "x"}}, "m": {"moving_fn": {"buckets_path": "x", "window": 3, "script": "MovingFunctions.unweightedAvg(values)"}}}},
        f"order rate {n}": {"date_histogram": {**MONTH, "order": o, "min_doc_count": 1}, "aggs": {"x": {"rate": {"unit": "day"}}}},
    }
PATHS = {
    "avg": {"avg": {"field": "a"}}, "st": {"stats": {"field": "a"}}, "ex": {"extended_stats": {"field": "a"}}, "card": {"cardinality": {"field": "kind"}}, "pr": {"percentile_ranks": {"field": "a", "values": [50]}},
    "pc": {"percentiles": {"field": "a", "percents": [50, 99.9]}}, "mad": {"median_absolute_deviation": {"field": "a"}}, "wa": {"weighted_avg": {"value": {"field": "a"}, "weight": {"field": "c"}}},
    "bx": {"boxplot": {"field": "a"}}, "ss": {"string_stats": {"field": "kind"}}, "tt": {"t_test": {"a": {"field": "a"}, "b": {"field": "b"}, "type": "heteroscedastic"}}, "tm": {"top_metrics": {"metrics": {"field": "a"}, "sort": {"n": "desc"}}},
    "th": {"top_hits": {"size": 1}}, "ms": {"matrix_stats": {"fields": ["a"]}}, "gb": {"geo_centroid": {"field": "nope"}}, "ns": {"nested": {"path": "parts"}}, "vc": {"value_count": {"field": "a"}}, "te": {"terms": {"field": "kind"}, "aggs": {"avg": {"avg": {"field": "a"}}}},
    "f": {"filter": {"term": {"kind": "info"}}, "aggs": {"avg": {"avg": {"field": "a"}}, "st": {"stats": {"field": "a"}}, "g": {"filter": ALL, "aggs": {"avg": {"max": {"field": "a"}}}}, "k": {"terms": {"field": "kind"}}}},
    "sm": {"scripted_metric": {"init_script": "state.x=1", "map_script": "state.x+=1", "combine_script": "return state.x", "reduce_script": "return 1"}}, "sa": {"sampler": {"shard_size": 5}, "aggs": {"avg": {"avg": {"field": "a"}}}},
}
for p in """avg avg.value avg.x avg[value] nope nope.x st st.avg st.std_deviation st.nope ex ex.std_upper ex.std_deviation_bounds.upper ex.variance_sampling ex.nope card card.value pc pc.75 pr.51 mad mad.x wa
            bx bx.nope ss ss.count ss.entropy tt tt.value tm tm.a tm.b tm[a] th ms ms.a gb f f.doc_count f>avg f>avg.value f>st f>st.max f>nope f>g>avg f>g f>k te te>avg te._bucket_count ns sm sa>avg vc _count _key
            _nope _count.x""".split():
    aggs[f"path {p}"] = {"terms": {"field": "tags", "size": 4, "order": {p: "desc"}}, "aggs": PATHS}
FORMATS = ["0", "0.0", "#,##0.00", "0.0%", "0.00E0", "000.#", "'n'0", "0.0.0", "yyyy-MM", "epoch_second", "strict_date_hour", "nope", "dd/MM/yyyy HH:mm||yyyy", "EEE, d MMM uuuu h:mm a", "YYYY-'W'ww"]
for f in FORMATS:
    W = {"format": f}
    aggs |= {f"format {f} {t}": {t: {"field": "a", **W}} for t in ("avg", "sum", "min", "stats", "extended_stats", "value_count", "missing")}
    aggs |= {f"format {f} date {t}": {t: {"field": "at", **W}} for t in ("avg", "max", "stats", "value_count")}
    aggs |= {f"format {f} nowhere {t}": {t: {"field": "nope", **W}} for t in ("avg", "sum", "stats")}
    aggs |= {
        f"~format {f} percentiles": {"percentiles": {"field": "same", "percents": [50, 99], **W}}, f"~format {f} percentiles list": {"percentiles": {"field": "same", "percents": [50], "keyed": False, **W}},
        f"~format {f} deviation": {"median_absolute_deviation": {"field": "same", **W}}, f"~format {f} boxplot": {"boxplot": {"field": "same", **W}}, f"format {f} t_test": {"t_test": {"a": {"field": "a"}, "b": {"field": "b"}, **W}},
        f"format {f} weighted": {"weighted_avg": {"value": {"field": "a"}, "weight": {"field": "c"}, **W}}, f"format {f} rate": months("day", field="c", **W), f"format {f} keyword": {"terms": {"field": "kind", **W}},
        f"format {f} terms": {"terms": {"field": "c", "size": 5, **W}}, f"format {f} terms date": {"terms": {"field": "at", "size": 5, **W}}, f"format {f} multi_terms": {"multi_terms": {"terms": [{"field": "c", **W}, {"field": "kind"}], "size": 5}},
        f"format {f} histogram": {"histogram": {**TENS, **W}}, f"format {f} histogram keyed": {"histogram": {**TENS, "keyed": True, **W}}, f"format {f} month": {"date_histogram": {**MONTH, **W}}, f"format {f} zone": {"date_histogram": {**MONTH, "time_zone": "Asia/Kolkata", **W}},
        f"format {f} auto": {"auto_date_histogram": {"field": "at", "buckets": 5, "time_zone": "+03:00", **W}}, f"format {f} range": {"range": {"field": "a", "ranges": [{"to": 30.255}, {"from": 30.255, "to": 60}], **W}}, f"format {f} range keyed": {"range": {"field": "a", "ranges": [{"from": 30}], "keyed": True, **W}},
        f"format {f} date_range": {"date_range": {"field": "at", "ranges": [{"from": "now-3000d/d", "to": "now-1d/d"}], **W}}, f"format {f} bool": {"terms": {"field": "ok", **W}}, f"format {f} rare": {"rare_terms": {"field": "c", "max_doc_count": 3, **W}},
        f"format {f} variable": {"variable_width_histogram": {"field": "same", "buckets": 2, **W}}, f"format {f} cardinality": {"cardinality": {"field": "a", **W}},
        f"format {f} pipes": {"date_histogram": MONTH, "aggs": {"x": {"sum": {"field": "c"}}, "a": {"derivative": {"buckets_path": "x", "unit": "day", **W}}, "b": {"cumulative_sum": {"buckets_path": "x", **W}}, "c": {"serial_diff": {"buckets_path": "x", **W}},
                              "d": {"moving_fn": {"buckets_path": "x", "window": 2, "script": "MovingFunctions.max(values)", **W}}, "e": {"normalize": {"buckets_path": "x", "method": "percent_of_sum", **W}}, "f": {"bucket_script": {"buckets_path": {"x": "x"}, "script": "params.x / 7", **W}}}},
        **{f"format {f} {s}": {"filter": ALL, "aggs": {"t": {"terms": {"field": "tags"}, "aggs": AVG}, "s": {s: {"buckets_path": "t>x", **W}}}} for s in ("avg_bucket", "sum_bucket", "max_bucket", "stats_bucket", "extended_stats_bucket", "percentiles_bucket")},
    }
for z in ("UTC", "+05:00", "America/New_York", "nope"):
    aggs |= {f"zone {z}": {"date_range": {"field": "at", "ranges": RANGES, "time_zone": z}}, f"zone {z} format": {"date_range": {"field": "at", "ranges": [{"from": "01/06/2024", "to": "now/d"}], "format": "dd/MM/yyyy", "time_zone": z}},
             f"zone {z} composite": {"composite": {"size": 5, "sources": [{"m": {"date_histogram": {"field": "at", "calendar_interval": "day", "format": "yyyy-MM-dd", "time_zone": z}}}]}}}
aggs |= {
    "option errors": {"terms": {"field": "tags", "show_term_doc_count_error": True}}, "option errors multi": {"multi_terms": {"terms": [{"field": "tags"}, {"field": "kind"}], "show_term_doc_count_error": True}},
    "option filters": {"filters": {"filters": TWO, "keyed": False}}, "option filters other": {"filters": {"filters": TWO, "other_bucket": True, "keyed": False}}, "option filters key": {"filters": {"filters": TWO, "other_bucket_key": "a"}},
    "option filters key list": {"filters": {"filters": TWO, "other_bucket_key": "a", "keyed": False}, "aggs": AVG}, "option filters list": {"filters": {"filters": list(TWO.values()), "other_bucket_key": "o"}}, "option filters list keyed": {"filters": {"filters": list(TWO.values()), "keyed": True}},
    "option date_range": {"date_range": {"field": "at", "ranges": RANGES}}, "option date_range keyed": {"date_range": {"field": "at", "ranges": RANGES, "keyed": True}}, "option date_range missing": {"date_range": {"field": "at", "ranges": RANGES, "missing": "2024-07-01"}},
    "option date_range bad": {"date_range": {"field": "at", "ranges": RANGES, "format": "yyyy"}}, "option date_range numbers": {"date_range": {"field": "at", "ranges": [{"from": 1717200000000}], "format": "yyyy"}},
    "option ip_range missing": {"ip_range": {"field": "ip", "ranges": [{"to": "10.0.0.50", "key": "k"}, {"from": "10.1.0.0"}], "missing": "10.0.0.1"}}, "option ip_range mask": {"ip_range": {"field": "ip", "ranges": [{"mask": "10.0.0.0/9"}, {"from": "10.0.0.5"}], "keyed": True}},
    "option ip_prefix missing": {"ip_prefix": {"field": "ip", "prefix_length": 16, "missing": "9.9.9.9"}}, "option ip_range bad": {"ip_range": {"field": "ip", "ranges": [{"to": "10.0.0.50"}], "missing": "x"}},
    "option multi missing": {"multi_terms": {"terms": [{"field": "tags"}, {"field": "word", "missing": "-"}], "size": 40, "order": {"_key": "desc"}}, "aggs": AVG}, "option multi missing same": {"multi_terms": {"terms": [{"field": "kind"}, {"field": "word", "missing": "zoo"}], "size": 40}},
    "option multi missing number": {"multi_terms": {"terms": [{"field": "kind"}, {"field": "a", "missing": 1.5}], "size": 3}}, "option missing missing": {"missing": {"field": "a", "missing": 3}}, "option missing": {"missing": {"field": "a"}},
    **{f"option percents {p}": {"percentiles": {"field": "same", "percents": p}} for p in ([101], ["x"], [], [-1], ["50"], [0, 100], 50, None)}, **{f"option ranks {p}": {"percentile_ranks": {"field": "same", "values": p}} for p in ([], ["x"], ["7"], [5, 7, 9])},
    **{f"option bucket percents {p}": {"filter": ALL, "aggs": {"t": {"terms": {"field": "tags"}, "aggs": AVG}, "s": {"percentiles_bucket": {"buckets_path": "t>x", "percents": p}}}} for p in ([101], [], [0, 50.5, 100])},
    **{f"option compression {c} {t}": {t: {"field": "same", **({"tdigest": {"compression": c}} if t == "percentiles" else {"compression": c})}} for c in (-1, 0, 10, 1000) for t in ("boxplot", "median_absolute_deviation", "percentiles")},
    **{f"option digits {d}": {"percentiles": {"field": "same", "percents": [50], "hdr": {"number_of_significant_value_digits": d}}} for d in (-1, 6)}, "option both digests": {"percentiles": {"field": "same", "tdigest": {}, "hdr": {}}},
    "option scores": {"top_hits": {"size": 2, "sort": ["n"], "_source": False, "track_scores": True}}, "option scores by": {"terms": {"field": "tags"}, "aggs": {"t": {"top_hits": {"size": 1, "from": 1, "sort": [{"n": "desc"}], "_source": False, "track_scores": True}}}},
    "option columns": {"top_hits": {"size": 1, "sort": ["n"], "_source": False, "docvalue_fields": ["kind", {"field": "at", "format": "yyyy"}, {"field": "c", "format": "000.0"}], "fields": ["c", {"field": "at", "format": "dd.MM."}]}},
    "option global": {"global": {"x": 1}}, "option filter": {"filter": {}}, "option value type": {"weighted_avg": {"value": {"field": "a"}, "weight": {"field": "c"}, "value_type": "double"}}, "option weighted part": {"weighted_avg": {"value": {"field": "a", "x": 1}, "weight": {"field": "c"}}},
    "option composite part": {"composite": {"sources": [{"k": {"terms": {"field": "kind", "x": 1}}}]}}, "option composite format": {"composite": {"sources": [{"k": {"terms": {"field": "c", "format": "0"}}}]}}, "option multi part": {"multi_terms": {"terms": [{"field": "tags", "x": 1}, {"field": "kind"}]}},
    "option bounds": {"date_histogram": {**MONTH, "extended_bounds": {"min": "2023-11", "max": "2025-06"}, "format": "yyyy-MM"}, "aggs": AVG}, "option bounds number": {"date_histogram": {**MONTH, "extended_bounds": {"min": 1690000000000, "max": 1740000000000}}}, "option hard": {"date_histogram": {**MONTH, "hard_bounds": {"min": "2024-03", "max": "2024-07"}, "format": "yyyy-MM"}},
    **{f"option {k} {b}": {"histogram": {"field": "c", "interval": 3, "offset": 1, k: b}} for k in ("extended_bounds", "hard_bounds") for b in (
        {"min": 9, "max": 3}, {"min": 3, "max": 3}, {"min": -8}, {"max": 60}, {"max": 4}, {"min": 5}, {"min": "3", "max": "9"}, {"min": "x"}, {}, {"min": None, "max": 4}, {"min": 3, "x": 1}, [1, 2], "x", {"min": 5, "max": 17.5})},
    **{f"option date {k} {b}": {"date_histogram": {**MONTH, k: b}} for k in ("extended_bounds", "hard_bounds") for b in (
        {"min": "2024-03", "max": "2024-02"}, {"min": "2024-03", "max": "2024-03"}, {"min": "2023-03"}, {"max": "2024-03"}, {"max": "2026-03"}, {"min": "x"}, {}, {"min": None, "max": "2024-04"}, {"min": 1717200000000},
        {"min": 1717200000000.5}, {"min": "2024-03", "x": 1}, "x", {"min": "2024-03-15", "max": "2024-07-15"}, {"max": "2024-03-01T00:00:00.001Z"}, {"min": "2024||/y", "max": "2024-07-01||-1M/M"})},
    **{f"option both {h} {e}": {"histogram": {"field": "c", "interval": 3, "hard_bounds": h, "extended_bounds": e}, "aggs": AVG} for h in ({"min": 3, "max": 20}, {"max": 60}) for e in ({"min": 0, "max": 9}, {"min": 5, "max": 9}, {"min": 3, "max": 20}, {"max": 50}, {"max": 70})},
    **{f"option both dates {e}": {"date_histogram": {**MONTH, "hard_bounds": {"min": "2024-03", "max": "2024-06"}, "extended_bounds": e}} for e in ({"min": "2024-01"}, {"min": "2024-03", "max": "2024-06"}, {"max": "2024-07"})},
    **{f"option date_range {r} {f}": {"date_range": {"field": "at", "ranges": [r], **({"format": f} if f else {})}} for f in (None, "epoch_second", "yyyy", "yyyyMMdd") for r in ({"from": 2024}, {"to": 2024.9}, {"from": 5}, {"to": 20241}, {"from": -5}, {"from": 1717200000, "to": 1719200000}, {"from": True}, {"from": 20240601, "to": "20240901"})},
    **{f"option range {r} {f}": {"range": {"field": "at", "ranges": [r], **({"format": f} if f else {})}} for f in (None, "epoch_second", "yyyy") for r in ({"from": 2024}, {"to": 1717200000000}, {"from": "2024"}, {"from": "1717200000", "to": "1719200000"})},
}


def pick(r, name=""):
    r = tidy(r["aggregations"]["r"])
    # This is about the order alone. What is in the buckets has cases of its own.
    return [(b["key"], b["doc_count"]) for b in r["buckets"]] if name.startswith("path") else r


# Where Elasticsearch 8.17 is wrong, and why. All are looked at again in the other direction below.
KNOWN = {
    "variable all": "the aggregations in the buckets get other documents than those of the bucket",
    "significant bool": "`key_as_string` is no string",
    "significant text by": "fails if nothing is in the first bucket",
    "whole composite": "a size that cannot be is an error of the server",
    "whole top": "takes no `top_hits` with a size of 0",
    "sigma order nope": "says nothing about a wrong order if there are no buckets",
    "path": "says nothing about a wrong order if there are no buckets",
    "order": "says nothing about a wrong order if there are no buckets",
    "off": "does not know how far off the counts may be",
    "nowhere": "refuses some formats for fields that are not there. Another index could have them as a date",
    "whisker": "finds no lower whisker if all values are the same",
    "half": "half of the values are below 7 if all are 7",
    "scores": "weighs words otherwise",
    "offset": "does not take the `offset` into account for `hard_bounds`",
    "missing": "sorts buckets without a value first in one of the two directions",
}


def without(v, wrong):
    """The same without the parts that `wrong(key, value)` picks."""
    if isinstance(v, dict):
        return {k: without(x, wrong) for k, x in v.items() if not wrong(k, x)}
    return [without(x, wrong) for x in v] if isinstance(v, list) else v


def reason(name, a, b, d, tol):
    """Whether two different answers are one of the known cases, and different in nothing else."""
    why = next((why for k, why in KNOWN.items() if name.startswith(k)), None)
    status = (a.get("status", 200), b.get("status", 200))
    if "boxplot" in name and status == (200, 200):
        gone = set()

        def whisker(k, x):
            if isinstance(x, dict) and x.get("lower") == "NaN" and x.get("min") != "Infinity":
                gone.add(k)
                return x["min"] != x["max"]
            return k.startswith("lower") and x == "NaN"

        left = without(a, whisker)
        # Where the one has no whisker, the other has the value itself.
        same = close(tidy(left["aggregations"]["r"]), pick(b), tol)
        while same and same.split(": only in Pudu: ")[0].rsplit(".", 1)[-1] in ("lower", "lower_as_string"):
            path = same.split(": ")[0]
            at, there = left["aggregations"]["r"], pick(b)
            steps = [int(s) if s.isdigit() else s for s in path.replace("[", ".").replace("]", "").split(".") if s]
            for s in steps[:-1]:
                at, there = at[s], there[s]
            if there["lower"] != there["min"] or there["min"] != at["min"]:
                return None
            at[steps[-1]] = there[steps[-1]]
            same = close(tidy(left["aggregations"]["r"]), pick(b), tol)
        return KNOWN["whisker"] if gone and same is None else None
    if name.startswith("whole top"):
        return why if name.split()[-1] in ("0", "None") else None
    if "-1 and 0" in d and close(json.loads(json.dumps(pick(a)).replace('upper_bound": -1', 'upper_bound": 0')), pick(b), 1e-7) is None:
        return KNOWN["off"]
    if " nowhere " in name and a.get("status") == 400 and "pattern" in json.dumps(a):
        return KNOWN["nowhere"]
    if name.startswith("option ranks") and d.endswith("50.0 and 100.0"):
        half = lambda k, x: k == "7.0"
        return KNOWN["half"] if without(pick(a), half) == without(pick(b), half) else None
    if name.startswith("option hard_bounds") and "entries" in d:
        # Those that begin within the bounds.
        lo, hi = (float(json.loads(name.split(" ", 2)[2].replace("'", '"').replace("None", "null")).get(k) or e) for k, e in (("min", "-inf"), ("max", "inf")))
        right = [x["key"] for x in b["aggregations"]["r"]["buckets"]]
        return KNOWN["offset"] if right == [k for k in range(-2, 60, 3) if lo <= k <= hi and k <= 37] else None
    if name.startswith("path ") and status == (200, 200) and name_of_query == "few":
        if sorted(pick(a, name)) != sorted(pick(b, name)):
            return None
        # Those that have a value are in the same order.
        path = name.split()[1].split(".")
        value = lambda x: x[path[0]].get(path[1] if len(path) > 1 else "value")
        l = [[x["key"] for x in r["aggregations"]["r"]["buckets"] if value(x) not in (None, "NaN")] for r in (a, b)]
        return KNOWN["missing"] if l[0] == l[1] else None
    if name.startswith("option scores") and "_score" in d:
        score = lambda k, x: k in ("_score", "max_score")
        return KNOWN["scores"] if without(pick(a), score) == without(pick(b), score) else None
    if name.startswith(("sigma order nope", "path", "order")):
        return why if name_of_query == "none" and "Invalid aggregation order path" in json.dumps(b) else None
    if name == "variable all":
        h = call(es, "POST", f"/{INDEX}/_search", {"size": 0, "query": QUERIES[name_of_query], "aggs": {"r": {"terms": {"field": "c", "size": 100, "order": {"_key": "asc"}}, "aggs": aggs[name]["aggs"]}}})[1]
        right = [(x["key"], x["doc_count"], x["x"], tidy(x["k"])) for x in h["aggregations"]["r"]["buckets"]]
        return why if right == [(x["key"], x["doc_count"], x["x"], tidy(x["k"])) for x in b["aggregations"]["r"]["buckets"]] else None
    if name == "significant bool":
        same = lambda r: json.dumps(pick(r)).replace(": true", ': "true"').replace(": false", ': "false"')
        return why if same(a) == same(b) else None
    return why if a.get("status") == 500 else None


QUERIES = {"all": ALL, "some": SOME, "few": FEW, "one": ONE, "none": NONE, "errors": ERRORS, "by a": BY_A}
known = {}
only = sys.argv[3] if len(sys.argv) > 3 else ""
if SHARDS > 1:
    aggs = {k: v for k, v in aggs.items() if not any(w in k for w in ("sampler", "diversified", "copies", "path sa"))}
jobs = [(name, q) for name in aggs if only in name for q in QUERIES if q == "all" or not name.startswith("whole")]


def kinds(v):
    """The names of aggregations with their kinds, such as `sterms#r`."""
    if isinstance(v, list):
        return {k for x in v for k in kinds(x)}
    return {k for k in v if "#" in k}.union(*(kinds(x) for x in v.values())) if isinstance(v, dict) else set()


def ask(job):
    name, q = job
    b = {"size": 0, "query": QUERIES[q], "aggs": {"r": aggs[name]}}
    if q == "all":
        l = [call(u, "POST", f"/{INDEX}/_search?typed_keys=true", b) for u in (es, pudu)]
        l = [kinds(a["aggregations"]) for s, a in l if s == 200]
        if len(l) == 2 and l[0] != l[1]:
            wrong_kinds.append(f"{name}: {sorted(l[0] - l[1])} and {sorted(l[1] - l[0])}")
    return [call(u, "POST", f"/{INDEX}/_search", b) for u in (es, pudu)]


wrong_kinds = []
with ThreadPoolExecutor(8) as pool:
    answers = list(pool.map(ask, jobs))
bad = len(wrong_kinds)
for m in wrong_kinds:
    print("DIFFERENT kinds of", m)
for (name, name_of_query), ((sa, a), (sb, b)) in zip(jobs, answers):
    # Percentiles of many values are estimates on both sides.
    few = name_of_query in ("some", "few", "one", "none", "errors")
    tol = (1e-9 if few else 0.15 if "boxplot" in name else 0.05) if name.startswith("~") else 1e-7
    d = f"status {sa} and {sb}: {json.dumps(b if sb != 200 else a)[:300]}" if sa != sb else None
    if not d and sa == 200:
        d = close(pick(a, name), pick(b, name), tol)
    if d and (why := reason(name, a, b, d, tol)):
        known[why] = known.get(why, 0) + 1
    elif d:
        bad += 1
        print(f"DIFFERENT {name} / {name_of_query}: {d[:320]}")
for why, n in known.items():
    print(f"known, Elasticsearch: {why}: {n}")
print(f"{len(jobs)} aggregations compared, {bad} different, {sum(known.values())} known")
sys.exit(bad > 0)
