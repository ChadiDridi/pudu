#!/usr/bin/env python3
"""Asks Elasticsearch and Pudu about dates with nanoseconds, and compares the answers.

    diff_nanos.py http://127.0.0.1:19420 http://127.0.0.1:19430 [seed] [number of requests] [-v]

Makes two indices `dnz_a` and `dnz_b` of its own in both. Many dates are in the same few milliseconds, so that the
nanoseconds decide, and many of those that are asked for are right at an edge. A document can have several of them,
also in objects of a `nested` field and as copies. With -v the first answers are shown, equal or not.
"""
import json
import random
import sys
from concurrent.futures import ThreadPoolExecutor

from compare import call, close

args = [a for a in sys.argv[1:] if not a.startswith("-")]
es, pudu = args[:2]
seed, count = int((args + ["1"])[2]), int((args + ["", ""])[3] or 1500)
loud = "-v" in sys.argv
R = random.Random(seed)

BASES = [0, 1, 1704067200000, 1704067200123, 1704067200124, 1704067200999, 1704067201000, 1709211909123, 1719829800500, 1735689599999, 9223372036853, 9223372036854]
RESTS = [0, 1, 2, 999_999, 999_998, 500_000, 456_789, 1000, 999_000, 100_000]
MOST = 2**63 - 1


def moment():
    """Nanoseconds since 1970."""
    ms = R.choice(BASES) if R.random() < 0.85 else R.randrange(0, 1_800_000_000_000)
    return min(ms * 10**6 + R.choice(RESTS if R.random() < 0.8 else range(10**6)), MOST)


