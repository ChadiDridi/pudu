#!/usr/bin/env python3
"""Like diff.py, for nested objects, places, vectors, scripts, and the aggregations around them.

    diff_types.py http://127.0.0.1:9201 http://127.0.0.1:9202

Makes its own documents. Scores are compared where they are a formula rather than BM25.
"""
import json
import os
import random
import sys

from compare import Compare, call, sort_key

es, pudu = sys.argv[1:3]
compare = Compare(es, pudu)
rnd = random.Random(7)
KINDS = ["bar", "cafe", "club", "deli", "diner", "pub"]
SELLERS = ["ann", "bob", "cid", "dee", "eve"]
WORDS = "good bad cold warm fresh old nice loud quiet cheap".split()
T0 = 1_700_000_000_000

MAPPING = {
    "properties": {
        "name": {"type": "text", "fields": {"keyword": {"type": "keyword"}, "raw": {"type": "keyword"}}},
        "kind": {"type": "keyword"}, "price": {"type": "double"}, "qty": {"type": "integer"}, "when": {"type": "date"},
        "span": {"type": "integer_range"}, "valid": {"type": "date_range", "format": "strict_date_optional_time||yyyy-MM"}, "fee": {"type": "double_range"}, "net": {"type": "ip_range"},
        "open": {"type": "boolean"}, "ip": {"type": "ip"}, "at": {"type": "geo_point"}, "code": {"type": "keyword", "copy_to": "all"},
        "all": {"type": "text"}, "sort": {"type": "alias", "path": "kind"}, "labels": {"type": "flattened"},
        "near": {"type": "dense_vector", "dims": 6, "index": True, "similarity": "cosine", "index_options": {"type": "hnsw", "m": 16, "ef_construction": 100}},
        "far": {"type": "dense_vector", "dims": 6, "index": True, "similarity": "l2_norm", "index_options": {"type": "hnsw", "m": 16, "ef_construction": 100}},
        "plain": {"type": "dense_vector", "dims": 6, "index": False},
        "offers": {"type": "nested", "properties": {
            "seller": {"type": "keyword"}, "price": {"type": "double"}, "stock": {"type": "integer"}, "when": {"type": "date"},
            "reviews": {"type": "nested", "properties": {"stars": {"type": "integer"}, "by": {"type": "keyword"}, "text": {"type": "text"}}},
        }},
        "day": {"type": "keyword"},
    },
    "runtime": {
        "cents": {"type": "long", "script": {"source": "if (doc['price'].size() > 0) emit(Math.round(doc['price'].value * 100))"}},
        "weekday": {"type": "keyword", "script": {"source": "emit(doc['when'].value.getDayOfWeekEnum().toString())"}},
    },
}


def place(n):
    lat, lon = round(rnd.uniform(-60, 70), 5), round(rnd.uniform(-179, 179), 5)
    if n % 3:
        lat, lon = round(rnd.gauss(48.85, 0.3), 5), round(rnd.gauss(2.35, 0.4), 5)
    return [{"lat": lat, "lon": lon}, f"{lat},{lon}", [lon, lat], f"POINT ({lon} {lat})", {"type": "Point", "coordinates": [lon, lat]}][n % 5]


def vector():
    return [round(rnd.uniform(-1, 1), 4) for _ in range(6)]


def document(n):
    d = {
        "name": f"{rnd.choice(WORDS)} {rnd.choice(WORDS)} place {n % 50}", "kind": rnd.choice(KINDS), "price": round(rnd.expovariate(0.05), 2),
        "qty": rnd.randrange(20), "when": T0 + n * 3_600_000 + rnd.randrange(3_000_000), "open": rnd.random() < 0.6,
        "ip": f"10.{n % 3}.{n % 7}.{n % 250}" if n % 9 else "2001:db8::%x" % n, "at": place(n), "code": f"C{n % 40:02}", "near": vector(), "far": vector(),
        "plain": vector(), "labels": {"env": ["prod", "dev"][n % 2], "team": {"name": SELLERS[n % 5]}}, "day": str(n % 30),
        "offers": [{"seller": rnd.choice(SELLERS), "price": round(rnd.uniform(1, 50), 2), "stock": rnd.randrange(9), "when": T0 + n * 9_000_000,
                    "reviews": [{"stars": rnd.randrange(1, 6), "by": rnd.choice(SELLERS), "text": " ".join(rnd.sample(WORDS, 3))}
                                for _ in range(rnd.randrange(4))]} for _ in range(rnd.randrange(5))],
    }
    lo = rnd.randrange(50)
    d["span"] = {"gte": lo, "lt": lo + 1 + rnd.randrange(20)}
    d["valid"] = {"gte": f"2023-{n % 12 + 1:02}-05", "lte": f"2024-{n % 12 + 1:02}"}
    d["fee"] = {"gt": lo / 4}
    d["net"] = [f"10.{n % 4}.0.0/16", {"gte": f"192.168.{n % 9}.7", "lte": "192.168.20.1"}][n % 2]
    if n % 21 == 0:
        d["span"] = [{"gte": 1, "lte": 3}, {"gte": 60}]
    if n % 8 == 1:
        del d["price"]
    if n % 11 == 2:
        d["price"] = [3.5, 1.25, 80]
    if n % 13 == 3:
        del d["at"]
    if n % 17 == 4:
        d["at"] = [{"lat": 48.8, "lon": 2.3}, {"lat": 10, "lon": 20}]
    if n % 10 == 5:
        del d["offers"]
    if n % 10 == 6 and d["offers"]:
        d["offers"] = d["offers"][0]
    if n % 19 == 7:
        del d["near"], d["qty"]
    if n % 23 == 8:
        d["kind"] = ["bar", "pub"]
    return d


