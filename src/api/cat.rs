//! `_cat`: tables for people to look at, and the same as JSON or YAML.

use std::cmp::Ordering;
use std::sync::Arc;

use anyhow::Result;
use serde_json::{json, Map, Value};

use super::facts::{self, count, health, Facts};
use super::overview::Recovery;
use super::security::limited;
use super::{not_found, ok, App, Call, Reply, ES_VERSION};
use crate::dates::{format_ms, now_ms};
use crate::error::EsError;
use crate::search;
use crate::shards;
use crate::storage::{flat_settings, glob, Idx, Resolved};

/// The columns of each table: name, other names, `>` for numbers on the right and `-` for what is only
/// shown if it is asked for, and what it is.
const TABLES: &[(&str, &str)] = &[
    (
        "aliases",
        "alias|a||the alias
index|i,idx||an index it stands for
filter|f,fi||* if it shows only some documents
routing.index|ri,routingIndex||routing for what is written
routing.search|rs,routingSearch||routing for searches
is_write_index|w,isWriteIndex||whether new documents go to this index",
    ),
    (
        "allocation",
        "shards|s|>|how many shards the node has
shards.undesired||>|how many of them should be elsewhere
write_load.forecast|wlf,writeLoadForecast|>|always 0, nothing is foretold
disk.indices.forecast|dif,diskIndicesForecast|>|the same as disk.indices
disk.indices|di,diskIndices|>|disk space of all indices
disk.used|du,diskUsed|>|disk space in use, by anything
disk.avail|da,diskAvail|>|disk space that is left
disk.total|dt,diskTotal|>|size of the disk
disk.percent|dp,diskPercent|>|how full the disk is
host|h||where the node is
ip|||its address
node|n||its name
node.role|r,role,nodeRole||what it does",
    ),
    (
        "component_templates",
        "name|n||name of the template
version|v||the version it was given
alias_count|a||how many aliases it has
mapping_count|m||how many fields and options its mapping has
settings_count|s||how many settings it has
metadata_count|me||how many entries its _meta has
included_in|i||the index templates that use it",
    ),
    (
        "count",
        "epoch|t,time||the time, in seconds since 1970
timestamp|ts,hms,hhmmss||the time of day, UTC
count|dc,docs.count,docsCount||how many documents there are",
    ),
    (
        "fielddata",
        "id|||id of the node
host|h||where it is
ip|||its address
node|n||its name
field|f||the field
size|s||memory for its values",
    ),
    (
        "health",
        "epoch|t,time||the time, in seconds since 1970
timestamp|ts,hms,hhmmss||the time of day, UTC
cluster|cl||name of the cluster
status|st||green, yellow if copies are missing, red if data is
node.total|nt,nodeTotal|>|how many nodes answer
node.data|nd,nodeData|>|how many of them have data
shards|t,sh,shards.total,shardsTotal|>|how many shards are in use
pri|p,shards.primary,shardsPrimary|>|how many of them are primaries
relo|r,shards.relocating,shardsRelocating|>|how many are moving
init|i,shards.initializing,shardsInitializing|>|how many are not up to date yet
unassign|u,shards.unassigned,shardsUnassigned|>|how many are on no node
unassign.pri|up,shards.unassigned.primary,shardsUnassignedPrimary|>|how many of those are primaries
pending_tasks|pt,pendingTasks|>|how many changes wait
max_task_wait_time|mtwt,maxTaskWaitTime|>|how long the oldest of them does
active_shards_percent|asp,activeShardsPercent|>|share of the shards that are in use",
    ),
    (
        "indices",
        "health|h||green, yellow if copies are missing, red if data is
status|s||open
index|i,idx||name of the index
uuid|id,uuid||its id
pri|p,shards.primary,shardsPrimary|>|how many shards it is divided into
rep|r,shards.replica,shardsReplica|>|how many more copies of each there are
docs.count|dc,docsCount|>|how many documents it has
docs.deleted|dd,docsDeleted|>|how many deleted ones still take space
creation.date|cd|-|when it was created, in milliseconds since 1970
creation.date.string|cds|-|when it was created
store.size|ss,storeSize|>|disk space of all copies
pri.store.size||>|disk space of one copy
dataset.size||>|the same as pri.store.size
segments.count|sc,segmentsCount|>-|how many files with documents all copies have
pri.segments.count||>-|how many one copy has",
    ),
    (
        "master",
        "id|||id of the node
host|h||where it is
ip|||its address
node|n||its name",
    ),
    (
        "nodeattrs",
        "node|name||name of the node
id|id,nodeId|-|its id
pid|p|-|its process
host|h||where it is
ip|i||its address
port|po|-|its port
attr|attr.name||the attribute
value|attr.value||its value",
    ),
    (
        "nodes",
        "id|id,nodeId|-|id of the node
pid|p|-|its process
ip|i||its address
port|po|-|its port
http_address|http|-|address and port
version|v|-|the version of Elasticsearch it speaks like
type|t|-|kind of the build
build|b|-|version of Pudu
jdk|j|-|- because there is no Java
disk.total|dt,diskTotal|>-|size of the disk
disk.used|du,diskUsed|>-|disk space in use, by anything
disk.avail|d,da,disk,diskAvail|>-|disk space that is left
disk.used_percent|dup,diskUsedPercent|>-|how full the disk is
heap.current|hc,heapCurrent|>-|memory the process has for itself
heap.percent|hp,heapPercent|>|the same as a share of heap.max
heap.max|hm,heapMax|>-|memory the machine has, or the container may use
ram.current|rc,ramCurrent|>-|memory in use on the machine, with files it keeps there
ram.percent|rp,ramPercent|>|the same as a share of ram.max
ram.max|rm,ramMax|>-|memory of the machine
file_desc.current|fdc,fileDescriptorCurrent|>-|open files
file_desc.percent|fdp,fileDescriptorPercent|>-|the same as a share of file_desc.max
file_desc.max|fdm,fileDescriptorMax|>-|how many files may be open
cpu|cpu|>|how busy the processors of the machine are, in percent
load_1m|l|>|average load of the last minute
load_5m|l|>|of the last five minutes
load_15m|l|>|of the last fifteen minutes
uptime|u|>-|how long the node runs
node.role|r,role,nodeRole||d for data, i for ingest, m for one that can lead
master|m||* for the node that leads
name|n||name of the node
state||-|up or down
behind||>-|how many changes it has not got yet
url||-|how the other nodes reach it",
    ),
    (
        "pending_tasks",
        "insertOrder|o||number of the change
timeInQueue|t|>|how long it waits
priority|p||how urgent it is
source|s||what it is",
    ),
    (
        "plugins",
        "id||-|id of the node
name|n||name of the node
component|c||the plugin
version|v||its version
description|d|-|what it does",
    ),
    (
        "recovery",
        "index|i,idx||name of the index
shard|s,sh||number of the shard
start_time|start|-|when it began
start_time_millis|start_millis|-|the same in milliseconds since 1970
stop_time|stop|-|when it ended
stop_time_millis|stop_millis|-|the same in milliseconds since 1970
time|t,ti|>|how long it took
type|ty||where the data comes from
stage|st||what is being done
source_host|shost||where the node with the data is
source_node|snode||its name
target_host|thost||where the node that gets the data is
target_node|tnode||its name
repository|rep||the repository of the snapshot
snapshot|snap||the snapshot
files|f||files to be copied
files_recovered|fr||files copied
files_percent|fp||share of the files copied
files_total|tf||all files
bytes|b||bytes to be copied
bytes_recovered|br||bytes copied
bytes_percent|bp||share of the bytes copied
bytes_total|tb||all bytes
translog_ops|to||changes to be made after that
translog_ops_recovered|tor||changes made
translog_ops_percent|top||share of the changes made",
    ),
    (
        "repositories",
        "id|id,repoId||name of the repository
type|t,type||its type",
    ),
    (
        "segments",
        "index|i,idx||name of the index
shard|s,sh||number of the shard
prirep|p,pr,primaryOrReplica||p for a primary, r for another copy
ip|||address of the node
id||-|id of the node
segment|seg||name of the segment
generation|g,gen|>|its number
docs.count|dc,docsCount|>|how many documents it has
docs.deleted|dd,docsDeleted|>|how many deleted ones are still in it
size|si|>|its disk space
size.memory|sm,sizeMemory|>|always 0, the system keeps the files in memory
committed|ic,isCommitted||whether it is on the disk
searchable|is,isSearchable||whether searches see it
version|v,ver||what wrote it
compound|ico,isCompound||whether it is a single file",
    ),
    (
        "shards",
        "index|i,idx||name of the index
shard|s,sh||number of the shard
prirep|p,pr,primaryOrReplica||p for a primary, r for another copy
state|st||STARTED, INITIALIZING until it is up to date, or UNASSIGNED
docs|d,dc|>|how many documents it has
store|sto|>|its disk space
dataset||>|the same as store
ip|||address of the node
id||-|id of the node
node|n||name of the node
unassigned.reason|ur|-|why no node has it
unassigned.at|ua|-|since when, which is not known
unassigned.for|uf|-|how long, which is not known
unassigned.details|ud|-|more about the reason
segments.count|sc,segmentsCount|>-|how many files with documents it has
group||-|the group of nodes that keeps it",
    ),
    (
        "snapshots",
        "id|id,snapshot||name of the snapshot
repository|re,repo||where it is
status|s,status|>|how it ended, or that it is being made
start_epoch|ste,startEpoch||when it began, in seconds since 1970
start_time|sti,startTime||the time of day, UTC
end_epoch|ete,endEpoch||when it ended
end_time|eti,endTime||the time of day, UTC
duration|dur,duration|>|how long it took
indices|i,indices|>|how many indices are in it
successful_shards|ss,successful_shards|>|how many shards are in it
failed_shards|fs,failed_shards|>|how many are not
total_shards|ts,total_shards|>|how many there were
reason|r,reason|-|why something is missing",
    ),
    (
        "tasks",
        "id||-|id of the node
action|ac||what is being done
task_id|ti||id of the task
parent_task_id|pti||id of the task it is a part of
type|ty||kind of the task
start_time|start||when it began, in milliseconds since 1970
timestamp|ts,hms,hhmmss||the time of day, UTC
running_time_ns|time|-|how long it runs, in nanoseconds
running_time|time||how long it runs
node_id|ni|-|id of the node
ip|i||address of the node
port|po|-|its port
node|n||its name
version|v|-|its version
x_opaque_id|x|-|the name a client gave it",
    ),
    (
        "templates",
        "name|n||name of the template
index_patterns|t||for which indices it is
order|o,p||which one wins, the highest
version|v||the version it was given
composed_of|c||the component templates it uses",
    ),
    (
        "thread_pool",
        "node_name|nn||name of the node
node_id|id|-|its id
ephemeral_node_id|eid|-|the same
pid|p|-|its process
host|h|-|where it is
ip|i|-|its address
port|po|-|its port
name|n||what the threads do
type|t|-|kind of the pool
active|a|>|how many work
pool_size|psz|>-|how many there are
queue|q|>|how many requests wait
queue_size|qs|>-|how many may wait
rejected|r|>|how many were refused
largest|l|>-|the most there have been
completed|c|>-|how many requests are done
core|cr|>-|the fewest there are
max|mx|>-|the most there can be
size|sz|>-|how many there always are
keep_alive|ka|>-|how long idle ones stay",
    ),
    (
        "transforms",
        "id|||id of the transform
state|s||what it does
checkpoint|c||its last checkpoint
documents_processed|docp,documentsProcessed||documents read
checkpoint_progress|cp,checkpointProgress||how far it is
last_search_time|lst,lastSearchTime||when it last searched
changes_last_detection_time|cldt||when it last found changes",
    ),
    (
        "ml/anomaly_detectors",
        "id|||id of the job
state|s||what it does
data.processed_records|dpr,dataProcessedRecords||documents read
model.bytes|mb,modelBytes||memory it needs
model.memory_status|mms,modelMemoryStatus||whether that is enough
forecasts.total|ft,forecastsTotal||how many forecasts it made
buckets.count|bc,bucketsCount||how many buckets it made",
    ),
    (
        "ml/data_frame/analytics",
        "id|||id of the job
type|t||what it looks for
create_time|ct,createTime||when it was created
state|s||what it does",
    ),
    (
        "ml/datafeeds",
        "id|||id of the datafeed
state|s||what it does
buckets.count|bc,bucketsCount||how many buckets it filled
search.count|sc,searchCount||how many searches it made",
    ),
    (
        "ml/trained_models",
        "id|||id of the model
heap_size|hs,modelHeapSize||memory it needs
operations|o,modelOperations||work for one answer
create_time|ct||when it was created
type|t||kind of the model
ingest.pipelines|ip,ingestPipelines||how many pipelines use it
data_frame.id|dfid,dataFrameAnalytics||the job that made it",
    ),
];

