#!/usr/bin/env python3
"""Writes synthetic web access logs, either as Apache lines or as a bulk request body.

    gen.py apache 100000 > access.log
    gen.py bulk 1000000 > bulk.ndjson      (documents only, one per line)
"""
import datetime
import json
import random
import sys

kind, count = sys.argv[1], int(sys.argv[2])
rnd = random.Random(7)
end = float(sys.argv[3]) if len(sys.argv) > 3 else 1735689600.0
span = 86400.0

ips = [".".join(str(rnd.randint(1, 254)) for _ in range(4)) for _ in range(5000)]
paths = ["/", "/login", "/api/v1/users", "/api/v1/orders", "/api/v1/search", "/static/app.js", "/static/style.css"]
paths += [f"/products/{rnd.randint(1, 9999)}" for _ in range(3000)]
agents = [
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/%d.0.0.0 Safari/537.36" % v
    for v in range(90, 130)
] + ["curl/8.5.0", "Mozilla/5.0 (iPhone; CPU iPhone OS 17_2 like Mac OS X) AppleWebKit/605.1.15 Mobile/15E148"]
status = [200] * 80 + [304] * 6 + [404] * 7 + [301] * 3 + [500] * 2 + [503, 401]
words = "connection timeout refused upstream retry user session expired cache miss database query slow token invalid worker started finished request queue full disk memory pool exhausted".split()
hosts = [f"web-{i}" for i in range(1, 9)]
out = sys.stdout

for i in range(count):
    t = end - span + span * i / count + rnd.random()
    d = datetime.datetime.fromtimestamp(t, datetime.timezone.utc)
    ip = ips[min(int(rnd.expovariate(1 / 600)), 4999)]
    st, path, agent = rnd.choice(status), rnd.choice(paths[:7]) if rnd.random() < 0.6 else rnd.choice(paths), rnd.choice(agents)
    verb, size = rnd.choice(("GET", "GET", "GET", "GET", "POST")), int(rnd.lognormvariate(8, 1.5))
    if kind == "apache":
        out.write(f'{ip} - - [{d.strftime("%d/%b/%Y:%H:%M:%S +0000")}] "{verb} {path} HTTP/1.1" {st} {size} "-" "{agent}"\n')
        continue
    out.write(json.dumps({
        "@timestamp": d.strftime("%Y-%m-%dT%H:%M:%S.") + f"{d.microsecond // 1000:03d}Z",
        "message": f"{verb} {path} " + " ".join(rnd.choices(words, k=rnd.randint(4, 12))) + f" id={rnd.randint(0, 10**9)}",
        "level": "error" if st >= 500 else "warn" if st >= 400 else "info",
        "host": {"name": rnd.choice(hosts)},
        "client": {"ip": ip},
        "http": {"method": verb, "status": st, "bytes": size, "path": path},
        "duration_ms": round(rnd.lognormvariate(3, 1), 2),
        "user_agent": agent,
    }, separators=(",", ":")) + "\n")
