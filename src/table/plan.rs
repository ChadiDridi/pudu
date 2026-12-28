//! What is to be done, once it is known which columns there are and what is in them. Columns are
//! numbered, and a plan can be sent to other nodes.

use rustc_hash::FxHashSet;
use serde::{Deserialize, Serialize};

use super::ast::{place, Span};
use super::val::{Ty, Val};
use crate::enrich::{Points, Ranges};
use crate::error::EsError;

pub type Slot = u32;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Ex {
    Lit(Val),
    Col(Slot),
    /// `at` is where it is in the query, for warnings.
    Call {
        f: String,
        args: Vec<Ex>,
        ty: Ty,
        tys: Vec<Ty>,
        at: u32,
    },
    Cast {
        e: Box<Ex>,
        from: Ty,
        to: Ty,
        at: u32,
    },
}

/// Functions look at the values as they are.
const NORMALIZED: [&str; 9] = ["==", "!=", "<", "<=", ">", ">=", "in", "is between", "like"];

impl Ex {
    pub fn uses(&self, out: &mut FxHashSet<Slot>) {
        match self {
            Ex::Lit(_) => {}
            Ex::Col(s) => {
                out.insert(*s);
            }
            Ex::Call { args, .. } => args.iter().for_each(|a| a.uses(out)),
            Ex::Cast { e, .. } => e.uses(out),
        }
    }

    /// The condition as it is for columns whose texts were normalized before they were indexed: what
    /// they are compared to is as well.
    pub fn normalized(&self, form: &dyn Fn(Slot, &str) -> Option<String>) -> Ex {
        let mut e = self.clone();
        if let Ex::Call { f, args, .. } = &mut e {
            let of = args.iter().find_map(|a| match a {
                Ex::Col(s) if form(*s, "").is_some() => Some(*s),
                _ => None,
            });
            let alone = args.iter().filter(|a| !a.is_lit()).count() == 1;
            match of.filter(|_| alone && NORMALIZED.contains(&f.as_str())) {
                Some(slot) => {
                    for a in args {
                        if let Ex::Lit(Val::Str(s)) = a {
                            if let Some(s) = form(slot, s) {
                                *a = Ex::Lit(Val::str(s));
                            }
                        }
                    }
                }
                None => args.iter_mut().for_each(|a| *a = a.normalized(form)),
            }
        }
        e
    }

    pub fn is_lit(&self) -> bool {
        matches!(self, Ex::Lit(_))
    }

    /// Whether only an index can answer it.
    pub fn is_search(&self) -> bool {
        match self {
            Ex::Call { f, args, .. } => {
                super::push::SEARCHES.contains(&f.as_str()) || args.iter().any(Ex::is_search)
            }
            Ex::Cast { e, .. } => e.is_search(),
            _ => false,
        }
    }
}

