#!/usr/bin/env python3
"""Runs ingest pipelines in Elasticsearch and in Pudu (`_simulate`, with `verbose` and without) and compares what becomes of
the documents: every processor with many options, and each of them on values of all kinds.

    diff_ingest.py http://127.0.0.1:19420 http://127.0.0.1:19430 [part of a name]

SHOW=n shows that many differences of each kind (3), VERBOSE=1 also those of verbose answers, RANDOM=n adds that many random pipelines, SEED=n makes others.
"""
import json
import os
import random
import re
import sys
import time
from collections import Counter, defaultdict
from concurrent.futures import ThreadPoolExecutor

from compare import call

es, pudu = sys.argv[1:3]
ONLY = sys.argv[3] if len(sys.argv) > 3 else ""
SHOW, RANDOM = int(os.environ.get("SHOW", "3")), int(os.environ.get("RANDOM", "300"))
rnd = random.Random(int(os.environ.get("SEED", "1")))

VALUES = [
    None, True, False, 0, 1, -5, 1.5, 1e10, 2**40, 0.1, "", " ", "x", "1", "-7", "+3", " 12 ", "0x1F", "1.5", "1e3", "true", "TRUE",
    "abc DEF", "  pad  ", "a,b,,c", "a,b,,", "a=1 b=2", "a=1 b=2 c", "äÖß", "<b>hi</b> &amp; <br/>x", "10mb", "1.5kb", "7", "1b", "-1",
    "2026-01-02T03:04:05Z", "2026-01-02", "1767323045", "1767323045123", "1.767323045E9", "192.168.0.1", "::1", "10.0.0.300", [],
    ["a", "B"], [1, 2], [2, 10, 1], [1, "a", None], ["b", "a", "c"], [["x"]], [True, False], [None], ["1", "2"], ["1", "x"], {},
    {"b": 1}, {"b": {"c": "x"}}, {"b": [1, {"c": 2}]}, [{"b": 1}, {"b": "X"}], '{"j":1}', '{"j":1,"j":2}', "[1,2]", "null",
    '"q"', '{"b":{"d":1}}', "{bad", '{"j":1} x', "a%20b+c", "%zz", 'say "hi" \\ there', "line\nbreak", "9999999999", "99999999999999999999",
    "3.5e400", "NaN", "Infinity", "https://user:pw@www.example.org:8080/a/b.txt?q=1&r=%20#frag", "http://example.org", "no url",
    '127.0.0.1 - bob [10/Oct/2000:13:55:36 -0700] "GET /x.gif HTTP/1.0" 200 2326', "k1:v1;k2:v2;;k3", "a='x y' b=\"z\" c=[1] d=(2) e=<3>",
    'a,"b ""c""",d', "a;b;c", '"open', " a , b ", "[a] - b", "a b  c", "INFO", "%{b}", "{{b}}", "$1", "a.b.c", "\u00a0nbsp\u00a0", "ǅ", "İ",
]
FIELDS = ["a", "b", "a.b", "a.0", "a.b.c", "a.0.b", "a.-1", "a.x", "nope", "nope.x", "_ingest.a", "_ingest", "_source", "_source.a", "_source.nope.y",
          "_index", "_id", "_routing", "_version", "_version_type", "_index.x", "_ingest.timestamp", "_ingest.x.y", "a.", ".a", ".", "a..b", " ", "",
          "{{f}}", "{{nope}}", "{{f}}.b", "x.{{f}}", "f", "c.d"]


def docs(field="a", more=None):
    return [{"_source": {field: v, "f": "g", "n": 5, "t": "T", "l": ["p", "q"], "o": {"k": "v"}, **(more or {})}} for v in VALUES]


ODD = [{"_source": s} for s in (
    {}, {"a": 1}, {"a": "x"}, {"a": None}, {"a": {"b": {"c": 1}}}, {"a": {"b": None}}, {"a": [1, 2]}, {"a": [{"b": 3}]}, {"a": ["x"], "g": 1, "f": "a"},
    {"f": "a", "a": {"b": "y"}}, {"f": "", "a": "z"}, {"f": 5, "a": {"b": []}}, {"f": None, "a": []}, {"f": ["a"], "a": "s"}, {"f": {"a": 1}, "a.b": 7},
    {"b": 1, "c": {"d": 2}}, {"c": 5, "a": True}, {"_ingest": 1, "a": 1}, {"": 1, "a": 1}, {"b": "B", "a": "A", "x": {"g": 1}})]
META = [{"_index": "i", "_id": "7", "_routing": "r", "_version": 3, "_version_type": "external", "_source": {"a": "x", "f": "a"}},
        {"_index": "i", "_source": {"a": {"b": "x"}, "f": "_id"}}, {"_id": 5, "_source": {"a": 1}}, {"_if_seq_no": 1, "_if_primary_term": 2, "_source": {"a": 1}}]

CASES = []


def case(name, steps, d, **pipeline):
    CASES.append((name, {"processors": steps if isinstance(steps, list) else [steps], **pipeline}, d))


def each(kind, bodies, **more):
    """A processor on `a` with all values, and on other fields with documents of all shapes."""
    for b in bodies:
        case(f"{kind} {json.dumps(b)}", {kind: {"field": "a", **b}}, docs(**more))


def everywhere(kind, body, names=("field",)):
    for n in names:
        for f in FIELDS:
            case(f"{kind} at {n} {f!r}", {kind: {**body, n: f}}, ODD + META)


M = {"ignore_missing": True}
T = {"target_field": "r"}
for k in ("lowercase", "uppercase", "trim", "bytes", "html_strip", "urldecode"):
    each(k, [{}, M, T, {**M, "target_field": "o.z"}, {"target_field": "l"}])
everywhere("lowercase", {}); everywhere("lowercase", {"field": "a"}, ["target_field"]); everywhere("lowercase", M)
for t in ("integer", "long", "float", "double", "string", "boolean", "ip", "auto", "INTEGER"):
    each("convert", [{"type": t}, {"type": t, **T, **M}])
everywhere("convert", {"type": "string"}); everywhere("convert", {"type": "string", "field": "a"}, ["target_field"])
each("gsub", [{"pattern": p, "replacement": r} for p, r in (("a", "Z"), ("(\\w)(\\w)", "$2$1"), ("\\s+", ""), ("^", "-"), ("x*", "-"), ("[", ""), ("a", "$3"),
                                                           ("(?<n>b)", "${n}!"), ("a", "\\$"), (".", "\\\\"), ("(?i)A", "q"), ("a", "$"), ("\\bB\\b", ""))]
     + [{"pattern": "a", "replacement": "b", **T, **M}])
