//! Questions about indices of another cluster, and answers to those that others have about the ones here.
//!
//! A search treats another cluster like a group that has the parts of divided indices, see `read`. The difference is
//! in who is asked: any node of the other cluster, over HTTP, with an API key of that cluster. That node lets others
//! of its cluster help, and puts the results together, so that little has to travel. What the key allows, and what
//! the one who searches may see there according to their roles here, is looked after by the other cluster.
//!
//! The questions come from outside, so they are written in a way that cannot do harm: nothing in them can be nested
//! without end, and what they name is checked, see `search::whole`.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tantivy::DocAddress;

use super::read::{Answer, Found, Heard, On, What};
use crate::aggs::Key;
use crate::cluster::wire::{known, pack, unpack_most};
use crate::error::EsError;
use crate::halt;
use crate::remote::{Remote, PATH};
use crate::search::whole::{known_as, Sees, Whole};
use crate::search::{Hit, Near, Snapshot};
use crate::security::rights::{both, index, Sight};
use crate::security::Roles;
use crate::storage::{Engine, Idx, Resolved};

/// What tells how an index is mapped, if that is needed.
type Tell<'a> = &'a dyn Fn() -> Result<String>;
/// An index of another cluster, and its other names there that were asked for.
type Seen = (Arc<Idx>, Vec<String>);

/// The first byte of every question. Goes up when an old question means something else than before.
const LEVEL: u8 = 1;
/// What is said about a question that only later versions ask.
pub const STRANGE: &str = "the question cannot be read, is the other cluster of another version?";
/// The largest answer that is taken.
const LARGE: usize = 1 << 30;

/// What is asked.
#[derive(Serialize, Deserialize)]
pub struct Letter {
    /// What it is asked for, see [`halt`].
    pub name: String,
    pub ask: Ask,
}

#[derive(Serialize, Deserialize)]
pub enum Ask {
    /// Whether anybody is there.
    Hello,
    /// Which indices an expression stands for.
    Find(Find),
    /// The same as `_resolve/index` says it.
    Names(Find),
    /// What some of them are like, by their uuids.
    About(Find, Vec<String>),
    /// About these indices as they are now, given with the numbers of their first places. They are kept for so many
    /// milliseconds, if that is not 0.
    Begin { find: Find, parts: Vec<(usize, String)>, keep: u64, wish: Wish },
    /// About what was kept, for so much longer. Its name is a part of the address.
    Go { keep: u64, wish: Wish },
    /// Nobody waits for what was asked under this name.
    Halt,
}

/// Which indices somebody means.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Find {
    /// What this cluster is called by the one that asks.
    pub name: String,
    pub expr: String,
    /// It is fine if some do not exist.
    pub lenient: bool,
    pub hidden: bool,
    /// Only their fields matter, and not their documents.
    pub fields: bool,
    /// What the roles of the one who asks say about this cluster.
    pub roles: Option<Roles>,
}

/// An index that was found.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct There {
    pub name: String,
    pub uuid: String,
    pub created: i64,
    /// How many places it has.
    pub places: usize,
    /// Changes with its mapping and settings.
    pub mark: String,
    /// The aliases and the data stream that it belongs to.
    pub also: Vec<String>,
}

/// The same as `What`, without what others need not ask. A plan is sent as JSON.
#[derive(Serialize, Deserialize)]
pub enum Wish {
    Nothing,
    Near(String, i64),
    Search {
        body: String,
        now: i64,
        near: Vec<Vec<Near>>,
        show: bool,
    },
    Show {
        body: String,
        now: i64,
        top: Option<usize>,
        hits: Vec<Hit>,
    },
    Terms(String, Vec<Key>, Option<String>, i64),
    Count(String, String, i64),
    Written(usize, String, usize),
    Read(Vec<(usize, DocAddress)>),
    Suggest(String, i64),
    Table(String, String),
    /// Since 0.17, see `Idx::knows`.
    ReadRouted(Vec<(usize, DocAddress)>),
    /// How long something takes as well. Since 0.23.
    Measured(Timed),
}

/// What can be measured. It is not just any question, because that could be nested without end.
#[derive(Clone, Serialize, Deserialize)]
pub enum Timed {
    Near(String, i64),
    Search { body: String, now: i64, near: Vec<Vec<Near>>, show: bool },
    Show { body: String, now: i64, top: Option<usize>, hits: Vec<Hit> },
}

