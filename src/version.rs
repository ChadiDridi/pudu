//! Versions of software in their order: `1.9.0` is before `1.10.0`, and `2.0.0-rc.1` before `2.0.0`. This is the
//! order of semver.org, and where Elasticsearch has another one, that. What is no version comes after all others.

use std::cmp::Ordering;

use serde::{Deserialize, Serialize};

/// The text of a version, which is compared as one.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Version(pub String);

impl Ord for Version {
    fn cmp(&self, o: &Version) -> Ordering {
        order(&self.0, &o.0)
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, o: &Version) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

fn is_number(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Whether a number is written the only way there is.
fn is_plain(s: &str) -> bool {
    s == "0" || is_number(s) && !s.starts_with('0')
}

struct Parts<'a> {
    main: &'a str,
    /// What comes after the `-`, for versions before the real one.
    early: Option<&'a str>,
    /// What comes after the `+`, or nothing.
    build: &'a str,
}

impl<'a> Parts<'a> {
    /// `None` if it is no version.
    fn of(s: &'a str) -> Option<Parts<'a>> {
        let name = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        let (rest, build) = s.split_once('+').map_or((s, None), |(r, b)| (r, Some(b)));
        let (main, early) = rest.split_once('-').map_or((rest, None), |(m, e)| (m, Some(e)));
        let fine = main.split('.').all(is_plain)
            && early.is_none_or(|e| e.split('.').all(|p| name(p) && (!is_number(p) || is_plain(p))))
            && build.is_none_or(|b| b.split('.').all(name));
        fine.then_some(Parts { main, early, build: build.unwrap_or_default() })
    }
}

/// Lists of names and numbers with points between them. Numbers are before names.
fn lists(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.split('.').peekable(), b.split('.').peekable());
    loop {
        let (x, y) = match (a.next(), b.next()) {
            (Some(x), Some(y)) => (x, y),
            (x, y) => return x.is_some().cmp(&y.is_some()),
        };
        let c = match (is_number(x), is_number(y)) {
            (true, true) => (x.len(), x).cmp(&(y.len(), y)),
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            // Unlike in semver.org, `a-b` is before `a.b`: the point counts as part of the name.
            _ if x != y && y.starts_with(x) && a.peek().is_some() => b'.'.cmp(&y.as_bytes()[x.len()]),
            _ if x != y && x.starts_with(y) && b.peek().is_some() => x.as_bytes()[y.len()].cmp(&b'.'),
            _ => x.cmp(y),
        };
        if c.is_ne() {
            return c;
        }
    }
}

pub fn order(a: &str, b: &str) -> Ordering {
    match (Parts::of(a), Parts::of(b)) {
        (Some(x), Some(y)) => lists(x.main, y.main)
            .then_with(|| match (x.early, y.early) {
                (Some(p), Some(q)) => lists(p, q),
                (p, q) => p.is_none().cmp(&q.is_none()),
            })
            .then_with(|| x.build.cmp(y.build)),
        (x, y) => y.is_some().cmp(&x.is_some()).then_with(|| a.cmp(b)),
    }
}

/// Why Elasticsearch does not take a text, which for some of its numbers has not enough room.
pub fn check(s: &str) -> Result<(), String> {
    const MOST: usize = 32_766;
    if let Some(p) = Parts::of(s) {
        for n in p.main.split('.').chain(p.early.into_iter().flat_map(|e| e.split('.'))) {
            if is_number(n) && n.len() > 127 {
                return Err(format!("Groups of digits cannot be longer than 127, but found: {}", n.len()));
            }
            if is_number(n) && n.parse::<i32>().is_err() {
                return Err(format!("For input string: \"{n}\""));
            }
        }
    }
    match s.len() {
        n if n > MOST => Err(format!("bytes can be at most {MOST} in length; got {n}")),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As Elasticsearch 8.17.4 sorts them.
    #[test]
    fn in_order() {
        let l = [
            "0.1.0",
            "1-2",
            "1-10",
            "1-a-b",
            "1-a.b",
            "1",
            "1.0.0-Alpha",
            "1.0.0-alpha",
            "1.0.0-alpha+x.1",
            "1.0.0-alpha-1",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
            "1.0.0+a",
            "1.0.0+build5",
            "1.2",
            "1.2.3-1",
            "1.2.3-9",
            "1.2.3-10a",
            "1.2.3.4",
            "1.9.0",
            "1.10.0",
            "2.1.0-SNAPSHOT",
            "2.1.0",
            "10.0.0",
            "",
            "1.0.0-",
            "1.02.3",
            "1.2.3-01",
            "1.2.3-é",
            "abc",
            "v1.2.3",
        ];
        for (i, a) in l.iter().enumerate() {
            for (j, b) in l.iter().enumerate() {
                let c = if a == b { Ordering::Equal } else { i.cmp(&j) };
                assert_eq!(order(a, b), c, "{a} and {b}");
            }
        }
    }

    #[test]
    fn numbers_that_are_too_large() {
        assert!(check("2147483647.1").is_ok() && check("1+99999999999").is_ok() && check("abc").is_ok());
        assert_eq!(check("2147483648.1").unwrap_err(), "For input string: \"2147483648\"");
        assert!(check("1-99999999999").is_err() && check(&"x".repeat(32_767)).is_err());
        assert!(check(&format!("1-{}", "1".repeat(128))).unwrap_err().contains("127"));
    }
}
