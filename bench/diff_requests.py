"""Sends the requests in bench/requests to a real Elasticsearch and to Pudu, and shows where the answers differ.

usage: diff_requests.py ELASTICSEARCH PUDU [FILE ...]

A line is a method, a path and a body, in which `\\n` ends a line of `_bulk` or `_msearch`. Those with a `!` in front only
prepare something. Texts of errors are compared too, and many of them have other words in Pudu.
"""
import json
import pathlib
import re
import sys
import urllib.error
import urllib.request

# What is never the same: names of nodes and shards, times, ids, and positions in requests and scripts.
DROP = {
    "index", "shard", "took", "node", "_node", "lang", "position", "script_stack", "script", "_scroll_id", "pit_id", "caused_by",
    "root_cause", "stack_trace", "num_reduce_phases", "grouped", "failed_shards", "phase", "line", "col", "uuid", "index_uuid",
    "start_time_in_millis", "expiration_time_in_millis", "completion_time_in_millis", "number", "build_flavor", "id", "_ingest",
}


def ask(base, method, path, body):
    lines = "_bulk" in path or "_msearch" in path
    head = {"Content-Type": "application/x-ndjson" if lines else "application/json"}
    r = urllib.request.Request(f"{base}/{path}", body.encode() if body else None, head, method=method)
    try:
        with urllib.request.urlopen(r, timeout=40) as f:
            status, text = f.status, f.read()
    except urllib.error.HTTPError as e:
        status, text = e.code, e.read()
    except OSError as e:
        return 0, {"broken": type(e).__name__}
    try:
        return status, json.loads(text)
    except ValueError:
        return status, text.decode()


def ties(hits):
    """Which of those with the same score or sort values comes first is up to the segments."""
    if not isinstance(hits, list) or not all(isinstance(h, dict) for h in hits):
        return hits
    out = []
    for h in hits:
        k = json.dumps(h.get("sort") or round(h.get("_score") or 0, 4))
        if out and out[-1][0] == k:
            out[-1][1].append(h)
        else:
            out.append((k, [h]))
    return [h for _, g in out for h in sorted(g, key=lambda h: str(h.get("_id")))]


def clean(v):
    if isinstance(v, dict) and v.get("type") == "search_phase_execution_exception":
        # What the shards say is what counts.
        e = (v.get("failed_shards") or [{}])[0].get("reason") or v
        return {"type": e.get("type"), "reason": e.get("reason")}
    if isinstance(v, dict):
        return {k: clean(ties(x) if k == "hits" else x) for k, x in v.items() if k not in DROP}
    if isinstance(v, list):
        return [clean(x) for x in v]
    if isinstance(v, float):
        return round(v, 4)
    if isinstance(v, str) and (v[:1] == "[" or "in document" in v):
        v = re.sub(r"^\[\d+:\d+\] ", "", v)
        return re.sub(r" in document with id .[^.]*\. | \. ?", " ", v)
    return v


def diff(a, b, path=""):
    if isinstance(a, dict) and isinstance(b, dict):
        for k in sorted(a.keys() | b.keys()):
            yield from diff(a.get(k, "<none>"), b.get(k, "<none>"), f"{path}.{k}")
    elif isinstance(a, list) and isinstance(b, list) and len(a) == len(b):
        for i, (x, y) in enumerate(zip(a, b)):
            yield from diff(x, y, f"{path}[{i}]")
    elif a != b:
        yield path, a, b


def words(d):
    """Whether only the text of an error is another one, or its type."""
    return re.fullmatch(r"(\.responses\[\d+\])?\.error(\..*)?", d[0]) is not None


def main():
    es, pudu, *files = sys.argv[1:]
    for f in files or sorted(pathlib.Path(__file__).with_name("requests").glob("*.txt")):
        n = bad = worded = 0
        for line in pathlib.Path(f).read_text().splitlines():
            if not line.strip():
                continue
            method, path, *body = line.lstrip("!").split(" ", 2)
            body = body[0].replace("\\n", "\n") if body else None
            (sa, a), (sb, b) = (ask(x, method, path, body) for x in (es, pudu))
            if line[0] == "!":
                continue
            n += 1
            found = [("status", sa, sb)] if sa != sb else []
            found += diff(clean(a), clean(b))
            if found and all(map(words, found)):
                worded += 1
            elif found:
                bad += 1
            if found:
                print("##", line[:200])
                for where, x, y in found[:6]:
                    print(f"    {where}\n      ES   {json.dumps(x)[:300]}\n      Pudu {json.dumps(y)[:300]}")
        print(f"{pathlib.Path(f).name}: {n} requests, {bad} differ, and {worded} only in what an error says\n")


if __name__ == "__main__":
    main()
