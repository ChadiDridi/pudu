//! Queries about parents and children, which a `join` field makes of documents: `has_child`, `has_parent` and
//! `parent_id`.

use std::rc::Rc;
use std::sync::Arc;

use anyhow::Result;
use serde_json::Value;
use tantivy::query::TermQuery;
use tantivy::schema::IndexRecordOption;

use tantivy::{DocId, SegmentReader};

use super::{inner_hits, is_true, none, only, perr, str_term, text, Ctx, Inner, Inside, Q};
use crate::columns::Col;
use crate::error::EsError;
use crate::fields::whole;
use crate::mapping::Target;
use crate::relations::Relations;
use crate::scan::Join;
use crate::score::{Bool, Constant, Joined};

fn wrong<T>(m: String) -> Result<T> {
    Err(EsError::bad("illegal_argument_exception", m).into())
}

fn unknown<T>(m: String) -> Result<T> {
    Err(EsError::bad("query_shard_exception", m).into())
}

/// Finds the parents or the children of a hit.
pub struct Kin {
    pub joined: Joined,
    /// The field with the kinds, and the kind of the parents.
    pub kinds: String,
    pub parent: String,
    /// Whether the hits are the children.
    pub up: bool,
}

impl Kin {
    /// What the parents or children of a hit have in their field. `None` if it can have none.
    pub fn value_of(&self, r: &SegmentReader, d: DocId) -> tantivy::Result<Option<String>> {
        let kinds = Col::open(r, &Target::Keyword(self.kinds.clone()))?;
        let mut kind = String::new();
        kinds.each(&[d], |_, ord| kind = kinds.string(ord));
        if (kind == self.parent) == self.up {
            return Ok(None);
        }
        self.joined.value_of(r, d)
    }

    /// Finds those with such a value that match.
    pub fn with(&self, value: &str) -> Q {
        let t = str_term(self.joined.keywords, &self.joined.column, value);
        let filter: Vec<Q> = vec![Box::new(TermQuery::new(t, IndexRecordOption::Basic))];
        Box::new(Bool { must: vec![self.joined.others.box_clone()], filter, ..Bool::default() })
    }
}

/// How many children there have to be.
fn count(b: &Value, name: &str, or: u32) -> Result<u32> {
    match b.get(name) {
        None | Some(Value::Null) => Ok(or),
        Some(v) => match whole(v).or_else(|| v.as_f64().map(|f| f as i64)) {
            Some(n) if n > 0 => Ok(u32::try_from(n).unwrap_or(u32::MAX)),
            Some(_) => wrong(format!("[has_child] requires positive '{name}' field")),
            None => wrong(format!("For input string: \"{}\"", text(v))),
        },
    }
}

impl<'a> Ctx<'a> {
    /// The field that says who belongs together.
    fn relations(&self) -> Option<Arc<Relations>> {
        self.mapping.join.clone()
    }

    /// The documents of one kind.
    fn of_kind(&self, r: &Relations, kind: &str) -> Q {
        let t = str_term(self.fields.keyword, &r.field, kind);
        Box::new(TermQuery::new(t, IndexRecordOption::Basic))
    }