N = 1500
docs = [document(n) for n in range(N)]
for base in (es, pudu):
    call(base, "DELETE", "/types")
    status, r = call(base, "PUT", "/types", {"settings": {"number_of_shards": int(os.environ.get("SHARDS", 1))}, "mappings": MAPPING})
    assert status == 200, r
    for i in range(0, N, 300):
        bulk = "".join(f'{{"index":{{"_id":"{i + n}"}}}}\n{json.dumps(d)}\n' for n, d in enumerate(docs[i:i + 300]))
        status, r = call(base, "POST", "/types/_bulk", bulk.encode())
        assert status == 200 and not r["errors"], [i for i in r["items"] if i["index"]["status"] > 299][:2]
    # Some of them again, so that there are deleted ones with objects.
    for n in range(0, 60, 7):
        call(base, "PUT", f"/types/_doc/{n}", docs[n])
    for n in range(5, 60, 11):
        call(base, "DELETE", f"/types/_doc/{n}")
    call(base, "POST", "/types/_refresh")
    # Without the deleted ones, which still count for how common a term is.
    call(base, "POST", "/types/_forcemerge?max_num_segments=1")

PARIS, Q = {"lat": 48.8566, "lon": 2.3522}, [0.3, -0.2, 0.5, 0.1, -0.7, 0.4]
IN = lambda q, **kw: {"nested": {"path": "offers", "query": q, **kw}}
DEEP = lambda q, **kw: {"nested": {"path": "offers.reviews", "query": q, **kw}}
S = lambda source, **params: {"source": source, "params": params}
ALL = {"match_all": {}}

# Every hit is compared, in the order of `when`.
queries = [
    ALL, IN(ALL), IN({"term": {"offers.seller": "ann"}}), IN({"bool": {"must": [{"term": {"offers.seller": "ann"}}, {"range": {"offers.price": {"lt": 10}}}]}}),
    IN({"bool": {"must_not": [{"term": {"offers.seller": "ann"}}]}}), {"bool": {"must_not": [IN({"term": {"offers.seller": "ann"}})]}},
    IN({"exists": {"field": "offers.price"}}), {"bool": {"must_not": [IN({"exists": {"field": "offers"}})]}}, {"term": {"offers.seller": "ann"}},
    DEEP({"term": {"offers.reviews.stars": 5}}), IN(DEEP({"bool": {"filter": [{"term": {"offers.reviews.stars": 1}}, {"term": {"offers.reviews.by": "bob"}}]}})),
    IN({"bool": {"must": [{"term": {"offers.seller": "eve"}}, DEEP({"match": {"offers.reviews.text": "fresh cold"}})]}}),
    IN({"range": {"offers.when": {"gte": T0 + 5_000_000_000}}}), {"nested": {"path": "nope", "query": ALL, "ignore_unmapped": True}},
    {"bool": {"must": [{"term": {"kind": "bar"}}, IN({"range": {"offers.stock": {"gte": 8}}})]}}, {"bool": {"should": [{"term": {"kind": "pub"}}, IN({"term": {"offers.stock": 0}})]}},
    {"geo_distance": {"distance": "10km", "at": PARIS}}, {"geo_distance": {"distance": "4000mi", "at": "48.85,2.35"}}, {"geo_distance": {"distance": 500, "unit": "km", "at": [2.35, 48.85]}},
    {"geo_bounding_box": {"at": {"top_left": {"lat": 49, "lon": 2}, "bottom_right": {"lat": 48.5, "lon": 2.5}}}},
    {"geo_bounding_box": {"at": {"top_left": {"lat": 40, "lon": 150}, "bottom_right": {"lat": -40, "lon": -150}}}},
    {"geo_bounding_box": {"at": {"wkt": "BBOX (-10, 20, 60, 30)"}}}, {"geo_bounding_box": {"at": {"top_right": "49,3", "bottom_left": "48,2"}}},
    {"geo_shape": {"at": {"shape": {"type": "Polygon", "coordinates": [[[2, 48], [3, 48.5], [2.5, 49.5], [1.5, 49], [2, 48]]]}, "relation": "intersects"}}},
    {"geo_grid": {"at": {"geohash": "u0"}, "boost": 2}}, {"geo_grid": {"nix": {"geohash": "u0"}, "ignore_unmapped": True}},
    {"geo_shape": {"at": {"shape": {"type": "envelope", "coordinates": [[1, 50], [3, 48]]}}}}, {"exists": {"field": "at"}},
    {"script": {"script": S("doc['qty'].size() > 0 && doc['qty'].value * 2 > params.n", n=30)}}, {"script": {"script": S("doc['kind'].contains('bar') && doc['kind'].length > 1")}},
    {"script": {"script": S("doc['when'].value.getHour() == 5")}}, {"script": {"script": S("doc['at'].size() != 0 && doc['at'].arcDistance(params.lat, params.lon) < 20000", **PARIS)}},
    {"bool": {"filter": [{"term": {"open": True}}, {"script": {"script": S("doc['price'].stream().anyMatch(p -> p > 60)")}}]}},
    IN({"script": {"script": S("doc['offers.price'].value * doc['offers.stock'].value > 300")}}),
    {"term": {"weekday": "MONDAY"}}, {"range": {"cents": {"gte": 500, "lt": 900}}}, {"exists": {"field": "cents"}}, {"terms": {"cents": [125, 8000]}}, {"prefix": {"weekday": "S"}},
    {"term": {"sort": "deli"}}, {"match": {"all": "c07"}}, {"term": {"labels.env": "prod"}}, {"term": {"labels": "ann"}}, {"term": {"labels.team.name": "dee"}}, {"exists": {"field": "labels.team"}},
    {"term": {"name.raw": "good bad place 3"}}, {"wildcard": {"name.raw": "good*place 1*"}}, {"term": {"ip": "10.0.0.0/16"}}, {"term": {"ip": "2001:db8::/32"}}, {"range": {"ip": {"gte": "10.1.0.0", "lt": "10.2.0.0"}}},
    {"term": {"_index": "types"}}, {"term": {"_index": "other"}}, {"wildcard": {"_index": "ty*"}}, {"boosting": {"positive": {"term": {"kind": "bar"}}, "negative": {"term": {"open": False}}, "negative_boost": 0.5}},
    {"terms": {"kind": ["pub", "club"]}}, {"range": {"qty": {"gte": 3, "lte": 5}}}, {"wrapper": {"query": "eyJ0ZXJtIjp7ImtpbmQiOiJwdWIifX0="}}, IN({"term": {"offers.reviews.stars": 5}}), IN({"term": {"kind": "bar"}}),
    {"exists": {"field": "offers"}}, {"exists": {"field": "offers.price"}}, {"exists": {"field": "near"}},
    *({"range": {f: {**v, "relation": r}}} for r in ("intersects", "within", "contains") for f, v in (
        ("span", {"gte": 10, "lt": 25}), ("span", {"gt": 61}), ("span", {"lte": 3}), ("valid", {"gte": "2023-06", "lte": "2024-06"}), ("valid", {"lt": "2023-05-05"}),
        ("fee", {"gte": 3.25, "lte": 4}), ("net", {"gte": "10.1.0.0", "lte": "10.2.255.255"}), ("net", {"gte": "192.168.3.0"}))),
    {"term": {"span": 12}}, {"terms": {"span": [2, 70]}}, {"term": {"valid": "2023-07-04"}}, {"term": {"fee": 7.5}}, {"term": {"net": "10.2.3.4"}}, {"exists": {"field": "span"}},
    {"range": {"when": {"gte": "2023-12", "lte": "2024-01"}}}, {"range": {"when": {"gt": "2023", "lte": "2024-01-05T07"}}}, {"range": {"when": {"gt": "2023-12-01T05:30", "lt": "2024-01-05T07:15:30"}}},
]