impl From<Timed> for Wish {
    fn from(t: Timed) -> Wish {
        match t {
            Timed::Near(b, now) => Wish::Near(b, now),
            Timed::Search { body, now, near, show } => Wish::Search { body, now, near, show },
            Timed::Show { body, now, top, hits } => Wish::Show { body, now, top, hits },
        }
    }
}

#[derive(Serialize, Deserialize)]
pub enum Said {
    Nothing,
    There(Vec<There>),
    Names(String),
    /// What `Idx::tell` says, and its mark.
    About(Vec<(String, String)>),
    /// The name under which it is kept, what was found, and how many places are missing and why.
    Found(Option<String>, Found, Option<(usize, u16, String, String)>),
}

impl Wish {
    fn new(w: What) -> Result<Wish, EsError> {
        Ok(match w {
            What::Nothing => Wish::Nothing,
            What::Near(b, now) => Wish::Near(b, now),
            What::Search { body, now, near, show } => Wish::Search { body, now, near, show },
            What::Show { body, now, top, hits } => Wish::Show { body, now, top, hits },
            What::Terms(f, k, q, now) => Wish::Terms(f, k, q, now),
            What::Count(q, r, now) => Wish::Count(q, r, now),
            What::Written(at, q, max) => Wish::Written(at, q, max),
            What::Read(l) => Wish::Read(l),
            What::ReadRouted(l) => Wish::ReadRouted(l),
            What::Suggest(b, now) => Wish::Suggest(b, now),
            What::Measured(w) => match *w {
                What::Near(b, now) => Wish::Measured(Timed::Near(b, now)),
                What::Search { body, now, near, show } => {
                    Wish::Measured(Timed::Search { body, now, near, show })
                }
                What::Show { body, now, top, hits } => Wish::Measured(Timed::Show { body, now, top, hits }),
                w => Wish::new(w)?,
            },
            What::Table(p, q) => {
                Wish::Table(serde_json::to_string(&p).map_err(|e| EsError::parsing(e.to_string()))?, q)
            }
            What::All(..)
            | What::Get(_)
            | What::GetRouted(_)
            | What::Stats
            | What::Seen(..)
            | What::Common(_) => {
                return Err(EsError::bad("illegal_argument_exception", "another cluster is not asked this"))
            }
        })
    }
}

/// Some indices of another cluster, for one request.
pub struct Open {
    pub remote: Arc<Remote>,
    pub find: Find,
}

fn odd(r: &Remote) -> EsError {
    let m = format!("the answer of [{}] cannot be read, is it of another version?", r.name);
    EsError::new(502, "remote_transport_exception", m)
}

/// Asks another cluster something. Returns the address of the node that answered.
fn send(
    r: &Remote,
    to: Option<&str>,
    id: Option<&str>,
    name: String,
    ask: Ask,
) -> Result<(String, Said), EsError> {
    let mut b = vec![LEVEL];
    let l = postcard::to_stdvec(&Letter { name, ask }).map_err(|_| odd(r))?;
    b.extend(pack(l));
    let path = id.map_or(PATH.to_string(), |i| format!("{PATH}/{}", crate::api::url_encode(i)));
    let (url, b) = r.send(to, &path, &b)?;
    let b = unpack_most(&b, LARGE).map_err(|_| odd(r))?;
    Ok((url, postcard::from_bytes(&b).map_err(|_| odd(r))?))
}

pub fn greet(r: &Remote) -> Result<(), EsError> {
    send(r, None, None, String::new(), Ask::Hello).map(|_| ())
}

/// What `_resolve/index` says there.
pub fn names(r: &Remote, f: Find) -> Result<Value, EsError> {
    match send(r, None, None, halt::own().name().to_string(), Ask::Names(f))? {
        (_, Said::Names(s)) => serde_json::from_str(&s).map_err(|_| odd(r)),
        _ => Err(odd(r)),
    }
}

/// Whether there is an index that is meant there.
pub fn has_any(r: &Remote, f: Find) -> Result<bool, EsError> {
    match send(r, None, None, halt::own().name().to_string(), Ask::Find(f))? {
        (_, Said::There(l)) => Ok(!l.is_empty()),
        _ => Err(odd(r)),
    }
}

impl Open {
    pub fn new(remote: Arc<Remote>, find: Find) -> Arc<Open> {
        Arc::new(Open { remote, find })
    }