everywhere("gsub", {"pattern": "x", "replacement": "y"})
each("split", [{"separator": s} for s in (",", "\\s+", "", "x", "[", ";", "b|c", ".", "\\.", "(,)", "(?=b)")] +
     [{"separator": ",", "preserve_trailing": True}, {"separator": ",", **T, **M}])
each("join", [{"separator": "-"}, {"separator": ""}, {"separator": "-", **T}, {"separator": "-", **M}])
each("sort", [{}, {"order": "desc"}, {"order": "DESC"}, {"order": "x"}, T, M])
each("rename", [T, {**T, **M}, {"target_field": "t"}, {"target_field": "t", "override": True}, {"target_field": "o.k"}, {"target_field": "l.0"}, {"target_field": "l.7"},
                {"target_field": "a"}, {"target_field": "a.z"}, {"target_field": "t.z"}])
everywhere("rename", {"target_field": "r"}); everywhere("rename", {"field": "a"}, ["target_field"]); everywhere("rename", {"target_field": "r", **M})
everywhere("rename", {"field": "a", "override": True}, ["target_field"])
each("remove", [{}, M]); everywhere("remove", {}); everywhere("remove", M)
for f in (["a", "b"], ["a", "nope"], [], ["a", "a.b"], ["a.b", "a"], ["{{f}}"], [1], "a,b"):
    for m in ({}, M):
        case(f"remove {f} {m}", {"remove": {"field": f, **m}}, ODD)
for f in ("a", ["a"], ["a.b"], ["b", "a"], [], ["nope"], ["a.b.c", "f"], ["{{f}}"], ["_index"], ["_id", "f"], ["a.0"], ""):
    case(f"remove keep {f}", {"remove": {"keep": f}}, ODD + META)
    case(f"remove keep {f} and field", {"remove": {"keep": f, "field": "a"}}, ODD[:3])
SETS = [1, 1.5, True, None, "", "x", "{{a}}", "{{{a}}}", "{{a.b}}-{{f}}", "{{nope}}", [], ["{{a}}", 1, None], {}, {"k": "{{a}}", "{{f}}": 1, "z": ["{{n}}", {"q": "{{{a}}}"}]},
        "{{_index}} {{_id}} {{_ingest.pipeline}}", "{{a.0}}", "{{l.1}}{{l.size}}", "{{#a}}yes{{/a}}{{^a}}no{{/a}}", "{{#l}}<{{.}}>{{/l}}", "{{#a}}{{b}}{{f}}{{/a}}",
        "{{! note }}{{ a }}", "{{&a}}", "{{#toJson}}a{{/toJson}}", "{{#join}}l{{/join}}", "{{#join delimiter='|'}}l{{/join delimiter='|'}}",
        "{{#url}}{{a}}{{/url}}", "{{", "{{a", "a}}", "{{#a}}", "{{a.b.c}}", "{{_source.a}}", "{{o}}", "{{l}}", "{{{o}}}", "{ {a} }", "{{=<% %>=}}<%a%>", "{{>a}}", "}}{{"]
for v in SETS:
    case(f"set {json.dumps(v)}", {"set": {"field": "r", "value": v}}, docs(more={"b": "B"}))
for v in ("{{a}}", "{{{a}}}", 'x"{{a}}'):
    for t in ("application/json", "text/plain", "application/x-www-form-urlencoded", "text/x", ""):
        case(f"set {v} media_type {t}", {"set": {"field": "r", "value": v, "media_type": t}}, docs())
for b in ({"value": "x", "override": False}, {"value": "{{b}}", "ignore_empty_value": True}, {"value": "", "ignore_empty_value": True}, {"value": None, "ignore_empty_value": True},
          {"value": [], "ignore_empty_value": True}, {"copy_from": "b"}, {"copy_from": "o"}, {"copy_from": "nope"}, {"copy_from": "nope", "ignore_empty_value": True},
          {"copy_from": "l.1"}, {"copy_from": "a"}, {"copy_from": "b", "value": 1}, {}, {"copy_from": "", "value": ""}, {"copy_from": "{{f}}"}, {"value": 1, "override": "x"}, {"value": 1, "override": "false"},
          {"value": 1, "nope": 1}, {"value": 1, "nope": 1, "zap": 2}):
    each("set", [b])
everywhere("set", {"value": "v"}); everywhere("set", {"value": "v", "override": False}); everywhere("set", {"field": "r"}, ["copy_from"])
for f, vs in (("_version", [5, "6", "x", None, 1.5, 2**40, []]), ("_id", ["n", 5, None, "", {}]), ("_index", ["n", 5, None, "", "UP"]), ("_routing", ["n", 5, None, ""]),
              ("_version_type", ["external", "x", None, 1]), ("_ingest.timestamp", ["x", None]), ("_ingest.pipeline", ["x"]), ("_dynamic_templates", [{"a": "b"}, "x"]), ("_if_seq_no", [1, "x"]), ("_type", ["x"])):
    for v in vs:
        case(f"set {f} {v!r}", [{"set": {"field": f, "value": v}}, {"set": {"field": "seen", "value": "{{" + f + "}}"}}], META)
    case(f"remove {f}", {"remove": {"field": f}}, META)
APP = ["x", ["x", "y"], 1, None, [], [1, "{{b}}"], {"k": "{{b}}"}, "{{a}}", "{{{a}}}", [["x"]], "a", ["a", "a"], True]
for v in APP:
    for m in ({}, {"allow_duplicates": False}):
        each("append", [{"value": v, **m}], more={"b": "B"})
everywhere("append", {"value": "v"})
each("json", [{}, T, M, {"add_to_root": True}, {"add_to_root": True, "add_to_root_conflict_strategy": "merge"}, {"add_to_root": True, "target_field": "r"},
              {"allow_duplicate_keys": True}, {"strict_json_parsing": False}, {"add_to_root": True, "add_to_root_conflict_strategy": "x"}, {"strict_json_parsing": False, "add_to_root": True}])
