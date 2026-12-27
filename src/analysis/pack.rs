//! How the words of a text get into the index. Tantivy has one tokenizer for all paths of a JSON field,
//! but each path here has an analyzer of its own. So texts are cut into words before Tantivy sees them,
//! and written into a text again that its tokenizer only has to read.
//!
//! For each word there is how many places it is after the one before, how long it is, and the word.
//! Numbers are written with 6 bits in each byte, which all are ASCII, the first ones first.

use tantivy::tokenizer::{TextAnalyzer, Token as Term, TokenStream, Tokenizer};

use std::borrow::Cow;
use std::sync::Arc;

use super::{TextField, END};

/// The longest word that Elasticsearch, and so Pudu, takes. Tantivy would leave out longer ones.
pub const LONGEST: usize = 32_766;

/// What the columns are called that have the length of a text, and what there is beyond it: one of these and
/// then the name of the field.
pub const LENGTH: char = '\u{2}';
pub const MORE: char = '\u{3}';

/// The texts of a document. All of them are in one piece of memory, as they are put together in one thread
/// and needed in another.
#[derive(Default)]
pub struct Texts {
    all: String,
    /// Where each piece of that ends: the name of a length column, and the values of its field.
    ends: Vec<usize>,
    list: Vec<Part>,
    /// Most of them are the same one, which so is only counted once.
    fields: Vec<Arc<TextField>>,
    /// Fields whose words nobody has to look for, with the name of a length column that they do not have, and as
    /// they are written into the text.
    ready: Vec<(String, String)>,
}

struct Part {
    /// One of `fields`.
    field: usize,
    /// The pieces, of which the first one is the name.
    from: usize,
    to: usize,
}

/// The words of the texts of a document.
#[derive(Default, Debug)]
pub struct Cuts<'a> {
    pub text: String,
    pub list: Vec<Cut<'a>>,
}

/// The words of one field.
#[derive(Debug)]
pub struct Cut<'a> {
    /// The name of its length column.
    name: Cow<'a, str>,
    /// Where they are in the text.
    pub from: usize,
    pub to: usize,
    /// How long it is, and what there is beyond that with the name of its column. Most of the texts in logs are
    /// a single word. Nothing is kept for these, as that is how long a field is that a document has and about
    /// which it says nothing else.
    pub length: Option<u32>,
    pub more: Option<(String, u32)>,
}

impl Cut<'_> {
    pub fn length_name(&self) -> &str {
        &self.name
    }

    pub fn path(&self) -> &str {
        &self.name[LENGTH.len_utf8()..]
    }
}

impl Texts {
    /// With room for so many fields and so much text, as most of the time would go into making more.
    pub fn with_room(fields: usize, size: usize) -> Texts {
        let (ends, list) = (Vec::with_capacity(fields * 2), Vec::with_capacity(fields));
        let all = String::with_capacity(size);
        Texts { all, ends, list, fields: Vec::with_capacity(1), ready: vec![] }
    }

    /// Begins with another field. Its values are added after that.
    pub fn start(&mut self, path: &str, field: &Arc<TextField>) {
        let from = self.ends.len();
        let known = self.fields.iter().position(|f| Arc::ptr_eq(f, field));
        let field = known.unwrap_or_else(|| {
            self.fields.push(field.clone());
            self.fields.len() - 1
        });
        self.list.push(Part { field, from, to: from });
        self.all.push(LENGTH);
        self.push(path);
    }

    pub fn push(&mut self, text: &str) {
        self.all.push_str(text);
        self.ends.push(self.all.len());
        if let Some(p) = self.list.last_mut() {
            p.to += 1;
        }
    }

    /// Adds a field with words that are at given places.
    pub fn place(&mut self, path: &str, words: impl IntoIterator<Item = (String, u32)>) {
        let mut l: Vec<_> = words.into_iter().collect();
        if l.is_empty() {
            return;
        }
        l.sort_unstable_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
        let (mut text, mut last) = (String::new(), 0);
        for (word, place) in &l {
            write(&mut text, (place - last) as usize);
            write(&mut text, word.len());
            text.push_str(word);
            last = *place;
        }
        self.ready.push((format!("{LENGTH}{path}"), text));
    }

    fn piece(&self, i: usize) -> &str {
        &self.all[i.checked_sub(1).map_or(0, |i| self.ends[i])..self.ends[i]]
    }

    fn values(&self, p: &Part) -> impl Iterator<Item = &str> + Clone {
        (p.from + 1..p.to).map(|i| self.piece(i))
    }

    /// Calls `f` for each field, and for each that is made of one.
    fn each<'a>(&'a self, mut f: impl FnMut(&Part, Cow<'a, str>, &TextField, bool)) {
        for p in &self.list {
            let (name, field) = (self.piece(p.from), &self.fields[p.field]);
            f(p, name.into(), field, true);
            for (part, field) in &field.parts {
                f(p, format!("{name}.{part}").into(), field, false);
            }
        }
    }

