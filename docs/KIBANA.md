# Kibana and Pudu

There are two ways to keep what you have in Kibana.

## Import dashboards into Pudu

Pudu's own web interface needs no second server. To bring dashboards along:

1. In Kibana, open **Stack Management → Saved Objects**, select the dashboards, and choose
   **Export** with *Include related objects*.
2. In Pudu, open **Dashboards → Import from Kibana** and choose the file, or send it:

```sh
curl -XPOST localhost:9200/_pudu/import/kibana --data-binary @export.ndjson
```

The JSON files of the dashboards that come with Beats 7 work as well. The answer lists every panel
that was left out or looks different, and why. Importing the same file again replaces the dashboard.

| Kibana | In Pudu |
| --- | --- |
| Lens: metric, bars, lines, areas, tables, pies, tag clouds, gauges, heat maps | yes. Pies and tag clouds become bars, heat maps become tables, areas become lines |
| Lens formulas, time shifts, `normalize_by_unit`, cumulative sums, differences, moving averages, percentages | yes |
| Older visualizations: metric, table, line, area, bar, pie, tag cloud, gauge, goal, Markdown | yes |
| Time series builder (TSVB): time series, metric, top N, gauge, Markdown | yes, with `derivative`, `positive_rate`, `filter_ratio`, `series_agg`, `calculation` and others |
| Saved searches | a table of the newest documents |
| Queries in KQL and Lucene, filters, time ranges, runtime fields, number formats | yes. KQL on nested objects is not supported |
| Charts with two scales | one chart for each scale |
| Maps, Vega, Timelion, controls, annotations, reference lines, ES\|QL | no |

On the sample dashboards of Kibana 8.17 this converts 36 of 42 panels, and the numbers are the same
as those Kibana shows. The rest are three maps and three Vega charts.

## Run Kibana on Pudu

Kibana 8.17 connects to Pudu as if it was Elasticsearch:

```sh
docker run --network host -e ELASTICSEARCH_HOSTS=http://127.0.0.1:9200 \
  -e SERVER_HOST=127.0.0.1 docker.elastic.co/kibana/kibana:8.17.0
```

Discover, dashboards with Lens, TSVB, Vega and maps, data views, saved objects, index management and
index lifecycle policies were tested with Kibana 8.17.0, by comparing its pages and its requests on
Pudu with those on Elasticsearch. Kibana itself takes 500 to 700 MB of memory, which is many times
what Pudu takes. If memory is why you are here, prefer the import.

If Pudu has [users](../README.md#configuration), Kibana needs the name and password of one with the
role `admin`, as a header in `kibana.yml`. With `elasticsearch.username` alone Kibana starts, but its
pages fail, because it only adds that user to requests it makes for itself:

```yaml
elasticsearch.hosts: ["http://127.0.0.1:9200"]
elasticsearch.customHeaders:
  Authorization: "Basic a2liYW5hOnNlY3JldA=="   # printf 'kibana:secret' | base64
```

With a [cluster](CLUSTER.md), give Kibana the addresses of all nodes, and it goes on when one of them
fails:

```yaml
elasticsearch.hosts: ["http://10.0.0.1:9200", "http://10.0.0.2:9200", "http://10.0.0.3:9200"]
```

> [!WARNING]
> Kibana sees a cluster without security, so it has **no login**. Everybody who can open Kibana can
> do what that user can do: read, change and delete all data. Keep Kibana on localhost, or put a
> proxy with a login in front of it.

What does not work, because Pudu does not have what it is made of:

- Users and roles in Kibana. Pudu has them ([SECURITY.md](SECURITY.md)), but Kibana does not log people in
  with them: everybody is the user in `kibana.yml`.
- Machine learning, transforms, rollups, snapshots, cross-cluster search and Fleet.
- ES|QL and SQL. Discover works in its usual mode, with KQL and Lucene.
- Security, Observability and Search solutions.
