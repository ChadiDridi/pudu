//! Indices that cannot do what a search asks for, such as one where a field has another type. The search goes on
//! without them, and the answer says which ones they are and why. Only if none is left, it fails.
//!
//! Whoever notices such an index looks at the others too, and then tells about all of them with one error. After that
//! the search runs again with a query that leaves them out, everywhere.

use std::borrow::Cow;
use std::fmt;

use anyhow::Result;
use serde_json::{json, Value};

use super::{query_in, Request, Snapshot};
use crate::cluster::wire::known;
use crate::error::EsError;
use crate::query;

/// The type of the error between nodes.
pub const KIND: &str = "pudu_indices";

/// Errors that are about the request, or about nothing in it, and not about an index.
const OTHERS: [&str; 5] = [
    "parsing_exception",
    "x_content_parse_exception",
    "json_parse_exception",
    "action_request_validation_exception",
    "task_cancelled_exception",
];

/// The names of indices, and what is wrong with them.
#[derive(Clone, Debug, Default)]
pub struct Broken(pub Vec<(String, EsError)>);

impl fmt::Display for Broken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0.first() {
            Some((n, e)) => write!(f, "{n}: {e}"),
            None => f.write_str("nothing is wrong"),
        }
    }
}

impl std::error::Error for Broken {}

impl Broken {
    /// Remembers an error of an index. Gives it back if it is about something else.
    pub fn add(&mut self, index: &str, e: anyhow::Error) -> Result<()> {
        let own = match e.downcast_ref::<EsError>() {
            Some(e) => e.status == 400 && !OTHERS.contains(&e.kind) && e.kind != KIND,
            None => matches!(e.downcast_ref(), Some(tantivy::TantivyError::InvalidArgument(_))),
        };
        if !own {
            return Err(e);
        }
        // Parts of the same index say the same.
        if !self.has(index) {
            self.0.push((index.into(), EsError::of(&e)));
        }
        Ok(())
    }

    pub fn has(&self, index: &str) -> bool {
        self.0.iter().any(|b| b.0 == index)
    }

    pub fn extend(&mut self, o: Broken) {
        for (n, e) in o.0 {
            if !self.has(&n) {
                self.0.push((n, e));
            }
        }
    }

    /// Fails if there is something in it.
    pub fn check(self) -> Result<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(self.into())
        }
    }

    /// What `check` told, here or on another node.
    pub fn of(e: &anyhow::Error) -> Option<Broken> {
        match e.downcast_ref::<Broken>() {
            Some(b) => Some(b.clone()),
            None => Broken::read(e.downcast_ref()?),
        }
    }

    pub fn read(e: &EsError) -> Option<Broken> {
        if e.kind != KIND {
            return None;
        }
        let l: Vec<(String, u16, String, String)> = serde_json::from_str(&e.reason).ok()?;
        let l = l.into_iter().map(|(n, s, k, r)| (n, EsError::new(s, known(&k), r)));
        Some(Broken(l.filter(|b| b.1.kind != KIND).collect())).filter(|b| !b.0.is_empty())
    }

    /// What another node or cluster is told about an error. `lenient` says whether it can go on without them.
    pub fn told(e: &anyhow::Error, lenient: bool) -> EsError {
        let Some(b) = e.downcast_ref::<Broken>().filter(|_| lenient) else { return EsError::of(e) };
        let l: Vec<_> = b.0.iter().map(|(n, e)| (n, e.status, e.kind, &e.reason)).collect();
        EsError::bad(KIND, json!(l).to_string())
    }

    /// Learns from an error. Fails if it is another one, or if no index is left.
    fn learn(&mut self, snap: &Snapshot, e: anyhow::Error) -> Result<()> {
        let Some(new) = Broken::of(&e) else {
            // A node that just got its old version back does not know how to leave something out.
            let old = e.downcast_ref().is_some_and(query::is_unknown);
            return Err(self.0.first().filter(|_| old).map_or(e, |b| b.1.clone().into()));
        };
        if !snap.lenient {
            return Err(new.into());
        }
        let before = self.0.len();
        self.extend(Broken(new.0.into_iter().filter(|b| snap.indices().any(|i| i == b.0)).collect()));
        let place = |b: &(String, EsError)| snap.indices().position(|i| i == b.0);
        self.0.sort_by_key(place);
        if self.0.len() > before && !snap.indices().all(|i| self.has(i)) {
            return Ok(());
        }
        Err(self.0.first().map_or(e, |b| b.1.clone().into()))
    }

    /// A query that leaves them out.
    pub fn query<'a>(&self, q: &'a Value) -> Cow<'a, Value> {
        if self.0.is_empty() {
            return Cow::Borrowed(q);
        }
        Cow::Owned(query::leave_out(q, self.0.iter().map(|b| b.0.as_str())))
    }

    /// The same for the body of a search.
    pub fn body<'a>(&self, b: &'a Value) -> Cow<'a, Value> {
        let Some(o) = b.as_object().filter(|_| !self.0.is_empty()) else { return Cow::Borrowed(b) };
        let none = query::has_none(o.get("query"));
        let mut q = self.query(&query_in(o)).into_owned();
        if none {
            query::without_query(&mut q);
        }
        let mut o = o.clone();
        o.insert("query".into(), q);
        Cow::Owned(Value::Object(o))
    }
}

