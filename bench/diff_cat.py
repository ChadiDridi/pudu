#!/usr/bin/env python3
"""Compares the `_cat` tables and `_cluster/health` of Pudu with those of Elasticsearch.

    python3 bench/diff_cat.py http://127.0.0.1:9200 http://127.0.0.1:9201

It creates indices, aliases and templates that begin with `ct`. Values that depend on the machine are
not compared, only that they look alike.
"""
import json
import re
import sys
import urllib.error
import urllib.request

ES, PUDU = sys.argv[1:3]


def ask(base, method, path, body=None, headers=None):
    h = {"content-type": "application/json", **(headers or {})}
    b = body if isinstance(body, (bytes, type(None))) else json.dumps(body).encode()
    r = urllib.request.Request(base + path, data=b, method=method, headers=h)
    try:
        with urllib.request.urlopen(r, timeout=60) as a:
            return a.status, a.headers.get("content-type", ""), a.read().decode()
    except urllib.error.HTTPError as e:
        return e.code, e.headers.get("content-type", ""), e.read().decode()


def fill(base):
    for i in ["ct1", "ct2", "ct3", "ctbig"]:
        ask(base, "DELETE", "/" + i)
    one = {"settings": {"index": {"number_of_replicas": 0, "refresh_interval": -1}}}
    for i, n in [("ct1", 3), ("ct2", 12), ("ct3", 0), ("ctbig", 700)]:
        ask(base, "PUT", "/" + i, one)
        lines = "".join('{"index":{"_id":"%d"}}\n{"a":%d,"t":"x%d"}\n' % (d, d, d % 7) for d in range(n))
        if n:
            ask(base, "POST", f"/{i}/_bulk?refresh=true", lines.encode())
    ask(base, "POST", "/_aliases", {"actions": [
        {"add": {"index": "ct1", "alias": "cta", "filter": {"term": {"a": 1}}, "routing": "7"}},
        {"add": {"index": "ct2", "alias": "cta", "is_write_index": True}},
        {"add": {"index": "ct2", "alias": "ctb", "search_routing": "1,2", "is_write_index": False}},
        {"add": {"index": "ct3", "alias": "ctc", "index_routing": "9"}},
    ]})
    ask(base, "PUT", "/_component_template/ctx1", {
        "template": {"settings": {"index": {"number_of_shards": 1, "refresh_interval": "5s"}},
                     "aliases": {"ctq": {}},
                     "mappings": {"dynamic": False, "_meta": {"x": 1}, "properties": {
                         "a": {"type": "keyword"}, "b": {"properties": {"c": {"type": "long"}}}}}},
        "_meta": {"o": 1, "p": 2}, "version": 7})
    ask(base, "PUT", "/_component_template/ctx2", {"template": {}})
    ask(base, "PUT", "/_component_template/ctx3", {"template": {"mappings": {"dynamic": False}}})
    ask(base, "PUT", "/_index_template/ctt", {
        "index_patterns": ["ctz-*", "cty-*"], "composed_of": ["ctx1", "ctx2"], "priority": 7, "version": 3})
    ask(base, "PUT", "/_index_template/ctu", {"index_patterns": ["ctw-*"], "composed_of": ["ctx1"]})
    ask(base, "PUT", "/_template/ctold", {"index_patterns": ["ctv-*"], "order": 4, "version": 9})


TABLES = ["aliases", "allocation", "component_templates", "count", "fielddata", "health", "indices", "master",
          "nodeattrs", "nodes", "pending_tasks", "plugins", "recovery", "repositories", "segments", "shards",
          "snapshots", "tasks", "templates", "thread_pool", "transforms", "ml/anomaly_detectors",
          "ml/data_frame/analytics", "ml/datafeeds", "ml/trained_models"]

