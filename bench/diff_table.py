#!/usr/bin/env python3
"""Sends the same ES|QL and SQL queries to Elasticsearch 8.17 or later and to Pudu and compares the answers.

    diff_table.py http://127.0.0.1:9201 http://127.0.0.1:9202 [part of a query]

Compared: names and types of the columns, the rows (in their order where the query sorts), which queries
are refused, and the warnings. With a part of a query, only queries with it are sent and answers are shown.
"""
import json
import random
import re
import sys
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor

from compare import call, close

es, pudu = sys.argv[1:3]
part = sys.argv[3] if len(sys.argv) > 3 else None
rnd = random.Random(5)

MAPPING = {"properties": {
    "@timestamp": {"type": "date"}, "message": {"type": "text"}, "level": {"type": "keyword"},
    "host": {"properties": {"name": {"type": "keyword"}, "ip": {"type": "ip"}}},
    "bytes": {"type": "long"}, "status": {"type": "integer"}, "small": {"type": "short"}, "took": {"type": "double"},
    "ok": {"type": "boolean"}, "release": {"type": "version"}, "place": {"type": "geo_point"},
    "tags": {"type": "keyword"}, "nums": {"type": "long"}, "note": {"type": "text", "fields": {"raw": {"type": "keyword"}}},
    "items": {"type": "nested", "properties": {"n": {"type": "long"}}}, "many": {"type": "integer"},
    "flat": {"type": "flattened"},
    "score": {"type": "float"},
}}
WORDS = "connection timeout refused upstream retry user session expired cache miss database query slow".split()


def doc(n):
    d = {
        "@timestamp": f"2024-12-{1 + n % 28:02}T{n % 24:02}:{n % 60:02}:{n * 7 % 60:02}.{n % 1000:03}Z",
        "message": " ".join(rnd.choice(WORDS) for _ in range(5)) + f" id={n}",
        "level": rnd.choice(["info", "info", "warn", "error"]),
        "host": {"name": f"web-{n % 7}", "ip": f"10.{n % 3}.{n % 250}.{n % 9}"},
        "bytes": rnd.randint(0, 100000), "status": rnd.choice([200, 200, 200, 404, 500]), "small": n % 100,
        "took": round(rnd.random() * 100, 3), "ok": n % 3 == 0, "release": f"{n % 3}.{n % 11}.{n % 5}",
        "place": {"lat": n % 80, "lon": n % 170}, "tags": "one", "nums": n % 10, "note": f"Note {n % 40}", "many": n,
        "auto": f"value {n % 5}", "score": n / 4, "flat": {"a": "b"}, "items": [{"n": 1}],
    }
    if n % 10 == 3:
        del d["took"]
    if n % 9 == 2:
        d["level"] = None
    if n % 4 == 1:
        d["tags"] = ["blue", "green", "red", "blue"][n % 3:]
    if n % 6 == 1:
        d["nums"] = [5, 3, 3, n % 10]
    if n % 13 == 6:
        d["host"]["ip"] = "2001:db8::" + str(n % 9)
    if n % 17 == 5:
        del d["release"], d["place"], d["note"], d["ok"]
    if n % 31 == 5:
        d["note"] = ["b", "a", "c"]
    if n % 50 == 7:
        d["auto"] = "long " * 100
    return d


if not part:
    docs = [doc(n) for n in range(2500)]
    other = [{"@timestamp": "2025-01-01T00:00:00Z", "bytes": str(n), "status": f"s{n}", "only": n, "level": "info"} for n in range(5)]
    hosts = [{"host.name": f"web-{n}", "room": f"r{n % 3}", "floor": n} for n in range(5)] + [{"host.name": "web-1", "room": "x", "floor": 9}]
    for base in (es, pudu):
        for name, l, m in [("tab", docs, {"mappings": MAPPING}), ("tab2", other, {"mappings": {"properties": {
                "bytes": {"type": "keyword"}, "status": {"type": "keyword"}, "level": {"type": "keyword"}}}}),
                ("hosts", hosts, {"mappings": {"properties": {"host": {"properties": {"name": {"type": "keyword"}}}, "room": {"type": "keyword"}}}}),
                ("nothing", [], {"mappings": {"properties": {"a": {"type": "keyword"}, "n": {"type": "long"}}}})]:
            call(base, "DELETE", "/" + name)
            s, r = call(base, "PUT", "/" + name, {**m, "settings": {"number_of_replicas": 0}})
            assert s == 200, r
            for i in range(0, len(l), 1000):
                bulk = b"".join(b'{"index":{"_id":"%d"}}\n%s\n' % (i + n, json.dumps(d).encode()) for n, d in enumerate(l[i:i + 1000]))
                s, r = call(base, "POST", f"/{name}/_bulk", bulk)
                assert s == 200 and not r["errors"], str(r)[:500]
            call(base, "POST", f"/{name}/_refresh")