    pub(super) fn kin(&self, name: &str, b: &Value, depth: usize) -> Result<Q> {
        let up = name == "has_parent";
        let known: &[&str] = match up {
            true => &["parent_type", "query", "score", "ignore_unmapped", "inner_hits"],
            false => &[
                "type",
                "query",
                "score_mode",
                "min_children",
                "max_children",
                "ignore_unmapped",
                "inner_hits",
            ],
        };
        only(name, b.as_object(), known)?;
        let inner = inner_hits(name, b)?;
        let how = match b.get("score_mode").map(text).as_deref() {
            None if up && is_true(b.get("score")) => Join::Max,
            None | Some("none") => Join::None,
            Some("min") => Join::Min,
            Some("max") => Join::Max,
            Some("sum") => Join::Sum,
            Some("avg") => Join::Avg,
            Some(m) => return wrong(format!("No score mode for child query [{m}] found")),
        };
        let key = if up { "parent_type" } else { "type" };
        let Some(kind) = b.get(key).filter(|v| !v.is_null()).map(text) else {
            return wrong(format!("[{name}] requires '{key}' field"));
        };
        let q = match b.get("query") {
            None | Some(Value::Null | Value::Array(_)) => {
                return wrong(format!("[{name}] requires 'query' field"))
            }
            Some(q @ Value::Object(_)) => q,
            Some(_) => return perr(format!("[{name}] query does not support [query]")),
        };
        let (least, most) = (count(b, "min_children", 1)?, count(b, "max_children", u32::MAX)?);
        if most < least {
            return wrong("[has_child] 'max_children' is less than 'min_children'".into());
        }
        let lenient = is_true(b.get("ignore_unmapped"));
        let Some(r) = self.relations() else {
            return if lenient {
                Ok(none())
            } else {
                unknown(format!("[{name}] no join field has been configured"))
            };
        };
        let parent = if up { r.is_parent(&kind).then_some(&*kind) } else { r.parent_of(&kind) };
        let Some(parent) = parent else {
            let what = if up { "parent" } else { "child" };
            return match lenient {
                true => Ok(none()),
                false => {
                    unknown(format!("[{name}] join field [{}] doesn't hold [{kind}] as a {what}", r.field))
                }
            };
        };
        // Those are documents of their own, wherever this one is.
        let others = Ctx { path: None, inner: Rc::default(), names: Rc::default(), ..self.clone() };
        let query = others.parse_at(q, depth + 1)?;
        let seen = Bool {
            must: vec![others.visible(query.box_clone())?],
            filter: vec![self.of_kind(&r, &kind)],
            ..Bool::default()
        };
        let own: Q = match up {
            true => Box::new(Bool {
                should: r.children_of(parent).iter().map(|c| self.of_kind(&r, c)).collect(),
                ..Bool::default()
            }),
            false => self.of_kind(&r, parent),
        };
        let joined = Joined::new(
            (self.fields.keyword, r.column(parent)),
            Box::new(seen),
            own,
            (how, least, most),
            self.searcher,
        );
        if let Some(o) = inner {
            let (name, request) = self.shown_inside(o, &kind)?;
            let (inner, names) = (others.inner.take(), others.names.take());
            let kin = Kin { joined: joined.clone(), kinds: r.field.clone(), parent: parent.to_string(), up };
            let of = Inside::Kin(Box::new(kin));
            self.inner.borrow_mut().push(Inner { name, of, request, query, inner, names });
        }
        Ok(Box::new(joined))
    }

    /// The children of one document.
    pub(super) fn parent_id(&self, b: &Value) -> Result<Q> {
        only("parent_id", b.as_object(), &["type", "id", "ignore_unmapped"])?;
        let of = |k: &str| match b.get(k).filter(|v| !v.is_null()) {
            Some(v) => Ok(text(v)),
            None => wrong(format!("[parent_id] requires '{k}' field")),
        };
        let (kind, id) = (of("type")?, of("id")?);
        let lenient = is_true(b.get("ignore_unmapped"));
        let Some(r) = self.relations() else {
            let m = format!("[parent_id] no join field found for index [{}]", self.mapping.index);
            return if lenient { Ok(none()) } else { unknown(m) };
        };
        let Some(parent) = r.parent_of(&kind) else {
            let m = format!("[parent_id] no relation found for child [{kind}]");
            return if lenient { Ok(none()) } else { unknown(m) };
        };
        let of_kind =
            self.said(Box::new(Constant(self.of_kind(&r, &kind))), || format!("{}:{kind}", r.field));
        Ok(Box::new(Bool {
            must: vec![self.term(&r.column(parent), &Value::String(id))?],
            filter: vec![of_kind],
            ..Bool::default()
        }))
    }
}