FS = lambda *functions, **kw: {"function_score": {"query": {"constant_score": {"filter": {"term": {"open": True}}, "boost": 2}}, "functions": list(functions), **kw}}
FV = lambda f, m, **kw: {"field_value_factor": {"field": f, "missing": m, **kw}}
CONST = {"constant_score": {"filter": {"term": {"kind": "bar"}}}}
# Here the scores are compared.
scored = [
    CONST, {"script_score": {"query": ALL, "script": S("doc['qty'].size() == 0 ? 0 : Math.log(2 + doc['qty'].value)")}},
    {"script_score": {"query": CONST, "script": S("_score * params.f + doc['when'].value.toInstant().toEpochMilli() % 1000", f=3), "min_score": 200}},
    {"script_score": {"query": {"exists": {"field": "near"}}, "script": S("cosineSimilarity(params.q, 'near') + 1.0", q=Q)}},
    {"script_score": {"query": {"exists": {"field": "near"}}, "script": S("double v = dotProduct(params.q, 'near'); return sigmoid(1, Math.E, -v);", q=Q)}},
    {"script_score": {"query": ALL, "script": S("1 / (1 + l2norm(params.q, 'far'))", q=Q)}}, {"script_score": {"query": ALL, "script": S("1 / (1 + l1norm(params.q, 'plain'))", q=Q)}},
    {"script_score": {"query": ALL, "script": S("saturation(doc['price'].size() == 0 ? 1 : doc['price'].value, 10)")}},
    {"script_score": {"query": {"exists": {"field": "at"}}, "script": S("decayGeoExp(params.o, params.s, params.f, params.d, doc['at'].value)", o="48.85,2.35", s="100km", f="0km", d=0.5)}},
    {"script_score": {"query": ALL, "script": S("decayDateGauss(params.o, params.s, params.f, params.d, doc['when'].value)", o="2023-12-01T00:00:00Z", s="10d", f="1d", d=0.4)}},
    FS(FV("qty", 1)), FS(FV("qty", 2, factor=1.5, modifier="log1p"), boost_mode="sum"), FS(FV("price", 1, modifier="sqrt"), {"weight": 3}, score_mode="sum"),
    FS({"filter": {"term": {"kind": "bar"}}, "weight": 4}, {"filter": {"term": {"kind": "pub"}}, "weight": 7}, score_mode="max", boost_mode="replace"),
    FS({"filter": {"range": {"qty": {"gte": 9}}}, "weight": 4}, {"weight": 2}, score_mode="avg", max_boost=3), FS({"filter": {"range": {"qty": {"gte": 9}}}, "weight": 4}, {"weight": 2}, score_mode="first"),
    FS({"gauss": {"when": {"origin": "2023-12-20T00:00:00Z", "scale": "7d", "offset": "1d", "decay": 0.3}}}), FS({"linear": {"qty": {"origin": 5, "scale": 4}}}, boost_mode="replace"),
    FS({"exp": {"at": {"origin": PARIS, "scale": "50km", "offset": "1km"}}}), FS({"script_score": {"script": S("_score + doc['when'].value.getMillis() % 77")}}, boost_mode="replace", min_score=20),
    FS({"filter": IN({"term": {"offers.seller": "ann"}}), "weight": 9}, score_mode="multiply", boost_mode="max"),
    {"distance_feature": {"field": "when", "origin": "2023-12-25T00:00:00Z", "pivot": "5d"}}, {"distance_feature": {"field": "at", "origin": PARIS, "pivot": "10km", "boost": 2}},
    IN({"script_score": {"query": ALL, "script": S("doc['offers.price'].value")}}, score_mode="max"), IN({"script_score": {"query": ALL, "script": S("doc['offers.price'].value")}}, score_mode="avg"),
    IN({"script_score": {"query": {"term": {"offers.seller": "bob"}}, "script": S("doc['offers.stock'].value")}}, score_mode="sum"), IN({"function_score": {"query": ALL, "functions": [FV("offers.stock", 1)]}}, score_mode="min"),
    {"boosting": {"positive": {"terms": {"kind": ["bar", "pub"]}}, "negative": {"term": {"open": False}}, "negative_boost": 0.25}}, {"dis_max": {"queries": [CONST, {"constant_score": {"filter": {"term": {"open": True}}, "boost": 3}}], "tie_breaker": 0.5}},
    {"bool": {"filter": [{"term": {"kind": "bar"}}], "should": [{"distance_feature": {"field": "when", "origin": "2023-12-25T00:00:00Z", "pivot": "5d"}}, {"constant_score": {"filter": {"term": {"open": True}}}}]}},
    {"knn": {"field": "near", "query_vector": Q, "k": 30, "num_candidates": N}}, {"bool": {"must": [{"knn": {"field": "far", "query_vector": Q, "num_candidates": 40, "k": 40}}], "filter": [{"term": {"open": True}}]}},
]

