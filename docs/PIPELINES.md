# Pipelines: details

What Pudu does differently from Logstash, and what is easy to miss. `pudu pipeline check FILE`
finds unknown plugins and options, bad patterns and mistakes in scripts before anything runs.

## Inputs

| Input | Notes |
| --- | --- |
| `beats`, `tcp`, `udp`, `http`, `syslog` | Listen; TLS see [below](#tls-for-inputs) |
| `file`, `stdin`, `generator` | |
| `kafka` | Member of a consumer group, all kinds of compression, TLS and SASL like the output |
| `redis` | `list`, `channel` or `pattern_channel` |
| `s3` | Every object once, `.gz` too; copies and deletes them if you want |
| `jdbc` | PostgreSQL, MySQL and MariaDB, without Java and drivers |
| `elasticsearch` | Reads all documents that a query finds, there or in another Pudu |
| `http_poller`, `exec`, `heartbeat` | With `interval` or `schedule` |

Inputs that fetch something go on where they stopped: their places are in `data/inputs`. Give an input an
`id`, and it keeps its place when you change its other options.

**Nothing is lost, but something may come twice.** An input takes the next step at the other system only when
the events are stored here. After a crash or an outage, the last ones are read again. If this matters, set
`document_id` in the output to something that belongs to the event. The exceptions are `udp` and the channels of
`redis`, where nobody keeps what was not received.

If the other system cannot be reached, the input tries again, at first after a second and later once a minute,
and says so in the log. With a `schedule` or `interval`, it waits for the next time.

### kafka

```
input {
  kafka {
    bootstrap_servers => "kafka-1:9092,kafka-2:9092"
    topics => ["logs"]                # or topics_pattern
    group_id => "pudu"                # the default is "logstash"
    auto_offset_reset => "earliest"   # for a new group; the default is latest
    codec => json
    decorate_events => "basic"        # [@metadata][kafka]: topic, partition, offset, key, ...
  }
}
```

Several nodes or programs with the same `group_id` divide the partitions among each other, and Java programs may be
among them. The members have to agree on the `range` assignment, the default of Logstash. Messages from
transactions that were aborted are read as well (`read_uncommitted`, also a default). Kafka 0.11 or newer is needed.

### redis

Entries of a list are first moved to a second list, `{key}:pudu:...`, and removed from there when they are
stored. Logstash loses what it has just taken when it is killed. `path` (sockets) is not supported.

### s3

Works with S3 and servers like it (`endpoint`, `force_path_style => true` for most of them). Without keys in the
configuration, `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` are taken from the environment; roles of machines
are not supported. `delete`, `backup_to_bucket` and `backup_to_dir` happen after an object is stored here.
`watch_for_new_files => false` reads once.

### jdbc

```
input {
  jdbc {
    jdbc_connection_string => "jdbc:postgresql://db/shop?sslmode=verify-full"
    jdbc_user => "reader"
    jdbc_password_filepath => "/etc/pudu/db-password"
    schedule => "*/5 * * * *"         # without: once at every start
    statement => "SELECT * FROM orders WHERE changed_at > :sql_last_value ORDER BY changed_at"
    use_column_value => true
    tracking_column => "changed_at"
    tracking_column_type => "timestamp"
  }
}
```

- Options about drivers (`jdbc_driver_library` and so on) may stay and do nothing. Oracle, SQL Server and others are
  not supported.
- Rows are read one after another. A large table needs no paging and little memory, but the database has to
  keep the statement open until everything is stored.
- TLS is used if the server can do it. The certificate is only checked with `sslmode=verify-full` (PostgreSQL) or
  `sslMode=VERIFY_IDENTITY` (MySQL), against the authorities of the system or `sslrootcert=FILE`. Without one of
  these, somebody in between can read along. MySQL 8 wants TLS for the first login of a user.
- `jdbc_default_timezone` is the time zone of the session, and of times without one. The default is UTC, while
  Logstash takes that of the machine.
- The user needs nothing but `SELECT`. Give it no more.

### elasticsearch

```
input {
  elasticsearch {
    hosts => ["https://old:9200"]
    api_key => "id:key"
    index => "logs-*"
    query => '{"query": {"range": {"@timestamp": {"gte": "now-30d"}}}}'
    docinfo => true
  }
}
output {
  elasticsearch {
    index => "%{[@metadata][input][elasticsearch][_index]}"
    document_id => "%{[@metadata][input][elasticsearch][_id]}"
  }
}
```

This is how data moves to Pudu. Without `schedule`, it reads everything once and remembers that it is done, also
when Pudu starts again. Logstash would begin from the start. Remove its file in `data/inputs`
to read again. If it is interrupted, it starts over, so keep `document_id`. Mappings are not copied: make
an index template first if the fields should not be guessed.

### http_poller, exec and heartbeat

`schedule` is a cron line (`*/5 * * * *`, with seconds in front if there are six fields, with a time zone behind if
you want) or `every 10s`. A request that fails becomes an event with the tag `_http_request_failure`. `exec` runs its
command with the rights of Pudu: whoever may write the configuration file may run everything.

The codec `json` reads a whole answer. If it is several lines of JSON, each of them becomes an event.

## Outputs

| Output | Notes |
| --- | --- |
| `elasticsearch` | This server or another one, see below |
| `kafka` | Acknowledgements `1` and `all`; `gzip`, `zstd` or no compression; TLS, SASL `PLAIN` and `SCRAM-SHA-256` |
| `redis` | `list` or `channel`, with password, database and TLS |
| `http` | Formats `json`, `json_batch`, `form` and `message`, retries for the usual status codes |
| `tcp`, `udp`, `syslog` | Newline-separated JSON unless a codec is given; TLS for `tcp`; RFC 3164 and 5424 for `syslog` |
| `email` | STARTTLS or port 465, `AUTH PLAIN` |
| `file`, `stdout`, `null` | |

**This server or another one?** An `elasticsearch` output without `hosts`, or whose `hosts` are all
`localhost` or `127.0.0.1` with the port Pudu itself listens on, writes straight into the local
store without going through HTTP. `output { pudu { index => "..." } }` always does. Any other host
is a remote server, and gets bulk requests. In version 0.1 every host meant this server.

If one of several outputs is unreachable, a batch is retried only there. The others do not get it
twice. An event that a remote server refuses for good goes to the dead letter file.

## TLS for inputs

`beats`, `tcp` and `http` take the options of Logstash:

```
input {
  beats {
    port => 5044
    ssl_enabled => true
    ssl_certificate => "/etc/pudu/server.pem"
    ssl_key => "/etc/pudu/server.key"
    ssl_client_authentication => "required"          # optional
    ssl_certificate_authorities => ["/etc/pudu/ca.pem"]
  }
}
```

Keys are PEM files without a password.

## geoip

Pudu does not come with a database, because the licences do not allow it. Put
`GeoLite2-City.mmdb` (free, with an account at MaxMind) or a compatible file such as DB-IP Lite into
the directory `geoip` inside the data directory, or give a full path with `database => "..."`. A new
version of the file is picked up without a restart. The file is mapped into memory, so it does not
count against a small device the way loading it would.

## useragent

The rules are those of [uap-core](https://github.com/ua-parser/uap-core), which Elasticsearch and
Logstash use too. They are part of the program and compiled only when an agent needs them.

## ruby

The `ruby` filter runs a subset of Ruby in an interpreter that is part of Pudu. There is no Ruby
installation involved, no `require`, and no access to files, the network or other programs.

What works: `event.get`, `event.set`, `event.remove`, `event.tag`, `event.cancel`, `event.to_hash`
and `event.timestamp`; `init`; local and instance variables; strings with `#{}`, symbols, arrays,
hashes, ranges, regular expressions; `if`, `unless`, `case`, `while`, `until`, `begin`/`rescue`;
methods with blocks; the common methods of `String`, `Array`, `Hash`, `Integer`, `Float`, `Time`
and `JSON`. What does not: classes, lambdas, splat arguments, global variables, here-documents,
`path => "script.rb"`, and digests. A script may take 5 million steps and build 64 MB per event.

## Ingest pipelines

They work as in Elasticsearch 8.17: 110,000 documents were sent through 1,800 pipelines on both
([bench/diff_ingest.py](../bench/diff_ingest.py)), and what is different is [listed below](#what-is-different).

| For | Processors |
| --- | --- |
| Fields | `set`, `append`, `remove`, `rename`, `convert`, `dot_expander`, `foreach`, `script` ([Painless](SCRIPTS.md)) |
| Texts | `lowercase`, `uppercase`, `trim`, `gsub`, `split`, `join`, `sort`, `html_strip`, `urldecode`, `bytes`, `fingerprint`, `redact` |
| Lines of logs | `grok`, `dissect`, `csv`, `json`, `kv`, `date`, `user_agent`, `uri_parts` |
| Networks | `geoip` and `ip_location` ([needs a file](#geoip)), `network_direction`, `community_id`, `registered_domain` |
| More data | [`enrich`](ENRICH.md) |
| Where to and whether | `pipeline`, `reroute`, `date_index_name`, `drop`, `fail`, `terminate` |

All of them take `if`, `tag`, `description`, `ignore_failure` and `on_failure`. Values with `{{field}}` are
Mustache templates. `POST /_ingest/pipeline/_simulate?verbose` shows a document after each step.

**When something fails.** The `on_failure` of a processor runs in its place, and the pipeline goes on. The
`on_failure` of the pipeline runs once, and then the pipeline ends. Without either, the document is refused. In both,
`{{_ingest.on_failure_message}}`, `_processor_type`, `_processor_tag` and `_pipeline` tell what happened.

**Which documents.** `index.default_pipeline` is for requests without `pipeline`, `index.final_pipeline` comes after
it, always. New documents go through both. So does the whole document that a single `_update` makes, while an
`update` in `_bulk` only sends documents through them that did not exist. That is what Elasticsearch does.

**To another index.** `reroute`, or a pipeline that sets `_index`. After `reroute`, the default pipeline of the
other index runs too, and the final pipeline is always that of the last index. Whoever writes needs the right to
write there.

**Patterns.** `grok` has the patterns of Logstash, the old ones and with `"ecs_compatibility": "v1"` those with
names of the Elastic Common Schema. `GET /_ingest/processor/grok` lists them. `gsub`, `split` and the others take
regular expressions of Java.

**Dates.** All patterns of Java, in 58 languages (`"locale": "de"`), and the names `ISO8601`, `UNIX`, `UNIX_MS`
and `TAI64N`.

**Limits.** A document that needs more than 192 MB of memory, 1,000 levels or a minute in its pipelines fails, so
that a mistake in one of them does not stop the server. Scripts [have their own](SCRIPTS.md).
Each run of a script reads the whole document, so for long lists write the loop into the script and do not put the
script into `foreach`.

### What is different

- `attachment`, `inference`, `circle`, `geo_grid` and `set_security_user` are missing.
- Mistakes that Elasticsearch finds with the first document are found when the pipeline is stored: unknown methods
  in scripts and unknown formats of dates.
- The texts of some errors, above all those of JSON and regular expressions that cannot be read.
- `_routing` can be set, but does nothing.

### Pipelines from before 0.14

Up to 0.13, processors were more forgiving than in Elasticsearch. Now they are not, so look at your pipelines
when you update, best with `_simulate`:

- A value of the wrong type is a failure. `lowercase` does not make a text of a number, and `convert` does not make
  a number of `true`. `bytes` needs a unit.
- The `on_failure` of a pipeline ends it. Before, it ran in place of the processor, and the rest went on.
- `separator` of `split` is a regular expression, so `|` has to be written `\\|`. Empty parts at the end are left out.
- `date` writes times in the `timezone` it was given, and `ISO8601` needs the `T`.
- `rename` fails if the new field is there already.
- `_update` goes through the default and the final pipeline. Before, it went through none.

Pipelines that are stored stay, and unknown options in them are ignored as before. One with something in it that
cannot work fails for each document and says why. To store it again, it has to be right.
While nodes of both versions run, pipelines are checked as the older ones do it.
