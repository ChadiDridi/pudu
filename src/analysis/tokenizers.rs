//! Cuts texts into words. Each stream ends with a token that says where the text did.

use std::sync::{Arc, LazyLock};

use super::regexp::Regexp;
use super::{Token, Words, END};

pub type Tokenizer = Arc<dyn for<'a> Fn(&'a str) -> Words<'a> + Send + Sync>;

/// Characters of some kind, from a class of a regular expression.
pub struct Class(Vec<(char, char)>);

impl Class {
    pub fn new(class: &str) -> Class {
        match regex_syntax::parse(class).map(regex_syntax::hir::Hir::into_kind) {
            Ok(regex_syntax::hir::HirKind::Class(regex_syntax::hir::Class::Unicode(c))) => {
                Class(c.iter().map(|r| (r.start(), r.end())).collect())
            }
            _ => unreachable!("[{class}] is a class"),
        }
    }

    pub fn has(&self, c: char) -> bool {
        let i = self.0.partition_point(|r| r.1 < c);
        self.0.get(i).is_some_and(|r| r.0 <= c)
    }
}

macro_rules! classes {
    ($($name:ident = $class:literal;)*) => {
        $(static $name: LazyLock<Class> = LazyLock::new(|| Class::new($class));)*
    };
}

classes! {
    LETTER = r"\p{L}";
    DIGIT = r"\p{Nd}";
    PUNCTUATION = r"\p{P}";
    SYMBOL = r"[\p{Sc}\p{Sm}\p{So}]";
    // The kinds of characters that the rules for words in Annex 29 of Unicode tell apart.
    ALETTER = r"\p{wb=ALetter}";
    HEBREW = r"\p{wb=Hebrew_Letter}";
    KATAKANA = r"[\p{wb=Katakana}\p{sc=Katakana}--\p{Mn}]";
    NUMERIC = r"[\p{wb=Numeric}[\x{ff10}-\x{ff19}]]";
    EXTEND = r"[\p{wb=Extend}\p{wb=Format}\p{wb=ZWJ}]";
    JOINER = r"\p{wb=ExtendNumLet}";
    HAN = r"\p{sc=Han}";
    HIRAGANA = r"[\p{sc=Hiragana}--\p{Mn}]";
    HANGUL = r"[\p{sc=Hangul}&&\p{wb=ALetter}]";
    // Scripts of South East Asia, whose words nothing separates.
    COMPLEX = r"[[\p{sc=Thai}\p{sc=Lao}\p{sc=Khmer}\p{sc=Myanmar}\p{sc=Tai_Le}\p{sc=New_Tai_Lue}\p{sc=Tai_Tham}\p{sc=Tai_Viet}\p{sc=Ahom}]&&[\p{L}\p{M}]]";
    PICTURE = r"\p{Extended_Pictographic}";
    MODIFIER = r"\p{Emoji_Modifier}";
}

pub fn is_letter(c: char) -> bool {
    if c.is_ascii() {
        c.is_ascii_alphabetic()
    } else {
        LETTER.has(c)
    }
}

pub fn is_digit(c: char) -> bool {
    if c.is_ascii() {
        c.is_ascii_digit()
    } else {
        DIGIT.has(c)
    }
}

/// What Java takes for a space, which are not those that hold words together.
pub fn is_space(c: char) -> bool {
    match c {
        '\t'..='\r' | '\x1c'..='\x1f' | ' ' => true,
        '\u{a0}' | '\u{2007}' | '\u{202f}' | '\u{85}' => false,
        c => !c.is_ascii() && c.is_whitespace(),
    }
}

pub fn is_punctuation(c: char) -> bool {
    PUNCTUATION.has(c)
}

pub fn is_symbol(c: char) -> bool {
    SYMBOL.has(c)
}

/// The length of a text as Java counts it.
pub fn units(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.chars().map(char::len_utf16).sum()
    }
}

fn token(text: &str, start: usize, end: usize, kind: &'static str) -> Token {
    Token { text: text[start..end].to_string(), start, end, inc: 1, len: 1, kind, keyword: false }
}

