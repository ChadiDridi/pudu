//! Patterns as they are written for Java, as those for this crate's regular expressions.

use anyhow::{bail, Context, Result};
use fancy_regex::{Regex, RegexBuilder};

/// How often a pattern may go back in a text before it is given up.
const BACK: usize = 200_000;

const SPACE: &str = r" \t\n\x0B\f\r";
const WORD: &str = "a-zA-Z0-9_";
const BLANK: &str = r" \t\x{a0}\x{1680}\x{180e}\x{2000}-\x{200a}\x{202f}\x{205f}\x{3000}";
const LINE: &str = r"\n\x0B\f\r\x{85}\x{2028}\x{2029}";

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
    let mut f = Flags {
        insensitive: false,
        unicode: false,
        multi: false,
        dot_all: false,
        unix: false,
        literal: false,
        comments: false,
        classes: false,
    };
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
    let p = if f.literal { fancy_regex::escape(pattern).into_owned() } else { translate(pattern, &f)? };
    let on = [(f.insensitive, 'i'), (f.multi, 'm'), (f.dot_all, 's'), (f.comments, 'x')];
    let on: String = on.iter().filter(|(on, _)| *on).map(|(_, c)| *c).collect();
    let p = if on.is_empty() { p } else { format!("(?{on}){p}") };
    RegexBuilder::new(&p)
        .backtrack_limit(BACK)
        .build()
        .with_context(|| format!("the pattern [{pattern}] is not valid or uses what is not supported"))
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

fn translate(pattern: &str, f: &Flags) -> Result<String> {
    let l: Vec<char> = pattern.chars().collect();
    let (mut out, mut i, mut depth) = (String::new(), 0, 0);
    // A flag in the pattern itself says that a dot is everything.
    let dot_all = f.dot_all || pattern.contains("(?s") || pattern.contains("(?is");
    while i < l.len() {
        let c = l[i];
        i += 1;
        match c {
            '\\' => {
                let Some(e) = l.get(i).copied() else {
                    bail!("Unexpected internal error in the pattern [{pattern}]")
                };
                i += 1;
                escape(e, &l, &mut i, depth > 0, f, &mut out)?;
            }
            '[' => {
                depth += 1;
                out.push('[');
                if l.get(i) == Some(&'^') {
                    out.push('^');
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
            '.' if depth == 0 && !dot_all => {
                out.push_str(if f.unix { r"[^\n]" } else { r"[^\n\r\x{85}\x{2028}\x{2029}]" })
            }
            c => out.push(c),
        }
    }
    Ok(out)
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
        'Z' => out.push_str(r"(?=(?:\r\n|[\n\r\x{85}\x{2028}\x{2029}])?\z)"),
        'b' if !f.classes => out.push_str(r"(?-u:\b)"),
        'B' if !f.classes => out.push_str(r"(?-u:\B)"),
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
