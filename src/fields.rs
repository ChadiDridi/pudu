//! The parameters of fields: which ones each type has, what they may say, and how a field with them
//! reads the values of documents and queries.

use std::borrow::Cow;
use std::sync::{Arc, LazyLock};

use anyhow::{bail, Result};
use serde_json::{json, Map, Number, Value};
use tantivy::schema::OwnedValue;

use crate::analysis::{Analysis, Normalizer, TextField};
use crate::complete::{self, Complete};
use crate::dates::{Fine, Zone};
use crate::formats::{DateFormat, Names, USUAL, USUAL_NANOS};
use crate::relations::{self, Relations};
use crate::{geo, shape, weights};

/// What a field of numbers can hold.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Num {
    Byte,
    Short,
    Int,
    Long,
    Unsigned,
    Half,
    Float,
    Double,
    /// Stored as a whole number, after multiplying with this.
    Scaled(f64),
}

impl Num {
    fn of(ty: &str, def: &Map<String, Value>) -> Option<Num> {
        Some(match ty {
            "byte" => Num::Byte,
            "short" => Num::Short,
            "integer" | "token_count" | "integer_range" => Num::Int,
            "long" | "long_range" => Num::Long,
            "unsigned_long" => Num::Unsigned,
            "half_float" => Num::Half,
            "float" | "float_range" => Num::Float,
            "double" | "double_range" => Num::Double,
            "scaled_float" => Num::Scaled(factor(def)?),
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Num::Byte => "byte",
            Num::Short => "short",
            Num::Int => "integer",
            Num::Long => "long",
            Num::Unsigned => "unsigned_long",
            Num::Half => "half_float",
            Num::Float => "float",
            Num::Double => "double",
            Num::Scaled(_) => "scaled_float",
        }
    }

    pub fn is_whole(self) -> bool {
        matches!(self, Num::Byte | Num::Short | Num::Int | Num::Long | Num::Unsigned)
    }

    /// The least and the greatest whole number.
    fn ends(self) -> (i128, i128) {
        match self {
            Num::Byte => (i8::MIN.into(), i8::MAX.into()),
            Num::Short => (i16::MIN.into(), i16::MAX.into()),
            Num::Int => (i32::MIN.into(), i32::MAX.into()),
            Num::Unsigned => (0, u64::MAX.into()),
            _ => (i64::MIN.into(), i64::MAX.into()),
        }
    }

    /// The closest number that the field can hold. It may be an infinite one.
    pub fn round(self, v: f64) -> f64 {
        match self {
            Num::Half => half(v as f32),
            Num::Float => f64::from(v as f32),
            // With the inverse, because that is how Elasticsearch gets to its last digit.
            Num::Scaled(f) => (v * f + 0.5).floor().clamp(i64::MIN as f64, i64::MAX as f64) * (1.0 / f),
            _ => v,
        }
    }

    /// A number of a document. `None` for an empty text, which is as good as no value.
    fn read(self, v: &Value, coerce: bool) -> Result<Option<OwnedValue>, String> {
        // Most are just that, which would come out below as well.
        if let Value::Number(n) = v {
            let within = |i: &i64| (self.ends().0..=self.ends().1).contains(&i128::from(*i));
            match n.as_i64().filter(within) {
                Some(i) if self.is_whole() => return Ok(Some(OwnedValue::I64(i))),
                _ if self == Num::Double => return Ok(n.as_f64().map(OwnedValue::F64)),
                _ => {}
            }
        }
        let text = match v {
            Value::Number(n) => n.to_string(),
            Value::String(s) if !coerce && self != Num::Unsigned => {
                return Err(format!("a number of type [{}] was given as the text [{s}]", self.name()))
            }
            Value::String(s) if s.is_empty() => return Ok(None),
            Value::String(s) => s.clone(),
            v => return Err(format!("[{v}] is not a number")),
        };
        let bad = || format!("For input string: \"{text}\"");
        if !self.is_whole() {
            let f = java_double(&text).ok_or_else(bad)?;
            let near = self.round(f);
            if !near.is_finite() || !f.is_finite() {
                return Err(format!("[{}] supports only finite values, but got [{text}]", self.name()));
            }
            return Ok(Some(OwnedValue::F64(near)));
        }
        let (min, max) = self.ends();
        let (whole, exact) = self.whole(&text)?;
        if !exact && (!coerce || self == Num::Unsigned) {
            return Err(format!("Value [{text}] has a decimal part"));
        }
        if whole < min || whole > max {
            return Err(self.far(&text));
        }
        Ok(Some(match i64::try_from(whole) {
            Ok(i) => OwnedValue::I64(i),
            Err(_) => OwnedValue::U64(whole as u64),
        }))
    }
}

/// An end of a range, and whether it belongs to it.
pub type Edge = Option<(OwnedValue, bool)>;

/// Numbers in requests.
impl Num {
    fn far(self, s: &str) -> String {
        format!("Value [{s}] is out of range for [{}]", self.name())
    }

    /// The whole part of a number, and whether there is nothing else. It may be out of range.
    fn whole(self, s: &str) -> Result<(i128, bool), String> {
        let bad = || match s {
            "" => "empty String".to_string(),
            s => format!("For input string: \"{s}\""),
        };
        match self {
            Num::Long | Num::Unsigned => decimal(s).ok_or_else(bad),
            _ => {
                let f = java_double(s).filter(|f| !f.is_nan()).ok_or_else(bad)?;
                Ok((f as i128, f.fract() == 0.0))
            }
        }
    }

    /// As it is stored after multiplying, without what multiplying makes inexact.
    fn times(v: f64, factor: f64) -> f64 {
        let x = v * factor;
        if (x - x.round()).abs() <= x.abs() * 1e-15 {
            x.round()
        } else {
            x
        }
    }

    /// What a query looks for, as it is in the column. `None` if that is in no document.
    pub fn same(self, s: &str) -> Result<Option<OwnedValue>, String> {
        let real = java_double(s);
        if real.is_some_and(|f| !f.is_finite()) {
            return Ok(None);
        }
        if !self.is_whole() {
            let f = real.ok_or_else(|| format!("For input string: \"{s}\""))?;
            return Ok(Some(self.round(f)).filter(|f| f.is_finite()).map(OwnedValue::F64));
        }
        let (min, max) = self.ends();
        let (n, exact) = self.whole(s)?;
        Ok(Some(n).filter(|n| exact && (min..=max).contains(n)).map(|n| self.own(n)))
    }

