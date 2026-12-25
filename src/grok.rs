//! Grok: named, composable regular expressions.

use std::collections::HashMap;

use anyhow::{bail, Result};
use serde_json::Value;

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

enum Engine {
    Fast(regex::Regex),
    /// For user patterns with look-around or backreferences.
    Fancy(Box<fancy_regex::Regex>),
}

#[derive(Clone, Copy, PartialEq)]
enum Cast {
    Str,
    Int,
    Float,
}

pub struct Grok {
    engine: Engine,
    /// Capture group number, field name and type.
    groups: Vec<(usize, String, Cast)>,
}

struct Expand<'a> {
    defs: HashMap<&'a str, &'a str>,
    fields: Vec<(String, Cast)>,
    named_only: bool,
}

impl Expand<'_> {
    fn expand(&mut self, p: &str, depth: usize, out: &mut String) -> Result<()> {
        if depth > 30 || out.len() > 1 << 20 {
            bail!("grok pattern is recursive or too large");
        }
        let mut rest = p;
        while !rest.is_empty() {
            if let Some(body) = rest.strip_prefix("%{") {
                if let Some(end) = body.find('}') {
                    let mut parts = body[..end].splitn(3, ':');
                    let name = parts.next().unwrap_or("");
                    let field = parts.next();
                    let cast = match parts.next() {
                        None | Some("string") => Cast::Str,
                        Some("int" | "long") => Cast::Int,
                        Some("float" | "double") => Cast::Float,
                        Some(t) => bail!("unknown type '{t}' in %{{{}}}", &body[..end]),
                    };
                    let Some(def) = self.defs.get(name).copied() else {
                        bail!("pattern %{{{}}} not defined", &body[..end]);
                    };
                    match field.or((!self.named_only).then_some(name)) {
                        Some(f) => self.open(f, cast, out),
                        None => out.push_str("(?:"),
                    }
                    self.expand(def, depth + 1, out)?;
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
            let mut it = rest.chars();
            let c = it.next().unwrap();
            out.push(c);
            if c == '\\' {
                match it.next() {
                    // Oniguruma: \h is a hexadecimal digit, \Z the end of the text.
                    Some('h') => {
                        out.pop();
                        out.push_str("[0-9A-Fa-f]");
                    }
                    Some('Z') => {
                        out.pop();
                        out.push('$');
                    }
                    Some(n) => out.push(n),
                    None => {}
                }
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
        let mut defs: HashMap<&str, &str> = PATTERNS.lines().filter_map(|l| l.split_once(' ')).collect();
        defs.extend(custom.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        let mut e = Expand { defs, fields: vec![], named_only };
        let mut re = String::new();
        e.expand(pattern, 0, &mut re)?;
        let fast = regex::RegexBuilder::new(&re).size_limit(20 << 20).build();
        let index = |names: Vec<Option<String>>| {
            let pos = |n: usize| names.iter().position(|x| x.as_deref() == Some(&format!("g{n}")));
            e.fields.iter().enumerate().filter_map(|(n, (f, c))| Some((pos(n)?, f.clone(), *c))).collect()
        };
        match fast {
            Ok(r) => {
                let groups = index(r.capture_names().map(|n| n.map(str::to_string)).collect());
                Ok(Grok { engine: Engine::Fast(r), groups })
            }
            Err(first) => match fancy_regex::Regex::new(&re.replace(r"(?-u:\b)", r"\b")) {
                Ok(r) => {
                    let groups = index(r.capture_names().map(|n| n.map(str::to_string)).collect());
                    Ok(Grok { engine: Engine::Fancy(Box::new(r)), groups })
                }
                Err(_) => bail!("bad grok pattern: {first}"),
            },
        }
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
                    Cast::Str => Value::from(s),
                    Cast::Int => s
                        .parse::<i64>()
                        .or_else(|_| s.parse::<f64>().map(|f| f as i64))
                        .map_or(Value::from(s), Value::from),
                    Cast::Float => s.parse::<f64>().map_or(Value::from(s), Value::from),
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
