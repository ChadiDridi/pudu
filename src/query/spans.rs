//! Queries for words that have to be at certain places: near each other, at the start, not around others.

use std::cell::Cell;
use std::sync::Arc;

use anyhow::Result;
use serde_json::{Map, Value};

use super::ask::{illegal, refused, wrong, Options, Pattern, Rewrite, Sought};
use super::text::{too_many, Asked, MOST_CLAUSES};
use super::{Ctx, Q};
use crate::mapping::Target;
use crate::score::{Nothing, Place, Span, Spans};

/// How deep queries may be in each other.
const DEEPEST: usize = 30;

/// The names of these queries.
pub const SPANS: &[&str] = &[
    "span_term",
    "span_near",
    "span_or",
    "span_not",
    "span_first",
    "span_containing",
    "span_within",
    "span_multi",
    "field_masking_span",
    "span_field_masking",
];

/// A part of such a query.
struct Part {
    /// The field that it says to be about. All parts have to be about the same one.
    field: String,
    span: Span,
    /// What says how much it counts if it is the whole query.
    place: Option<Arc<Place>>,
    /// Why there is nothing to be found.
    never: Option<&'static str>,
}

impl Part {
    fn never(field: &str, why: &'static str) -> Part {
        Part { field: field.into(), span: Span::Or(vec![]), place: None, never: Some(why) }
    }

    fn show(&self) -> String {
        match self.never {
            Some("") => format!("SpanMatchNoDocsQuery(\"unmapped field: {}\")", self.field),
            Some(why) => format!("SpanMatchNoDocsQuery(\"{why}\")"),
            None => self.span.show(&self.field),
        }
    }
}

/// The query with the name of its kind, or an error if it is not a single one.
fn single(v: &Value) -> Result<(&str, &Value)> {
    let Some(o) = v.as_object() else {
        return wrong("[_na] query malformed, must start with start_object");
    };
    let mut l = o.iter();
    let Some((name, b)) = l.next() else { return illegal("query malformed, empty clause found") };
    if l.next().is_some() {
        return wrong(format!("[{name}] malformed query, expected [END_OBJECT] but found [FIELD_NAME]"));
    }
    Ok((name, b))
}

/// A whole number that may be a text or have something behind the point. Nothing is zero.
fn whole(v: &Value) -> Result<i64> {
    let n = match v {
        Value::Null => Some(0.0),
        Value::Number(n) => n.as_f64(),
        v => super::text(v).trim().parse().ok(),
    };
    match n.map(f64::trunc) {
        None => super::ask::not_whole(&super::text(v)),
        Some(n) if n < i32::MIN.into() || n > i32::MAX.into() => illegal(format!(
            "Numeric value ({}) out of range of int ({} - {})",
            super::text(v),
            i32::MIN,
            i32::MAX
        )),
        Some(n) => Ok(n as i64),
    }
}

/// The body of a query, which has to be an object.
fn body<'v>(name: &str, b: &'v Value) -> Result<&'v Map<String, Value>> {
    match b.as_object() {
        Some(o) => Ok(o),
        None => wrong(format!("[{name}] query malformed, no start_object after query name")),
    }
}

/// The only field in it.
fn field<'v>(name: &str, b: &'v Value) -> Result<(&'v str, &'v Value)> {
    let mut l = body(name, b)?.iter();
    let Some((f, v)) = l.next() else { return illegal("field name is null or empty") };
    match l.next() {
        Some((g, _)) => {
            wrong(format!("[{name}] query doesn't support multiple fields, found [{f}] and [{g}]"))
        }
        None => Ok((f, v)),
    }
}