struct Column {
    name: &'static str,
    others: Vec<&'static str>,
    right: bool,
    shown: bool,
    about: &'static str,
}

fn columns(table: &str) -> Option<Vec<Column>> {
    let l = TABLES.iter().find(|t| t.0 == table)?.1.lines();
    let column = |l: &'static str| {
        let p: Vec<&str> = l.splitn(4, '|').collect();
        Column {
            name: p[0],
            others: p[1].split(',').filter(|s| !s.is_empty()).collect(),
            right: p[2].contains('>'),
            shown: !p[2].contains('-'),
            about: p[3],
        }
    };
    Some(l.map(column).collect())
}

/// What is in a column of a row. Kept as what it is, so that it can be sorted and shown in other units.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Cell {
    No,
    Text(String),
    Number(f64),
    /// With two digits after the point.
    Exact(f64),
    Bytes(u64),
    /// In milliseconds.
    Time(f64),
}

impl From<String> for Cell {
    fn from(s: String) -> Cell {
        Cell::Text(s)
    }
}

impl From<&str> for Cell {
    fn from(s: &str) -> Cell {
        Cell::Text(s.into())
    }
}

impl From<usize> for Cell {
    fn from(n: usize) -> Cell {
        Cell::Number(n as f64)
    }
}

impl From<u64> for Cell {
    fn from(n: u64) -> Cell {
        Cell::Number(n as f64)
    }
}

