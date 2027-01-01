//! How long aggregations take, for `profile`.

use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value};

use super::{Node, Plan};
use crate::mapping::Target;
use crate::profile::{breakdown, Spent};

/// What an aggregation takes in all segments of a place, with those inside of it.
#[derive(Default)]
pub struct Clock {
    /// Begins with a segment.
    begin: Spent,
    /// Looks at documents.
    collect: Spent,
    /// Does what had to wait for all documents.
    after: Spent,
    /// Puts together what comes out.
    build: Spent,
    /// How many buckets there are, in each segment.
    buckets: Spent,
}

impl Clock {
    pub fn collected(&self, since: Instant, docs: usize) {
        self.collect.add(since, docs as u64);
    }
}

/// Gives a clock to each of them, also to those inside.
pub fn measure(plans: &mut [Plan]) {
    for p in plans {
        p.clock = Some(Arc::default());
        measure(&mut p.subs);
    }
}

/// What they took, if they have clocks.
pub fn told(plans: &[Plan]) -> Vec<Value> {
    plans.iter().filter_map(Plan::told).collect()
}

/// The names of some aggregations.
pub fn names(plans: &[Plan]) -> Vec<&str> {
    plans.iter().map(|p| p.agg.name.as_str()).collect()
}

impl Plan {
    fn told(&self) -> Option<Value> {
        let c = self.clock.as_ref()?;
        let (all, steps) = breakdown(
            [
                ("initialize", None),
                ("build_leaf_collector", Some(&c.begin)),
                ("collect", Some(&c.collect)),
                ("post_collection", Some(&c.after)),
                ("build_aggregation", Some(&c.build)),
                ("reduce", None),
            ]
            .into_iter(),
        );
        let mut out = json!({
            "type": self.class(),
            "description": self.agg.name,
            "time_in_nanos": all,
            "breakdown": steps,
        });
        if c.buckets.times() > 0 {
            out["debug"] = json!({"total_buckets": c.buckets.times()});
        }
        if !self.subs.is_empty() {
            out["children"] = json!(told(&self.subs));
        }
        Some(out)
    }

    /// What Elasticsearch calls the class of such an aggregation.
    fn class(&self) -> String {
        let own = match (&*self.agg.ty, &self.target) {
            ("terms" | "significant_terms", Target::Unmapped) => "NonCollecting",
            ("min" | "max" | "sum" | "avg" | "value_count" | "cardinality", Target::Unmapped) => {
                "NonCollectingSingleMetric"
            }
            ("terms" | "significant_terms", t) => match t {
                Target::Long(_) | Target::Double(_) | Target::Date(_) | Target::Bool(_) => "NumericTerms",
                Target::Runtime(_) => "MapStringTerms",
                _ => "GlobalOrdinalsStringTerms",
            },
            ("significant_text", _) => "MapStringTerms",
            ("rare_terms", Target::Long(_) | Target::Date(_) | Target::Bool(_)) => "LongRareTerms",
            ("rare_terms", _) => "StringRareTerms",
            ("histogram", _) => "NumericHistogram",
            ("auto_date_histogram", _) => "AutoDateHistogram",
            ("date_range" | "geo_distance", _) => "Range",
            ("ip_range", _) => "BinaryRange",
            ("geohash_grid", _) => "GeoHashGrid",
            ("geotile_grid", _) => "GeoTileGrid",
            ("geohex_grid", _) => "GeoHexGrid",
            ("children", _) => "ParentToChildren",
            ("parent", _) => "ChildrenToParent",
            ("cardinality", Target::Keyword(_)) => "GlobalOrdCardinality",
            ("percentiles", _) => "TDigestPercentiles",
            ("percentile_ranks", _) => "TDigestPercentileRanks",
            ("t_test", _) => "TTest",
            ("rate", _) => "NumericRate",
            (name, _) => return camel(name),
        };
        format!("{own}Aggregator")
    }
}

/// `date_histogram` is a `DateHistogramAggregator`.
fn camel(name: &str) -> String {
    let mut out = String::new();
    for w in name.split('_') {
        let mut c = w.chars();
        out.extend(c.next().map(|c| c.to_ascii_uppercase()));
        out.push_str(c.as_str());
    }
    out + "Aggregator"
}

impl Node {
    /// One result per parent bucket.
    pub(super) fn finish(
        mut self,
        p: &Plan,
        parents: usize,
        at: crate::search::At,
    ) -> tantivy::Result<Vec<super::Partial>> {
        let Some(c) = self.clock.take() else {
            self.wake();
            return self.build(p, parents, at);
        };
        let t = Instant::now();
        self.wake();
        c.after.add(t, 1);
        c.buckets.put(0, self.slots.keys.len() as u64);
        let t = Instant::now();
        let out = self.build(p, parents, at);
        c.build.add(t, 1);
        out
    }

    /// Keeps the clock of its plan, if it has one, which went on since then.
    pub(super) fn timed(mut self, p: &Plan, since: Instant) -> Node {
        if let Some(c) = &p.clock {
            c.begin.add(since, 1);
            self.clock = Some(c.clone());
        }
        self
    }
}
