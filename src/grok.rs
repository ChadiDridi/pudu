//! Grok: named, composable regular expressions.

use std::collections::HashMap;
use std::sync::OnceLock;

use anyhow::{bail, Result};
use serde_json::Value;

/// The patterns that come with Logstash and Elasticsearch, with the names of fields from before the Elastic
/// Common Schema and with those of it.
const LEGACY: &str = include_str!("../assets/patterns/legacy.txt");
const ECS: &str = include_str!("../assets/patterns/ecs-v1.txt");

/// Which patterns there are.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Library {
    /// Only those of versions before 0.14.
    Old,
    /// For Logstash filters, which had numbers for the status and the size in access logs here from the start.
    Logstash,
    /// For ingest pipelines.
    Legacy,
    Ecs,
}

fn lines(s: &str) -> impl Iterator<Item = (&str, &str)> {
    s.lines().filter(|l| !l.starts_with('#')).filter_map(|l| l.split_once(' '))
}

impl Library {
    pub fn all(self) -> HashMap<&'static str, &'static str> {
        match self {
            Library::Old => lines(PATTERNS).collect(),
            Library::Logstash => lines(LEGACY).chain(lines(PATTERNS)).collect(),
            Library::Legacy => lines(LEGACY).collect(),
            Library::Ecs => lines(ECS).collect(),
        }
    }

    fn ingest(self) -> bool {
        matches!(self, Library::Legacy | Library::Ecs)
    }
}

/// A pattern of the libraries without what only a slow engine knows, such as looking back. It matches at least
/// where the real one does, and prefers the same. If the match that it finds has what was left out, then it is
/// that of the real one as well.
struct Loose {
    name: &'static str,
    pattern: &'static str,
    /// What must not be before and after it.
    before: &'static str,
    after: &'static str,
    more: More,
}

#[derive(Clone, Copy, PartialEq)]
enum More {
    No,
    /// A number is as long as it can be.
    Number,
    /// There are limits for the length, which short ones do not reach.
    Short,
}

