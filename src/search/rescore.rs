//! `rescore`: looks at the best hits of each place again, with a query that would take too long for all of them.
//!
//! The order of the steps is that of `QueryRescorer` in OpenSearch 2.11 (Apache License 2.0).

use anyhow::Result;
use serde_json::{Map, Value};
use tantivy::query::{EnableScoring, Query, Weight};
use tantivy::{DocSet, Score, Searcher, TERMINATED};

use super::{Hit, SortVal};
use crate::error::{token, EsError};
use crate::halt;
use crate::query::why::Why;

/// How many hits are looked at if nothing else is said.
const WINDOW: usize = 10;
/// To explain a hit it is only found out for that many which of them looked at it.
const MOST_TRIED: usize = 6;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Total,
    Multiply,
    Avg,
    Max,
    Min,
}

/// One more look at the first hits.
pub struct Rescore {
    pub window: usize,
    pub query: Value,
    /// How much the score of before counts, and the new one.
    weights: (f32, f32),
    mode: Mode,
}

fn wrong<T>(kind: &'static str, m: impl Into<String>) -> Result<T> {
    Err(EsError::bad(kind, m).into())
}

fn number(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str()?.trim().parse().ok())
}

impl Rescore {
    /// One of them or a list.
    pub fn parse_all(v: Option<&Value>) -> Result<Vec<Rescore>> {
        match v {
            None => Ok(vec![]),
            Some(Value::Object(o)) => Ok(vec![Rescore::parse(o)?]),
            Some(Value::Array(l)) => {
                let one = |v: &Value| match v {
                    Value::Object(o) => Rescore::parse(o),
                    v => wrong(
                        "parsing_exception",
                        format!("Expected [START_OBJECT] but found [{}]", token(v)),
                    ),
                };
                l.iter().map(one).collect()
            }
            Some(v) => wrong("parsing_exception", format!("Unknown key for a {} in [rescore].", token(v))),
        }
    }

    fn parse(o: &Map<String, Value>) -> Result<Rescore> {
        let (mut window, mut query) = (WINDOW, None);
        for (k, v) in o {
            match (k.as_str(), v) {
                ("window_size", v) if number(v).is_some() => match number(v) {
                    Some(n) if n >= 0.0 => window = n as usize,
                    _ => return wrong("illegal_argument_exception", "[window_size] cannot be negative"),
                },
                ("query", Value::Object(o)) => query = Some(o),
                (k, Value::Object(_)) => {
                    return wrong("named_object_not_found_exception", format!("unknown field [{k}]"))
                }
                (k, _) => return wrong("parsing_exception", format!("rescore doesn't support [{k}]")),
            }
        }
        let Some(o) = query else { return wrong("parsing_exception", "missing rescore type") };
        let mut r = Rescore { window, query: Value::Null, weights: (1.0, 1.0), mode: Mode::Total };
        for (k, v) in o {
            let weight = || match number(v) {
                Some(n) => Ok(n as f32),
                None => wrong("x_content_parse_exception", format!("[query] failed to parse field [{k}]")),
            };
            match k.as_str() {
                "rescore_query" => r.query = v.clone(),
                "query_weight" => r.weights.0 = weight()?,
                "rescore_query_weight" => r.weights.1 = weight()?,
                "score_mode" => {
                    r.mode = match v.as_str().map(str::to_ascii_lowercase).as_deref() {
                        Some("total") => Mode::Total,
                        Some("multiply") => Mode::Multiply,
                        Some("avg") => Mode::Avg,
                        Some("max") => Mode::Max,
                        Some("min") => Mode::Min,
                        _ => {
                            let shown = v.as_str().map_or_else(|| v.to_string(), str::to_string);
                            return wrong(
                                "x_content_parse_exception",
                                format!(
                                    "[query] failed to parse field [score_mode]: illegal score_mode [{shown}]"
                                ),
                            );
                        }
                    }
                }
                k => return wrong("x_content_parse_exception", format!("[query] unknown field [{k}]")),
            }
        }
        match &r.query {
            Value::Null => wrong("illegal_argument_exception", "rescore_query cannot be null"),
            Value::Object(o) if o.is_empty() => wrong(
                "x_content_parse_exception",
                "[query] failed to parse field [rescore_query]: query malformed, empty clause found",
            ),
            _ => Ok(r),
        }
    }