S = " | SORT many | LIMIT 5"
queries = [
    # Commands.
    "FROM tab" + S, "FROM tab,tab2 | SORT many, only | LIMIT 3", "FROM tab* | KEEP bytes | LIMIT 1", "FROM tab* | EVAL b = bytes::long | STATS SUM(b)",
    "FROM tab* | EVAL s = TO_STRING(status) | STATS c = COUNT(*) BY s | SORT s", "FROM tab* | WHERE bytes > 5", "FROM missing", "FROM missing*", "FROM tab,missing",
    "FROM tab METADATA _id, _index, _version" + S + " | KEEP _id, _index, _version", "FROM tab METADATA _id | WHERE _id == \"7\" | KEEP _id, many",
    "FROM tab METADATA _id | WHERE _id IN (\"7\", \"8\") | KEEP _id, many | SORT many", "FROM tab* METADATA _index | STATS COUNT(*) BY _index | SORT _index",
    "FROM tab* METADATA _index | WHERE _index == \"tab2\" | STATS COUNT(*)", "FROM tab METADATA _source" + S + " | KEEP _source, many",
    "FROM nothing", "FROM nothing | STATS COUNT(*), SUM(n), MIN(n), AVG(n)", "FROM nothing | STATS COUNT(*) BY a",
    "FROM tab | LIMIT 0", "FROM tab | KEEP many, level | SORT many DESC | LIMIT 3", "FROM tab | KEEP h*" + " | LIMIT 0", "FROM tab | KEEP *, level | LIMIT 0",
    "FROM tab | KEEP m*, level, *e | LIMIT 0", "FROM tab | DROP h*, message | LIMIT 0", "FROM tab | DROP nope | LIMIT 0", "FROM tab | KEEP nope", "FROM tab | KEEP nope*",
    "FROM tab | RENAME level AS l, many AS m | KEEP l, m | SORT m | LIMIT 3", "FROM tab | RENAME level AS many | LIMIT 0", "FROM tab | RENAME nope AS x",
    "FROM tab | EVAL x = many + 1, y = x * 2 | KEEP x, y | SORT x | LIMIT 3", "FROM tab | EVAL many = many * 2 | KEEP many | SORT many | LIMIT 3",
    "FROM tab | EVAL many + 1 | SORT many | LIMIT 2 | KEEP many, `many + 1`", "FROM tab | STATS COUNT(*)", "FROM tab | STATS c = COUNT(*) BY level | SORT c",
    "FROM tab | STATS c = COUNT(*) BY level, ok | SORT c, level, ok", "FROM tab | STATS COUNT(*) BY tags | SORT tags", "FROM tab | STATS COUNT(*) BY nums | SORT nums",
    "FROM tab | STATS c = COUNT(*) BY tags, nums | SORT tags, nums", "FROM tab | STATS BY level | SORT level", "FROM tab | STATS a = SUM(bytes), b = AVG(took), c = MIN(took), d = MAX(took) BY level | SORT level",
    "FROM tab | STATS SUM(bytes) + 1, ROUND(AVG(took), 2)", "FROM tab | STATS x = SUM(bytes) / COUNT(*) BY y = LEFT(level, 2) | SORT y", "FROM tab | STATS COUNT(level), COUNT(tags), COUNT(nums), COUNT(note)",
    "FROM tab | STATS COUNT_DISTINCT(level), COUNT_DISTINCT(tags), COUNT_DISTINCT(ok)", "FROM tab | STATS MIN(level), MAX(level), MIN(host.ip), MAX(host.ip), MIN(release), MAX(release), MIN(@timestamp), MAX(@timestamp), MIN(ok)",
    "FROM tab | STATS MEDIAN(small), PERCENTILE(small, 90), MEDIAN_ABSOLUTE_DEVIATION(small)", "FROM tab | STATS STD_DEV(took), WEIGHTED_AVG(took, small)",
    "FROM tab | STATS TOP(many, 3, \"desc\"), TOP(many, 2, \"asc\")", "FROM tab | STATS TOP(level, 3, \"desc\"), TOP(@timestamp, 1, \"desc\")", "FROM tab | STATS v = MV_SORT(VALUES(level))", "FROM tab | STATS v = MV_SORT(VALUES(tags)) BY ok | SORT ok",
    "FROM tab | STATS ST_CENTROID_AGG(place)", "FROM tab | WHERE many < 3 | STATS SUM(took) WHERE ok, COUNT(*) WHERE level == \"info\"", "FROM tab | STATS a = COUNT(*) WHERE status == 200, b = COUNT(*) WHERE status > 400 BY level | SORT level",
    "FROM tab | STATS c = COUNT(*) BY b = BUCKET(@timestamp, 1 week) | SORT b", "FROM tab | STATS c = COUNT(*) BY b = BUCKET(@timestamp, 1 day) | SORT b | LIMIT 5", "FROM tab | STATS c = COUNT(*) BY b = BUCKET(@timestamp, 20, \"2024-12-01T00:00:00Z\", \"2024-12-31T00:00:00Z\") | SORT b",
    "FROM tab | STATS c = COUNT(*) BY b = BUCKET(bytes, 10000.) | SORT b", "FROM tab | STATS c = COUNT(*) BY b = BUCKET(bytes, 20, 0, 100000) | SORT b", "FROM tab | STATS c = COUNT(*) BY BUCKET(@timestamp, 1 month)", "FROM tab | STATS BUCKET(@timestamp, 1 month) BY BUCKET(@timestamp, 1 month)",
    "FROM tab | STATS c = COUNT(*) BY b = DATE_TRUNC(1 month, @timestamp) | SORT b", "FROM tab | STATS c = COUNT(*) BY b = BUCKET(@timestamp, 3 hours) | SORT b DESC | LIMIT 4", "FROM tab | STATS level", "FROM tab | STATS COUNT(*) BY nope", "FROM tab | STATS SUM(level)", "FROM tab | WHERE COUNT(*) > 1",
    "FROM tab | STATS c = COUNT(*) BY level | WHERE c > 500 | EVAL d = c / 2 | KEEP d, level | SORT d", "FROM tab | STATS c = COUNT(*) BY level | STATS MAX(c)", "FROM tab | SORT level, many DESC | KEEP level, many | LIMIT 4",
    "FROM tab | SORT level DESC, many | KEEP level, many | LIMIT 4", "FROM tab | SORT level NULLS FIRST, many | KEEP level, many | LIMIT 4", "FROM tab | SORT level DESC NULLS LAST, many | KEEP level, many | LIMIT 4",
    "FROM tab | SORT nums, many | KEEP nums, many | LIMIT 6", "FROM tab | SORT nums DESC, many | KEEP nums, many | LIMIT 6", "FROM tab | SORT host.ip, many | KEEP host.ip | LIMIT 6", "FROM tab | SORT release DESC, many | KEEP release | LIMIT 6",
    "FROM tab | SORT many + 1 DESC | KEEP many | LIMIT 3", "FROM tab | SORT place", "FROM tab | SORT many | LIMIT 10 | SORT many DESC | LIMIT 2 | KEEP many", "FROM tab | WHERE many < 20 | SORT took | LIMIT 5 | WHERE ok | KEEP took, ok",
    "FROM tab | MV_EXPAND tags | KEEP many, tags | SORT many, tags | LIMIT 8", "FROM tab | WHERE many < 9 | MV_EXPAND nums | SORT many, nums | KEEP many, nums, level", "FROM tab | WHERE many < 30 | MV_EXPAND tags | STATS COUNT(*) BY tags | SORT tags",
    "FROM tab | DISSECT message \"%{a} %{b} %{?skip} %{c->} %{}\" | KEEP a, b, c, many | SORT many | LIMIT 3", "FROM tab | DISSECT message \"%{a}=%{n}\" | KEEP n, many | SORT many | LIMIT 3", "FROM tab | DISSECT message \"%{a}#%{n}\" | KEEP a, n, many | SORT many | LIMIT 3",
    "FROM tab | DISSECT message \"%{+a} %{+a}\" APPEND_SEPARATOR=\"-\" | KEEP a, many | SORT many | LIMIT 3", "FROM tab | GROK message \"%{WORD:a} %{WORD:b} .*id=%{NUMBER:n:int}\" | KEEP a, b, n, many | SORT many | LIMIT 3", "FROM tab | GROK message \"%{IP:x}\" | KEEP x, many | SORT many | LIMIT 3",
    "FROM tab | WHERE many < 40 | DISSECT note \"%{a} %{b}\" | KEEP a, b, many | SORT many", "FROM tab | WHERE many < 40 | GROK note \"%{WORD:a}\" | KEEP a, many | SORT many", "FROM tab | DISSECT many \"%{a}\"", "FROM tab | DISSECT message \"nothing\"",
    "ROW a = 1", "ROW a = 1, b = \"x\", c = null, d = [1, 2], e = 1.5, f = true", "ROW a = 1 | EVAL b = a + 1", "ROW a = [3, 1, 2] | MV_EXPAND a", "ROW a = \"x y\" | DISSECT a \"%{b} %{c}\"", "ROW 1", "ROW a = 1, a = 2", "ROW a = 9223372036854775807, b = 9223372036854775808",
    "FROM tab | WHERE many == 1 | KEEP many | LIMIT 5 | EVAL x = 1 | DROP many", "SHOW INFO | KEEP version | LIMIT 0", "FROM tab | LIMIT 5 | STATS COUNT(*)", "FROM tab | SORT many | LIMIT 7 | STATS SUM(many)",
    # Conditions.
    *[f"FROM tab | WHERE {c} | STATS COUNT(*), SUM(many)" for c in [
        "status == 404", "status != 404", "NOT status == 404", "status > 404", "404 < status", "status >= 404 AND status <= 500", "bytes < 100", "took > 99.5", "took <= 1", "took == 1", "took < 1 OR took > 99",
        "level == \"info\"", "level != \"info\"", "NOT level == \"info\"", "level > \"info\"", "level <= \"info\"", "level IS NULL", "level IS NOT NULL", "NOT level IS NULL", "message IS NOT NULL", "note IS NULL", "note IS NOT NULL", "nums IS NULL",
        "level IN (\"info\", \"warn\")", "level NOT IN (\"info\", \"warn\")", "level IN (\"info\", null)", "status IN (200, 404)", "NOT status IN (200, 404)", "nums IN (5)", "nums == 5", "nums != 5", "nums > 3", "tags == \"one\"", "tags == \"blue\"", "NOT tags == \"blue\"",
        "message LIKE \"*timeout*\"", "message LIKE \"timeout*\"", "level LIKE \"i*\"", "level LIKE \"*o\"", "level LIKE \"?nfo\"", "NOT level LIKE \"i*\"", "level RLIKE \"i.*\"", "level RLIKE \"(info|warn)\"", "host.name RLIKE \"web-[0-3]\"", "message RLIKE \".*id=1[0-9]\"",
        "note == \"Note 3\"", "note.raw == \"Note 3\"", "auto == \"value 1\"", "auto.keyword == \"value 1\"", "auto != \"value 1\"", "auto.keyword IS NULL", "LENGTH(auto) > 100", "ok", "NOT ok", "ok == true", "ok == false", "ok != true", "ok AND status == 200", "ok OR level == \"info\"", "NOT (ok OR level == \"info\")", "NOT (ok AND level == \"info\")",
        "host.ip == \"10.1.1.1\"", "CIDR_MATCH(host.ip, \"10.1.0.0/16\")", "CIDR_MATCH(host.ip, \"10.1.0.0/16\", \"2001:db8::/32\")", "NOT CIDR_MATCH(host.ip, \"10.0.0.0/8\")", "host.ip > \"10.2.0.0\"", "release == \"1.2.3\"", "release > \"1.10\"", "release < \"0.3.0\"",
        "@timestamp > \"2024-12-20\"", "@timestamp >= \"2024-12-20T00:00:00Z\" AND @timestamp < \"2024-12-21T00:00:00Z\"", "@timestamp == \"2024-12-02T01:01:07.001Z\"", "@timestamp > NOW() - 1 year", "@timestamp < NOW() + 2 days", "@timestamp BETWEEN 1 AND 2", "\"2024-12-20\" < @timestamp",
        "small == 5", "small + 1 == 5", "many % 2 == 0", "many / 2 == 3", "bytes > small", "status == small", "STARTS_WITH(level, \"in\")", "ENDS_WITH(level, \"o\")", "STARTS_WITH(message, \"timeout\")", "MATCH(message, \"timeout\")", "message:\"timeout\"", "message:\"timeout refused\"", "MATCH(message, \"timeout\") AND ok",
        "MATCH(message, \"timeout\") OR ok", "QSTR(\"level:info AND status:404\")", "KQL(\"level: info and status > 400\")", "MATCH(level, \"info\")", "NOT MATCH(message, \"timeout\")", "MATCH(message, \"timeout\") OR LENGTH(level) > 4", "status == \"404\"", "level == 5", "many", "nope == 1", "null", "true", "false", "null == 1",
        "ST_DISTANCE(place, TO_GEOPOINT(\"POINT(10 10)\")) < 100000", "ST_INTERSECTS(place, TO_GEOSHAPE(\"POLYGON((0 0, 20 0, 20 20, 0 20, 0 0))\"))", "ST_WITHIN(place, \"POLYGON((0 0, 20 0, 20 20, 0 20, 0 0))\"::geo_shape)", "ST_X(place) > 100",
        "many == 1 OR many == 2 OR many == 3", "many IN (1, 2, 3) AND (level == \"info\" OR level == \"warn\")", "COALESCE(level, \"none\") == \"none\"", "took::int == 5", "status::string == \"200\"", "status::keyword LIKE \"4*\"",
    ]],
    # Functions, first of constants.
    *[f"ROW x = {f}" for f in [
        "1 + 1", "1 - 2.5", "7 / 2", "-7 / 2", "7 % 3", "-7 % 3", "7 / 0", "7.0 / 2", "1 / 0.0", "2147483647 + 1", "9223372036854775807 + 1", "-(5)", "1 + null", "[1, 2] + 1", "5 * \"a\"", "1 == 1.0", "\"a\" < \"b\"", "true AND null", "false AND null", "true OR null", "NOT null", "null IS NULL", "1 IN (1, 2)", "3 IN (1, null)",
        "ABS(-5)", "ABS(-5.5)", "CEIL(1.2)", "CEIL(5)", "FLOOR(-1.2)", "ROUND(1.555, 2)", "ROUND(155, -1)", "ROUND(-2.5)", "ROUND(2.5)", "SQRT(9)", "SQRT(-1)", "CBRT(27)", "POW(2, 10)", "POW(2, 0.5)", "POW(10, 400)", "EXP(1)", "LOG(100)", "LOG(2, 8)", "LOG(0)", "LOG10(1000)", "SIN(1)", "COS(1)", "TAN(1)", "ASIN(2)", "ASIN(1)", "ACOS(0)", "ATAN(1)", "ATAN2(1, 2)", "SINH(1)", "COSH(1)", "TANH(1)", "HYPOT(3, 4)", "SIGNUM(-3)", "PI()", "E()", "TAU()", "TO_DEGREES(3.14)", "TO_RADIANS(180)",
        "GREATEST(1, 5, 3)", "LEAST(1, 5, 3)", "GREATEST(1, null)", "GREATEST(\"a\", \"c\")", "CASE(true, 1, 2)", "CASE(false, 1, 2)", "CASE(false, 1)", "CASE(false, \"a\", true, \"b\", \"c\")", "CASE(null, 1, 2)", "CASE(1 == 1, 1, 2.5)", "COALESCE(null, null, 3)", "COALESCE(null, \"x\")", "CASE(1, 2)",
        "CONCAT(\"a\", \"b\", \"c\")", "CONCAT(\"a\", null)", "LENGTH(\"héllo\")", "BYTE_LENGTH(\"héllo\")", "BIT_LENGTH(\"héllo\")", "LEFT(\"hello\", 2)", "RIGHT(\"hello\", 2)", "LEFT(\"hello\", 0)", "SUBSTRING(\"hello\", 2)", "SUBSTRING(\"hello\", 2, 3)", "SUBSTRING(\"hello\", -3, 2)", "SUBSTRING(\"hello\", 0, 2)", "SUBSTRING(\"hello\", 1, -1)", "SUBSTRING(\"hi\", 10)",
        "TRIM(\"  a b \")", "LTRIM(\"  a \")", "RTRIM(\"  a \")", "TO_LOWER(\"ABC\")", "TO_UPPER(\"abc\")", "REPLACE(\"foo bar\", \"o+\", \"0\")", "REPLACE(\"foo bar\", \"(o)(b)?\", \"$1x\")", "REPLACE(\"a\", \"(\", \"b\")", "SPLIT(\"a;b;c\", \";\")", "SPLIT(\"abc\", \";\")", "REPEAT(\"ab\", 3)", "REPEAT(\"ab\", -1)", "REVERSE(\"abc\")", "SPACE(3)", "LOCATE(\"hello\", \"l\")", "LOCATE(\"hello\", \"l\", 4)", "LOCATE(\"hello\", \"z\")", "STARTS_WITH(\"abc\", \"ab\")", "ENDS_WITH(\"abc\", \"bc\")",
        "TO_BASE64(\"abc\")", "FROM_BASE64(\"YWJj\")", "FROM_BASE64(\"!\")", "HASH(\"md5\", \"a\")", "HASH(\"sha-256\", \"a\")", "MD5(\"a\")", "SHA1(\"a\")", "SHA256(\"a\")", "\"a\" LIKE \"?\"", "\"a*\" LIKE \"a\\\\*\"", "\"ab\" RLIKE \"a.\"", "\"ab\" RLIKE \"a\"",
        "TO_STRING(1.0)", "TO_STRING(1e20)", "TO_STRING(1.5e-7)", "TO_STRING(100000000.5)", "TO_STRING(true)", "TO_STRING([1, 2])", "TO_INTEGER(\"5\")", "TO_INTEGER(\"5.7\")", "TO_INTEGER(\"x\")", "TO_INTEGER(5.5)", "TO_INTEGER(-5.5)", "TO_INTEGER(1e12)", "TO_INTEGER([\"1\", \"a\"])", "TO_LONG(\"12345678901\")", "TO_LONG(5.5)", "TO_LONG(true)", "TO_DOUBLE(\"5.5\")", "TO_DOUBLE(\"1e3\")", "TO_BOOLEAN(\"TRUE\")", "TO_BOOLEAN(\"x\")", "TO_BOOLEAN(0)", "TO_BOOLEAN(2.5)", "TO_UNSIGNED_LONG(5)", "TO_UNSIGNED_LONG(-5)", "TO_IP(\"1.2.3.4\")", "TO_IP(\"x\")", "TO_VERSION(\"1.2.3\")",
        "\"1\"::integer + 1", "\"5\"::double", "5::string", "\"2024-01-01\"::datetime", "TO_DATETIME(\"2024-01-05T10:00:00Z\")", "TO_DATETIME(\"2024-01-05\")", "TO_DATETIME(0)", "TO_DATETIME(\"x\")", "TO_LONG(\"1970-01-01T00:00:01Z\"::datetime)", "TO_GEOPOINT(\"POINT(1 2)\")", "TO_GEOPOINT(\"x\")", "ST_DISTANCE(TO_GEOPOINT(\"POINT(0 0)\"), TO_GEOPOINT(\"POINT(1 1)\"))", "ST_X(TO_GEOPOINT(\"POINT(1 2)\"))",
        "DATE_TRUNC(1 month, \"2024-05-17T10:00:00Z\"::datetime)", "DATE_TRUNC(1 week, \"2024-05-17T10:00:00Z\"::datetime)", "DATE_TRUNC(1 quarter, \"2024-05-17T10:00:00Z\"::datetime)", "DATE_TRUNC(3 months, \"2024-05-17T10:00:00Z\"::datetime)", "DATE_TRUNC(5 minutes, \"2024-05-17T10:07:00Z\"::datetime)", "DATE_TRUNC(3 days, \"2024-05-17T10:07:00Z\"::datetime)", "DATE_TRUNC(1 year, \"2024-05-17T10:07:00Z\"::datetime)", "DATE_TRUNC(2 years, \"2023-05-17T10:07:00Z\"::datetime)",
        "DATE_EXTRACT(\"year\", \"2024-05-17T10:07:00Z\"::datetime)", "DATE_EXTRACT(\"day_of_week\", \"2024-05-19T10:07:00Z\"::datetime)", "DATE_EXTRACT(\"hour_of_day\", \"2024-05-19T10:07:00Z\"::datetime)", "DATE_EXTRACT(\"aligned_week_of_year\", \"2024-05-19T10:07:00Z\"::datetime)", "DATE_EXTRACT(\"epoch_day\", \"2024-05-19T10:07:00Z\"::datetime)", "DATE_EXTRACT(\"nope\", \"2024-05-19T10:07:00Z\"::datetime)", "DATE_FORMAT(\"yyyy-MM-dd HH:mm\", \"2024-05-19T10:07:00Z\"::datetime)", "DATE_FORMAT(\"EEE, d MMM yyyy\", \"2024-05-19T10:07:00Z\"::datetime)", "DATE_FORMAT(\"2024-05-19T10:07:00Z\"::datetime)", "DATE_PARSE(\"yyyy-MM-dd\", \"2024-05-19\")", "DATE_PARSE(\"yyyy-MM-dd\", \"x\")", "DATE_PARSE(\"dd/MM/yyyy HH:mm\", \"19/05/2024 12:30\")",
        "DATE_DIFF(\"day\", \"2024-05-01\"::datetime, \"2024-05-19T10:07:00Z\"::datetime)", "DATE_DIFF(\"month\", \"2024-01-31\"::datetime, \"2024-02-29\"::datetime)", "DATE_DIFF(\"year\", \"2023-12-31\"::datetime, \"2024-01-01\"::datetime)", "DATE_DIFF(\"hours\", \"2024-05-02\"::datetime, \"2024-05-01\"::datetime)", "DATE_DIFF(\"week\", \"2024-05-01\"::datetime, \"2024-05-19\"::datetime)", "DATE_DIFF(\"nope\", \"2024-05-01\"::datetime, \"2024-05-19\"::datetime)",
        "\"2024-01-31\"::datetime + 1 month", "\"2024-01-31\"::datetime - 1 year - 3 days", "\"2024-01-31\"::datetime + 36 hours", "1 day + \"2024-01-31\"::datetime", "1 day", "1 day + 2 hours", "\"2024-01-31\"::datetime - \"2024-01-01\"::datetime",
        "MV_AVG([1, 2, 4])", "MV_SUM([1, 2, 4])", "MV_MIN([3, 1, 2])", "MV_MAX([3, 1, 2])", "MV_COUNT([1, 2])", "MV_COUNT(null)", "MV_COUNT(1)", "MV_FIRST([3, 1])", "MV_LAST([3, 1])", "MV_MEDIAN([1, 2, 5, 9])", "MV_MEDIAN([1.0, 2])", "MV_CONCAT([\"a\", \"b\"], \", \")", "MV_DEDUPE([1, 2, 1])", "MV_SORT([3, 1, 2], \"desc\")", "MV_SORT([\"b\", \"a\"])", "MV_SLICE([1, 2, 3, 4], 1, 2)", "MV_SLICE([1, 2, 3, 4], -2, -1)", "MV_SLICE([1, 2, 3, 4], 9)", "MV_ZIP([\"a\", \"b\"], [\"1\", \"2\"], \"-\")", "MV_ZIP([\"a\", \"b\"], [\"1\"])", "MV_APPEND([1, 2], 3)", "MV_APPEND(1, null)", "MV_PERCENTILE([1, 2, 5, 9], 50)", "MV_MEDIAN_ABSOLUTE_DEVIATION([1, 2, 5, 9])", "MV_PSERIES_WEIGHTED_SUM([70.0, 45.0], 1.5)",
        "IP_PREFIX(TO_IP(\"1.2.3.4\"), 24, 0)", "IP_PREFIX(TO_IP(\"fe80::1\"), 0, 16)", "CIDR_MATCH(TO_IP(\"1.2.3.4\"), \"1.2.0.0/16\")", "CIDR_MATCH(TO_IP(\"1.2.3.4\"), \"nope\")", "NOPE(1)", "ABS()", "ABS(1, 2)", "ABS(\"a\")", "LENGTH(5)", "LEFT(\"a\")", "[1, \"a\"]", "[1, 2.5]", "\"a\" + 1", "1 + + 1", "\"\"\"a \"quoted\" one\"\"\"", "\"tab\\there\"", "- - 5", "1e3", ".5", "5.", "TO_DATEPERIOD(\"3 days\") + \"2024-01-01\"::datetime", "\"3 days\"::date_period + \"2024-01-01\"::datetime",
    ]],
    # Then of columns.
    *[f"FROM tab | WHERE many < 60 | EVAL x = {f} | KEEP many, x | SORT many" for f in [
        "took + 1", "nums + 1", "LENGTH(message)", "LENGTH(level)", "CONCAT(level, \"-\", host.name)", "TO_STRING(@timestamp)", "TO_STRING(host.ip)", "TO_STRING(place)", "TO_STRING(nums)", "TO_STRING(release)", "MV_SUM(nums)", "MV_COUNT(tags)", "MV_DEDUPE(nums)", "MV_CONCAT(tags, \"+\")", "MV_MAX(tags)", "note", "tags", "nums", "place", "release", "host.ip", "ok", "auto", "auto.keyword", "score",
        "DATE_FORMAT(\"yyyy\", @timestamp)", "@timestamp + 1 day", "DATE_TRUNC(1 day, @timestamp)", "DATE_EXTRACT(\"day_of_month\", @timestamp)", "CASE(status == 200, \"fine\", status == 404, \"lost\", \"bad\")", "CASE(ok, took)", "COALESCE(level, \"none\")", "COALESCE(took, 0)", "COALESCE(took, 0.0)", "GREATEST(small, status)", "bytes / small", "small / 7.0", "status::string", "took::integer", "release::string", "ROUND(took, 1)", "LOG10(bytes)", "SUBSTRING(message, 1, 5)", "SPLIT(message, \" \")", "level == \"info\"", "level IN (\"info\")", "NOT ok", "level IS NULL", "took > 50 AND ok", "tags == \"one\"", "ST_X(place)", "MV_FIRST(tags)", "MV_SORT(tags, \"DESC\")", "TO_UPPER(level)", "MV_SLICE(nums, 0, 1)", "small * 1000000000", "flat",
    ]],
]