page = lambda r: [r["hits"]["total"], [{k: v for k, v in h.items() if k not in ("_score", "sort")} | {"sort": sort_key(h.get("sort", []))} for h in r["hits"]["hits"]]]
for q in queries:
    compare(json.dumps(q), "/types/_search", {"query": q, "sort": [{"when": "asc"}], "size": N, "_source": False}, page)
for q in scored:
    ranks = lambda r: [r["hits"]["total"], r["hits"]["max_score"], {h["_id"]: h["_score"] for h in r["hits"]["hits"]}]
    # Elasticsearch is off by up to 0.0002 for some cosines, compared with the exact value.
    close = 1e-3 if "cosineSimilarity" in json.dumps(q) else 2e-6
    compare("score " + json.dumps(q), "/types/_search", {"query": q, "sort": ["_score", {"when": "asc"}], "track_scores": True, "size": N, "_source": False}, ranks, close)

INNER = {"inner_hits": {"sort": [{"offers.price": "asc"}], "_source": ["offers.price"]}}
searches = {
    "sort by script": {"sort": [{"_script": {"type": "number", "script": S("doc['qty'].size() == 0 ? -1 : (doc['qty'].value * 7) % 11"), "order": "desc"}}, {"when": "asc"}]},
    "sort by text of a script": {"sort": [{"_script": {"type": "string", "script": S("doc['kind'].value.substring(1)")}}, {"when": "desc"}]},
    "sort by distance": {"sort": [{"_geo_distance": {"at": PARIS, "order": "asc", "unit": "km"}}, {"when": "asc"}], "query": {"exists": {"field": "at"}}},
    "sort by distance, farthest": {"sort": [{"_geo_distance": {"at": [PARIS, "10,10"], "order": "desc", "unit": "mi", "mode": "min"}}, {"when": "asc"}]},
    "sort by nested": {"sort": [{"offers.price": {"order": "asc", "mode": "min", "nested": {"path": "offers"}}}, {"when": "asc"}]},
    "sort by filtered nested": {"sort": [{"offers.price": {"order": "desc", "mode": "avg", "nested": {"path": "offers", "filter": {"term": {"offers.seller": "ann"}}}}}, {"when": "asc"}]},
    "sort modes": {"sort": [{"price": {"order": "desc", "mode": "sum"}}, {"when": "asc"}]}, "sort by median": {"sort": [{"price": {"order": "asc", "mode": "median"}}, {"when": "asc"}]},
    "sort by runtime": {"sort": [{"weekday": "asc"}, {"cents": {"order": "desc", "missing": "_first"}}, {"when": "asc"}]}, "sort format": {"sort": [{"when": {"order": "asc", "format": "yyyy-MM-dd HH:mm"}}]},
    "sort missing value": {"sort": [{"qty": {"order": "asc", "missing": 7}}, {"when": "asc"}]}, "sort by alias": {"sort": [{"sort": "desc"}, {"when": "asc"}]}, "search after": {"sort": [{"kind": "asc"}, {"when": "asc"}], "search_after": ["club", T0 + 900_000_000]},
    "fields": {"sort": ["when"], "fields": ["kind", "cents", "weekday", "price", {"field": "when", "format": "yyyy/MM/dd"}, "open", "labels", "offers.*", "sort", "name.raw", "at", "ip"]},
    "fields *": {"sort": ["when"], "fields": ["*"]}, "docvalue_fields": {"sort": ["when"], "docvalue_fields": ["kind", "price", {"field": "when", "format": "epoch_millis"}, "open"]},
    "script_fields": {"sort": ["when"], "script_fields": {"a": {"script": S("doc['kind'].value + '-' + params._source.code")}, "b": {"script": S("[1, doc['open'].value]")}}},
    "runtime": {"sort": ["when"], "runtime_mappings": {"half": {"type": "double", "script": S("if (doc['qty'].size() > 0) emit(doc['qty'].value / 2.0)")}}, "query": {"range": {"half": {"gt": 9}}}, "fields": ["half"]},
    "collapse": {"sort": [{"when": "desc"}], "collapse": {"field": "kind"}, "query": {"bool": {"must_not": [{"script": {"script": S("doc['kind'].length > 1")}}]}}},
    "collapse on numbers": {"sort": [{"when": "asc"}], "collapse": {"field": "qty"}, "from": 2, "size": 9}, "post_filter": {"sort": [{"when": "asc"}], "post_filter": {"term": {"kind": "bar"}}, "aggs": {"k": {"terms": {"field": "kind"}}}},
    "inner_hits": {"sort": ["when"], "query": IN({"range": {"offers.price": {"gt": 25}}}, **INNER)}, "inner_hits named": {"sort": ["when"], "query": IN({"term": {"offers.seller": "bob"}}, inner_hits={"name": "x", "size": 1, "from": 1, "sort": [{"offers.price": "desc"}]})},
    "inner_hits deep": {"sort": ["when"], "query": DEEP({"term": {"offers.reviews.stars": 4}}, inner_hits={"sort": [{"offers.reviews.by": "asc"}], "size": 1})},
    "inner_hits only inside": {"sort": ["when"], "query": IN(DEEP({"term": {"offers.reviews.stars": 4}}, inner_hits={}))},
    "inner_hits with fields": {"sort": ["when"], "query": IN({"match_all": {}}, inner_hits={"fields": ["offers.seller", {"field": "offers.when", "format": "yyyy"}], "_source": False, "sort": ["offers.when", "offers.price"], "docvalue_fields": ["offers.price"], "script_fields": {"x": {"script": S("doc['offers.stock'].value * 2")}}})},
    "inner_hits deep with fields": {"sort": ["when"], "query": DEEP({"match": {"offers.reviews.text": "cold"}}, inner_hits={"fields": ["*"], "_source": ["offers.reviews.by"], "sort": ["offers.reviews.by", "offers.reviews.stars"], "highlight": {"fields": {"offers.reviews.text": {}}}})},
    "inner_hits twice": {"sort": ["when"], "query": IN(DEEP({"term": {"offers.reviews.stars": 4}}, inner_hits={"size": 0}), **INNER)}, "min_score": {"query": {"script_score": {"query": ALL, "script": S("doc['when'].value.getHour()")}}, "min_score": 21, "sort": ["when"]},
}
for name, b in searches.items():
    compare(name, "/types/_search", {"size": 40, "_source": ["kind"], **b}, lambda r: [page(r), r.get("aggregations")])