case("json merge", {"json": {"field": "a", "add_to_root": True, "add_to_root_conflict_strategy": "merge"}},
     [{"_source": {"a": json.dumps(x), "o": {"k": 1, "d": {"e": 1}}, "s": 5}} for x in ({"o": {"z": 2}}, {"o": 5}, {"o": {"d": {"f": 1}}}, {"s": {"q": 1}}, {"a": 1}, {"o": {"k": 9}}, {"_id": "5"}, {"_index": "x"})])
DATES = ["2026-01-02T03:04:05.678+02:00", "2026-01-02T03:04:05,678Z", "2026-01-02 03:04:05", "02/Jan/2026:03:04:05 +0100", "Jan 2 2026", "Jan  2 03:04:05", "2 janv. 2026", "2026-01", "2026",
         "1767323045", "1767323045.5", "1767323045678", 1767323045, 1767323045.25, 1767323045678, "4000000052d9f2a5000000", "@4000000052d9f2a500000000", "4000000052d9f2a5", "x", "", None, "2026-02-30", "2026-01-02T25:00:00Z",
         "2026-W05-1", "Fri, 02 Jan 2026 03:04:05 GMT", "20260102", "030405", "12:30", "2026-001", "2 Januar 2026", "Friday 02 January 2026", ["2026-01-02"], {"a": 1}, True, "2026-01-02T03:04:05.123456789Z", "2026-1-2", "26-01-02", "3:04 PM", "2026-01-02 03:04 AM"]
for f in (["ISO8601"], ["UNIX"], ["UNIX_MS"], ["TAI64N"], ["yyyy-MM-dd HH:mm:ss"], ["dd/MMM/yyyy:HH:mm:ss Z"], ["MMM d yyyy", "MMM  d HH:mm:ss"], ["yyyy-MM"], ["yyyy"], ["yyyyMMdd"], ["HHmmss"], ["HH:mm"], ["D"], ["yyyy-DDD"],
          ["EEE, dd MMM yyyy HH:mm:ss 'GMT'"], ["EEEE dd MMMM yyyy"], ["nope", "ISO8601"], ["nope"], [], ["strict_date_optional_time"], ["yyyy-M-d"], ["yy-MM-dd"], ["h:mm a"], ["yyyy-MM-dd hh:mm a"], ["xxxx-'W'ww-e"], ["epoch_second"], ["yyyy-MM-dd'T'HH:mm:ss.SSSXX"], ["basic_date"], "ISO8601"):
    for o in ({}, {"timezone": "Europe/Amsterdam"}, {"timezone": "+05:30", "target_field": "a"}):
        case(f"date {f} {o}", {"date": {"field": "a", "formats": f, **o}}, [{"_source": {"a": v, "z": "Asia/Tokyo"}} for v in DATES])
for o in ({"locale": "de"}, {"locale": "fr", "formats": ["d MMM yyyy"]}, {"locale": "x-y-z"}, {"locale": "{{l}}"}, {"timezone": "{{z}}"}, {"timezone": "nope"}, {"timezone": "EST"}, {"output_format": "yyyy/MM/dd"},
          {"output_format": "epoch_millis"}, {"output_format": "nope"}, {"output_format": "HH:mm:ss XXX", "timezone": "Asia/Tokyo"}, {"output_format": "EEE d MMM yyyy", "locale": "de"}):
    case(f"date {o}", {"date": {"field": "a", "formats": ["ISO8601", "d MMMM yyyy"], **o}}, [{"_source": {"a": v, "z": "Asia/Tokyo", "l": "fr"}} for v in DATES])
for r in ("y", "M", "w", "d", "h", "m", "s", "x", ""):
    case(f"date_index_name {r}", {"date_index_name": {"field": "a", "date_rounding": r, "index_name_prefix": "p-"}}, [{"_source": {"a": v}} for v in DATES])
for o in ({"date_formats": ["UNIX"]}, {"date_formats": ["yyyy-MM-dd", "ISO8601"], "index_name_format": "yyyy-MM"}, {"timezone": "Asia/Tokyo", "date_formats": ["ISO8601"]}, {"index_name_prefix": "{{b}}-"}, {"index_name_prefix": None}, {"date_formats": []}, {"index_name_format": "nope"}):
    case(f"date_index_name {o}", {"date_index_name": {"field": "a", "date_rounding": "d", "index_name_prefix": "p-", **o}}, [{"_source": {"a": v, "b": "q"}} for v in DATES])
each("dissect", [{"pattern": p} for p in ("%{r}", "%{r} %{s}", "%{r},%{s}", "%{r->} %{s}", "%{+r} %{+r}", "%{+r/2},%{+r/1}", "%{*k}=%{&k} %{*j}=%{&j}", "%{?x} %{y}", "%{} %{y}", "", "x", "%{a} %{a}", "%{o.k} %{y}", "%{o.k.z} %{y}",
                                          "%{r->},%{s}", "[%{r}] - %{s}", "%{*k}=%{v}", "%{r}%{s}", "%{r", "%{+r} %{s} %{+r}", "%{_id} %{y}", "%{b} %{c} %{d}")] +
     [{"pattern": "%{+r} %{+r}", "append_separator": "-"}, {"pattern": "%{r}", **M}])
each("grok", [{"patterns": p} for p in (["%{NUMBER:n:int}"], ["%{NUMBER:n:float}"], ["%{WORD:w} %{GREEDYDATA:g}"], ["%{IP:ip}"], ["^%{WORD:w}$", "%{NUMBER:r}"], ["%{COMMONAPACHELOG}"], ["(?<q>[a-z]+)"], ["%{NOPE:x}"], [], ["%{WORD:o.k}"], ["%{WORD:o.k.z}"], ["%{WORD}"], ["%{WORD:}"],
                                        ["("], "x", ["%{INT:a:long}", "x"], ["%{WORD:w:boolean}"], ["%{WORD:x} %{WORD:x}"], ["%{LOGLEVEL:lv}"], ["%{TIMESTAMP_ISO8601:ts}"], ["%{URI:u}"], ["(?:%{WORD:p})?%{SPACE}%{WORD:q}?"], ["%{MY:m}"])] +
     [{"patterns": ["%{MY:m}"], "pattern_definitions": {"MY": "[abc]+"}}, {"patterns": ["%{A:m}"], "pattern_definitions": {"A": "%{B}", "B": "%{A}"}}, {"patterns": ["%{IP:x}", "%{WORD:y}"], "trace_match": True}, {"patterns": ["%{WORD:x}"], "trace_match": True}, {"patterns": ["%{COMMONAPACHELOG}"], "ecs_compatibility": "v1"},
      {"patterns": ["%{WORD:w}"], "ecs_compatibility": "x"}, {"patterns": ["%{WORD:w}"], **M}, {"patterns": ["%{COMBINEDAPACHELOG}"], "ecs_compatibility": "disabled"}])