    /// Says so if there is a word that is too long.
    pub fn check(&self) -> Result<(), String> {
        if self.all.len() < LONGEST / 8 {
            return Ok(());
        }
        let mut bad = None;
        self.each(|p, name, field, _| {
            let size: usize = self.values(p).map(str::len).sum();
            if bad.is_some() || size < LONGEST / 8 || size < LONGEST && !field.index.long {
                return;
            }
            bad =
                pack(self.values(p), field, &mut String::new()).long.map(|start| (name.into_owned(), start));
        });
        bad.map_or(Ok(()), |(name, start)| Err(immense(&name[LENGTH.len_utf8()..], &start)))
    }

    /// Cuts all of them into words.
    pub fn cut(&self) -> Cuts<'_> {
        let mut out = Cuts { text: String::with_capacity(self.all.len() * 3 / 2), list: vec![] };
        out.list.reserve(self.list.len());
        self.each(|p, name, field, named| {
            let from = out.text.len();
            // Nothing else would be indexed any more if the thread that does this were gone.
            let work = std::panic::AssertUnwindSafe(|| pack(self.values(p), field, &mut out.text));
            let Ok(packed) = std::panic::catch_unwind(work) else {
                eprintln!(
                    "error: a text of the field [{}] could not be cut into words, which is a bug",
                    &name[1..]
                );
                return out.text.truncate(from);
            };
            let norms = field.norms;
            let nothing = if named { (u32::from(norms), u32::from(!norms)) } else { (0, 0) };
            let known = (packed.length, packed.more) == nothing;
            let more = (!known && (!norms || packed.more > 0)).then(|| {
                let column = format!("{MORE}{}", &name[LENGTH.len_utf8()..]);
                (column, packed.more)
            });
            let length = (norms && !known).then_some(packed.length);
            out.list.push(Cut { name, from, to: out.text.len(), length, more });
        });
        for (name, text) in &self.ready {
            let from = out.text.len();
            out.text.push_str(text);
            out.list.push(Cut { name: name.into(), from, to: out.text.len(), length: None, more: None });
        }
        out
    }
}

/// What is said about a word that is too long.
pub fn immense(field: &str, word: &str) -> String {
    format!(
        "Document contains at least one immense term in field=\"{field}\" (whose UTF8 encoding is longer than the \
         max length {LONGEST}), all of which were skipped. Please correct the analyzer to not produce such terms. \
         The prefix of the first immense term is: '{:?}...'",
        word.bytes().take(30).collect::<Vec<_>>()
    )
}

/// How many words there are in a field.
#[derive(Default, Debug, PartialEq)]
struct Packed {
    /// How long it counts as.
    length: u32,
    /// How many words there are beyond that, which the average length is made of as well.
    more: u32,
    /// The start of a word that is too long, and not in the text.
    long: Option<String>,
}

fn write(out: &mut String, mut n: usize) {
    while n >= 64 {
        out.push(char::from(64 | (n & 63) as u8));
        n >>= 6;
    }
    out.push(char::from(n as u8));
}

fn read(b: &[u8], at: &mut usize) -> Option<usize> {
    let (mut n, mut shift) = (0, 0);
    loop {
        let c = *b.get(*at)?;
        *at += 1;
        n |= usize::from(c & 63).checked_shl(shift)?;
        if c < 64 {
            return Some(n);
        }
        shift += 6;
    }
}

/// Cuts the values of a field.
fn pack<'a>(values: impl Iterator<Item = &'a str>, field: &TextField, text: &mut String) -> Packed {
    let (mut out, start) = (Packed::default(), text.len());
    let (mut place, mut last, mut all, mut above) = (-1i64, 0, 0, 0);
    for v in values {
        let plain = field.index.each_plain(v, |word| {
            // Its words are never too long.
            place += 1;
            write(text, (place - last) as usize);
            (last, all) = (place, all + 1);
            if word.is_ascii() {
                write(text, word.len());
                let from = text.len();
                text.push_str(word);
                text[from..].make_ascii_lowercase();
            } else {
                let small = super::filters::lowercase(word);
                write(text, small.len());
                text.push_str(&small);
            }
        });
        if plain {
            place += i64::from(field.gap);
            continue;
        }
        field.index.each(v, |t| {
            place += i64::from(t.inc);
            if t.kind == END {
                return;
            }
            place = place.max(0);
            if t.text.len() > LONGEST {
                out.long.get_or_insert_with(|| t.text.chars().take(30).collect::<String>());
                return;
            }
            write(text, (place - last) as usize);
            write(text, t.text.len());
            text.push_str(&t.text);
            last = place;
            all += 1;
            above += u32::from(t.inc == 0);
        });
        place += i64::from(field.gap);
    }
    if !field.freqs {
        let mut words: Vec<&str> = words(&text[start..]).map(|w| w.1).collect();
        words.sort_unstable();
        words.dedup();
        (all, above) = (words.len() as u32, 0);
    } else if matches!(field.similarity, super::Similarity::Bm25 { overlaps: true, .. }) {
        above = 0;
    }
    if !field.norms {
        above = all;
    }
    (out.length, out.more) = (all - above, above);
    out
}

