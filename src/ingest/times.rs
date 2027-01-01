//! Processors for dates. After the module `ingest-common` of Elasticsearch 7.10 (Apache License 2.0, see NOTICE).

use serde_json::Value;

use super::doc::{Doc, Field, Path};
use super::fail::Fail;
use super::opts::Opts;
use super::run::{Does, Flow};
use crate::dates::{Fine, Zone, NANOS};
use crate::fields::java_double;
use crate::formats::{DateFormat, Names};
use crate::mustache::{java, Template};

type Made = Result<Does, Fail>;

/// How a date may be written.
enum Way {
    Iso(DateFormat),
    Seconds,
    Millis,
    Tai,
    Pattern(DateFormat),
}

impl Way {
    fn new(s: &str) -> Result<Way, Fail> {
        Ok(match s {
            "ISO8601" => Way::Iso(DateFormat::parse("iso8601").map_err(Fail::arg)?),
            "UNIX" => Way::Seconds,
            "UNIX_MS" => Way::Millis,
            "TAI64N" => Way::Tai,
            s => Way::Pattern(DateFormat::parse(s).map_err(Fail::arg)?),
        })
    }

    fn read(&self, s: &str, zone: Zone, names: Names) -> Option<Fine> {
        match self {
            Way::Iso(f) => f.exactly(s, false, zone),
            Way::Seconds => java_double(s).filter(|f| f.is_finite()).map(|f| ((f * 1000.0) as i64).into()),
            Way::Millis => s.parse::<i64>().ok().map(Fine::from),
            Way::Tai => {
                let s = s.strip_prefix('@').unwrap_or(s);
                let part = |a, b| i64::from_str_radix(s.get(a..b)?, 16).ok();
                let n = part(16, 24)?;
                Some(Fine { ms: part(1, 16)? * 1000 - 10_000 + n / NANOS, rest: (n % NANOS) as u32 })
            }
            // The current year, if there is none.
            Way::Pattern(f) => f.in_words(s, zone, names),
        }
    }
}

/// What can be a template, and is mostly the same for all documents.
enum Either<T> {
    Fixed(T),
    Made(Template),
}

impl<T: Copy> Either<T> {
    fn new(o: &Opts, s: &str, read: fn(&str) -> Result<T, Fail>) -> Result<Either<T>, Fail> {
        let t = o.template(s)?;
        match t.fixed() {
            Some(s) => read(s).map(Either::Fixed),
            None => Ok(Either::Made(t)),
        }
    }

    fn get(&self, d: &Doc, read: fn(&str) -> Result<T, Fail>) -> Result<T, Fail> {
        match self {
            Either::Fixed(v) => Ok(*v),
            Either::Made(t) => read(&d.render(t)?),
        }
    }
}

fn zone(s: &str) -> Result<Zone, Fail> {
    Zone::parse(s).ok_or_else(|| {
        let known = s.starts_with(|c: char| c.is_ascii_alphabetic());
        let why = if known {
            format!("Unknown time-zone ID: {s}")
        } else {
            format!("Invalid ID for region-based ZoneId, invalid format: {s}")
        };
        Fail::new(if known { "zone_rules_exception" } else { "date_time_exception" }, why)
    })
}

fn names(s: &str) -> Result<Names, Fail> {
    Ok(Names::find(s).unwrap_or(Names::none()))
}

fn read(ways: &[Way], v: &Value, zone: Zone, names: Names) -> Result<Fine, Fail> {
    let s = java(v);
    let t = if v.is_null() { None } else { ways.iter().find_map(|w| w.read(&s, zone, names)) };
    t.ok_or_else(|| Fail::arg(format!("unable to parse date [{s}]")))
}

pub fn date(o: &mut Opts) -> Made {
    let field = o.field("field")?;
    let target = Field::fixed(&o.text("target_field")?.unwrap_or_else(|| "@timestamp".into()));
    let zone_of = o.text("timezone")?.unwrap_or_else(|| "UTC".into());
    let zone_of = Either::new(o, &zone_of, zone)?;
    let words = o.text("locale")?.unwrap_or_else(|| "en".into());
    let words = Either::new(o, &words, names)?;
    let formats = o.needed_list("formats")?;
    let mut ways = formats.iter().map(|f| Way::new(&java(f))).collect::<Vec<_>>();
    if !o.strict && ways.iter().any(Result::is_ok) {
        // The others never fitted.
        ways.retain(Result::is_ok);
    }
    let ways = ways.into_iter().collect::<Result<Vec<_>, _>>()?;
    let out = match o.text("output_format")? {
        None => None,
        Some(s) => Some(DateFormat::parse(&s).map_err(|e| {
            o.wrong("output_format", format!("invalid output format [{s}]"))
                .by("illegal_argument_exception", e)
        })?),
    };
    Ok(Box::new(move |d, _| {
        let p = field.at(d)?;
        let v = d.get(&p)?;
        let (zone, words) = (zone_of.get(d, zone)?, words.get(d, names)?);
        let t = read(&ways, &v, zone, words)?;
        let s = match &out {
            None => crate::formats::iso_in(t.ms, zone),
            // Elasticsearch writes without the names of any language.
            Some(f) => f.write_with(t, zone, Names::none()),
        };
        drop(v);
        let to = target.at(d)?;
        d.set(&to, s.into())?;
        Ok(Flow::Go)
    }))
}

pub fn index_name(o: &mut Opts) -> Made {
    let words = match o.text("locale")? {
        Some(s) => names(&s)?,
        None => names("en")?,
    };
    let zone_text = o.text("timezone")?;
    let zone_of = zone_text.as_deref().map_or(Ok(Zone::UTC), zone)?;
    let formats = match o.list("date_formats")? {
        None => vec![Value::from("yyyy-MM-dd'T'HH:mm:ss.SSSXX")],
        Some(l) => l,
    };
    let ways = formats.iter().map(|f| Way::new(&java(f))).collect::<Result<Vec<_>, _>>()?;
    let field = o.field("field")?;
    let before = o.text("index_name_prefix")?.unwrap_or_default();
    let before = o.template(&before)?;
    let round = o.need("date_rounding")?;
    let round = o.template(&round)?;
    let form = o.text("index_name_format")?.unwrap_or_else(|| "yyyy-MM-dd".into());
    let form = o.template(&form)?;
    let zone_name = zone_text.unwrap_or_else(|| "UTC".into());
    let known = form.fixed().and_then(|s| DateFormat::parse(s).ok());
    Ok(Box::new(move |d, _| {
        let t = read(&ways, &*d.get(&*field.at(d)?)?, zone_of, words)?;
        let (before, form, round) = (d.render(&before)?, d.render(&form)?, d.render(&round)?);
        let day = match &known {
            Some(f) => f.write_with(t, zone_of, Names::none()),
            None => DateFormat::parse(&form).map_err(Fail::arg)?.write_with(t, zone_of, Names::none()),
        };
        let name = format!("<{before}{{{day}||/{round}{{{form}|{zone_name}}}}}>");
        d.set(&Path::new("_index")?, name.into())?;
        Ok(Flow::Go)
    }))
}