    fn own(self, n: i128) -> OwnedValue {
        match self {
            // All of one type, as those of a range have to be.
            Num::Unsigned => OwnedValue::U64(n as u64),
            _ => OwnedValue::I64(n as i64),
        }
    }

    /// Where a range begins, or where it ends if `upper`: a number that the field can hold where
    /// possible. `None` if none is in the range.
    pub fn edge(self, s: &str, incl: bool, upper: bool) -> Result<Edge, String> {
        if !self.is_whole() {
            let f = java_double(s).filter(|f| !f.is_nan());
            let f = f.ok_or_else(|| format!("For input string: \"{s}\""))?;
            return Ok(Some(match self {
                // Not to the closest half, which may be on the other side of it.
                Num::Half | Num::Float => (OwnedValue::F64(f64::from(f as f32)), incl),
                Num::Scaled(k) => {
                    let x = Num::times(f, k);
                    let x = match (incl, upper) {
                        (true, _) => x,
                        (_, true) => x.next_down(),
                        (_, false) => x.next_up(),
                    };
                    let x = if upper { x.floor() } else { x.ceil() };
                    (OwnedValue::F64(x.clamp(i64::MIN as f64, i64::MAX as f64) * (1.0 / k)), true)
                }
                _ => (OwnedValue::F64(f), incl),
            }));
        }
        let (n, exact) = self.whole(s)?;
        let (min, max) = self.ends();
        // Elasticsearch reads the small ones like an `integer` here.
        let (least, most) = if let Num::Byte | Num::Short = self { Num::Int.ends() } else { (min, max) };
        if self != Num::Unsigned && !(least..=most).contains(&n) {
            return Err(self.far(s));
        }
        let minus = s.trim_start().starts_with('-');
        let n = match (exact, upper) {
            (true, _) if incl => n,
            (true, true) => n.saturating_sub(1),
            (true, false) => n.saturating_add(1),
            (false, true) => n - i128::from(minus),
            (false, false) => n + i128::from(!minus),
        };
        Ok(match upper {
            true if n < min => None,
            false if n > max => None,
            _ => Some((self.own(n.clamp(min, max)), true)),
        })
    }

    /// The same for a field that holds ranges, which has no place for decimals of whole numbers.
    pub fn part(self, s: &str) -> Result<f64, String> {
        if !self.is_whole() {
            let f = java_double(s).filter(|f| f.is_finite());
            return f.map(|f| self.round(f)).ok_or_else(|| format!("For input string: \"{s}\""));
        }
        let (min, max) = self.ends();
        match self.whole(s)? {
            (_, false) => Err(format!("Value [{s}] has a decimal part")),
            (n, _) if n < min || n > max => Err(self.far(s)),
            (n, _) => Ok(n as f64),
        }
    }
}

/// What a date in a request is read with.
#[derive(Clone, Copy)]
pub struct Moment<'a> {
    pub now: i64,
    /// What it leaves out is the last there is.
    pub up: bool,
    pub zone: Zone,
    /// Of the request, in place of that of the field.
    pub format: Option<&'a DateFormat>,
    /// In no other way than Elasticsearch does.
    pub exactly: bool,
    /// Whether also numbers since 1970 are times of the zone, which they are in queries.
    pub counted: bool,
}

/// The closest number with 11 bits.
fn half(v: f32) -> f64 {
    let a = f64::from(v).abs();
    // What is above the greatest one is infinite. The smallest ones are all 2^-24 apart.
    let step = if a < 2f64.powi(-14) { 2f64.powi(-24) } else { 2f64.powi(a.log2().floor() as i32 - 10) };
    let near = (a / step).round_ties_even() * step;
    let near = if near > 65_504.0 { f64::INFINITY } else { near };
    near.copysign(f64::from(v))
}

/// A number as Java reads it: with spaces around it, and maybe a letter for its type.
pub fn java_double(s: &str) -> Option<f64> {
    let s = s.trim_matches(|c: char| c <= ' ');
    if let "NaN" | "+NaN" | "-NaN" = s {
        return Some(f64::NAN);
    }
    if let Some(rest) = s.strip_suffix("Infinity") {
        return match rest {
            "" | "+" => Some(f64::INFINITY),
            "-" => Some(f64::NEG_INFINITY),
            _ => None,
        };
    }
    let s = s.strip_suffix(['d', 'D', 'f', 'F']).unwrap_or(s);
    // Rust knows a few more names for what is not finite.
    s.bytes().all(|b| b.is_ascii_digit() || b"+-.eE".contains(&b)).then(|| s.parse().ok())?
}

/// The whole part of a decimal number, and whether there is nothing else.
fn decimal(s: &str) -> Option<(i128, bool)> {
    let (minus, t) = match s.strip_prefix(['+', '-']) {
        Some(t) => (s.starts_with('-'), t),
        None => (false, s),
    };
    let (t, e) = match t.split_once(['e', 'E']) {
        Some((t, e)) => (t, e.parse::<i32>().ok()?),
        None => (t, 0),
    };
    let (whole, part) = t.split_once('.').unwrap_or((t, ""));
    let mut all: Vec<u8> = whole.bytes().chain(part.bytes()).collect();
    if all.is_empty() || !all.iter().all(u8::is_ascii_digit) {
        return None;
    }
    // Where the point is after moving it. Numbers of more digits than any type has are out of range.
    let at = whole.len() as i64 + i64::from(e);
    let first = all.iter().position(|b| *b != b'0').unwrap_or(all.len());
    if first == all.len() {
        return Some((0, true));
    }
    if at - first as i64 > 30 {
        return Some((if minus { i128::MIN } else { i128::MAX }, true));
    }
    let exact = all.iter().skip(at.max(0) as usize).all(|b| *b == b'0');
    all.resize(at.max(0) as usize, b'0');
    let n = all.iter().fold(0i128, |n, b| n * 10 + i128::from(b - b'0'));
    Some((if minus { -n } else { n }, exact))
}

fn factor(def: &Map<String, Value>) -> Option<f64> {
    let v = def.get("scaling_factor")?;
    let f = v.as_f64().or_else(|| v.as_str()?.parse().ok())?;
    (f.is_finite() && f > 0.0).then_some(f)
}

/// How often a word has to be in a segment to count as a value. Up to 1 it is a share of the documents that
/// have the field.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Often {
    min: f64,
    max: f64,
    /// Smaller segments are left alone.
    least: u64,
}

impl Often {
    /// All words.
    pub const ANY: Often = Often { min: 0.0, max: f64::INFINITY, least: 0 };