/// The words of a packed text and their places.
pub fn words(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let (mut at, mut place) = (0, 0);
    std::iter::from_fn(move || {
        place += read(text.as_bytes(), &mut at)?;
        let len = read(text.as_bytes(), &mut at)?;
        let word = text.get(at..at + len)?;
        at += len;
        Some((place, word))
    })
}

/// The tokenizer that reads it.
#[derive(Clone, Default)]
pub struct Unpack(Term);

pub struct Words<'a> {
    text: &'a str,
    at: usize,
    place: usize,
    token: &'a mut Term,
}

pub fn unpack() -> TextAnalyzer {
    TextAnalyzer::builder(Unpack::default()).build()
}

impl Tokenizer for Unpack {
    type TokenStream<'a> = Words<'a>;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Words<'a> {
        self.0.position_length = 1;
        Words { text, at: 0, place: 0, token: &mut self.0 }
    }
}

impl TokenStream for Words<'_> {
    fn advance(&mut self) -> bool {
        let b = self.text.as_bytes();
        let Some(more) = read(b, &mut self.at) else { return false };
        let Some(len) = read(b, &mut self.at) else { return false };
        let Some(word) = self.text.get(self.at..self.at + len) else { return false };
        (self.token.offset_from, self.token.offset_to) = (self.at, self.at + len);
        self.at += len;
        self.place += more;
        self.token.position = self.place;
        self.token.text.clear();
        self.token.text.push_str(word);
        true
    }

    fn token(&self) -> &Term {
        self.token
    }

    fn token_mut(&mut self) -> &mut Term {
        self.token
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_come_out_as_they_went_in() {
        let f = TextField::default();
        let pack = |l: &[&str], f: &TextField| {
            let mut text = String::new();
            let p = super::pack(l.iter().copied(), f, &mut text);
            (text, p.length, p.more)
        };
        let long = "x".repeat(200);
        let (text, length, more) = pack(&[&*format!("The Été {long}"), "", "b, c"], &f);
        let l: Vec<_> = words(&text).collect();
        assert_eq!(l, [(0, "the"), (1, "été"), (2, &long), (203, "b"), (204, "c")]);
        assert_eq!((length, more), (5, 0));
        let mut a = unpack();
        let mut s = a.token_stream(&text);
        for (place, word) in l {
            assert!(s.advance());
            assert_eq!((s.token().position, &*s.token().text), (place, word));
        }
        assert!(!s.advance());
        let once = TextField { freqs: false, ..TextField::default() };
        assert_eq!(pack(&["a b a"], &once).1, 2);
        let none = TextField { norms: false, ..TextField::default() };
        assert_eq!((pack(&["a b a"], &none).1, pack(&["a b a"], &none).2), (0, 3));
    }

    #[test]
    fn only_unusual_lengths_are_kept() {
        let (norms, none) =
            (Arc::new(TextField::default()), Arc::new(TextField { norms: false, ..Default::default() }));
        let mut t = Texts::default();
        for (path, f, l) in [
            ("a", &norms, &["one"][..]),
            ("b", &norms, &["one", "two three"]),
            ("c", &none, &["one"]),
            ("d", &none, &["one two"]),
            ("e", &norms, &["", "..."]),
        ] {
            t.start(path, f);
            l.iter().for_each(|v| t.push(v));
        }
        let c = t.cut();
        let l: Vec<_> = c.list.iter().map(|c| (c.path(), c.length, c.more.as_ref().map(|m| m.1))).collect();
        let want = [
            ("a", None, None),
            ("b", Some(3), None),
            ("c", None, None),
            ("d", None, Some(2)),
            ("e", Some(0), None),
        ];
        assert_eq!(l, want);
        assert_eq!(c.list[1].length_name(), "\u{2}b");
        assert_eq!(
            words(&c.text[c.list[1].from..c.list[1].to]).map(|w| w.0).collect::<Vec<_>>(),
            [0, 101, 102]
        );
        t.place("w", [("b".to_string(), 70_000), ("a".to_string(), 7), (String::new(), 7)]);
        let c = t.cut();
        let w = c.list.last().unwrap();
        assert_eq!((w.path(), w.length, &w.more), ("w", None, &None));
        let l: Vec<_> = words(&c.text[w.from..w.to]).collect();
        assert_eq!(l, [(7, ""), (7, "a"), (70_000, "b")]);
    }
}