    /// Which of several looked at a hit, given its score before that, what their queries make of it, and what came out.
    /// Only that can tell how good the hit was among the others.
    pub fn looked(l: &[(&Rescore, Option<Score>)], before: Score, after: Option<Score>) -> Vec<bool> {
        let all = vec![true; l.len()];
        let Some(after) = after.filter(|_| l.len() <= MOST_TRIED) else { return all };
        let made = |looked: &[bool]| {
            let step = |s, (i, (r, now)): (usize, &(&Rescore, Option<Score>))| {
                r.combine(s, now.filter(|_| looked[i]))
            };
            let made = l.iter().enumerate().fold(before, step);
            // Not a number if both are infinite.
            if made == after {
                0.0
            } else {
                (made - after).abs()
            }
        };
        // Those that most of them looked at come first.
        let mut ways: Vec<Vec<bool>> =
            (0..1u32 << l.len()).map(|n| (0..l.len()).map(|i| n >> i & 1 == 0).collect()).collect();
        ways.sort_by_key(|w| w.iter().filter(|x| !**x).count());
        ways.into_iter().min_by(|a, b| made(a).total_cmp(&made(b))).unwrap_or(all)
    }

    /// Why a hit has a new score, given why it had the old one, and what is known about the new one if this looked
    /// at it.
    pub fn why(&self, before: Why, now: Option<Why>) -> Why {
        let times = |w: Why, much: Score, text: &str| {
            Why::yes(w.value() * much, "product of:", vec![w, Why::yes(much, text, vec![])])
        };
        let old = before.value();
        let first = times(before, self.weights.0, "primaryWeight");
        let Some(now) = now.filter(|w| w.matched) else { return first };
        let both = self.combine(old, Some(now.value()));
        let name = match self.mode {
            Mode::Total => "sum",
            Mode::Multiply => "product",
            Mode::Avg => "avg",
            Mode::Max => "max",
            Mode::Min => "min",
        };
        Why::yes(both, format!("{name} of:"), vec![first, times(now, self.weights.1, "secondaryWeight")])
    }

    pub fn combine(&self, before: Score, now: Option<Score>) -> Score {
        let a = before * self.weights.0;
        let Some(b) = now.map(|s| s * self.weights.1) else { return a };
        match self.mode {
            Mode::Total => a + b,
            Mode::Multiply => a * b,
            Mode::Avg => (a + b) / 2.0,
            Mode::Max => a.max(b),
            Mode::Min => a.min(b),
        }
    }

    /// Changes the scores and the order of the hits of one place, which have to be in order.
    pub fn run(&self, hits: &mut [Hit], q: &dyn Query, s: &Searcher) -> Result<()> {
        if self.window == 0 || hits.is_empty() {
            return Ok(());
        }
        let n = hits.len().min(self.window);
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_unstable_by_key(|&i| hits[i].addr);
        let now = scores(&*q.weight(EnableScoring::enabled_from_searcher(s))?, s, &order, hits)?;
        for (i, now) in order.into_iter().zip(now) {
            set(&mut hits[i], |s| self.combine(s, now));
        }
        // Those that were not looked at count as if the query did not match them.
        for h in &mut hits[n..] {
            set(h, |s| self.combine(s, None));
        }
        hits.sort_by(|a, b| {
            let by = |h: &Hit| (h.index, h.rank, h.addr.doc_id);
            score(b).total_cmp(&score(a)).then_with(|| by(a).cmp(&by(b)))
        });
        Ok(())
    }
}

fn score(h: &Hit) -> Score {
    h.score.unwrap_or(0.0)
}

fn set(h: &mut Hit, f: impl Fn(Score) -> Score) {
    let s = f(score(h));
    h.score = Some(s);
    // There is no other order with `rescore`.
    h.sort = vec![SortVal::F(f64::from(s))];
}

/// What a query gives the hits with these numbers, which are ordered by their documents. `None` for those that it
/// does not match.
pub fn scores(w: &dyn Weight, s: &Searcher, order: &[usize], hits: &[Hit]) -> Result<Vec<Option<Score>>> {
    let mut out = Vec::with_capacity(order.len());
    for l in order.chunk_by(|a, b| hits[*a].addr.segment_ord == hits[*b].addr.segment_ord) {
        let r = s.segment_reader(hits[l[0]].addr.segment_ord);
        let mut scorer = w.scorer(r, 1.0)?;
        for &i in l {
            halt::check()?;
            let d = hits[i].addr.doc_id;
            let at = match scorer.doc() {
                at if at < d => scorer.seek(d),
                at => at,
            };
            out.push(if at == d && at != TERMINATED { Some(scorer.score()) } else { None });
        }
    }
    Ok(out)
}