/// A stream of what `next` finds, given the place to go on from.
fn stream<'a>(text: &'a str, mut next: impl FnMut(&mut usize) -> Option<Token> + 'a) -> Words<'a> {
    let (mut at, mut over) = (0, false);
    Box::new(std::iter::from_fn(move || {
        if over {
            return None;
        }
        Some(next(&mut at).unwrap_or_else(|| {
            over = true;
            Token { start: text.len(), end: text.len(), kind: END, ..Token::default() }
        }))
    }))
}

/// The whole text is one word.
pub fn keyword() -> Tokenizer {
    Arc::new(|s| {
        stream(s, move |at| {
            // Also if it is empty, but only once.
            let first = std::mem::replace(at, s.len() + 1) == 0;
            first.then(|| token(s, 0, s.len(), "word"))
        })
    })
}

pub fn whitespace() -> Tokenizer {
    runs(255, |c| !is_space(c))
}

/// Words are made of the characters that `is` accepts. After `most` of them a new one starts.
pub fn runs(most: usize, is: impl Fn(char) -> bool + Send + Sync + 'static) -> Tokenizer {
    let is = Arc::new(is);
    Arc::new(move |s| {
        let is = is.clone();
        stream(s, move |at| {
            let start = *at + s[*at..].find(|c| is(c))?;
            let (mut end, mut n) = (start, 0);
            for c in s[start..].chars().take_while(|c| is(*c)) {
                end += c.len_utf8();
                n += c.len_utf16();
                if n >= most {
                    break;
                }
            }
            *at = end;
            Some(token(s, start, end, "word"))
        })
    })
}

/// All pieces of `min` to `max` characters, or only those at the start of a word.
pub fn grams(
    min: usize,
    max: usize,
    edges: bool,
    is: impl Fn(char) -> bool + Send + Sync + 'static,
) -> Tokenizer {
    let is = Arc::new(is);
    Arc::new(move |s| {
        let is = is.clone();
        let (mut size, mut word) = (min, false);
        stream(s, move |at| loop {
            let first = s[*at..].chars().next()?;
            let mut end = Some(*at);
            if !is(first) || edges && word {
                end = None;
            } else {
                let mut l = s[*at..].chars();
                for _ in 0..size {
                    end = l.next().filter(|c| is(*c)).and_then(|c| Some(end? + c.len_utf8()));
                }
            }
            match end.filter(|_| size <= max) {
                Some(end) => {
                    size += 1;
                    return Some(token(s, *at, end, "word"));
                }
                None => {
                    word = is(first);
                    size = min;
                    *at += first.len_utf8();
                }
            }
        })
    })
}

/// What is between the matches of a pattern, or one of its groups.
pub fn pattern(re: super::java::Regex, group: Option<usize>) -> Tokenizer {
    Arc::new(move |s| {
        let re = re.clone();
        let mut from = 0;
        stream(s, move |at| loop {
            let found =
                if from > s.len() { None } else { re.on(s).captures_from_pos(s, from).ok().flatten() };
            let Some(c) = found else {
                let start = std::mem::replace(at, s.len());
                from = s.len() + 1;
                return (group.is_none() && start < s.len()).then(|| token(s, start, s.len(), "word"));
            };
            let m = c.get(0)?;
            from = m.end();
            if m.start() == m.end() {
                from += s[from..].chars().next().map_or(1, char::len_utf8);
            }
            let (start, end) = match group {
                None => (std::mem::replace(at, m.end()), m.start()),
                Some(g) => c.get(g).map_or((0, 0), |g| (g.start(), g.end())),
            };
            if start < end {
                return Some(token(s, start, end, "word"));
            }
        })
    })
}

/// The matches of a pattern, or what is between them.
pub fn simple(re: Regexp, split: bool) -> Tokenizer {
    let re = Arc::new(re);
    Arc::new(move |s| {
        let re = re.clone();
        stream(s, move |at| {
            let mut start = *at;
            while let Some(c) = s[*at..].chars().next() {
                let from = *at;
                match re.longest(s, from) {
                    Some(end) => {
                        *at = end;
                        match split {
                            false => return Some(token(s, from, end, "word")),
                            true if start < from => return Some(token(s, start, from, "word")),
                            true => start = end,
                        }
                    }
                    None => *at += c.len_utf8(),
                }
            }
            (split && start < *at).then(|| token(s, start, *at, "word"))
        })
    })
}

