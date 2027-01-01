# Snapshots

A snapshot is a copy of indices in another place: a second disk, a network drive or an S3 bucket. The
server goes on working while it is made. The API is the one of Elasticsearch, so its clients and
Curator-like scripts can use it. In the web interface, all of this is on the page *Manage*.

Copies on other nodes do not replace snapshots. They help when a machine fails, but a deleted index
is deleted on all nodes.

## Set it up

Say in `pudu.toml` where repositories may be. Nobody can make Pudu write to other places through the
API:

```toml
[snapshots]
paths = ["/mnt/backup"]
```

In a cluster, all nodes have to see the same directory there, such as one on a network drive. Pudu
checks that when a repository is registered. Then register one and make a snapshot:

```sh
curl -XPUT localhost:9200/_snapshot/backup -H 'Content-Type: application/json' \
  -d '{"type": "fs", "settings": {"location": "pudu"}}'       # /mnt/backup/pudu
curl -XPUT 'localhost:9200/_snapshot/backup/first?wait_for_completion=true'
```

Keep a repository on another disk than the data. If that disk is not mounted, Pudu notices that the
repository is gone and does not write to the empty directory instead.

### S3

Any server that speaks the language of S3 will do. The keys stay in `pudu.toml`:

```toml
[snapshots.s3.default]
endpoint = "https://s3.eu-central-1.amazonaws.com"
region = "eu-central-1"
access_key = "..."
secret_key = "..."
```

```sh
curl -XPUT localhost:9200/_snapshot/cloud -H 'Content-Type: application/json' \
  -d '{"type": "s3", "settings": {"bucket": "my-backups", "base_path": "pudu"}}'
```

With several `[snapshots.s3.*]`, `"client"` says which one to use. The keys need to read, write, list and
delete objects in the bucket.

## By the clock

```sh
curl -XPUT localhost:9200/_slm/policy/nightly -H 'Content-Type: application/json' -d '{
  "schedule": "0 30 1 * * ?",
  "name": "<nightly-{now/d}>",
  "repository": "backup",
  "config": {"indices": "*"},
  "retention": {"expire_after": "30d", "min_count": 7}
}'
```

The schedule is a cron expression with seconds, in UTC, or an interval such as `12h`. When the server
was off at that time, the snapshot is made after the next start. Old snapshots of the policy are deleted
after a new one was made, never without one.

`GET /_slm/policy` shows when each one ran last and what went wrong. Failures are in the log of the server
too. Look at it now and then, and try to restore something: a backup that nobody has ever restored is
only a hope.

## Get something back

```sh
curl -XPOST 'localhost:9200/_snapshot/backup/first/_restore?wait_for_completion=true' \
  -H 'Content-Type: application/json' -d '{
  "indices": "logs-2026.12.*",
  "rename_pattern": "(.+)", "rename_replacement": "restored-$1"
}'
```

- An index that is open is not replaced. [Close](INDICES.md#close-an-index) or delete it first, or restore under another name as above.
  A closed one is gone when the restored one takes its place, and that is open. Its aliases are replaced too, unless
  `include_aliases` is `false`.
- Until it is complete, a restored index does not show up in searches for patterns, and nobody can write to
  it. If something fails, nothing of it stays.
- `"include_global_state": true` also brings back templates, pipelines, policies, scripts, sets of
  synonyms, dashboards, saved searches and alert rules. Those that have the same name now are replaced, others stay.
- Lifecycle policies and retention rules leave a restored index alone for a day. After that, they
  delete it if it is too old. Remove the policy with `"ignore_index_settings": ["index.lifecycle.*"]`.

**After a total loss**, start an empty server with the same `[snapshots]`, register the repository with
the same settings, and restore the last snapshot with the global state. Users, certificates and pipeline files are in
the configuration, not in snapshots: keep copies of these as well.

A snapshot can go from a single server to a cluster and back, and to one with another number of nodes
or copies.

## What it costs

The files of an index never change, only new ones are added. A snapshot contains those that are not in the
repository yet, so the first one takes the longest. 200,000 log events (32 MB on disk, 84 MB as JSON) took
0.1 seconds and 26 MB; the next one less than 10 ms and no space. The server needed 43 MB of memory at most. Merging
indices makes new files, which are then copied again.

Restoring takes about as long on a single server. In a cluster, documents are written again, which takes as
long as loading them did.

`max_snapshot_bytes_per_sec` and `max_restore_bytes_per_sec` (`"20mb"`) in the settings of a repository keep
the rest of the machine responsive.

## Good to know

- Only one server or cluster may write to a repository. Others can register it with `"readonly": true`.
- Snapshots of Elasticsearch cannot be read, and Elasticsearch cannot read these. Use `_reindex` or an
  `elasticsearch` output to move data.
- One thing is done at a time. While a snapshot is made, another one is refused with status 503.
- When another node comes to lead the cluster, the snapshot that is being made ends with "was aborted" and
  has to be started again. For a policy, the new leader does that by itself.
- When a snapshot is broken off, what it copied stays for a day, so that the next one is quicker.
  `POST /_snapshot/backup/_cleanup` or the next deletion removes it after that.
- Every piece of data has a checksum, which is compared when it is restored. A damaged piece is an
  error, never wrong data.
- Snapshots are not encrypted. Use an encrypted disk or the encryption of the S3 server.
- `partial`, `_status`, `_clone`, `_verify` and `_cat/snapshots` work as in Elasticsearch. Feature states
  and searchable snapshots do not exist.

## How this was tested

[tests/snapshots.rs](../tests/snapshots.rs) compares every document before and after, on single servers and
in clusters. [bench/snapshot_crash.py](../bench/snapshot_crash.py) kills the server while it makes, deletes and
restores snapshots: in 68 kills, every snapshot that was reported as complete came back whole. S3 was tested
with MinIO and the Versity gateway. Not tested: indices larger than a few hundred megabytes, and S3 at Amazon itself.