/// Two parts of the same work. If there are indices that cannot do it in both, it tells about all of them.
pub fn both<A, B>(a: Result<A>, b: Result<B>) -> Result<(A, B)> {
    match (a, b) {
        (Ok(a), Ok(b)) => Ok((a, b)),
        (Err(a), Err(b)) => match (Broken::of(&a), Broken::of(&b)) {
            (Some(mut x), Some(y)) => {
                x.extend(y);
                Err(x.into())
            }
            (Some(_), None) => Err(b),
            _ => Err(a),
        },
        (Err(e), _) | (_, Err(e)) => Err(e),
    }
}

/// Runs something for a query until nothing is wrong with the indices that are left.
pub fn ask<T>(snap: &Snapshot, q: &Value, go: impl Fn(&Value) -> Result<T>) -> Result<(T, Broken)> {
    let mut broken = Broken::default();
    loop {
        match go(&broken.query(q)) {
            Ok(t) => return Ok((t, broken)),
            Err(e) => broken.learn(snap, e)?,
        }
    }
}

/// The same for a request with its body.
pub fn run<T>(
    snap: &Snapshot,
    (req, body): (&Request, &Value),
    go: impl Fn(&Request, &Value) -> Result<T>,
) -> Result<(T, Broken)> {
    let mut broken = Broken::default();
    let mut r = go(req, body);
    loop {
        match r {
            Ok(t) => return Ok((t, broken)),
            Err(e) => broken.learn(snap, e)?,
        }
        let b = broken.body(body);
        let mut again = req.again(&b)?;
        if let Some(p) = &req.profile {
            p.clear();
        }
        again.measure(req.profile.as_ref());
        r = go(&again, &b);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_other_nodes_are_told() {
        let mut b = Broken::default();
        b.add("words", EsError::bad("script_exception", "no number").into()).unwrap();
        b.add("words", EsError::bad("script_exception", "again").into()).unwrap();
        assert!(b.add("words", EsError::parsing("unknown query").into()).is_err());
        let e = b.check().unwrap_err();
        // One of an older version would show it as it is.
        let e = |lenient| Broken::told(&e, lenient);
        assert_eq!((e(false).kind, e(false).reason.as_str()), ("script_exception", "no number"));
        assert_eq!(e(true).kind, KIND);
        let l = Broken::read(&e(true)).unwrap().0;
        assert_eq!((l.len(), l[0].0.as_str(), l[0].1.kind), (1, "words", "script_exception"));
    }

    #[test]
    fn queries_without_some_indices() {
        let gone = |q: &Value| query::leave_out(q, ["words"].into_iter());
        let all = json!({"match_all": {}});
        let some = query::limited(all.clone(), &json!({"words": null, "numbers": {"term": {"n": 1}}}));
        for (q, hides) in [(&all, false), (&some, true)] {
            let q = gone(&gone(q));
            // Versions before 0.15 know `pudu_only`, and would find nothing in the other indices without a word.
            assert_eq!(q.as_object().unwrap().keys().collect::<Vec<_>>(), ["pudu_some"]);
            let (only, inner) = query::limits(&q);
            assert_eq!((inner, query::hides(only)), (&all, hides));
            assert!(query::is_left_out(only, "words") && !query::is_left_out(only, "numbers"));
            assert_eq!(query::left_out(&q).collect::<Vec<_>>(), ["words"]);
        }
    }
}
