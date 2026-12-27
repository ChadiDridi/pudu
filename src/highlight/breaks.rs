//! Where words and sentences end, by the rules that Java has for it when it knows no language. They are older
//! than those of Unicode, and were found by asking for the breaks in some 60,000 short texts.

use std::sync::LazyLock;

use crate::analysis::Class;

macro_rules! classes {
    ($($name:ident = $class:literal;)*) => {
        $(static $name: LazyLock<Class> = LazyLock::new(|| Class::new($class));)*
    };
}

classes! {
    SPACE = r"\p{Zs}";
    LETTER = r"[\p{L}\p{Mc}]";
    LOWER = r"\p{Ll}";
    NUMBER = r"\p{N}";
    MARK = r"[\p{Mn}\p{Me}]";
    FORMAT = r"\p{Cf}";
    DASH = r"[\p{Pd}\p{Pc}]";
    MONEY = r"\p{Sc}";
    CLOSING = r"[\p{Pe}\p{Pf}]";
}

/// What a character is for the rules about words.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Space,
    Return,
    Line,
    Letter,
    Number,
    Ideograph,
    Hiragana,
    Katakana,
    /// What goes with both kinds of kana.
    Kana,
    /// Holds two letters or two numbers together.
    Quote,
    /// Holds two letters together.
    Dash,
    /// Holds two numbers together.
    Comma,
    /// May come before a number.
    Before,
    /// May come after a number.
    After,
    /// Ends a word of Devanagari.
    Danda,
    /// Belongs to the character before it, whatever that is.
    Joined,
    /// Belongs to the character before it.
    Mark,
    Other,
}

fn kind(c: char) -> Kind {
    match c {
        '\n' | '\x0b' | '\x0c' | '\u{2028}' | '\u{2029}' => Kind::Line,
        '\r' => Kind::Return,
        '\t' | ' ' => Kind::Space,
        'a'..='z' | 'A'..='Z' => Kind::Letter,
        '0'..='9' => Kind::Number,
        '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '々' => Kind::Ideograph,
        '\u{3041}'..='\u{3094}' | 'ゝ' | 'ゞ' => Kind::Hiragana,
        '\u{30a1}'..='\u{30fa}' | 'ヽ' | 'ヾ' => Kind::Katakana,
        'ー' | '\u{309b}' | '\u{309c}' | '・' => Kind::Kana,
        '.' | '\'' | '"' => Kind::Quote,
        ',' | '\u{66b}' => Kind::Comma,
        '%' | '&' | '¢' | '٪' | '‰' | '‱' => Kind::After,
        '।' | '॥' => Kind::Danda,
        '\u{ad}' | '\u{2027}' | '-' | '_' => Kind::Dash,
        '#' => Kind::Before,
        '\u{3099}' | '\u{309a}' => Kind::Joined,
        c if c.is_ascii() => match MONEY.has(c) {
            true => Kind::Before,
            false => Kind::Other,
        },
        c if DASH.has(c) => Kind::Dash,
        c if FORMAT.has(c) => Kind::Joined,
        c if MARK.has(c) => Kind::Mark,
        c if LETTER.has(c) => Kind::Letter,
        c if NUMBER.has(c) => Kind::Number,
        c if SPACE.has(c) => Kind::Space,
        c if MONEY.has(c) => Kind::Before,
        _ => Kind::Other,
    }
}

/// A character with the marks that belong to it.
struct Sign {
    kind: Kind,
    start: usize,
    dot: bool,
    marked: bool,
}

/// All places where a word starts or ends, with both ends of the text.
pub fn words(text: &str) -> Vec<usize> {
    use Kind::*;
    let mut l: Vec<Sign> = Vec::new();
    // What there is to join before the first character goes with that.
    let mut from = None;
    for (i, c) in text.char_indices() {
        let k = kind(c);
        match l.last_mut() {
            Some(_) if k == Joined => {}
            Some(b)
                if k == Mark
                    && !matches!(b.kind, Line | Return)
                    && !text[b.start..].starts_with('\u{ad}') =>
            {
                b.marked = true;
            }
            None if k == Joined => from = from.or(Some(i)),
            _ => l.push(Sign { kind: k, start: from.take().unwrap_or(i), dot: c == '.', marked: false }),
        }
    }
    let at = |i: usize| l.get(i).map(|s| s.kind);
    let (mut out, mut i) = (vec![0], 0);
    while i < l.len() {
        let first = &l[i];
        let mut k = first.kind;
        i += 1;
        match k {
            Space | Return | Line => {
                while at(i - 1) == Some(Space) && matches!(at(i), Some(Space | Return | Line)) {
                    i += 1;
                }
                if at(i - 1) == Some(Return) && at(i) == Some(Line) {
                    i += 1;
                }
            }
            Ideograph => {
                while at(i) == Some(Ideograph) && !l[i - 1].marked {
                    i += 1;
                }
            }
            Hiragana | Katakana | Kana => {
                while let Some(next @ (Hiragana | Katakana | Kana)) = at(i).filter(|_| !l[i - 1].marked) {
                    if next != Kana && k != Kana && next != k {
                        break;
                    }
                    if next != Kana {
                        k = next;
                    }
                    i += 1;
                }
            }
            _ => {
                if (k == Before || first.dot) && !first.marked && at(i) == Some(Number) {
                    k = Number;
                    i += 1;
                }
                loop {
                    match (at(i - 1), at(i), at(i + 1)) {
                        _ if !matches!(k, Letter | Number) => break,
                        (_, Some(Letter | Number), _) => i += 1,
                        (Some(Letter), Some(Quote | Dash), Some(Letter)) => i += 2,
                        (Some(Number), Some(Quote | Comma), Some(Number)) => i += 2,
                        (Some(Number), Some(After), _) | (Some(Letter), Some(Danda), _) => {
                            i += 1;
                            break;
                        }
                        _ => break,
                    }
                }
            }
        }
        out.push(l.get(i).map_or(text.len(), |s| s.start));
    }
    if out.last() != Some(&text.len()) {
        out.push(text.len());
    }
    out
}