    fn send(&self, to: Option<&str>, id: Option<&str>, ask: Ask) -> Result<(String, Said), EsError> {
        send(&self.remote, to, id, halt::own().name().to_string(), ask)
    }

    /// The indices that it is about.
    pub fn look(self: &Arc<Self>, e: &Engine) -> Result<Vec<Seen>, EsError> {
        let (url, l) = match self.send(None, None, Ask::Find(self.find.clone()))? {
            (url, Said::There(l)) => (url, l),
            _ => return Err(odd(&self.remote)),
        };
        let make = |t: &There, tell: Tell| {
            let abroad = crate::storage::abroad::Abroad { from: self.clone(), places: t.places };
            let name = format!("{}:{}", self.remote.name, t.name);
            e.foreign(&name, (&t.uuid, t.created, &t.mark), abroad, tell)
        };
        // Most are known already. The others are asked for at once.
        let mut out: Vec<Option<Arc<Idx>>> =
            l.iter().map(|t| make(t, &|| anyhow::bail!("not known")).ok()).collect();
        let new: Vec<usize> = (0..l.len()).filter(|n| out[*n].is_none()).collect();
        if !new.is_empty() {
            let uuids = new.iter().map(|n| l[*n].uuid.clone()).collect();
            let told = match self.send(Some(&url), None, Ask::About(self.find.clone(), uuids))? {
                (_, Said::About(t)) if t.len() == new.len() => t,
                _ => return Err(odd(&self.remote)),
            };
            for (n, (mark, told)) in new.into_iter().zip(told) {
                // It may have changed since it was found.
                let t = There { mark, ..l[n].clone() };
                out[n] = Some(make(&t, &|| Ok(told.clone())).map_err(|e| EsError::of(&e))?);
            }
        }
        Ok(out.into_iter().flatten().zip(l).map(|(i, t)| (i, t.also)).collect())
    }

    /// Asks about some of its indices: each with the number of its first place.
    pub(super) fn ask(&self, parts: &[(usize, String)], to: Option<&str>, on: On, what: What) -> Heard {
        let wish = Wish::new(what)?;
        let (id, ask) = match on {
            On::Kept { id, keep } => (Some(id), Ask::Go { keep, wish }),
            // What is hidden there is up to the other cluster.
            On::Now { keep, .. } | On::Named { keep, .. } | On::Veiled { keep, .. } => {
                (None, Ask::Begin { find: self.find.clone(), parts: parts.to_vec(), keep, wish })
            }
        };
        let own = halt::own();
        let (remote, url, name) = (self.remote.clone(), to.map(str::to_string), own.name().to_string());
        own.with(&format!("remote {}", remote.name), move || {
            let _ = send(&remote, url.as_deref(), None, name, Ask::Halt);
        })?;
        match self.send(to, id.as_deref(), ask)? {
            (url, Said::Found(kept, found, missing)) => {
                let missing = missing.map(|(n, s, k, r)| (n, EsError::new(s, known(&k), r)));
                Ok((url, Answer { kept, found }, missing))
            }
            _ => Err(odd(&self.remote)),
        }
    }
}

/// What another cluster has open here.
pub struct Guest {
    pub snap: Arc<Snapshot>,
    sees: Sees,
}

/// Reads a question.
pub fn read(b: &[u8], most: usize) -> Result<Letter, EsError> {
    let odd = || EsError::bad("illegal_argument_exception", STRANGE);
    let Some((&LEVEL, b)) = b.split_first() else { return Err(odd()) };
    let b = unpack_most(b, most).map_err(|_| odd())?;
    postcard::from_bytes(&b).map_err(|_| odd())
}

pub fn write(s: &Said) -> Result<Vec<u8>> {
    Ok(pack(postcard::to_stdvec(s)?))
}