KV = {"field_split": " ", "value_split": "="}
each("kv", [KV, {**KV, **T}, {**KV, "target_field": "o"}, {**KV, "target_field": "t"}, {**KV, "include_keys": ["a"]}, {**KV, "exclude_keys": ["a"]}, {**KV, "prefix": "p_"}, {**KV, "prefix": "p.", "target_field": "r"}, {**KV, "strip_brackets": True}, {**KV, "trim_key": "a"}, {**KV, "trim_value": "'\"["}, {**KV, "trim_value": "1"},
            {**KV, **M}, {"field_split": ";", "value_split": ":"}, {"field_split": "[ ;]+", "value_split": "[=:]"}, {"field_split": "&", "value_split": "="}, {"field_split": "(", "value_split": "="}, {"field_split": "", "value_split": "="}, {"field_split": " (?=\\w+=)", "value_split": "=", "strip_brackets": True}, {**KV, "include_keys": ["a", "b"], "exclude_keys": ["b"]}, {**KV, "include_keys": []}])
C = {"target_fields": ["r", "s", "u.v"]}
each("csv", [C, {"target_fields": "r"}, {"target_fields": []}, {**C, "separator": ";"}, {**C, "separator": ""}, {**C, "separator": ";;"}, {**C, "quote": "'"}, {**C, "quote": ","}, {**C, "trim": True}, {**C, "empty_value": ""}, {**C, "empty_value": 5}, {**C, **M}, {"target_fields": ["a", "n"]}, {"target_fields": ["t.x"]}, {**C, "separator": " "}, {**C, "separator": "\t", "quote": '"'}])
each("foreach", [{"processor": p} for p in ({"uppercase": {"field": "_ingest._value"}}, {"set": {"field": "_ingest._value", "value": 1}}, {"set": {"field": "_ingest._key", "value": "k_{{_ingest._key}}"}}, {"remove": {"field": "_ingest._value"}}, {"convert": {"field": "_ingest._value", "type": "integer", "ignore_failure": True}},
                                            {"rename": {"field": "_ingest._value.b", "target_field": "_ingest._value.z"}}, {"append": {"field": "r", "value": "{{_ingest._value}}"}}, {"drop": {}}, {"fail": {"message": "m {{_ingest._value}}"}}, {"set": {"field": "_ingest._value.x", "value": 1}}, {"set": {"field": "a", "value": 1}}, {"nope": {}}, {},
                                            {"foreach": {"field": "_ingest._value", "processor": {"append": {"field": "r", "value": "{{_ingest._value}}"}}}}, {"convert": {"field": "_ingest._value", "type": "integer", "on_failure": [{"set": {"field": "_ingest._value", "value": "bad"}}]}}, {"script": {"source": "ctx._ingest._value = 'S'"}}, {"set": {"field": "_ingest._key", "value": 5}})] +
     [{"processor": {"uppercase": {"field": "_ingest._value"}}, **M}, {"processor": {"uppercase": {"field": "_ingest._value"}, "lowercase": {"field": "_ingest._value"}}}, {"processor": []}, {}])
everywhere("foreach", {"processor": {"set": {"field": "_ingest._value", "value": "v"}}})
for m in ("x", "{{a}}", "", None, 5):
    case(f"fail {m!r}", {"fail": {"message": m}}, ODD)
DOTS = [{"_source": s} for s in ({"a.b": 1}, {"a.b": 1, "a": {"c": 2}}, {"a.b": 1, "a": {"b": 2}}, {"a.b": 1, "a": 5}, {"a.b": 1, "a": {"b": [2]}}, {"a.b": [1], "a": {"b": [2]}}, {"a.b.c": 1}, {"a": {"b.c": 1}}, {"a": {"b.c": 1, "b": {"c": 3}}}, {"a": 1}, {}, {"a.b": 1, "x.y": 2, "z": 3},
                                {"a.b": {"c.d": 1}}, {"a..b": 1}, {".a": 1}, {"a.": 1}, {"a.b": None, "a": {"b": None}}, {"a.b": {"x": 1}, "a": {"b": {"y": 1}}}, {"a": [{"b.c": 1}]}, {"a.b": 1, "a": None}, {"a.b": 1, "a.b.c": 2})]
for b in ({"field": "a.b"}, {"field": "a.b.c"}, {"field": "b.c", "path": "a"}, {"field": "*"}, {"field": "*", "path": "a"}, {"field": "a.b", "override": True}, {"field": "a"}, {"field": ".a"}, {"field": "a."}, {"field": "a..b"}, {"field": ""}, {}, {"field": "*", "override": True}, {"field": "x.y"}, {"field": "b.c", "path": "a", "override": True}, {"field": "b.c", "path": "nope"}, {"field": "."}):
    case(f"dot_expander {b}", {"dot_expander": b}, DOTS)
SCRIPTS = ["ctx.r = 1", "ctx.r = ctx.a", "ctx.remove('a')", "ctx.a.b = 1", "ctx._index = 'z'; ctx._id = 'k'", "ctx.r = ctx._index + ctx._id", "ctx['x'] = [1,2,['a':1]]", "ctx.r = ctx.nope.x", "ctx.r = ctx.nope?.x", "ctx._version = 7", "ctx._routing = 'r'", "ctx.r = ctx._ingest.timestamp instanceof ZonedDateTime", "ctx._ingest.k = 1; ctx.r = ctx._ingest.k", "throw new Exception('no')",
           "ctx.r = ctx._source", "ctx.r = ctx.metadata().index", "ctx.r = params.p", "ctx.r = ctx.containsKey('a')", "ctx.r = ctx.size()", "for (k in ctx.keySet()) {ctx.r = k}", "ctx.o.k = null", "ctx.entrySet().removeIf(e -> e.getValue() == null)", "nope", "ctx.r = 'x'; ctx.r += ctx.a", "ctx._id = 5", "ctx.remove('_id')", "ctx.remove('_index')", "ctx._version = 'x'", "ctx.r = ctx._version", "ctx = 5", "ctx.r = new Date()", "ctx.r = 1.0f", "ctx.r = 'a'.toCharArray()", "ctx.clear()"]