/// What a character is for the rules about sentences.
#[derive(Clone, Copy, PartialEq)]
enum Part {
    /// May end a sentence.
    Dot,
    /// Ends a sentence.
    End,
    /// Ends a sentence, and does not go with others that do.
    Danda,
    Paragraph,
    Quote,
    Closing,
    Space,
    Lower,
    /// Another letter.
    Upper,
    /// What no sentence starts with.
    Never,
    Nothing,
    /// What comes before the first letter of a sentence.
    Opening,
}

fn part(c: char) -> Part {
    match c {
        '.' | '．' => Part::Dot,
        '!' | '?' | '。' | '！' | '？' => Part::End,
        '।' | '॥' => Part::Danda,
        '\u{2029}' => Part::Paragraph,
        '\'' | '"' => Part::Quote,
        '\t'..='\r' | ' ' | '\u{2028}' => Part::Space,
        'a'..='z' => Part::Lower,
        'A'..='Z' => Part::Upper,
        '0'..='9' | ',' => Part::Never,
        ')' | ']' | '}' => Part::Closing,
        c if c.is_ascii() => Part::Opening,
        c if LOWER.has(c) => Part::Lower,
        c if LETTER.has(c) => Part::Upper,
        c if MARK.has(c) || FORMAT.has(c) => Part::Nothing,
        c if NUMBER.has(c) => Part::Never,
        c if CLOSING.has(c) => Part::Closing,
        c if SPACE.has(c) => Part::Space,
        _ => Part::Opening,
    }
}

/// All places where a sentence starts or ends, with both ends of the text.
pub fn sentences(text: &str) -> Vec<usize> {
    use Part::*;
    let mut out = vec![0];
    let mut l = text.char_indices().map(|(i, c)| (i, part(c))).peekable();
    while let Some((_, k)) = l.next() {
        let end = match k {
            Paragraph => true,
            Danda => {
                while l.next_if(|p| matches!(p.1, Space | Nothing)).is_some() {}
                true
            }
            Dot | End => {
                let (mut sure, mut last, mut closed) = (k == End, k, None);
                while let Some((i, k)) = l.next_if(|p| matches!(p.1, Dot | End | Closing | Quote | Nothing)) {
                    sure |= k == End;
                    last = k;
                    closed = if matches!(k, Closing | Quote) { closed.or(Some(i)) } else { None };
                }
                let mut spaces = 0;
                while let Some((_, k)) = l.next_if(|p| matches!(p.1, Space | Nothing)) {
                    spaces += usize::from(k == Space);
                }
                // What follows says whether that was more than the end of an abbreviation.
                sure || {
                    let here = l.peek().map_or(text.len(), |p| p.0);
                    let mut rest = text[here..].chars().map(part);
                    let mut signs = 0;
                    let next = rest.find(|p| {
                        let more = matches!(p, Opening | Quote | Nothing);
                        signs += usize::from(more);
                        !more
                    });
                    let opened = signs > 0;
                    match next {
                        Some(Upper | Danda) if spaces > 0 => true,
                        Some(Upper | Lower | Danda) => opened || spaces > 1 || last == Quote && spaces == 0,
                        // After more than one space a single sign is enough for Java, which then does not
                        // take brackets to be part of what they close.
                        _ if spaces > 1 && signs == 1 && closed.is_some() => {
                            out.extend(closed);
                            false
                        }
                        _ => spaces > 1 && signs == 1,
                    }
                }
            }
            _ => false,
        };
        if let Some((i, _)) = l.peek().filter(|_| end) {
            out.push(*i);
        }
    }
    if !text.is_empty() {
        out.push(text.len());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn where_sentences_end() {
        for l in [
            &["One. ", "Two! ", "Three? ", "four"][..],
            &["It costs 3.14 in all. ", "Yes"],
            &["the end of. the line, Mr. ", "Smith"],
            &["\"Quoted.\" ", "After"],
            &["(In it.) ", "Next"],
            &["over a line\nand another.\n", "End"],
            &["東京。", "京都"],
            &["wi.  ", "(Two) more"],
            &["wi.  ", "👍 more"],
            &[],
        ] {
            let text = l.concat();
            let own: Vec<&str> = sentences(&text).windows(2).map(|w| &text[w[0]..w[1]]).collect();
            assert_eq!(own, l, "{:?}", sentences(&text));
        }
    }
}