TS = '"@timestamp"'
# SQL. Without ORDER BY, rows are compared in any order.
queries += [
    "SELECT 1+1, 5/2, 5.0/2, 7%3, -3, NULL, TRUE, 3000000000, 1.5E2, 'it''s'", "SELECT 1/0", "SELECT 2147483647 + 1", "SELECT 'abc'::INT", "SELECT foo(1)",
    "SELECT many FROM nope", "SELECT nope FROM tab", "SELECT many FROM tab WHERE many", "SELECT many FROM tab LIMIT -1", "SELECT level FROM tab GROUP BY many",
    "SELECT SUM(level) FROM tab", "SELECT many FROM tab WHERE SUM(many) > 1", "SELECT nums FROM tab WHERE nums IS NOT NULL ORDER BY many LIMIT 3", "SELECT", "SELECT many FROM", "SELECT many tab x y",
    "SELECT * FROM tab ORDER BY many LIMIT 1", "SELECT * FROM tab WHERE many = 100", "SELECT host.* FROM tab ORDER BY many LIMIT 3", "SELECT tab.many, t.level FROM tab t ORDER BY t.many LIMIT 3", "SELECT t.* FROM tab AS t WHERE t.many = 4",
    "SELECT many AS m, many + 1, level l FROM tab AS t WHERE t.many BETWEEN 3 AND 5 ORDER BY m DESC", "SELECT TOP 3 many FROM tab ORDER BY many DESC", "SELECT many FROM tab ORDER BY 1 LIMIT 4", "SELECT level, many FROM tab ORDER BY 1, 2 DESC LIMIT 7", "SELECT level, many FROM tab ORDER BY level DESC, many LIMIT 7",
    "SELECT level, many FROM tab ORDER BY level DESC NULLS LAST, many LIMIT 7", "SELECT level, many FROM tab ORDER BY level NULLS FIRST, many LIMIT 7", "SELECT took, many FROM tab ORDER BY took * -1, many LIMIT 5", "SELECT many m FROM tab WHERE m < 3 ORDER BY m",
    "SELECT * FROM (SELECT many, level FROM tab WHERE many < 9) WHERE many > 2 ORDER BY many", "SELECT many FROM tab WHERE many < 5 ORDER BY many LIMIT ALL", "SELECT many -- a comment\n FROM tab /* and one more */ ORDER BY many LIMIT 2;",
    "SELECT UCASE(level) AS level, many FROM tab ORDER BY level, many LIMIT 3", "SELECT many + 1 AS x FROM tab WHERE x = 5", "SELECT many AS took FROM tab WHERE took > 99.9 ORDER BY many",
    *[f"SELECT COUNT(*), SUM(many) FROM tab WHERE {c}" for c in [
        "status = 404", "status != 404", "status <> 404", "NOT status = 404", "404 < status", "status >= 404 AND status <= 500", "took > 99.5", "took IS NULL", "took IS NOT NULL", "NOT took IS NULL", "level = 'info'", "level <> 'info'", "level > 'info'", "level IS NULL",
        "level IN ('info', 'warn')", "level NOT IN ('info', 'warn')", "status IN (200, 404)", "level <=> NULL", "level <=> 'info'", "level LIKE 'i%'", "level LIKE '_nfo'", "level NOT LIKE 'i%'", "NOT level LIKE 'i%'", "level LIKE 'w|_%' ESCAPE '|'", "level RLIKE 'w.*'", "level NOT RLIKE '(info|warn)'",
        "tags = 'blue'", "nums = 3", "many BETWEEN 10 AND 20", "many NOT BETWEEN 10 AND 2400", "note = 'Note 3'", "note LIKE 'Note 1%'", "MATCH(message, 'timeout')", "MATCH(message, 'timeout expired', 'operator=AND')", "MATCH('message,note', 'timeout')", "QUERY('level:info AND status:404')", "NOT MATCH(message, 'timeout')", "MATCH(message, 'timeout') OR status = 404",
        "took NOT BETWEEN 10 AND 90", "NOT took BETWEEN 10 AND 90", "NOT (took >= 10 AND took <= 90)", "NOT (took > 10 AND many < 90)", "nums > 4", "nums BETWEEN 4 AND 4", "NOT nums = 3", "nums + 1 = 4", "note > 'Note 5'", "nums BETWEEN 2 AND 4", "nums NOT BETWEEN 2 AND 4", "NOT (took + 1 BETWEEN 10 AND 90)", "took + 1 BETWEEN 10 AND 90", "level BETWEEN 'e' AND 'j'", "took BETWEEN 10 AND NULL", "took BETWEEN 90 AND 10", "50 BETWEEN took AND many", "50 NOT BETWEEN took AND many", "note = 'a'", "note = 'b'", "note LIKE 'a%'", "note IN ('Note 1', 'b')", "note <> 'Note 1'", "NOT (level = 'info' AND took > 50)", "NOT (level = 'info' OR took > 50)", "NOT took > 50", "NOT took <> 50", "NOT level IS NULL", "NOT (level LIKE 'i%' OR status = 200)", "NOT many + 1 = 5", "took + 1 <> 5", "LENGTH(level) <> 4", "NOT LENGTH(level) = 4", "UCASE(level) <> 'INFO'", "NOT level IN ('info')", "NOT level > 'info'",
        "host.ip = '10.1.1.1'", "host.name = 'web-1' AND ok = TRUE", "ok = FALSE", f"{TS} > '2024-12-20'", f"{TS} >= '2024-12-20T00:00:00Z' AND {TS} < '2024-12-21'", f"{TS} BETWEEN '2024-12-03' AND '2024-12-05'", f"{TS} > CAST('2024-12-20' AS DATETIME)", f"{TS} > NOW() - INTERVAL 1 YEAR", f"{TS} < '2024-12-02'::DATE + INTERVAL 1 DAY", f"YEAR({TS}) = 2024", f"HOUR({TS}) IN (1, 2)", f"DAY_OF_WEEK({TS}) = 1",
        "small + 1 = 5", "many % 2 = 0", "bytes > small", "status = small", "LENGTH(level) = 4", "COALESCE(level, 'none') = 'none'", "ABS(many - 100) < 3", "many = 1 OR many = 2 OR many = 3", "took::INT = 5", "release = '1.2.3'", "CASE WHEN many > 10 THEN TRUE ELSE FALSE END", "ST_DISTANCE(place, ST_WKTTOSQL('POINT (10 10)')) < 100000", "1 = 1", "1 = 2", "status = '404'",
    ]],
    *[f"SELECT {f} FROM tab" for f in [
        "COUNT(*)", "COUNT(level)", "COUNT(DISTINCT level)", "COUNT(ALL level)", "COUNT(1)", "SUM(many)", "SUM(took)", "AVG(many)", "AVG(took)", "MIN(took), MAX(took)", "MIN(small), MAX(small)", "MIN(level), MAX(level)", f"MIN({TS}), MAX({TS})", "SUM(nums)", "SUM(took) / COUNT(*)", "SUM(many) * 2 + 1", "SUM(many + 1)", "SUM(many) AS s, s + 1",
        f"FIRST(level, {TS})", f"LAST(level, {TS})", f"FIRST_VALUE(many, took)", "FIRST(took)", "LAST(many)", "PERCENTILE(took, 95)", "PERCENTILE(took, 50, 'tdigest', 100)", "PERCENTILE_RANK(took, 50)", "KURTOSIS(took)", "SKEWNESS(took)", "STDDEV_POP(took)", "STDDEV_SAMP(took)", "VAR_POP(took)", "VAR_SAMP(took)", "SUM_OF_SQUARES(took)", "MAD(took)", "ROUND(AVG(took), 2)", "MAX(ABS(many - 100))", "CASE WHEN COUNT(*) > 5 THEN 'many' ELSE 'few' END",
    ]],
    "SELECT level, COUNT(*) FROM tab GROUP BY level", "SELECT level, COUNT(*) FROM tab GROUP BY level ORDER BY level", "SELECT level, COUNT(*) c FROM tab GROUP BY level ORDER BY c DESC", "SELECT level l, COUNT(*) FROM tab GROUP BY l ORDER BY 1 DESC", "SELECT level, COUNT(*) FROM tab GROUP BY 1 ORDER BY 2", "SELECT COUNT(*) FROM tab GROUP BY level", "SELECT level FROM tab GROUP BY level",
    "SELECT level, status, COUNT(*), AVG(took) FROM tab GROUP BY level, status ORDER BY level, status", "SELECT level, SUM(many) s FROM tab GROUP BY level HAVING s > 500000 ORDER BY s", "SELECT level, SUM(many) FROM tab GROUP BY level HAVING SUM(many) > 500000 AND COUNT(*) > 3 ORDER BY level", "SELECT level, COUNT(*) FROM tab GROUP BY level HAVING level = 'info'",
    "SELECT status % 100 r, COUNT(*) FROM tab GROUP BY r ORDER BY r", "SELECT many % 10 AS many, COUNT(*) FROM tab GROUP BY many ORDER BY many LIMIT 3", "SELECT UCASE(level) u, MAX(many) FROM tab GROUP BY UCASE(level) ORDER BY u", "SELECT level, MAX(many) - MIN(many) AS d FROM tab GROUP BY level ORDER BY MAX(many) - MIN(many) LIMIT 3", "SELECT level, status FROM tab GROUP BY level",
    "SELECT small, COUNT(*) FROM tab GROUP BY small ORDER BY small DESC LIMIT 5", "SELECT ok, COUNT(*) FROM tab GROUP BY ok ORDER BY ok", "SELECT host.ip, COUNT(*) FROM tab GROUP BY host.ip ORDER BY COUNT(*) DESC, host.ip LIMIT 5", "SELECT COUNT(*) FROM tab HAVING COUNT(*) > 10", "SELECT COUNT(*) FROM tab HAVING COUNT(*) < 10",
    f"SELECT YEAR({TS}) y, MONTH({TS}) m, COUNT(*) FROM tab GROUP BY y, m", f"SELECT HISTOGRAM({TS}, INTERVAL 1 DAY) AS h, COUNT(*) FROM tab GROUP BY h ORDER BY h LIMIT 5", f"SELECT HISTOGRAM({TS}, INTERVAL 12 HOURS) AS h, COUNT(*) FROM tab GROUP BY h ORDER BY h LIMIT 5", f"SELECT HISTOGRAM({TS}, INTERVAL 1 MONTH) AS h, COUNT(*) FROM tab GROUP BY h",
    "SELECT HISTOGRAM(many, 500) AS h, COUNT(*) FROM tab GROUP BY h ORDER BY h", "SELECT HISTOGRAM(took, 25) AS h, COUNT(*) c FROM tab GROUP BY h ORDER BY c DESC", f"SELECT DATE_TRUNC('week', {TS}) w, COUNT(*) FROM tab GROUP BY w ORDER BY w", f"SELECT DATETIME_FORMAT({TS}, 'yyyy-MM-dd') d, COUNT(*) FROM tab GROUP BY d ORDER BY d LIMIT 3", f"SELECT CAST({TS} AS DATE) d, COUNT(*) FROM tab GROUP BY d ORDER BY d LIMIT 3",
    *[f"SELECT {f}" for f in [
        "ABS(-5)", "CBRT(27)", "CEIL(1.2)", "CEILING(1.2)", "E()", "EXP(1)", "EXPM1(1)", "FLOOR(-1.2)", "LOG(10)", "LOG10(100)", "POWER(2, 3)", "PI()", "ROUND(1.555, 2)", "ROUND(155, -1)", "ROUND(-2.5)", "SIGN(-3)", "SIGNUM(2.5)", "SQRT(9)", "TRUNCATE(1.567, 2)", "TRUNC(-1.5)", "MOD(7, 3)", "ACOS(0.5)", "ASIN(0.5)", "ATAN(1)", "ATAN2(1, 2)", "COS(1)", "COSH(1)", "COT(1)", "DEGREES(1)", "RADIANS(90)", "SIN(1)", "SINH(1)", "TAN(1)",
        "ASCII('Elastic')", "BIT_LENGTH('Elastic')", "CHAR(69)", "CHAR_LENGTH('abc  ')", "CONCAT('a', 'b')", "CONCAT('a', NULL)", "INSERT('Elastic ', 8, 1, 'search')", "LCASE('ABC')", "LEFT('Elastic', 3)", "LENGTH('abc   ')", "LOCATE('a', 'Elasticsearch')", "LOCATE('a', 'Elasticsearch', 10)", "LOCATE('x', 'Elasticsearch')", "LTRIM('  a ')", "OCTET_LENGTH('héllo')", "POSITION('s', 'Elastic')", "REPEAT('ab', 3)", "REPEAT('ab', 0)", "REPLACE('Elastic', 'El', 'Fant')", "RIGHT('Elastic', 3)", "RTRIM('  a ')", "SPACE(3)", "STARTS_WITH('Elastic', 'El')", "SUBSTRING('Elasticsearch', 0, 7)", "SUBSTRING('Elasticsearch', 8, 3)", "TRIM('  a ')", "UCASE('abc')",
        "COALESCE(NULL, 'a', 'b')", "GREATEST(1, NULL, 2)", "LEAST(3, 1, NULL)", "IFNULL(NULL, 1)", "ISNULL(NULL, 1)", "NVL(NULL, 1)", "NULLIF(1, 1)", "NULLIF(1, 2)", "IIF(1 > 2, 'a', 'b')", "IIF(1 > 2, 'a')", "CASE 5 WHEN 1 THEN 'one' WHEN 5 THEN 'five' END", "CASE WHEN 1 > 2 THEN 'a' WHEN 2 > 1 THEN 'b' ELSE 'c' END",
        "CAST('5' AS INT)", "CAST(5 AS VARCHAR)", "CAST(1.7 AS INT)", "CAST(-1.5 AS LONG)", "CAST('true' AS BOOLEAN)", "CAST(1 AS BOOLEAN)", "CAST(TRUE AS INT)", "CONVERT('5', SQL_INTEGER)", "CAST('2024-05-17' AS DATE)", "CAST('2024-05-17T10:11:12Z' AS DATETIME)", "'2024-05-17T10:11:12Z'::DATE", "CAST('1.5' AS DOUBLE)", "CAST(5 AS TINYINT)", "CAST(5 AS SMALLINT)", "CAST(5 AS BIGINT)", "CAST(5 AS REAL)", "'1.2.3'::VERSION > '1.10.0'::VERSION",
        "{d '2024-01-01'}", "{ts '2024-01-01 10:00:00'}", "{fn ABS(-1)}", "INTERVAL 1 DAY", "INTERVAL '1-2' YEAR TO MONTH", "INTERVAL '3 10' DAY TO HOUR", "INTERVAL '3 10:20:30' DAY TO SECOND", "INTERVAL -5 MINUTES", "INTERVAL '1:2' HOUR TO MINUTE", "CAST('2024-01-31' AS DATETIME) + INTERVAL 1 MONTH", "CAST('2024-01-31' AS DATETIME) - INTERVAL '2 3' DAY TO HOUR",
        *[f"{f}(CAST('2024-05-19T10:07:09.123Z' AS DATETIME))" for f in ["YEAR", "QUARTER", "MONTH", "MONTH_OF_YEAR", "MONTH_NAME", "MONTHNAME", "WEEK", "WEEK_OF_YEAR", "ISO_WEEK_OF_YEAR", "IW", "DAY", "DOM", "DAY_OF_MONTH", "DAY_NAME", "DAYNAME", "DOW", "DAY_OF_WEEK", "ISO_DAY_OF_WEEK", "IDOW", "DOY", "DAY_OF_YEAR", "HOUR", "HOUR_OF_DAY", "MINUTE", "MINUTE_OF_DAY", "MINUTE_OF_HOUR", "SECOND", "SECOND_OF_MINUTE"]],
        *[f"DATE_TRUNC('{u}', CAST('2024-05-19T10:07:09.123Z' AS DATETIME))" for u in ["year", "quarter", "month", "week", "day", "hour", "mi", "ss", "millennium", "nope"]],
        *[f"DATE_PART('{u}', CAST('2024-05-19T10:07:09.123Z' AS DATETIME))" for u in ["year", "q", "month", "week", "iso_week", "day", "weekday", "dayofyear", "hour", "mi", "s", "ms", "mcs", "nanoseconds", "tz", "nope"]],
        *[f"DATE_DIFF('{u}', '2023-12-31T23:59:59Z'::DATETIME, '2024-05-19T10:07:09Z'::DATETIME)" for u in ["year", "quarter", "month", "week", "day", "hour", "minute", "second", "ms", "weekday", "dayofyear"]],
        *[f"DATE_ADD('{u}', 5, '2024-01-31T23:59:59Z'::DATETIME)" for u in ["year", "quarter", "month", "week", "day", "hour", "minute", "second", "ms"]], *[f"DATE_DIFF('{u}', '2024-01-01T{a}Z'::DATETIME, '2024-01-02T{b}Z'::DATETIME)" for u in ["day", "hour", "minute", "second"] for a, b in [("23:59:30", "00:00:29"), ("10:20:30", "10:20:29"), ("23:00:00", "01:00:00")]], "TIMESTAMPADD('day', -1, '2024-01-01'::DATETIME)", "DATEDIFF('day', '2024-01-01'::DATE, '2024-02-01'::DATE)",
        "DATETIME_FORMAT(CAST('2024-05-19T10:07:09.123Z' AS DATETIME), 'dd/MM/yyyy HH:mm:ss.SSS')", "DATE_FORMAT(CAST('2024-05-19T10:07:09.123Z' AS DATETIME), '%d/%m/%Y %H:%i:%s')", "TO_CHAR(CAST('2024-05-19T10:07:09.123Z' AS DATETIME), 'DD/MM/YYYY HH24:MI:SS.MS')", "FORMAT(CAST('2024-05-19T10:07:09.123Z' AS DATETIME), 'dd/MM/yyyy HH:mm:ss.ff')", "DATETIME_PARSE('07/04/2020 10:20:30 Europe/Berlin', 'dd/MM/yyyy HH:mm:ss VV')", "DATETIME_PARSE('2024-05-19 10:07', 'yyyy-MM-dd HH:mm')", "DATE_PARSE('19/05/2024', 'dd/MM/yyyy')",
        "EXTRACT(YEAR FROM CAST('2024-05-19T10:07:09.123Z' AS DATETIME))", "EXTRACT(DAY_OF_WEEK FROM CAST('2024-05-19T10:07:09.123Z' AS DATETIME))", "ST_X(ST_WKTTOSQL('POINT (1 2)'))", "ST_ASWKT(ST_WKTTOSQL('POINT (1 2)'))", "ST_DISTANCE(ST_WKTTOSQL('POINT (10 20)'), ST_WKTTOSQL('POINT (20 30)'))",
    ]],
    *[f"SELECT many, {f} FROM tab WHERE many < 50 ORDER BY many" for f in [
        "took + 1", "LENGTH(message)", "CONCAT(level, '-')", f"DATETIME_FORMAT({TS}, 'HH:mm')", f"{TS} + INTERVAL 1 DAY", f"DATE_TRUNC('day', {TS})", "note", "note.raw", "auto", "auto.keyword", "place", "ST_X(place), ST_ASWKT(place)", "release", "host.ip", "ok", "score", "score * 2", "small / 3", "bytes / 7.0", "status::VARCHAR", "CASE WHEN level IS NULL THEN 'none' ELSE level END", "CASE level WHEN 'info' THEN 1 ELSE 0 END", "IIF(took > 50, 'slow', 'fast')", f"EXTRACT(HOUR FROM {TS})", "SUBSTRING(message, 1, 5)", "tags", "GREATEST(small, status)", "level = 'info'", "took > 50 AND ok", "NOT ok", "level IN ('info', 'error')", "flat", "items.n",
    ]],
    "SELECT SCORE(), many FROM tab WHERE MATCH(message, 'timeout') ORDER BY SCORE() DESC, many LIMIT 5", "SHOW TABLES LIKE 'tab%'", "SHOW TABLES LIKE 'tab'", "DESCRIBE tab", "SHOW COLUMNS IN tab", "SHOW COLUMNS FROM \"tab*\"", "DESCRIBE nope", "SHOW FUNCTIONS LIKE 'ABS'", "SELECT COUNT(*) FROM \"tab,hosts\"", "SELECT COUNT(*) FROM \"tab*\"", "SELECT level, COUNT(*) FROM \"tab*\" GROUP BY level", "SELECT a, n FROM nothing", "SELECT COUNT(*), SUM(n) FROM nothing", "SELECT a FROM nothing GROUP BY a",
    "SELECT many FROM tab, hosts", "SELECT many FROM tab JOIN hosts ON x = y", "SELECT many FROM tab UNION SELECT many FROM tab", "SELECT many FROM tab WHERE many IN (SELECT 1)",
]
SQL = ("SELECT", "SHOW", "DESC")


