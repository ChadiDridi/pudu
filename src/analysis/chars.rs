//! What happens to a text before it is cut into words. Where words were in the original is kept.

use std::sync::Arc;

use super::java::Regex;

/// A text, and how to get from a place in it to the place in the original, in bytes.
#[derive(Default)]
pub struct Filtered {
    pub text: String,
    /// From this place on, the original is that much further.
    shifts: Vec<(usize, isize)>,
}

impl Filtered {
    pub fn place(&self, at: usize) -> usize {
        match self.shifts.partition_point(|s| s.0 <= at) {
            0 => at,
            n => at.saturating_add_signed(self.shifts[n - 1].1),
        }
    }
}

pub type CharFilter = Arc<dyn Fn(&str) -> Filtered + Send + Sync>;

/// Writes a text anew, piece by piece.
#[derive(Default)]
struct Rewrite {
    out: Filtered,
    lost: isize,
}

impl Rewrite {
    fn copy(&mut self, s: &str) {
        self.out.text.push_str(s);
    }

    fn shift(&mut self, at: usize) {
        match self.out.shifts.last_mut() {
            Some(l) if l.0 == at => l.1 = self.lost,
            _ => self.out.shifts.push((at, self.lost)),
        }
    }

    /// What took `was` bytes is `s` now.
    fn swap(&mut self, was: usize, s: &str) {
        let start = self.out.text.len();
        self.out.text.push_str(s);
        if s.len() < was {
            self.lost += (was - s.len()) as isize;
            self.shift(start + s.len());
        }
        for i in was..s.len() {
            self.lost -= 1;
            self.shift(start + i);
        }
    }
}

/// Replaces texts by others. Of those that fit at a place, the longest one counts.
pub fn mapping(rules: Vec<(String, String)>) -> CharFilter {
    let (from, to): (Vec<_>, Vec<_>) = rules.into_iter().unzip();
    let longest = aho_corasick::AhoCorasick::builder()
        .match_kind(aho_corasick::MatchKind::LeftmostLongest)
        .build(from)
        .expect("a list of texts");
    Arc::new(move |s| {
        let (mut w, mut at) = (Rewrite::default(), 0);
        for m in longest.find_iter(s) {
            w.copy(&s[at..m.start()]);
            w.swap(m.len(), &to[m.pattern().as_usize()]);
            at = m.end();
        }
        w.copy(&s[at..]);
        w.out
    })
}

pub fn pattern(re: Regex, with: super::Replacement) -> CharFilter {
    Arc::new(move |s| {
        let (mut w, mut at) = (Rewrite::default(), 0);
        // A pattern that takes too long finds nothing more.
        for c in super::java::finds(&re, s).map_while(Result::ok) {
            let m = c.get(0).expect("the whole match");
            w.copy(&s[at..m.start()]);
            w.swap(m.end() - m.start(), &with.fill(&c));
            at = m.end();
        }
        w.copy(&s[at..]);
        w.out
    })
}

/// Elements within a line of text, which leave nothing behind. Others leave a line break.
const INLINE: [&str; 32] = [
    "a", "abbr", "acronym", "b", "basefont", "bdo", "big", "cite", "code", "dfn", "em", "font", "i", "img",
    "input", "kbd", "label", "q", "s", "samp", "select", "small", "span", "strike", "strong", "sub", "sup",
    "textarea", "tt", "u", "var", "ins",
];

/// Takes the markup out of HTML. The elements in `keep` stay as they are.
pub fn html(keep: Vec<String>) -> CharFilter {
    Arc::new(move |s| {
        let (mut w, mut at) = (Rewrite::default(), 0);
        let (b, mut gone) = (s.as_bytes(), Gone::default());
        while let Some(n) = s[at..].find(['<', '&']) {
            w.copy(&s[at..at + n]);
            at += n;
            let found = if b[at] == b'&' {
                entity(&s[at..]).map(|(len, c)| (len, c.map(String::from).unwrap_or_default()))
            } else if starts(&s[at..], "<![CDATA[") {
                // The text in it stays where it is.
                let Some(end) = gone.find(&s[at..], "]]>", 9) else {
                    w.copy("<");
                    at += 1;
                    continue;
                };
                w.swap(9, "");
                w.copy(&s[at + 9..at + end - 3]);
                w.swap(3, "");
                at += end;
                continue;
            } else {
                tag(&s[at..], &keep, &mut gone)
            };
            match found {
                Some((len, with)) => {
                    w.swap(len, &with);
                    at += len;
                }
                None => {
                    w.copy(&s[at..=at]);
                    at += 1;
                }
            }
        }
        w.copy(&s[at..]);
        w.out
    })
}

