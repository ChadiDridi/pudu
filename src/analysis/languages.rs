//! What there is for single languages: words that are left out, stemmers, and whole analyzers.

use std::collections::HashMap;
use std::sync::LazyLock;

use super::filters::{self, each, Filter, Set};
use super::snowball::{env::SnowballEnv, stemmer};
use super::{stems, tables, Token, Words};

/// The words of a list that has a name, such as `_english_`.
///
/// That of `cjk` belongs to its analyzer only.
pub fn stop_words(name: &str) -> Option<std::str::SplitAsciiWhitespace<'static>> {
    static LISTS: LazyLock<HashMap<&str, &str>> =
        LazyLock::new(|| include_str!("stopwords.txt").lines().filter_map(|l| l.split_once(' ')).collect());
    LISTS.get(name.strip_prefix('_')?.strip_suffix('_')?).map(|l| l.split_ascii_whitespace())
}

/// The articles that a language puts before a word with an apostrophe.
pub fn articles(language: &str) -> &'static str {
    match language {
        "catalan" => "d l m n s t",
        "irish" => "d m b",
        "italian" => "c l all dall dell nell sull coll pell gl agl dagl degl negl sugl un m t s v d",
        _ => "l m t qu n s j d c jusqu quoiqu lorsqu puisqu",
    }
}

/// The analyzers for languages: name, and the filters after `standard`. `!` is where words are marked
/// that a user does not want to have changed.
pub const ANALYZERS: &[(&str, &str)] = &[
    ("arabic", "lowercase decimal_digit stop arabic_normalization ! arabic_stem"),
    ("armenian", "lowercase stop ! stem:armenian"),
    ("basque", "lowercase stop ! stem:basque"),
    ("bengali", "lowercase decimal_digit ! indic_normalization bengali_normalization stop stem:bengali"),
    ("brazilian", "lowercase stop ! stem:brazilian"),
    ("bulgarian", "lowercase stop ! stem:bulgarian"),
    ("catalan", "elision:catalan lowercase stop ! stem:catalan"),
    ("chinese", "lowercase stop:_english_"),
    ("cjk", "cjk_width lowercase cjk_bigram stop"),
    ("czech", "lowercase stop ! stem:czech"),
    ("danish", "lowercase stop ! stem:danish"),
    ("dutch", "lowercase stop ! dutch_exceptions stem:dutch"),
    ("english", "possessive lowercase stop ! stem:porter"),
    ("estonian", "lowercase stop ! stem:estonian"),
    ("finnish", "lowercase stop ! stem:finnish"),
    ("french", "elision:french lowercase stop ! stem:light_french"),
    ("galician", "lowercase stop ! stem:galician"),
    ("german", "lowercase stop ! german_normalization stem:light_german"),
    ("greek", "lowercase:greek stop stem:greek"),
    ("hindi", "lowercase decimal_digit ! indic_normalization hindi_normalization stop stem:hindi"),
    ("hungarian", "lowercase stop ! stem:hungarian"),
    ("indonesian", "lowercase stop ! stem:indonesian"),
    ("irish", "stop:h,n,t elision:irish lowercase:irish stop ! stem:irish"),
    ("italian", "elision:italian lowercase stop ! stem:light_italian"),
    ("latvian", "lowercase stop ! stem:latvian"),
    ("lithuanian", "lowercase stop ! stem:lithuanian"),
    ("norwegian", "lowercase stop ! stem:norwegian"),
    ("persian", "lowercase decimal_digit arabic_normalization persian_normalization stop"),
    ("portuguese", "lowercase stop ! stem:light_portuguese"),
    ("romanian", "lowercase stop ! stem:romanian"),
    ("russian", "lowercase stop ! stem:russian"),
    ("serbian", "lowercase stop ! stem:serbian serbian_normalization"),
    ("sorani", "sorani_normalization lowercase decimal_digit stop ! stem:sorani"),
    ("spanish", "lowercase stop ! stem:light_spanish"),
    ("swedish", "lowercase stop ! stem:swedish"),
    ("turkish", "apostrophe lowercase:turkish stop ! stem:turkish"),
];

/// One that Snowball made.
/// Runs a generated stemmer on a word.
fn change(f: fn(&mut SnowballEnv) -> bool, t: &mut Token) {
    if t.keyword {
        return;
    }
    let mut env = SnowballEnv::create(&t.text);
    f(&mut env);
    let new = env.get_current();
    if *new != *t.text {
        t.text = new.into_owned();
    }
}

fn generated(name: &str) -> Option<Filter> {
    let f = stemmer(name)?;
    Some(each(move |t| change(f, t)))
}

/// A stemmer by the name that the filter `snowball` has for it.
pub fn snowball(language: &str) -> Option<Filter> {
    Some(match language {
        "German2" => {
            let f = generated("german")?;
            std::sync::Arc::new(move |l: Words| f(umlauts()(l)))
        }
        "Romanian" => romanian(),
        "Porter" => generated("porter")?,
        "Lovins" => generated("lovins")?,
        "Armenian" | "Arabic" | "Basque" | "Catalan" | "Danish" | "Dutch" | "English" | "Estonian"
        | "Finnish" | "French" | "German" | "Hungarian" | "Irish" | "Italian" | "Lithuanian"
        | "Norwegian" | "Portuguese" | "Russian" | "Serbian" | "Spanish" | "Swedish" | "Turkish" => {
            generated(&language.to_ascii_lowercase())?
        }
        _ => return None,
    })
}