    fn new(def: &Map<String, Value>) -> Often {
        let f = def.get("fielddata_frequency_filter");
        let n =
            |k: &str| f.and_then(|f| f.get(k)).and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok()));
        Often {
            min: n("min").unwrap_or(0.0),
            max: n("max").unwrap_or(f64::INFINITY),
            least: n("min_segment_size").unwrap_or(0.0) as u64,
        }
    }

    /// The least and the greatest number of documents for a word, if so many have the field.
    pub fn range(&self, docs: u64) -> (u64, u64) {
        if docs < self.least {
            return (0, u64::MAX);
        }
        let of = |n: f64| if n > 1.0 { n as u64 } else { (docs as f64 * n) as u64 };
        (of(self.min), of(self.max))
    }
}

/// What the parameters of a field come down to.
#[derive(Clone, Debug)]
pub struct Rules {
    /// `None` in indices of older versions, where fields took every number.
    pub num: Option<Num>,
    pub coerce: Option<bool>,
    pub ignore_malformed: Option<bool>,
    /// Stands for `null`.
    pub null: Option<Value>,
    /// How dates are written. `None` for the usual ways.
    pub date: Option<Arc<DateFormat>>,
    /// Numbers are seconds. Only in indices of older versions, where `format` meant nothing else.
    pub seconds: bool,
    pub nanos: bool,
    /// Whether it can be searched.
    pub index: bool,
    /// Whether it can be sorted and aggregated on.
    pub columns: bool,
    pub store: bool,
    /// Whether the words of a text can be sorted and aggregated on, and which of them.
    pub fielddata: Option<Often>,
    /// Only in indices of older versions, where a normalizer was nothing else.
    pub lowercase: bool,
    pub normalizer: Option<Arc<Normalizer>>,
    /// What texts go through, if that is not what is usual in the index.
    pub words: Option<Arc<TextField>>,
    /// A `match` looks for each of its words, instead of for all of it.
    pub split: bool,
    /// The number of words is what counts.
    pub count: bool,
    /// Together with that, places for words count that are not there.
    pub places: bool,
    /// Whether documents with a greater weight count more, and not less.
    pub positive: bool,
    pub ignore_z: bool,
    pub ignore_above: usize,
    pub depth: usize,
    /// What a `completion` field does with its values.
    pub complete: Option<Arc<Complete>>,
    /// The outlines of shapes go clockwise.
    pub clockwise: bool,
}

static PLAIN: LazyLock<Rules> = LazyLock::new(|| Rules {
    num: None,
    coerce: None,
    ignore_malformed: None,
    null: None,
    date: None,
    seconds: false,
    nanos: false,
    index: true,
    columns: true,
    store: false,
    fielddata: None,
    lowercase: false,
    normalizer: None,
    words: None,
    split: false,
    count: false,
    places: true,
    positive: true,
    ignore_z: true,
    ignore_above: 8191,
    depth: 20,
    complete: None,
    clockwise: false,
});

impl Rules {
    /// How shapes are read.
    pub fn shapes(&self) -> shape::Reader {
        shape::Reader { coerce: self.coerce == Some(true), ignore_z: self.ignore_z, left: self.clockwise }
    }

