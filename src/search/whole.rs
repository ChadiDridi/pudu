//! Answers what another cluster asks, from everything that this one has: what is on this node, and what other nodes
//! have. What comes from outside is not trusted. It names hits by their places, so it is made sure that these are
//! places of documents that may be seen.

use super::*;
use crate::query::{limited, limits};
use crate::shards::abroad::Wish;
use crate::shards::read::Found;
use crate::table::plan::Plan;

/// Some indices as another cluster sees them: each with the number of its first place, and all under names that begin
/// with what this cluster is called there.
pub fn known_as(e: &Engine, mut l: Vec<(usize, Arc<Idx>)>, name: &str) -> Result<Snapshot> {
    let mut s = Snapshot::on(e);
    let mut divided = Vec::new();
    l.sort_by_key(|x| x.0);
    for (at, i) in l {
        let shown = format!("{name}:{}", i.name);
        let idx = i.under(&shown, e)?;
        let n = i.groups().map(|g| g.len());
        s.names.push((shown, at + n.unwrap_or(1)));
        let searcher = i.searcher()?;
        if n.is_some() {
            divided.push((at, i, None));
            s.here.push(Place { at, idx, searcher, part: None, number: 0 });
        } else {
            s.here.push(Place { at, idx, searcher, part: Some(i), number: 0 });
        }
    }
    if !divided.is_empty() {
        s.far = Some(Far::new(e, &divided)?.known_as(name));
    }
    Ok(s)
}

impl Snapshot {
    /// Begins to ask other nodes, if there is something to ask them.
    pub fn visit(&self) -> Option<Visit<'_>> {
        self.far.as_ref().map(Far::visit)
    }

    /// Goes on with what other nodes keep.
    pub fn hold(&mut self, kept: Vec<Option<(String, String)>>) {
        self.far.iter_mut().for_each(|f| f.hold(kept.clone()));
    }
}

/// What somebody may see.
#[derive(Clone, Default)]
pub struct Sees {
    /// For each index the filter for its documents. `None` if everything may be seen.
    pub sights: Option<Value>,
    /// The indices that are seen as a whole under another name.
    pub open: Vec<String>,
}

impl Sees {
    /// A query with these limits instead of those that it has.
    fn only(&self, q: &Value) -> Value {
        let asked = limits(q).1.clone();
        let own = match &self.sights {
            Some(s) => limited(asked, s),
            None => asked,
        };
        self.without(q, own)
    }

    /// The query of this cluster without the indices that the asker leaves out.
    fn without(&self, asked: &Value, own: Value) -> Value {
        match query::left_out(asked).next() {
            Some(_) => query::leave_out(&own, query::left_out(asked)),
            None => own,
        }
    }

    /// The same for the body of a search.
    fn body(&self, body: &str) -> Result<Value> {
        let mut v: Value = from_text(body)?;
        let Some(o) = v.as_object_mut() else { return perr("a search has to be an object") };
        let none = query::has_none(o.get("query"));
        let asked = o.shift_remove("query").unwrap_or_default();
        let q = if none { query_in(o) } else { limits(&asked).1.clone() };
        let mut q = match &self.sights {
            Some(s) => limited(q, s),
            None => q,
        };
        q = self.without(&asked, q);
        let has_limits = limits(&q).0.is_some();
        if self.sights.is_some() {
            query::with_open(&mut q, self.open.clone());
        }
        if none && has_limits {
            query::without_query(&mut q);
        }
        if !none || has_limits {
            o.insert("query".into(), q);
        }
        Ok(v)
    }
}

/// Reads something that another cluster wrote.
fn from_text<T: serde::de::DeserializeOwned>(s: &str) -> Result<T> {
    serde_json::from_str(s).map_err(|e| EsError::parsing(format!("the question cannot be read: {e}")).into())
}

/// Whether each of these is the place of a document on this node that a query finds.
pub fn finds(snap: &Snapshot, q: Option<&Value>, l: &[(usize, DocAddress)]) -> Result<Vec<bool>> {
    let mut out = vec![false; l.len()];
    for p in &snap.here {
        let mut own: Vec<(DocAddress, usize)> =
            l.iter().enumerate().filter(|(_, x)| x.0 == p.at).map(|(n, x)| (x.1, n)).collect();
        own.sort_unstable_by_key(|x| x.0);
        let failure = Failure::new(true);
        let weight = match q.filter(|_| !own.is_empty()) {
            Some(q) => {
                let m = p.idx.mapping.read();
                let mut ctx = Ctx::new(p.idx.fields, &m, &p.searcher, &[], dates::now_ms(), failure.clone());
                let (only, q) = limits(q);
                ctx.only = only;
                let q = ctx.visible(ctx.parse(q)?)?;
                Some(q.weight(EnableScoring::disabled_from_searcher(&p.searcher))?)
            }
            None => None,
        };
        for l in own.chunk_by(|a, b| a.0.segment_ord == b.0.segment_ord) {
            let Some(r) = p.searcher.segment_readers().get(l[0].0.segment_ord as usize) else { continue };
            let mut found = weight.as_ref().map(|w| w.scorer(r, 1.0)).transpose()?;
            for (a, n) in l {
                let there = a.doc_id < r.max_doc() && !r.is_deleted(a.doc_id);
                out[*n] = there
                    && found.as_mut().is_none_or(|s| s.seek_danger(a.doc_id) == SeekDangerResult::Found);
            }
        }
        failure.check()?;
    }
    Ok(out)
}

