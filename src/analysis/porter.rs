//! The stemmer for English of Martin Porter, in the version that Apache Lucene has. It differs in a few
//! endings (`bli`, `logi`) from the one that Snowball made of it later.

/// Stands for every character that is not in ASCII, which no rule is about.
const OTHER: u8 = 0xff;

struct Word {
    b: Vec<u8>,
    /// Where the part before the ending found last ends.
    stem: usize,
}

impl Word {
    /// Everything that is no vowel, also other characters.
    fn consonant(&self, i: usize) -> bool {
        match self.b[i] {
            b'a' | b'e' | b'i' | b'o' | b'u' => false,
            b'y' => i == 0 || !self.consonant(i - 1),
            _ => true,
        }
    }

    /// How often a vowel is followed by a consonant within the stem.
    fn measure(&self) -> usize {
        let (mut n, mut vowel) = (0, false);
        for i in 0..self.stem {
            let c = self.consonant(i);
            n += usize::from(vowel && c);
            vowel = !c;
        }
        n
    }

    fn has_vowel(&self) -> bool {
        (0..self.stem).any(|i| !self.consonant(i))
    }

    /// Whether the first `n` characters end with the same consonant twice.
    fn double(&self, n: usize) -> bool {
        n >= 2 && self.b[n - 1] != OTHER && self.b[n - 1] == self.b[n - 2] && self.consonant(n - 1)
    }

    /// Whether they end with a consonant, a vowel and a consonant, the last one not being w, x or y.
    fn short(&self, n: usize) -> bool {
        n >= 3
            && self.consonant(n - 1)
            && !self.consonant(n - 2)
            && self.consonant(n - 3)
            && !matches!(self.b[n - 1], b'w'..=b'y')
    }

    fn ends(&mut self, with: &str) -> bool {
        let is = self.b.ends_with(with.as_bytes());
        if is {
            self.stem = self.b.len() - with.len();
        }
        is
    }

    fn set(&mut self, to: &str) {
        self.b.truncate(self.stem);
        self.b.extend_from_slice(to.as_bytes());
    }

    /// The first of these endings that the word has is replaced, if enough is left before it.
    fn replace(&mut self, l: &[(&str, &str)]) {
        if let Some((_, to)) = l.iter().find(|(from, _)| self.ends(from)) {
            if self.measure() > 0 {
                self.set(to);
            }
        }
    }

    fn plurals(&mut self) {
        if self.b.ends_with(b"s") {
            if self.b.ends_with(b"sses") {
                self.b.truncate(self.b.len() - 2);
            } else if self.ends("ies") {
                self.set("i");
            } else if !self.b.ends_with(b"ss") {
                self.b.pop();
            }
        }
        if self.ends("eed") {
            if self.measure() > 0 {
                self.b.pop();
            }
        } else if (self.ends("ed") || self.ends("ing")) && self.has_vowel() {
            self.b.truncate(self.stem);
            if self.ends("at") || self.ends("bl") || self.ends("iz") {
                self.b.push(b'e');
            } else if self.double(self.b.len()) {
                if !self.b.ends_with(b"l") && !self.b.ends_with(b"s") && !self.b.ends_with(b"z") {
                    self.b.pop();
                }
            } else if self.measure() == 1 && self.short(self.b.len()) {
                self.b.push(b'e');
            }
        }
        if self.ends("y") && self.has_vowel() {
            self.set("i");
        }
    }

    fn endings(&mut self) {
        self.replace(&[
            ("ational", "ate"),
            ("tional", "tion"),
            ("enci", "ence"),
            ("anci", "ance"),
            ("izer", "ize"),
            ("bli", "ble"),
            ("alli", "al"),
            ("entli", "ent"),
            ("eli", "e"),
            ("ousli", "ous"),
            ("ization", "ize"),
            ("ation", "ate"),
            ("ator", "ate"),
            ("alism", "al"),
            ("iveness", "ive"),
            ("fulness", "ful"),
            ("ousness", "ous"),
            ("aliti", "al"),
            ("iviti", "ive"),
            ("biliti", "ble"),
            ("logi", "log"),
        ]);
        self.replace(&[
            ("icate", "ic"),
            ("ative", ""),
            ("alize", "al"),
            ("iciti", "ic"),
            ("ical", "ic"),
            ("ful", ""),
            ("ness", ""),
        ]);
        const LAST: [&str; 18] = [
            "al", "ance", "ence", "er", "ic", "able", "ible", "ant", "ement", "ment", "ent", "ou", "ism",
            "ate", "iti", "ous", "ive", "ize",
        ];
        let ion = self.ends("ion") && self.stem > 0 && matches!(self.b[self.stem - 1], b's' | b't');
        if (ion || LAST.iter().any(|e| self.ends(e))) && self.measure() > 1 {
            self.b.truncate(self.stem);
        }
    }

    fn last_letters(&mut self) {
        self.stem = self.b.len();
        if self.b.ends_with(b"e") {
            let n = self.measure();
            if n > 1 || n == 1 && !self.short(self.b.len() - 1) {
                self.b.pop();
            }
        }
        self.stem = self.b.len();
        if self.b.ends_with(b"l") && self.double(self.b.len()) && self.measure() > 1 {
            self.b.pop();
        }
    }
}

pub fn porter(s: &mut String) {
    if s.chars().nth(2).is_none() {
        return;
    }
    let ascii = s.is_ascii();
    let b = if ascii {
        std::mem::take(s).into_bytes()
    } else {
        s.chars().map(|c| if c.is_ascii() { c as u8 } else { OTHER }).collect()
    };
    let mut w = Word { b, stem: 0 };
    w.plurals();
    w.endings();
    w.last_letters();
    *s = if ascii {
        String::from_utf8(w.b).unwrap_or_default()
    } else {
        let mut others = s.chars().filter(|c| !c.is_ascii());
        w.b.iter().filter_map(|b| if *b == OTHER { others.next() } else { Some(*b as char) }).collect()
    };
}

#[cfg(test)]
mod tests {
    #[test]
    fn takes_endings_off() {
        for (word, stem) in [
            ("is", "is"),
            ("caresses", "caress"),
            ("ponies", "poni"),
            ("agreed", "agre"),
            ("plastered", "plaster"),
            ("hopping", "hop"),
            ("falling", "fall"),
            ("filing", "file"),
            ("happy", "happi"),
            ("possibly", "possibl"),
            ("analogy", "analog"),
            ("relational", "relat"),
            ("adoption", "adopt"),
            ("controlling", "control"),
            ("rate", "rate"),
            ("cafés", "café"),
            ("éé", "éé"),
            ("straße", "straße"),
            ("ékes", "éke"),
            ("eel", "eel"),
        ] {
            let mut s = word.to_string();
            super::porter(&mut s);
            assert_eq!(s, stem, "{word}");
        }
    }
}