    pub fn long() -> &'static Rules {
        static LONG: LazyLock<Rules> = LazyLock::new(|| Rules { num: Some(Num::Long), ..PLAIN.clone() });
        &LONG
    }

    pub fn double() -> &'static Rules {
        static DOUBLE: LazyLock<Rules> = LazyLock::new(|| Rules { num: Some(Num::Double), ..PLAIN.clone() });
        &DOUBLE
    }

    /// Those of a field that has none of its own.
    pub fn plain() -> &'static Rules {
        &PLAIN
    }

    /// The rules of an index of 0.8 or older, which knew few parameters.
    pub fn old(def: &Map<String, Value>) -> Option<Rules> {
        let text = |k: &str| def.get(k).and_then(Value::as_str).unwrap_or_default();
        let seconds = text("format").contains("epoch_second") && !text("format").contains("epoch_millis");
        let lowercase = text("normalizer").contains("lowercase");
        (seconds || lowercase).then(|| Rules { seconds, lowercase, ..PLAIN.clone() })
    }

    /// Parameters that make no sense are left out. `check` says what is wrong with them.
    pub fn new(def: &Map<String, Value>) -> Rules {
        let ty = def.get("type").and_then(Value::as_str).unwrap_or("object");
        let flag = |k: &str| def.get(k).and_then(is_true);
        let text = |k: &str| def.get(k).and_then(Value::as_str);
        let size = |k: &str| def.get(k).and_then(whole).and_then(|n| usize::try_from(n).ok());
        let mut r = Rules {
            num: Num::of(ty, def),
            coerce: flag("coerce"),
            ignore_malformed: flag("ignore_malformed"),
            null: None,
            date: text("format").and_then(|f| DateFormat::parse(f).ok()).map(|f| {
                let names = text("locale").filter(|_| f.has_names()).and_then(Names::find);
                Arc::new(names.map_or(f.clone(), |n| f.speaking(n)))
            }),
            seconds: false,
            nanos: ty == "date_nanos",
            index: flag("index") != Some(false),
            columns: flag("doc_values") != Some(false),
            store: flag("store") == Some(true),
            fielddata: (ty == "text" && flag("fielddata") == Some(true)).then(|| Often::new(def)),
            lowercase: text("normalizer").is_some_and(|n| n.contains("lowercase")),
            normalizer: None,
            words: None,
            complete: None,
            clockwise: def.get("orientation").is_some_and(|o| shape::clockwise(o) == Ok(true)),
            split: flag("split_queries_on_whitespace") == Some(true),
            count: ty == "token_count",
            places: flag("enable_position_increments") != Some(false),
            positive: flag("positive_score_impact") != Some(false),
            ignore_z: flag("ignore_z_value") != Some(false),
            // Others have it in their type.
            ignore_above: size("ignore_above").filter(|_| ty == "flattened").unwrap_or(8191),
            depth: size("depth_limit").unwrap_or(20),
        };
        if ty == "binary" {
            r.columns = flag("doc_values") == Some(true);
        }
        r.null = def.get("null_value").filter(|v| !v.is_null() && r.reads_null(ty, v).is_ok()).cloned();
        r
    }

    /// Whether keywords are changed before they are indexed.
    pub fn is_normalized(&self) -> bool {
        self.lowercase || self.normalizer.is_some()
    }

    /// How a keyword is kept, and looked up.
    pub fn keyword(&self, s: String) -> String {
        match &self.normalizer {
            Some(n) => n.apply(&s),
            None if self.lowercase => s.to_lowercase(),
            None => s,
        }
    }

    /// Whether a value can be the `null_value`.
    fn reads_null(&self, ty: &str, v: &Value) -> Result<(), String> {
        match (ty, self.num) {
            (_, Some(n)) => {
                let v = match v {
                    Value::String(s) if s.is_empty() => return Err("For input string: \"\"".into()),
                    v => v,
                };
                if let (true, Some(f)) = (n.is_whole(), v.as_f64().filter(|f| f.fract() != 0.0)) {
                    return Err(format!("Value [{f}] has a decimal part"));
                }
                n.read(v, true).map(|_| ())
            }
            ("date" | "date_nanos", _) => self.date(v, true).map(|_| ()).ok_or_else(|| self.no_date(v)),
            ("boolean", _) => boolean(v).map(|_| ()).ok_or_else(|| {
                format!("Failed to parse value [{}] as only [true] or [false] are allowed.", text(v))
            }),
            ("ip", _) => ip(v).map(|_| ()),
            ("geo_point", _) => match geo::points(v) {
                Some(l) if l.len() == 1 => Ok(()),
                _ => Err(format!("[{}] is not a point", text(v))),
            },
            ("rank_feature", _) => weights::null_value(v).map(|_| ()),
            _ => Ok(()),
        }
    }

    /// The same in an index with analyzers of its own.
    pub fn analyzed(def: &Map<String, Value>, analysis: &Analysis) -> Rules {
        let mut r = Rules::new(def);
        let has = |k: &str| def.get(k).and_then(Value::as_str);
        r.lowercase = false;
        r.normalizer = has("normalizer").and_then(|n| analysis.normalizer(n));
        const SAY: [&str; 9] = [
            "analyzer",
            "search_analyzer",
            "search_quote_analyzer",
            "position_increment_gap",
            "norms",
            "index_options",
            "index_phrases",
            "index_prefixes",
            "similarity",
        ];
        let words = match has("type") {
            Some("text" | "keyword") => SAY.iter().any(|k| def.contains_key(*k)),
            Some("match_only_text" | "search_as_you_type" | "token_count") => true,
            _ => false,
        };
        r.words = words.then(|| Arc::new(analysis.field(def)));
        if has("type") == Some("completion") {
            r.words = Some(Arc::new(Complete::field(analysis)));
            r.complete = Some(Arc::new(Complete::new(def, analysis)));
        }
        r
    }

    pub fn is_plain(&self) -> bool {
        self.normalizer.is_none()
            && self.words.is_none()
            && self.fielddata.is_none()
            && self.num.is_none_or(|n| matches!(n, Num::Long | Num::Double))
            && {
                let r = &*PLAIN;
                (self.coerce, self.ignore_malformed, self.null.is_none(), self.date.is_none())
                    == (None, None, true, true)
                    && (self.seconds, self.nanos, self.index, self.columns, self.store)
                        == (r.seconds, r.nanos, r.index, r.columns, r.store)
                    && (self.lowercase, self.split, self.count, self.positive)
                        == (r.lowercase, r.split, r.count, r.positive)
                    && (self.ignore_z, self.ignore_above, self.depth) == (r.ignore_z, r.ignore_above, r.depth)
                    && self.clockwise == r.clockwise
            }
    }

    /// A number of a document, or why it is none.
    pub fn number(&self, v: &Value, coerce: bool) -> Result<Option<OwnedValue>, String> {
        match self.num {
            Some(n) => n.read(v, self.coerce.unwrap_or(coerce)),
            None => {
                let n: Option<Number> = match v {
                    Value::Number(n) => Some(n.clone()),
                    Value::String(s) => s.trim().parse().ok(),
                    _ => None,
                };
                let n = n.ok_or_else(|| format!("For input string: \"{}\"", text(v)))?;
                Ok(Some(match (n.as_i64(), n.as_u64()) {
                    (Some(i), _) => OwnedValue::I64(i),
                    (_, Some(u)) => OwnedValue::U64(u),
                    _ => OwnedValue::F64(n.as_f64().unwrap_or(0.0)),
                }))
            }
        }
    }

    /// A number of a document that is only shown, which one in a text is too, whatever `coerce`
    /// says.
    pub fn shown_number(&self, v: &Value, coerce: bool) -> Result<Option<OwnedValue>, String> {
        let Some(n) = self.num else { return self.number(v, true) };
        let coerce = self.coerce.unwrap_or(coerce);
        match v.as_str() {
            Some(s) if !coerce && n.is_whole() && !s.is_empty() && !n.whole(s)?.1 => {
                Err(format!("Value [{s}] has a decimal part"))
            }
            Some(_) => n.read(v, true),
            None => n.read(v, coerce),
        }
    }

    /// The same for one that is part of a value.
    pub fn plain_number(&self, v: &Value) -> Value {
        match self.shown_number(v, true) {
            Ok(Some(OwnedValue::I64(i))) => json!(i),
            Ok(Some(OwnedValue::U64(u))) => json!(u),
            Ok(Some(OwnedValue::F64(f))) if self.num == Some(Num::Float) => {
                json!(short(f))
            }
            Ok(Some(OwnedValue::F64(f))) => json!(f),
            _ => v.clone(),
        }
    }

    /// The time of a date in a document. If not `exactly` in one of the formats, some more that
    /// can only mean one thing is read as well.
    pub fn date(&self, v: &Value, exactly: bool) -> Option<Fine> {
        let t = self.any_date(v, exactly)?;
        if self.nanos {
            t.check().ok()
        } else {
            Some(t.ms.into())
        }
    }

    fn any_date(&self, v: &Value, exactly: bool) -> Option<Fine> {
        let s = match v {
            Value::String(s) => Cow::Borrowed(s.as_str()),
            Value::Number(n) => Cow::Owned(n.to_string()),
            _ => return None,
        };
        let f = self.format();
        if exactly {
            f.exactly(&s, false, Zone::UTC)
        } else {
            f.read(&s, false, Zone::UTC)
        }
    }

    /// The time that a date in a request means, down to the millisecond.
    pub fn time(&self, v: &Value, at: &Moment<'_>) -> Result<i64, String> {
        self.asked(v, at).map(|t| t.ms)
    }

    /// The same as exactly as the field has it.
    pub fn fine_time(&self, v: &Value, at: &Moment<'_>) -> Result<Fine, String> {
        let t = self.asked(v, at)?;
        if self.nanos {
            t.check()
        } else {
            Ok(t.ms.into())
        }
    }

    /// The same as exactly as it was written.
    pub fn asked(&self, v: &Value, at: &Moment<'_>) -> Result<Fine, String> {
        let f = at.format.unwrap_or_else(|| self.format());
        let t = match v {
            // Not a year, whatever the format of the field says.
            Value::Number(n) if at.format.is_none() => {
                let there = |ms| if at.counted { at.zone.moment(ms, None) } else { ms };
                n.as_i64().map(|ms| Fine { ms: there(ms), rest: if at.up { Fine::LAST } else { 0 } })
            }
            Value::String(_) | Value::Number(_) if at.counted => {
                f.asked(&text(v), at.now, at.up, at.zone, at.exactly)
            }
            Value::String(_) | Value::Number(_) if at.exactly => {
                f.exactly_at(&text(v), at.now, at.up, at.zone)
            }
            Value::String(_) | Value::Number(_) => f.math(&text(v), at.now, at.up, at.zone),
            _ => None,
        };
        t.ok_or_else(|| format!("failed to parse date field [{}] with format [{}]", text(v), f.pattern()))
    }

    /// Why a value is not a date of this field.
    pub fn no_date(&self, v: &Value) -> String {
        match self.any_date(v, false).filter(|_| self.nanos).map(Fine::check) {
            Some(Err(m)) => m,
            _ => {
                format!("failed to parse date field [{}] with format [{}]", text(v), self.format().pattern())
            }
        }
    }

    pub fn format(&self) -> &DateFormat {
        match &self.date {
            Some(f) => f,
            None if self.nanos => &USUAL_NANOS,
            None => &USUAL,
        }
    }
}