impl From<i64> for Cell {
    fn from(n: i64) -> Cell {
        Cell::Number(n as f64)
    }
}

impl From<bool> for Cell {
    fn from(b: bool) -> Cell {
        Cell::Text(b.to_string())
    }
}

impl From<&Value> for Cell {
    fn from(v: &Value) -> Cell {
        match v {
            Value::Null => Cell::No,
            Value::Number(n) => Cell::Number(n.as_f64().unwrap_or(0.0)),
            v => Cell::Text(crate::event::display(v)),
        }
    }
}

impl<T: Into<Cell>> From<Option<T>> for Cell {
    fn from(o: Option<T>) -> Cell {
        o.map_or(Cell::No, Into::into)
    }
}

fn bytes(n: Option<u64>) -> Cell {
    n.map_or(Cell::No, Cell::Bytes)
}

/// How sizes and times are to be shown. Without a unit, each gets the one that fits.
struct Units {
    bytes: Option<u64>,
    /// How many milliseconds it is.
    time: Option<f64>,
}

/// With one digit after the point, unless that is a zero. It is cut, not rounded.
fn short(v: f64, unit: &str) -> String {
    let v = (v * 10.0).floor() / 10.0;
    format!("{v}{unit}")
}

pub(super) fn human(b: u64) -> String {
    let units = ["b", "kb", "mb", "gb", "tb", "pb"];
    let at = (0..units.len()).rev().find(|i| b >> (10 * i) > 0).unwrap_or(0);
    short(b as f64 / (1u64 << (10 * at)) as f64, units[at])
}

pub(super) fn human_time(ms: f64) -> String {
    let units = [(86_400_000.0, "d"), (3_600_000.0, "h"), (60_000.0, "m"), (1000.0, "s"), (1.0, "ms")];
    match units.iter().find(|u| ms >= u.0) {
        Some((n, u)) => short(ms / n, u),
        None if ms > 0.0 => short(ms * 1000.0, "micros"),
        None => "0s".into(),
    }
}

impl Units {
    fn of(c: &Call) -> Units {
        let size = |u: &str| {
            let n = ["b", "k", "m", "g", "t", "p"].iter().position(|x| u == *x || u == format!("{x}b"))?;
            Some(1 << (10 * n))
        };
        let span = |u: &str| {
            let l = [("nanos", 1e-6), ("micros", 1e-3), ("ms", 1.0), ("s", 1e3), ("m", 6e4), ("h", 3.6e6)];
            l.iter().chain(&[("d", 8.64e7)]).find(|x| x.0 == u).map(|x| x.1)
        };
        Units { bytes: c.param("bytes").and_then(size), time: c.param("time").and_then(span) }
    }

    fn show(&self, c: &Cell) -> Option<String> {
        Some(match c {
            Cell::No => return None,
            Cell::Text(s) => s.clone(),
            Cell::Number(n) => n.to_string(),
            Cell::Exact(n) => format!("{n:.2}"),
            Cell::Bytes(n) => self.bytes.map_or_else(|| human(*n), |u| (n / u).to_string()),
            Cell::Time(ms) => self.time.map_or_else(|| human_time(*ms), |u| (ms / u).floor().to_string()),
        })
    }
}

/// Nothing comes first.
fn compare(a: &Cell, b: &Cell) -> Ordering {
    use Cell::*;
    match (a, b) {
        (No, No) => Ordering::Equal,
        (No, _) => Ordering::Less,
        (_, No) => Ordering::Greater,
        (Text(a), Text(b)) => a.cmp(b),
        (Text(_), _) => Ordering::Greater,
        (_, Text(_)) => Ordering::Less,
        (Number(a) | Exact(a) | Time(a), Number(b) | Exact(b) | Time(b)) => a.total_cmp(b),
        (Bytes(a), Bytes(b)) => a.cmp(b),
        (Bytes(a), Number(b) | Exact(b) | Time(b)) => (*a as f64).total_cmp(b),
        (Number(a) | Exact(a) | Time(a), Bytes(b)) => a.total_cmp(&(*b as f64)),
    }
}

fn find(l: &[Column], name: &str) -> Option<usize> {
    l.iter().position(|c| c.name == name).or_else(|| l.iter().position(|c| c.others.contains(&name)))
}

/// Epoch and time of day.
fn clock(ms: Option<i64>) -> [Cell; 2] {
    let t = ms.map_or("-".into(), |t| format_ms(t)[11..19].to_string());
    [ms.map_or("0".into(), |t| (t / 1000).to_string()).into(), t.into()]
}

