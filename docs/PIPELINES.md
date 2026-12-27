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

Processors can have an `if` and an `on_failure`. `script` runs [Painless](SCRIPTS.md) with `ctx`.
A pipeline may change `_index` to send a document elsewhere, and may call others with `pipeline`.
`enrich` adds what [other indices know](ENRICH.md).