for s in SCRIPTS:
    case(f"script {s}", {"script": {"source": s, "params": {"p": 3}}}, docs()[:60] + META)
case("script string", {"script": "ctx.r = 1"}, ODD); case("script empty", {"script": {}}, ODD); case("script id", {"script": {"id": "no_such"}}, ODD); case("script lang", {"script": {"lang": "x", "source": "1"}}, ODD); case("script both", {"script": {"id": "a", "source": "ctx.r=1"}}, ODD)
AGENTS = ["Mozilla/5.0 (Macintosh; Intel Mac OS X 10_9_2) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/33.0.1750.149 Safari/537.36", "curl/8.4.0", "", "x", None, 5, ["curl/8.4.0"], {"a": 1}, "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Mobile/15E148 Safari/604.1",
          "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)", "Mozilla/5.0 (X11; Linux x86_64; rv:120.0) Gecko/20100101 Firefox/120.0", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36 Edg/120.0.0.0"]
for o in ({}, M, T, {"properties": ["name", "os"]}, {"properties": ["x"]}, {"properties": []}, {"extract_device_type": True}, {"regex_file": "no.yml"}):
    case(f"user_agent {o}", {"user_agent": {"field": "a", **o}}, [{"_source": {"a": v}} for v in AGENTS])
OF = "{{_ingest.on_failure_message}}|{{_ingest.on_failure_processor_type}}|{{_ingest.on_failure_processor_tag}}|{{_ingest.on_failure_pipeline}}|{{_ingest.pipeline}}"
S, BAD = {"set": {"field": "e", "value": OF}}, {"convert": {"field": "a", "type": "integer", "tag": "T1", "description": "D"}}
AFTER, WRONG = {"set": {"field": "after", "value": "{{_ingest.on_failure_message}}!"}}, {"fail": {"message": "again {{_ingest.on_failure_message}}", "tag": "W"}}
FD = [{"_source": {"a": v}} for v in ("x", "1", None, [1, "y"])] + [{"_source": {}}]


def own(p, **o):
    (k, b), = p.items()
    return {k: {**b, **o}}


case("no handler", [BAD, AFTER], FD); case("pipeline handler", [BAD, AFTER], FD, on_failure=[S]); case("own handler", [own(BAD, on_failure=[S]), AFTER], FD)
case("own and pipeline handler", [own(BAD, on_failure=[WRONG]), AFTER], FD, on_failure=[S, AFTER]); case("handler fails", [BAD, AFTER], FD, on_failure=[WRONG]); case("handler of handler", [BAD, AFTER], FD, on_failure=[own(WRONG, on_failure=[S]), AFTER])
case("ignored", [own(BAD, ignore_failure=True), AFTER], FD); case("ignored with handler", [own(BAD, ignore_failure=True, on_failure=[S]), AFTER], FD); case("ignored in handler", [BAD, AFTER], FD, on_failure=[own(WRONG, ignore_failure=True), S])
case("drop in handler", [BAD, AFTER], FD, on_failure=[{"drop": {}}, S]); case("drop in own handler", [own(BAD, on_failure=[{"drop": {}}]), AFTER], FD); case("drop", [AFTER, {"drop": {"tag": "d"}}, AFTER], FD); case("drop if", [{"drop": {"if": "ctx.a == 'x'"}}, AFTER], FD)
case("empty handler", [BAD], FD, on_failure=[]); case("empty own handler", [own(BAD, on_failure=[])], FD); case("handler no list", [BAD], FD, on_failure={"set": {}})
for c in ("ctx.a == 'x'", "ctx.n.x == 1", "ctx.a", "ctx.a != null && ctx.a == 1", "true", "false", "nope", "return ctx.containsKey('a')", "ctx.a = 5; return true", "ctx.b?.c == null", "", "ctx._index == '_index'", "params.x", "1"):
    for m in ({}, {"ignore_failure": True}, {"on_failure": [S]}):
        case(f"if {c} {m}", [{"set": {"field": "r", "value": 1, "if": c, "tag": "I", **m}}, AFTER], FD, on_failure=[S])
case("if with params", {"set": {"field": "r", "value": 1, "if": {"source": "ctx.a == params.x", "params": {"x": "x"}}}}, FD); case("if with lang", {"set": {"field": "r", "value": 1, "if": {"source": "true", "lang": "nope"}}}, FD); case("if number", {"set": {"field": "r", "value": 1, "if": 5}}, FD)
for n in ("di_in", "di_fail", "di_drop", "di_cycle", "di_nested", "di_handled", "di_none", "{{a}}", "", "di_foreach", "di_terminate", "di_reroute"):
    for m in ({}, {"ignore_missing_pipeline": True}, {"on_failure": [S]}, {"ignore_failure": True}, {"if": "ctx.a == '1'", "tag": "P"}):
        for h in ([], [S]):
            case(f"pipeline {n} {m} {len(h)}", [{"set": {"field": "keep", "value": 1}}, {"pipeline": {"name": n, **m}}, AFTER], FD, **({"on_failure": h} if h else {}))
STORED = {"di_in": {"processors": [{"set": {"field": "i", "value": "{{_ingest.pipeline}}"}}]}, "di_fail": {"processors": [{"set": {"field": "i", "value": 1}}, BAD, AFTER]}, "di_drop": {"processors": [{"drop": {}}]},
          "di_cycle": {"processors": [{"pipeline": {"name": "di_cycle2"}}]}, "di_cycle2": {"processors": [{"pipeline": {"name": "di_cycle"}}]}, "di_nested": {"processors": [{"pipeline": {"name": "di_fail", "tag": "N"}}, AFTER]}, "di_handled": {"processors": [BAD], "on_failure": [S]},
          "di_foreach": {"processors": [{"foreach": {"field": "a", "processor": {"pipeline": {"name": "di_fail"}}}}]}, "di_terminate": {"processors": [{"terminate": {}}, AFTER]}, "di_reroute": {"processors": [{"reroute": {"dataset": "x"}}, AFTER]}}
case("terminate", [{"terminate": {"tag": "t"}}, AFTER], FD); case("terminate if", [{"terminate": {"if": "ctx.a == 'x'"}}, AFTER], FD); case("terminate with", [{"terminate": {"field": "a"}}, AFTER], FD)
ROUTE = [{"_index": i, "_source": s} for i in ("logs-a-b", "logs-a-b-c", "x", "metrics-a-b") for s in ({}, {"data_stream": {"type": "t", "dataset": "D S", "namespace": "n"}}, {"data_stream.dataset": "q"}, {"service": {"name": "My/Svc-1"}}, {"data_stream": 5}, {"event.dataset": "e"})]
for o in ({}, {"destination": "z"}, {"dataset": "d"}, {"namespace": "n"}, {"type": "t"}, {"dataset": ["{{service.name}}", "fb"], "namespace": "{{nope}}"}, {"destination": "z", "dataset": "d"}, {"dataset": "UP-er*"}, {"dataset": []}, {"type": "{{data_stream.type}}", "dataset": "{{data_stream.dataset}}"}, {"dataset": ["{{nope}}"]}, {"dataset": "a{{b}}"}, {"destination": ""}, {"dataset": "x" * 120}, {"dataset": "a:b"}, {"namespace": "a-b"}):
    case(f"reroute {json.dumps(o)}", [{"reroute": {**o, "tag": "R"}}, AFTER], ROUTE)
IPS = [{"_source": s} for s in ({}, {"source": {"ip": "10.0.0.1", "port": 1234}, "destination": {"ip": "8.8.8.8", "port": 53}, "network": {"transport": "udp"}}, {"source": {"ip": "8.8.4.4", "port": "80"}, "destination": {"ip": "192.168.1.1", "port": "443"}, "network": {"transport": "TCP"}}, {"source": {"ip": "x"}, "destination": {"ip": "1.1.1.1"}}, {"source": {"ip": "::1", "port": 5}, "destination": {"ip": "fe80::1", "port": 6}, "network": {"transport": "tcp"}},
                                {"source": {"ip": "1.2.3.4"}, "destination": {"ip": "1.2.3.5"}, "network": {"transport": "icmp"}, "icmp": {"type": 8, "code": 0}}, {"source": {"ip": "1.2.3.4"}, "destination": {"ip": "1.2.3.5"}, "network": {"iana_number": 1}, "icmp": {"type": 0, "code": 0}}, {"source": {"ip": "1.2.3.4", "port": 99999}, "destination": {"ip": "1.2.3.5", "port": 1}, "network": {"transport": "tcp"}}, {"source": {"ip": "1.2.3.4", "port": 1}, "destination": {"ip": "1.2.3.5", "port": 0}, "network": {"transport": 6}},
                                {"source": {"ip": "1.2.3.4", "port": 1}, "destination": {"ip": "1.2.3.5", "port": 2}, "network": {"transport": "sctp"}}, {"source": {"ip": "1.2.3.4", "port": 1}, "destination": {"ip": "1.2.3.5", "port": 2}, "network": {"transport": "zz"}}, {"source": {"ip": "127.0.0.1"}, "destination": {"ip": "169.254.1.1"}, "nets": ["10.0.0.0/8", "loopback"]}, {"source": {"ip": "2001:db8::1", "port": 1}, "destination": {"ip": "ff02::1", "port": 2}, "network": {"transport": "ipv6-icmp"}, "icmp": {"type": 135, "code": 0}},
                                {"source": {"ip": "1.2.3.4"}, "destination": {"ip": "1.2.3.4"}, "network": {"transport": "gre"}}, {"source": {"ip": "0.0.0.0"}, "destination": {"ip": "224.0.0.1"}, "network": {"transport": "igmp"}}, {"source": {"ip": "1.2.3.4"}, "destination": {"ip": "255.255.255.255"}, "network": {"transport": "tcp"}})]
for o in ({}, M, {"ignore_missing": False}, {"seed": 5}, {"seed": 70000}, T, {"source_ip": "source.ip", "transport": "network.transport"}):
    case(f"community_id {o}", {"community_id": o}, IPS)
for o in ({"internal_networks": ["private"]}, {"internal_networks": ["loopback", "10.0.0.0/8"]}, {}, {"internal_networks_field": "nets"}, {"internal_networks_field": "nets", "internal_networks": ["private"]}, {"internal_networks": ["nope"]}, {"internal_networks": []}, {"internal_networks": ["{{x}}", "8.8.0.0/16"]}, *[{"internal_networks": [n]} for n in ("unicast", "global_unicast", "multicast", "interface_local_multicast", "link_local_unicast", "link_local_multicast", "public", "unspecified", "1.2.3.4")], {"internal_networks": ["private"], "ignore_missing": False}, {"internal_networks": ["private"], **T}):
    case(f"network_direction {o}", {"network_direction": o}, IPS)
for o in ({}, T, {"keep_original": False}, {"remove_if_successful": True}, {**M, "target_field": "o"}, {"target_field": ""}):
    case(f"uri_parts {o}", {"uri_parts": {"field": "a", **o}}, docs() + [{"_source": {"a": v}} for v in ("http://a/b.c/d", "http://a/b.c", "ftp://h", "http://h:80", "//h/p", "/p?q#f", "mailto:a@b", "http://u@h/", "http://h/a b", "http://[::1]:5/x", "http://h/%41.TXT?x=%20", "urn:a:b", "http://h/x.y/", "http://h?", "http://h#", "http://h/a.b.c", "HTTP://H/", "http://ü.de/ä", "http://a_b/c", "http://h/.x")])
FP = [{"_source": s} for s in ({"a": "x"}, {"a": "x", "b": 1}, {"b": 1, "a": "x"}, {"a": 1}, {"a": True}, {"a": 1.5}, {"a": None}, {"a": [1, 2]}, {"a": {"z": 1, "b": "q"}}, {"a": {"b": "q", "z": 1}}, {}, {"a": ""}, {"a": 2**40}, {"a": "x", "c": {"d": [None, {"e": 1}]}}, {"a": []}, {"a": {}})]
for o in ({"fields": ["a"]}, {"fields": ["a", "b"]}, {"fields": ["b", "a"]}, {"fields": ["a"], "salt": "s"}, {"fields": ["a"], "method": "MD5"}, {"fields": ["a"], "method": "SHA-256"}, {"fields": ["a"], "method": "SHA-512"}, {"fields": ["a"], "method": "MurmurHash3"}, {"fields": ["a"], "method": "x"}, {"fields": []}, {}, {"fields": ["a", "c.d"], **M}, {"fields": ["a"], **T}, {"fields": "a"}, {"fields": ["a", "a"]}):
    case(f"fingerprint {o}", {"fingerprint": o}, FP)
for o in ({"shape_type": "geo_shape", "error_distance": 28.0}, {"shape_type": "shape", "error_distance": 0.1}, {"shape_type": "x", "error_distance": 1}, {"error_distance": 1}, {"shape_type": "geo_shape"}):
    case(f"circle {o}", {"circle": {"field": "a", **o}}, [{"_source": {"a": v}} for v in ("CIRCLE (30 10 40)", {"type": "circle", "radius": "40m", "coordinates": [30, 10]}, {"type": "Circle", "radius": 5, "coordinates": [1, 1]}, "POINT (1 2)", None, 5, "x", {"type": "point", "coordinates": [1, 2]})] + [{"_source": {}}])
for o in ({"tile_type": "geohash"}, {"tile_type": "geotile"}, {"tile_type": "geohex"}, {"tile_type": "x"}, {}, {"tile_type": "geohash", "target_format": "wkt"}, {"tile_type": "geotile", "parent_field": "p", "children_field": "c", "non_children_field": "nc", "precision_field": "pr"}, {"tile_type": "geohash", "parent_field": "p", "children_field": "c", "precision_field": "pr", **T}):
    case(f"geo_grid {o}", {"geo_grid": {"field": "a", **o}}, [{"_source": {"a": v}} for v in ("u33d", "7/65/42", "811fbffffffffff", "u", "", None, 5, "0/0/0", "3/9/9", "x!", "u33dbc")] + [{"_source": {}}])
for o in ({"patterns": ["%{IP:ip}"]}, {"patterns": ["%{EMAILADDRESS:mail}", "%{NUMBER:n}"]}, {"patterns": []}, {}, {"patterns": ["%{IP}"]}, {"patterns": ["%{NOPE:x}"]}, {"patterns": ["%{SSN:SSN}"], "pattern_definitions": {"SSN": "\\d{3}-\\d{2}"}}, {"patterns": ["%{IP:ip}"], "prefix": "*", "suffix": "*"}, {"patterns": ["%{IP:ip}"], "trace_redact": True}, {"patterns": ["%{IP:ip}"], "skip_if_unlicensed": True}):
    case(f"redact {o}", {"redact": {"field": "a", **o}}, docs() + [{"_source": {"a": v}} for v in ("from 10.0.0.1 to 10.0.0.2 by a@b.org", "123-45 x 678-90", "nothing")] + [{"_source": {}}])
for o in ({}, T, M, {"target_field": "o"}, {"target_field": ""}):
    case(f"registered_domain {o}", {"registered_domain": {"field": "a", **o}}, [{"_source": {"a": v, "o": {"k": 1}}} for v in ("www.example.ac.uk", "example.org", "com", "a.b.c.co.jp", "localhost", "", None, 5, "WWW.Example.COM", "x.github.io", "1.2.3.4", "a..b", "foo.bar.unknowntld", "city.kobe.jp", "a.b.kobe.jp", "ü.de", "x.org.")] + [{"_source": {}}])
case("set_security_user", {"set_security_user": {"field": "u"}}, ODD[:3])
# What is no pipeline.
P1 = {"set": {"field": "a", "value": 1}}
for n, p in {"no processors": {}, "processors no list": {"processors": {}}, "processor no object": {"processors": ["x"]}, "two in one": {"processors": [{**P1, "lowercase": {"field": "f"}}]}, "body no object": {"processors": [{"set": 5}]}, "body list": {"processors": [{"set": []}]}, "nope": {"processors": [{"nope": {}}]}, "nope if": {"processors": [{"nope": {"if": "x"}}]},
             "unknown key": {"processors": [P1], "x": 1}, "unknown keys": {"processors": [P1], "x": 1, "y": 2}, "version text": {"processors": [P1], "version": "x"}, "version number text": {"processors": [P1], "version": "5"}, "version float": {"processors": [P1], "version": 1.5}, "description number": {"processors": [P1], "description": 5}, "_meta": {"processors": [P1], "_meta": {"a": 1}}, "_meta text": {"processors": [P1], "_meta": "x"},
             "deprecated": {"processors": [P1], "deprecated": True}, "deprecated text": {"processors": [P1], "deprecated": "x"}, "tag number": {"processors": [own(P1, tag=5)]}, "tag list": {"processors": [own(P1, tag=[])]}, "description number of processor": {"processors": [own(P1, description=5)]}, "ignore_failure text": {"processors": [own(P1, ignore_failure="x")]}, "ignore_failure true text": {"processors": [own(P1, ignore_failure="true")]}, "ignore_failure number": {"processors": [own(P1, ignore_failure=1)]},
             "on_failure no list": {"processors": [own(P1, on_failure={})]}, "on_failure bad": {"processors": [own(P1, on_failure=[{"nope": {}}])]}, "two bad": {"processors": [{"set": {}}, {"nope": {}}, {"lowercase": {}}]}, "nulls": {"processors": [{"set": {"field": None, "value": 1}}]}, "field number": {"processors": [{"set": {"field": 5, "value": 1}}]}, "field list": {"processors": [{"lowercase": {"field": ["a"]}}]}, "ignore_missing text": {"processors": [{"lowercase": {"field": "a", "ignore_missing": "x"}}]},
             "null processor": {"processors": [None]}, "null body": {"processors": [{"set": None}]}, "empty": {"processors": []}, "null on_failure": {"processors": [P1], "on_failure": None}, "number for text": {"processors": [{"gsub": {"field": "a", "pattern": 1, "replacement": 2}}]}, "missing 1": {"processors": [{"gsub": {"field": "a"}}]}, "missing 2": {"processors": [{"convert": {"field": "a"}}]}, "missing 3": {"processors": [{"split": {"field": "a"}}]}, "missing 4": {"processors": [{"rename": {"field": "a"}}]},
             "missing 5": {"processors": [{"date": {"field": "a"}}]}, "missing 6": {"processors": [{"grok": {"field": "a"}}]}, "missing 7": {"processors": [{"dissect": {"field": "a"}}]}, "missing 8": {"processors": [{"kv": {"field": "a"}}]}, "missing 9": {"processors": [{"csv": {"field": "a"}}]}, "missing 10": {"processors": [{"append": {"field": "a"}}]}, "missing 11": {"processors": [{"pipeline": {}}]}, "missing 12": {"processors": [{"fail": {}}]}, "missing 13": {"processors": [{"join": {"field": "a"}}]}, "convert type": {"processors": [{"convert": {"field": "a", "type": "x"}}]},
             "strings no list": {"processors": [{"kv": {"field": "a", **KV, "include_keys": "a"}}]}, "drop with": {"processors": [{"drop": {"x": 1}}]}, "geoip missing": {"processors": [{"geoip": {}}]}}.items():
    CASES.append((f"wrong: {n}", p, ODD[:4]))
BLOCKS = [own(p, **o) for p in (BAD, WRONG, S, AFTER, {"lowercase": {"field": "a"}}, {"split": {"field": "a", "separator": ","}}, {"append": {"field": "l", "value": "{{a}}"}}, {"rename": {"field": "a", "target_field": "b"}}, {"rename": {"field": "b", "target_field": "a"}}, {"remove": {"field": "b"}}, {"set": {"field": "b", "copy_from": "a"}}, {"set": {"field": "o.p", "value": "{{a}}"}},
                               {"drop": {"if": "ctx.a == 'x'"}}, {"foreach": {"field": "a", "processor": {"uppercase": {"field": "_ingest._value"}}}}, {"pipeline": {"name": "di_fail"}}, {"pipeline": {"name": "di_handled"}}, {"pipeline": {"name": "di_nested"}}, {"json": {"field": "a", "target_field": "j"}}, {"trim": {"field": "a", "ignore_missing": True}}, {"script": {"source": "ctx.s = ctx.a.length()"}}, {"terminate": {"if": "ctx.b == null"}}, {"dot_expander": {"field": "a.b"}})
          for o in ({}, {}, {"tag": "g"}, {"ignore_failure": True}, {"on_failure": [S]}, {"on_failure": [WRONG, S]}, {"on_failure": [{"set": {"field": "a", "value": "fixed"}}]}, {"if": "ctx.a instanceof String"})]
for i in range(RANDOM):
    steps = [rnd.choice(BLOCKS) for _ in range(rnd.randint(1, 5))]
    CASES.append((f"random {i}", {"processors": steps, **({"on_failure": [rnd.choice(BLOCKS) for _ in range(rnd.randint(1, 2))]} if rnd.random() < .5 else {})}, rnd.sample(docs(), 12)))

TIME = re.compile(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3,}Z")
NOW = time.strftime("%Y-%m-%dT", time.gmtime())
# Errors of which only the kind is compared: their texts come from Java, or from libraries that only Java has.
TEXTS = ("x_content_parse_exception", "pattern_syntax_exception", "json_parse_exception")
# Mistakes in patterns and in JSON, where they became part of other texts.
JAVA = [
    (re.compile(r"Error running com\.github\.mustachejava\S*"), "MUSTACHE"),
    (re.compile(r" \(java\.\S+ and java\.\S+ are in module java\.base of loader 'bootstrap'\)"), ""),
    (re.compile(r"Invalid regex pattern\. .*", re.S), "Invalid regex pattern."),
    (re.compile(r"java\.util\.regex\.PatternSyntaxException: .*", re.S), "PATTERN"),
    (re.compile(r"(Unexpected character|Unrecognized token|Unexpected end-of-input|Unexpected close marker|Illegal character|Illegal unquoted|expected value|trailing characters|EOF while|key must be|expected ident|invalid number|control character|expected `).*?(?=\||$|!)", re.S), "JSON"),
]


def clean(v, key="", kind=None):
    """Without what is about Java, and without the time of the request."""
    if isinstance(v, dict):
        kind = v.get("type") if "reason" in v else None
        v = {k: clean(x, k, kind) for k, x in v.items() if k not in ("root_cause", "suppressed", "stack_trace", "script_stack", "position")}
        if isinstance(v.get("caused_by"), dict):
            v.pop("caused_by")
        return v
    if isinstance(v, list):
        return [clean(x) for x in v]
    if not isinstance(v, str):
        return v
    if key == "reason" and kind in TEXTS:
        return "TEXT"
    for r, to in JAVA:
        v = r.sub(to, v)
    return TIME.sub(lambda m: "TIME" if m[0].startswith(NOW) else m[0], v)


def delta(a, b, at=""):
    """Only what is different."""
    if isinstance(a, dict) and isinstance(b, dict):
        return [x for k in sorted({*a, *b}) for x in delta(a.get(k, "-"), b.get(k, "-"), f"{at}.{k}")]
    if isinstance(a, list) and isinstance(b, list) and len(a) == len(b):
        return [x for i, (y, z) in enumerate(zip(a, b)) for x in delta(y, z, f"{at}.{i}")]
    return [] if a == b and type(a) is type(b) else [f"   {at[1:]}\n      E {json.dumps(a, ensure_ascii=False)[:300]}\n      P {json.dumps(b, ensure_ascii=False)[:300]}"]


def norm(v):
    return json.dumps(clean(v), sort_keys=True, ensure_ascii=False)


def run(c):
    name, p, d = c
    out = []
    for v in ("", "?verbose=true"):
        b = {"pipeline": p, "docs": d}
        (sa, a), (sb, b) = [call(u, "POST", f"/_ingest/pipeline/_simulate{v}", b) for u in (es, pudu)]
        if sa == 200 == sb and len(a["docs"]) == len(b["docs"]):
            out += [(name, v, json.dumps(x), norm(y), norm(z)) for x, y, z in zip(d, a["docs"], b["docs"])]
        else:
            out.append((name, v, "", norm(a) if sa != 200 else "200", norm(b) if sb != 200 else "200"))
    return out


for n, p in STORED.items():
    for u in (es, pudu):
        s, a = call(u, "PUT", f"/_ingest/pipeline/{n}", p)
        if s != 200:
            print("not stored in", "Elasticsearch" if u == es else "Pudu", n, json.dumps(a)[:200])
todo = [c for c in CASES if ONLY in c[0]]
n, bad, seen = 0, Counter(), defaultdict(int)
with ThreadPoolExecutor(4) as pool:
    for l in pool.map(run, todo):
        for name, v, doc, a, b in l:
            n += 1
            if a == b:
                continue
            kind = name.split(" ")[0]
            bad[kind] += 1
            seen[name] += 1
            if seen[name] <= (SHOW if not v or os.environ.get("VERBOSE") else 0) and bad[kind] <= 40 * SHOW:
                print(f"DIFFERENT {name}{v} of {doc[:200]}")
                print("\n".join(delta(json.loads(a), json.loads(b))[:4]))
print(f"{n} documents in {len(todo)} pipelines compared, {sum(bad.values())} different {dict(bad)}")
sys.exit(bool(bad))