/// One copy of a part of an index.
pub(super) struct Copy {
    pub index: String,
    pub part: usize,
    pub first: bool,
    pub state: &'static str,
    pub docs: Option<u64>,
    pub bytes: Option<u64>,
    pub segments: Option<usize>,
    pub node: Option<String>,
    group: Option<u64>,
}

impl Call<'_> {
    pub(super) fn cat(&self, app: &App, rest: &[&str]) -> Result<Reply> {
        let plain = |s: String| {
            let ctype = "text/plain; charset=UTF-8";
            Ok(Reply { status: 200, ctype, body: s.into_bytes(), csp: false, more: vec![] })
        };
        if rest.is_empty() {
            let mut l: Vec<String> = TABLES.iter().map(|t| format!("/_cat/{}\n", t.0)).collect();
            let more = ["aliases", "allocation", "count", "indices", "recovery", "segments", "shards"];
            l.extend(more.map(|t| format!("/_cat/{t}/{{name}}\n")));
            l.sort();
            return plain(l.concat());
        }
        let long = rest.join("/");
        let (table, name) = match TABLES.iter().find(|t| long == t.0) {
            Some(t) => (t.0, None),
            None => {
                let named = [
                    "aliases",
                    "allocation",
                    "component_templates",
                    "count",
                    "fielddata",
                    "indices",
                    "recovery",
                    "segments",
                    "shards",
                    "snapshots",
                    "templates",
                    "thread_pool",
                    "transforms",
                ];
                match rest {
                    [t, n] if named.contains(t) => (*t, Some(*n)),
                    ["ml", .., n] => match TABLES.iter().find(|t| long == format!("{}/{n}", t.0)) {
                        Some(t) => (t.0, Some(*n)),
                        None => return Err(not_found().into()),
                    },
                    _ => return Err(not_found().into()),
                }
            }
        };
        let mut l = columns(table).unwrap_or_default();
        if self.flag("help") {
            let others: Vec<String> = l.iter().map(|c| c.others.join(",")).collect();
            let a = l.iter().map(|c| c.name.len()).max().unwrap_or(0);
            let b = others.iter().map(String::len).max().unwrap_or(0);
            let line = |(c, o): (&Column, &String)| format!("{:<a$} | {o:<b$} | {}\n", c.name, c.about);
            return plain(l.iter().zip(&others).map(line).collect());
        }
        let mut rows = self.rows(app, table, name)?;
        debug_assert!(rows.iter().all(|r| r.len() == l.len()), "{table}: {rows:?}");
        if table == "nodes" && app.engine.cluster().is_some() {
            // What only a cluster of this kind has.
            l.iter_mut().filter(|c| matches!(c.name, "state" | "behind")).for_each(|c| c.shown = true);
        }
        if matches!(table, "health" | "count") && self.param("ts") == Some("false") {
            l.iter_mut().take(2).for_each(|c| c.shown = false);
        }
        self.sort(&l, &mut rows)?;
        let chosen = self.chosen(&l);
        let units = Units::of(self);
        let text = |r: &Vec<Cell>| chosen.iter().map(|(_, c)| units.show(&r[*c])).collect::<Vec<_>>();
        let rows: Vec<Vec<Option<String>>> = rows.iter().map(text).collect();
        match self.param("format").map(str::to_ascii_lowercase).as_deref() {
            Some("json") => super::ok(objects(&chosen, rows)),
            Some("yaml") => {
                let body = yaml(&chosen, &rows).into_bytes();
                Ok(Reply { status: 200, ctype: "application/yaml", body, csp: false, more: vec![] })
            }
            _ => plain(lines(&l, &chosen, rows, self.flag("v"))),
        }
    }

    fn sort(&self, l: &[Column], rows: &mut [Vec<Cell>]) -> Result<()> {
        let mut keys = Vec::new();
        for k in self.param("s").unwrap_or("").split(',').filter(|k| !k.is_empty()) {
            let (name, down) = match k.strip_suffix(":desc") {
                Some(n) => (n, true),
                None => (k.strip_suffix(":asc").unwrap_or(k), false),
            };
            let c = find(l, name).ok_or_else(|| {
                let m = format!("Unable to sort by unknown sort key `{name}`");
                EsError::bad("illegal_argument_exception", m)
            })?;
            keys.push((c, down));
        }
        rows.sort_by(|a, b| {
            let one = |(c, down): &(usize, bool)| {
                let o = compare(&a[*c], &b[*c]);
                if *down {
                    o.reverse()
                } else {
                    o
                }
            };
            keys.iter().map(one).find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
        });
        Ok(())
    }

    /// The columns to be shown, with the names they were asked for by.
    fn chosen(&self, l: &[Column]) -> Vec<(String, usize)> {
        let Some(h) = self.param("h") else {
            return l.iter().enumerate().filter(|c| c.1.shown).map(|(i, c)| (c.name.into(), i)).collect();
        };
        let mut out: Vec<(String, usize)> = Vec::new();
        let mut add = |name: &str, i: usize| {
            if !out.iter().any(|o| o.0 == name) {
                out.push((name.into(), i));
            }
        };
        for h in h.split(',').map(str::trim).filter(|h| !h.is_empty()) {
            if h.contains('*') {
                let fits = |c: &Column| glob(h, c.name) || c.others.iter().any(|o| glob(h, o));
                l.iter().enumerate().filter(|c| fits(c.1)).for_each(|(i, c)| add(c.name, i));
            } else if let Some(i) = find(l, h) {
                add(h, i);
            }
        }
        out
    }

    fn rows(&self, app: &App, table: &str, name: Option<&str>) -> Result<Vec<Vec<Cell>>> {
        let e = &app.engine;
        let expr = name.unwrap_or("");
        Ok(match table {
            "indices" => self.cat_indices(app, expr)?,
            "health" => {
                let about = e.cluster().map(|c| c.about());
                let (status, up, _) = health(about.as_ref());
                let c = facts::sum(&count(&e.all(), about.as_ref()));
                let [epoch, time] = clock(Some(now_ms()));
                vec![vec![
                    epoch,
                    time,
                    "pudu".into(),
                    status.into(),
                    up.into(),
                    up.into(),
                    c.active.into(),
                    c.first.into(),
                    0usize.into(),
                    0usize.into(),
                    c.missing.into(),
                    c.missing_first.into(),
                    0usize.into(),
                    "-".into(),
                    format!("{:.1}%", c.percent()).into(),
                ]]
            }
            "shards" => {
                let at = Places::new(app);
                self.copies(app, &self.indices(app, expr)?)?
                    .into_iter()
                    .map(|c| {
                        vec![
                            c.index.into(),
                            c.part.to_string().into(),
                            if c.first { "p" } else { "r" }.into(),
                            c.state.into(),
                            c.docs.into(),
                            bytes(c.bytes),
                            bytes(c.bytes),
                            at.ip(c.node.as_deref()),
                            at.id(c.node.as_deref()),
                            c.node.as_deref().into(),
                            (c.state == "UNASSIGNED").then_some("NODE_LEFT").into(),
                            Cell::No,
                            Cell::No,
                            Cell::No,
                            c.segments.into(),
                            c.group.map(|g| g.to_string()).into(),
                        ]
                    })
                    .collect()
            }
            "recovery" => {
                let (l, at) = (self.indices(app, expr)?, Places::new(app));
                self.recoveries(app, &l)?.iter().map(|r| recovery(r, &at)).collect()
            }
            "segments" => self.cat_segments(app, expr)?,
            "count" => {
                let Resolved { list, sights, routes, .. } = self.look(app, name.unwrap_or("*"))?;
                let s = search::snapshot(e, list, &routes)?;
                let q = limited(&Value::Null, sights.as_ref())["query"].clone();
                let q = if q.is_null() { json!({"match_all": {}}) } else { q };
                let [epoch, time] = clock(Some(now_ms()));
                vec![vec![epoch, time, (search::count(&s, &q, None)?.0 as u64).into()]]
            }
            "aliases" => {
                // Like `_alias`, this fails if somebody has blocked that for one of them.
                self.indices(app, "")?;
                let l = e.aliases().into_iter().flat_map(|(a, t)| {
                    t.into_iter().map(move |(i, about)| (a.clone(), i, about)).collect::<Vec<_>>()
                });
                let text = |v: &Value| match v {
                    Value::Null => "-".to_string(),
                    v => crate::event::display(v),
                };
                l.filter(|(a, i, _)| self.shows(a) || self.shows(i))
                    .filter(|(a, ..)| name.is_none_or(|n| n.split(',').any(|n| n == "_all" || glob(n, a))))
                    .map(|(a, i, about)| {
                        vec![
                            a.into(),
                            i.into(),
                            if about.get("filter").is_some_and(|f| !f.is_null()) { "*" } else { "-" }.into(),
                            text(&about["index_routing"]).into(),
                            text(&about["search_routing"]).into(),
                            text(&about["is_write_index"]).into(),
                        ]
                    })
                    .collect()
            }
            "nodes" => self.cat_nodes(app),
            "master" => {
                let l = facts::everywhere(app, false);
                l.iter()
                    .filter(|f| f.leads)
                    .map(|f| vec![f.id.as_str().into(), f.ip(), f.ip(), f.name.as_str().into()])
                    .collect()
            }
            "allocation" => self.cat_allocation(app, name)?,
            "templates" | "component_templates" => {
                if table == "templates" && name.is_some_and(|n| n.contains(',')) {
                    let m = "template name may not contain ','";
                    return Err(EsError::bad("illegal_argument_exception", m).into());
                }
                templates(app, table == "templates", name.unwrap_or("*"))
            }
            "thread_pool" => {
                let l = facts::everywhere(app, false);
                let wanted = |n: &str| name.is_none_or(|l| l.split(',').any(|p| glob(p, n)));
                // Threads are not divided by what they do, only searches are counted.
                l.into_iter()
                    .filter(|f| f.up && wanted("search"))
                    .map(|f| {
                        let (addr, port) = f.address();
                        let no = Cell::No;
                        vec![
                            f.name.as_str().into(),
                            f.id.as_str().into(),
                            f.id.as_str().into(),
                            f.about["pid"].as_u64().map(|p| p.to_string()).into(),
                            addr.into(),
                            addr.into(),
                            port.into(),
                            "search".into(),
                            "scaling".into(),
                            (&f.about["busy"]).into(),
                            no.clone(),
                            0usize.into(),
                            no.clone(),
                            0usize.into(),
                            no.clone(),
                            no.clone(),
                            no.clone(),
                            no.clone(),
                            no.clone(),
                            no,
                        ]
                    })
                    .collect()
            }
            "tasks" => self.cat_tasks(app),
            "repositories" | "snapshots" => self.cat_snapshots(app, table, name)?,
            "transforms" if name.is_some_and(|n| n != "_all" && !n.contains('*')) => {
                let m = format!("Transform with id [{expr}] could not be found");
                return Err(EsError::new(404, "resource_not_found_exception", m).into());
            }
            // Nothing that Pudu has: plugins, attributes, values in memory, machine learning.
            _ => vec![],
        })
    }

    fn cat_indices(&self, app: &App, expr: &str) -> Result<Vec<Vec<Cell>>> {
        let wanted = self.param("health").map(str::to_ascii_lowercase);
        if let Some(w) = wanted.as_deref().filter(|w| !matches!(*w, "green" | "yellow" | "red")) {
            let m = format!("unknown cluster health status [{w}]");
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
        let l = self.indices(app, expr)?;
        let about = app.engine.cluster().map(|c| c.about());
        let mut out = Vec::new();
        for (i, s) in l.iter().zip(shards::read::stats_there(&app.engine, &l)?.0) {
            let state = match facts::sum(&count(std::slice::from_ref(i), about.as_ref())).status() {
                _ if s.missing > 0 => "red",
                s => s,
            };
            if wanted.as_deref().is_some_and(|w| w != state) {
                continue;
            }
            let (parts, copies) = i.spread();
            let created = i.created;
            // Elasticsearch does not count what is in a closed one.
            let count = |c: Cell| if i.is_closed() { Cell::No } else { c };
            out.push(vec![
                state.into(),
                if i.is_closed() { "close" } else { "open" }.into(),
                i.name.clone().into(),
                i.uuid.clone().into(),
                parts.into(),
                (copies - 1).into(),
                count(s.docs.into()),
                count(s.deleted.into()),
                created.to_string().into(),
                format_ms(created).into(),
                count(Cell::Bytes(s.bytes * copies as u64)),
                count(Cell::Bytes(s.bytes)),
                count(Cell::Bytes(s.bytes)),
                count((s.segments * copies).into()),
                count(s.segments.into()),
            ]);
        }
        Ok(out)
    }

    /// Each copy of each part of some indices.
    pub(super) fn copies(&self, app: &App, l: &[Arc<Idx>]) -> Result<Vec<Copy>> {
        let e = &app.engine;
        let (divided, whole): (Vec<_>, Vec<_>) = l.iter().cloned().partition(|i| i.groups().is_some());
        let mut out = Vec::new();
        let about = e.cluster().filter(|_| !whole.is_empty()).map(|c| c.about());
        for i in whole {
            let s = i.stats();
            let copy = |node: Option<String>, first: bool| Copy {
                index: i.name.clone(),
                part: 0,
                first,
                state: if node.is_some() { "STARTED" } else { "UNASSIGNED" },
                docs: node.is_some().then_some(s.docs),
                bytes: node.is_some().then_some(s.bytes),
                segments: node.is_some().then_some(s.segments),
                node,
                group: None,
            };
            let Some(about) = &about else {
                out.push(copy(Some(app.node()), true));
                continue;
            };
            // Every node has it, and the leader says what is written.
            let mut nodes: Vec<&Value> = about["nodes"].as_array().into_iter().flatten().collect();
            nodes.sort_by_key(|n| n["leader"] != true);
            for (at, n) in nodes.into_iter().enumerate() {
                let there = n["up"] == true || n["name"] == app.node();
                out.push(copy(there.then(|| crate::event::display(&n["name"])), at == 0));
            }
        }
        if !divided.is_empty() {
            for r in shards::read::shards(e)?.copies(&divided)? {
                let state = if r["state"] == "STARTED" { "STARTED" } else { "INITIALIZING" };
                out.push(Copy {
                    index: crate::event::display(&r["index"]),
                    part: r["shard"].as_u64().unwrap_or(0) as usize,
                    first: r["prirep"] == "p",
                    state,
                    docs: r["docs"].as_u64(),
                    bytes: r["store"].as_u64(),
                    segments: r["segments"].as_u64().map(|n| n as usize),
                    node: r["node"].as_str().map(str::to_string),
                    group: r["group"].as_u64(),
                });
            }
        }
        Ok(out)
    }

    fn cat_segments(&self, app: &App, expr: &str) -> Result<Vec<Vec<Cell>>> {
        let l = self.indices(app, expr)?;
        let at = Places::new(app);
        let mut out = Vec::new();
        for (node, leads, segments) in facts::segments(app, &l) {
            for s in segments.as_array().into_iter().flatten() {
                let first = s["first"].as_bool().unwrap_or(leads);
                let text = |k: &str| Cell::from(crate::event::display(&s[k]));
                let row = vec![
                    text("index"),
                    text("shard"),
                    if first { "p" } else { "r" }.into(),
                    at.ip(Some(&node)),
                    at.id(Some(&node)),
                    text("name"),
                    (&s["number"]).into(),
                    (&s["docs"]).into(),
                    (&s["deleted"]).into(),
                    bytes(s["bytes"].as_u64()),
                    0usize.into(),
                    true.into(),
                    true.into(),
                    text("version"),
                    false.into(),
                ];
                out.push(row);
            }
        }
        // Copies of the same part follow each other.
        out.sort_by(|a, b| {
            (0..3).map(|c| compare(&a[c], &b[c])).find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
        });
        Ok(out)
    }

    fn cat_nodes(&self, app: &App) -> Vec<Vec<Cell>> {
        let full = self.flag("full_id") || app.engine.cluster().is_some();
        let row = |f: &Facts| {
            let a = &f.about;
            let (ip, port) = f.address();
            let size = |p: &str| a.pointer(p).and_then(Value::as_u64);
            let free = |have: Option<u64>, left: Option<u64>| Some(have? - left?.min(have?));
            let (disk, left) = (size("/disk/total"), size("/disk/free"));
            let (ram, spare) = (size("/ram/total"), size("/ram/free"));
            let (own, may) = (size("/memory/private"), size("/memory/limit"));
            let (open, most) = (size("/files/open"), size("/files/limit"));
            let share = |a: Option<u64>, b: Option<u64>| -> Cell {
                match (a, b) {
                    (Some(a), Some(b)) if b > 0 => Cell::Number((100.0 * a as f64 / b as f64).floor()),
                    _ => Cell::No,
                }
            };
            let used = free(disk, left);
            let full_disk = match (used, disk) {
                (Some(a), Some(b)) if b > 0 => Cell::Exact(100.0 * a as f64 / b as f64),
                _ => Cell::No,
            };
            let load = |n: usize| a["load"][n].as_f64().map_or(Cell::No, Cell::Exact);
            let id: String = if full { f.id.clone() } else { f.id.chars().take(4).collect() };
            vec![
                id.into(),
                size("/pid").map(|p| p.to_string()).into(),
                ip.into(),
                port.into(),
                f.addr.as_str().into(),
                ES_VERSION.into(),
                "default".into(),
                a["version"].as_str().into(),
                "-".into(),
                bytes(disk),
                bytes(used),
                bytes(left),
                full_disk,
                bytes(own),
                share(own, may),
                bytes(may),
                bytes(free(ram, spare)),
                share(free(ram, spare), ram),
                bytes(ram),
                open.into(),
                share(open, most),
                most.into(),
                (&a["cpu"]).into(),
                load(0),
                load(1),
                load(2),
                size("/uptime").map_or(Cell::No, |t| Cell::Time(t as f64)),
                "dim".into(),
                if f.leads { "*" } else { "-" }.into(),
                f.name.as_str().into(),
                f.state().into(),
                f.behind.into(),
                f.url.as_str().into(),
            ]
        };
        facts::everywhere(app, false).iter().map(row).collect()
    }

    fn cat_allocation(&self, app: &App, name: Option<&str>) -> Result<Vec<Vec<Cell>>> {
        let copies = self.copies(app, &app.engine.all())?;
        let mut out = Vec::new();
        let wanted = |f: &Facts| {
            let ip = f.address().0;
            let one = |n: &str| {
                matches!(n, "_all" | "_local") && f.here || glob(n, &f.name) || glob(n, ip) || n == f.id
            };
            name.is_none_or(|l| l.split(',').any(|n| n == "_all" || one(n)))
        };
        for f in facts::everywhere(app, true).iter().filter(|f| f.up && wanted(f)) {
            let size = |p: &str| f.about.pointer(p).and_then(Value::as_u64);
            let (disk, left) = (size("/disk/total"), size("/disk/free"));
            let used = disk.zip(left).map(|(d, l)| d - l.min(d));
            let percent = disk.zip(used).filter(|x| x.0 > 0);
            out.push(vec![
                copies.iter().filter(|c| c.node.as_ref() == Some(&f.name)).count().into(),
                0usize.into(),
                "0.0".into(),
                bytes(size("/indices/bytes")),
                bytes(size("/indices/bytes")),
                bytes(used),
                bytes(left),
                bytes(disk),
                percent.map_or(Cell::No, |(d, u)| Cell::Number((100.0 * u as f64 / d as f64).floor())),
                f.ip(),
                f.ip(),
                f.name.as_str().into(),
                "dim".into(),
            ]);
        }
        let nowhere = copies.iter().filter(|c| c.node.is_none()).count();
        if nowhere > 0 {
            let mut r = vec![Cell::No; 13];
            (r[0], r[11]) = (nowhere.into(), "UNASSIGNED".into());
            out.push(r);
        }
        Ok(out)
    }

    /// Only work on snapshots runs without a request that waits for it.
    fn cat_tasks(&self, app: &App) -> Vec<Vec<Cell>> {
        let Some(j) = app.jobs.running() else { return vec![] };
        let f = facts::here(app);
        let (ip, port) = f.address();
        let begun = j.begin;
        let runs = (now_ms() - begun).max(0) as f64;
        vec![vec![
            f.id.as_str().into(),
            format!("cluster:admin/snapshot/{}", j.kind).into(),
            format!("{}:{}", f.id, begun).into(),
            "-".into(),
            "transport".into(),
            begun.to_string().into(),
            clock(Some(begun))[1].clone(),
            Cell::Number(runs * 1e6),
            Cell::Time(runs),
            f.id.as_str().into(),
            ip.into(),
            port.into(),
            f.name.as_str().into(),
            ES_VERSION.into(),
            Cell::No,
        ]]
    }

    fn cat_snapshots(&self, app: &App, table: &str, name: Option<&str>) -> Result<Vec<Vec<Cell>>> {
        if table == "repositories" {
            let l = app.engine.state_list(crate::snapshots::REPOSITORIES).into_iter();
            return Ok(l.map(|(n, d)| vec![n.into(), d["type"].as_str().unwrap_or("").into()]).collect());
        }
        let row = |s: Value| {
            let text = |k: &str| Cell::from(s[k].as_str().unwrap_or("-"));
            let n = |k: &str| Cell::from(&s["shards"][k]);
            let [from, from_time] = clock(s["start_time_in_millis"].as_i64());
            let [to, to_time] = clock(s["end_time_in_millis"].as_i64());
            vec![
                text("snapshot"),
                text("repository"),
                text("state"),
                from,
                from_time,
                to,
                to_time,
                Cell::Time(s["duration_in_millis"].as_f64().unwrap_or(0.0)),
                s["indices"].as_array().map_or(0, Vec::len).into(),
                n("successful"),
                n("failed"),
                n("total"),
                s["reason"].as_str().into(),
            ]
        };
        Ok(self.found(app, name.unwrap_or("_all"), "_all")?.into_iter().map(row).collect())
    }
}