knn = lambda r: {h["_id"]: h["_score"] for h in r["hits"]["hits"]}
for f in ("near", "far"):
    compare(f"knn {f}", "/types/_search", {"knn": {"field": f, "query_vector": Q, "k": 25, "num_candidates": N}, "size": 25}, knn, 2e-6)
    compare(f"knn {f} filtered", "/types/_search", {"knn": {"field": f, "query_vector": Q, "k": 25, "num_candidates": N, "filter": {"term": {"kind": "bar"}}}, "size": 25}, knn, 2e-6)
compare("knn with a query", "/types/_search", {"knn": {"field": "far", "query_vector": Q, "k": 5, "num_candidates": N, "boost": 3}, "query": CONST, "size": 50, "sort": ["_score", "when"], "track_scores": True}, knn, 2e-6)

M = {"p": {"avg": {"field": "price"}}, "q": {"sum": {"field": "qty"}}}
OFFERS = lambda **aggs: {"nested": {"path": "offers"}, "aggs": aggs}
DAYS = lambda n=5, **aggs: {"date_histogram": {"field": "when", "fixed_interval": f"{n}d"}, "aggs": aggs}
P = lambda ty, path="q", **kw: {ty: {"buckets_path": path, **kw}}
SRC = lambda *l, **kw: {"composite": {"size": 7, "sources": list(l), **kw}}
aggs = {
    "nested": OFFERS(m={"min": {"field": "offers.price"}}, s={"terms": {"field": "offers.seller"}, "aggs": {"a": {"avg": {"field": "offers.price"}}}}),
    "terms, nested": {"terms": {"field": "kind"}, "aggs": {"o": OFFERS(s={"stats": {"field": "offers.stock"}}), **M}},
    "deep nested": OFFERS(r={"nested": {"path": "offers.reviews"}, "aggs": {"s": {"terms": {"field": "offers.reviews.stars"}}}}), "straight to deep": {"nested": {"path": "offers.reviews"}, "aggs": {"s": {"avg": {"field": "offers.reviews.stars"}}}},
    "reverse nested": OFFERS(s={"terms": {"field": "offers.seller"}, "aggs": {"back": {"reverse_nested": {}, "aggs": {"k": {"terms": {"field": "kind"}}, **M}}}}),
    "reverse to a level": OFFERS(r={"nested": {"path": "offers.reviews"}, "aggs": {"s": {"terms": {"field": "offers.reviews.stars"}, "aggs": {"o": {"reverse_nested": {"path": "offers"}, "aggs": {"p": {"sum": {"field": "offers.price"}}}}}}}}),
    "nested filter": OFFERS(f={"filter": {"range": {"offers.price": {"lt": 10}}}, "aggs": {"n": {"value_count": {"field": "offers.price"}}}}),
    "order by nested": {"terms": {"field": "code", "order": {"o>m": "desc"}, "size": 5}, "aggs": {"o": OFFERS(m={"avg": {"field": "offers.price"}})}},
    "composite": SRC({"k": {"terms": {"field": "kind"}}}, {"o": {"terms": {"field": "open", "order": "desc"}}}), "composite after": {**SRC({"k": {"terms": {"field": "kind"}}}, {"q": {"terms": {"field": "qty"}}}, after={"k": "club", "q": 15}), "aggs": M},
    "composite dates": SRC({"d": {"date_histogram": {"field": "when", "calendar_interval": "week", "format": "yyyy-MM-dd"}}}, {"h": {"histogram": {"field": "price", "interval": 25}}}), "composite missing": SRC({"q": {"terms": {"field": "qty", "missing_bucket": True}}}, {"k": {"terms": {"field": "kind"}}}),
    "composite missing last": SRC({"q": {"terms": {"field": "qty", "missing_bucket": True, "missing_order": "last", "order": "desc"}}}, size=30), "composite tiles": SRC({"t": {"geotile_grid": {"field": "at", "precision": 3}}}), "composite script": SRC({"s": {"terms": {"script": S("doc['kind'].value.length()")}}}),
    "composite double": SRC({"p": {"terms": {"field": "price"}}}, after={"p": 3.5}), "composite nested": {"nested": {"path": "offers"}, "aggs": {"c": SRC({"s": {"terms": {"field": "offers.seller"}}}, {"n": {"terms": {"field": "offers.stock"}}}, size=12)}},
    "multi_terms": {"multi_terms": {"terms": [{"field": "kind"}, {"field": "open"}], "size": 20}, "aggs": M}, "multi_terms order": {"multi_terms": {"terms": [{"field": "kind"}, {"field": "qty", "missing": 3}], "order": {"p": "desc"}, "size": 6}, "aggs": M},
    "top_hits": {"terms": {"field": "kind"}, "aggs": {"t": {"top_hits": {"size": 2, "sort": [{"when": "desc"}], "_source": ["code", "qty"]}}}}, "top_hits fields": {"top_hits": {"size": 3, "from": 1, "sort": [{"qty": "desc"}, {"when": "asc"}], "_source": False, "fields": ["weekday"], "docvalue_fields": ["kind"]}},
    "top_hits nested": OFFERS(t={"top_hits": {"size": 4, "sort": [{"offers.price": "asc"}, {"offers.when": "asc"}]}}), "top_metrics": {"terms": {"field": "kind"}, "aggs": {"t": {"top_metrics": {"metrics": [{"field": "price"}, {"field": "qty"}, {"field": "code"}], "sort": {"when": "desc"}, "size": 2}}}},
    "order by top_metrics": {"terms": {"field": "code", "size": 5, "order": {"t.qty": "desc"}}, "aggs": {"t": {"top_metrics": {"metrics": {"field": "qty"}, "sort": {"when": "asc"}}}}},
    "geohash_grid": {"geohash_grid": {"field": "at", "precision": 3}, "aggs": {"c": {"geo_centroid": {"field": "at"}}}}, "geotile_grid": {"geotile_grid": {"field": "at", "precision": 6, "size": 20}}, "geotile_grid bounds": {"geotile_grid": {"field": "at", "precision": 9, "bounds": {"top_left": "49.2,2", "bottom_right": "48.5,2.9"}}},
    "geo_bounds": {"geo_bounds": {"field": "at"}}, "geo_bounds near": {"filter": {"geo_distance": {"distance": "100km", "at": PARIS}}, "aggs": {"b": {"geo_bounds": {"field": "at"}}, "c": {"geo_centroid": {"field": "at"}}}}, "geo_distance": {"geo_distance": {"field": "at", "origin": PARIS, "unit": "km", "ranges": [{"to": 10}, {"from": 10, "to": 100}, {"from": 100, "key": "far"}]}, "aggs": M},
    "terms script": {"terms": {"script": S("doc['kind'].value + '/' + doc['open'].value"), "size": 20}, "aggs": M}, "terms value script": {"terms": {"field": "qty", "script": S("_value % 3")}}, "metric script": {"avg": {"script": S("doc['qty'].size() == 0 ? 0 : doc['qty'].value * 2")}}, "metric value script": {"sum": {"field": "price", "script": S("_value * params.r", r=1.2)}},
    "histogram script": {"histogram": {"script": S("doc['when'].value.getHour()"), "interval": 6}}, "runtime terms": {"terms": {"field": "weekday"}, "aggs": {"c": {"max": {"field": "cents"}}}}, "runtime histogram": {"histogram": {"field": "cents", "interval": 1000, "min_doc_count": 5}},
    "scripted_metric": {"terms": {"field": "kind"}, "aggs": {"r": {"scripted_metric": {"init_script": "state.l = []", "map_script": "state.l.add(doc['qty'].size() == 0 ? 0 : doc['qty'].value)", "combine_script": "double s = 0; for (x in state.l) { s += x } return s", "reduce_script": "double s = 0; for (x in states) { s += x } return s"}}}},
    "avg missing": {"avg": {"field": "price", "missing": 10}}, "terms missing": {"terms": {"field": "qty", "missing": -5, "size": 30}}, "histogram missing": {"histogram": {"field": "qty", "interval": 5, "missing": 100}}, "date missing": {"date_histogram": {"field": "when", "calendar_interval": "month", "missing": "2020-01-01"}}, "cardinality missing": {"cardinality": {"field": "qty", "missing": 99}},
    "weighted_avg": {"weighted_avg": {"value": {"field": "price"}, "weight": {"field": "qty"}}}, "weighted_avg missing": {"weighted_avg": {"value": {"field": "price", "missing": 2}, "weight": {"field": "qty", "missing": 1}}},
    "~percentile_ranks": {"percentile_ranks": {"field": "price", "values": [5, 20, 60]}}, "~median_absolute_deviation": {"median_absolute_deviation": {"field": "price"}}, "~percentiles list": {"percentiles": {"field": "price", "percents": [25, 75], "keyed": False}},
    "rare_terms": {"rare_terms": {"field": "code", "max_doc_count": 37}}, "significant_terms": {"filter": {"term": {"kind": "bar"}}, "aggs": {"s": {"significant_terms": {"field": "code", "min_doc_count": 5, "size": 50}}}}, "ip_range": {"ip_range": {"field": "ip", "ranges": [{"to": "10.1.0.0"}, {"from": "10.1.0.0", "to": "10.2.0.0"}, {"mask": "10.2.0.0/16"}, {"mask": "2001:db8::/32", "key": "six"}]}},
    "range of dates": {"range": {"field": "when", "ranges": [{"to": "2023-12-01"}, {"from": "2023-12-01", "to": "2024-01-01T12:00", "key": "mid"}, {"from": "2024-01"}], "format": "yyyy-MM-dd||yyyy-MM||strict_date_optional_time"}, "aggs": M},
    "range of numbers": {"range": {"field": "price", "ranges": [{"from": 50}, {"to": 10}, {"from": 5, "to": 60}], "keyed": True}},
    "derivative": DAYS(**M, d=P("derivative")), "derivative twice": DAYS(q=M["q"], d=P("derivative"), e=P("derivative", "d", unit="1d")), "cumulative_sum": DAYS(**M, c=P("cumulative_sum")), "serial_diff": DAYS(**M, c=P("serial_diff", lag=3)),
    "moving_fn": DAYS(**M, a=P("moving_fn", window=3, script="MovingFunctions.unweightedAvg(values)"), b=P("moving_fn", window=4, shift=1, script="MovingFunctions.max(values)"), c=P("moving_fn", window=3, script="MovingFunctions.linearWeightedAvg(values)"), d=P("moving_fn", window=5, script="MovingFunctions.stdDev(values, MovingFunctions.unweightedAvg(values))"), e=P("moving_fn", window=5, script="MovingFunctions.ewma(values, 0.3)"), f=P("moving_fn", window=9, script="MovingFunctions.holt(values, 0.3, 0.2)"), g=P("moving_fn", window=9, script="if (values.length > 5) { MovingFunctions.holtWinters(values, 0.3, 0.2, 0.4, 3, true) } else { 7 }")),
    "bucket_script": DAYS(**M, r={"bucket_script": {"buckets_path": {"a": "p", "b": "q", "n": "_count"}, "script": "params.a / params.b + params.n"}}), "bucket_selector": DAYS(**M, r={"bucket_selector": {"buckets_path": {"b": "q"}, "script": "params.b > 1130"}}), "bucket_sort": {"terms": {"field": "code", "size": 40}, "aggs": {**M, "s": {"bucket_sort": {"sort": [{"q": {"order": "desc"}}], "from": 2, "size": 4}}}},
    "normalize": DAYS(**M, a=P("normalize", method="percent_of_sum"), b=P("normalize", method="z-score"), c=P("normalize", method="rescale_0_1")), "nested path": DAYS(o=OFFERS(m={"sum": {"field": "offers.price"}}), d=P("derivative", "o>m")),
    "filters and script": {"filters": {"filters": {"a": {"term": {"kind": "bar"}}, "b": {"term": {"kind": "pub"}}}}, "aggs": {**M, "r": {"bucket_script": {"buckets_path": {"x": "q"}, "script": "params.x * 2"}}}},
    "keyed": {"histogram": {"field": "qty", "interval": 5, "keyed": True}}, "hard_bounds": {"histogram": {"field": "qty", "interval": 5, "hard_bounds": {"min": 5, "max": 12}}}, "extended_bounds": {"date_histogram": {"field": "when", "calendar_interval": "month", "extended_bounds": {"min": "2023-08", "max": "2024-03"}, "format": "yyyy-MM"}},
    "meta": {"terms": {"field": "kind", "size": 1}, "meta": {"a": 1}}, "_index": {"terms": {"field": "_index"}}, "format": {"terms": {"field": "when", "format": "yyyy-MM-dd HH:mm:ss", "size": 3, "order": {"_key": "asc"}}}, "max date format": {"max": {"field": "when", "format": "yyyy"}}, "flattened": {"terms": {"field": "labels.team.name"}},
    "auto_date_histogram": {"auto_date_histogram": {"field": "when", "buckets": 10}, "aggs": M}, "auto_date_histogram 40": {"auto_date_histogram": {"field": "when", "buckets": 40, "format": "yyyy-MM-dd"}}, "auto_date_histogram inside": {"terms": {"field": "code", "size": 3}, "aggs": {"a": {"auto_date_histogram": {"field": "when", "buckets": 5}}}}, "variable_width": {"filter": ALL, "aggs": {"x": {"min": {"field": "nope"}}}}, "adjacency_matrix": {"adjacency_matrix": {"filters": {"a": {"term": {"kind": "bar"}}, "b": {"term": {"open": True}}, "c": {"range": {"qty": {"gt": 10}}}}}},
}