/// A number of single precision with the digits that this has, as Elasticsearch writes them.
pub fn short(f: f64) -> f64 {
    (f as f32).to_string().parse().unwrap_or(f)
}

pub fn score(s: f32) -> f64 {
    short(s.into())
}

/// The same for whoever reads it, also if it became too much for a number.
pub fn score_of(s: f32) -> Value {
    match s {
        f32::INFINITY => json!("Infinity"),
        f32::NEG_INFINITY => json!("-Infinity"),
        s => json!(score(s)),
    }
}

pub fn text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        v => v.to_string(),
    }
}

pub fn boolean(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::String(s) if s == "true" => Some(true),
        Value::String(s) if s == "false" || s.is_empty() => Some(false),
        _ => None,
    }
}

/// An address of version 4 is the same if it is written as one of version 6.
pub fn ip(v: &Value) -> Result<std::net::IpAddr, String> {
    // The name of a network interface says nothing about the address.
    let bare = |s: &'_ str| s.split_once('%').filter(|p| p.0.contains(':')).map_or(s.len(), |p| p.0.len());
    let ip = v.as_str().and_then(|s| s[..bare(s)].parse::<std::net::IpAddr>().ok());
    ip.map(|ip| ip.to_canonical()).ok_or_else(|| format!("'{}' is not an IP string literal.", text(v)))
}

/// `true` and `false`, which may be texts.
pub fn is_true(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

pub fn whole(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str()?.parse().ok())
}

const ALL: [&str; 4] = ["copy_to", "fields", "meta", "synthetic_source_keep"];
const STORED: [&str; 3] = ["index", "doc_values", "store"];
const SERIES: [&str; 2] = ["time_series_dimension", "time_series_metric"];
const SCRIPT: [&str; 2] = ["script", "on_script_error"];

/// The parameters of a type besides those that all have. `None` for types that are not known here.
fn known(ty: &str) -> Option<Vec<&'static [&'static str]>> {
    Some(match ty {
        "keyword" => vec![
            &STORED,
            &SCRIPT,
            &["null_value", "ignore_above", "normalizer", "norms", "index_options", "similarity"],
            &["eager_global_ordinals", "split_queries_on_whitespace", "time_series_dimension"],
        ],
        "text" => vec![
            &["index", "store", "norms", "index_options", "similarity", "analyzer", "search_analyzer"],
            &["search_quote_analyzer", "position_increment_gap", "term_vector", "fielddata"],
            &["fielddata_frequency_filter", "eager_global_ordinals", "index_phrases", "index_prefixes"],
        ],
        "search_as_you_type" => vec![
            &["index", "store", "norms", "index_options", "similarity", "analyzer", "search_analyzer"],
            // Elasticsearch shows it, although it does not mention it anywhere.
            &["search_quote_analyzer", "term_vector", "max_shingle_size", "doc_values"],
        ],
        "match_only_text" | "version" => vec![],
        "wildcard" => vec![&["null_value", "ignore_above"]],
        "constant_keyword" => vec![&["value"]],
        "long" | "double" => vec![&STORED, &SCRIPT, &SERIES, &["null_value", "ignore_malformed", "coerce"]],
        "integer" | "short" | "byte" | "float" | "half_float" => {
            vec![&STORED, &SERIES, &["null_value", "ignore_malformed", "coerce", "on_script_error"]]
        }
        "unsigned_long" => vec![&STORED, &SERIES, &["null_value", "ignore_malformed"]],
        "scaled_float" => vec![
            &STORED,
            &["null_value", "ignore_malformed", "coerce", "scaling_factor", "time_series_metric"],
        ],
        "boolean" | "ip" => {
            vec![&STORED, &SCRIPT, &["null_value", "ignore_malformed", "time_series_dimension"]]
        }
        "date" | "date_nanos" => {
            vec![&STORED, &SCRIPT, &["null_value", "ignore_malformed", "format", "locale"]]
        }
        "geo_point" => {
            vec![&STORED, &SCRIPT, &SERIES, &["null_value", "ignore_malformed", "ignore_z_value"]]
        }
        "geo_shape" => {
            vec![&STORED, &["ignore_malformed", "ignore_z_value", "coerce", "orientation"]]
        }
        "flattened" => vec![
            &["index", "doc_values", "null_value", "ignore_above", "index_options", "similarity"],
            &[
                "eager_global_ordinals",
                "split_queries_on_whitespace",
                "depth_limit",
                "time_series_dimensions",
            ],
        ],
        "binary" => vec![&["doc_values", "store"]],
        "date_range" => vec![&STORED, &["coerce", "format", "locale"]],
        "integer_range" | "long_range" | "float_range" | "double_range" | "ip_range" => {
            vec![&STORED, &["coerce"]]
        }
        "token_count" => vec![&STORED, &["null_value", "analyzer", "enable_position_increments"]],
        "completion" => vec![&complete::PARAMETERS],
        "rank_feature" => vec![&["positive_score_impact", "null_value"]],
        "rank_features" => vec![&["positive_score_impact"]],
        "sparse_vector" | "percolator" => vec![],
        "join" => vec![&["relations", "eager_global_ordinals"]],
        _ => return None,
    })
}

