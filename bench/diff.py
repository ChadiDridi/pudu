#!/usr/bin/env python3
"""Sends the same documents and requests to Elasticsearch and to Pudu and compares the answers.

    diff.py http://127.0.0.1:9201 http://127.0.0.1:9202 docs.ndjson

Compared: totals, the documents and their order (when sorted), and all aggregation results.
Scores are not compared: both use BM25, but split the text into words differently.
"""
import json
import sys

from compare import Compare, call, sort_key

es, pudu, docs = sys.argv[1:4]
compare = Compare(es, pudu)


def vary(n, d):
    """Real logs are not this regular: leaves fields out, adds lists, nulls and odd types."""
    if n % 10 == 3:
        del d["duration_ms"]
    if n % 4 == 1:
        d["tags"] = ["blue", "green", "red"][n % 3:]
    if n % 7 < 3:
        d["ok"] = n % 7 == 1
    if n % 9 == 2:
        d["user_agent"] = None
    if n % 11 == 5:
        d["http"]["bytes"] = str(d["http"]["bytes"])
    if n % 13 == 6:
        d["items"] = [{"sku": f"a{n % 5}", "n": n % 3}, {"sku": "z", "n": 10}]
    if n % 50 == 7:
        d["duration_ms"] = [1.5, 2.5, 1000, 2.5]
    return json.dumps(d).encode()


lines = [vary(n, json.loads(line)) for n, line in enumerate(open(docs, "rb"))]
for base in (es, pudu):
    call(base, "DELETE", "/diff")
    # (Percentiles and large distinct counts are estimates in both: 5% apart is fine.)
    # By default Elasticsearch keeps decimals in 32 bits, Pudu in 64.
    call(base, "PUT", "/diff", {"mappings": {"properties": {"duration_ms": {"type": "double"}}}})
    for i in range(0, len(lines), 5000):
        bulk = b"".join(b'{"index":{"_id":"%d"}}\n%s\n' % (i + n, d) for n, d in enumerate(lines[i:i + 5000]))
        status, r = call(base, "POST", "/diff/_bulk", bulk)
        assert status == 200 and not r["errors"], r
    call(base, "POST", "/diff/_refresh")

