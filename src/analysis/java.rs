//! Patterns as they are written for Java, as those for this crate's regular expressions.

use anyhow::{bail, Context, Result};
use fancy_regex::{Captures, RegexBuilder};

/// How often a pattern may go back in a text before it is given up.
const BACK: usize = 200_000;

/// A pattern. What Java takes for the end of a line or of a word is not what this crate does, and saying it
/// exactly is slow. Most texts need no such care.
#[derive(Clone)]
pub struct Regex {
    exact: fancy_regex::Regex,
    /// For texts in which both mean the same.
    plain: Option<fancy_regex::Regex>,
    used: Used,
}

/// What there is in a pattern that this crate sees otherwise.
#[derive(Clone, Copy, Default)]
struct Used {
    words: bool,
    lines: bool,
}

impl Regex {
    /// How many groups there are, with the whole match as the first.
    pub fn groups(&self) -> usize {
        self.exact.captures_len()
    }

    /// The one to be used for a text.
    pub fn on(&self, s: &str) -> &fancy_regex::Regex {
        let breaks = || s.contains(['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}']);
        match &self.plain {
            Some(p) if !(s.is_empty() || self.used.words && !s.is_ascii() || self.used.lines && breaks()) => {
                p
            }
            _ => &self.exact,
        }
    }
}

/// All that matches, the way Java finds it: also nothing at all right after something. A pattern that takes too
/// long ends it.
pub fn finds<'r, 't>(
    re: &'r Regex,
    s: &'t str,
) -> impl Iterator<Item = fancy_regex::Result<Captures<'t, str>>> + use<'r, 't> {
    let mut at = Some(0);
    let re = re.on(s);
    std::iter::from_fn(move || {
        let c = match re.captures_from_pos(s, at?) {
            Ok(c) => c,
            Err(e) => {
                at = None;
                return Some(Err(e));
            }
        };
        let m = c.as_ref().and_then(|c| c.get(0));
        at = m.and_then(|m| match m.start() == m.end() {
            true => s[m.end()..].chars().next().map(|c| m.end() + c.len_utf8()),
            false => Some(m.end()),
        });
        c.map(Ok)
    })
}

const SPACE: &str = r" \t\n\x0B\f\r";
const WORD: &str = "a-zA-Z0-9_";
const BLANK: &str = r" \t\x{a0}\x{1680}\x{180e}\x{2000}-\x{200a}\x{202f}\x{205f}\x{3000}";
const LINE: &str = r"\n\x0B\f\r\x{85}\x{2028}\x{2029}";

#[derive(Clone, Copy, Default)]
struct Flags {
    insensitive: bool,
    unicode: bool,
    multi: bool,
    dot_all: bool,
    unix: bool,
    literal: bool,
    comments: bool,
    classes: bool,
}

fn flags(s: &str) -> Result<Flags> {
    let mut f = Flags::default();
    for name in s.split('|').map(str::trim).filter(|n| !n.is_empty()) {
        match name.to_ascii_uppercase().as_str() {
            "CASE_INSENSITIVE" => f.insensitive = true,
            "UNICODE_CASE" => f.unicode = true,
            "MULTILINE" => f.multi = true,
            "DOTALL" => f.dot_all = true,
            "UNIX_LINES" => f.unix = true,
            "LITERAL" => f.literal = true,
            "COMMENTS" => f.comments = true,
            "UNICODE_CHAR_CLASS" | "UNICODE_CHARACTER_CLASS" => f.classes = true,
            "CANON_EQ" => bail!("the regex flag [CANON_EQ] is not supported"),
            _ => bail!("Unknown regex flag [{name}]"),
        }
    }
    Ok(f)
}

