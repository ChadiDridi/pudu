//! Aggregations of the children or the parents of documents. These can be in any segment, so it takes two steps:
//! first each bucket gets to know what its documents have in the field that says who belongs together. When all
//! segments are done, the documents on the other side are gone through once, for all buckets together.

use rustc_hash::FxHashMap;
use tantivy::query::{EnableScoring, TermQuery, Weight};
use tantivy::schema::IndexRecordOption;
use tantivy::{DocId, Searcher};

use super::*;
use crate::query::str_term;
use crate::score::joined::each;
use crate::score::numbers::Numbers;

/// Who is on which side.
pub struct Sides {
    /// The field that they share.
    column: String,
    /// The field with the kinds, and the kind of the documents that others are looked for.
    kinds: String,
    pub kind: String,
    /// The documents on the other side that may be seen.
    others: Arc<dyn Weight>,
    searcher: Searcher,
}

impl Sides {
    /// `None` if there is no such kind of children.
    pub fn new(ctx: &Ctx<'_>, up: bool, child: &str) -> Result<Option<Sides>> {
        let Some(r) = ctx.mapping.join.clone() else { return Ok(None) };
        let Some(parent) = r.parent_of(child) else { return Ok(None) };
        let (kind, other) = if up { (child, parent) } else { (parent, child) };
        let q = TermQuery::new(str_term(ctx.fields.keyword, &r.field, other), IndexRecordOption::Basic);
        let q = ctx.inside(None).visible(Box::new(q))?;
        Ok(Some(Sides {
            column: r.column(parent),
            kinds: r.field.clone(),
            kind: kind.to_string(),
            others: q.weight(EnableScoring::disabled_from_searcher(ctx.searcher))?.into(),
            searcher: ctx.searcher.clone(),
        }))
    }

    pub fn open(&self, r: &SegmentReader) -> tantivy::Result<(Col, Col)> {
        let col = |name: &String| Col::open(r, &Target::Keyword(name.clone()));
        Ok((col(&self.column)?, col(&self.kinds)?))
    }

    /// What buckets have on the other side: how many documents, and what the aggregations inside of them say.
    fn collect(
        &self,
        p: &Plan,
        values: &Shared,
        buckets: usize,
        (index, ranks): (usize, &[u32]),
    ) -> tantivy::Result<Vec<Bucket>> {
        let mut out = vec![Bucket::default(); buckets];
        for (n, r) in self.searcher.segment_readers().iter().enumerate() {
            let at = At { index, segment: n as u32, rank: ranks.get(n).copied().unwrap_or(n as u32) };
            let (here, (col, _)) = (values.numbers.here(n)?, self.open(r)?);
            if here.is_empty() {
                continue;
            }
            let scores = Scores::default();
            let nodes = p.subs.iter().map(|s| Node::open(s, r, false, at, &scores));
            let mut nodes = nodes.collect::<tantivy::Result<Vec<_>>>()?;
            let mut l: Vec<(DocId, u32)> = Vec::new();
            each(&*self.others, r, false, |docs, _| {
                l.clear();
                col.each(docs, |i, ord| {
                    for b in here.get(ord).into_iter().flat_map(|v| values.of(v)) {
                        out[*b as usize].count += 1;
                        l.push((docs[i], *b));
                    }
                });
                for l in l.chunks(64) {
                    let docs: Vec<DocId> = l.iter().map(|x| x.0).collect();
                    let buckets: Vec<u32> = l.iter().map(|x| x.1).collect();
                    // Nothing says how well they match.
                    *scores.borrow_mut() = (docs.clone(), vec![1.0; docs.len()]);
                    nodes.iter_mut().for_each(|n| n.collect(&docs, &buckets));
                }
            })?;
            let mut subs: Vec<Vec<Partial>> = vec![vec![]; buckets];
            for (node, s) in nodes.into_iter().zip(&p.subs) {
                let l = node.finish(s, buckets, at)?;
                subs.iter_mut().zip(l).for_each(|(to, x)| to.push(x));
            }
            out.iter_mut().zip(subs).for_each(|(b, l)| merge(&mut b.subs, l));
        }
        Ok(out)
    }
}