def civil(ns):
    """Year, month, day, hour, minute, second and nanosecond."""
    s, nano = divmod(ns, 10**9)
    days, s = divmod(s, 86400)
    z = days + 719468
    era, doe = divmod(z, 146097)
    yoe = (doe - doe // 1460 + doe // 36524 - doe // 146096) // 365
    doy = doe - (365 * yoe + yoe // 4 - yoe // 100)
    mp = (5 * doy + 2) // 153
    m = mp + 3 if mp < 10 else mp - 9
    return yoe + era * 400 + (m <= 2), m, doy - (153 * mp + 2) // 5 + 1, s // 3600, s // 60 % 60, s % 60, nano


def iso(ns, digits=None, zone="Z"):
    y, m, d, h, mi, s, nano = civil(ns)
    f = f"{nano:09}"
    f = f.rstrip("0") if digits is None else f[:digits]
    if digits is None and len(f) in (1, 2):
        f = f.ljust(3, "0")
    return f"{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}" + ("." + f if f else "") + zone


def date(ns):
    """One of the ways to write it that are as exact as it is."""
    way = R.random()
    ms, rest = divmod(ns, 10**6)
    if rest == 0 and way < 0.2:
        return ms
    if way < 0.35:
        return f"{ms}.{rest:06}".rstrip("0").rstrip(".")
    return iso(ns, 9 if way < 0.5 else None)


def asked():
    """A date in a request, which may leave out something."""
    ns, way = moment(), R.random()
    if way < 0.45:
        return date(ns)
    if way < 0.6:
        return iso(ns, R.choice([3, 4, 6, 8]))
    if way < 0.7:
        return iso(ns)[:10]
    if way < 0.75:
        return iso(ns, 0)
    if way < 0.85:
        return iso(ns, 9) + R.choice(["||/s", "||/m", "||/d", "||+1s", "||-1s/s", "||+1M/M", "||-1h"])
    if way < 0.92:
        return ns // 10**6
    if way < 0.96:
        return iso(ns, 9, R.choice(["+01:00", "-05:30", ""]))
    return R.choice([iso(ns), iso(ns, 9), iso(ns, 5), "1969-12-31T23:59:59.999999999Z", "2262-04-11T23:47:16.854775808Z", "2500-01-01", "abc", -1, "", "2262-04-11T23:47:16.854775807Z"])


PROPS = {
    "t": {"type": "date_nanos"}, "m": {"type": "date_nanos", "copy_to": "c"}, "c": {"type": "date_nanos"}, "d": {"type": "date"},
    "f": {"type": "date_nanos", "format": "yyyy-MM-dd HH:mm:ss.SSSSSSSSS||epoch_millis||epoch_second"}, "z": {"type": "date_nanos", "null_value": "2024-01-01T00:00:00.123456789Z"},
    "s": {"type": "date_nanos"}, "x": {"type": "date_nanos", "index": False}, "n": {"type": "nested", "properties": {"t": {"type": "date_nanos"}, "k": {"type": "keyword"}}}, "k": {"type": "keyword"}, "l": {"type": "long"}, "i": {"type": "integer"},
}
FORMATS = ["strict_date_optional_time_nanos", "strict_date_optional_time", "epoch_millis", "epoch_second", "yyyy-MM-dd HH:mm:ss.SSSSSSSSS", "SSS n", "date_time", "yyyy.MM.dd", "HH:mm:ss.SSSSSS", "N A", "basic_date_time"]
FIELDS = ["t", "t", "t", "m", "m", "c", "x", "z"]


def doc(i):
    t = moment()
    o = {"k": R.choice("abc"), "l": R.randrange(5), "i": i}
    if R.random() < 0.9:
        o["t"] = date(t)
        o["d"] = iso(t, 3)
        o["x"] = date(t)
    if R.random() < 0.7:
        o["m"] = [date(moment()) for _ in range(R.choice([1, 1, 2, 3]))]
    if R.random() < 0.8:
        # Three of them together are still a number that Elasticsearch has room for.
        o["s"] = [iso(R.randrange(1_600_000_000_000, 1_800_000_000_000) * 10**6 + R.choice(RESTS), 9) for _ in range(R.choice([1, 2, 3]))]
    if R.random() < 0.3:
        o["f"] = iso(t, 9, "").replace("T", " ")
    if R.random() < 0.4:
        o["z"] = R.choice([None, date(moment())])
    if R.random() < 0.5:
        o["n"] = [{"t": date(moment()), "k": R.choice("ab")} for _ in range(R.choice([1, 2, 3]))]
    return o


def span(f="t"):
    b = {}
    if R.random() < 0.8:
        b[R.choice(["gte", "gt"])] = asked()
        if "854775807" in str(b.get("gt")).replace(".", ""):
            # What comes after the last one is the first one for Elasticsearch.
            b["gte"] = b.pop("gt")
    if R.random() < 0.8 or not b:
        b[R.choice(["lte", "lt"])] = asked()
    if sum(isinstance(v, int) for v in b.values()) == 1:
        # For Elasticsearch, a number at one end means that the other one is one too.
        b = {k: v if isinstance(v, int) else moment() // 10**6 for k, v in b.items()}
    if R.random() < 0.08:
        b["format"] = R.choice(["strict_date_optional_time_nanos||epoch_millis", "strict_date_optional_time", "epoch_millis", "epoch_second||yyyy"])
    if R.random() < 0.08:
        b["time_zone"] = R.choice(["+01:00", "Europe/Paris"])
    return {"range": {f: b}}


def query(depth=0):
    f, way = R.choice(FIELDS), R.random()
    if way < 0.5:
        return span(f)
    if way < 0.62:
        return {"term": {f: asked()}}
    if way < 0.68:
        return {"terms": {f: [asked() for _ in range(3)]}}
    if way < 0.71:
        return {"match": {f: asked()}}
    if way < 0.78:
        return {"nested": {"path": "n", "query": R.choice([span("n.t"), {"bool": {"must": [span("n.t")], "filter": [{"term": {"n.k": "a"}}]}}, {"term": {"n.t": asked()}}])}}
    if way < 0.8:
        return {"exists": {"field": f}}
    if way < 0.83:
        return {"distance_feature": {"field": R.choice(["t", "m", "c"]), "origin": asked(), "pivot": R.choice(["100nanos", "5micros", "1ms", "2s", "1d"])}}
    if way < 0.86:
        return {"query_string": {"query": f"{f}:[{iso(moment(), 9).replace(':', chr(92) + ':')} TO *]"}}
    if way < 0.9 or depth > 1:
        return {"match_all": {}}
    return {"bool": {R.choice(["must", "filter", "should", "must_not"]): [query(depth + 1), query(depth + 1)], "must": [query(depth + 1)]}}


def sort():
    f, o = R.choice(["t", "t", "m", "c", "d", "f", "x", "s", "s", "n.t"]), {}
    o["order"] = R.choice(["asc", "desc"])
    if R.random() < (0.8 if f == "s" else 0.3):
        o["mode"] = R.choice(["min", "max", "sum", "avg", "median"] if f == "s" else ["min", "max"])
    if R.random() < 0.25:
        o["missing"] = R.choice(["_first", "_last", 5, 1704067200123456789])
    if R.random() < 0.2:
        o["numeric_type"] = R.choice(["long", "double", "date", "date_nanos"])
    if R.random() < 0.25 and "numeric_type" not in o:
        o["format"] = R.choice(FORMATS)
    if f == "n.t":
        o["nested"] = {"path": "n"}
        if R.random() < 0.4:
            o["nested"]["filter"] = R.choice([span("n.t"), {"term": {"n.k": "a"}}])
    return [{f: o}, {"l": "asc"}, {"k": "desc"}]


def shown(x):
    """What is compared of an answer with hits."""
    out = {"total": x["hits"]["total"], "max": x["hits"]["max_score"], "hits": []}
    for h in x["hits"]["hits"]:
        out["hits"].append({k: h[k] for k in ("_id", "_index", "_score", "sort", "fields") if k in h})
        if "sort" in h:
            # Some formats have no sign for a year with more than four digits.
            out["hits"][-1]["sort"] = [v.removeprefix("+") if isinstance(v, str) else v for v in h["sort"]]
    if "aggregations" in x:
        x["aggregations"]["a"].pop("doc_count_error_upper_bound", None)
        out["aggs"] = x["aggregations"]
    return out


SCRIPTS = ["doc['t'].value.getNano()", "doc['t'].value.toString()", "doc['t'].value.plusNanos(5)", "ChronoUnit.NANOS.between(doc['t'].value, doc['x'].value)", "doc['t'].value.isBefore(doc['m'].value)",
           "doc['t'].value.toInstant().toEpochMilli()", "doc['t'].value.format(DateTimeFormatter.ISO_INSTANT)", "doc['t'].value.truncatedTo(ChronoUnit.MICROS)", "doc['m'].size()", "doc['m']"]


def request():
    way = R.random()
    b = {"size": 400, "query": query(), "_source": False}
    if way < 0.35:
        return b | {"sort": ["i"] if R.random() < 0.5 else ["_score", "i"]}
    if way < 0.65:
        b |= {"sort": sort() + ["i"], "track_scores": False}
        return b
    if way < 0.78:
        f = [{"field": R.choice(["t", "m", "c", "f", "x", "z", "d", "s"]), **({"format": R.choice(FORMATS)} if R.random() < 0.6 else {})} for _ in range(2)]
        return b | {"sort": ["i"], R.choice(["docvalue_fields", "fields"]): f}
    if way < 0.88:
        f = R.choice(["t", "m", "c"])
        a = R.choice([{"terms": {"field": f, "size": 50}}, {"min": {"field": f}}, {"max": {"field": f}}, {"date_histogram": {"field": f, "fixed_interval": R.choice(["1ms", "1s"]), "min_doc_count": 1}}, {"cardinality": {"field": f}},
                      {"value_count": {"field": f}}, {"filter": query()}, {"filters": {"filters": {"a": span(f), "b": span(f)}}}, {"missing": {"field": f}}, {"top_hits": {"size": 3, "sort": sort() + [{"i": "asc"}], "_source": False}}])
        if "date_histogram" in a:
            b["query"] = {"bool": {"must": [b["query"]], "filter": [{"range": {f: {"gte": "2024-01-01", "lt": "2024-01-01T00:01:00Z"}}}]}}
            a["date_histogram"]["hard_bounds"] = {"min": "2024-01-01T00:00:00Z", "max": "2024-01-01T00:02:00Z"}
        return b | {"size": 0, "aggs": {"a": a}}
    if way < 0.94:
        return b | {"query": {"bool": {"must": [{"exists": {"field": "t"}}, {"exists": {"field": "m"}}], "filter": [b["query"]]}}, "sort": ["i"], "script_fields": {"s": {"script": R.choice(SCRIPTS)}}}
    return b | {"collapse": {"field": "k"}, "sort": sort() + ["i"]}


def fill():
    docs = {n: [(i, doc(i)) for i in range(400)] for n in ("dnz_a", "dnz_b")}
    for u in (es, pudu):
        for n, l in docs.items():
            call(u, "DELETE", f"/{n}")
            s, r = call(u, "PUT", f"/{n}", {"settings": {"number_of_shards": 1, "number_of_replicas": 0, "index.mapping.ignore_malformed": False}, "mappings": {"properties": PROPS}})
            assert s == 200, r
            for part in (l[:150], l[150:300], l[300:]):
                lines = "".join(json.dumps({"index": {"_id": str(i)}}) + "\n" + json.dumps(d) + "\n" for i, d in part)
                s, r = call(u, "POST", f"/{n}/_bulk?refresh=true", lines.encode())
                assert s == 200 and not r["errors"], [x for x in r["items"] if x["index"]["status"] > 299][:2]
            # Some are gone and some are new.
            gone = "".join(json.dumps({"delete": {"_id": str(i)}}) + "\n" for i in range(0, 400, 37))
            call(u, "POST", f"/{n}/_bulk?refresh=true", gone.encode())
            call(u, "POST", f"/{n}/_forcemerge?max_num_segments=1" if n == "dnz_b" else f"/{n}/_refresh")


def reason(x):
    e = (x or {}).get("error", {})
    while isinstance(e, dict) and isinstance(e.get("caused_by"), dict):
        e = e["caused_by"]
    return e.get("reason", "") if isinstance(e, dict) else str(e)


def differ(path, b):
    (sa, a), (sb, c) = [call(u, "POST", path, b) for u in (es, pudu)]
    if sa == 200 and any(w in reason(c) for w in ("cannot be stored in nanosecond", "failed to parse date field")):
        # Elasticsearch does not look at all parts of a query if one of them already finds nothing.
        return None, a, c
    if sa != 200 and any(w in reason(a) for w in ("cannot be converted to milliseconds", "cannot be negative according to the SignStyle")):
        # It cannot write what it sorts documents as that have no value.
        return None, a, c
    if sa != sb:
        return f"status {sa} and {sb}: {reason(a) or reason(c)}", a, c
    if sa != 200:
        return None, a, c
    return close(shown(a), shown(c), 1e-6), a, c


def pages(b, size):
    """All hits, page by page, in each of them."""
    out = []
    for u in (es, pudu):
        all_, after = [], None
        for _ in range(200):
            s, x = call(u, "POST", "/dnz_b/_search", b | {"size": size} | ({"search_after": after} if after else {}))
            if s != 200:
                all_.append(s)
                break
            h = x["hits"]["hits"]
            if not h:
                break
            all_ += [[y["_id"], y["sort"]] for y in h]
            after = h[-1]["sort"]
        out.append(all_)
    return out


fill()
bad = errors = 0
todo = []
for _ in range(count):
    b = request()
    todo.append((f"/{R.choice(['dnz_a', 'dnz_b', 'dnz_*'])}/_search", b))
with ThreadPoolExecutor(6) as pool:
    for (path, b), (d, a, c) in zip(todo, pool.map(lambda x: differ(*x), todo)):
        errors += "error" in (a or {})
        if d:
            bad += 1
            if bad <= 25:
                print(f"{path} {json.dumps(b)}\n   {d}"[:1400])
        elif loud and bad + errors < 20:
            print(json.dumps(b)[:300], json.dumps(a)[:300])
turns = [(({"query": query(), "sort": sort() + ["i"], "_source": False}), R.choice([7, 30])) for _ in range(count // 50)]
for b, size in turns:
    if next(iter(b["sort"][0].values())).get("format") in ("SSS n", "N A", "basic_date_time"):
        # These say nothing about the day, or cannot be read if the year is that of no value.
        continue
    a, c = pages(b, size)
    if not a and c == [400]:
        # As above, for a query that finds nothing.
        continue
    if d := close(a, c, 1e-9):
        bad += 1
        print("pages of", size, json.dumps(b), "\n  ", d)
print(f"{len(todo)} requests and {len(turns)} lists of pages, {errors} of them errors in Elasticsearch, {bad} different")
for u in (es, pudu):
    for n in ("dnz_a", "dnz_b"):
        call(u, "DELETE", f"/{n}")
sys.exit(bad > 0)