/// Where the nodes are.
pub(super) struct Places(Vec<Facts>);

impl Places {
    pub fn new(app: &App) -> Places {
        Places(facts::known(app))
    }

    pub fn all(&self) -> &[Facts] {
        &self.0
    }

    pub fn get(&self, node: Option<&str>) -> Option<&Facts> {
        self.0.iter().find(|f| Some(f.name.as_str()) == node)
    }

    fn ip(&self, node: Option<&str>) -> Cell {
        self.get(node).map_or(Cell::No, Facts::ip)
    }

    fn id(&self, node: Option<&str>) -> Cell {
        self.get(node).map_or(Cell::No, |f| f.id.as_str().into())
    }
}

impl Call<'_> {
    /// Which copies of which parts a search would ask.
    pub(super) fn search_shards(&self, app: &App, expr: &str) -> Result<Reply> {
        let mut scope = self.scope();
        // As in Elasticsearch, nothing is missing then.
        scope.lenient |= !scope.open && !scope.closed;
        let Resolved { list, routes, .. } = self.look_as(app, expr, scope)?;
        let at = Places::new(app);
        let (mut nodes, mut indices) = (Map::new(), Map::new());
        let mut shards: Vec<((String, usize), Vec<Value>)> = Vec::new();
        for i in &list {
            let own = self.aliases_of(app, &i.name);
            let names = own.as_object().into_iter().flatten().map(|a| a.0);
            let names: Vec<_> = names.filter(|n| expr.split(',').any(|e| e == n.as_str())).collect();
            indices
                .insert(i.name.clone(), if names.is_empty() { json!({}) } else { json!({"aliases": names}) });
        }
        for c in self.copies(app, &list)? {
            let asked = list.iter().find(|i| i.name == c.index).and_then(|i| routes.parts(i));
            if asked.is_some_and(|l| !l.contains(&(c.part as u32))) {
                continue;
            }
            let node = c.node.as_deref().and_then(|n| at.get(Some(n)));
            if let Some(f) = node {
                nodes.insert(f.id.clone(), json!({"name": f.name, "transport_address": f.addr}));
            }
            let copy = json!({
                "state": c.state, "primary": c.first, "node": node.map(|f| &f.id), "relocating_node": null,
                "shard": c.part, "index": c.index
            });
            let key = (c.index, c.part);
            match shards.iter_mut().find(|s| s.0 == key) {
                Some(s) => s.1.push(copy),
                None => shards.push((key, vec![copy])),
            }
        }
        let shards: Vec<_> = shards.into_iter().map(|s| s.1).collect();
        ok(json!({"nodes": nodes, "indices": indices, "shards": shards}))
    }
}

