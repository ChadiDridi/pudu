#!/usr/bin/env python3
"""Compares what Pudu and Elasticsearch make of names with dates in them, like `<logs-{now/d}-000001>`.

    python3 bench/diff_names.py http://127.0.0.1:9200 http://127.0.0.1:9201 [SEED [HOW MANY]]

It creates indices, aliases and templates that begin with `dnm`, and deletes those that are there.
"""
import json
import random
import sys
import urllib.error
import urllib.parse
import urllib.request
from concurrent.futures import ThreadPoolExecutor

ES, PUDU = sys.argv[1:3]
SEED, MANY = [int(x) for x in sys.argv[3:5]] + [1, 400][len(sys.argv[3:5]):]
R = random.Random(SEED)


def send(u, m, path, body=None):
    data = body.encode() if isinstance(body, str) else None if body is None else json.dumps(body).encode()
    q = urllib.request.Request(u + path, data, {"content-type": "application/json"}, method=m)
    try:
        with urllib.request.urlopen(q, timeout=60) as r:
            status, text = r.status, r.read().decode()
    except urllib.error.HTTPError as e:
        status, text = e.code, e.read().decode()
    try:
        return status, json.loads(text)
    except ValueError:
        return status, text


def esc(s):
    return urllib.parse.quote(s, safe=",*-")


# What is never the same, or is known to be different.
KNOWN = [
    ("zone_rules_exception", "a wrong time zone is a wrong request, and no mistake of the server"),
    ("Cross-cluster calls", "the name that is left out has a colon"),
    ("Unknown pattern letter", "another letter is the first that is wrong"),
    ("date_time_exception", "a wrong time zone is a wrong request, and no mistake of the server"),
]


def plain(r):
    """An answer without what is different each time."""
    st, v = r
    if isinstance(v, dict) and isinstance(v.get("error"), dict):
        e = v["error"]
        why = e["reason"] or ""
        # The ids of indices, and the order in which characters are told.
        if "already exists" in why:
            why = why.split("/")[0]
        if "must not contain the following characters" in why:
            why = why.split(" characters")[0]
        return st, e["type"], why
    if isinstance(v, dict):
        v = {k: x for k, x in v.items() if k not in ("took", "_shards", "lazy")}
    return st, v


def both(m, path, body=None, pick=lambda v: v):
    with ThreadPoolExecutor(2) as pool:
        a, b = pool.map(lambda u: plain(send(u, m, path, body)), (ES, PUDU))
    return [(x[0], pick(x[1])) if len(x) == 2 and x[0] < 300 else x for x in (a, b)]


count = bad = known = 0


def check(m, path, body=None, pick=lambda v: v):
    global count, bad, known
    count += 1
    a, b = both(m, path, body, pick)
    if a != b:
        why = next((w for t, w in KNOWN if t in str(a)), None) if b[0] >= 400 else None
        # Of one document, and so are mistakes of the server about time zones, see above.
        if path.startswith("/_bulk") and a[0] in (400, 500) and b[0] == 200 and ", 400, " in str(b):
            why = "the others in the request are written"
        if "Cross-cluster calls" in str(a) and b[0] == 200:
            why = "a name that is made of a date with a colon is not that of another cluster"
        if "must not contain" in str(a) and "must not contain" in str(b):
            why = "another character is the first that is wrong"
        if why:
            known += 1
            return a, b
        bad += 1
        print(m, urllib.parse.unquote(path), json.dumps(body)[:200] if body else "", f"\n    ES   {a}\n    Pudu {b}")
    return a, b


def clean():
    for u in (ES, PUDU):
        send(u, "DELETE", "/_index_template/dnm*")
        for x in send(u, "GET", "/_cat/indices/dnm*?format=json&expand_wildcards=all&h=index")[1]:
            send(u, "DELETE", "/" + esc(x["index"]))