TS = "@timestamp"
ts = sorted(json.loads(d)[TS] for d in lines)
mid, late = ts[len(ts) // 2], ts[len(ts) * 9 // 10]


def qs(q, **kw):
    return {"query_string": {"query": q, **kw}}


queries = [
    {"match_all": {}}, {"match_none": {}},
    {"match": {"message": "timeout"}}, {"match": {"message": "timeout refused"}},
    {"match": {"message": {"query": "timeout refused", "operator": "and"}}},
    {"match": {"message": {"query": "timeout refused cache miss", "minimum_should_match": 2}}},
    {"match": {"message": {"query": "timeout refused cache miss", "minimum_should_match": "75%"}}},
    {"match": {"message": {"query": "timeot", "fuzziness": "AUTO"}}},
    {"match_phrase": {"message": "cache miss"}}, {"match_phrase": {"message": {"query": "cache miss", "slop": 2}}},
    {"match_phrase_prefix": {"message": "cache mi"}}, {"multi_match": {"query": "error", "fields": ["message", "level"]}},
    {"term": {"level.keyword": "error"}}, {"term": {"level": "error"}}, {"term": {"http.status": 404}},
    {"term": {"http.status": "404"}}, {"terms": {"http.status": [404, 500, 1]}},
    {"terms": {"host.name.keyword": ["web-1", "web-2", "nope"]}},
    {"range": {"http.bytes": {"gte": 1000, "lt": 5000}}}, {"range": {"duration_ms": {"gt": 20.5}}},
    {"range": {"duration_ms": {"gte": 20, "lte": 30.25}}}, {"range": {TS: {"gte": mid}}},
    {"range": {TS: {"gte": mid, "lt": late}}}, {"range": {TS: {"gte": mid + "||/h", "lt": late + "||+1h/h"}}},
    {"range": {TS: {"gte": mid[:10], "format": "yyyy-MM-dd"}}}, {"range": {"host.name.keyword": {"gte": "web-3", "lt": "web-6"}}},
    {"exists": {"field": "http"}}, {"exists": {"field": "http.status"}}, {"exists": {"field": "nothing"}},
    {"prefix": {"http.path.keyword": "/products/1"}}, {"prefix": {"message": "time"}},
    {"wildcard": {"http.path.keyword": "/api/*/users"}}, {"wildcard": {"message": "t?meout"}},
    {"wildcard": {"level.keyword": {"value": "ERR*", "case_insensitive": True}}},
    {"regexp": {"host.name.keyword": "web-[1-3]"}}, {"fuzzy": {"message": "conection"}}, {"ids": {"values": ["1", "5", "x"]}},
    {"bool": {"must": [{"match": {"message": "database"}}], "must_not": [{"term": {"level.keyword": "info"}}],
              "filter": [{"range": {"http.status": {"gte": 400}}}]}},
    {"bool": {"should": [{"term": {"level.keyword": "warn"}}, {"term": {"level.keyword": "error"}}]}},
    {"bool": {"should": [{"match": {"message": "disk"}}, {"match": {"message": "memory"}}, {"match": {"message": "pool"}}],
              "minimum_should_match": 2}},
    {"bool": {"filter": [{"term": {"level.keyword": "warn"}}], "should": [{"match": {"message": "disk"}}]}},
    {"constant_score": {"filter": {"term": {"http.method.keyword": "POST"}}}},
    {"simple_query_string": {"query": "timeout +retry -cache", "fields": ["message"]}},
    {"term": {"tags.keyword": "red"}}, {"terms": {"tags": ["blue", "red"]}}, {"term": {"ok": True}}, {"term": {"ok": "false"}},
    {"exists": {"field": "user_agent"}}, {"exists": {"field": "duration_ms"}}, {"exists": {"field": "items"}}, {"exists": {"field": "tags"}},
    {"bool": {"must": [{"term": {"items.sku": "a1"}}, {"term": {"items.n": 10}}]}}, {"range": {"duration_ms": {"gte": 1000}}},
    {"bool": {"must_not": [{"exists": {"field": "duration_ms"}}]}}, {"range": {"items.n": {"gt": 1, "lt": 3}}},
    qs("ok:true AND tags:red"), qs("NOT _exists_:tags"), qs("tags:(blue AND red)"), qs("duration_ms:[1.4 TO 1.6]"),
    qs("timeout AND retry"), qs("message:timeout OR message:retry"), qs('message:"cache miss"'),
    qs("message:(timeout retry)", default_operator="AND"), qs("http.status:>=500"), qs("http.status:[400 TO 499]"),
    qs("http.status:[400 TO 500}"), qs("NOT level:info"), qs("level:(warn OR error) AND duration_ms:>50"),
    qs("message:time* AND -http.method:GET"), qs("_exists_:user_agent"), qs("message:tmeout~1"),
    qs(f'{TS}:["{mid}" TO *]'), qs("http.path.keyword:\\/login"), qs("level.keyword:/err.r/"),
    qs("+message:retry message:timeout -level:info"), qs("timeout AND retry OR cache"), qs("*"),
    qs("timeout OR retry AND cache"), qs("timeout retry OR cache -disk", default_operator="AND"), qs("(timeout OR disk) AND NOT retry"),
    {"simple_query_string": {"query": "\"cache miss\" | time* -disk", "fields": ["message"], "default_operator": "and"}},
    {"simple_query_string": {"query": "timeout + (retry | cache) -", "fields": ["message"]}},
]

SORTS = [[{TS: "desc"}, {"http.bytes": "asc"}], [{"http.bytes": "desc"}, {TS: "asc"}],
         [{"host.name.keyword": "asc"}, {"duration_ms": "desc"}, {TS: "asc"}],
         [{"duration_ms": {"order": "asc", "missing": "_first"}}, {TS: "desc"}], [{"tags.keyword": "asc"}, {"level.keyword": "desc"}, {TS: "asc"}]]

metrics = {"a": {"avg": {"field": "duration_ms"}}, "s": {"sum": {"field": "http.bytes"}}, "x": {"max": {"field": "http.bytes"}}}
aggs = {
    "status": {"terms": {"field": "http.status"}},
    "status asc": {"terms": {"field": "http.status", "order": {"_key": "asc"}, "size": 3}},
    "path": {"terms": {"field": "http.path.keyword", "size": 7}},
    "path by sum": {"terms": {"field": "http.method.keyword", "order": {"s": "desc"}}, "aggs": metrics},
    "path include": {"terms": {"field": "http.path.keyword", "include": "/api/.*", "size": 20}},
    "path min": {"terms": {"field": "host.name.keyword", "min_doc_count": 100, "size": 20}},
    "missing value": {"terms": {"field": "nothing.keyword", "missing": "n/a"}},
    "hour": {"date_histogram": {"field": TS, "fixed_interval": "1h"}, "aggs": metrics},
    "day": {"date_histogram": {"field": TS, "calendar_interval": "day", "time_zone": "+02:00"}},
    "month": {"date_histogram": {"field": TS, "calendar_interval": "month", "format": "yyyy-MM"}},
    "offset": {"date_histogram": {"field": TS, "fixed_interval": "6h", "offset": "+1h"}},
    "hour by level": {"date_histogram": {"field": TS, "fixed_interval": "3h"}, "aggs": {"l": {"terms": {"field": "level.keyword"}}}},
    "bytes": {"histogram": {"field": "http.bytes", "interval": 10000, "min_doc_count": 1}},
    "bytes 0": {"histogram": {"field": "http.status", "interval": 50}},
    "ranges": {"range": {"field": "http.bytes", "ranges": [{"to": 1000}, {"from": 1000, "to": 9000}, {"from": 9000}]}, "aggs": metrics},
    "ranges keyed": {"range": {"field": "duration_ms", "keyed": True, "ranges": [{"key": "fast", "to": 10}, {"key": "slow", "from": 100.5}]}},
    "date ranges": {"date_range": {"field": TS, "ranges": [{"to": mid}, {"from": mid}]}},
    "filter": {"filter": {"term": {"level.keyword": "error"}}, "aggs": metrics},
    "filters": {"filters": {"other_bucket_key": "rest", "filters": {"e": {"match": {"level": "error"}}, "w": {"match": {"level": "warn"}}}}},
    "filters list": {"filters": {"other_bucket": True, "filters": [{"match": {"level": "error"}}, {"match": {"level": "warn"}}]}, "aggs": metrics},
    "missing": {"missing": {"field": "nothing"}}, "missing number": {"missing": {"field": "duration_ms"}, "aggs": metrics},
    "missing text": {"missing": {"field": "user_agent.keyword"}},
    "tags": {"terms": {"field": "tags.keyword"}, "aggs": metrics}, "tags or none": {"terms": {"field": "tags.keyword", "missing": "none"}},
    "ok": {"terms": {"field": "ok"}, "aggs": metrics}, "items": {"terms": {"field": "items.n"}, "aggs": {"s": {"terms": {"field": "items.sku.keyword"}}}},
    "lists": {"histogram": {"field": "duration_ms", "interval": 200, "min_doc_count": 1}, "aggs": metrics},
    "global": {"global": {}, "aggs": {"n": {"value_count": {"field": "level.keyword"}}}},
    "stats": {"stats": {"field": "duration_ms"}}, "extended": {"extended_stats": {"field": "duration_ms"}},
    "min": {"min": {"field": TS}}, "count": {"value_count": {"field": "http.bytes"}},
    "cardinality": {"cardinality": {"field": "host.name.keyword"}},
    "~cardinality": {"cardinality": {"field": "client.ip.keyword"}},
    "~percentiles": {"percentiles": {"field": "duration_ms", "percents": [5, 50, 95, 99]}},
    "empty avg": {"avg": {"field": "nothing"}},
}


for i, q in enumerate(queries):
    body = {"query": q, "sort": SORTS[i % len(SORTS)], "size": 25, "track_total_hits": True}
    compare(json.dumps(q), "/diff/_search", body, lambda r: [r["hits"]["total"], [[h["_id"], sort_key(h["sort"]), h["_source"]] for h in r["hits"]["hits"]]])
for name, a in aggs.items():
    for q in ({"match_all": {}}, {"match": {"message": "timeout"}}, {"match_none": {}}):
        body = {"size": 0, "query": q, "aggs": {"r": a}}
        compare(f"agg {name} on {json.dumps(q)}", "/diff/_search", body, lambda r: r["aggregations"], 0.05 if name[0] == "~" else 1e-9)
bad_requests = [{"query": {"nope": {}}}, {"query": {"range": {TS: {"gte": "yesterday"}}}}, {"aggs": {"r": {"nope": {}}}},
                {"query": {"query_string": {"query": "a AND ("}}}, {"size": 20000}, {"nope": 1}, {"aggs": {"r": {"terms": {"field": "message"}}}}]
for b in bad_requests:
    compare(f"bad request {json.dumps(b)}", "/diff/_search", b, lambda r: None)
sys.exit(compare.done())
