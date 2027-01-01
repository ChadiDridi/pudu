//! `matched_queries`: which of the queries that have a name (`_name`) match a hit.

use std::cell::RefCell;
use std::collections::HashMap;

use anyhow::Result;
use serde_json::{Map, Value};
use tantivy::query::EnableScoring;
use tantivy::{DocAddress, Score, Searcher};

use super::rescore::scores;
use super::Hit;
use crate::fields;
use crate::query::in_java;
use crate::score::Q;

/// The key of a search body that stands for the parameter `include_named_queries_score`, for other nodes.
pub const SCORES: &str = "pudu_named_scores";

/// How hits say which queries match them.
#[derive(Clone, Copy, Default, PartialEq)]
pub enum Names {
    #[default]
    List,
    Scores,
}

impl Names {
    /// What a search body asks for.
    pub fn wanted(o: &Map<String, Value>) -> Names {
        match o.get(SCORES) {
            Some(Value::Bool(true)) => Names::Scores,
            _ => Names::List,
        }
    }

    /// For the names that match with their scores.
    pub fn show(self, l: Vec<(String, Score)>) -> Option<Value> {
        if l.is_empty() {
            return None;
        }
        Some(match self {
            Names::List => l.into_iter().map(|(n, _)| Value::String(n)).collect(),
            Names::Scores => Value::Object(l.into_iter().map(|(n, s)| (n, fields::score_of(s))).collect()),
        })
    }
}

/// Queries with their names, and which hits they match.
#[derive(Default)]
pub struct Named {
    pub show: Names,
    list: Vec<(String, Q)>,
    found: RefCell<HashMap<DocAddress, Vec<(usize, Score)>>>,
}

impl Named {
    pub fn new(all: Vec<(String, Q)>) -> Named {
        let mut list: Vec<(String, Q)> = Vec::new();
        for (name, q) in all {
            // The last one with a name is the one that has it.
            match list.iter_mut().find(|x| x.0 == name) {
                Some(x) => x.1 = q,
                None => list.push((name, q)),
            }
        }
        in_java(&mut list, |x| &x.0);
        Named { show: Names::List, list, found: RefCell::default() }
    }

    /// Looks at some hits of one index, all at once because it is much faster that way.
    pub fn look(&self, index: usize, s: &Searcher, hits: &[Hit]) -> Result<()> {
        if self.list.is_empty() {
            return Ok(());
        }
        let mut order: Vec<usize> = (0..hits.len()).filter(|&i| hits[i].index == index).collect();
        order.sort_unstable_by_key(|&i| hits[i].addr);
        let mut found = self.found.borrow_mut();
        for (n, (_, q)) in self.list.iter().enumerate() {
            let w = q.weight(EnableScoring::enabled_from_searcher(s))?;
            for (&i, score) in order.iter().zip(scores(&*w, s, &order, hits)?) {
                let l = found.entry(hits[i].addr).or_default();
                // A hit can be among those of several buckets.
                if let Some(score) = score.filter(|_| l.last().is_none_or(|x| x.0 < n)) {
                    l.push((n, score));
                }
            }
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// The names of the queries that match a hit that `look` has seen.
    pub fn of(&self, a: DocAddress) -> Vec<(String, Score)> {
        let found = self.found.borrow();
        let l = found.get(&a).into_iter().flatten();
        l.map(|(n, s)| (self.list[*n].0.clone(), *s)).collect()
    }
}