impl Ctx<'_> {
    pub fn spanned(&self, name: &str, b: &Value, depth: usize) -> Result<Q> {
        let p = self.span(name, b, depth)?;
        Ok(match p.place {
            Some(place) => Box::new(Spans { place, span: p.span }),
            None => Box::new(Nothing),
        })
    }

    /// Something that a query has to have, under a certain name.
    fn inner(&self, of: &str, k: &str, v: &Value, depth: usize) -> Result<Part> {
        let (name, b) = single(v)?;
        let (of, k) = match of {
            "field_masking_span" => ("span_field_masking", "[query]".to_string()),
            _ => (of, format!("[{k}]")),
        };
        if !SPANS.contains(&name) {
            // It may be wrong as well.
            self.parse_at(v, depth + 1)?;
            return wrong(match of {
                "span_field_masking" => format!("[{of}] query must be of type span query"),
                _ => format!("{of} {k} must be of type span query"),
            });
        }
        let p = self.span(name, b, depth + 1)?;
        let own = Options::new(name, b.as_object()).boost()?;
        let boost = match name {
            "span_term" => match b.as_object().and_then(|o| o.values().next()) {
                Some(Value::Object(o)) => Options::new(name, Some(o)).boost()?,
                _ => own,
            },
            _ => own,
        };
        if boost != 1.0 {
            let m =
                format!("{of} {k} as a nested span clause can't have non-default boost value [{boost:?}]");
            return wrong(m);
        }
        if let Some(place) = &p.place {
            self.named(name, b, || Box::new(Spans { place: place.clone(), span: p.span.clone() }))?;
        }
        Ok(p)
    }

    /// The same for one that is an object if it is there. The error says what is needed.
    fn needed(
        &self,
        o: &Options,
        k: &str,
        depth: usize,
        missing: impl FnOnce() -> anyhow::Error,
    ) -> Result<Part> {
        match o.map.and_then(|m| m.get(k)) {
            None => Err(missing()),
            Some(v @ Value::Object(_)) => self.inner(o.query, k, v, depth),
            Some(_) => wrong(format!("[{}] query does not support [{k}]", o.query)),
        }
    }

    /// Several of them, where some can be a number of places with any words.
    fn clauses(&self, o: &Options, depth: usize) -> Result<Vec<Result<Part, (String, i64)>>> {
        let none = || wrong(format!("{} must include [clauses]", o.query));
        let l = match o.map.and_then(|m| m.get("clauses")) {
            None => return none(),
            Some(Value::Array(l)) if l.is_empty() => return none(),
            Some(Value::Array(l)) => l,
            Some(_) => return wrong(format!("[{}] query does not support [clauses]", o.query)),
        };
        if l.len() > MOST_CLAUSES {
            return Err(too_many(MOST_CLAUSES));
        }
        let one = |v: &Value| match single(v)? {
            ("span_gap", b) => {
                let (f, v) = field("span_gap", b)?;
                if v.is_object() || v.is_array() {
                    return wrong(format!("[span_gap] needs a number for [{f}]"));
                }
                Ok(Err((self.mapping.real(f).to_string(), whole(v)?)))
            }
            _ => self.inner(o.query, "clauses", v, depth).map(Ok),
        };
        l.iter().map(one).collect()
    }

    /// One that is made of others.
    fn made(&self, field: String, span: Span) -> Part {
        let mut words = Vec::new();
        span.words(&mut words);
        // A field without words of its own cannot say how much they count. Theirs can.
        let own = self.asked(&field).place.or_else(|| words.first().map(|w| w.0.clone()));
        Part { place: own.filter(|_| !words.is_empty()), field, span, never: None }
    }

    fn span(&self, name: &str, b: &Value, depth: usize) -> Result<Part> {
        if depth > DEEPEST {
            return wrong("query is nested too deeply");
        }
        if name == "span_term" {
            return self.span_term(b);
        }
        let o = Options::new(name, Some(body(name, b)?));
        let missing = |m: String| move || crate::error::EsError::parsing(m).into();
        let other = |a: &Part, b: &Part| a.field != b.field;
        Ok(match name {
            "span_near" => {
                o.only(&["clauses", "slop", "in_order"])?;
                let mut l = self.clauses(&o, depth)?;
                let slop = o.get("slop").map_or(Ok(0), whole)?;
                let ordered = o.on("in_order", true)?;
                if l.len() == 1 {
                    return Ok(match l.remove(0) {
                        Ok(p) => p,
                        Err((f, _)) => Part::never(&f, "there are no words"),
                    });
                }
                let field = match &l[0] {
                    Ok(p) => p.field.clone(),
                    Err((f, _)) => f.clone(),
                };
                let mut parts = Vec::with_capacity(l.len());
                for p in l {
                    parts.push(match p {
                        Err((f, _)) if f != field => {
                            return refused("[span_near] clauses must have same field");
                        }
                        Err(_) if !ordered => {
                            return refused("Gaps can only be added to ordered near queries");
                        }
                        Err((_, n)) => Span::Gap(n),
                        Ok(p) if p.field != field => {
                            return refused(format!(
                                "Cannot add clause {} to SpanNearQuery for field {field}",
                                p.show()
                            ));
                        }
                        Ok(p) => p.span,
                    });
                }
                if parts.iter().all(|p| matches!(p, Span::Gap(_))) {
                    return Ok(Part::never(&field, "there are no words"));
                }
                self.made(field, if ordered { Span::Near(parts, slop) } else { Span::Around(parts, slop) })
            }
            "span_or" => {
                o.only(&["clauses"])?;
                let mut l = Vec::new();
                for p in self.clauses(&o, depth)? {
                    let Ok(p) = p else { return refused("A [span_gap] can only be a part of [span_near]") };
                    l.push(p);
                }
                if l.iter().any(|p| other(p, &l[0])) {
                    return refused("Clauses must have same field.");
                }
                let field = l[0].field.clone();
                self.made(field, Span::Or(l.into_iter().map(|p| p.span).collect()))
            }
            "span_first" => {
                o.only(&["match", "end"])?;
                let p = self.needed(
                    &o,
                    "match",
                    depth,
                    missing("span_first must have [match] span query clause".into()),
                )?;
                let Some(end) = o.get("end") else { return wrong("span_first must have [end] set for it") };
                let end = whole(end)?;
                if end < 0 {
                    return illegal("parameter [end] needs to be positive.");
                }
                self.made(p.field, Span::First(Box::new(p.span), end))
            }
            "span_not" => {
                o.only(&["include", "exclude", "pre", "post", "dist"])?;
                let part = |k: &str| {
                    let m = format!("span_not must have [{k}] span query clause");
                    self.needed(&o, k, depth, missing(m))
                };
                let (yes, no) = (part("include")?, part("exclude")?);
                let number = |k: &str| o.get(k).map(whole).transpose();
                let (pre, post) = match (number("dist")?, number("pre")?, number("post")?) {
                    (Some(_), Some(_), _) | (Some(_), _, Some(_)) => {
                        return wrong("span_not can either use [dist] or [pre] & [post] (or none)");
                    }
                    (Some(n), ..) => (n, n),
                    (None, a, b) => (a.unwrap_or(0), b.unwrap_or(0)),
                };
                if other(&yes, &no) {
                    return refused("Clauses must have same field.");
                }
                let both = Box::new([yes.span, no.span]);
                self.made(yes.field, Span::Not(both, pre.max(0), post.max(0)))
            }
            "span_containing" | "span_within" => {
                o.only(&["big", "little"])?;
                let part = |k: &str| {
                    self.needed(&o, k, depth, || match name {
                        "span_within" => {
                            crate::error::EsError::parsing(format!("span_within must include [{k}]")).into()
                        }
                        _ => {
                            let m = format!("inner clause [{k}] cannot be null.");
                            crate::error::EsError::bad("illegal_argument_exception", m).into()
                        }
                    })
                };
                let (big, little) = (part("big")?, part("little")?);
                if other(&big, &little) {
                    return refused("big and little not same field");
                }
                let both = Box::new([big.span, little.span]);
                self.made(
                    big.field,
                    if name == "span_within" { Span::Within(both) } else { Span::Containing(both) },
                )
            }
            "span_multi" => {
                o.only(&["match"])?;
                match o.map.and_then(|m| m.get("match")) {
                    None => return wrong("[span_multi] must have [match] multi term query clause"),
                    Some(v @ Value::Object(_)) => self.patterns(v, depth)?,
                    Some(_) => return wrong("[span_multi] query does not support [match]"),
                }
            }
            _ => {
                o.only(&["query", "field"])?;
                let m = |k: &str| missing(format!("span_field_masking must have [{k}"));
                let o = Options::new("field_masking_span", o.map);
                let p = self.needed(&o, "query", depth, m("query] span query clause"))?;
                let Some(f) = o.get("field").map(super::text) else { return Err(m("field] set for it")()) };
                // On its own the other name changes nothing.
                Part { field: self.mapping.real(&f).to_string(), ..p }
            }
        })
    }

    /// A single word, written as it is in the index.
    fn span_term(&self, b: &Value) -> Result<Part> {
        let (f, v) = field("span_term", b)?;
        let v = match v {
            Value::Object(m) => {
                let o = Options::new("span_term", Some(m));
                o.only(&["value", "term"])?;
                o.get("value").or_else(|| o.get("term"))
            }
            v => Some(v).filter(|v| !v.is_null()),
        };
        let v = match v {
            None => return illegal("value cannot be null"),
            Some(Value::Array(_) | Value::Object(_)) => return wrong("[span_term] needs a single word"),
            Some(v) => super::text(v),
        };
        let a = self.asked(f);
        if self.is_missing(&a) {
            return Ok(Part::never(self.mapping.real(f), ""));
        }
        self.searchable(f, &a.of)?;
        self.spend(1)?;
        match &a.place {
            Some(p) if a.placed() && !a.flat => Ok(self.just(f, p, vec![v])),
            _ if matches!(a.of, Target::Queries(_)) => super::percolate::not_directly(),
            _ => refused(format!(
                "Span term query requires position data, but field {f} was indexed without position data"
            )),
        }
    }

    pub fn is_missing(&self, a: &Asked) -> bool {
        matches!(a.of, Target::Unmapped) && self.mapping.type_name(self.mapping.real(&a.name)) != "binary"
    }

    /// Any of some words of a field, which can be a part of the one that was asked for.
    fn just(&self, name: &str, place: &Arc<Place>, words: Vec<String>) -> Part {
        let mut l: Vec<Span> = words.into_iter().map(|w| Span::Word((place.clone(), w))).collect();
        let span = if l.len() == 1 { l.remove(0) } else { Span::Or(l) };
        Part { field: self.mapping.real(name).to_string(), span, place: Some(place.clone()), never: None }
    }

    /// The words that a pattern stands for.
    fn patterns(&self, v: &Value, depth: usize) -> Result<Part> {
        let (name, b) = single(v)?;
        if !["prefix", "wildcard", "regexp", "fuzzy", "range"].contains(&name) {
            self.parse_at(v, depth + 1)?;
            return wrong("[span_multi] [match] must be of type multi term query");
        }
        let nothing = "Inner query rewrote to match_none";
        let no_words = |a: &Asked| {
            refused(format!(
                "[span_multi] needs a field with words at known places, which [{}] of type [{}] is not",
                a.name,
                self.mapping.type_name(self.mapping.real(&a.name))
            ))
        };
        if name == "range" {
            // Whatever else may be wrong with it.
            self.parse_at(v, depth + 1)?;
            let mut l = body(name, b)?.iter().filter(|(k, _)| *k != "boost" && *k != "_name");
            let Some((f, m)) = l.next() else { return wrong("[range] query requires one field") };
            let a = self.asked(f);
            if self.is_missing(&a) {
                return Ok(Part::never(self.mapping.real(f), nothing));
            }
            let Some(place) = a.place.as_ref().filter(|_| a.placed() && !a.flat) else { return no_words(&a) };
            let end = |a: &str, b: &str, c: &str| {
                let get = |k: &str| m.get(k).filter(|v| !v.is_null()).map(super::text);
                get(a)
                    .map(|v| (v, true))
                    .or_else(|| get(b).map(|v| (v, false)))
                    .or_else(|| Some((get(c)?, true)))
            };
            let (lo, hi) = (end("gte", "gt", "from"), end("lte", "lt", "to"));
            if lo.is_none() && hi.is_none() {
                return refused("[span_multi] needs a [range] with at least one end");
            }
            let accept = move |w: &str| {
                lo.as_ref().is_none_or(|(v, with)| w > &**v || (*with && w == v))
                    && hi.as_ref().is_none_or(|(v, with)| w < &**v || (*with && w == v))
            };
            let p = Pattern { start: String::new(), shown: String::new(), accept: Arc::new(accept) };
            return Ok(self.just(f, place, self.taken(place, &p, usize::MAX)?));
        }
        let s = Sought::parse(name, b)?;
        let a = self.asked(s.field);
        let missing = self.is_missing(&a);
        if !missing && name == "prefix" && (a.place.as_ref().is_none_or(|p| p.text().is_none()) || a.flat) {
            return refused(format!(
                "Can only use span prefix queries on text fields - not on [{}] {}",
                a.name,
                self.which_is(&a.name)
            ));
        }
        if name == "fuzzy" {
            // Says what is wrong with the field.
            self.of_words(name, b)?;
        } else {
            self.patterned(&a, name)?;
        }
        if missing {
            return Ok(Part::never(self.mapping.real(s.field), nothing));
        }
        self.searchable(s.field, &a.of)?;
        let Some(place) = a.place.as_ref().filter(|_| a.placed() && !a.flat) else { return no_words(&a) };
        let most = match s.rewrite {
            Some(Rewrite::Top(n) | Rewrite::Flat(n) | Rewrite::Blended(n)) => n,
            _ => usize::MAX,
        };
        let words = match name {
            "fuzzy" => {
                let mut f = s.fuzzy.expect("this kind has it");
                if s.rewrite.is_some() {
                    f.expansions = most;
                }
                let l = self.similar(place, &s.value, &f)?;
                self.spend(l.len())?;
                l.into_iter().map(|w| w.0).collect()
            }
            "prefix" if !s.fold => {
                if let Some(starts) = self.starts_of(&a, &s.value) {
                    return Ok(self.just(s.field, &starts, vec![s.value]));
                }
                let p = Pattern { start: s.value, shown: String::new(), accept: Arc::new(|_| true) };
                self.taken(place, &p, most)?
            }
            "prefix" => {
                let start = s.value.to_ascii_lowercase();
                let accept = Arc::new(move |w: &str| w.to_ascii_lowercase().starts_with(&start));
                self.taken(place, &Pattern { start: String::new(), shown: String::new(), accept }, most)?
            }
            "wildcard" => self.taken(place, &self.wildcard_form(&a, &s.value, s.fold)?, most)?,
            _ => self.taken(place, &self.regexp_form(&a, &s.value, s.flags, s.fold)?, most)?,
        };
        Ok(self.just(s.field, place, words))
    }

    /// The first so many words of a field that a pattern accepts, or all of them if that is not too much.
    fn taken(&self, place: &Arc<Place>, p: &Pattern, most: usize) -> Result<Vec<String>> {
        let l = self.words_like(place, p, most.min(MOST_CLAUSES + 1))?;
        self.spend(l.len())?;
        Ok(l.into_iter().collect())
    }

    /// Each word that has to be looked for takes some memory, so there may not be too many in all of a query.
    pub fn spend(&self, n: usize) -> Result<()> {
        let left: &Cell<usize> = &self.left;
        match left.get().checked_sub(n) {
            Some(n) => left.set(n),
            None => return Err(too_many(MOST_CLAUSES)),
        }
        Ok(())
    }
}