/// A path and all those above it, or with `reverse` below it.
pub fn path(delimiter: char, replacement: char, skip: usize, reverse: bool) -> Tokenizer {
    Arc::new(move |s| {
        let mut l = Vec::new();
        if reverse {
            let mut places = vec![0];
            places.extend(s.match_indices(delimiter).map(|(i, d)| i + d.len()));
            if places.last().is_some_and(|p| *p < s.len()) {
                places.push(s.len());
            }
            let n = places.len().saturating_sub(skip + 1);
            l.extend(places[..n].iter().map(|p| (*p, places[n])));
        } else {
            let first = s.chars().next().map_or(0, char::len_utf8);
            let mut places = s[first..].match_indices(delimiter).map(|(i, _)| first + i);
            let start = if skip == 0 { Some(0) } else { places.nth(skip - 1) };
            if let Some(start) = start.filter(|_| !s.is_empty()) {
                l.extend(places.map(|p| (start, p)));
                l.push((start, s.len()));
            }
        }
        let mut l = l.into_iter().enumerate();
        stream(s, move |_| {
            let (i, (start, end)) = l.next()?;
            let text = s[start..end].replace(delimiter, replacement.encode_utf8(&mut [0; 4]));
            Some(Token { text, start, end, inc: u32::from(i == 0), len: 1, kind: "word", keyword: false })
        })
    })
}

/// The words of a text by the rules of Unicode.
pub fn standard(most: usize) -> Tokenizer {
    Arc::new(move |s| {
        stream(s, move |at| {
            let (start, end, kind) = word(s, *at, most)?;
            *at = end;
            Some(token(s, start, end, kind))
        })
    })
}

/// What matters of a character within a word.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Part {
    Letter,
    Hebrew,
    Digit,
    Katakana,
    Joiner,
    /// Between letters, between digits, between both.
    MidLetter,
    MidNumber,
    Mid,
    Quotes,
    Extend,
    Other,
}

fn part(c: char) -> Part {
    match c {
        'a'..='z' | 'A'..='Z' => Part::Letter,
        '0'..='9' => Part::Digit,
        '_' => Part::Joiner,
        '.' | '\'' | '\u{2018}' | '\u{2019}' | '\u{2024}' | '\u{fe52}' | '\u{ff07}' | '\u{ff0e}' => Part::Mid,
        ':' | '\u{b7}' | '\u{387}' | '\u{55f}' | '\u{5f4}' | '\u{2027}' | '\u{fe13}' | '\u{fe55}'
        | '\u{ff1a}' => Part::MidLetter,
        ',' | ';' | '\u{37e}' | '\u{589}' | '\u{60c}' | '\u{60d}' | '\u{66c}' | '\u{7f8}' | '\u{2044}'
        | '\u{fe10}' | '\u{fe14}' | '\u{fe50}' | '\u{fe54}' | '\u{ff0c}' | '\u{ff1b}' => Part::MidNumber,
        '"' => Part::Quotes,
        c if c.is_ascii() => Part::Other,
        c if ALETTER.has(c) => Part::Letter,
        c if EXTEND.has(c) => Part::Extend,
        c if HEBREW.has(c) => Part::Hebrew,
        c if NUMERIC.has(c) => Part::Digit,
        c if KATAKANA.has(c) => Part::Katakana,
        c if JOINER.has(c) => Part::Joiner,
        _ => Part::Other,
    }
}