pub fn regex(pattern: &str, with: &str) -> Result<Regex> {
    let f = flags(with)?;
    let build = |p: &str| {
        let i = if f.insensitive { "(?i)" } else { "" };
        RegexBuilder::new(&format!("{i}{p}"))
            .backtrack_limit(BACK)
            .build()
            .with_context(|| format!("the pattern [{pattern}] is not valid or uses what is not supported"))
    };
    if f.literal {
        return Ok(Regex {
            exact: build(&fancy_regex::escape(pattern))?,
            plain: None,
            used: Used::default(),
        });
    }
    let (exact, used) = translate(pattern, f, false)?;
    let plain = match used.words || used.lines {
        true => Some(build(&translate(pattern, f, true)?.0)?),
        false => None,
    };
    Ok(Regex { exact: build(&exact)?, plain, used })
}

/// A class that is written as `\p{..}`, for the inside of brackets.
fn property(name: &str, not: bool) -> Result<String> {
    let posix = match name {
        "Lower" => "a-z",
        "Upper" => "A-Z",
        "ASCII" => r"\x00-\x7F",
        "Alpha" => "a-zA-Z",
        "Digit" => "0-9",
        "Alnum" => "a-zA-Z0-9",
        "Punct" => r##"!"\#$%\&'()*+,\-./:;<=>?@\[\\\]\^_`{|}\~"##,
        "Graph" => "!-~",
        "Print" => " -~",
        "Blank" => r" \t",
        "Cntrl" => r"\x00-\x1F\x7F",
        "XDigit" => "0-9a-fA-F",
        "Space" => SPACE,
        "javaLowerCase" => r"\p{Lowercase}",
        "javaUpperCase" => r"\p{Uppercase}",
        "javaWhitespace" => r"\p{Whitespace}",
        n if n.starts_with("java")
            || n.starts_with("In")
            || n.starts_with("block=")
            || n.starts_with("blk=") =>
        {
            bail!("the class [\\p{{{name}}}] is not supported in patterns")
        }
        n => {
            let n = n.strip_prefix("Is").unwrap_or(n);
            let n = ["script=", "sc=", "general_category=", "gc="]
                .iter()
                .find_map(|p| n.strip_prefix(p))
                .unwrap_or(n);
            return Ok(format!(r"\{}{{{n}}}", if not { 'P' } else { 'p' }));
        }
    };
    Ok(if not { format!("[^{posix}]") } else { posix.to_string() })
}

/// Not between the two characters that end a line on Windows.
const WHOLE: &str = r"(?<!\r(?=\n))";
const ENDS: &str = r"[\n\r\x{85}\x{2028}\x{2029}]";
/// Java takes accents for a part of the word that they are in.
const IN_WORD: &str = r"[0-9A-Za-z_\p{Mn}]";

/// `$` of a text, or `\Z`.
fn at_end(unix: bool) -> String {
    match unix {
        true => r"(?=\n?\z)".into(),
        false => format!(r"(?=(?:\r\n|{ENDS})?\z){WHOLE}"),
    }
}

