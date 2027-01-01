# ES|QL and SQL

Both query languages of Elasticsearch, as version 8.17 has them:

```sh
curl 'localhost:9200/_query?format=txt' -H 'Content-Type: application/json' -d '{
  "query": "FROM logs-* | WHERE status >= 500 | STATS errors = COUNT(*) BY host.name | SORT errors DESC"
}'
curl 'localhost:9200/_sql?format=txt' -H 'Content-Type: application/json' -d '{
  "query": "SELECT host.name, COUNT(*) AS errors FROM \"logs-*\" WHERE status >= 500 GROUP BY host.name"
}'
```

Answers are JSON, or with `format` also `txt`, `csv` and `tsv`. Who may read an index may use both on it,
and roles that show only some documents do so here too.

## What works

| | |
| --- | --- |
| ES\|QL, commands | `FROM` with patterns and `METADATA`, `ROW`, `SHOW INFO`, `WHERE`, `EVAL`, `STATS … BY`, `STATS … WHERE`, `KEEP`, `DROP`, `RENAME`, `SORT`, `LIMIT`, `DISSECT`, `GROK`, `MV_EXPAND`, `LOOKUP JOIN`, [`ENRICH`](ENRICH.md#in-a-query) |
| ES\|QL, search | `MATCH`, the `:` operator, `QSTR`, `KQL` |
| ES\|QL, requests | `params`, `filter`, `columnar`, `drop_null_columns`, `time_zone`, `_query/async` |
| SQL, statements | `SELECT` with `DISTINCT`, `TOP`, `WHERE`, `GROUP BY`, `HAVING`, `ORDER BY`, `LIMIT` and a query within `FROM`; `SHOW TABLES`, `SHOW COLUMNS`, `SHOW FUNCTIONS`, `SHOW CATALOGS`, `DESCRIBE` |
| SQL, search | `MATCH`, `QUERY`, `SCORE()` |
| SQL, requests | `params`, `filter`, `fetch_size` and `cursor`, `columnar`, `time_zone`, `field_multi_value_leniency`, `_sql/async`, `_sql/close` |

`SHOW FUNCTIONS` lists the functions of SQL.

**Are the answers the same?** [bench/diff_table.py](../bench/diff_table.py) sends 1,417 queries to
Elasticsearch 8.17.4 and to Pudu, and compares names and types of the columns, all rows, warnings, and
which queries are refused. 1,383 agree. The other 34 are meant to be different:

| | Elasticsearch | Pudu |
| --- | --- | --- |
| `PERCENTILE`, `PERCENTILE_RANK` in SQL | estimates | exact, up to the limit on memory |
| `LAST(x, y)` in SQL | may be null | the last value that is not null, as documented |
| `HAVING` without `GROUP BY` | ignored | works |
| `1/0`, or numbers that are too large, in SQL | an internal error | an error that says what is wrong |
| `ORDER BY` with a function on a text | null comes first | null comes last, as everywhere else |
| Calculations with a `float` | keep 32 bits at times | always have 64 bits |
| `status::VARCHAR` without a name | is called `status` | is called `status::VARCHAR` |
| `note > 'b'` on a full text | compares its single words | compares all of it |
| `EVAL r = x NOT IN (1, null)` | null for every row | false where `x` is 1, and null elsewhere |
| `many + 0 IN (0.5, 1.5)` in SQL | cuts the decimals of the list off | compares them |
| `nums + 1 = 4` on a list of numbers | true if any of them fits | about the first one |
| Fields within `nested` in SQL | can be used | cannot be used |
| Scores | weigh the length of texts | do not, as in searches |

## What is missing

- Nanoseconds: a [`date_nanos`](MAPPINGS.md#dates) is a date with milliseconds here.
- Drivers for JDBC and ODBC, and so programs that only connect with them. The REST API works.
- Commands that came after 8.17, such as `INLINE STATS`, `CHANGE_POINT`, `FORK` and `SAMPLE`.
- In SQL: the type `TIME`, functions on shapes, `_sql/translate`, `runtime_mappings` in a request
  (those in the mapping work), `PIVOT`, and `IN` with a query, which Elasticsearch does not have either.
- The answer formats `yaml`, `cbor`, `smile` and `arrow`. Whoever asks for them with the parameter `format`
  gets an error, and with the header `Accept` gets JSON.
- A request in the URL (`?source=…`). It has to be in the body, also with `GET`.

## Limits

Where the index can answer a part of a query, it does. The rest is computed row by row, in batches, so
that memory does not grow with the number of documents. What has to be kept, which is groups, rows to
sort and lists of values, may take 128 MB for each query. More is refused with status 429:

- `ORDER BY` in SQL without `LIMIT` keeps all rows. With `LIMIT`, only that many are kept.
- `COUNT_DISTINCT`, `VALUES` and percentiles keep the values that they see.

A query of ES|QL returns 1,000 rows if it does not say how many, and never more than 10,000. SQL has no
such limit: `fetch_size` rows come at once, 1,000 if nothing else is said, and a `cursor` for the next ones.
A cursor shows the index as it was when the query began. It is kept for `page_timeout`, 45 seconds by
default, after each page.

`LOOKUP JOIN` and `ENRICH` read the other index into memory, so that has to be a small one: 1,000,000 documents at most.

A query can have up to 1,000,000 bytes, 10,000 columns, 100 levels of parentheses and 300 operators in a
row; `AND` and `OR` do not count for the latter. An expression has at most 400 levels, together with those
of what its names stand for.

## Speed

Median time in milliseconds of ten runs of [bench/speed_table.py](../bench/speed_table.py), with 200,000 log
lines in one index, Elasticsearch 8.17.4 and Pudu on the same machine, and the request cache of
Elasticsearch turned off. With it, Elasticsearch answers the same grouping in SQL a second time in about
5 ms; Pudu has no such cache.

| Query | Elasticsearch | Pudu |
| --- | ---: | ---: |
| `STATS COUNT(*)` | 3.5 | 0.5 |
| `STATS COUNT(*) BY level.keyword` | 11.5 | 4.6 |
| `STATS AVG(duration_ms), MAX(http.bytes) BY host.name.keyword` | 18.8 | 8.1 |
| `WHERE http.status >= 500 \| STATS c = COUNT(*) BY http.path.keyword \| SORT c DESC \| LIMIT 10` | 9.1 | 2.7 |
| `STATS COUNT(*) BY BUCKET(@timestamp, 1 hour)` | 10.5 | 6.7 |
| `STATS COUNT_DISTINCT(client.ip.keyword)` | 51.5 | 8.0 |
| `EVAL kb = http.bytes / 1024.0 \| STATS SUM(kb), MEDIAN(duration_ms) BY http.method.keyword` | 43.9 | 13.0 |
| `SORT @timestamp DESC \| LIMIT 100` | 34.7 | 27.8 |
| `WHERE message LIKE "*timeout*" \| STATS COUNT(*)` | 553.5 | 217.9 |
| `DISSECT message "%{verb} %{path} %{}" \| STATS COUNT(*) BY verb` | 694.9 | 214.8 |
| `SELECT COUNT(*)` | 5.8 | 0.6 |
| `SELECT level.keyword, COUNT(*) GROUP BY level.keyword` | 14.0 | 5.4 |
| `SELECT host.name.keyword, AVG(duration_ms), MAX(http.bytes) GROUP BY host.name.keyword` | 26.4 | 10.7 |
| `SELECT http.path.keyword, COUNT(*) c WHERE http.status >= 500 GROUP BY 1 ORDER BY c DESC LIMIT 10` | 17.8 | 3.0 |
| `SELECT COUNT(DISTINCT client.ip.keyword)` | 16.1 | 11.0 |
| `SELECT * ORDER BY "@timestamp" DESC LIMIT 100` | 55.1 | 23.3 |
| `SELECT COUNT(*) WHERE LENGTH(host.name.keyword) = 5` | 42.8 | 9.3 |

On a field that is `text`, ES|QL has to read the documents in Elasticsearch, and grouping by one took
about 480 ms there. Pudu uses the `.keyword` field below it by itself if there is one that has all of the
text.