fn recovery(r: &Recovery, at: &Places) -> Vec<Cell> {
    let (from, to) = (r.from.as_deref(), r.to.as_deref());
    let or = |c: Cell| if matches!(c, Cell::No) { "n/a".into() } else { c };
    let date = |ms: i64| -> [Cell; 2] { [format_ms(ms).into(), ms.to_string().into()] };
    let [start, start_ms] = date(r.start);
    let [stop, stop_ms] = if r.is_done() { date(r.start + r.took as i64) } else { [Cell::No, Cell::No] };
    let share = |n: u64| Cell::from(if n > 0 { "100.0%" } else { "0.0%" });
    let writes = |n: i64| Cell::from(r.writes.map_or(n, |n| n as i64).to_string());
    vec![
        r.index.as_str().into(),
        r.part.to_string().into(),
        start,
        start_ms,
        stop,
        stop_ms,
        Cell::Time(r.time() as f64),
        r.kind.to_lowercase().into(),
        r.stage.to_lowercase().into(),
        or(at.ip(from)),
        or(from.into()),
        at.ip(to),
        to.into(),
        "n/a".into(),
        "n/a".into(),
        // Nobody counts what comes from other nodes. Mostly, these are writes and not files.
        0usize.into(),
        0usize.into(),
        share(r.files as u64),
        r.files.into(),
        bytes(Some(0)),
        bytes(Some(0)),
        share(r.bytes),
        bytes(Some(r.bytes)),
        writes(-1),
        writes(0),
        if r.writes.is_some() { "100.0%" } else { "-1.0%" }.into(),
    ]
}