/// Whether fields of a type can have a parameter.
pub fn takes(ty: &str, name: &str) -> bool {
    known(ty).is_some_and(|l| l.iter().any(|l| l.contains(&name)))
}

/// What a parameter may be, if that is one of a few texts.
fn choices(ty: &str, name: &str) -> Option<&'static [&'static str]> {
    Some(match (name, ty) {
        ("index_options", "text" | "search_as_you_type") => &["docs", "freqs", "positions", "offsets"],
        ("index_options", _) => &["docs", "freqs"],
        ("on_script_error", _) => &["fail", "continue"],
        ("term_vector", _) => &[
            "no",
            "yes",
            "with_positions",
            "with_offsets",
            "with_positions_offsets",
            "with_positions_payloads",
            "with_positions_offsets_payloads",
        ],
        ("time_series_metric", "geo_point") => &["position"],
        ("time_series_metric", _) => &["gauge", "counter"],
        ("synthetic_source_keep", _) => &["none", "arrays", "all"],
        _ => return None,
    })
}

/// Whether the definition of a field is one that Elasticsearch would take.
pub fn check(path: &str, def: &Map<String, Value>) -> Result<()> {
    let ty = def.get("type").and_then(Value::as_str).unwrap_or_default();
    let Some(own) = known(ty) else { return Ok(()) };
    if ty == "geo_shape" {
        const OLD: [&str; 6] =
            ["distance_error_pct", "points_only", "precision", "strategy", "tree", "tree_levels"];
        let l: Vec<&str> = OLD.into_iter().filter(|k| def.contains_key(*k)).collect();
        if !l.is_empty() {
            let l = l.join(", ");
            bail!("using deprecated parameters [{l}] in mapper [{path}] of type [geo_shape] is no longer allowed");
        }
    }
    for (k, v) in def.iter().filter(|(k, _)| *k != "type") {
        let k = k.as_str();
        if ty == "percolator" {
            bail!("Mapping definition for [{path}] has unsupported parameters:  [{k} : {}]", text(v));
        }
        if ty == "flattened" && matches!(k, "fields" | "copy_to") {
            bail!("flattened field [{path}] does not support [{k}]");
        }
        if !ALL.contains(&k) && !own.iter().any(|l| l.contains(&k)) {
            bail!("unknown parameter [{k}] on mapper [{path}] of type [{ty}]");
        }
        if v.is_null() && k != "null_value" {
            bail!("[{k}] on mapper [{path}] of type [{ty}] must not have a [null] value");
        }
        if let Some(l) = choices(ty, k) {
            if !v.as_str().is_some_and(|s| l.contains(&s)) {
                let l = l.join(", ");
                bail!("Unknown value [{}] for field [{k}] - accepted values are [{l}]", text(v));
            }
        }
        match k {
            "index"
            | "doc_values"
            | "store"
            | "norms"
            | "coerce"
            | "ignore_malformed"
            | "ignore_z_value"
            | "fielddata"
            | "eager_global_ordinals"
            | "index_phrases"
            | "split_queries_on_whitespace"
            | "enable_position_increments"
            | "preserve_separators"
            | "preserve_position_increments"
            | "positive_score_impact"
            | "time_series_dimension" => {
                if is_true(v).is_none() {
                    bail!("Failed to parse value [{}] as only [true] or [false] are allowed.", text(v));
                }
            }
            "ignore_above" | "position_increment_gap" | "depth_limit" => match whole(v) {
                Some(n) if n >= 0 => {}
                Some(n) => bail!("[{k}] must be positive, got [{n}]"),
                None => bail!("Failed to parse value [{}] for [{k}] on field [{path}]", text(v)),
            },
            "max_shingle_size" => {
                if !whole(v).is_some_and(|n| (2..=4).contains(&n)) {
                    bail!("[max_shingle_size] must be at least [2] and at most [4], got [{}]", text(v));
                }
            }
            "scaling_factor" if factor(def).is_none() => {
                bail!("[scaling_factor] must be a positive number, got [{}]", text(v))
            }
            "normalizer" | "analyzer" | "search_analyzer" | "search_quote_analyzer" | "similarity" => {
                if !v.is_string() {
                    bail!("[{k}] of field [{path}] has to be a name");
                }
            }
            "format" => {
                if let Err(m) = DateFormat::parse(&text(v)) {
                    bail!("Error parsing [format] on field [{path}]: {m}");
                }
            }
            "locale" => locale(&text(v), def)?,
            "copy_to" => {
                let ok = match v {
                    Value::String(_) => true,
                    Value::Array(a) => a.iter().all(Value::is_string),
                    _ => false,
                };
                if !ok {
                    bail!("[copy_to] of field [{path}] has to be the names of fields");
                }
            }
            "fields" => {
                let Some(l) = v.as_object() else { bail!("[fields] of [{path}] has to be an object") };
                for (name, d) in l {
                    let Some(d) = d.as_object() else {
                        bail!("Expected map for sub-field [{name}] of [{path}]")
                    };
                    let sub = format!("{path}.{name}");
                    match d.get("type").and_then(Value::as_str) {
                        None => bail!("No type specified for field [{sub}]"),
                        Some(t @ ("object" | "nested" | "alias")) => {
                            bail!("Type [{t}] cannot be used in multi field")
                        }
                        Some(t @ ("rank_features" | "sparse_vector")) => {
                            bail!("Field [{name}] of type [{t}] can't be used in multifields")
                        }
                        _ if d.contains_key("copy_to") => {
                            bail!("[copy_to] may not be used to copy from a multi-field: [{sub}]")
                        }
                        _ => check(&sub, d)?,
                    }
                }
            }
            "meta" => meta(path, v)?,
            "orientation" => {
                shape::clockwise(v).map_err(|m| anyhow::anyhow!(m))?;
            }
            _ => {}
        }
    }
    if ty == "scaled_float" && factor(def).is_none() {
        bail!("Field [scaling_factor] is required");
    }
    if ty == "completion" {
        complete::check(def)?;
    }
    if ty == "join" {
        Relations::read(path, def)?;
    }
    if ty == "token_count" && !def.contains_key("analyzer") {
        bail!("Analyzer must be set for field [{path}] but wasn't.");
    }
    if let Some(v) = def.get("null_value").filter(|v| !v.is_null()) {
        if let Err(m) = Rules::new(def).reads_null(ty, v) {
            bail!("Error parsing [null_value] on field [{path}]: {m}");
        }
    }
    Ok(())
}