/// The end of a word of at most `most` plain letters and digits, if there is nothing around it that could belong
/// to it.
fn run(b: &[u8], at: usize, most: usize) -> Option<usize> {
    let plain = |i: usize| b.get(i).is_some_and(u8::is_ascii_alphanumeric);
    if !plain(at) {
        return None;
    }
    let end = (at + 1..=at + most).find(|i| !plain(*i))?;
    let apart = |i: usize| b.get(i).is_none_or(|c| c.is_ascii() && *c != b'_');
    let ends = match b.get(end) {
        Some(b'.' | b',' | b':' | b';' | b'\'' | b'"') => apart(end + 1) && !plain(end + 1),
        _ => apart(end),
    };
    ends.then_some(end)
}

/// The next word from a place on: where it starts and ends, and its kind.
pub fn word(s: &str, from: usize, most: usize) -> Option<(usize, usize, &'static str)> {
    let b = s.as_bytes();
    let mut at = from;
    loop {
        // Nearly all of nearly all texts goes this way.
        while at < b.len() && b[at].is_ascii() && !b[at].is_ascii_alphanumeric() && b[at] != b'_' {
            if b.get(at + 1).is_some_and(|n| !n.is_ascii()) && matches!(b[at], b'#' | b'*') {
                break;
            }
            at += 1;
        }
        if let Some(end) = run(b, at, most) {
            let digits = b[at..end].iter().all(u8::is_ascii_digit);
            return Some((at, end, if digits { "<NUM>" } else { "<ALPHANUM>" }));
        }
        let c = s[at..].chars().next()?;
        // No more than what can matter, as a text can be one endless word.
        let mut far = s.len().min(at.saturating_add(most.saturating_add(64).saturating_mul(4)));
        while !s.is_char_boundary(far) {
            far += 1;
        }
        if let Some((mut end, mut kind)) = special(&s[..far], at, c) {
            if units(&s[at..end]) > most {
                // Only so much of it is looked at.
                let (mut n, mut cut) = (0, at);
                for c in s[at..end].chars() {
                    n += c.len_utf16();
                    if n > most {
                        break;
                    }
                    cut += c.len_utf8();
                }
                match (cut > at).then(|| special(&s[..cut], at, c)).flatten() {
                    Some(found) => (end, kind) = found,
                    None => {
                        at += c.len_utf8();
                        continue;
                    }
                }
            }
            if kind == "<EMOJI>" && part(c) == Part::Letter {
                if let Some(longer) = common(s, at, most).filter(|l| l.0 > end) {
                    (end, kind) = longer;
                }
            }
            return Some((at, end, kind));
        }
        if let Some((end, kind)) = common(s, at, most) {
            return Some((at, end, kind));
        }
        at += c.len_utf8();
    }
}