fn templates(app: &App, whole: bool, pattern: &str) -> Vec<Vec<Cell>> {
    let e = &app.engine;
    let names = |v: &Value| {
        let l: Vec<String> = match v {
            Value::Array(l) => l.iter().map(crate::event::display).collect(),
            Value::Null => vec![],
            v => vec![crate::event::display(v)],
        };
        Cell::from(format!("[{}]", l.join(", ")))
    };
    let list = |section: &str| e.state_list(section).into_iter().filter(|(n, _)| glob(pattern, n));
    if whole {
        let old = list("template").map(|(n, t)| {
            let order = t["order"].as_i64().unwrap_or(0).to_string();
            vec![n.into(), names(&t["index_patterns"]), order.into(), (&t["version"]).into(), "".into()]
        });
        let new = list("index_template").map(|(n, t)| {
            let order = t["priority"].as_i64().unwrap_or(0).to_string();
            let parts = names(&t["composed_of"]);
            vec![n.into(), names(&t["index_patterns"]), order.into(), (&t["version"]).into(), parts]
        });
        return old.chain(new).collect();
    }
    let users = e.state_list("index_template");
    let size = |v: &Value| v.as_object().map_or(0, Map::len);
    list("component_template")
        .map(|(n, t)| {
            let m = &t["template"]["mappings"];
            let options = size(m) - usize::from(m.get("properties").is_some());
            let uses = |t: &Value| t["composed_of"].as_array().is_some_and(|l| l.iter().any(|x| *x == n));
            let used: Vec<&str> = users.iter().filter(|(_, t)| uses(t)).map(|(n, _)| n.as_str()).collect();
            let text = |n: usize| Cell::from(n.to_string());
            vec![
                n.as_str().into(),
                (&t["version"]).into(),
                text(size(&t["template"]["aliases"])),
                text(options + size(&m["properties"])),
                text(t["template"].get("settings").map_or(0, |s| size(&flat_settings(s)))),
                text(size(&t["_meta"])),
                format!("[{}]", used.join(", ")).into(),
            ]
        })
        .collect()
}