/// Fails unless all of these are places on this node that there are.
pub fn exist(snap: &Snapshot, l: impl Iterator<Item = (usize, DocAddress)>) -> Result<()> {
    let known = |(at, a): (usize, DocAddress)| {
        let r = snap.place(at).and_then(|p| p.searcher.segment_readers().get(a.segment_ord as usize));
        r.is_some_and(|r| a.doc_id < r.max_doc())
    };
    match l.into_iter().all(known) {
        true => Ok(()),
        false => Err(no_place().into()),
    }
}

fn no_place() -> EsError {
    EsError::new(404, "search_context_missing_exception", "there is no such document in what was searched")
}

/// A question of another cluster, about indices that belong together.
pub struct Whole<'a> {
    snap: &'a Snapshot,
    pub visit: Option<Visit<'a>>,
    sees: &'a Sees,
    /// Where to write down how long everything takes, if that is asked for.
    sheets: Option<Arc<Sheets>>,
}

impl<'a> Whole<'a> {
    pub fn new(snap: &'a Snapshot, sees: &'a Sees) -> Whole<'a> {
        Whole { snap, visit: snap.visit(), sees, sheets: None }
    }

    /// Reads the body of a search.
    fn parse(&self, body: &Value, now: i64) -> Result<Request> {
        let mut r = Request::parse_at(body, now)?;
        r.measure(self.sheets.as_ref());
        Ok(r)
    }

    pub fn answer(&mut self, wish: &Wish) -> Result<Found> {
        let snap = self.snap;
        Ok(match wish {
            Wish::Nothing => Found::Nothing,
            Wish::Measured(w) => {
                let own = Arc::default();
                self.sheets = Some(Arc::clone(&own));
                if let Some(v) = &mut self.visit {
                    v.measure(Some(&own));
                }
                let found = self.answer(&w.clone().into())?;
                Found::Measured(Box::new(found), own.pack())
            }
            Wish::Near(body, now) => {
                let body = self.sees.body(body)?;
                let req = self.parse(&body, *now)?;
                let mut all = nearest(snap, &req)?;
                if let Some(v) = &mut self.visit {
                    for l in v.nearest(&body.to_string(), *now)? {
                        all.iter_mut().zip(l).for_each(|(a, b)| a.extend(b));
                    }
                }
                Found::Near(req.closest(all))
            }
            Wish::Search { body, now, near, show } => self.search(body, *now, near, *show)?,
            Wish::Show { body, now, top, hits } => self.show(body, *now, *top, hits)?,
            Wish::Terms(field, keys, among, now) => {
                let among: Option<Value> = among.as_deref().map(from_text).transpose()?;
                let among = match (&self.sees.sights, among) {
                    (Some(_), q) => Some(self.sees.only(&q.unwrap_or_else(|| query_in(&Map::new())))),
                    (None, q) => q.map(|q| self.sees.only(&q)),
                };
                let mut out = frequencies(snap, field, keys, among.as_ref(), *now)?;
                if let Some(v) = &mut self.visit {
                    let far = v.terms(field, keys, among.as_ref(), *now)?;
                    out.iter_mut().zip(far).for_each(|(a, b)| *a += b);
                }
                Found::Counts(out)
            }
            Wish::Count(q, runtime, now) => {
                let runtime: Value = from_text(runtime)?;
                let runtime = Some(&runtime).filter(|r| !r.is_null());
                let q = self.sees.only(&from_text(q)?);
                let far = self.visit.as_mut().map_or(Ok(vec![]), |v| v.count(&q, runtime, *now, true));
                let (mut l, far) = partial::both(counts(snap, &q, runtime, *now), far)?;
                l.extend(far);
                Found::Matches(l)
            }
            Wish::Written(at, q, max) => {
                let q = self.sees.only(&from_text(q)?);
                Found::Places(match (&mut self.visit, snap.is_far(*at)) {
                    (Some(v), true) => v.written(*at, &q, *max)?,
                    _ => snap.place(*at).map_or(Ok(vec![]), |p| written(p, &q, *max))?,
                })
            }
            Wish::Read(l) | Wish::ReadRouted(l) => {
                self.check(l)?;
                let l = rows(snap, &mut self.visit, l)?.into_iter().map(Some).collect();
                Found::rows(l, matches!(wish, Wish::ReadRouted(_)))
            }
            Wish::Suggest(body, now) => {
                let body = self.sees.body(body)?;
                let mut out = vec![suggestions(snap, &Request::parse_at(&body, *now)?)?];
                if let Some(v) = &mut self.visit {
                    out.extend(v.suggest(&body.to_string(), *now)?);
                }
                Found::Suggests(out)
            }
            Wish::Table(plan, q) => {
                let plan: Plan = from_text(plan)?;
                plan.check()?;
                Found::Tables(snap.tables(&plan, &self.sees.only(&from_text(q)?))?)
            }
        })
    }

    /// Fails unless all of these are places of documents that may be seen.
    fn check(&mut self, l: &[(usize, DocAddress)]) -> Result<()> {
        let q = self.sees.sights.as_ref().map(|_| self.sees.only(&query_in(&Map::new())));
        let (far, here): (Vec<_>, Vec<_>) = l.iter().copied().partition(|x| self.snap.is_far(x.0));
        let mut fine = finds(self.snap, q.as_ref(), &here)?.into_iter().all(|f| f);
        if let (Some(v), false) = (&mut self.visit, far.is_empty()) {
            fine &= v.finds(q.as_ref(), far)?.into_iter().all(|f| f == Some(true));
        }
        if fine {
            Ok(())
        } else {
            Err(no_place().into())
        }
    }

    fn search(&mut self, body: &str, now: i64, near: &[Vec<Near>], show: bool) -> Result<Found> {
        let snap = self.snap;
        let body = self.sees.body(body)?;
        let req = self.parse(&body, now)?;
        let here = |x: &(usize, DocAddress)| !snap.is_far(x.0) && snap.place(x.0).is_some();
        exist(snap, near.iter().flatten().map(Near::place).filter(here))?;
        let failure = Failure::new(req.only.is_some());
        let halt = halt::own().within(req.timeout);
        let text = body.to_string();
        let (look, far) = match &mut self.visit {
            None => (halt::during(&halt, || look(snap, &req, near, &failure)), Ok(vec![])),
            Some(v) => std::thread::scope(|s| {
                let far = s.spawn(|| {
                    halt::during(&halt, || {
                        v.search((&text, now), near, (req.from, req.size, !show), true, false)
                    })
                });
                let here = halt::during(&halt, || look(snap, &req, near, &failure));
                (here, far.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
            }),
        };
        let (Look { mut fruit, shown, .. }, far) = partial::both(look, far)?;
        far.into_iter().for_each(|f| fruit.add(f));
        fruit.sort(&req);
        fruit.hits.truncate(req.top());
        let mut l = vec![];
        if show {
            let own = shown.iter().filter(|x| !snap.is_far(*x.0));
            own.map(|x| x.1).try_for_each(|s| s.prepare(&fruit.hits))?;
            l = texts(snap, &req, &text, &mut self.visit, &shown, &fruit.hits)?.0;
            fetched(snap, &req, &shown);
            if l.len() < fruit.hits.len() {
                return Err(gone().into());
            }
        }
        failure.check()?;
        Ok(Found::Search(fruit, self.documents()?, l))
    }

    /// How many documents may be seen.
    fn documents(&mut self) -> Result<u64> {
        if self.sees.sights.is_none() {
            return Ok(documents(self.snap)? + self.visit.as_ref().map_or(0, Visit::documents));
        }
        let (q, now) = (self.sees.only(&query_in(&Map::new())), dates::now_ms());
        let mut l = counts(self.snap, &q, None, now)?;
        if let Some(v) = &mut self.visit {
            l.extend(v.count(&q, None, now, true)?);
        }
        Ok(l.into_iter().map(|x| x.1).sum())
    }

    fn show(&mut self, body: &str, now: i64, top: Option<usize>, hits: &[Hit]) -> Result<Found> {
        self.check(&hits.iter().map(|h| (h.index, h.addr)).collect::<Vec<_>>())?;
        let body = self.sees.body(body)?;
        let req = self.parse(&body, now)?;
        let far = |h: &&Hit| self.snap.is_far(h.index);
        let (there, own): (Vec<_>, Vec<_>) = hits.iter().partition(far);
        let mut own = show(self.snap, &req, top, own.into_iter().cloned().collect())?.into_iter();
        let mut there = match &mut self.visit {
            Some(v) if !there.is_empty() => {
                v.show((&body.to_string(), now), top, there.into_iter().cloned().collect())?.into_iter()
            }
            _ => vec![].into_iter(),
        };
        let one = |h: &Hit| match self.snap.is_far(h.index) {
            true => there.next().flatten(),
            false => own.next(),
        };
        let l: Option<Vec<String>> = hits.iter().map(one).collect();
        Ok(Found::Texts(l.ok_or_else(gone)?))
    }
}

fn gone() -> EsError {
    EsError::new(503, "unavailable_shards_exception", "a node with some of the documents is gone")
}
