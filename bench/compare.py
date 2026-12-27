"""What `diff.py` and `diff_types.py` share: asking both servers and comparing the answers."""
import json
import time
import urllib.error
import urllib.request


def call(base, method, path, body=None, tries=20):
    data = body if isinstance(body, (bytes, type(None))) else json.dumps(body).encode()
    r = urllib.request.Request(base + path, data, {"Content-Type": "application/json"}, method=method)
    try:
        with urllib.request.urlopen(r, timeout=60) as f:
            t = f.read()
            return f.status, json.loads(t) if t else None
    except urllib.error.HTTPError as e:
        t = e.read()
        if e.code == 429 and b"[parent] Data too large" in t and tries:
            # Elasticsearch has no memory left for the moment, which says nothing about the request.
            time.sleep(1)
            return call(base, method, path, body, tries - 1)
        return e.code, json.loads(t or b"null")


def close(a, b, tol, path=""):
    """The first difference, or None."""
    if isinstance(a, dict) and isinstance(b, dict):
        for k in sorted(a.keys() | b.keys()):
            if k not in a or k not in b:
                return f"{path}.{k}: only in {'Pudu' if k in b else 'Elasticsearch'}: {json.dumps(b.get(k, a.get(k)))[:100]}"
            if d := close(a[k], b[k], tol, f"{path}.{k}"):
                return d
        return None
    if isinstance(a, list) and isinstance(b, list):
        if len(a) != len(b):
            return f"{path}: {len(a)} and {len(b)} entries"
        return next((d for i, (x, y) in enumerate(zip(a, b)) if (d := close(x, y, tol, f"{path}[{i}]"))), None)
    if isinstance(a, (int, float)) and isinstance(b, (int, float)) and not isinstance(a, bool):
        return None if abs(a - b) <= tol * max(abs(a), abs(b), 1e-9) else f"{path}: {a} and {b}"
    return None if a == b else f"{path}: {a!r} and {b!r}"


def sort_key(v):
    """Elasticsearch shows a missing number as the smallest or largest one, Pudu as null."""
    return [None if x in ("Infinity", "-Infinity") or isinstance(x, int) and abs(x) > 1 << 62 else x for x in v]


class Compare:
    def __init__(self, es, pudu):
        self.es, self.pudu, self.n, self.bad = es, pudu, 0, 0

    def both(self, method, path, body=None):
        return [call(b, method, path, body) for b in (self.es, self.pudu)]

    def __call__(self, name, path, body, pick, tol=1e-9, method="POST"):
        self.n += 1
        (sa, a), (sb, b) = self.both(method, path, body)
        d = f"status {sa} and {sb}: {json.dumps(b if sb != 200 else a)[:300]}" if sa != sb else None
        if not d and sa == 200:
            d = close(pick(a), pick(b), tol)
        if d:
            self.fail(f"{name}: {d[:320]}")

    def fail(self, m):
        self.bad += 1
        print(f"DIFFERENT {m}")

    def done(self):
        print(f"{self.n} requests compared, {self.bad} different")
        return self.bad > 0