/// The pattern for this crate, exact or `plain`, which is right only where words and lines are no matter.
fn translate(pattern: &str, mut f: Flags, plain: bool) -> Result<(String, Used)> {
    let l: Vec<char> = pattern.chars().collect();
    let (mut out, mut i, mut depth, mut used) = (String::new(), 0, 0, Used::default());
    // What was so before each group that is open.
    let mut groups: Vec<Flags> = Vec::new();
    while i < l.len() {
        let c = l[i];
        i += 1;
        match c {
            '\\' => {
                let Some(e) = l.get(i).copied() else {
                    bail!("Unexpected internal error in the pattern [{pattern}]")
                };
                i += 1;
                match e {
                    'b' | 'B' if depth == 0 && l.get(i) != Some(&'{') => {
                        used.words |= !f.classes;
                        out.push_str(&match (plain || f.classes, e) {
                            (true, e) => format!(r"\{e}"),
                            (_, 'b') => {
                                format!("(?:(?<={IN_WORD})(?!{IN_WORD})|(?<!{IN_WORD})(?={IN_WORD}))")
                            }
                            _ => format!("(?:(?<={IN_WORD})(?={IN_WORD})|(?<!{IN_WORD})(?!{IN_WORD}))"),
                        });
                    }
                    'Z' if depth == 0 => {
                        used.lines = true;
                        out.push_str(&if plain { r"\z".into() } else { at_end(f.unix) });
                    }
                    e => escape(e, &l, &mut i, depth > 0, &f, &mut out)?,
                }
            }
            c if f.comments && (c.is_ascii_whitespace() || c == '\x0B') => {}
            '#' if f.comments => {
                while l.get(i).is_some_and(|c| *c != '\n' && (f.unix || !matches!(c, '\r' | '\u{85}'))) {
                    i += 1;
                }
            }
            '[' => {
                depth += 1;
                out.push('[');
                if l.get(i) == Some(&'^') {
                    out.push('^');
                    i += 1;
                }
                // It closes nothing if it is the first one.
                if l.get(i) == Some(&']') {
                    out.push_str(r"\]");
                    i += 1;
                }
            }
            ']' if depth > 0 => {
                depth -= 1;
                out.push(']');
            }
            // These mean something in a class here, but not in Java.
            '-' | '~' if depth > 0 && l.get(i) == Some(&c) => {
                out.push('\\');
                out.push(c);
            }
            c if depth > 0 => out.push(c),
            '(' => {
                let old = f;
                let set = l[i..].iter().skip(1).take_while(|c| c.is_ascii_alphabetic() || **c == '-').count();
                let end = l.get(i + 1 + set);
                if l.get(i) != Some(&'?') || set == 0 || !matches!(end, Some(')' | ':')) {
                    groups.push(old);
                    out.push('(');
                    continue;
                }
                let mut on = true;
                for c in &l[i + 1..i + 1 + set] {
                    match c {
                        '-' => on = false,
                        'i' => f.insensitive = on,
                        'u' => f.unicode = on,
                        'm' => f.multi = on,
                        's' => f.dot_all = on,
                        'd' => f.unix = on,
                        'x' => f.comments = on,
                        'U' => f.classes = on,
                        _ => bail!("Unknown inline modifier in the pattern [{pattern}]"),
                    }
                }
                i += set + 2;
                let case = if f.insensitive { "i" } else { "-i" };
                if end == Some(&':') {
                    groups.push(old);
                    out.push_str(&format!("(?{case}:"));
                } else if f.insensitive != old.insensitive {
                    out.push_str(&format!("(?{case})"));
                }
            }
            ')' => {
                f = groups.pop().unwrap_or(f);
                out.push(')');
            }
            '.' => out.push_str(match (f.dot_all, f.unix) {
                (true, _) => "(?s:.)",
                (_, true) => r"[^\n]",
                _ => r"[^\n\r\x{85}\x{2028}\x{2029}]",
            }),
            '^' if f.multi => {
                used.lines = true;
                // Not after the last line, and a text without anything has no lines.
                out.push_str(&match (plain, f.unix) {
                    (true, _) => r"\A".to_string(),
                    (_, true) => r"(?!\z)(?:\A|(?<=\n))".into(),
                    _ => format!(r"(?!\z)(?:\A|(?<={ENDS}){WHOLE})"),
                });
            }
            '^' => out.push_str(r"\A"),
            '$' => {
                used.lines = true;
                out.push_str(&match (plain, f.multi, f.unix) {
                    (true, ..) => r"\z".to_string(),
                    (_, false, unix) => at_end(unix),
                    (_, _, true) => r"(?:\z|(?=\n))".into(),
                    _ => format!(r"(?:\z|(?={ENDS}){WHOLE})"),
                });
            }
            c if f.insensitive && !f.unicode && !c.is_ascii() => out.push_str(&format!("(?-i:{c})")),
            c => out.push(c),
        }
    }
    Ok((out, used))
}

