//! Methods of values, under their Java and Ruby names.

use std::cmp::Ordering;

use super::{full, groups, index_of, key, statics, times, Block, Map, Op, Res, Run, Shared, Ty, V};

/// Everything [`Run::method`] knows, so that a misspelt name is found before a script runs.
/// A test compares this with the code.
pub const KNOWN: &str = include_str!("methods.txt");

/// What can be asked about the value of a field with shapes, and where it is.
const OF_SHAPES: [(&str, &str); 7] = [
    ("getBoundingBox", "boundingBox"),
    ("getCentroid", "centroid"),
    ("getDimensionalType", "dimensionalType"),
    ("getMercatorWidth", "mercatorWidth"),
    ("getMercatorHeight", "mercatorHeight"),
    ("topLeft", "topLeft"),
    ("bottomRight", "bottomRight"),
];

pub fn is_known(name: &str) -> bool {
    KNOWN.lines().any(|l| l == name.trim_end_matches('!'))
}

fn int(v: &V) -> Res<i64> {
    match v {
        V::Int(i) => Ok(*i),
        V::Float(f) => Ok(*f as i64),
        v => Err(format!("expected a number, got {}", v.kind()).into()),
    }
}

fn text(v: &V) -> Res<String> {
    match v {
        V::Str(_) | V::Buf(_) | V::Match(..) => Ok(v.text()),
        v => Err(format!("expected text, got {}", v.kind()).into()),
    }
}

/// The number at the start of a text, as Ruby reads it.
fn leading(s: &str, float: bool) -> &str {
    let s = s.trim_start();
    let mut end = 0;
    let mut dot = !float;
    let mut exp = !float;
    for (i, c) in s.char_indices() {
        match c {
            '0'..='9' => end = i + 1,
            '+' | '-' if i == 0 || (exp && float && matches!(s.as_bytes()[i - 1], b'e' | b'E')) => {}
            '.' if !dot && !exp => dot = true,
            'e' | 'E' if !exp && end > 0 => exp = true,
            '_' if end > 0 => {}
            _ => break,
        }
    }
    &s[..end]
}

fn title(s: &str) -> String {
    let mut c = s.chars();
    c.next().map_or(String::new(), |f| f.to_uppercase().chain(c.flat_map(char::to_lowercase)).collect())
}

/// Byte position of a character.
fn at(s: &str, i: usize) -> usize {
    if s.is_ascii() {
        i.min(s.len())
    } else {
        s.char_indices().nth(i).map_or(s.len(), |(b, _)| b)
    }
}

fn chars(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.chars().count()
    }
}