MATHS = ["now", "now/d", "now/M", "now/y", "now/h", "now-1d/d", "now+1M/M", "now-3d", "now/w", "now-1y", "now/d+6h", "now+36h/d"]
ODD = ["", "nope", "now/", "now/x", "now-", "now/2d", "now d", "NOW", "2024-02-03||/M", "2024.02.03||/M", "2024.02.03", "now/d||", "1700000000000", "now+1", "now++1d", "||/d", "now1d", "/d", "now/dd"]
FORMATS = ["yyyy.MM.dd", "yyyy-MM-dd", "yyyy.MM", "yyyy", "uuuu.MM.dd", "dd.MM.yy", "yyyy.DDD", "yyyyMMdd", "yyyy.MM.dd.HH", "YYYY.ww", "xxxx", "MMM", "EEE", "yyyy.'q'M", "epoch_second", "basic_date", "strict_year_month", "e", "yyyy'-w'ww", "HH'h'", "hh.a", "kk", "SSS"]
BAD = ["", "b", "yyyy.'x", "yyyy{x}", "yyyy/MM", "yyyy MM", "yyyy:MM", "nope", "''", "yyyy||MM", "#", "[yyyy"]
ZONES = ["+01:00", "-12:00", "+14:00", "UTC", "Z", "Asia/Tokyo", "America/New_York", "Europe/Berlin", "GMT", "+0530"]
NOZONES = ["", "x", "Nowhere/X", "+25:00", " UTC"]


def one():
    """Something in braces."""
    math = R.choice(MATHS if R.random() < .8 else ODD)
    if R.random() < .4:
        return "{" + math + "}"
    f = R.choice(FORMATS if R.random() < .85 else BAD)
    if f in ("epoch_second", "SSS", "HH'h'", "hh.a", "kk", "yyyy.MM.dd.HH") and "/" not in math:
        # Nobody is asked twice in the same moment.
        math = "now/d"
    if R.random() < .35:
        f += "|" + R.choice(ZONES if R.random() < .85 else NOZONES)
    return "{" + math + "{" + f + "}}"


def name():
    s = "dnm"
    for _ in range(R.choice([1, 1, 1, 2, 2, 3])):
        s += R.choice(["-", "-", "-a-", ".", "", "-b", "\\{", "\\}", "\\\\", "ö"] if R.random() < .3 else ["-"])
        s += one() if R.random() < .85 else R.choice(["x", "1", "000001"])
    if R.random() < .4:
        s += "-" + R.choice(["1", "000001", "9", "000099", "x", "", "1a", "0"])
    s = "<" + s + ">"
    if R.random() < .1:
        i = R.randrange(len(s))
        s = R.choice([s[:i] + s[i + 1:], s[:i] + R.choice("{}\\|>") + s[i:]])
    return s


clean()
provided = lambda v: {k: x["settings"].get("index.provided_name") for k, x in sorted(v.items())} if isinstance(v, dict) else v
SHOW = "/_settings?flat_settings=true"
for n in range(MANY):
    x = name()
    a, b = check("PUT", "/" + esc(x))
    if a[0] == 200:
        i = a[1]["index"]
        check("GET", "/" + esc(i) + SHOW, pick=provided)
        check("GET", "/" + esc(x) + SHOW, pick=provided)
        if n % 4 == 0:
            # Rolled over twice, each time to the next one of today.
            for u in (ES, PUDU):
                send(u, "PUT", f"/{esc(i)}/_alias/dnmw", {"is_write_index": True})
            y = "/" + esc(name()) if R.random() < .3 else ""
            check("POST", "/dnmw/_rollover" + y + "?dry_run=true")
            r, _ = check("POST", "/dnmw/_rollover" + y)
            check("POST", "/dnmw/_rollover")
            check("GET", "/_alias/dnmw")
            check("GET", "/dnmw" + SHOW, pick=provided)
            clean()
        else:
            check("DELETE", "/" + esc(x))
    elif b[0] == 200:
        send(PUDU, "DELETE", "/" + esc(x))
    if n % 5 == 0:
        y = name()
        check("PUT", "/dnm-one", {"aliases": {y: {}}})
        check("GET", "/_alias/dnm*")
        check("PUT", f"/dnm-two/_doc/1?refresh=true", {})
        check("PUT", "/dnm-two/_alias/" + esc(x))
        check("POST", "/_aliases", {"actions": [{"add": {"index": "dnm-two", "alias": y}}]})
        check("GET", "/_alias/dnm*")
        check("POST", "/_aliases", {"actions": [{"remove": {"index": "dnm-two", "alias": y}}]})
        check("GET", "/" + esc(y) + "/_count", pick=lambda v: v.get("count"))
        check("GET", "/dnm*,-" + esc(y) + "/_count", pick=lambda v: v.get("count"))
        check("POST", "/_bulk?refresh=true", json.dumps({"index": {"_index": x, "_id": "1"}}) + "\n{}\n", pick=lambda v: [(d["index"].get("_index"), d["index"]["status"], (d["index"].get("error") or {}).get("type")) for d in v["items"]])
        check("GET", "/dnm*" + SHOW, pick=provided)
        clean()
print(f"{count} requests, {bad} different, {known} known")
sys.exit(bad > 0)