fn escape(e: char, l: &[char], i: &mut usize, inside: bool, f: &Flags, out: &mut String) -> Result<()> {
    let mut class = |list: &str, not: bool| {
        out.push_str(&match (inside, not) {
            (true, false) => list.to_string(),
            (_, true) => format!("[^{list}]"),
            (false, false) => format!("[{list}]"),
        })
    };
    let hex = |i: &mut usize, n: usize| -> Result<String> {
        let s: String = l[*i..].iter().take(n).collect();
        *i += s.chars().count();
        u32::from_str_radix(&s, 16).context("Illegal hexadecimal escape sequence")?;
        Ok(s)
    };
    match e {
        'd' if f.classes => out.push_str(r"\p{Nd}"),
        'w' | 's' | 'D' | 'W' | 'S' if f.classes => {
            out.push('\\');
            out.push(e);
        }
        'd' | 'D' => class("0-9", e == 'D'),
        'w' | 'W' => class(WORD, e == 'W'),
        's' | 'S' => class(SPACE, e == 'S'),
        'h' | 'H' => class(BLANK, e == 'H'),
        'v' | 'V' => class(LINE, e == 'V'),
        'R' => out.push_str(&format!(r"(?:\r\n|[{LINE}])")),
        'Q' => {
            let end = (*i..l.len()).find(|n| l[*n..].starts_with(&['\\', 'E'])).unwrap_or(l.len());
            let text: String = l[*i..end].iter().collect();
            *i = (end + 2).min(l.len());
            out.push_str(&fancy_regex::escape(&text));
        }
        'E' => {}
        'p' | 'P' => {
            let name: String = if l.get(*i) == Some(&'{') {
                let end = (*i..l.len()).find(|n| l[*n] == '}').context("Unclosed character family")?;
                let name = l[*i + 1..end].iter().collect();
                *i = end + 1;
                name
            } else {
                let c = l.get(*i).context("Unclosed character family")?;
                *i += 1;
                c.to_string()
            };
            let class = property(&name, e == 'P')?;
            if inside
                || class.starts_with('\\') && class[1..].starts_with(['p', 'P'])
                || class.starts_with("[^")
            {
                out.push_str(&class);
            } else {
                out.push_str(&format!("[{class}]"));
            }
        }
        'u' => {
            let mut n = u32::from_str_radix(&hex(i, 4)?, 16)?;
            if (0xd800..0xdc00).contains(&n) && l[*i..].starts_with(&['\\', 'u']) {
                *i += 2;
                n = 0x10000
                    + ((n - 0xd800) << 10)
                    + (u32::from_str_radix(&hex(i, 4)?, 16)?.wrapping_sub(0xdc00) & 0x3ff);
            }
            out.push_str(&format!(r"\x{{{n:x}}}"));
        }
        'x' if l.get(*i) == Some(&'{') => out.push_str(r"\x"),
        'x' => out.push_str(&format!(r"\x{{{}}}", hex(i, 2)?)),
        '0' => {
            let most = if matches!(l.get(*i), Some('0'..='3')) { 3 } else { 2 };
            let s: String = l[*i..].iter().take(most).take_while(|c| ('0'..='7').contains(c)).collect();
            *i += s.len();
            let n = u32::from_str_radix(&s, 8).context("Illegal octal escape sequence")?;
            out.push_str(&format!(r"\x{{{n:x}}}"));
        }
        'a' => out.push_str(r"\x07"),
        'e' => out.push_str(r"\x1B"),
        'c' => {
            let c = l.get(*i).context("Illegal control escape sequence")?;
            *i += 1;
            out.push_str(&format!(r"\x{{{:x}}}", *c as u32 ^ 64));
        }
        't' | 'n' | 'r' | 'f' | 'A' | 'z' | 'G' | 'k' | '1'..='9' => {
            out.push('\\');
            out.push(e);
        }
        c if c.is_ascii_alphabetic() => bail!("Illegal/unsupported escape sequence [\\{c}]"),
        c if inside => {
            if c.is_ascii() {
                out.push('\\');
            }
            out.push(c);
        }
        c => out.push_str(&fancy_regex::escape(&c.to_string())),
    }
    Ok(())
}
