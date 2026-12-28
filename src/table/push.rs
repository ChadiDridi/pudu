//! Turns conditions into queries, so that an index finds the rows instead of looking at all of them.

use serde_json::{json, Map, Value};

use super::funcs::asked;
use super::plan::{Ex, Slot};
use super::val::{Ty, Val};
use crate::error::EsError;
use crate::mapping::{FieldType, Mapping, Target};
use crate::shape::Relation;

/// Functions that only an index can answer.
pub const SEARCHES: [&str; 7] = ["match", "match_phrase", "term", "qstr", "kql", "match_sql", "query"];

pub struct Pushed {
    pub query: Value,
    /// Whether it finds exactly the rows for which the condition is true, as long as these columns have
    /// no more than one value in a row. If not, it finds more.
    pub exact: Option<Vec<Slot>>,
}

/// How many ends of time spans are asked for with one query.
const SPANS: usize = 64;

/// The name of the field that a column is, and its type in this query.
pub type Fields<'a> = &'a dyn Fn(Slot) -> Option<(&'a str, Ty)>;

fn exact(query: Value, slot: Slot) -> Option<Pushed> {
    Some(Pushed { query, exact: Some(vec![slot]) })
}

/// A value as a query has it, if the field can have it.
fn value(v: &Val, t: &Target) -> Option<Value> {
    Some(match (t, v) {
        (Target::Keyword(_) | Target::Index(_), Val::Str(s) | Val::Ver(s)) => json!(&**s),
        (Target::Version(_), Val::Ver(s)) => json!(&**s),
        (Target::Bool(_), Val::Bool(b)) => json!(b),
        (Target::Long(_) | Target::Date(_), Val::Int(i)) => json!(i),
        (Target::Long(_), Val::Num(f)) if f.fract() == 0.0 && f.abs() < 9e15 => json!(*f as i64),
        (Target::Double(_), v) => json!(v.as_num()?),
        (Target::Ip(_), Val::Ip(_)) => json!(v.text(Ty::Ip, crate::dates::Zone::UTC)),
        _ => return None,
    })
}

pub fn push(e: &Ex, m: &Mapping, fields: Fields<'_>) -> Result<Option<Pushed>, EsError> {
    let Ex::Call { f, args, .. } = e else {
        return Ok(None);
    };
    if SEARCHES.contains(&f.as_str()) {
        return Ok(Some(Pushed { query: search(f, args)?, exact: Some(vec![]) }));
    }
    let all = || args.iter().map(|a| push(a, m, fields)).collect::<Result<Vec<_>, _>>();
    match f.as_str() {
        "and" => {
            let l = all()?;
            let whole = l.iter().all(|p| p.as_ref().is_some_and(|p| p.exact.is_some()));
            let l: Vec<Pushed> = l.into_iter().flatten().collect();
            if l.is_empty() {
                return Ok(None);
            }
            return Ok(Some(joined("filter", l, whole)));
        }
        "or" => {
            // One that cannot be asked could be true for any row.
            let Some(l) = all()?.into_iter().collect::<Option<Vec<_>>>() else { return Ok(None) };
            let whole = l.iter().all(|p| p.exact.is_some());
            return Ok(Some(joined("should", l, whole)));
        }
        "not true" => {
            // Exactly those that the condition does not find.
            let p = push(&args[0], m, fields)?.filter(|p| p.exact.is_some());
            return Ok(p.map(|p| Pushed { query: json!({"bool": {"must_not": [p.query]}}), exact: p.exact }));
        }
        "not" if args[0].is_search() => {
            let p = push(&args[0], m, fields)?;
            return Ok(p.map(|p| Pushed { query: json!({"bool": {"must_not": [p.query]}}), exact: p.exact }));
        }
        _ => {}
    }
    Ok(simple(f, args, m, fields))
}

fn joined(how: &str, l: Vec<Pushed>, whole: bool) -> Pushed {
    let mut cols = Vec::new();
    let mut queries = Vec::new();
    for p in l {
        cols.extend(p.exact.unwrap_or_default());
        queries.push(p.query);
    }
    Pushed { query: json!({"bool": {how: queries}}), exact: whole.then_some(cols) }
}

/// A condition about one column and constants.
fn simple(f: &str, args: &[Ex], m: &Mapping, fields: Fields<'_>) -> Option<Pushed> {
    let (slot, turned) = match (args.first()?, args.get(1)) {
        (Ex::Col(s), _) => (*s, false),
        (Ex::Lit(_), Some(Ex::Col(s))) if args.len() == 2 => (*s, true),
        _ => return None,
    };
    let lits: Vec<&Val> =
        args.iter().filter_map(|a| if let Ex::Lit(v) = a { Some(v) } else { None }).collect();
    if lits.len() + 1 != args.len() || lits.iter().any(|v| v.all().len() != 1) {
        return None;
    }
    let (name, ty) = fields(slot)?;
    if name == "_id" && matches!(f, "==" | "in") && !(f == "in" && turned) {
        let l: Vec<&str> = lits.iter().map(|v| v.as_str()).collect::<Option<_>>()?;
        return exact(json!({"ids": {"values": l}}), slot);
    }
    // Neither what is only known about a document as a whole nor what a script computes.
    if name.starts_with('_') && name != "_index" || m.runtime.contains_key(name) {
        return None;
    }
    let real = m.real(name);
    // There is no index to ask.
    if m.is_unread(real) && (m.whole_text(real).is_none() || matches!(f, "is_null" | "is_not_null")) {
        return None;
    }
    let target = m.resolve(name);
    if let (Target::Text(_), Some((sub, max)), true) =
        (&target, m.whole_text(name), f != "is_null" && f != "is_not_null")
    {
        // What is too long for the sub-field is looked at one by one, and so is everything with lists.
        let field = |s: Slot| fields(s).map(|(n, ty)| if s == slot { (sub, Ty::Keyword) } else { (n, ty) });
        let mut p = simple(f, args, m, &field)?;
        if !matches!(f, "==" | "in") || lits.iter().any(|v| v.as_str().is_none_or(|s| s.len() > max)) {
            let not = json!({"bool": {"filter": [{"exists": {"field": name}}], "must_not": [{"exists": {"field": sub}}]}});
            p.query = json!({"bool": {"should": [p.query, not]}});
        }
        return Some(Pushed { exact: None, ..p });
    }
    // Where it is converted, the condition is about the result.
    let same = match &target {
        Target::Unmapped => {
            // No row can fulfill a condition about nothing.
            let query = json!({"match_none": {}});
            return (f != "is_null").then_some(Pushed { query, exact: Some(vec![]) });
        }
        Target::Runtime(_) => return None,
        Target::Index(_) => ty == Ty::Keyword,
        _ => {
            let own = Ty::of(m.type_name(name.strip_suffix(".keyword").unwrap_or(name)));
            let own = if matches!(target, Target::Keyword(_)) && own == Ty::Text { Ty::Keyword } else { own };
            own == ty || own.is_whole() && ty.is_whole()
        }
    };
    if !same {
        return None;
    }
    let text = matches!(target, Target::Keyword(_)) && ty != Ty::Version;
    // Those of older indices are in the order of their texts.
    let ordered = !matches!(target, Target::Bool(_) | Target::Ip(_))
        && (ty != Ty::Version || matches!(target, Target::Version(_)));
    let range = |op: &str| {
        let op = match (op, turned) {
            ("<", false) | (">", true) => "lt",
            ("<=", false) | (">=", true) => "lte",
            (">", false) | ("<", true) => "gt",
            _ => "gte",
        };
        let v = value(lits[0], &target)?;
        let mut o = json!({ op: v });
        if matches!(target, Target::Date(_)) {
            o["format"] = json!("epoch_millis");
        }
        exact(json!({"range": {name: o}}), slot)
    };
    let one = |v: &Val| -> Option<Value> {
        let v = value(v, &target)?;
        Some(match &target {
            Target::Date(_) => json!({"range": {name: {"gte": v, "lte": v, "format": "epoch_millis"}}}),
            _ => json!({"term": {name: {"value": v}}}),
        })
    };
    if let Some(how) = f.strip_prefix("st_") {
        let how = match (how, turned) {
            ("within", true) => Relation::Contains,
            ("contains", true) => Relation::Within,
            (how, _) => Relation::read(how)?,
        };
        let is_place = matches!(target, Target::Geo(_) | Target::Shape(_));
        let to = asked(lits[0]).ok().filter(|to| is_place && !(how == Relation::Within && to.has_lines()));
        let to = to.map(|_| lits[0].text(Ty::Shape, crate::dates::Zone::UTC))?;
        let query = json!({"geo_shape": {name: {"shape": to, "relation": how.name()}}});
        return Some(Pushed { query, exact: Some(vec![]) });
    }
    match f {
        "is_not_null" => Some(Pushed { query: json!({"exists": {"field": name}}), exact: Some(vec![]) }),
        "is_null" => {
            let query = json!({"bool": {"must_not": [{"exists": {"field": name}}]}});
            Some(Pushed { query, exact: Some(vec![]) })
        }
        // A text is in the index as a whole if it is not too long.
        "==" | "in" if matches!(target, Target::Text(_)) => {
            let Some(FieldType::Text { keyword: Some(max) }) = m.fields.get(m.real(name)) else {
                return None;
            };
            let l: Option<Vec<&str>> = lits.iter().map(|v| v.as_str().filter(|s| s.len() <= *max)).collect();
            exact(json!({"terms": {format!("{name}.keyword"): l?}}), slot)
        }
        "==" => exact(one(lits[0])?, slot),
        // Each of these reads the whole column.
        "in" | "is during" if matches!(target, Target::Date(_)) && lits.len() > SPANS => None,
        "is during" => {
            let ends = lits.chunks(2).map(|c| Some((value(c[0], &target)?, value(c.get(1)?, &target)?)));
            let span = |(a, b)| json!({"range": {name: {"gte": a, "lte": b, "format": "epoch_millis"}}});
            let l: Vec<Value> = ends.map(|e| e.map(span)).collect::<Option<_>>()?;
            exact(json!({"bool": {"should": l}}), slot)
        }
        "in" if !turned => {
            let l: Vec<Value> = lits.iter().map(|v| one(v)).collect::<Option<_>>()?;
            exact(json!({"bool": {"should": l}}), slot)
        }
        "<" | "<=" | ">" | ">=" if ordered => range(f),
        "is between" if ordered => {
            let mut o = json!({"gte": value(lits[0], &target)?, "lte": value(lits[1], &target)?});
            if matches!(target, Target::Date(_)) {
                o["format"] = json!("epoch_millis");
            }
            exact(json!({"range": {name: o}}), slot)
        }
        "like" | "rlike" if text && !turned => {
            let how = if f == "like" { "wildcard" } else { "regexp" };
            let l: Vec<Value> = lits
                .iter()
                .map(|v| Some(json!({how: {name: {"value": v.as_str()?}}})))
                .collect::<Option<_>>()?;
            exact(json!({"bool": {"should": l}}), slot)
        }
        "starts_with" if text && !turned => {
            let start = lits[0].as_str()?;
            // A query would normalize it.
            if m.keyword_form(real, start.to_string()) != start {
                return None;
            }
            exact(json!({"prefix": {name: {"value": start}}}), slot)
        }
        "cidr_match" if matches!(target, Target::Ip(_)) && !turned => {
            let l: Vec<&str> = lits.iter().map(|v| v.as_str()).collect::<Option<_>>()?;
            exact(json!({"terms": {name: l}}), slot)
        }
        _ => None,
    }
}

fn search(f: &str, args: &[Ex]) -> Result<Value, EsError> {
    let lit = |i: usize| match args.get(i) {
        Some(Ex::Lit(v)) => v.clone(),
        _ => Val::Null,
    };
    let json = |v: &Val| match v {
        Val::Int(i) => json!(i),
        Val::Num(n) => json!(n),
        Val::Bool(b) => json!(b),
        v => json!(v.text(Ty::Keyword, crate::dates::Zone::UTC)),
    };
    let text = |i: usize| lit(i).as_str().unwrap_or("").to_string();
    // Options are pairs after the rest.
    let options = |from: usize| -> Map<String, Value> {
        let l: Vec<Val> = (from..args.len()).map(lit).collect();
        l.chunks(2)
            .filter(|c| c.len() == 2)
            .map(|c| (c[0].as_str().unwrap_or("").trim_start_matches('{').to_string(), json(&c[1])))
            .collect()
    };
    // `a=1;b=2` is how SQL has them.
    let listed = |i: usize| -> Map<String, Value> {
        let s = text(i);
        let l = s.split(';').filter_map(|p| p.split_once('='));
        l.map(|(k, v)| (k.trim().to_string(), json!(v.trim()))).collect()
    };
    let with = |mut o: Map<String, Value>, k: &str, v: Value| {
        o.insert(k.into(), v);
        o
    };
    Ok(match f {
        "match" => json!({"match": {text(0): with(options(2), "query", json(&lit(1)))}}),
        "match_phrase" => json!({"match_phrase": {text(0): with(options(2), "query", json(&lit(1)))}}),
        "term" => json!({"term": {text(0): {"value": json(&lit(1))}}}),
        "qstr" => json!({"query_string": with(options(1), "query", json!(text(0)))}),
        "kql" => {
            let q = crate::kibana::kql_to_lucene(&text(0))
                .map_err(|e| EsError::parsing(format!("cannot read the KQL query: {e}")))?;
            json!({"query_string": {"query": q}})
        }
        "query" => json!({"query_string": with(listed(1), "query", json!(text(0)))}),
        // Fields can be several, with weights.
        _ => {
            let fields: Vec<String> = text(0).split(',').map(|s| s.trim().to_string()).collect();
            let q = json(&lit(1));
            match &fields[..] {
                [one] if !one.contains(['^', '*']) => json!({"match": {one: with(listed(2), "query", q)}}),
                l => json!({"multi_match": with(with(listed(2), "fields", json!(l)), "query", q)}),
            }
        }
    })
}