fn starts(s: &str, with: &str) -> bool {
    s.get(..with.len()).is_some_and(|p| p.eq_ignore_ascii_case(with))
}

/// The marks that do not come any more in the rest of a text, which nobody has to look for again.
#[derive(Default)]
struct Gone(Vec<&'static str>);

impl Gone {
    /// Where the first `mark` from a place on ends.
    fn find(&mut self, s: &str, mark: &'static str, from: usize) -> Option<usize> {
        if self.0.contains(&mark) {
            return None;
        }
        let found = s[from..].find(mark).map(|i| from + i + mark.len());
        if found.is_none() {
            self.0.push(mark);
        }
        found
    }
}

/// The length of the markup that a text starts with, and what stands for it.
fn tag(s: &str, keep: &[String], gone: &mut Gone) -> Option<(usize, String)> {
    if s.starts_with("<!--") {
        return Some((gone.find(s, "-->", 4)?, String::new()));
    }
    if s.starts_with("<!") {
        return Some((gone.find(s, ">", 2)?, String::new()));
    }
    if s.starts_with("<?") {
        return Some((gone.find(s, "?>", 2)?, String::new()));
    }
    let closing = s.starts_with("</");
    let rest = s[1 + usize::from(closing)..].trim_start();
    if !rest.starts_with(|c: char| c.is_alphabetic() || c == '_' || c == ':') {
        return None;
    }
    let name =
        &rest[..rest.find(|c: char| !(c.is_alphanumeric() || "-_:.".contains(c))).unwrap_or(rest.len())];
    let after = &rest[name.len()..];
    if !(after.starts_with(['>', ' ', '\t', '\r', '\n']) || after.starts_with("/>")) {
        return None;
    }
    // A `>` within quotes does not end it.
    let (mut quote, mut len) = (None, None);
    for (i, c) in s.char_indices().skip(1) {
        match quote {
            Some(q) if q == c => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '>' => {
                len = Some(i + 1);
                break;
            }
            None if c == '<' => return None,
            None => {}
        }
    }
    let len = len?;
    let name = name.to_ascii_lowercase();
    if keep.contains(&name) {
        return Some((len, s[..len].to_string()));
    }
    if !closing && (name == "script" || name == "style") && !s[..len].ends_with("/>") {
        let ends = s[len..].match_indices("</").map(|(i, _)| len + i);
        let end = ends.into_iter().find_map(|i| {
            let rest = &s[i + 2..];
            let rest = rest[..].get(name.len()..).filter(|_| starts(rest, &name))?.trim_start();
            rest.strip_prefix('>').map(|r| s.len() - r.len())
        });
        return Some((end.unwrap_or(s.len()), "\n".into()));
    }
    Some((len, if INLINE.contains(&&*name) { String::new() } else { "\n".into() }))
}

/// The length of the character reference that a text starts with, and what it stands for.
fn entity(s: &str) -> Option<(usize, Option<char>)> {
    let rest = &s[1..];
    if let Some(n) = rest.strip_prefix('#') {
        let hex = n.strip_prefix(['x', 'X']);
        let digits = hex.unwrap_or(n);
        let radix = if hex.is_some() { 16 } else { 10 };
        let len = digits.find(|c: char| !c.is_digit(radix)).unwrap_or(digits.len());
        let c = u32::from_str_radix(&digits[..len], radix)
            .ok()
            .map(|c| char::from_u32(c).unwrap_or('\u{fffd}'))?;
        let all = 2 + usize::from(hex.is_some()) + len;
        return Some((all + usize::from(s[all..].starts_with(';')), Some(c)));
    }
    let len = rest.find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(rest.len());
    let named =
        |n: &str| ENTITIES.split_ascii_whitespace().find_map(|e| e.strip_prefix(n)?.strip_prefix('='));
    let char = |v: &str| u32::from_str_radix(v, 16).ok().and_then(char::from_u32);
    if rest[len..].starts_with(';') {
        return Some((len + 2, Some(char(named(&rest[..len])?)?)));
    }
    None
}

const ENTITIES: &str = include_str!("entities.txt");
