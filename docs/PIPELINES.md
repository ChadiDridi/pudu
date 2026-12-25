# Pipelines: details

What Pudu does differently from Logstash, and what is easy to miss. `pudu pipeline check FILE`
finds unknown plugins and options, bad patterns and mistakes in scripts before anything runs.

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