const DIGITS: &str = "0123456789";
const HEX: &str = "0123456789abcdefABCDEF";
#[rustfmt::skip]
const LOOSE: [Loose; 9] = [
    Loose { name: "BASE10NUM", pattern: r"[+-]?(?:[0-9]+(?:\.[0-9]+)?|\.[0-9]+)", before: "0123456789.+-", after: "", more: More::Number },
    Loose { name: "BASE16NUM", pattern: r"[+-]?(?:0x)?[0-9A-Fa-f]+", before: HEX, after: "", more: More::No },
    Loose { name: "BASE16FLOAT", pattern: r"\b[+-]?(?:0x)?(?:[0-9A-Fa-f]+(?:\.[0-9A-Fa-f]*)?|\.[0-9A-Fa-f]+)\b", before: "0123456789abcdefABCDEF.", after: "", more: More::No },
    Loose { name: "IPV4", pattern: r"(?:(?:[0-1]?[0-9]{1,2}|2[0-4][0-9]|25[0-5])[.]){3}(?:[0-1]?[0-9]{1,2}|2[0-4][0-9]|25[0-5])", before: DIGITS, after: DIGITS, more: More::No },
    Loose { name: "TIME", pattern: "%{HOUR}:%{MINUTE}(?::%{SECOND})", before: "", after: DIGITS, more: More::No },
    Loose { name: "QUOTEDSTRING", pattern: r#""(?:\\.|[^\\"])+"|""|'(?:\\.|[^\\'])+'|''|`(?:\\.|[^\\`])+`|``"#, before: "\\", after: "", more: More::No },
    Loose { name: "WINPATH", pattern: r"(?:[A-Za-z]+:|\\)(?:\\[^\\?*]*)+", before: "", after: "", more: More::No },
    Loose { name: "YEAR", pattern: "(?:[0-9][0-9]){1,2}", before: "", after: "", more: More::No },
    Loose { name: "EMAILLOCALPART", pattern: r"[a-zA-Z0-9!#$%&'*+\-/=?^_`{|}~]+(?:\.[a-zA-Z0-9!#$%&'*+\-/=?^_`{|}~]+)*", before: "", after: "", more: More::Short },
];

impl Loose {
    fn fits(&self, text: &str, from: usize, to: usize) -> bool {
        let (found, rest) = (&text[from..to], &text[to..]);
        !text[..from].chars().next_back().is_some_and(|c| self.before.contains(c))
            && !rest.chars().next().is_some_and(|c| self.after.contains(c))
            && match self.more {
                More::No => true,
                More::Short => found.len() < 60,
                More::Number => {
                    let digit = |s: &str| s.starts_with(|c: char| c.is_ascii_digit());
                    !digit(rest) && (found.contains('.') || !rest.strip_prefix('.').is_some_and(digit))
                }
            }
    }
}

/// `NAME regex` per line. Written for the `regex` crate, which runs in linear time: no
/// look-around. `\b` is ASCII-only for speed.
const PATTERNS: &str = r#"
USERNAME [a-zA-Z0-9._-]+
USER %{USERNAME}
EMAILLOCALPART [a-zA-Z0-9!#$%&'*+/=?^_`{|}~.-]+
EMAILADDRESS %{EMAILLOCALPART}@%{HOSTNAME}
INT [+-]?[0-9]+
BASE10NUM [+-]?(?:[0-9]+(?:\.[0-9]+)?|\.[0-9]+)
NUMBER %{BASE10NUM}
BASE16NUM [+-]?(?:0x)?[0-9A-Fa-f]+
BASE16FLOAT (?-u:\b)[+-]?(?:0x)?(?:[0-9A-Fa-f]+(?:\.[0-9A-Fa-f]*)?|\.[0-9A-Fa-f]+)(?-u:\b)
POSINT (?-u:\b)[1-9][0-9]*(?-u:\b)
NONNEGINT (?-u:\b)[0-9]+(?-u:\b)
WORD (?-u:\b)[0-9A-Za-z_]+(?-u:\b)
NOTSPACE \S+
SPACE \s*
DATA .*?
GREEDYDATA .*
QUOTEDSTRING "(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'|`(?:[^`\\]|\\.)*`
QS %{QUOTEDSTRING}
UUID [A-Fa-f0-9]{8}-(?:[A-Fa-f0-9]{4}-){3}[A-Fa-f0-9]{12}
URN urn:[0-9A-Za-z][0-9A-Za-z-]{0,31}:(?:%[0-9a-fA-F]{2}|[0-9A-Za-z()+,.:=@;$_!*'/?#-])+
CISCOMAC (?:[A-Fa-f0-9]{4}\.){2}[A-Fa-f0-9]{4}
WINDOWSMAC (?:[A-Fa-f0-9]{2}-){5}[A-Fa-f0-9]{2}
COMMONMAC (?:[A-Fa-f0-9]{2}:){5}[A-Fa-f0-9]{2}
MAC %{CISCOMAC}|%{WINDOWSMAC}|%{COMMONMAC}
IPV4OCTET (?:25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9]?[0-9])
IPV4 (?-u:\b)(?:%{IPV4OCTET}\.){3}%{IPV4OCTET}(?-u:\b)
H16 [0-9A-Fa-f]{1,4}
IPV6 (?:(?:%{H16}:){6}%{IPV4}|::(?:[fF]{4}(?::0{1,4})?:)?%{IPV4}|(?:%{H16}:){7}%{H16}|(?:%{H16}:){1,6}:%{H16}|(?:%{H16}:){1,5}(?::%{H16}){1,2}|(?:%{H16}:){1,4}(?::%{H16}){1,3}|(?:%{H16}:){1,3}(?::%{H16}){1,4}|(?:%{H16}:){1,2}(?::%{H16}){1,5}|%{H16}:(?::%{H16}){1,6}|:(?::%{H16}){1,7}|(?:%{H16}:){1,7}:|::)(?:%[0-9A-Za-z]+)?
IP (?:%{IPV6}|%{IPV4})
HOSTNAME (?-u:\b)[0-9A-Za-z][0-9A-Za-z_-]{0,62}(?:\.[0-9A-Za-z][0-9A-Za-z_-]{0,62})*\.?
HOST %{HOSTNAME}
IPORHOST (?:%{IP}|%{HOSTNAME})
HOSTPORT %{IPORHOST}:%{POSINT}
UNIXPATH (?:/[\w_%!$@:.,+~-]*)+
WINPATH (?:[A-Za-z]+:|\\)(?:\\[^\\?*]*)+
PATH (?:%{UNIXPATH}|%{WINPATH})
TTY /dev/(?:pts|tty(?:[pq])?)(?:\w+)?/?(?:[0-9]+)?
URIPROTO [A-Za-z][A-Za-z0-9+.-]+
URIHOST %{IPORHOST}(?::%{POSINT})?
URIPATH (?:/[A-Za-z0-9$.+!*'(){},~:;=@#%&_-]*)+
URIQUERY [A-Za-z0-9$.+!*'|(){},~@#%&/=:;_?\[\]<>-]*
URIPARAM \?%{URIQUERY}
URIPATHPARAM %{URIPATH}(?:%{URIPARAM})?
URI %{URIPROTO}://(?:%{USER}(?::[^@]*)?@)?(?:%{URIHOST})?(?:%{URIPATHPARAM})?
MONTH (?-u:\b)(?:[Jj]an(?:uary)?|[Ff]eb(?:ruary)?|[Mm]ar(?:ch)?|[Aa]pr(?:il)?|[Mm]ay|[Jj]un(?:e)?|[Jj]ul(?:y)?|[Aa]ug(?:ust)?|[Ss]ep(?:tember)?|[Oo]ct(?:ober)?|[Nn]ov(?:ember)?|[Dd]ec(?:ember)?)(?-u:\b)
MONTHNUM (?:1[0-2]|0?[1-9])
MONTHNUM2 (?:0[1-9]|1[0-2])
MONTHDAY (?:0[1-9]|[12][0-9]|3[01]|[1-9])
DAY (?:Mon(?:day)?|Tue(?:sday)?|Wed(?:nesday)?|Thu(?:rsday)?|Fri(?:day)?|Sat(?:urday)?|Sun(?:day)?)
YEAR (?:[0-9][0-9]){1,2}
HOUR (?:2[0123]|[01]?[0-9])
MINUTE [0-5][0-9]
SECOND (?:[0-5]?[0-9]|60)(?:[:.,][0-9]+)?
TIME %{HOUR}:%{MINUTE}(?::%{SECOND})
DATE_US %{MONTHNUM}[/-]%{MONTHDAY}[/-]%{YEAR}
DATE_EU %{MONTHDAY}[./-]%{MONTHNUM}[./-]%{YEAR}
DATE (?:%{DATE_US}|%{DATE_EU})
DATESTAMP %{DATE}[- ]%{TIME}
TZ (?:[APMCE][SD]T|UTC|GMT)
ISO8601_TIMEZONE (?:Z|[+-]%{HOUR}(?::?%{MINUTE}))
ISO8601_SECOND %{SECOND}
TIMESTAMP_ISO8601 %{YEAR}-%{MONTHNUM}-%{MONTHDAY}[T ]%{HOUR}:?%{MINUTE}(?::?%{SECOND})?%{ISO8601_TIMEZONE}?
DATESTAMP_RFC822 %{DAY} %{MONTH} %{MONTHDAY} %{YEAR} %{TIME} %{TZ}
DATESTAMP_RFC2822 %{DAY}, %{MONTHDAY} %{MONTH} %{YEAR} %{TIME} %{ISO8601_TIMEZONE}
DATESTAMP_OTHER %{DAY} %{MONTH} %{MONTHDAY} %{TIME} %{TZ} %{YEAR}
DATESTAMP_EVENTLOG %{YEAR}%{MONTHNUM2}%{MONTHDAY}%{HOUR}%{MINUTE}%{SECOND}
SYSLOGTIMESTAMP %{MONTH} +%{MONTHDAY} %{TIME}
PROG [\x21-\x5a\x5c\x5e-\x7e]+
SYSLOGPROG %{PROG:program}(?:\[%{POSINT:pid}\])?
SYSLOGHOST %{IPORHOST}
SYSLOGFACILITY <%{NONNEGINT:facility}.%{NONNEGINT:priority}>
HTTPDATE %{MONTHDAY}/%{MONTH}/%{YEAR}:%{TIME} %{INT}
SYSLOGBASE %{SYSLOGTIMESTAMP:timestamp} (?:%{SYSLOGFACILITY} )?%{SYSLOGHOST:logsource} %{SYSLOGPROG}:
SYSLOGLINE %{SYSLOGBASE} %{GREEDYDATA:message}
HTTPDUSER (?:%{EMAILADDRESS}|%{USER})
COMMONAPACHELOG %{IPORHOST:clientip} %{HTTPDUSER:ident} %{HTTPDUSER:auth} \[%{HTTPDATE:timestamp}\] "(?:%{WORD:verb} %{NOTSPACE:request}(?: HTTP/%{NUMBER:httpversion})?|%{DATA:rawrequest})" (?:-|%{NUMBER:response:int}) (?:-|%{NUMBER:bytes:int})
COMBINEDAPACHELOG %{COMMONAPACHELOG} %{QS:referrer} %{QS:agent}
HTTPD_COMMONLOG %{COMMONAPACHELOG}
HTTPD_COMBINEDLOG %{COMBINEDAPACHELOG}
HTTPDERROR_DATE %{DAY} %{MONTH} %{MONTHDAY} %{TIME} %{YEAR}
HTTPD_ERRORLOG \[%{HTTPDERROR_DATE:timestamp}\] \[(?:%{WORD:module})?:%{LOGLEVEL:loglevel}\] \[pid %{POSINT:pid}(?::tid %{NUMBER:tid})?\](?: \[client %{IPORHOST:clientip}(?::%{POSINT:clientport})?\])? %{GREEDYDATA:message}
LOGLEVEL (?:[Aa]lert|ALERT|[Tt]race|TRACE|[Dd]ebug|DEBUG|[Nn]otice|NOTICE|[Ii]nfo(?:rmation)?|INFO(?:RMATION)?|[Ww]arn(?:ing)?|WARN(?:ING)?|[Ee]rr(?:or)?|ERR(?:OR)?|[Cc]rit(?:ical)?|CRIT(?:ICAL)?|[Ff]atal|FATAL|[Ss]evere|SEVERE|EMERG(?:ENCY)?|[Ee]merg(?:ency)?)
JAVACLASS (?:[a-zA-Z$_][a-zA-Z$_0-9]*\.)*[a-zA-Z$_][a-zA-Z$_0-9]*
JAVAFILE [a-zA-Z$_0-9. -]+
JAVAMETHOD (?:<(?:cl)?init>|[a-zA-Z$_][a-zA-Z$_0-9]*)
JAVASTACKTRACEPART %{SPACE}at %{JAVACLASS:class}\.%{JAVAMETHOD:method}\(%{JAVAFILE:file}(?::%{INT:line})?\)
REDISTIMESTAMP %{MONTHDAY} %{MONTH} %{TIME}
"#;

/// Where the number of the pattern that matched goes.
pub const TRACE: &str = "_ingest._grok_match_index";

enum Engine {
    Fast(regex::Regex),
    /// For user patterns with look-around or backreferences.
    Fancy(Box<fancy_regex::Regex>),
}

/// What a captured text is made into.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cast {
    Str,
    Int,
    Long,
    Float,
    Double,
    Bool,
}

pub struct Grok {
    engine: Engine,
    /// Capture group number, field name and type.
    groups: Vec<(usize, String, Cast)>,
    /// The groups of loose patterns, and the pattern as it really is.
    loose: Vec<(usize, &'static Loose)>,
    exact: OnceLock<Option<Box<Grok>>>,
    source: Option<Box<Source>>,
}

/// What a pattern was made of.
#[derive(Clone)]
struct Source {
    pattern: String,
    custom: HashMap<String, String>,
    library: Library,
}

struct Expand<'a> {
    defs: HashMap<&'a str, &'a str>,
    fields: Vec<(String, Cast)>,
    named_only: bool,
    /// The patterns this one is within.
    within: Vec<String>,
    library: Library,
    /// Those patterns that may be used in their loose form, and where they were.
    may: Vec<&'static Loose>,
    loose: Vec<&'static Loose>,
}

/// What stands for a kind of letters in the regular expressions of Ruby: only ASCII. The second is for within
/// brackets.
fn kind(c: char) -> Option<(&'static str, &'static str)> {
    Some(match c {
        'w' => ("[0-9A-Za-z_]", "0-9A-Za-z_"),
        'W' => ("[^0-9A-Za-z_]", "[^0-9A-Za-z_]"),
        'd' => ("[0-9]", "0-9"),
        'D' => ("[^0-9]", "[^0-9]"),
        's' => (r"[ \t-\r]", r" \t-\r"),
        'S' => (r"[^ \t-\r]", r"[^ \t-\r]"),
        'h' => ("[0-9A-Fa-f]", "0-9A-Fa-f"),
        'H' => ("[^0-9A-Fa-f]", "[^0-9A-Fa-f]"),
        '<' => ("<", "<"),
        '>' => (">", ">"),
        _ => return None,
    })
}

/// Whether one of these groups can be there several times.
fn repeats(re: &str) -> bool {
    use regex_syntax::hir::{Hir, HirKind};
    fn any(h: &Hir, within: bool) -> bool {
        match h.kind() {
            HirKind::Capture(c) => {
                within && c.name.as_ref().is_some_and(|n| n.starts_with('c')) || any(&c.sub, within)
            }
            HirKind::Repetition(r) => any(&r.sub, within || r.max.is_none_or(|n| n > 1)),
            HirKind::Concat(l) | HirKind::Alternation(l) => l.iter().any(|h| any(h, within)),
            _ => false,
        }
    }
    regex_syntax::parse(re).map_or(true, |h| any(&h, false))
}

impl Expand<'_> {
    fn expand(&mut self, p: &str, depth: usize, out: &mut String) -> Result<()> {
        if depth > 30 || out.len() > 1 << 20 {
            bail!("grok pattern is recursive or too large");
        }
        let ingest = self.library.ingest();
        let mut rest = p;
        // How deep in brackets it is.
        let mut depth_of = 0;
        while !rest.is_empty() {
            if let Some(body) = rest.strip_prefix("%{") {
                let end = body.find('}');
                // Without a name after the colon it is just a text.
                if ingest && end.is_some_and(|n| body[..n].ends_with(':')) {
                    out.push_str(r"%\{");
                    rest = body;
                    continue;
                }
                if let Some(end) = end {
                    let mut parts = body[..end].splitn(3, ':');
                    let name = parts.next().unwrap_or("");
                    let field = parts.next();
                    let cast = match parts.next() {
                        None | Some("string") => Cast::Str,
                        Some("int") => Cast::Int,
                        Some("long") => Cast::Long,
                        Some("float") => Cast::Float,
                        Some("double") => Cast::Double,
                        Some("boolean") if ingest => Cast::Bool,
                        Some(_) if ingest => Cast::Str,
                        Some(t) => bail!("unknown type '{t}' in %{{{}}}", &body[..end]),
                    };
                    let Some(def) = self.defs.get(name).copied() else {
                        if ingest {
                            bail!("Unable to find pattern [{name}] in Grok's pattern dictionary");
                        }
                        bail!("pattern %{{{}}} not defined", &body[..end]);
                    };
                    if ingest && self.within.iter().any(|w| w == name) {
                        bail!("circular reference in pattern [{}]", self.within.join("] back to pattern ["));
                    }
                    match field.or((!self.named_only).then_some(name)) {
                        Some(f) => self.open(f, cast, out),
                        None => out.push_str("(?:"),
                    }
                    self.within.push(name.into());
                    match self.may.iter().find(|l| l.name == name).copied() {
                        Some(l) => {
                            out.push_str(&format!("(?P<c{}>", self.loose.len()));
                            self.loose.push(l);
                            self.expand(l.pattern, depth + 1, out)?;
                            out.push(')');
                        }
                        None => self.expand(def, depth + 1, out)?,
                    }
                    self.within.pop();
                    out.push(')');
                    rest = &body[end + 1..];
                    continue;
                }
            }
            if let Some(b) = rest.strip_prefix("(?<").filter(|b| !b.starts_with(['=', '!'])) {
                if let Some(end) = b.find('>') {
                    self.open(&b[..end], Cast::Str, out);
                    rest = &b[end + 1..];
                    continue;
                }
            }
            let old = self.library == Library::Old;
            // In Ruby, `m` makes the dot stand for line breaks as well.
            if let Some(b) = rest.strip_prefix("(?").filter(|_| !old && depth_of == 0) {
                let n = b.find(|c| !matches!(c, 'i' | 'm' | 'x' | '-')).unwrap_or(0);
                if n > 0 && b[n..].starts_with([':', ')']) {
                    out.push_str("(?");
                    out.push_str(&b[..n].replace('m', "s"));
                    rest = &b[n..];
                }
            }
            // `[:alpha:]` within brackets.
            if let Some(n) = rest.strip_prefix("[:").and_then(|b| b.find(":]")).filter(|_| depth_of > 0) {
                out.push_str(&rest[..n + 4]);
                rest = &rest[n + 4..];
                continue;
            }
            let mut it = rest.chars();
            let c = it.next().unwrap();
            out.push(c);
            match c {
                '[' => {
                    depth_of += 1;
                    // Right at the beginning, the other one is only a letter.
                    let b = it.as_str();
                    let n = usize::from(b.starts_with('^'));
                    out.push_str(&b[..n]);
                    if b[n..].starts_with(']') {
                        out.push_str(r"\]");
                        it = b[n + 1..].chars();
                    } else {
                        it = b[n..].chars();
                    }
                }
                ']' if depth_of > 0 => depth_of -= 1,
                '\\' => match it.next() {
                    // Oniguruma: \Z is the end of the text.
                    Some('Z') => {
                        out.pop();
                        out.push_str(if old { "$" } else { r"(?-m:$)" });
                    }
                    Some(c) => match kind(c).filter(|_| !old || c == 'h') {
                        Some((one, within)) => {
                            out.pop();
                            out.push_str(if depth_of > 0 && !old { within } else { one });
                        }
                        None => out.push(c),
                    },
                    None => {}
                },
                _ => {}
            }
            rest = it.as_str();
        }
        Ok(())
    }

    fn open(&mut self, field: &str, cast: Cast, out: &mut String) {
        out.push_str(&format!("(?P<g{}>", self.fields.len()));
        self.fields.push((field.to_string(), cast));
    }
}

impl Grok {
    pub fn new(pattern: &str, custom: &HashMap<String, String>, named_only: bool) -> Result<Grok> {
        Self::with(pattern, custom, named_only, Library::Logstash)
    }

    /// Fails for what versions before 0.14 did not know either.
    pub fn old(pattern: &str, custom: &HashMap<String, String>) -> Result<()> {
        Self::with(pattern, custom, true, Library::Old).map(|_| ())
    }

    /// The first of several patterns that matches, for an ingest pipeline. With `trace` it also says which
    /// one it was.
    pub fn ingest(
        patterns: &[String],
        custom: &HashMap<String, String>,
        trace: bool,
        library: Library,
    ) -> Result<Grok> {
        let one = |(i, p): (usize, &String)| match trace {
            true => format!("(?<{TRACE}.{i}>{p})"),
            false => format!("(?:{p})"),
        };
        let all: Vec<String> = patterns.iter().enumerate().map(one).collect();
        let one = patterns.len() == 1;
        let all = if one && !trace { patterns[0].clone() } else { all.join("|") };
        Self::with(&all, custom, true, library)
    }

    fn with(
        pattern: &str,
        custom: &HashMap<String, String>,
        named_only: bool,
        library: Library,
    ) -> Result<Grok> {
        // First without what needs a slow engine.
        if library.ingest() {
            let may = LOOSE.iter().filter(|l| !custom.contains_key(l.name));
            // Only in one of the libraries it has limits.
            let may = may.filter(|l| l.more != More::Short || library == Library::Ecs).collect();
            let mut g = Self::made(pattern, custom, named_only, library, may)?;
            if let Some(g) = g.take() {
                return Ok(g);
            }
        }
        let g = Self::made(pattern, custom, named_only, library, vec![])?;
        Ok(g.expect("there is one or a mistake"))
    }

    /// Nothing if it does not go without the slow engine.
    fn made(
        pattern: &str,
        custom: &HashMap<String, String>,
        named_only: bool,
        library: Library,
        may: Vec<&'static Loose>,
    ) -> Result<Option<Grok>> {
        let mut defs: HashMap<&str, &str> = library.all();
        defs.extend(custom.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        let quick = !may.is_empty();
        let mut e = Expand { defs, fields: vec![], named_only, within: vec![], library, may, loose: vec![] };
        // In the regular expressions of Ruby, these always mean lines.
        let mut re = String::from(if library == Library::Old { "" } else { "(?m)" });
        e.expand(pattern, 0, &mut re)?;
        let fast = regex::RegexBuilder::new(&re).size_limit(20 << 20).build();
        let place =
            |names: &[Option<String>], n: String| names.iter().position(|x| x.as_deref() == Some(&*n));
        let index = |names: Vec<Option<String>>| -> (Vec<_>, Vec<_>) {
            let at = |(n, (f, c)): (usize, &(String, Cast))| {
                Some((place(&names, format!("g{n}"))?, f.clone(), *c))
            };
            let loose = |(n, l): (usize, &&'static Loose)| Some((place(&names, format!("c{n}"))?, *l));
            (
                e.fields.iter().enumerate().filter_map(at).collect(),
                e.loose.iter().enumerate().filter_map(loose).collect(),
            )
        };
        let (engine, (groups, loose)) = match fast {
            Ok(_) if quick && !e.loose.is_empty() && repeats(&re) => return Ok(None),
            Ok(r) => {
                let i = index(r.capture_names().map(|n| n.map(str::to_string)).collect());
                (Engine::Fast(r), i)
            }
            Err(_) if quick => return Ok(None),
            Err(first) => match fancy_regex::Regex::new(&re.replace(r"(?-u:\b)", r"\b")) {
                Ok(r) => {
                    let i = index(r.capture_names().map(|n| n.map(str::to_string)).collect());
                    (Engine::Fancy(Box::new(r)), i)
                }
                Err(_) => bail!("bad grok pattern: {first}"),
            },
        };
        let source = (!loose.is_empty())
            .then(|| Box::new(Source { pattern: pattern.into(), custom: custom.clone(), library }));
        Ok(Some(Grok { engine, groups, loose, exact: OnceLock::new(), source }))
    }

    /// The same without anything loose, where that found something that may be wrong.
    fn exact(&self) -> Option<&Grok> {
        let made = || {
            let s = self.source.as_ref()?;
            Self::made(&s.pattern, &s.custom, true, s.library, vec![]).ok()?.map(Box::new)
        };
        self.exact.get_or_init(made).as_deref()
    }

    /// The captured fields, or `None` if the text does not match. Empty captures are left out
    /// unless `keep_empty`.
    pub fn run<'p>(&'p self, text: &str, keep_empty: bool) -> Option<Vec<(&'p str, Value)>> {
        let mut out = Vec::with_capacity(self.groups.len());
        let mut add = |f: &'p str, c: Cast, s: &str| {
            if s.is_empty() && !keep_empty {
                return;
            }
            out.push((
                f,
                match c {
                    Cast::Str | Cast::Bool => Value::from(s),
                    Cast::Int | Cast::Long => s
                        .parse::<i64>()
                        .or_else(|_| s.parse::<f64>().map(|f| f as i64))
                        .map_or(Value::from(s), Value::from),
                    Cast::Float | Cast::Double => s.parse::<f64>().map_or(Value::from(s), Value::from),
                },
            ));
        };
        match &self.engine {
            Engine::Fast(r) => {
                let c = r.captures(text)?;
                self.groups.iter().for_each(|(i, f, t)| {
                    if let Some(m) = c.get(*i) {
                        add(f, *t, m.as_str())
                    }
                });
            }
            Engine::Fancy(r) => {
                let c = r.captures(text).ok()??;
                self.groups.iter().for_each(|(i, f, t)| {
                    if let Some(m) = c.get(*i) {
                        add(f, *t, m.as_str())
                    }
                });
            }
        }
        Some(out)
    }
}

impl Grok {
    /// The captured texts, those with the same name and kind after each other.
    pub fn captures<'t>(&self, text: &'t str) -> Option<Vec<(&str, &'t str, Cast)>> {
        let at: Vec<Option<(usize, usize)>> = match &self.engine {
            Engine::Fast(r) => {
                let c = r.captures(text)?;
                let fits =
                    |(n, l): &(usize, &Loose)| c.get(*n).is_none_or(|m| l.fits(text, m.start(), m.end()));
                if !self.loose.iter().all(fits) {
                    return self.exact()?.captures(text);
                }
                self.groups.iter().map(|g| c.get(g.0).map(|m| (m.start(), m.end()))).collect()
            }
            Engine::Fancy(r) => {
                let c = r.captures(text).ok()??;
                self.groups.iter().map(|g| c.get(g.0).map(|m| (m.start(), m.end()))).collect()
            }
        };
        let mut out: Vec<(&str, &str, Cast)> = Vec::with_capacity(at.len());
        for ((_, name, cast), at) in self.groups.iter().zip(at) {
            if let Some((a, b)) = at {
                let same = out.iter().rposition(|o| o.0 == name && o.2 == *cast);
                out.insert(same.map_or(out.len(), |n| n + 1), (name, &text[a..b], *cast));
            }
        }
        Some(out)
    }

    /// All places that match, with the name of the first field in them.
    pub fn places(&self, text: &str) -> Vec<(usize, usize, &str)> {
        let name =
            |has: &dyn Fn(usize) -> bool| self.groups.iter().find(|g| has(g.0)).map_or("", |g| g.1.as_str());
        let l: Vec<(usize, usize, &str)> = match &self.engine {
            Engine::Fast(_) if !self.loose.is_empty() => {
                return self.exact().map_or(vec![], |g| g.places(text))
            }
            Engine::Fast(r) => r
                .captures_iter(text)
                .filter_map(|c| c.get(0).map(|m| (m.start(), m.end(), name(&|n| c.get(n).is_some()))))
                .collect(),
            Engine::Fancy(r) => r
                .captures_iter(text)
                .map_while(Result::ok)
                .filter_map(|c| c.get(0).map(|m| (m.start(), m.end(), name(&|n| c.get(n).is_some()))))
                .collect(),
        };
        l.into_iter().filter(|m| m.1 > m.0).collect()
    }
}

/// A plain regular expression from a pattern that may use grok names.
pub fn to_regex(pattern: &str) -> Result<regex::Regex> {
    match Grok::new(pattern, &HashMap::new(), true)?.engine {
        Engine::Fast(r) => Ok(r),
        Engine::Fancy(_) => bail!("look-around is not supported here: {pattern}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(p: &str, s: &str) -> Option<HashMap<String, Value>> {
        let g = Grok::new(p, &HashMap::new(), true).unwrap();
        Some(g.run(s, false)?.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }

    #[test]
    fn every_builtin_compiles_without_backtracking() {
        for l in PATTERNS.lines().filter(|l| !l.is_empty()) {
            let name = l.split(' ').next().unwrap();
            let g = Grok::new(&format!("%{{{name}}}"), &HashMap::new(), true)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(matches!(g.engine, Engine::Fast(_)), "{name}");
        }
    }

    #[test]
    fn libraries_compile() {
        for library in [Library::Logstash, Library::Legacy, Library::Ecs] {
            let (mut slow, mut wrong) = (vec![], vec![]);
            for name in library.all().keys() {
                match Grok::with(&format!("%{{{name}}}"), &HashMap::new(), true, library) {
                    Ok(g) if matches!(g.engine, Engine::Fancy(_)) => slow.push(*name),
                    Ok(_) => {}
                    Err(e) => wrong.push(format!("{name}: {e:#}")),
                }
            }
            assert!(wrong.is_empty(), "{}", wrong.join("\n"));
            assert!(slow.len() < 25, "{library:?} {slow:?}");
        }
    }

    #[test]
    fn loose_patterns_are_exact() {
        let run = |p: &str, t: &str| {
            let g = Grok::ingest(&[p.into()], &HashMap::new(), false, Library::Legacy).unwrap();
            assert!(matches!(g.engine, Engine::Fast(_)), "{p}");
            let l = g.captures(t).map(|l| l.iter().map(|f| f.1.to_string()).collect::<Vec<_>>().join("|"));
            l.unwrap_or("-".into())
        };
        assert_eq!(run("%{NUMBER:a} %{NUMBER:b}", "1.5 -2"), "1.5|-2");
        // A number is not cut, and does not begin after a sign.
        assert_eq!(run("%{NUMBER:a}%{INT:b}", "123"), "-");
        assert_eq!(run("%{NUMBER:a}-%{NUMBER:b}", "5-3"), "-");
        assert_eq!(run("%{NUMBER:a}", "x1.2.3"), "1.2");
        assert_eq!(run("%{IPV4:a}", "1234.5.6.7 10.0.0.1"), "10.0.0.1");
        assert_eq!(run("%{TIME:t}", "10:11:123 10:11:12"), "10:11:12");
        assert_eq!(run("%{QS:a}", r#"\"no" "yes""#), "\" \"");
        assert_eq!(run("^%{WORD:a}$", "x y\nz"), "z");
        assert_eq!(run("%{WORD:a}", "über x"), "x");
        assert_eq!(run(r"(?<a>[\w-]+) (?m)(?<b>.*)", "ä-b c\nd"), "-b|c\nd");
    }

    #[test]
    fn apache() {
        let l = r#"203.0.113.7 - frank [10/Oct/2000:13:55:36 -0700] "GET /a.gif?x=1 HTTP/1.0" 200 2326 "http://e.com/s" "Mozilla/4.08 [en]""#;
        let m = run("%{COMBINEDAPACHELOG}", l).unwrap();
        assert_eq!(m["clientip"], "203.0.113.7");
        assert_eq!(m["response"], 200);
        assert_eq!(m["request"], "/a.gif?x=1");
        assert_eq!(m["timestamp"], "10/Oct/2000:13:55:36 -0700");
        assert_eq!(m["agent"], "\"Mozilla/4.08 [en]\"");
        let m = run("%{COMMONAPACHELOG}", r#"::1 - - [10/Oct/2000:13:55:36 +0000] "GET / HTTP/1.1" 304 -"#)
            .unwrap();
        assert_eq!(m["clientip"], "::1");
        assert!(!m.contains_key("bytes"));
    }

    #[test]
    fn syslog_and_addresses() {
        let m = run("%{SYSLOGLINE}", "Jan  5 14:01:02 web-1 sshd[812]: Failed password for root").unwrap();
        assert_eq!(
            (&m["logsource"], &m["program"], &m["pid"]),
            (&"web-1".into(), &"sshd".into(), &"812".into())
        );
        for ip in ["2001:db8::1", "fe80::1%eth0", "::ffff:10.0.0.1", "1:2:3:4:5:6:7:8", "10.1.2.3"] {
            assert_eq!(run("^%{IP:ip}$", ip).unwrap()["ip"], ip);
        }
        assert!(run("^%{IP:ip}$", "12:30:45").is_none());
        assert!(run("%{TIMESTAMP_ISO8601:t} %{LOGLEVEL:l}", "2024-01-02T03:04:05.123Z ERROR x").is_some());
    }

    #[test]
    fn custom_patterns_and_lookaround() {
        let defs = HashMap::from([("ID".to_string(), "[A-Z]{2}[0-9]+".to_string())]);
        let g = Grok::new("%{ID:[order][id]} (?<rest>.*)", &defs, true).unwrap();
        assert_eq!(g.run("AB12 ok", false).unwrap()[0], ("[order][id]", "AB12".into()));
        let g = Grok::new("(?<a>foo(?=bar))", &defs, true).unwrap();
        assert!(matches!(g.engine, Engine::Fancy(_)));
        assert_eq!(g.run("foobar", false).unwrap()[0].1, "foo");
        assert!(Grok::new("%{NOPE}", &defs, true).is_err());
        let r = HashMap::from([("A".to_string(), "%{A}".to_string())]);
        assert!(Grok::new("%{A}", &r, true).is_err());
    }
}