def known_errors(r):
    """Elasticsearch says -1 when it does not know how wrong a count can be. Pudu always knows."""
    def walk(v):
        if isinstance(v, dict):
            if "bg_count" in v and "buckets" in v:  # Those with the same score come in any order.
                v["buckets"].sort(key=lambda b: b["key"])
            return {k: 0 if k == "doc_count_error_upper_bound" and x == -1 else walk(x) for k, x in v.items()}
        return [walk(x) for x in v] if isinstance(v, list) else v
    return walk(r["aggregations"])


siblings = {ty: P(ty, "d>q") for ty in ("avg_bucket", "max_bucket", "min_bucket", "sum_bucket", "stats_bucket", "extended_stats_bucket", "percentiles_bucket")}
for name, a in aggs.items():
    for q in (ALL, {"term": {"open": True}}, {"term": {"kind": "none"}}):
        compare(f"agg {name} on {json.dumps(q)}", "/types/_search", {"size": 0, "query": q, "aggs": {"r": a}}, known_errors, 0.06 if name[0] == "~" else 1e-6)
for name, a in siblings.items():
    compare(f"agg {name}", "/types/_search", {"size": 0, "aggs": {"d": DAYS(**M), "r": a}}, lambda r: r["aggregations"], 1e-6)

errors = [
    {"query": {"nested": {"path": "nope", "query": ALL}}}, {"query": {"script": {"script": "doc['nope'].value > 1"}}}, {"query": {"script": {"script": "1 +"}}}, {"query": {"script": {"script": "doc['near'].value > 1"}}},
    {"query": {"geo_grid": {"kind": {"geohash": "u0"}}}}, {"query": {"geo_grid": {"at": {"geohash": "a"}}}}, {"query": {"geo_grid": {"at": {"geotile": "3/9/1"}}}}, {"query": {"geo_grid": {"at": {"geohex": "zz"}}}}, {"query": {"geo_grid": {"at": {}}}},
    {"query": {"geo_distance": {"distance": "10km", "kind": PARIS}}}, {"query": {"knn": {"field": "near", "query_vector": [1, 2]}}}, {"aggs": {"r": {"avg": {"field": "kind"}}}}, {"aggs": {"r": {"composite": {"sources": []}}}}, {"aggs": {"r": P("derivative", "x")}},
    {"query": {"script_score": {"query": ALL, "script": "-1"}}}, {"aggs": {"r": {"reverse_nested": {}}}}, {"query": {"term": {"at": "1,2"}}}, {"aggs": {"r": {"terms": {"field": "at"}}}}, {"sort": [{"name": "asc"}]}, {"query": {"function_score": {"functions": [{"nope": {}}]}}},
]
for b in errors:
    compare(f"bad request {json.dumps(b)}", "/types/_search", b, lambda r: None)