/// Writes the parameters of a field the way Elasticsearch shows them.
pub fn tidy(ty: &str, def: &mut Map<String, Value>) {
    let num = def.contains_key("null_value").then(|| Rules::new(def).num).flatten();
    match ty {
        "search_as_you_type" => {
            def.entry("doc_values").or_insert(json!(false));
            def.entry("max_shingle_size").or_insert(json!(3));
        }
        "binary" if def.get("doc_values").and_then(is_true) == Some(false) => {
            def.shift_remove("doc_values");
        }
        "completion" => complete::tidy(def),
        "geo_shape" => {
            if let Some(left) = def.get("orientation").and_then(|o| shape::clockwise(o).ok()) {
                def.insert("orientation".into(), json!(if left { "LEFT" } else { "RIGHT" }));
            }
            if def.get("doc_values").and_then(is_true) == Some(true) {
                def.shift_remove("doc_values");
            }
        }
        "join" => relations::tidy(def),
        "rank_feature" | "rank_features"
            if def.get("positive_score_impact").and_then(is_true) == Some(true) =>
        {
            def.shift_remove("positive_score_impact");
        }
        _ => {}
    }
    for (k, v) in def.iter_mut() {
        match k.as_str() {
            "index"
            | "doc_values"
            | "store"
            | "norms"
            | "coerce"
            | "ignore_malformed"
            | "ignore_z_value"
            | "fielddata"
            | "eager_global_ordinals"
            | "index_phrases"
            | "split_queries_on_whitespace"
            | "enable_position_increments"
            | "positive_score_impact"
            | "time_series_dimension" => {
                if let Some(b) = is_true(v) {
                    *v = json!(b);
                }
            }
            "ignore_above" | "position_increment_gap" | "depth_limit" | "max_shingle_size" => {
                if let Some(n) = whole(v) {
                    *v = json!(n);
                }
            }
            "index_prefixes" => {
                if let Some(o) = v.as_object_mut() {
                    o.entry("min_chars").or_insert(json!(2));
                    o.entry("max_chars").or_insert(json!(5));
                }
            }
            "value" if ty == "constant_keyword" && !v.is_null() => *v = json!(text(v)),
            "null_value" if !v.is_null() => match ty {
                "keyword" | "wildcard" | "flattened" | "date" | "date_nanos" | "ip" => *v = json!(text(v)),
                "boolean" => {
                    if let Some(b) = boolean(v) {
                        *v = json!(b);
                    }
                }
                "geo_point" => {
                    if let Some([(lat, lon)]) = geo::points(v).as_deref() {
                        *v = json!({"lat": lat, "lon": lon});
                    }
                }
                "unsigned_long" => *v = json!(text(v)),
                "rank_feature" => {
                    if let Ok(w) = weights::null_value(v) {
                        *v = json!(short(w.into()));
                    }
                }
                _ => match num {
                    Some(n) if n.is_whole() => {
                        if let Ok(Some(OwnedValue::I64(i))) = n.read(v, true) {
                            *v = json!(i);
                        }
                    }
                    Some(_) => {
                        if let Some(f) = text(v).trim().parse::<f64>().ok().filter(|f| f.is_finite()) {
                            *v = json!(f);
                        }
                    }
                    None => {}
                },
            },
            _ => {}
        }
    }
}

/// Parameters that can change while there are documents. Others would make what is in the index
/// mean something else.
const CHANGES: [&str; 20] = [
    "ignore_malformed",
    "coerce",
    "ignore_above",
    "copy_to",
    "fields",
    "meta",
    "search_analyzer",
    "search_quote_analyzer",
    "eager_global_ordinals",
    "split_queries_on_whitespace",
    "fielddata",
    "fielddata_frequency_filter",
    "depth_limit",
    "value",
    "norms",
    "ignore_z_value",
    "synthetic_source_keep",
    "max_input_length",
    // What may change in there is looked at elsewhere.
    "relations",
    "type",
];

/// Whether a field may get a new definition, which keeps the sub-fields of the one before.
pub fn change(path: &str, was: &Map<String, Value>, now: &mut Map<String, Value>) -> Result<()> {
    let default = |k: &str| match k {
        "index" | "positive_score_impact" => json!(true),
        "doc_values" => {
            json!(was.get("type").is_none_or(|t| t != "binary" && t != "search_as_you_type"))
        }
        "store" | "index_phrases" | "time_series_dimension" => json!(false),
        "enable_position_increments" => json!(true),
        "locale" => json!("en"),
        "similarity" => json!("BM25"),
        "term_vector" => json!("no"),
        "analyzer" => json!("default"),
        "max_shingle_size" => json!(3),
        "position_increment_gap" => json!(100),
        "on_script_error" => json!("fail"),
        "index_options" => match was.get("type").and_then(Value::as_str) {
            Some("text" | "search_as_you_type") => json!("positions"),
            _ => json!("docs"),
        },
        _ => Value::Null,
    };
    let said = |d: &Map<String, Value>, k: &str| d.get(k).cloned().unwrap_or_else(|| default(k));
    for k in was.keys().chain(now.keys()).filter(|k| !CHANGES.contains(&k.as_str())) {
        let (a, b) = (said(was, k), said(now, k));
        if text(&a) != text(&b) {
            bail!(
                "Mapper for [{path}] conflicts with existing mapper: Cannot update parameter [{k}] from [{}] to [{}]",
                text(&a),
                text(&b)
            );
        }
    }
    if let Some(Value::Object(old)) = was.get("fields") {
        let new = now.entry("fields").or_insert_with(|| json!({}));
        for (name, d) in old {
            if let Some(o) = new.as_object_mut().filter(|o| !o.contains_key(name)) {
                o.insert(name.clone(), d.clone());
            }
        }
    }
    Ok(())
}