/// The newer version of the stemmer has the letters with a comma below, the one in Lucene those with a
/// cedilla.
fn romanian() -> Filter {
    let f = stemmer("romanian").expect("there is a Romanian stemmer");
    each(move |t| {
        if t.keyword {
            return;
        }
        let turn = |s: &str| -> String {
            let one = |c| match c {
                'ţ' => 'ț',
                'ț' => 'ţ',
                'ş' => 'ș',
                'ș' => 'ş',
                c => c,
            };
            s.chars().map(one).collect()
        };
        let turned = turn(&t.text);
        let mut env = SnowballEnv::create(&turned);
        f(&mut env);
        t.text = turn(&env.get_current());
    })
}

/// Writes German umlauts as one letter before the stemmer.
fn umlauts() -> Filter {
    each(|t| {
        if t.keyword {
            return;
        }
        let l: Vec<char> = t.text.chars().collect();
        let (mut out, mut i) = (String::new(), 0);
        while i < l.len() {
            let e = l.get(i + 1) == Some(&'e');
            let by = match l[i] {
                'ß' => "ss",
                'a' if e => "ä",
                'o' if e => "ö",
                'q' if l.get(i + 1) == Some(&'u') => {
                    // Neither this nor the two characters after it are looked at.
                    let end = l.len().min(i + 4);
                    out.extend(&l[i..end]);
                    i = end;
                    continue;
                }
                'u' if e && !(i > 0 && "aeiouyäöü".contains(l[i - 1])) => "ü",
                c => {
                    out.push(c);
                    i += 1;
                    continue;
                }
            };
            out.push_str(by);
            i += if l[i] == 'ß' { 1 } else { 2 };
        }
        t.text = out;
    })
}

/// A stemmer by the name that the filter `stemmer` has for it. `Err` if there is one, but not here.
pub fn stem(name: &str) -> Result<Option<Filter>, ()> {
    if let Some(f) = stems::light(name) {
        return Ok(Some(stems::stem(f)));
    }
    Ok(Some(match name {
        "arabic" => stems::stem(tables::arabic),
        "bengali" => stems::stem(tables::bengali),
        "brazilian" => stems::stem(tables::brazilian),
        "bulgarian" => stems::stem(tables::bulgarian),
        "czech" => stems::stem(tables::czech),
        "galician" => stems::stem(tables::galician),
        "minimal_galician" => stems::stem(tables::galician_plural),
        "greek" => stems::stem(tables::greek),
        "hindi" => stems::stem(tables::hindi),
        "indonesian" => stems::stem(|w| tables::indonesian(w, true)),
        "latvian" => stems::stem(tables::latvian),
        "persian" => stems::stem(tables::persian),
        "portuguese_rslp" => stems::stem(tables::portuguese),
        "minimal_portuguese" => stems::stem(tables::portuguese_plural),
        "sorani" => stems::stem(tables::sorani),
        "old_german" => stems::stem(tables::german_old),
        "possessive_english" => filters::possessive(),
        "porter" | "english" => {
            // The one of `snowball` with this name is another one.
            each(|t| {
                if !t.keyword {
                    super::porter::porter(&mut t.text);
                }
            })
        }
        "porter2" => generated("english").ok_or(())?,
        "german2" => snowball("German2").ok_or(())?,
        "romanian" => romanian(),
        "light_english" | "kstem" | "dutch_kp" => return Err(()),
        "armenian" | "basque" | "catalan" | "danish" | "dutch" | "estonian" | "finnish" | "french"
        | "german" | "hungarian" | "irish" | "italian" | "lithuanian" | "lovins" | "norwegian"
        | "portuguese" | "russian" | "serbian" | "spanish" | "swedish" | "turkish" => {
            generated(name).ok_or(())?
        }
        _ => return Ok(None),
    }))
}

/// How letters are written the same way in a language, by the name of the filter.
pub fn letters(name: &str) -> Option<fn(&str) -> String> {
    Some(match name {
        "arabic_normalization" => tables::arabic_letters,
        "bengali_normalization" => tables::bengali_letters,
        "german_normalization" => filters::german,
        "hindi_normalization" => tables::hindi_letters,
        "indic_normalization" => tables::indic_letters,
        "persian_normalization" => tables::persian_letters,
        "scandinavian_normalization" => filters::scandinavian,
        "scandinavian_folding" => filters::scandinavian_folding,
        "serbian_normalization" => filters::serbian,
        "sorani_normalization" => tables::sorani_letters,
        _ => return None,
    })
}

/// Marks words that stemmers have to leave alone.
pub fn mark(words: Set) -> Filter {
    each(move |t| t.keyword |= words.has(&t.text))
}