/// What the documents in some buckets have in the field, by value.
struct Shared {
    numbers: Numbers,
    /// Where the buckets of each value start, and then all of these.
    starts: Vec<u32>,
    buckets: Vec<u32>,
}

impl Shared {
    fn new(s: &Sides, l: Vec<Vec<(u32, Vec<u32>)>>) -> tantivy::Result<Shared> {
        let cols = Numbers::open(&s.searcher, &s.column)?;
        // By segment, with the bucket of each.
        let mut all: Vec<Vec<(u64, u32)>> = vec![vec![]; cols.len()];
        for (b, parts) in (0..).zip(l) {
            for (segment, ords) in parts {
                all[segment as usize].extend(ords.into_iter().map(|o| (u64::from(o), b)));
            }
        }
        all.iter_mut().for_each(|l| l.sort_unstable());
        let ords: Vec<Vec<u64>> = all.iter().map(|l| l.iter().map(|x| x.0).collect()).collect();
        let (numbers, at) = Numbers::new(&s.searcher, &s.column, &cols, &ords)?;
        drop(ords);
        let own = at.iter().flatten().zip(all.iter().flatten());
        let mut pairs: Vec<(u32, u32)> = own.map(|(n, (_, b))| (*n, *b)).collect();
        pairs.sort_unstable();
        pairs.dedup();
        let mut starts = vec![0; if pairs.is_empty() { 0 } else { numbers.count() + 1 }];
        pairs.iter().for_each(|p| starts[p.0 as usize + 1] += 1);
        for i in 1..starts.len() {
            starts[i] += starts[i - 1];
        }
        Ok(Shared { numbers, starts, buckets: pairs.into_iter().map(|p| p.1).collect() })
    }

    fn of(&self, value: u32) -> &[u32] {
        &self.buckets[self.starts[value as usize] as usize..self.starts[value as usize + 1] as usize]
    }
}

impl Plan {
    fn has_kin(&self) -> bool {
        matches!(self.agg.kind, Kind::Kin { .. }) || self.subs.iter().any(Plan::has_kin)
    }
}

impl Partial {
    /// What is inside of its buckets.
    fn inside(&mut self) -> Vec<&mut Vec<Partial>> {
        match self {
            Partial::Buckets(l, _) | Partial::Auto(l, _) => l.values_mut().map(|b| &mut b.subs).collect(),
            Partial::Sample(s) => s.list.iter_mut().map(|c| &mut c.subs).collect(),
            Partial::Clusters(l) => l.iter_mut().map(|c| &mut c.1).collect(),
            Partial::Categories(l) => l.iter_mut().map(|c| &mut c.subs).collect(),
            _ => vec![],
        }
    }
}

/// The second step, for what came out of all segments of an index. `at` is its number, and the ranks of its segments.
pub fn settle(plans: &[Plan], mut all: Vec<&mut Vec<Partial>>, at: (usize, &[u32])) -> tantivy::Result<()> {
    for (i, p) in plans.iter().enumerate().filter(|(_, p)| p.has_kin()) {
        let mut here: Vec<&mut Partial> = all.iter_mut().filter_map(|l| l.get_mut(i)).collect();
        if !matches!(p.agg.kind, Kind::Kin { .. }) {
            settle(&p.subs, here.into_iter().flat_map(|x| x.inside()).collect(), at)?;
            continue;
        }
        let mut buckets = Vec::with_capacity(here.len());
        for x in &mut here {
            buckets.push(match std::mem::replace(*x, Partial::Buckets(FxHashMap::default(), 0)) {
                Partial::Kin(l) => l,
                _ => vec![],
            });
        }
        let Some(sides) = &p.sides else { continue };
        let values = Shared::new(sides, buckets)?;
        if values.buckets.is_empty() {
            continue;
        }
        let mut found = sides.collect(p, &values, here.len(), at)?;
        drop(values);
        settle(&p.subs, found.iter_mut().map(|b| &mut b.subs).collect(), at)?;
        for (x, b) in here.into_iter().zip(found).filter(|(_, b)| b.count > 0) {
            *x = Partial::Buckets(FxHashMap::from_iter([(Key::I(0), b)]), 0);
        }
    }
    Ok(())
}