impl Run<'_> {
    pub(super) fn method(&mut self, r: V, name: &str, args: Vec<V>, b: Option<&Block>) -> Res {
        if let V::Obj(k, id) = &r {
            if let Some(v) = statics::enum_method(k, *id, name, &args)? {
                return Ok(v);
            }
            return Ok(self.host.call(k, *id, name, &args)?);
        }
        if let V::Class(c) = &r {
            return self.class_method(&c.clone(), name, args, b);
        }
        // What everything has.
        match (name, args.len()) {
            ("toString" | "to_s", 0) => {
                return match &r {
                    V::Null if self.ruby() => Ok("".into()),
                    V::Str(_) => Ok(r),
                    V::List(_) | V::Map(_) if self.ruby() => self.str(r.json().to_string()),
                    V::Time(t) if self.ruby() => {
                        Ok(times::strftime(t.at, t.zone, "%Y-%m-%d %H:%M:%S %z")?.into())
                    }
                    r => self.str(r.text()),
                }
            }
            ("inspect" | "to_json", _) => return self.str(r.json().to_string()),
            ("equals" | "eql?" | "equal?", 1) => return Ok(V::Bool(r.same(&args[0]))),
            ("class", 0) => {
                let c = match &r {
                    V::Null => "NilClass",
                    V::Bool(true) => "TrueClass",
                    V::Bool(false) => "FalseClass",
                    V::Int(_) => "Integer",
                    V::Float(_) => "Float",
                    V::List(_) => "Array",
                    V::Map(_) => "Hash",
                    V::Time(_) => "LogStash::Timestamp",
                    V::Regex(_) => "Regexp",
                    _ => "String",
                };
                return Ok(V::Class(c.into()));
            }
            ("nil?", 0) => return Ok(V::Bool(matches!(r, V::Null))),
            ("is_a?" | "kind_of?" | "instance_of?", 1) => {
                let V::Class(c) = &args[0] else { return Err("is_a? needs a class".into()) };
                return Ok(V::Bool(statics::is_a(&r, c)));
            }
            ("orElse", 1) => return Ok(if matches!(r, V::Null) { args[0].clone() } else { r }),
            // `x[1..-1]`; null as the end means all the rest.
            ("slice_range", 3) if !matches!(r, V::Null) => {
                let n = match &r {
                    V::Str(s) => chars(s),
                    V::List(l) => l.borrow().len(),
                    _ => return Err("only text and lists have ranges".into()),
                } as i64;
                let end = |v: &V, d: i64| if matches!(v, V::Null) { Ok(d) } else { int(v) };
                let (a, z) = (end(&args[0], 0)?, end(&args[1], -1)?);
                let open = matches!(args[2], V::Bool(true)) && !matches!(args[1], V::Null);
                let a = if a < 0 { a + n } else { a };
                let z = (if z < 0 { z + n } else { z }) + i64::from(!open);
                if a < 0 || a > n {
                    return Ok(V::Null);
                }
                let (a, z) = (a as usize, z.clamp(a, n) as usize);
                return Ok(match &r {
                    V::List(l) => V::list(l.borrow()[a..z].to_vec()),
                    _ => {
                        let s = r.text();
                        s[at(&s, a)..at(&s, z)].into()
                    }
                });
            }
            ("isPresent", 0) => return Ok(V::Bool(!matches!(r, V::Null))),
            ("freeze" | "itself" | "to_hash", 0) => return Ok(r),
            ("dup" | "clone", 0) => {
                return Ok(match &r {
                    V::List(l) => {
                        let l = l.borrow().clone();
                        self.list(l)?
                    }
                    V::Map(m) => {
                        self.grow(m.borrow().len() * 80)?;
                        V::map(m.borrow().clone())
                    }
                    _ => r,
                })
            }
            ("tap" | "then", 0) => {
                let v = self.yields(need(b)?, vec![r.clone()])?;
                return Ok(if name == "tap" { r } else { v });
            }
            ("compareTo", 1) => {
                let o = r.order(&args[0]).ok_or("cannot compare these")?;
                return Ok(V::Int(o as i64));
            }
            ("between?", 2) => {
                let (a, b) = (r.order(&args[0]), r.order(&args[1]));
                return Ok(V::Bool(a.is_some_and(Ordering::is_ge) && b.is_some_and(Ordering::is_le)));
            }
            ("send" | "public_send" | "respond_to?", 1..) => {
                let n = text(&args[0])?;
                if name == "respond_to?" {
                    return Ok(V::Bool(is_known(&n)));
                }
                return self.method(r, &n, args[1..].to_vec(), b);
            }
            _ => {}
        }
        let done = match &r {
            V::Str(s) => match times::of_formatter(s, name, &args)? {
                Some(v) => Some(v),
                None => self.text_method(&s.clone(), name, &args, b)?,
            },
            V::Int(_) | V::Float(_) => self.number_method(&r, name, &args, b)?,
            V::List(l) => self.list_method(&l.clone(), name, &args, b)?,
            V::Field(n, l) => {
                let missing = || {
                    format!("A document doesn't have a value for a field! Use doc['{n}'].size()==0 to check if a document is missing a field!")
                };
                match name {
                    "value" | "getValue" => Some(l.first().cloned().ok_or_else(missing)?),
                    "values" | "getValues" => Some(V::list(l.to_vec())),
                    "get" if args.len() == 1 && matches!(args[0], V::Int(_)) => {
                        Some(self.index(&r, args[0].clone())?)
                    }
                    // The `field('x').get(default)` form.
                    "get" => Some(l.first().or(args.first()).cloned().unwrap_or(V::Null)),
                    "lat" | "lon" | "getLat" | "getLon" => {
                        let v = l.first().cloned().ok_or_else(missing)?;
                        let k = if name.ends_with("at") { "lat" } else { "lon" };
                        Some(self.prop(v, k)?)
                    }
                    n if OF_SHAPES.iter().any(|(m, _)| *m == n) => {
                        let v = l.first().cloned().ok_or_else(missing)?;
                        self.method(v, n, vec![], None).map(Some)?
                    }
                    "arcDistance" | "planeDistance" => {
                        let v = l.first().cloned().ok_or_else(missing)?;
                        let (lat, lon) = (self.prop(v.clone(), "lat")?, self.prop(v, "lon")?);
                        let n = |v: &V| v.num().ok_or("expected a number");
                        let [a, o] = &args[..] else { return Err("expected lat and lon".into()) };
                        let d = crate::geo::distance((n(&lat)?, n(&lon)?), (n(a)?, n(o)?));
                        Some(V::Float(d))
                    }
                    n => {
                        let l = Shared::new(l.to_vec());
                        self.list_method(&l, n, &args, b)?
                    }
                }
            }
            V::Map(m) => self.map_method(&m.clone(), name, &args, b)?,
            V::Time(t) => t.method(name, &args, self.ruby())?,
            V::Buf(s) => match (name, &args[..]) {
                ("append", [v]) => {
                    let t = v.text();
                    self.grow(t.len())?;
                    s.borrow_mut().push_str(&t);
                    Some(r.clone())
                }
                ("reverse", []) => {
                    let t = s.borrow().chars().rev().collect();
                    *s.borrow_mut() = t;
                    Some(r.clone())
                }
                ("setLength", [n]) => {
                    let n = at(&s.borrow(), int(n)?.max(0) as usize);
                    s.borrow_mut().truncate(n);
                    Some(V::Null)
                }
                ("insert", [i, v]) => {
                    let t = v.text();
                    self.grow(t.len())?;
                    let i = at(&s.borrow(), int(i)?.max(0) as usize);
                    s.borrow_mut().insert_str(i, &t);
                    Some(r.clone())
                }
                _ => {
                    let t = s.borrow().clone();
                    self.text_method(&t, name, &args, b)?
                }
            },
            V::Regex(p) => match (name, &args[..]) {
                ("matcher" | "match", [s]) => {
                    if matches!(s, V::Null) {
                        return Ok(V::Null);
                    }
                    let s = s.text();
                    let c = p.captures(&s);
                    let g = c.as_ref().map(groups);
                    if self.ruby() {
                        self.groups = g.clone().unwrap_or_default();
                        return Ok(g.map_or(V::Null, |g| V::Match(g.into(), p.clone())));
                    }
                    // `matches()` needs to know if it was all of the text.
                    let all = V::Bool(full(p, &s));
                    let m = V::Match(g.unwrap_or_default().into(), p.clone());
                    let m = [("matches".to_string(), all), ("match".to_string(), m)];
                    Some(V::map(m.into_iter().collect()))
                }
                ("match?", [s]) => Some(V::Bool(!matches!(s, V::Null) && p.is_match(&s.text()))),
                ("split", [s]) => {
                    let s = text(s)?;
                    let mut l: Vec<V> = p.split(&s).map(V::from).collect();
                    while l.last().is_some_and(|v| v.same(&"".into())) {
                        l.pop();
                    }
                    Some(self.list(l)?)
                }
                ("pattern" | "source", []) => Some(p.as_str().into()),
                _ => None,
            },
            V::Match(g, p) => match (name, &args[..]) {
                ("group" | "[]", [i]) => Some(self.index(&r, i.clone())?),
                ("group", []) => Some(self.index(&r, V::Int(0))?),
                ("groupCount", []) => Some(V::Int(g.len() as i64 - 1)),
                ("captures", []) => {
                    Some(V::list(g.iter().skip(1).map(|g| g.clone().map_or(V::Null, V::from)).collect()))
                }
                ("named_captures", []) => {
                    let m = p.capture_names().zip(g.iter());
                    let m = m.filter_map(|(n, g)| Some((n?.to_string(), g.clone().map_or(V::Null, V::from))));
                    Some(V::map(m.collect()))
                }
                _ => None,
            },
            V::Bool(v) => match name {
                "booleanValue" => Some(V::Bool(*v)),
                "!" => Some(V::Bool(!v)),
                _ => None,
            },
            V::Null => match name {
                "to_a" if self.ruby() => Some(V::list(vec![])),
                "to_h" if self.ruby() => Some(V::map(Map::new())),
                "to_i" if self.ruby() => Some(V::Int(0)),
                "to_f" if self.ruby() => Some(V::Float(0.0)),
                _ if self.ruby() => return Err(format!("cannot call [{name}] on null").into()),
                _ => {
                    return Err(
                        format!("cannot access method/field [{name}] from a null def reference").into()
                    )
                }
            },
            _ => None,
        };
        done.ok_or_else(|| {
            let n = args.len();
            if !self.ruby() {
                return format!("dynamic method [{}, {name}/{n}] not found", r.class()).into();
            }
            format!("{} has no method [{name}] with {n} argument{}", r.kind(), if n == 1 { "" } else { "s" })
                .into()
        })
    }

    fn text_method(&mut self, s: &str, name: &str, args: &[V], b: Option<&Block>) -> Res<Option<V>> {
        self.fuel = self.fuel.saturating_sub(s.len() as u64 / 64);
        let ruby = self.ruby();
        let bool = |b| Ok(Some(V::Bool(b)));
        let out: String = match (name, args) {
            ("length" | "size", []) => return Ok(Some(V::Int(chars(s) as i64))),
            ("bytesize", []) => return Ok(Some(V::Int(s.len() as i64))),
            ("isEmpty" | "empty?" | "empty", []) => return bool(s.is_empty()),
            ("isBlank" | "blank?", []) => return bool(s.trim().is_empty()),
            ("valid_encoding?" | "ascii_only?", []) => return bool(name.starts_with('v') || s.is_ascii()),
            ("contains" | "include?", [t]) => return bool(s.contains(&text(t)?)),
            ("startsWith" | "start_with?", l) if !l.is_empty() => {
                return bool(
                    l.iter().map(text).collect::<Res<Vec<_>>>()?.iter().any(|t| s.starts_with(t.as_str())),
                )
            }
            ("endsWith" | "end_with?", l) if !l.is_empty() => {
                return bool(
                    l.iter().map(text).collect::<Res<Vec<_>>>()?.iter().any(|t| s.ends_with(t.as_str())),
                )
            }
            ("equalsIgnoreCase" | "casecmp?", [t]) => {
                return bool(s.to_lowercase() == text(t)?.to_lowercase())
            }
            ("matches" | "match?", [p]) => {
                let r = self.regex(p)?;
                return bool(if ruby { r.is_match(s) } else { full(&r, s) });
            }
            ("match", [p]) => {
                let r = self.regex(p)?;
                return self.method(V::Regex(r), "match", vec![s.into()], None).map(Some);
            }
            ("indexOf" | "index" | "lastIndexOf" | "rindex", [t, rest @ ..]) => {
                let from = rest.first().map(int).transpose()?.unwrap_or(0).max(0) as usize;
                let from = at(s, from);
                let last = name.starts_with(['l', 'r']);
                let found = match t {
                    V::Regex(r) if !last => r.find_at(s, from).map(|m| m.start()),
                    t if last => s.rfind(&text(t)?),
                    t => s[from..].find(&text(t)?).map(|i| i + from),
                };
                let found = found.map(|i| V::Int(chars(&s[..i]) as i64));
                return Ok(Some(found.unwrap_or(if ruby { V::Null } else { V::Int(-1) })));
            }
            ("charAt", [i]) => {
                let i = index_of(int(i)?, chars(s)).ok_or("index out of range")?;
                s.chars().nth(i).unwrap_or_default().into()
            }
            ("substring" | "subSequence", [a, rest @ ..]) => {
                let n = chars(s);
                let a = int(a)?;
                let z = rest.first().map(int).transpose()?.unwrap_or(n as i64);
                if a < 0 || z > n as i64 || a > z {
                    return Err(format!("begin {a}, end {z}, length {n}").into());
                }
                s[at(s, a as usize)..at(s, z as usize)].into()
            }
            ("slice" | "[]", l) => {
                let n = chars(s) as i64;
                let (a, len) = match l {
                    [V::Int(a)] => (*a, 1),
                    [V::Int(a), V::Int(len)] => (*a, *len),
                    [V::List(r)] => {
                        // A range such as 1..-1 has been written out, so its ends are missing.
                        let r = r.borrow();
                        match r.first().zip(r.last()) {
                            Some((V::Int(a), V::Int(z))) => (*a, z - a + 1),
                            _ => return Ok(Some("".into())),
                        }
                    }
                    [V::Regex(r)] => return Ok(Some(r.find(s).map_or(V::Null, |m| m.as_str().into()))),
                    [V::Regex(r), i] => {
                        let g = r.captures(s).map(|c| V::Match(groups(&c).into(), r.clone()));
                        return g.map_or(Ok(Some(V::Null)), |g| self.index(&g, i.clone()).map(Some));
                    }
                    [V::Str(t)] => {
                        return Ok(Some(if s.contains(&**t) { V::Str(t.clone()) } else { V::Null }))
                    }
                    _ => return Ok(None),
                };
                let a = if a < 0 { a + n } else { a };
                if a < 0 || a > n || len < 0 {
                    return Ok(Some(V::Null));
                }
                s[at(s, a as usize)..at(s, (a + len) as usize)].into()
            }
            ("toLowerCase" | "downcase", _) => s.to_lowercase(),
            ("toUpperCase" | "upcase", _) => s.to_uppercase(),
            ("capitalize", []) => title(s),
            ("swapcase", []) => s
                .chars()
                .map(|c| if c.is_uppercase() { c.to_ascii_lowercase() } else { c.to_ascii_uppercase() })
                .collect(),
            ("trim" | "strip", []) => s.trim_matches(|c: char| c.is_whitespace() || c == '\0').into(),
            ("lstrip", []) => s.trim_start().into(),
            ("rstrip", []) => s.trim_end().into(),
            ("chomp", []) => s.strip_suffix('\n').map_or(s, |s| s.trim_end_matches('\r')).into(),
            ("chomp" | "delete_suffix", [t]) => s.strip_suffix(text(t)?.as_str()).unwrap_or(s).into(),
            ("delete_prefix", [t]) => s.strip_prefix(text(t)?.as_str()).unwrap_or(s).into(),
            ("chop", []) => s[..s.char_indices().last().map_or(0, |(i, _)| i)].into(),
            ("reverse", []) => s.chars().rev().collect(),
            ("concat" | "append", [t]) => s.to_string() + &t.text(),
            ("prepend", [t]) => t.text() + s,
            ("replace", [t]) if ruby => text(t)?,
            ("replace", [a, z]) => s.replace(&text(a)?, &text(z)?),
            ("gsub" | "sub" | "replaceAll" | "replaceFirst", [p, rest @ ..]) => {
                let once = matches!(name, "sub" | "replaceFirst");
                return self.replace(s, p, rest.first(), b, once).map(Some);
            }
            ("tr" | "delete", [set, rest @ ..]) => {
                let (set, to) = (text(set)?, rest.first().map(text).transpose()?.unwrap_or_default());
                let expand = |s: &str| {
                    let c: Vec<char> = s.chars().collect();
                    let mut out = Vec::new();
                    let mut i = 0;
                    while i < c.len() {
                        if i + 2 < c.len() && c[i + 1] == '-' {
                            out.extend(c[i]..=c[i + 2]);
                            i += 3;
                        } else {
                            out.push(c[i]);
                            i += 1;
                        }
                    }
                    out
                };
                let not = set.len() > 1 && set.starts_with('^');
                let (from, to) = (expand(set.trim_start_matches('^')), expand(&to));
                s.chars()
                    .filter_map(|c| {
                        let i = from.iter().position(|f| *f == c);
                        match (not, i) {
                            (false, Some(i)) => to.get(i).or(to.last()).copied(),
                            (true, None) => to.last().copied(),
                            _ => Some(c),
                        }
                    })
                    .collect()
            }
            ("squeeze", l) => {
                let only = l.first().map(text).transpose()?;
                let mut out = String::new();
                for c in s.chars() {
                    if out.ends_with(c) && only.as_ref().is_none_or(|o| o.contains(c)) {
                        continue;
                    }
                    out.push(c);
                }
                out
            }
            ("splitOnToken", [t, rest @ ..]) => {
                let max = rest.first().map(int).transpose()?.filter(|n| *n > 0).unwrap_or(i64::MAX);
                let l = s.splitn(max as usize, &text(t)?).map(V::from).collect();
                return self.list(l).map(Some);
            }
            ("split", l) => {
                let max = l.get(1).map(int).transpose()?.filter(|n| *n > 0).unwrap_or(i64::MAX) as usize;
                let mut out: Vec<V> = match l.first() {
                    None | Some(V::Null) => s.split_whitespace().map(V::from).collect(),
                    Some(V::Str(t)) if ruby && **t == *" " => s.split_whitespace().map(V::from).collect(),
                    Some(V::Str(t)) if ruby && t.is_empty() => {
                        s.chars().map(|c| V::from(c.to_string())).collect()
                    }
                    Some(V::Str(t)) if ruby => s.splitn(max, &**t).map(V::from).collect(),
                    Some(p) => self.regex(p)?.splitn(s, max).map(V::from).collect(),
                };
                // Empty strings at the end only count if a limit was given.
                let empty = |v: &V| matches!(v, V::Str(s) if s.is_empty());
                while max == i64::MAX as usize && out.last().is_some_and(empty) {
                    out.pop();
                }
                return self.list(out).map(Some);
            }
            ("partition" | "rpartition", [t]) => {
                let t = text(t)?;
                let i = if name.starts_with('r') { s.rfind(&t) } else { s.find(&t) };
                let l = match i {
                    Some(i) => vec![s[..i].into(), t.as_str().into(), s[i + t.len()..].into()],
                    None if name.starts_with('r') => vec!["".into(), "".into(), s.into()],
                    None => vec![s.into(), "".into(), "".into()],
                };
                return self.list(l).map(Some);
            }
            ("scan", [p]) => {
                let r = self.regex(p)?;
                let l = r
                    .captures_iter(s)
                    .map(|c| match c.len() {
                        1 => c[0].into(),
                        _ => V::list(
                            groups(&c).into_iter().skip(1).map(|g| g.map_or(V::Null, V::from)).collect(),
                        ),
                    })
                    .collect();
                let l = self.list(l)?;
                if let Some(b) = b {
                    for x in self.items(&l)? {
                        self.yields(b, vec![x])?;
                    }
                }
                return Ok(Some(l));
            }
            ("chars" | "each_char" | "toCharArray", []) => {
                let l = s.chars().map(|c| V::from(c.to_string())).collect();
                let l = self.list(l)?;
                return self.each(l, b).map(Some);
            }
            ("bytes" | "each_byte", []) => {
                let l = self.list(s.bytes().map(|b| V::Int(b.into())).collect())?;
                return self.each(l, b).map(Some);
            }
            ("lines" | "each_line", []) => {
                let l = s.split_inclusive('\n').map(V::from).collect();
                let l = self.list(l)?;
                return self.each(l, b).map(Some);
            }
            ("count", [t]) => {
                let t = text(t)?;
                return Ok(Some(V::Int(s.chars().filter(|c| t.contains(*c)).count() as i64)));
            }
            ("to_i", l) => {
                let radix = l.first().map(int).transpose()?.unwrap_or(10).clamp(2, 36) as u32;
                let t = if radix == 10 { leading(s, false) } else { s.trim().trim_start_matches("0x") };
                let t: String = t.chars().filter(|c| *c != '_').collect();
                return Ok(Some(V::Int(i64::from_str_radix(&t, radix).unwrap_or(0))));
            }
            ("hex", []) => {
                let t = s.trim().trim_start_matches("0x");
                return Ok(Some(V::Int(i64::from_str_radix(t, 16).unwrap_or(0))));
            }
            ("to_f", []) => {
                let t: String = leading(s, true).chars().filter(|c| *c != '_').collect();
                return Ok(Some(V::Float(t.parse().unwrap_or(0.0))));
            }
            ("ord" | "hashCode", []) => {
                let h = match name {
                    "ord" => s.chars().next().ok_or("empty text")? as i64,
                    _ => i64::from(
                        s.encode_utf16().fold(0i32, |h, c| h.wrapping_mul(31).wrapping_add(c.into())),
                    ),
                };
                return Ok(Some(V::Int(h)));
            }
            (
                "to_sym" | "to_str" | "intern" | "force_encoding" | "encode" | "scrub" | "unicode_normalize",
                _,
            ) => s.into(),
            ("ljust" | "rjust" | "center", [n, rest @ ..]) => {
                let pad = rest.first().map(text).transpose()?.unwrap_or_else(|| " ".into());
                let n = (int(n)?.clamp(0, 1 << 20) as usize).saturating_sub(chars(s));
                let fill = |n: usize| pad.chars().cycle().take(n).collect::<String>();
                match name {
                    _ if pad.is_empty() => return Err("the padding is empty".into()),
                    "ljust" => s.to_string() + &fill(n),
                    "rjust" => fill(n) + s,
                    _ => fill(n / 2) + s + &fill(n - n / 2),
                }
            }
            ("encodeBase64", []) => statics::base64_encode(s.as_bytes()),
            ("decodeBase64", []) => statics::base64_decode(s)?,
            ("sha256", []) => statics::sha256(s),
            _ => return Ok(None),
        };
        self.str(out).map(Some)
    }

    /// With a block, calls it for all and returns the list.
    fn each(&mut self, l: V, b: Option<&Block>) -> Res {
        if let Some(b) = b {
            for x in self.items(&l)? {
                self.yields(b, vec![x])?;
            }
        }
        Ok(l)
    }

    fn regex(&self, p: &V) -> Res<std::sync::Arc<regex::Regex>> {
        match p {
            V::Regex(r) => Ok(r.clone()),
            V::Str(s) => Ok(super::pattern(&if self.ruby() { regex::escape(s) } else { s.to_string() }, "")?),
            p => Err(format!("expected a pattern, got {}", p.kind()).into()),
        }
    }

    fn replace(&mut self, s: &str, p: &V, to: Option<&V>, b: Option<&Block>, once: bool) -> Res {
        let r = self.regex(p)?;
        let mut out = String::new();
        let mut last = 0;
        for c in r.captures_iter(s) {
            let m = c.get(0).unwrap();
            out.push_str(&s[last..m.start()]);
            last = m.end();
            match to {
                Some(V::Map(t)) => {
                    out.push_str(&t.borrow().get(m.as_str()).map_or(String::new(), V::text));
                }
                Some(t) => {
                    // `\1` in Ruby, `$1` in Java.
                    let t = text(t)?;
                    let mark = if self.ruby() { '\\' } else { '$' };
                    let mut it = t.chars().peekable();
                    while let Some(ch) = it.next() {
                        match it.peek().and_then(|d| d.to_digit(10)) {
                            Some(d) if ch == mark => {
                                it.next();
                                out.push_str(c.get(d as usize).map_or("", |m| m.as_str()));
                            }
                            _ => out.push(ch),
                        }
                    }
                }
                None => {
                    let b = b.ok_or("a replacement is missing")?;
                    self.groups = groups(&c);
                    let arg =
                        if self.ruby() { m.as_str().into() } else { V::Match(groups(&c).into(), r.clone()) };
                    let v = self.yields(b, vec![arg])?;
                    out.push_str(&v.text());
                }
            }
            if once {
                break;
            }
        }
        out.push_str(&s[last..]);
        self.str(out)
    }

    fn number_method(&mut self, v: &V, name: &str, args: &[V], b: Option<&Block>) -> Res<Option<V>> {
        let f = v.num().unwrap_or(0.0);
        let whole = |g: f64| if g.abs() < 9e18 { V::Int(g as i64) } else { V::Float(g) };
        Ok(Some(match (name, args) {
            ("to_i" | "to_int" | "longValue" | "truncate", []) => match v {
                V::Int(_) => v.clone(),
                _ if !f.is_finite() => return Err("not a finite number".into()),
                _ => V::Int(f as i64),
            },
            ("intValue" | "shortValue" | "byteValue", []) => self.cast(Ty::Int, v.clone())?,
            ("to_f" | "doubleValue" | "floatValue", []) => V::Float(f),
            ("to_s" | "toString", [r]) => {
                let (mut n, r) = (int(v)?.unsigned_abs(), int(r)?.clamp(2, 36) as u64);
                let mut d = Vec::new();
                while n > 0 || d.is_empty() {
                    d.push(char::from_digit((n % r) as u32, r as u32).unwrap_or('0'));
                    n /= r;
                }
                let sign = if f < 0.0 { "-" } else { "" };
                format!("{sign}{}", d.iter().rev().collect::<String>()).into()
            }
            ("round", l) => {
                let d = l.first().map(int).transpose()?.unwrap_or(0).clamp(-18, 18) as i32;
                match v {
                    V::Int(_) if d >= 0 => v.clone(),
                    _ if d > 0 => {
                        // Through text: 1.005 * 100 is not 100.5.
                        V::Float(format!("{f:.*}", d as usize).parse().unwrap_or(f))
                    }
                    _ => {
                        let p = 10f64.powi(-d);
                        whole((f / p).round() * p)
                    }
                }
            }
            ("floor" | "ceil", l) => {
                let d = l.first().map(int).transpose()?.unwrap_or(0).clamp(-18, 18) as i32;
                let p = 10f64.powi(d);
                let g = if name == "floor" { (f * p).floor() / p } else { (f * p).ceil() / p };
                if d > 0 && matches!(v, V::Float(_)) {
                    V::Float(g)
                } else {
                    whole(g)
                }
            }
            ("abs", []) => match v {
                V::Int(i) => V::Int(i.wrapping_abs()),
                _ => V::Float(f.abs()),
            },
            ("zero?", []) => V::Bool(f == 0.0),
            ("positive?", []) => V::Bool(f > 0.0),
            ("negative?", []) => V::Bool(f < 0.0),
            ("even?", []) => V::Bool(int(v)? % 2 == 0),
            ("odd?", []) => V::Bool(int(v)? % 2 != 0),
            ("isNaN" | "nan?", []) => V::Bool(f.is_nan()),
            ("isInfinite" | "infinite?", []) => V::Bool(f.is_infinite()),
            ("finite?", []) => V::Bool(f.is_finite()),
            ("integer?", []) => V::Bool(matches!(v, V::Int(_))),
            // The day of the week is a number here.
            ("getValue" | "value", []) => v.clone(),
            ("chr", []) => u32::try_from(int(v)?)
                .ok()
                .and_then(char::from_u32)
                .ok_or("not a character")?
                .to_string()
                .into(),
            ("divmod", [d]) => {
                let q = self.bin(Op::Div, v.clone(), d.clone())?;
                let q = if let V::Float(q) = q { whole(q.floor()) } else { q };
                V::list(vec![q, self.bin(Op::Mod, v.clone(), d.clone())?])
            }
            ("div", [d]) => {
                let q = self.bin(Op::Div, v.clone(), d.clone())?;
                whole(q.num().unwrap_or(0.0).floor())
            }
            ("modulo", [d]) => self.bin(Op::Mod, v.clone(), d.clone())?,
            ("fdiv", [d]) => V::Float(f / d.num().ok_or("expected a number")?),
            ("pow", [d]) => self.bin(Op::Pow, v.clone(), d.clone())?,
            ("clamp", [a, z]) => {
                if v.order(a) == Some(Ordering::Less) {
                    a.clone()
                } else if v.order(z) == Some(Ordering::Greater) {
                    z.clone()
                } else {
                    v.clone()
                }
            }
            ("times", []) => {
                for i in 0..int(v)? {
                    if let Err(e) = self.yields(need(b)?, vec![V::Int(i)]) {
                        return if matches!(e, super::Stop::Break) { Ok(Some(V::Null)) } else { Err(e) };
                    }
                }
                v.clone()
            }
            ("upto" | "downto" | "step", [to, rest @ ..]) => {
                let (mut i, to) = (int(v)?, int(to)?);
                let by = rest.first().map(int).transpose()?.unwrap_or(if name == "downto" { -1 } else { 1 });
                if by == 0 {
                    return Err("the step is 0".into());
                }
                while if by > 0 { i <= to } else { i >= to } {
                    self.yields(need(b)?, vec![V::Int(i)])?;
                    i += by;
                }
                v.clone()
            }
            ("hashCode", []) => {
                let i = int(v)?;
                V::Int(i64::from((i ^ (i as u64 >> 32) as i64) as i32))
            }
            _ => return Ok(None),
        }))
    }

    fn sorted(&mut self, mut l: Vec<V>, b: Option<&Block>) -> Res<Vec<V>> {
        // Merge sort by hand: a comparison may fail, which the ones of the library cannot.
        if l.len() < 2 {
            return Ok(l);
        }
        let right = l.split_off(l.len() / 2);
        let (a, z) = (self.sorted(l, b)?, self.sorted(right, b)?);
        let mut out = Vec::with_capacity(a.len() + z.len());
        let (mut a, mut z) = (a.into_iter().peekable(), z.into_iter().peekable());
        while let (Some(x), Some(y)) = (a.peek(), z.peek()) {
            self.tick()?;
            let o = match b {
                Some(b) => int(&self.yields(b, vec![x.clone(), y.clone()])?)?.cmp(&0),
                None => x.order(y).ok_or_else(|| format!("cannot compare {} with {}", x.kind(), y.kind()))?,
            };
            out.extend(if o.is_gt() { z.next() } else { a.next() });
        }
        out.extend(a);
        out.extend(z);
        Ok(out)
    }

    fn list_method(
        &mut self,
        l: &Shared<Vec<V>>,
        name: &str,
        args: &[V],
        b: Option<&Block>,
    ) -> Res<Option<V>> {
        let this = || V::List(l.clone());
        let len = l.borrow().len();
        super::work(len / 16);
        Ok(Some(match (name, args) {
            ("length" | "getLength", []) if self.ruby() => V::Int(len as i64),
            ("size", []) => V::Int(len as i64),
            ("isEmpty" | "empty?" | "empty", []) => V::Bool(len == 0),
            ("stream" | "to_a" | "toArray" | "toList" | "asList" | "entries", _)
                if name != "to_a" || len > 0 =>
            {
                this()
            }
            ("to_a" | "iterator", []) => this(),
            ("collect", [c @ V::Map(_)]) => {
                // `Collectors.joining(...)`
                let sep = self.prop(c.clone(), "joining")?;
                self.str(l.borrow().iter().map(V::text).collect::<Vec<_>>().join(&sep.text()))?
            }
            ("collect", [_]) => this(),
            ("add" | "push" | "append", [v]) => {
                self.grow(24)?;
                self.apart(l.id(), [v])?;
                l.borrow_mut().push(v.clone());
                if self.ruby() {
                    this()
                } else {
                    V::Bool(true)
                }
            }
            ("push" | "append", vs) => {
                self.grow(24 * vs.len())?;
                self.apart(l.id(), vs)?;
                l.borrow_mut().extend_from_slice(vs);
                this()
            }
            ("add" | "insert", [i, v]) => {
                self.grow(24)?;
                let i = int(i)?;
                let i = if i < 0 { i + len as i64 + 1 } else { i };
                if i < 0 || i as usize > len {
                    return Err(format!("index {i} out of bounds for length {len}").into());
                }
                self.apart(l.id(), [v])?;
                l.borrow_mut().insert(i as usize, v.clone());
                this()
            }
            ("unshift" | "prepend", vs) => {
                self.grow(24 * vs.len())?;
                self.apart(l.id(), vs)?;
                l.borrow_mut().splice(0..0, vs.iter().cloned());
                this()
            }
            ("addAll" | "concat", [v]) => {
                let v = self.items(v)?;
                self.grow(24 * v.len())?;
                self.apart(l.id(), &v)?;
                l.borrow_mut().extend(v);
                if self.ruby() {
                    this()
                } else {
                    V::Bool(true)
                }
            }
            ("set", [i, v]) => {
                let old = self.index(&this(), i.clone())?;
                self.put(&this(), i, v.clone())?;
                old
            }
            ("get" | "at", [i]) => self.index(&this(), i.clone())?,
            ("fetch", [i, rest @ ..]) => match (index_of(int(i)?, len), rest) {
                (Some(i), _) => l.borrow()[i].clone(),
                (None, [d]) => d.clone(),
                _ => return Err(format!("index {} outside of array", i.text()).into()),
            },
            ("dig", [i, rest @ ..]) => {
                let v = self.index(&this(), i.clone())?;
                match (rest, &v) {
                    ([], _) | (_, V::Null) => v,
                    _ => self.method(v, "dig", rest.to_vec(), None)?,
                }
            }
            ("first" | "getFirst", []) => l.borrow().first().cloned().unwrap_or(V::Null),
            ("last" | "getLast", []) => l.borrow().last().cloned().unwrap_or(V::Null),
            ("first" | "take" | "limit", [n]) => {
                V::list(l.borrow().iter().take(int(n)?.max(0) as usize).cloned().collect())
            }
            ("last", [n]) => V::list(l.borrow()[len.saturating_sub(int(n)?.max(0) as usize)..].to_vec()),
            ("drop" | "skip", [n]) => {
                V::list(l.borrow().iter().skip(int(n)?.max(0) as usize).cloned().collect())
            }
            ("subList" | "slice", [a, z]) => {
                let (a, z) = (int(a)?, int(z)?);
                let a = if a < 0 { a + len as i64 } else { a };
                let z = if name == "slice" { (a + z).min(len as i64) } else { z };
                if a < 0 || z > len as i64 || a > z {
                    if self.ruby() {
                        return Ok(Some(V::Null));
                    }
                    return Err(format!("from {a}, to {z}, length {len}").into());
                }
                V::list(l.borrow()[a as usize..z as usize].to_vec())
            }
            ("slice" | "values_at", [_, ..]) => {
                let v: Res<Vec<V>> = args.iter().map(|i| self.index(&this(), i.clone())).collect();
                match (name, v?) {
                    ("slice", v) => v[0].clone(),
                    (_, v) => V::list(v),
                }
            }
            ("contains" | "include?" | "member?", [v]) => V::Bool(l.borrow().iter().any(|x| x.same(v))),
            ("containsAll", [v]) => {
                let v = self.items(v)?;
                V::Bool(v.iter().all(|v| l.borrow().iter().any(|x| x.same(v))))
            }
            ("indexOf" | "index" | "find_index" | "lastIndexOf", _) => {
                let mut found = None;
                for (i, x) in self.items(&this())?.into_iter().enumerate() {
                    let hit = match (args, b) {
                        ([v], _) => x.same(v),
                        (_, Some(b)) => {
                            let r = self.yields(b, vec![x])?;
                            self.truthy(&r)?
                        }
                        _ => return Ok(None),
                    };
                    if hit {
                        found = Some(i as i64);
                        if name != "lastIndexOf" {
                            break;
                        }
                    }
                }
                found.map_or(if self.ruby() { V::Null } else { V::Int(-1) }, V::Int)
            }
            ("remove", [V::Int(i)]) if !self.ruby() => {
                let i =
                    index_of(*i, len).ok_or_else(|| format!("index {i} out of bounds for length {len}"))?;
                l.borrow_mut().remove(i)
            }
            ("remove" | "delete", [v]) => {
                let i = l.borrow().iter().position(|x| x.same(v));
                if self.ruby() {
                    l.borrow_mut().retain(|x| !x.same(v));
                    return Ok(Some(i.map_or(V::Null, |_| v.clone())));
                }
                i.map(|i| l.borrow_mut().remove(i));
                V::Bool(i.is_some())
            }
            ("delete_at", [i]) => index_of(int(i)?, len).map_or(V::Null, |i| l.borrow_mut().remove(i)),
            ("removeAll" | "retainAll", [v]) => {
                let v = self.items(v)?;
                let keep = name == "retainAll";
                l.borrow_mut().retain(|x| v.iter().any(|v| v.same(x)) == keep);
                V::Bool(l.borrow().len() != len)
            }
            ("removeIf" | "delete_if" | "keep_if", []) => {
                let keep = name == "keep_if";
                let v = self.filter(l, need(b)?, keep)?;
                *l.borrow_mut() = v;
                if self.ruby() {
                    this()
                } else {
                    V::Bool(l.borrow().len() != len)
                }
            }
            ("pop", []) => l.borrow_mut().pop().unwrap_or(V::Null),
            ("shift", []) => {
                if len == 0 {
                    V::Null
                } else {
                    l.borrow_mut().remove(0)
                }
            }
            ("clear", []) => {
                l.borrow_mut().clear();
                this()
            }
            ("join", l2) => {
                let sep = l2.first().map(text).transpose()?.unwrap_or_default();
                let s = l
                    .borrow()
                    .iter()
                    .map(|v| if matches!(v, V::Null) { String::new() } else { v.text() })
                    .collect::<Vec<_>>();
                self.str(s.join(&sep))?
            }
            ("reverse", []) => V::list(l.borrow().iter().rev().cloned().collect()),
            ("uniq" | "distinct" | "to_set", []) => {
                let mut out: Vec<V> = Vec::new();
                let mut seen: Vec<V> = Vec::new();
                for x in self.items(&this())? {
                    let k = b.map_or(Ok(x.clone()), |b| self.yields(b, vec![x.clone()]))?;
                    self.fuel = self.fuel.saturating_sub(seen.len() as u64);
                    self.tick()?;
                    if !seen.iter().any(|y| y.same(&k)) {
                        seen.push(k);
                        out.push(x);
                    }
                }
                V::list(out)
            }
            ("compact", []) => {
                V::list(l.borrow().iter().filter(|v| !matches!(v, V::Null)).cloned().collect())
            }
            ("flatten", _) => {
                fn flat(l: &[V], out: &mut Vec<V>, left: &mut usize, depth: usize) {
                    for v in l {
                        // Of lists that hold each other several times, all come out.
                        if *left == 0 {
                            return super::give_up();
                        }
                        *left -= 1;
                        match v {
                            V::List(l) if depth < super::DEPTH => flat(&l.borrow(), out, left, depth + 1),
                            v => out.push(v.clone()),
                        }
                    }
                }
                let mut out = Vec::new();
                flat(&l.borrow(), &mut out, &mut (self.memory / 24), 0);
                self.list(out)?
            }
            ("sort", _) => {
                let v = self.items(&this())?;
                let v = self.sorted(v, b)?;
                if self.ruby() || matches!(args, [V::Bool(true)]) {
                    return Ok(Some(V::list(v)));
                }
                // Java sorts in place, while a stream returns the result.
                *l.borrow_mut() = v;
                this()
            }
            ("sorted", _) => {
                let v = self.items(&this())?;
                V::list(self.sorted(v, b)?)
            }
            ("sum" | "average" | "getAsInt" | "getAsDouble", _) => {
                let v = self.items(&this())?;
                let mut sum = args.first().cloned().unwrap_or(V::Int(0));
                for x in v {
                    let x = b.map_or(Ok(x.clone()), |b| self.yields(b, vec![x]))?;
                    sum = self.bin(Op::Add, sum, x)?;
                }
                match name {
                    "average" if len == 0 => V::Null,
                    "average" => V::Float(sum.num().unwrap_or(0.0) / len as f64),
                    _ => sum,
                }
            }
            ("min" | "max", []) if b.is_none() => {
                let want = if name == "min" { Ordering::Less } else { Ordering::Greater };
                let mut best: Option<V> = None;
                for x in l.borrow().iter() {
                    match &best {
                        Some(b) if x.order(b).ok_or("cannot compare these")? != want => {}
                        _ => best = Some(x.clone()),
                    }
                }
                best.unwrap_or(V::Null)
            }
            ("min" | "max", []) => {
                let v = self.items(&this())?;
                let v = self.sorted(v, b)?;
                if name == "min" { v.first() } else { v.last() }.cloned().unwrap_or(V::Null)
            }
            ("zip", [o]) => {
                let o = self.items(o)?;
                let l = l.borrow();
                let z = l.iter().enumerate();
                V::list(
                    z.map(|(i, x)| V::list(vec![x.clone(), o.get(i).cloned().unwrap_or(V::Null)])).collect(),
                )
            }
            ("to_h", []) => {
                let mut m = Map::new();
                for x in self.items(&this())? {
                    let x = b.map_or(Ok(x.clone()), |b| self.yields(b, vec![x]))?;
                    let pair = self.items(&x)?;
                    let [k, v] = &pair[..] else { return Err("to_h needs pairs".into()) };
                    m.insert(key(k), v.clone());
                }
                V::map(m)
            }
            ("each_slice" | "each_cons", [n]) => {
                let n = int(n)?.max(1) as usize;
                let v = self.items(&this())?;
                let parts: Vec<V> = if name == "each_slice" {
                    v.chunks(n).map(|c| V::list(c.to_vec())).collect()
                } else {
                    v.windows(n).map(|c| V::list(c.to_vec())).collect()
                };
                let parts = self.list(parts)?;
                match b {
                    Some(b) => {
                        for x in self.items(&parts)? {
                            self.yields(b, vec![V::list(vec![x])])?;
                        }
                        this()
                    }
                    None => parts,
                }
            }
            _ => {
                let items = self.items(&this())?;
                return self.walk(items, name, args, b, this());
            }
        }))
    }

    fn filter(&mut self, l: &Shared<Vec<V>>, b: &Block, keep: bool) -> Res<Vec<V>> {
        let mut out = Vec::new();
        for x in l.borrow().clone() {
            let r = self.yields(b, vec![x.clone()])?;
            if self.truthy(&r)? == keep {
                out.push(x);
            }
        }
        Ok(out)
    }

    /// What lists and maps have in common: going through the elements with a block.
    fn walk(&mut self, items: Vec<V>, name: &str, args: &[V], b: Option<&Block>, this: V) -> Res<Option<V>> {
        const NEEDS_BLOCK: &str = " each forEach each_pair forEachOrdered map mapToInt mapToLong mapToDouble mapToObj collect boxed select filter find_all reject partition group_by sort_by min_by max_by each_with_index each_with_object each_index flat_map flatMap collect_concat find detect findFirst findAny any? anyMatch any all? allMatch every none? noneMatch count reduce inject times_map take_while drop_while sum_by find_all every_with_index filter_map each_entry ";
        if !NEEDS_BLOCK.contains(&format!(" {name} ")) {
            return Ok(None);
        }
        let mut out = Vec::new();
        let test = |run: &mut Self, x: &V| -> Res<bool> {
            match (b, args) {
                (Some(b), _) => {
                    let r = run.yields(b, vec![x.clone()])?;
                    run.truthy(&r)
                }
                (None, [v]) => {
                    let r = run.bin(Op::Case, v.clone(), x.clone())?;
                    run.truthy(&r)
                }
                _ => Ok(!matches!(x, V::Null | V::Bool(false))),
            }
        };
        Ok(Some(match name {
            "each" | "forEach" | "each_pair" | "forEachOrdered" | "each_entry" => {
                let b = need(b)?;
                for x in items {
                    match self.yields(b, vec![x]) {
                        Err(super::Stop::Break) => break,
                        r => r?,
                    };
                }
                this
            }
            "boxed" => this,
            "map" | "collect" | "mapToInt" | "mapToLong" | "mapToDouble" | "mapToObj" => {
                let b = need(b)?;
                for x in items {
                    out.push(self.yields(b, vec![x])?);
                }
                self.list(out)?
            }
            "filter_map" => {
                for x in items {
                    let v = self.yields(need(b)?, vec![x])?;
                    if self.truthy(&v)? {
                        out.push(v);
                    }
                }
                self.list(out)?
            }
            "flat_map" | "flatMap" | "collect_concat" => {
                for x in items {
                    match self.yields(need(b)?, vec![x])? {
                        V::List(l) => out.extend(l.borrow().iter().cloned()),
                        v => out.push(v),
                    }
                }
                self.list(out)?
            }
            "select" | "filter" | "find_all" | "reject" => {
                for x in items {
                    if test(self, &x)? != (name == "reject") {
                        out.push(x);
                    }
                }
                self.list(out)?
            }
            "partition" => {
                let mut no = Vec::new();
                for x in items {
                    if test(self, &x)? {
                        out.push(x);
                    } else {
                        no.push(x);
                    }
                }
                V::list(vec![V::list(out), V::list(no)])
            }
            "take_while" | "drop_while" => {
                let mut on = true;
                for x in items {
                    on = on && test(self, &x)?;
                    if on == (name == "take_while") {
                        out.push(x);
                    }
                }
                self.list(out)?
            }
            "find" | "detect" | "findFirst" | "findAny" => {
                if b.is_none() {
                    return Ok(Some(items.first().cloned().unwrap_or(V::Null)));
                }
                for x in items {
                    if test(self, &x)? {
                        return Ok(Some(x));
                    }
                }
                V::Null
            }
            "any?" | "anyMatch" | "any" => {
                for x in items {
                    if test(self, &x)? {
                        return Ok(Some(V::Bool(true)));
                    }
                }
                V::Bool(false)
            }
            "all?" | "allMatch" | "every" | "none?" | "noneMatch" => {
                let want = !name.starts_with("none");
                for x in items {
                    if test(self, &x)? != want {
                        return Ok(Some(V::Bool(false)));
                    }
                }
                V::Bool(true)
            }
            "count" => {
                let mut n = 0;
                for x in items {
                    let hit = match (b, args) {
                        (None, []) => true,
                        (None, [v]) => x.same(v),
                        _ => test(self, &x)?,
                    };
                    n += i64::from(hit);
                }
                V::Int(n)
            }
            "group_by" => {
                let mut m = Map::new();
                for x in items {
                    let k = self.yields(need(b)?, vec![x.clone()])?;
                    let e = m.entry(key(&k)).or_insert_with(|| V::list(vec![]));
                    if let V::List(l) = e {
                        l.borrow_mut().push(x);
                    }
                }
                self.grow(m.len() * 150)?;
                V::map(m)
            }
            "sort_by" | "min_by" | "max_by" => {
                for x in items {
                    let k = self.yields(need(b)?, vec![x.clone()])?;
                    out.push(V::list(vec![k, V::list(vec![x])]));
                }
                let first = |v: &V| match v {
                    V::List(l) => l.borrow()[0].clone(),
                    v => v.clone(),
                };
                let mut keyed = Vec::new();
                for p in &out {
                    let V::List(p) = p else { continue };
                    keyed.push((first(&V::List(p.clone())), first(&p.borrow()[1])));
                }
                if keyed.windows(2).any(|w| w[0].0.order(&w[1].0).is_none()) {
                    return Err("cannot compare these".into());
                }
                keyed.sort_by(|a, b| a.0.order(&b.0).unwrap_or(Ordering::Equal));
                self.fuel = self.fuel.saturating_sub(keyed.len() as u64 * 4);
                match name {
                    "sort_by" => V::list(keyed.into_iter().map(|p| p.1).collect()),
                    "min_by" => keyed.first().map_or(V::Null, |p| p.1.clone()),
                    _ => keyed.last().map_or(V::Null, |p| p.1.clone()),
                }
            }
            "each_with_index" | "each_index" => {
                for (i, x) in items.into_iter().enumerate() {
                    let i = V::Int(i as i64);
                    let a = if name == "each_index" { vec![i] } else { vec![x, i] };
                    match self.yields(need(b)?, a) {
                        Err(super::Stop::Break) => break,
                        r => r?,
                    };
                }
                this
            }
            "each_with_object" => {
                let acc = args.first().cloned().ok_or("an object is missing")?;
                for x in items {
                    self.yields(need(b)?, vec![x, acc.clone()])?;
                }
                acc
            }
            "reduce" | "inject" => {
                let (mut acc, op) = match args {
                    [] => (None, None),
                    [V::Str(s)] if b.is_none() => (None, Some(s.clone())),
                    [v] => (Some(v.clone()), None),
                    [v, V::Str(s)] => (Some(v.clone()), Some(s.clone())),
                    _ => return Ok(None),
                };
                for x in items {
                    acc = Some(match (acc, &op) {
                        (None, _) => x,
                        (Some(a), Some(op)) => {
                            let op = match &**op {
                                "+" => Op::Add,
                                "-" => Op::Sub,
                                "*" => Op::Mul,
                                "|" => Op::BitOr,
                                "&" => Op::BitAnd,
                                o => return Err(format!("operator {o} is not supported here").into()),
                            };
                            self.bin(op, a, x)?
                        }
                        (Some(a), None) => self.yields(need(b)?, vec![a, x])?,
                    });
                }
                acc.unwrap_or(V::Null)
            }
            _ => return Ok(None),
        }))
    }

    fn map_method(&mut self, m: &Shared<Map>, name: &str, args: &[V], b: Option<&Block>) -> Res<Option<V>> {
        let this = || V::Map(m.clone());
        let ruby = self.ruby();
        if !matches!(name, "get" | "put" | "containsKey" | "key?" | "getOrDefault" | "fetch" | "size") {
            super::work(m.borrow().len() / 16);
        }
        let get = |k: &V| m.borrow().get(&key(k)).cloned();
        if let Some((_, k)) = OF_SHAPES.iter().find(|(n, _)| *n == name && args.is_empty()) {
            return Ok(m.borrow().get(*k).cloned());
        }
        let entry = |(k, v): (&String, &V)| {
            V::map(
                [("key".to_string(), V::from(k.as_str())), ("value".to_string(), v.clone())]
                    .into_iter()
                    .collect(),
            )
        };
        Ok(Some(match (name, args) {
            ("get" | "[]", [k]) => get(k).unwrap_or(V::Null),
            ("getOrDefault", [k, d]) => get(k).unwrap_or_else(|| d.clone()),
            ("fetch", [k, rest @ ..]) => match (get(k), rest, b) {
                (Some(v), ..) => v,
                (_, [d], _) => d.clone(),
                (_, _, Some(b)) => self.yields(b, vec![k.clone()])?,
                _ => return Err(format!("key not found: {}", k.text()).into()),
            },
            ("dig", [k, rest @ ..]) => match (get(k), rest) {
                (None | Some(V::Null), _) => V::Null,
                (Some(v), []) => v,
                (Some(v), rest) => self.method(v, "dig", rest.to_vec(), None)?,
            },
            ("put" | "store" | "[]=", [k, v]) => {
                let old = get(k).unwrap_or(V::Null);
                self.put(&this(), k, v.clone())?;
                if ruby {
                    v.clone()
                } else {
                    old
                }
            }
            ("putIfAbsent", [k, v]) => match get(k) {
                Some(old) if !matches!(old, V::Null) => old,
                _ => {
                    self.put(&this(), k, v.clone())?;
                    V::Null
                }
            },
            ("computeIfAbsent", [k]) => match get(k) {
                Some(old) if !matches!(old, V::Null) => old,
                _ => {
                    let v = self.yields(need(b)?, vec![k.clone()])?;
                    self.put(&this(), k, v.clone())?;
                    v
                }
            },
            ("computeIfPresent" | "compute", [k]) => {
                let old = get(k).unwrap_or(V::Null);
                if name == "computeIfPresent" && matches!(old, V::Null) {
                    return Ok(Some(V::Null));
                }
                let v = self.yields(need(b)?, vec![k.clone(), old])?;
                if matches!(v, V::Null) {
                    m.borrow_mut().shift_remove(&key(k));
                } else {
                    self.put(&this(), k, v.clone())?;
                }
                v
            }
            ("merge", [k, v]) if !ruby => {
                let new = match get(k) {
                    Some(old) if !matches!(old, V::Null) => self.yields(need(b)?, vec![old, v.clone()])?,
                    _ => v.clone(),
                };
                self.put(&this(), k, new.clone())?;
                new
            }
            ("putAll" | "update" | "merge", [V::Map(o)]) => {
                let o = o.borrow().clone();
                self.grow(o.len() * 80)?;
                if name == "merge" {
                    let mut new = m.borrow().clone();
                    new.extend(o);
                    return Ok(Some(V::map(new)));
                }
                self.apart(m.id(), o.values())?;
                m.borrow_mut().extend(o);
                this()
            }
            ("remove" | "delete", [k]) => m.borrow_mut().shift_remove(&key(k)).unwrap_or(V::Null),
            ("containsKey" | "key?" | "has_key?" | "include?" | "member?", [k]) => {
                V::Bool(m.borrow().contains_key(&key(k)))
            }
            ("containsValue" | "value?" | "has_value?", [v]) => {
                V::Bool(m.borrow().values().any(|x| x.same(v)))
            }
            ("keySet" | "keys", []) => {
                let l = m.borrow().keys().map(|k| V::from(k.as_str())).collect();
                self.list(l)?
            }
            ("values", []) => {
                let l = m.borrow().values().cloned().collect();
                self.list(l)?
            }
            ("entrySet", []) => {
                self.grow(m.borrow().len() * 200)?;
                V::list(m.borrow().iter().map(entry).collect())
            }
            // An error that was caught.
            ("message" | "getMessage", []) => get(&"message".into()).unwrap_or(V::Null),
            ("backtrace", []) => V::list(vec![]),
            ("getKey", []) => get(&"key".into()).unwrap_or(V::Null),
            ("getValue", []) => get(&"value".into()).unwrap_or(V::Null),
            // What a filter of `intervals` is about.
            ("getStart" | "getEnd" | "getGaps", []) if m.borrow().contains_key("gaps") => {
                get(&name[3..].to_lowercase().as_str().into()).unwrap_or(V::Null)
            }
            // The result of `pattern.matcher(text)`.
            ("find" | "matches" | "group" | "groupCount" | "start", _)
                if !ruby && m.borrow().contains_key("match") =>
            {
                let g = get(&"match".into()).unwrap_or(V::Null);
                match (name, &g) {
                    ("matches", _) => get(&"matches".into()).unwrap_or(V::Null),
                    ("find", V::Match(g, _)) => V::Bool(!g.is_empty()),
                    _ => self.method(g, name, args.to_vec(), None)?,
                }
            }
            ("length" | "count", []) if b.is_none() && self.ruby() => V::Int(m.borrow().len() as i64),
            ("size", []) if b.is_none() => V::Int(m.borrow().len() as i64),
            ("isEmpty" | "empty?", []) => V::Bool(m.borrow().is_empty()),
            ("clear", []) => {
                m.borrow_mut().clear();
                this()
            }
            ("to_h", []) if b.is_none() => this(),
            ("key", [v]) => {
                m.borrow().iter().find(|(_, x)| x.same(v)).map_or(V::Null, |(k, _)| k.as_str().into())
            }
            ("invert", []) => V::map(m.borrow().iter().map(|(k, v)| (key(v), k.as_str().into())).collect()),
            ("compact", []) => {
                let m = m.borrow();
                V::map(
                    m.iter()
                        .filter(|(_, v)| !matches!(v, V::Null))
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect(),
                )
            }
            ("slice" | "except", ks) => {
                let ks: Vec<String> = ks.iter().map(key).collect();
                let m = m.borrow();
                let keep = m.iter().filter(|(k, _)| ks.contains(k) == (name == "slice"));
                V::map(keep.map(|(k, v)| (k.clone(), v.clone())).collect())
            }
            ("transform_values" | "transform_keys", []) => {
                let mut out = Map::new();
                for (k, v) in m.borrow().clone() {
                    if name == "transform_values" {
                        out.insert(k, self.yields(need(b)?, vec![v])?);
                    } else {
                        let k = self.yields(need(b)?, vec![k.into()])?;
                        out.insert(key(&k), v);
                    }
                }
                V::map(out)
            }
            ("each_key" | "each_value", []) => {
                for (k, v) in m.borrow().clone() {
                    self.yields(need(b)?, vec![if name == "each_key" { k.into() } else { v }])?;
                }
                this()
            }
            ("forEach", []) => {
                for (k, v) in m.borrow().clone() {
                    self.yields(need(b)?, vec![k.into(), v])?;
                }
                V::Null
            }
            ("select" | "filter" | "reject" | "delete_if" | "keep_if" | "removeIf", []) => {
                let mut out = Map::new();
                for (k, v) in m.borrow().clone() {
                    let r = self.yields(need(b)?, vec![k.as_str().into(), v.clone()])?;
                    if self.truthy(&r)? == matches!(name, "select" | "filter" | "keep_if") {
                        out.insert(k, v);
                    }
                }
                if matches!(name, "select" | "filter" | "reject") {
                    V::map(out)
                } else {
                    *m.borrow_mut() = out;
                    this()
                }
            }
            _ => {
                // A list of pairs from here on.
                let items = if ruby { self.items(&this())? } else { m.borrow().iter().map(entry).collect() };
                if matches!(name, "to_a" | "sort" | "first" | "zip" | "to_h" | "sum" | "min" | "max") {
                    let l = Shared::new(items);
                    return self.list_method(&l, name, args, b);
                }
                return self.walk(items, name, args, b, this());
            }
        }))
    }
}

fn need(b: Option<&Block>) -> Res<&Block> {
    b.ok_or_else(|| "a function is missing".into())
}
