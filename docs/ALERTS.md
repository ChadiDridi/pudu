# Alerts

A rule is a search that runs every so often. When its number is above or below a limit, Pudu sends
a message, and another one when that is over. Rules are made on the page *Alerts* of the web UI,
which shows the number over time next to the limit, or through the API:

```sh
curl -XPUT localhost:9200/_pudu/alert/error-rate -H 'Content-Type: application/json' -d '{
  "name": "Error rate", "index": "logs-*",
  "metric": "share", "match": "status:>=500", "group_by": "host.keyword",
  "above": 5, "window": "5m", "every": "1m", "for": "3m", "documents": 3,
  "actions": [{"type": "slack", "url": "https://hooks.slack.com/services/..."}]
}'
```

> Error rate: percent of documents in 5m, above 5
> - web-2: 17.308
>
> GET /cart/5055 failed: timeout …

## Rules

| Setting | Default | |
| --- | --- | --- |
| `index` | | Indices, data streams or patterns |
| `above`, `below` | | The limits. At least one is needed |
| `query` | everything | Lucene syntax, or a query as in `_search` |
| `metric` | `count` | `count`, `avg`, `sum`, `min`, `max`, `cardinality`, `percentile`, or `share`: how many percent of the documents also match `match` |
| `field` | | What the metric is computed of |
| `percentile` | | Which one, such as `95` |
| `group_by` | | A field or a list of them. Each value is watched on its own |
| `window` | `5m` | How far back each run looks |
| `every` | `1m` | Time between runs, at least `1s` |
| `for` | at once | The limit has to be crossed in every run of this time |
| `remind` | never | Send the message again after this long |
| `documents` | `0` | How many of the newest matching documents to quote, at most 20 |
| `message` | automatic | Text with [names in braces](#messages) |
| `actions` | none | Where to send messages |
| `enabled` | `true` | |
| `groups` | `1000` | The most groups to look at, the worst ones first |
| `remember` | `1d` | See below |
| `time_field` | `@timestamp` | |

**Something that stopped.** `"below": 1` finds what sends nothing any more. With `group_by`, each
value seen within `remember` is expected to go on, so one rule watches all machines:

```json
{"name": "Host is silent", "index": "metrics-*", "group_by": "host.name", "below": 1, "window": "5m"}
```

After a start, rules with `below` wait for one `window`, at most an hour, because nothing could
arrive before. An index that does not exist counts as empty. For the other metrics, no data is
neither too much nor too little.

All groups that cross the limit in the same run are in one message. Rules see documents once they
are stored: if a shipper is late by more than `window`, they are missed.

## Actions

| `type` | Settings |
| --- | --- |
| `webhook` | `url`, `method` (`POST`), `headers`, `body`, `ca`, `insecure` |
| `slack` | `url` of an incoming webhook. Mattermost, Rocket.Chat and Discord (add `/slack` to its address) understand the same |
| `email` | `to`, `subject`. Needs `[smtp]` in [pudu.toml](../pudu.example.toml) |
| `log` | A line in the log of the server |

`"on": ["firing"]` or `"on": ["recovered"]` limits an action to one of the two.

Without `body`, a webhook gets everything there is to know as JSON. A `body` that is JSON is sent as
such, with the names in its texts replaced. A text is sent as it is, for example to
[ntfy](https://ntfy.sh):

```json
{"type": "webhook", "url": "https://ntfy.sh/my-topic", "body": "{{message}}", "headers": {"Title": "Pudu"}}
```

If a receiver cannot be reached, Pudu tries again after 5 s, then after twice the time, and so on for
about five hours. This goes on after a restart. The others do not get the message twice.

Users who may only read see rules without paths of addresses, headers and bodies, because those
often contain secrets.

## Messages

`message`, `subject` and `body` can use `{{message}}`, `{{status}}` (`firing` or `recovered`),
`{{rule.name}}`, `{{rule.id}}`, `{{rule.index}}`, `{{value}}` (of the first group), `{{group}}`,
`{{count}}` (of groups), `{{limit}}`, `{{what}}`, `{{time}}` and `{{documents}}`.

Every message is also a document in the data stream `pudu-alerts`, with what became of its actions.
It is kept for 90 days; change `data_retention` in the index template `pudu-alerts` for another time.

## API

| Request | |
| --- | --- |
| `GET /_pudu/alert`, `GET /_pudu/alert/{id}` | Rules with their status, what fires, and the last run |
| `PUT /_pudu/alert/{id}` | Creates or replaces a rule. It then starts afresh |
| `POST /_pudu/alert` | Creates a rule with an id made of its name |
| `DELETE /_pudu/alert/{id}` | |
| `POST /_pudu/alert/{id}/_mute?for=2h`, `DELETE /_pudu/alert/{id}/_mute` | No messages for a while. What still fires afterwards is told then |
| `POST /_pudu/alert/_test` | Runs a rule once without storing it. With `?send=true` it also sends the message |