fn objects(chosen: &[(String, usize)], rows: Vec<Vec<Option<String>>>) -> Value {
    let one = |r: Vec<Option<String>>| {
        Value::Object(chosen.iter().zip(r).map(|((n, _), c)| (n.clone(), json!(c))).collect())
    };
    rows.into_iter().map(one).collect()
}

fn yaml(chosen: &[(String, usize)], rows: &[Vec<Option<String>>]) -> String {
    if rows.is_empty() {
        return "--- []\n".into();
    }
    let mut out = String::from("---\n");
    for r in rows {
        if r.is_empty() {
            out.push_str("- {}\n");
        }
        for (at, ((n, _), c)) in chosen.iter().zip(r).enumerate() {
            let c = c.as_ref().map_or("null".into(), |c| json!(c).to_string());
            out.push_str(&format!("{} {n}: {c}\n", if at == 0 { "-" } else { " " }));
        }
    }
    out
}

fn lines(l: &[Column], chosen: &[(String, usize)], rows: Vec<Vec<Option<String>>>, names: bool) -> String {
    let mut table: Vec<Vec<String>> =
        rows.into_iter().map(|r| r.into_iter().map(Option::unwrap_or_default).collect()).collect();
    if names {
        table.insert(0, chosen.iter().map(|c| c.0.clone()).collect());
    }
    let wide = |c: usize| table.iter().map(|r| r[c].chars().count()).max().unwrap_or(0);
    let width: Vec<usize> = (0..chosen.len()).map(wide).collect();
    let mut out = String::new();
    for r in &table {
        for (at, (cell, w)) in r.iter().zip(&width).enumerate() {
            let last = at + 1 == r.len();
            let room = " ".repeat(w - cell.chars().count());
            match l[chosen[at].1].right {
                true => out.extend([&room, cell.as_str()]),
                false if last => out.push_str(cell),
                false => out.extend([cell.as_str(), &room]),
            }
            if !last {
                out.push(' ');
            }
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units() {
        let l = [(0, "0b"), (249, "249b"), (1024, "1kb"), (66_611, "65kb"), (5_767_168, "5.5mb")];
        for (n, s) in l {
            assert_eq!(human(n), s);
        }
        let l = [(0.0, "0s"), (99.0, "99ms"), (6900.0, "6.9s"), (59_040_000.0, "16.4h"), (0.25, "250micros")];
        for (n, s) in l {
            assert_eq!(human_time(n), s);
        }
    }

    #[test]
    fn tables() {
        for (n, _) in TABLES {
            let l = columns(n).unwrap();
            assert!(l.iter().any(|c| c.shown), "{n}");
            for c in &l {
                assert!(!c.about.is_empty(), "{n} {}", c.name);
                assert!(find(&l, c.name).is_some_and(|i| l[i].name == c.name), "{n} {}", c.name);
            }
        }
    }

    #[test]
    fn order_of_cells() {
        let mut l = vec![Cell::from("a"), 10u64.into(), Cell::No, Cell::Bytes(9), 2u64.into()];
        l.sort_by(compare);
        assert_eq!(l, [Cell::No, 2u64.into(), Cell::Bytes(9), 10u64.into(), "a".into()]);
    }
}