# Everything about these has to be the same.
SAME = """
aliases/ct*?v&s=alias,index
aliases/cta?v&s=i
aliases/cta,ctc?s=i:desc&h=i,a,f,ri,rs,w&v
aliases/ctnone?v
aliases/ctnone
aliases/ct*?format=json&s=a,i
aliases/ct*?format=yaml&s=a,i&h=a,i
aliases/ct*?h=routing*&v&s=a,i
component_templates/ctx*?v&s=n&h=name,version,alias_count,mapping_count,settings_count,metadata_count
component_templates/ctx1?format=json&h=n,v,a,m,s,me
component_templates/ctx3?v
component_templates/ctnone?v
component_templates/ctx1,ctx2
templates/ct*?v&s=name
templates/ct*?v&s=order:desc,name
templates/ctt?format=json
templates/ctold?v
templates/ctnone?v
templates/ctt,ctu
count/ct*?h=count
count/ct1,ct2?h=dc,count&v
count/ct1,ct2?h=docs.count,docsCount&format=json
count/ctnone
count/ctnone*?h=count
count/ct1?h=
indices/ct*?v&h=health,status,index,pri,rep,docs.count,docs.deleted&s=index
indices/ct*?v&h=h,s,i,p,r,dc,dd&s=dc
indices/ct*?h=i,dc&s=dc:desc
indices/ct*?h=i,dc&s=dd,i:desc
indices/ct*?h=i&s=health:asc,i:asc
indices/ct*?h=i&s=i:up
indices/ct*?h=i&s=nope
indices/ct*?h=i&s=dc:desc,nope
indices/ct*?h=i&s=
indices/ct*?h=nope&v
indices/ct*?h=nope
indices/ct1?h=nope&format=json
indices/ct1?h=nope&format=yaml
indices/ct*?h=&v
indices/ct*?h=I&v
indices/ct1?h=i,index,i,idx&v
indices/ct1?h=docs*,i&v
indices/ct1?h=doc*,st*us&v
indices/ct*?h=i,dc&format=json&s=i
indices/ct*?h=i,docs.count&format=yaml&s=i
indices/ct*?h=i,docs.count&format=JSON&s=i
indices/ct*?h=i&format=nope&s=i
indices/ctnone*?v&h=i,dc
indices/ctnone*?format=json
indices/ctnone*?format=yaml
indices/ctnone*
indices/ctnone
indices/ct1,ctnone
indices/ct*?health=green&h=i&s=i
indices/ct*?health=red&v&h=i
indices/ct*?health=yellow&h=i
indices/ct*?health=nope
indices/ct1?v=false&h=i
indices/ct1?v=true&h=i
indices/ct1?help=false&h=i
indices/ct*?h=health,i&s=i&v
indices/ct*,-ct2?h=i&s=i
indices/_all?h=i&s=nope
shards/ct*?v&h=index,shard,prirep,state,docs&s=index
shards/ct*?h=i,s,p,st,d&s=d:desc,i
shards/ct1?format=json&h=i,s,p,st,d
shards/ctnone
shards/ct*?h=i,ur,ud&s=i&v
segments/ctnone
segments/ct3?v
segments/ctnone*?v
recovery/ctnone
recovery/ctnone*?v
recovery/ct*?active_only=true&v
repositories?v&h=id
snapshots/ctnone
pending_tasks?v
pending_tasks
pending_tasks?format=json
nodes?h=master,m&v
nodes?h=nope&v
nodes?s=nope
nodes?h=load_1m,l&s=l&format=nope&h=m
master?h=nope
transforms/x
health?h=pt,mtwt,relo,r,init
health?h=node.total,nodeTotal,nt&v
health?s=nope
""".split()

HEALTH = """
ct1
ct*
ct1,ct2?level=indices
ct1?level=shards
ct1?level=nope
ctnone?timeout=50ms
ctnone*?timeout=50ms
ct1?wait_for_status=green&timeout=50ms
ct1?wait_for_status=yellow&timeout=50ms
ct1?wait_for_nodes=1&timeout=50ms
ct1?wait_for_nodes=2&timeout=50ms
ct1?wait_for_nodes=%3E%3D2&timeout=50ms
ct1?wait_for_nodes=%3E%3D1&timeout=50ms
ct1?wait_for_nodes=%3C2&timeout=50ms
ct1?wait_for_nodes=ge(1)&timeout=50ms
ct1?wait_for_nodes=gt(1)&timeout=50ms
ct1?wait_for_nodes=foo&timeout=50ms
ct1?wait_for_active_shards=1&timeout=50ms
ct1?wait_for_active_shards=2&timeout=50ms
ct1?wait_for_active_shards=all&timeout=50ms
ct1?wait_for_active_shards=foo&timeout=50ms
ct1?wait_for_no_initializing_shards=true&wait_for_no_relocating_shards=true&timeout=50ms
ct1?wait_for_events=languid&timeout=50ms
ct1?timeout=1x
ct1?timeout=0
""".split()