fn meta(path: &str, v: &Value) -> Result<()> {
    let Some(o) = v.as_object() else {
        bail!("[meta] must be an object, got [{}] for field [{path}]", text(v))
    };
    if o.len() > 5 {
        bail!("[meta] can't have more than 5 entries, but got {} on field [{path}]", o.len());
    }
    for (k, v) in o {
        let Some(s) = v.as_str() else {
            bail!("[meta] values can only be strings, but got [{v}] for field [{path}]")
        };
        if k.chars().count() > 20 {
            bail!("[meta] keys can't be longer than 20 chars, but got [{k}] for field [{path}]");
        }
        if s.chars().count() > 50 {
            bail!("[meta] values can't be longer than 50 chars, but got [{s}] for field [{path}]");
        }
    }
    Ok(())
}

/// The codes of ISO 639-1, and the older ones that Java still knows.
const LANGUAGES: &str = "aa ab ae af ak am an ar as av ay az ba be bg bh bi bm bn bo br bs ca ce ch co cr cs cu cv cy da de dv dz ee el en eo es et eu fa ff fi fj fo fr fy ga gd gl gn gu gv ha he hi ho hr ht hu hy hz ia id ie ig ii ik in io is it iu iw ja ji jv ka kg ki kj kk kl km kn ko kr ks ku kv kw ky la lb lg li ln lo lt lu lv mg mh mi mk ml mn mr ms mt my na nb nd ne ng nl nn no nr nv ny oc oj om or os pa pi pl ps pt qu rm rn ro ru rw sa sc sd se sg si sk sl sm sn so sq sr ss st su sv sw ta te tg th ti tk tl tn to tr ts tt tw ty ug uk ur uz ve vi vo wa wo xh yi yo za zh zu";

/// Languages matter only where a format has names of days and months.
fn locale(l: &str, def: &Map<String, Value>) -> Result<()> {
    let mut parts = l.split(['_', '-']);
    let language = parts.next().unwrap_or_default();
    let letters = |s: &str, n: std::ops::RangeInclusive<usize>| {
        n.contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric())
    };
    let known = language.len() != 2 || LANGUAGES.split(' ').any(|k| k == language);
    if !l.is_empty()
        && language != "ROOT"
        && (!known || !letters(language, 2..=3) || !parts.all(|p| letters(p, 2..=8)))
    {
        bail!("Unknown language: {language}");
    }
    let format = def.get("format").and_then(Value::as_str).and_then(|f| DateFormat::parse(f).ok());
    let names = format.is_some_and(|f| f.has_names());
    let known = match crate::entry::level() < 5 {
        true => language == "en",
        false => Names::find(language).is_some(),
    };
    if names && !known && !matches!(language, "" | "ROOT") {
        bail!(
            "[locale] [{l}] is not supported with this [format]: its names of days and months are not known"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn read(ty: &str, v: Value) -> Option<OwnedValue> {
        let def = json!({"type": ty, "scaling_factor": 10});
        Rules::new(def.as_object().unwrap()).number(&v, true).ok().flatten()
    }

    #[test]
    fn numbers() {
        assert_eq!(read("integer", json!(1.9)), Some(OwnedValue::I64(1)));
        assert_eq!(read("integer", json!(" 3 ")), Some(OwnedValue::I64(3)));
        assert_eq!(read("integer", json!("NaN")), None);
        assert_eq!(read("long", json!(" 3")), None);
        assert_eq!(read("long", json!("9223372036854775807.5")), Some(OwnedValue::I64(i64::MAX)));
        assert_eq!(read("long", json!("-1.5e1")), Some(OwnedValue::I64(-15)));
        assert_eq!(read("long", json!(1e20)), None);
        assert_eq!(read("long", json!("1e-3")), Some(OwnedValue::I64(0)));
        assert_eq!(read("long", json!("1e999999999")), None);
        assert_eq!(read("long", json!("0e999999999")), Some(OwnedValue::I64(0)));
        assert_eq!(read("byte", json!(128)), None);
        assert_eq!(read("byte", json!(-128)), Some(OwnedValue::I64(-128)));
        assert_eq!(read("unsigned_long", json!(u64::MAX)), Some(OwnedValue::U64(u64::MAX)));
        assert_eq!(read("unsigned_long", json!(-1)), None);
        assert_eq!(read("half_float", json!(0.1)), Some(OwnedValue::F64(0.0999755859375)));
        assert_eq!(read("half_float", json!(65519)), Some(OwnedValue::F64(65504.0)));
        assert_eq!(read("half_float", json!(65520)), None);
        assert_eq!(read("half_float", json!(5.960464477539063e-8)), Some(OwnedValue::F64(2f64.powi(-24))));
        assert_eq!(read("float", json!("0.1")), Some(OwnedValue::F64(0.10000000149011612)));
        assert_eq!(read("float", json!(1e40)), None);
        assert_eq!(read("double", json!("inf")), None);
        assert_eq!(read("double", json!("1d")), Some(OwnedValue::F64(1.0)));
        assert_eq!(read("scaled_float", json!(1.26)), Some(OwnedValue::F64(1.3)));
    }

    #[test]
    fn checks() {
        let bad = |d: Value| check("f", d.as_object().unwrap()).unwrap_err().to_string();
        let ok = |d: Value| check("f", d.as_object().unwrap()).unwrap();
        assert!(bad(json!({"type": "long", "nope": 1})).contains("unknown parameter [nope]"));
        assert!(bad(json!({"type": "long", "null_value": 1.5})).contains("decimal part"));
        assert!(bad(json!({"type": "date", "format": "dd/MM/yyyy", "null_value": "2020-01-01"}))
            .contains("failed to parse date field"));
        assert!(bad(json!({"type": "text", "fields": {"a": {"type": "long", "x": 1}}})).contains("[f.a]"));
        assert!(bad(json!({"type": "date", "format": "d MMM", "locale": "wa"})).contains("not known"));
        ok(json!({"type": "date", "format": "d MMMM yyyy", "locale": "de"}));
        let def = json!({"type": "date", "format": "d MMMM yyyy", "locale": "de-AT"});
        let r = Rules::new(def.as_object().unwrap());
        assert_eq!(r.date(&json!("3 Mai 2024"), true), Some(1714694400000.into()));
        assert_eq!(r.date(&json!("3 May 2024"), true), None);
        ok(json!({"type": "date", "format": "dd/MM/yyyy", "locale": "de_DE", "null_value": "01/01/2020"}));
        ok(json!({"type": "keyword", "ignore_above": "5", "index": "false", "meta": {"unit": "ms"}}));
        // Types that others know, and this does not.
        ok(json!({"type": "histogram", "x": 1}));
    }
}
