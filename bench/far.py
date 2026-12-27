#!/usr/bin/env python3
"""Stands between a comparison and Pudu, so that searches go through another cluster.

    far.py 19440 http://127.0.0.1:9200 http://127.0.0.1:9201 [some]

Whatever is written goes to the second server. Searches go to the first one, and mean the indices of the second one,
which it has to know as `r1` (docs/REMOTE.md). The other scripts can then compare a server with itself:

    diff_options.py http://127.0.0.1:9200 http://127.0.0.1:19440

With `some`, only every second index of a list is meant there, and the others are those of the first server.
"""
import http.client
import json
import re
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlsplit

PORT, NEAR, FAR = int(sys.argv[1]), urlsplit(sys.argv[2]).netloc, urlsplit(sys.argv[3]).netloc
SOME = "some" in sys.argv[4:]
SEARCH = re.compile(r"/([^/_?][^/?]*)/(_search|_count|_field_caps|_terms_enum|_async_search|_pit|_msearch)(\?.*)?$")
FROM = re.compile(r"(\s*FROM\s)([^|]*?)(\s+METADATA\b[^|]*|\s*\||\s*$)", re.I | re.S)


def far(names):
    l = names.replace("%2C", ",").split(",")
    here = lambda i, n: n.startswith("-") or SOME and len(l) > 1 and i % 2 == 0
    return ",".join(n if here(i, n) else "r1:" + n for i, n in enumerate(l))


def esql(q):
    one = lambda n: re.sub(r'^(\s*"?-?)(\S)', r"\1r1:\2", n)
    return FROM.sub(lambda m: m[1] + ",".join(map(one, m[2].split(","))) + m[3], q, count=1) if FROM.match(q) else q


def sql(q):
    there = lambda m: m[1] + '"' + ",".join("r1:" + n for n in m[2].split(",")) + '"'
    return re.sub(r'(\b(?:FROM|JOIN|DESCRIBE)\s+)"?([a-z][\w*,.-]*)"?', there, q)


def heads(b):
    """The lines of `_msearch` that say where to search."""
    l = b.split(b"\n")
    for i in range(0, len(l), 2):
        l[i] = re.sub(rb'("index": ?")([^"]*)"', lambda m: m[1] + far(m[2].decode()).encode() + b'"', l[i])
    return b"\n".join(l)


class Between(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def change(self, path, b):
        """Where a request goes, and what it says there."""
        m = SEARCH.match(path)
        if m and self.command != "DELETE":
            path = f"/{far(m[1])}/{m[2]}{m[3] or ''}"
            return NEAR, path, heads(b) if m[2] == "_msearch" else b
        if path.startswith("/_msearch"):
            return NEAR, path, heads(b)
        if path.startswith(("/_query", "/_sql")):
            v = json.loads(b or b"{}")
            if isinstance(v.get("query"), str):
                v["query"] = (esql if path.startswith("/_query") else sql)(v["query"])
            return NEAR, path, json.dumps(v).encode()
        return NEAR if path.startswith(("/_search", "/_pit", "/_async_search")) else FAR, path, b

    def go(self):
        b = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        to, path, b = self.change(self.path, b)
        c = http.client.HTTPConnection(to, timeout=60)
        c.request(self.command, path, b, {"Content-Type": self.headers.get("Content-Type") or "application/json"})
        r = c.getresponse()
        d = r.read()
        clean = lambda s: re.sub(rb"\br1:", b"", s) if to == NEAR else s
        self.send_response(r.status)
        for k, v in r.getheaders():
            if k.lower() in ("content-type", "warning", "x-elastic-product"):
                self.send_header(k, clean(v.encode()).decode())
        d = clean(d)
        self.send_header("Content-Length", str(len(d)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(d)

    do_GET = do_POST = do_PUT = do_DELETE = do_HEAD = go


ThreadingHTTPServer.daemon_threads = True
ThreadingHTTPServer.request_queue_size = 100
ThreadingHTTPServer(("127.0.0.1", PORT), Between).serve_forever()