/// A word made of letters and digits.
fn common(s: &str, start: usize, most: usize) -> Option<(usize, &'static str)> {
    let mut l = s[start..].char_indices().map(|(i, c)| (start + i, c));
    let (_, first) = l.next()?;
    let mut last = part(first);
    if matches!(
        last,
        Part::Extend | Part::Other | Part::Quotes | Part::Mid | Part::MidLetter | Part::MidNumber
    ) {
        return None;
    }
    let mut n = first.len_utf16();
    let mut end = start + first.len_utf8();
    let is_hangul = |c: char| !c.is_ascii() && HANGUL.has(c);
    let (mut letters, mut content) = (last == Part::Letter || last == Part::Hebrew, last != Part::Joiner);
    let (mut hangul, mut katakana) = (is_hangul(first), last == Part::Katakana);
    // What may be in the middle of a word, but not at its end: its place, and whether it is a quote.
    let mut mid: Option<(Part, char)> = None;
    let letter = |p: Part| matches!(p, Part::Letter | Part::Hebrew);
    // A word that is only held together by the character before cannot start with a joiner alone.
    for (i, c) in l {
        let size = c.len_utf16();
        if n + size > most {
            break;
        }
        let p = part(c);
        if p == Part::Extend {
            n += size;
            if mid.is_none() {
                end = i + c.len_utf8();
            }
            continue;
        }
        let fits = match (last, mid, p) {
            (a, None, b) if letter(a) && letter(b) => true,
            (a, None, Part::Digit) => letter(a) || matches!(a, Part::Digit | Part::Joiner),
            (Part::Digit | Part::Joiner, None, b) if letter(b) => true,
            (Part::Katakana | Part::Joiner, None, Part::Katakana) => true,
            (_, None, Part::Joiner) => true,
            (a, Some((Part::Mid | Part::MidLetter, _)), b) if letter(a) && letter(b) => true,
            (Part::Hebrew, Some((Part::Quotes, _)), Part::Hebrew) => true,
            (Part::Digit, Some((Part::Mid | Part::MidNumber, _)), Part::Digit) => true,
            _ => false,
        };
        if fits {
            letters |= letter(p);
            content |= p != Part::Joiner;
            hangul &= mid.is_none() && is_hangul(c);
            katakana &= p == Part::Katakana;
            (last, mid) = (p, None);
            n += size;
            end = i + c.len_utf8();
            continue;
        }
        let could = match (last, p) {
            (a, Part::Mid) => letter(a) || a == Part::Digit,
            (a, Part::MidLetter) => letter(a),
            (Part::Digit, Part::MidNumber) => true,
            (Part::Hebrew, Part::Quotes) => true,
            _ => false,
        };
        if mid.is_some() || !could {
            break;
        }
        if last == Part::Hebrew && (c == '\'' || c == '\u{ff07}') {
            // One such mark belongs to the word even at its end.
            end = i + c.len_utf8();
        }
        n += size;
        mid = Some((p, c));
    }
    if !content {
        return None;
    }
    let kind = match () {
        _ if hangul => "<HANGUL>",
        _ if katakana => "<KATAKANA>",
        _ if letters || last == Part::Katakana => "<ALPHANUM>",
        _ => "<NUM>",
    };
    Some((end, kind))
}

/// Words of scripts without spaces, and pictures.
fn special(s: &str, at: usize, c: char) -> Option<(usize, &'static str)> {
    let next = |i: usize| s[i..].chars().next();
    let extended = |mut i: usize| {
        while let Some(c) = next(i).filter(|c| !c.is_ascii() && EXTEND.has(*c)) {
            i += c.len_utf8();
        }
        i
    };
    let after = at + c.len_utf8();
    if c.is_ascii() {
        // Keys of a telephone.
        if !matches!(c, '0'..='9' | '#' | '*') || s.as_bytes().get(after).is_none_or(u8::is_ascii) {
            return None;
        }
        let i = if next(after) == Some('\u{fe0f}') { after + 3 } else { after };
        return (next(i) == Some('\u{20e3}')).then(|| (extended(i + 3), "<EMOJI>"));
    }
    if c == '\u{200d}' {
        let (end, kind) = next(after).filter(|c| PICTURE.has(*c)).and_then(|c| special(s, after, c))?;
        return Some((end, kind));
    }
    if HAN.has(c) && !EXTEND.has(c) {
        return Some((extended(after), "<IDEOGRAPHIC>"));
    }
    if HIRAGANA.has(c) {
        return Some((extended(after), "<HIRAGANA>"));
    }
    if COMPLEX.has(c) {
        let mut end = extended(after);
        while let Some(c) = next(end).filter(|c| COMPLEX.has(*c)) {
            end = extended(end + c.len_utf8());
        }
        return Some((end, "<SOUTHEAST_ASIAN>"));
    }
    let flag = |c: char| ('\u{1f1e6}'..='\u{1f1ff}').contains(&c);
    if flag(c) {
        let i = extended(after);
        let second = next(i).filter(|c| flag(*c))?;
        return Some((extended(i + second.len_utf8()), "<EMOJI>"));
    }
    if PICTURE.has(c) {
        let modified = |mut i: usize| loop {
            let j = extended(i);
            match next(j).filter(|c| MODIFIER.has(*c)) {
                Some(m) => i = j + m.len_utf8(),
                None => return j,
            }
        };
        let mut end = modified(after);
        while s[..end].ends_with('\u{200d}') {
            match next(end).filter(|c| PICTURE.has(*c)) {
                Some(c) => end = modified(end + c.len_utf8()),
                None => break,
            }
        }
        return Some((end, "<EMOJI>"));
    }
    None
}