bad = asked = 0


def say(what, a, b):
    global bad
    bad += 1
    print(f"--- {what}\n  ES   {str(a)[:700]!r}\n  Pudu {str(b)[:700]!r}")


def error(t):
    try:
        e = json.loads(t)["error"]
        return (e["type"], e["reason"]) if isinstance(e, dict) else "error"
    except (ValueError, KeyError, TypeError):
        return t


def shape(line):
    """What a cell looks like, without what it says."""
    return [re.sub(r"\d+(\.\d+)?", "9", c) for c in line.split()]


for base in (ES, PUDU):
    fill(base)
for q in SAME:
    asked += 1
    (s, c, t), (s2, c2, t2) = (ask(b, "GET", "/_cat/" + q) for b in (ES, PUDU))
    if s >= 400 and s2 >= 400:
        t, t2 = error(t), error(t2)
    if (s, c.lower().replace(" ", ""), t) != (s2, c2.lower().replace(" ", ""), t2):
        say(q, (s, c, t), (s2, c2, t2))
for t in TABLES:
    asked += 2
    a, b = (ask(x, "GET", f"/_cat/{t}?help")[2].splitlines() for x in (ES, PUDU))
    names = [{tuple(x.strip() for x in l.split("|")[:2]) for l in x} for x in (a, b)]
    if names[1] - names[0]:
        say(f"{t}?help, only in Pudu", "", sorted(names[1] - names[0]))
    if names[0] - names[1]:
        print(f"    {t}: {len(names[0] - names[1])} of {len(a)} columns are only in Elasticsearch")
    a, b = (ask(x, "GET", f"/_cat/{t}?v")[2].splitlines()[:2] for x in (ES, PUDU))
    if a[0].split() != b[0].split():
        say(f"{t}?v", a[0].split(), b[0].split())
one = "allocation?h=dt,da,du,dp nodes?h=dt,du,d,dup,hc,hp,hm,rc,rp,rm,fdc,fdp,fdm,cpu,load_1m,u master?h=ip,node " \
      "health?h=t,ts,cl,asp shards/ct1?h=sto,dataset,ip indices/ct1?h=ss,pri.store.size,cd,cds count/ct1"
for q in one.split():
    for more in ["", "&bytes=b", "&bytes=mb&time=s", "&bytes=k&time=ms", "&time=d", "&bytes=nope&time=nope"]:
        asked += 1
        q2 = q + (more if "?" in q else more.replace("&", "?", 1))
        a, b = (ask(x, "GET", "/_cat/" + q2)[2] for x in (ES, PUDU))
        a, b = shape(a), shape(b)
        # The units depend on the values.
        a, b = ([re.sub(r"^9(b|[kmgt]b|ms|s|m|h|d)$", "9u", c) for c in l] for l in (a, b))
        if len(a) != len(b) or [x[:1] == "9" for x in a] != [x[:1] == "9" for x in b] \
                or [x == "9u" for x in a] != [x == "9u" for x in b]:
            say(q2, a, b)
for q in HEALTH:
    asked += 1
    (s, _, t), (s2, _, t2) = (ask(b, "GET", "/_cluster/health/" + q) for b in (ES, PUDU))
    if s == 400 or s2 == 400:
        t, t2 = error(t), error(t2)
    else:
        t, t2 = json.loads(t), json.loads(t2)
        t.pop("cluster_name"), t2.pop("cluster_name")
    if (s, t) != (s2, t2):
        say("health " + q, (s, t), (s2, t2))
for accept in ["application/json", "application/yaml", "text/plain", "*/*", "application/vnd.elasticsearch+json;compatible-with=8"]:
    asked += 1
    a, b = (ask(x, "GET", "/_cat/indices/ct1?h=i,dc", headers={"accept": accept}) for x in (ES, PUDU))
    if a[2] != b[2] or a[1].split(";")[0] != b[1].split(";")[0]:
        say("accept " + accept, a, b)
print(f"{asked} requests, {bad} different")