/// A column that comes from documents. Where the field has another type, it is converted.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Field {
    pub slot: Slot,
    pub name: String,
    pub ty: Ty,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Key {
    pub slot: Slot,
    pub desc: bool,
    pub nulls_first: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AggOf {
    pub f: String,
    pub args: Vec<Slot>,
    pub tys: Vec<Ty>,
    pub consts: Vec<Val>,
    /// Only rows where this is true.
    pub only: Option<Slot>,
    pub to: Slot,
    pub at: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Step {
    /// All of them have to be true.
    Filter(Vec<Ex>),
    Eval(Vec<(Slot, Ex)>),
    Dissect {
        input: Ex,
        pattern: String,
        between: String,
        outs: Vec<(String, Slot)>,
    },
    Grok {
        input: Ex,
        pattern: String,
        outs: Vec<(String, Slot, Ty)>,
    },
    Expand {
        from: Slot,
        to: Slot,
    },
    /// Without a limit, all rows are kept.
    Sort {
        keys: Vec<Key>,
        limit: Option<usize>,
    },
    Limit(usize),
    Stats {
        keys: Vec<(Slot, Slot)>,
        aggs: Vec<AggOf>,
    },
    /// Rows of another table with the same values in some columns.
    Join {
        on: Vec<Slot>,
        outs: Vec<Slot>,
        table: Vec<(Vec<Val>, Vec<Val>)>,
        /// Not used, but older nodes expect it.
        one: bool,
    },
    /// What an enrich policy copied. All that is found for any of the values comes together, in the order of
    /// the rows.
    Enrich {
        on: Slot,
        outs: Vec<Slot>,
        find: Find,
        rows: Vec<Vec<Val>>,
    },
}

/// How the rows of an enrich policy are found, by their numbers.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Find {
    Same(Vec<(String, u32)>),
    Around(Points, Ranges),
    /// What is stored of shapes: how the points belong together, and the points.
    Shapes(Vec<(u32, Vec<i64>, Vec<i64>)>),
}

impl Step {
    /// Whether it needs all rows, or some of them that others are dropped for.
    pub fn is_break(&self) -> bool {
        matches!(self, Step::Sort { .. } | Step::Limit(_) | Step::Stats { .. })
    }

    /// From the columns that are needed after it to those that are needed before. What nobody needs
    /// is left out.
    pub(super) fn before(&mut self, need: &mut FxHashSet<Slot>) {
        match self {
            Step::Filter(l) => l.iter().for_each(|e| e.uses(need)),
            Step::Eval(l) => {
                // Later ones can be about earlier ones.
                let mut keep = Vec::new();
                for (s, e) in l.drain(..).rev() {
                    if need.remove(&s) {
                        e.uses(need);
                        keep.push((s, e));
                    }
                }
                keep.reverse();
                *l = keep;
            }
            Step::Dissect { input, outs, .. } => {
                outs.retain(|o| need.remove(&o.1));
                input.uses(need);
            }
            Step::Grok { input, outs, .. } => {
                outs.retain(|o| need.remove(&o.1));
                input.uses(need);
            }
            Step::Expand { from, to } => {
                need.remove(to);
                need.insert(*from);
            }
            Step::Sort { keys, .. } => need.extend(keys.iter().map(|k| k.slot)),
            Step::Limit(_) => {}
            Step::Stats { keys, aggs } => {
                aggs.retain(|a| need.contains(&a.to));
                need.clear();
                need.extend(keys.iter().map(|k| k.0));
                for a in aggs {
                    need.extend(&a.args);
                    need.extend(a.only);
                }
            }
            Step::Join { on, outs, .. } => {
                outs.iter().for_each(|o| {
                    need.remove(o);
                });
                need.extend(on.iter());
            }
            Step::Enrich { on, outs, .. } => {
                outs.iter().for_each(|o| {
                    need.remove(o);
                });
                need.insert(*on);
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Column {
    pub name: String,
    pub ty: Ty,
    pub slot: Slot,
    /// What SQL calls its type, if that is something else.
    pub label: Option<String>,
}

impl Column {
    pub fn new(name: impl Into<String>, ty: Ty, slot: Slot) -> Column {
        Column { name: name.into(), ty, slot, label: None }
    }
}

/// One part of the rows of an index: those of one place, after a document.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Scan {
    pub place: u32,
    /// The rank of the segment, and the document.
    pub after: Option<(u32, u32)>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Plan {
    pub sql: bool,
    /// Take the first of several values, where there can only be one.
    #[serde(default)]
    pub lenient: bool,
    pub now: i64,
    pub zone: String,
    pub fields: Vec<Field>,
    pub steps: Vec<Step>,
    pub out: Vec<Column>,
    /// The query, and where in it is what can go wrong. Only who was asked says so.
    #[serde(skip)]
    pub text: String,
    #[serde(skip)]
    pub places: Vec<Span>,
    /// What there is to begin with, if it does not come from documents.
    pub rows: Option<Vec<Vec<(Slot, Val)>>>,
    /// Only some of the documents.
    #[serde(default)]
    pub scan: Option<Scan>,
}

/// More columns than any query has.
const MOST_SLOTS: Slot = 100_000;

impl Plan {
    /// Fails if this is no plan that was made here, but something that only looks like one.
    pub fn check(&self) -> Result<(), EsError> {
        let mut all: FxHashSet<Slot> = self.fields.iter().map(|f| f.slot).collect();
        all.extend(self.out.iter().map(|c| c.slot));
        for s in &self.steps {
            match s {
                Step::Filter(l) => l.iter().for_each(|e| e.uses(&mut all)),
                Step::Eval(l) => l.iter().for_each(|(s, e)| {
                    all.insert(*s);
                    e.uses(&mut all);
                }),
                Step::Dissect { input, outs, .. } => {
                    input.uses(&mut all);
                    all.extend(outs.iter().map(|o| o.1));
                }
                Step::Grok { input, outs, .. } => {
                    input.uses(&mut all);
                    all.extend(outs.iter().map(|o| o.1));
                }
                Step::Expand { from, to } => all.extend([from, to]),
                Step::Sort { keys, .. } => all.extend(keys.iter().map(|k| k.slot)),
                Step::Limit(_) => {}
                Step::Stats { keys, aggs } => {
                    all.extend(keys.iter().flat_map(|k| [k.0, k.1]));
                    all.extend(aggs.iter().flat_map(|a| a.args.iter().copied().chain([a.to]).chain(a.only)));
                }
                Step::Join { on, outs, .. } => all.extend(on.iter().chain(outs)),
                Step::Enrich { on, outs, .. } => all.extend(outs.iter().chain([on])),
            }
        }
        match all.into_iter().all(|s| s < MOST_SLOTS) {
            true => Ok(()),
            false => Err(EsError::parsing("the plan has too many columns")),
        }
    }

    /// Line, column and text of something.
    pub fn place(&self, at: u32) -> (usize, usize, &str) {
        let s = self.places.get(at as usize).copied().unwrap_or_default();
        let (l, c) = place(&self.text, s.start);
        (l, c, self.text.get(s.start..s.end).unwrap_or(""))
    }

    /// Removes what has no effect, and puts together what belongs together.
    pub fn tidy(&mut self) {
        let mut need: FxHashSet<Slot> = self.out.iter().map(|c| c.slot).collect();
        for s in self.steps.iter_mut().rev() {
            s.before(&mut need);
        }
        self.steps.retain(|s| match s {
            Step::Filter(l) => !l.is_empty(),
            Step::Eval(l) => !l.is_empty(),
            Step::Dissect { outs, .. } => !outs.is_empty(),
            Step::Grok { outs, .. } => !outs.is_empty(),
            _ => true,
        });
        self.fields.retain(|f| need.contains(&f.slot));
        self.filters_first();
        self.limit_sorts();
        let mut l: Vec<Step> = Vec::new();
        for s in std::mem::take(&mut self.steps) {
            match (l.last_mut(), s) {
                (Some(Step::Filter(a)), Step::Filter(b)) => a.extend(b),
                (Some(Step::Eval(a)), Step::Eval(b)) => a.extend(b),
                (Some(Step::Limit(a)), Step::Limit(b)) => *a = b.min(*a),
                (Some(Step::Sort { limit: Some(a), .. }), Step::Limit(b)) if b >= *a => {}
                (_, s) => l.push(s),
            }
        }
        self.steps = l;
    }

    /// Conditions move forward as far as they can, best to where an index knows the answer.
    fn filters_first(&mut self) {
        let mut l: Vec<Step> = Vec::new();
        for s in std::mem::take(&mut self.steps) {
            let Step::Filter(conds) = s else {
                l.push(s);
                continue;
            };
            for c in conds {
                let mut need = FxHashSet::default();
                c.uses(&mut need);
                let mut at = l.len();
                while at > 0 {
                    let passes = match &l[at - 1] {
                        Step::Filter(_) | Step::Sort { limit: None, .. } => true,
                        Step::Eval(e) => !e.iter().any(|(s, _)| need.contains(s)),
                        Step::Dissect { outs, .. } => !outs.iter().any(|o| need.contains(&o.1)),
                        Step::Grok { outs, .. } => !outs.iter().any(|o| need.contains(&o.1)),
                        Step::Expand { to, .. } => !need.contains(to),
                        Step::Join { outs, .. } | Step::Enrich { outs, .. } => {
                            !outs.iter().any(|o| need.contains(o))
                        }
                        _ => false,
                    };
                    if !passes {
                        break;
                    }
                    at -= 1;
                }
                // Those that were written first are asked first.
                match l.get_mut(at) {
                    Some(Step::Filter(l)) => l.push(c),
                    _ => l.insert(at, Step::Filter(vec![c])),
                }
            }
        }
        self.steps = l;
    }

    /// Gives sorting the limit that comes after it, if there are as many rows in between.
    fn limit_sorts(&mut self) {
        for i in 0..self.steps.len() {
            let next = self.steps[i + 1..]
                .iter()
                .find(|s| !matches!(s, Step::Eval(_) | Step::Dissect { .. } | Step::Grok { .. }));
            let Some(Step::Limit(n)) = next else { continue };
            let n = *n;
            if let Step::Sort { limit, .. } = &mut self.steps[i] {
                *limit = Some(limit.map_or(n, |l| l.min(n)));
            }
        }
    }

    /// How many of the steps nodes do for themselves, with the one that puts results together.
    pub fn local(&self) -> usize {
        self.steps.iter().position(Step::is_break).map_or(self.steps.len(), |n| n + 1)
    }
}