# The cells of grids. The basic licence of Elasticsearch has no geohex_grid, but it does find the documents of
# a cell, and so tells whether the ones that Pudu counted are in it.
GRIDS = [("geohash", range(1, 13)), ("geotile", range(0, 30, 3)), ("geohex", range(0, 16))]
for grid, sizes in GRIDS:
    for n in sizes:
        b = {"size": 0, "aggs": {"g": {grid + "_grid": {"field": "at", "precision": n, "size": 3 if n > 2 else 50}}}}
        for c in call(pudu, "POST", "/types/_search", b)[1]["aggregations"]["g"]["buckets"]:
            q = {"query": {"geo_grid": {"at": {grid: c["key"]}}}}
            found = []
            compare(f"{grid} {c['key']}", "/types/_count", q, lambda r: found.append(r["count"]) or r["count"])
            if set(found) != {c["doc_count"]}:
                compare.fail(f"{grid} {c['key']}: found {found}, {c['doc_count']} in the bucket")

# Elasticsearch has histograms of ranges, Pudu does not.
caps = lambda r: {k: {t: {x: y for x, y in v.items() if x in ("type", "searchable", "aggregatable", "metadata_field")} for t, v in c.items()} for k, c in r["fields"].items() if k[0] != "_" and k not in ("span", "valid", "fee", "net")}
compare("field_caps", "/types/_field_caps?fields=*", None, caps, method="GET")
for path, b in {
    "/types/_search?filter_path=hits.total,hits.hits._id,-hits.hits._index": {"size": 3, "sort": ["when"]}, "/types/_search?filter_path=**.doc_count": {"size": 0, "aggs": {"k": {"terms": {"field": "kind"}}}},
    "/types/_search?rest_total_hits_as_int=true": {"size": 2, "sort": ["when"], "_source": False}, "/types/_search?track_total_hits=false": {"size": 1, "sort": ["when"], "_source": False},
    "/types/_search?filter_path=-hits.hits._source,-took": {"size": 2, "sort": ["when"]}, "/types/_mapping?filter_path=*.mappings.properties.o*": None,
}.items():
    compare(path, path, b, lambda r: {k: v for k, v in r.items() if k != "took"}, method="POST" if b else "GET")
compare("mapping", "/types/_mapping", None, lambda r: r["types"]["mappings"], method="GET")
sys.exit(compare.done())