impl Find {
    /// What may be seen of an index by those that both clusters allow it to.
    pub fn may<'a>(
        &self,
        own: &'a dyn Fn(&str, u32) -> Option<Sight>,
    ) -> impl Fn(&str) -> Option<Sight> + use<'a> {
        let need = if self.fields { index::READ | index::VIEW } else { index::READ };
        let asked = self.roles.as_ref().map(Roles::rights);
        move |n: &str| {
            let mine = both(own(n, need)?, own(n, index::ABROAD)?);
            match &asked {
                Some(r) => Some(both(mine, r.on(n, need)?)),
                None => Some(mine),
            }
        }
    }

    /// The indices that it means here. `own` says what the one that asks may do.
    pub fn look(&self, e: &Engine, own: &dyn Fn(&str, u32) -> Option<Sight>) -> Result<Resolved> {
        if self.expr.split(',').any(|p| !p.starts_with('<') && p.contains(':')) {
            let m = format!("[{}] is asked for indices of other clusters", self.name);
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
        e.look(&self.expr, crate::storage::Scope::docs(self.lenient, self.hidden), &self.may(own))
    }

    pub fn there(&self, e: &Engine, own: &dyn Fn(&str, u32) -> Option<Sight>) -> Result<Vec<There>> {
        let may = self.may(own);
        let (aliases, streams) = (e.aliases(), e.streams());
        let one = |i: Arc<Idx>| {
            let named = aliases.iter().filter(|(_, t)| t.contains_key(&i.name)).map(|(a, _)| a);
            let part = streams.iter().filter(|(_, d)| d.0.contains(&i.name)).map(|(s, _)| s);
            There {
                also: named.chain(part).filter(|n| may(n).is_some()).cloned().collect(),
                name: i.name.clone(),
                uuid: i.uuid.clone(),
                created: i.created,
                places: i.spread().0,
                mark: i.mark(),
            }
        };
        Ok(self.look(e, own)?.list.into_iter().map(one).collect())
    }

    /// What some of these indices are like.
    pub fn about(
        &self,
        e: &Engine,
        own: &dyn Fn(&str, u32) -> Option<Sight>,
        uuids: &[String],
    ) -> Result<Vec<(String, String)>> {
        let l = self.look(e, own)?.list;
        let one = |u: &String| {
            let told = l.iter().find(|i| i.uuid == *u).map(|i| i.tell());
            told.map(|t| (crate::storage::abroad::mark_of(&t), t))
                .ok_or_else(|| EsError::index_not_found(u).into())
        };
        uuids.iter().map(one).collect()
    }
}

impl Guest {
    pub fn new(
        e: &Engine,
        find: &Find,
        own: &dyn Fn(&str, u32) -> Option<Sight>,
        parts: Vec<(usize, String)>,
    ) -> Result<Guest> {
        let Resolved { list, sights, .. } = find.look(e, own)?;
        let shown = |n: &str| format!("{}:{n}", find.name);
        let may = find.may(own);
        let sees_all = |n: &str| may(n).is_some_and(|s| s.docs.is_none());
        // Those that are gone by now have nothing.
        let own = |(at, uuid): (usize, String)| Some((at, list.iter().find(|i| i.uuid == uuid)?.clone()));
        let l: Vec<(usize, Arc<Idx>)> = parts.into_iter().filter_map(own).collect();
        let open = l.iter().filter(|(_, i)| sees_all(&i.name)).map(|(_, i)| shown(&i.name)).collect();
        let sights = sights.map(|s| {
            let l = s.as_object().into_iter().flatten();
            Value::Object(l.map(|(n, s)| (shown(n), s.clone())).collect::<Map<_, _>>())
        });
        Ok(Guest { snap: Arc::new(known_as(e, l, &find.name)?), sees: Sees { sights, open } })
    }

    /// Lets other nodes keep what belongs to it.
    pub fn keep(&mut self, ttl: Duration) -> Result<()> {
        Arc::get_mut(&mut self.snap).map_or(Ok(()), |s| s.keep(ttl))
    }

    /// Answers a question. If there will be more, other nodes keep what they were asked about.
    pub fn first(&mut self, wish: &Wish, more: bool) -> Result<(Found, Option<(usize, EsError)>)> {
        let (found, missing, kept) = {
            let mut w = Whole::new(&self.snap, &self.sees);
            let found = w.answer(wish)?;
            let kept = w.visit.as_ref().map(|v| v.held());
            (found, w.visit.and_then(|v| v.failures()), kept)
        };
        if let (true, Some(k), Some(s)) = (more, kept, Arc::get_mut(&mut self.snap)) {
            s.hold(k);
        }
        Ok((found, missing))
    }

    pub fn again(snap: &Snapshot, sees: &Sees, wish: &Wish) -> Result<(Found, Option<(usize, EsError)>)> {
        let mut w = Whole::new(snap, sees);
        let found = w.answer(wish)?;
        Ok((found, w.visit.and_then(|v| v.failures())))
    }

    pub fn parts(&self) -> (Arc<Snapshot>, Sees) {
        (self.snap.clone(), self.sees.clone())
    }
}