def ask(base, q):
    path = "/_sql?format=json" if q.startswith(SQL) else "/_query"
    r = urllib.request.Request(base + path, json.dumps({"query": q}).encode(), {"Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(r, timeout=60) as f:
            w = [re.sub(r'^299 \S+ "(.*)"$', r"\1", x) for x in f.headers.get_all("Warning") or []]
            return 200, json.loads(f.read()), w
    except urllib.error.HTTPError as e:
        return e.code, json.loads(e.read()), []


# Here Elasticsearch fails with an internal error, contradicts its own documentation or only estimates, or
# the difference is known and described in docs/SQL.md.
KNOWN = {
    "FROM tab | WHERE COUNT(*) > 1": "an internal error there",
    "SELECT 1/0": "an internal error there",
    "SELECT 2147483647 + 1": "an internal error there",
    "SELECT UCASE(level) AS level, many FROM tab ORDER BY level, many LIMIT 3": "nulls come first there if a function sorts texts, and last otherwise",
    f"SELECT LAST(level, {TS}) FROM tab": "the last value that is not null, as documented",
    "SELECT PERCENTILE(took, 95) FROM tab": "exact here",
    "SELECT PERCENTILE(took, 50, 'tdigest', 100) FROM tab": "exact here",
    "SELECT PERCENTILE_RANK(took, 50) FROM tab": "exact here",
    "SELECT COUNT(*) FROM tab HAVING COUNT(*) < 10": "HAVING is ignored there without GROUP BY",
    "SELECT many, score * 2 FROM tab WHERE many < 50 ORDER BY many": "float is computed as double",
    "SELECT many, status::VARCHAR FROM tab WHERE many < 50 ORDER BY many": "the name of a column is its text",
    "SELECT COUNT(*), SUM(many) FROM tab WHERE nums + 1 = 4": "turned into `nums = 3` there, which is about each value of a list",
    "SELECT COUNT(*), SUM(many) FROM tab WHERE note > 'Note 5'": "compares single words of a text there, and all of it here",
    "SELECT many, items.n FROM tab WHERE many < 50 ORDER BY many": "no nested fields here",
    "SELECT SCORE(), many FROM tab WHERE MATCH(message, 'timeout') ORDER BY SCORE() DESC, many LIMIT 5": "other scores, see the README",
}


def order(rows):
    return sorted(rows, key=lambda r: json.dumps(r, sort_keys=True))


def compare(q):
    (sa, a, wa), (sb, b, wb) = ask(es, q), ask(pudu, q)
    if part:
        print(q, *(f"\n  {n}: {json.dumps(x)[:1500]} {w}" for n, x, w in (("ES  ", a, wa), ("Pudu", b, wb))))
    if sa >= 400 and sb == 200:
        # Some versions refuse what others know.
        lenient.append(f"{q}\n    {a['error']['reason'][:200]!r}")
        return None
    if sa != sb:
        return f"status {sa} and {sb}: {json.dumps(b if sb != 200 else a)[:400]}"
    if sa != 200:
        return None
    if q.startswith("SHOW TABLES"):
        a["rows"], b["rows"] = ([r[1:] for r in x["rows"]] for x in (a, b))
    rows = "rows" if q.startswith(SQL) else "values"
    va, vb = a[rows], b[rows]
    if "SORT" not in q and "ORDER BY" not in q:
        va, vb = order(va), order(vb)
    d = close(a["columns"], b["columns"], 0, "columns") or close(va, vb, 1e-7 if "ST_" in q else 1e-9, "values")
    # An index does not tell about each row with several values.
    if q.startswith(SQL) or re.search(r"(WHERE|EVAL).*(nums|tags|note|note.raw) *(NOT )?(IN|[=!<>])", q):
        return d
    # Of some problems, Java's own words are not repeated.
    short = lambda l: sorted({re.sub(r"^(Line \d+:\d+: )(java|org)\.\S+: .*", r"\1", x) for x in l})
    return d or close(short(wa), short(wb), 0, "warnings")


# Long lists are looked up in another way than short ones.
seq = lambda l, q: ", ".join(q + str(x) + q for x in l)
for d in ["2024", "2024-12", "2024-12-02", "2024-12-02T01", "2024-12-02T01:01", "2024-12-02T01:01:07", "2024-12-02T01:01:07.001Z", "2025"]:
    queries += [f"SELECT COUNT(*), SUM(many) FROM tab WHERE {c}" for c in (f"{TS} = '{d}'", f"'{d}' = {TS}", f"{TS} <> '{d}'", f"NOT {TS} = '{d}'", f"{TS} IN ('{d}', '2024-12-09')", f"{TS} NOT IN ('2024-12-09', '{d}', NULL)", f"level = '{d}'", f"many = '{d}'", f"{TS} <= '{d}'", f"{TS} < '{d}'")]
    queries += [f"ROW a = TO_DATETIME(\"{d}\")", f"ROW b = \"{d}\"::datetime", f"FROM tab | WHERE @timestamp > \"{d}\" | STATS COUNT(*)", f"FROM tab | WHERE @timestamp == \"{d}\" | STATS COUNT(*)", f"SELECT COUNT(*) FROM tab WHERE {TS} = CAST('{d}' AS DATETIME)"]
for f, d in [("yyyy", "2024"), ("yyyy-MM", "2024-05"), ("HH:mm", "10:20"), ("MM-dd", "05-06"), ("yyyy-MM-dd HH", "2024-05-06 07"), ("yyyy-DDD", "2024-100"), ("yy", "24"), ("yyyyMM", "202405"), ("H", "7"), ("yyyy-MM-dd hh:mm a", "2024-05-06 07:08 PM"), ("yyyy-MM-dd'T'HH:mm:ssXXX", "2024-05-06T07:08:09+02:00"), ("dd/MMM/yyyy", "05/May/2024"), ("yyyy-MM", "2024-13")]:
    queries += [f"ROW a = DATE_PARSE(\"{f}\", \"{d}\")", "SELECT DATETIME_PARSE('{}', '{}')".format(d, f.replace("'", "''"))]
for x, l, q in [
    ("many", range(0, 60, 5), 0), ("many", [f"{n}.0" for n in range(12)], 0), ("many", [f"{n}.5" for n in range(12)], 0), ("took", range(100), 0), ("score", [n / 4 for n in range(12)], 0), ("score", range(12), 0),
    ("level", ["info", "warn", *"abcdefghij"], 1), ("note", [f"Note {n}" for n in range(12)], 1), ("note.raw", [f"Note {n}" for n in range(12)], 1), ("auto", [f"value {n}" for n in range(3, 14)], 1),
    ("host.ip", [f"10.{n % 3}.{n}.{n % 9}" for n in range(20)] + ["2001:db8::1"], 1), ("@timestamp", [f"2024-12-{n:02}T01:01:07.001Z" for n in range(1, 13)] + ["2024-12-02T02:58:46.057+01:00"], 1),
    ("@timestamp", [f"2024-12-{n:02}" for n in range(1, 13)], 1), ("release", [f"{n % 3}.{n}.{n % 5}" for n in range(12)], 1), ("nums", range(3, 14), 0), ("nums", range(20, 32), 0), ("tags", ["blue", "one", *"abcdefghij"], 1),
    ("ok", ["true"] * 11, 0), ("small", [n * 1000 for n in range(12)], 0), ("many", [2**33 + n for n in range(11)] + [7], 0), ("many", [str(n) for n in range(12)], 1),
]:
    for null in ("", ", NULL"):
        for no in ("", "NOT "):
            if x != "auto" or not null:
                name = f'"{x}"' if x[0] == "@" else x
                queries += [f"SELECT COUNT(*), SUM(many) FROM tab WHERE {name} {no}IN ({seq(l, q * chr(39))}{null})"]
                queries += [f"FROM tab | WHERE {x} {no}IN ({seq(l, q * chr(34))}{null.lower()}) | STATS COUNT(*), SUM(many)"]
                queries += [f"FROM tab | EVAL r = {x} {no}IN ({seq(l, q * chr(34))}{null.lower()}) | STATS COUNT(*), SUM(many) BY r"]
    e = {"many": "many + 0", "took": "took + 0", "score": "score * 1", "level": "TRIM(level)", "note": "CONCAT(note, '')", "host.ip": "host.ip", "small": "small * 10", "nums": "nums + 0"}.get(x)
    if e:
        queries += [f"SELECT COUNT(*), SUM(many) FROM tab WHERE {e} IN ({seq(l, q * chr(39))})", f"SELECT COUNT(*), SUM(many) FROM tab WHERE {e} NOT IN ({seq(l, q * chr(39))})"]
        e = e.replace("'", '"')
        queries += [f"FROM tab | WHERE {e} IN ({seq(l, q * chr(34))}) | STATS COUNT(*), SUM(many)", f"FROM tab | WHERE NOT {e} IN ({seq(l, q * chr(34))}) | STATS COUNT(*), SUM(many)"]
# A value in the list is not outside of it, whatever else there is; but there, all of that is null.
KNOWN |= {q: "null for each row there" for q in queries if re.search(r"EVAL r = \S+ NOT IN .*null\)", q)}
KNOWN |= {q: "cuts decimals off there" for q in queries if re.search(r"WHERE many \+ 0 (NOT )?IN \(0.5", q) and q.startswith("SELECT")}
queries = list(dict.fromkeys(q for q in queries if not part or part in q))
bad, known, lenient = 0, 0, []
with ThreadPoolExecutor(1 if part else 6) as pool:
    answers = list(zip(queries, pool.map(compare, queries)))
for q, d in answers:
    if d:
        if q in KNOWN and not part:
            known += 1
            continue
        bad += 1
        print(f"DIFFERENT {q}\n    {d[:420]}")
for q in sorted(lenient):
    print("ONLY PUDU ANSWERS", q)
print(f"{len(queries)} queries compared, {bad} different, {known} known to be different, {len(lenient)} only answered by Pudu")
sys.exit(bad > 0)
