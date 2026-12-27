//! Names of months, days and halves of days in many languages, which are those of the Unicode CLDR.

use std::sync::LazyLock;

/// One language a line: its code, months, short months, days from Monday on, short days, the halves of a day,
/// and months on their own where they are written in another way there.
const ALL: &str = include_str!("../../assets/languages.txt");

#[derive(Debug, PartialEq)]
pub struct Language {
    code: &'static str,
    pub months: Vec<&'static str>,
    pub short_months: Vec<&'static str>,
    pub days: Vec<&'static str>,
    pub short_days: Vec<&'static str>,
    pub halves: Vec<&'static str>,
}

/// The language of dates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Names(pub &'static Language);

static LANGUAGES: LazyLock<Vec<Language>> = LazyLock::new(|| {
    let list = |s: &'static str| s.split(',').collect();
    let one = |l: &'static str| {
        let mut p = l.split('|');
        let mut next = || p.next().unwrap_or_default();
        Language {
            code: next(),
            months: list(next()),
            short_months: list(next()),
            days: list(next()),
            short_days: list(next()),
            halves: list(next()),
        }
    };
    ALL.lines().map(one).collect()
});

/// English.
static USUAL: LazyLock<Names> = LazyLock::new(|| Names::find("en").unwrap_or(Names(&LANGUAGES[0])));

/// What Java uses without a language: English in its short form.
static NONE: LazyLock<Language> = LazyLock::new(|| {
    let l = USUAL.0;
    Language {
        code: "",
        months: l.short_months.clone(),
        short_months: l.short_months.clone(),
        days: l.short_days.clone(),
        short_days: l.short_days.clone(),
        halves: l.halves.clone(),
    }
});

impl Default for Names {
    fn default() -> Self {
        *USUAL
    }
}

impl Names {
    /// The language of a code such as `de` or `de-AT`.
    pub fn find(code: &str) -> Option<Names> {
        let code = code.split(['-', '_']).next()?.to_lowercase();
        LANGUAGES.iter().find(|l| l.code == code).map(Names)
    }

    pub fn none() -> Names {
        Names(&NONE)
    }

    /// Whether months have numbers in their shortest form.
    pub fn is_none(self) -> bool {
        self.0.code.is_empty()
    }
}

/// The one of the names that a text starts with, and what comes after it.
pub fn one_of<'t>(s: &'t str, names: &[&str]) -> Option<(i64, &'t str)> {
    let same = |a: &str, b: &str| {
        a.eq_ignore_ascii_case(b) || (!a.is_ascii() && a.to_lowercase() == b.to_lowercase())
    };
    let l = names.iter().enumerate().filter(|(_, n)| s.get(..n.len()).is_some_and(|t| same(t, n)));
    // Some names begin with others.
    l.max_by_key(|(i, n)| (n.len(), std::cmp::Reverse(*i))).map(|(i, n)| (i as i64, &s[n.len()..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn languages() {
        for l in LANGUAGES.iter() {
            let n = (l.months.len(), l.short_months.len(), l.days.len(), l.short_days.len(), l.halves.len());
            assert_eq!(n, (12, 12, 7, 7, 2), "{}", l.code);
        }
        let l = Names::find("de-AT").unwrap().0;
        assert_eq!((l.months[2], l.days[0], l.short_days[6]), ("März", "Montag", "So."));
        assert!(Names::find("tlh").is_none());
        assert_eq!(one_of("Juli 5", &Names::find("nl").unwrap().0.months), Some((6, " 5")));
        assert_eq!(one_of("März", &l.months), Some((2, "")));
    }
}
