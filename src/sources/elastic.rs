//! Reads documents out of Elasticsearch, OpenSearch or another Pudu.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::times::Times;
use super::{Ctx, Source};
use crate::event::{Event, Path};
use crate::filters::Opts;
use crate::net::Http;
use crate::outputs::{tls, Url};

pub struct Elastic {
    urls: Vec<Url>,
    auth: Option<String>,
    http: Http,
    index: String,
    query: Value,
    scroll: String,
    about: Option<(Path, Vec<String>)>,
    target: Option<Path>,
    schedule: Option<Times>,
}

#[derive(Serialize, Deserialize, Default)]
struct Place {
    done: bool,
}

impl Elastic {
    pub fn new(o: &mut Opts) -> Result<Elastic> {
        o.ignore(&["slices", "search_api", "retries", "connect_timeout_seconds", "socket_timeout_seconds"]);
        for k in ["cloud_id", "proxy", "ca_trusted_fingerprint", "tracking_field"] {
            ensure!(o.str(k).is_none(), "{k} is not supported");
        }
        let what = o.str("response_type").unwrap_or_else(|| "hits".into());
        ensure!(what == "hits", "response_type => {what} is not supported, only hits");
        let mut hosts = o.strs("hosts");
        if hosts.is_empty() {
            hosts.push("localhost:9200".into());
        }
        let (user, password, key) = (o.str("user"), o.str("password"), o.str("api_key"));
        let docinfo = o.bool("docinfo", false)?;
        let place = o.str("docinfo_target").unwrap_or_else(|| "[@metadata][input][elasticsearch]".into());
        let mut fields = o.strs("docinfo_fields");
        if fields.is_empty() {
            fields = ["_index", "_type", "_id"].map(String::from).to_vec();
        }
        let q = o.str("query").unwrap_or_else(|| r#"{"sort": ["_doc"]}"#.into());
        let mut query: Value = serde_json::from_str(&q).context("query must be JSON")?;
        ensure!(
            query.is_object(),
            "query must be a JSON object, such as {{\"query\": {{\"match_all\": {{}}}}}}"
        );
        let size = o.num("size")?.unwrap_or(1000).clamp(1, 10_000);
        if query.get("size").is_none() {
            query["size"] = json!(size);
        }
        let secure = hosts.iter().any(|h| h.starts_with("https://"));
        let t = tls(o, secure)?;
        Ok(Elastic {
            urls: hosts.iter().map(|h| Url::new(h, 9200, t.is_some())).collect(),
            auth: match (key, user) {
                (Some(k), _) => Some(crate::outputs::api_key(&k)),
                (None, Some(u)) => Some(crate::net::basic(&u, &password.unwrap_or_default())),
                _ => None,
            },
            http: Http::new(
                &t.unwrap_or_default(),
                Duration::from_secs(o.num("request_timeout_seconds")?.unwrap_or(60).max(1) as u64),
            )?,
            index: o.str("index").unwrap_or_else(|| "logstash-*".into()),
            query,
            scroll: o.str("scroll").unwrap_or_else(|| "1m".into()),
            about: docinfo.then(|| (Path::new(&place), fields)),
            target: o.str("target").map(|t| Path::new(&t)),
            schedule: o.str("schedule").map(|s| Times::parse(&s)).transpose()?,
        })
    }

    fn call(&self, u: &Url, method: &str, path: &str, body: &Value) -> Result<Value> {
        let auth = self.auth.as_deref().or(u.auth.as_deref());
        let h: Vec<(&str, &str)> = auth.iter().map(|a| ("authorization", *a)).collect();
        let a = self.http.json(method, &format!("{}{path}", u.base), &h, body)?;
        serde_json::from_slice(&a.body).context("unexpected answer, is this Elasticsearch?")
    }

    /// Reads everything once. False if the server stops.
    fn once(&self, ctx: &Arc<Ctx>) -> Result<bool> {
        let index = self.index.replace('/', "%2F").replace(' ', "%20");
        let path = format!("/{index}/_search?scroll={}", self.scroll);
        let mut last = anyhow::anyhow!("no hosts");
        // All that follows is known only to the one that was asked first.
        let begun = self.urls.iter().find_map(|u| match self.call(u, "POST", &path, &self.query) {
            Ok(v) => Some((u, v)),
            Err(e) => {
                last = anyhow::anyhow!("{e:#}");
                None
            }
        });
        let Some((u, mut v)) = begun else { return Err(last) };
        loop {
            let failed = v["_shards"]["failed"].as_u64().unwrap_or(0);
            ensure!(
                failed == 0 && v["timed_out"] != true,
                "{failed} shards did not answer: {}",
                v["_shards"]["failures"]
            );
            let id = v["_scroll_id"].clone();
            let Value::Array(hits) = v["hits"]["hits"].take() else {
                anyhow::bail!("unexpected answer, is this Elasticsearch?")
            };
            let end = hits.is_empty();
            if !end && !ctx.send(hits.into_iter().map(|h| self.event(h)).collect(), None) || ctx.stopping() {
                return Ok(false);
            }
            if end {
                // It goes away by itself too.
                let _ = self.call(u, "DELETE", "/_search/scroll", &json!({"scroll_id": id}));
                return Ok(true);
            }
            v = self.call(u, "POST", "/_search/scroll", &json!({"scroll": self.scroll, "scroll_id": id}))?;
        }
    }

    fn event(&self, mut hit: Value) -> Event {
        let source = match hit["_source"].take() {
            Value::Object(m) => m,
            _ => Default::default(),
        };
        let mut e = match &self.target {
            None => Event::from_map(source),
            Some(t) => {
                let mut e = Event::from_map(Default::default());
                e.set(t, source.into());
                e
            }
        };
        if let Some((p, fields)) = &self.about {
            let m: serde_json::Map<String, Value> =
                fields.iter().filter_map(|f| Some((f.clone(), hit.get(f)?.clone()))).collect();
            e.set(p, m.into());
        }
        e
    }
}

impl Source for Elastic {
    fn identity(&self) -> String {
        let u: Vec<&str> = self.urls.iter().map(|u| u.base.as_str()).collect();
        format!("{}\n{}\n{}", u.join(","), self.index, self.query)
    }

    fn run(self: Box<Self>, ctx: Arc<Ctx>) {
        if let Some(s) = &self.schedule {
            while ctx.wait_for(s) {
                match self.once(&ctx) {
                    Ok(true) => {}
                    Ok(false) => return,
                    Err(e) => ctx.warn(&e),
                }
            }
            return;
        }
        // Moving everything here once is enough, also if this server starts again.
        if ctx.load::<Place>().is_some_and(|p| p.done) {
            return;
        }
        if ctx.insist(|| self.once(&ctx)) == Some(true) {
            let c = ctx.clone();
            ctx.send(vec![], Some(Box::new(move || c.save(&Place { done: true }))));
        }
    }
}
