#!/usr/bin/env python3
"""Kills a server again and again while it makes, deletes and restores snapshots. What says SUCCESS has to come back whole."""
import http.client, json, random, shutil, signal, subprocess, sys, tempfile, time

if len(sys.argv) < 2:
    raise SystemExit("usage: snapshot_crash.py target/release/pudu [port] [seconds] [seed]")
BIN, PORT, SECS, SEED = (sys.argv[1:] + ["19500", "60", "1"][len(sys.argv) - 2:])[:4]
PORT, SECS = int(PORT), float(SECS)
random.seed(int(SEED))
ROOT = tempfile.mkdtemp(prefix="pudu-snapshot-crash-")
open(ROOT + "/pudu.toml", "w").write(f'listen = "127.0.0.1:{PORT}"\ndata = "{ROOT}/data"\n[snapshots]\npaths = ["{ROOT}/backup"]\n')
log = open(ROOT + "/log", "a")
def req(m, p, b=None, t=30):
    c = http.client.HTTPConnection("127.0.0.1", PORT, timeout=t)
    c.request(m, p, b if isinstance(b, (str, type(None))) else json.dumps(b), {"Content-Type": "application/json"})
    r = c.getresponse(); d = r.read(); c.close()
    return r.status, json.loads(d) if d else None
def start():
    p = subprocess.Popen([BIN, "--config", ROOT + "/pudu.toml"], stdout=log, stderr=log)
    for _ in range(200):
        try: req("GET", "/"); return p
        except OSError: time.sleep(.05)
    raise SystemExit("does not start")
def again(p):
    p.send_signal(signal.SIGKILL); p.wait()
    return start()
def docs(i):
    s, r = req("POST", f"/{i}/_search", {"size": 0, "track_total_hits": True, "aggs": {"s": {"sum": {"field": "n"}}}})
    return (r["hits"]["total"]["value"], r["aggregations"]["s"]["value"]) if s == 200 else s
p = start(); n = 0; good = {}; kills = restores = 0; end = time.time() + SECS; k = 0
print(req("PUT", "/_snapshot/r", {"type": "fs", "settings": {"location": "r", "max_snapshot_bytes_per_sec": "2mb", "max_restore_bytes_per_sec": "2mb"}}))
while time.time() < end:
    k += 1
    body = "".join('{"index":{}}\n' + json.dumps({"n": n + j, "t": "%x" % random.getrandbits(400)}) + "\n" for j in range(1500)); n += 1500
    s, r = req("POST", "/a/_bulk?refresh=true", body); assert s == 200 and not r["errors"], r
    want = docs("a"); name = f"s{k}"
    s, r = req("PUT", f"/_snapshot/r/{name}", {})
    if s != 200: print("create", s, r); break
    if random.random() < .5: time.sleep(random.random() * .6); 
    else:
        while req("GET", "/_pudu/snapshots")[1]["jobs"][0]["running"]: time.sleep(.02)
    if len(good) > 3 and random.random() < .6:
        victim = random.choice(sorted(good)); 
        try: s, r = req("DELETE", f"/_snapshot/r/{victim}", t=random.random() * .05 + .001)
        except Exception: pass
        good.pop(victim)
    p = again(p); kills += 1
    s, r = req("GET", "/_snapshot/r/_all"); assert s == 200, r
    there = {x["snapshot"]: x for x in r["snapshots"]}
    for g in good: assert g in there, f"{g} is gone"
    if name in there: good[name] = want
    assert docs("a")[0] == want[0], "the index itself"
    # One restore that is killed, one that is not.
    if good:
        g = random.choice(sorted(good)); b = {"indices": "a", "rename_pattern": "a", "rename_replacement": "b"}
        if random.random() < .6:
            s, r = req("POST", f"/_snapshot/r/{g}/_restore", b); assert s == 200, r
            time.sleep(random.random() * .3); p = again(p); kills += 1
            for _ in range(100):
                x = docs("b")
                if x in (404, good[g]): break
                time.sleep(.05)
            assert x in (404, good[g]), (x, good[g])
            for _ in range(100):
                s = req("DELETE", "/b")[0]
                if s == 200 or s == 404: break
                time.sleep(.05)
        for _ in range(100):
            s, r = req("POST", f"/_snapshot/r/{g}/_restore?wait_for_completion=true", b)
            if s == 200: break
            time.sleep(.05)
        assert s == 200, r; assert docs("b") == good[g], (g, docs("b"), good[g]); restores += 1
        assert req("DELETE", "/b")[0] == 200
s, r = req("POST", "/_snapshot/r/_cleanup")
p.terminate(); p.wait(); log.close(); shutil.rmtree(ROOT)
print("ok", {"rounds": k, "kills": kills, "restores": restores, "kept": len(good), "cleanup": r})
