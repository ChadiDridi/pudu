//! Stemmers that only take a little off a word. They follow those in Apache Lucene, which come from
//! the work of Jacques Savoy and others, see NOTICE.

use super::filters::{each, Filter, Set};
use super::tokenizers::is_letter;

/// A word whose end is worked on.
pub struct Word(pub Vec<char>);

impl Word {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// The character at a place counted from the end, where the last one is 1.
    pub fn at(&self, back: usize) -> char {
        self.0.len().checked_sub(back).map_or('\0', |i| self.0[i])
    }

    pub fn set(&mut self, back: usize, c: char) {
        if let Some(i) = self.0.len().checked_sub(back) {
            self.0[i] = c;
        }
    }

    pub fn ends(&self, with: &str) -> bool {
        let mut n = 0;
        with.chars().rev().all(|c| {
            n += 1;
            n <= self.len() && self.at(n) == c
        })
    }

    pub fn starts(&self, with: &str) -> bool {
        let mut l = self.0.iter();
        with.chars().all(|c| l.next() == Some(&c))
    }

    pub fn is(&self, w: &str) -> bool {
        self.0.iter().copied().eq(w.chars())
    }

    /// Takes characters off the beginning.
    pub fn behead(&mut self, n: usize) {
        self.0.drain(..n);
    }

    pub fn cut(&mut self, n: usize) {
        self.0.truncate(self.0.len().saturating_sub(n));
    }

    /// Takes off one of the `endings` if the word is longer than `than`.
    pub fn drop(&mut self, than: usize, endings: &str) -> bool {
        if self.len() <= than {
            return false;
        }
        let found = endings.split(' ').find(|e| self.ends(e)).map(|e| e.chars().count());
        found.map(|n| self.cut(n)).is_some()
    }

    /// Puts another ending in the place of one.
    pub fn swap(&mut self, than: usize, ending: &str, by: &str) -> bool {
        let fits = self.len() > than && self.ends(ending);
        if fits {
            self.cut(ending.chars().count());
            self.0.extend(by.chars());
        }
        fits
    }

    /// Replaces each character that is in `from` by the one in `to`.
    pub fn map(&mut self, from: &str, to: &str) {
        for c in self.0.iter_mut().filter(|c| !c.is_ascii()) {
            if let Some((_, t)) = from.chars().zip(to.chars()).find(|(f, _)| f == c) {
                *c = t;
            }
        }
    }

    /// Of the same character several times in a row, one is enough.
    pub fn single(&mut self, which: impl Fn(char) -> bool) {
        self.0.dedup_by(|b, a| a == b && which(*a));
    }
}

/// A filter from a stemmer. Words that are marked stay as they are.
pub fn stem(f: impl Fn(&mut Word) + Send + Sync + 'static) -> Filter {
    each(move |t| {
        if !t.keyword {
            let mut w = Word(t.text.chars().collect());
            f(&mut w);
            t.text = w.0.into_iter().collect();
        }
    })
}

/// The stemmer of a language, by the name that the `stemmer` filter has for it.
pub fn light(name: &str) -> Option<fn(&mut Word)> {
    Some(match name {
        "minimal_english" => minimal_english,
        "light_french" => light_french,
        "minimal_french" => minimal_french,
        "light_german" => light_german,
        "minimal_german" => minimal_german,
        "light_italian" => light_italian,
        "light_spanish" => light_spanish,
        "spanish_plural" => spanish_plural,
        "light_portuguese" => light_portuguese,
        "light_norwegian" => |w| light_norwegian(w, true, false),
        "light_nynorsk" => |w| light_norwegian(w, false, true),
        "minimal_norwegian" => |w| minimal_norwegian(w, false),
        "minimal_nynorsk" => |w| minimal_norwegian(w, true),
        "light_swedish" => light_swedish,
        "minimal_swedish" => minimal_swedish,
        "light_finnish" => light_finnish,
        "light_hungarian" => light_hungarian,
        "light_russian" => light_russian,
        _ => return None,
    })
}

const MARKED: &str = "\u{e0}\u{e1}\u{e2}\u{e4}\u{f2}\u{f3}\u{f4}\u{f6}\u{e8}\u{e9}\u{ea}\u{eb}\u{f9}\u{fa}\u{fb}\u{fc}\u{ec}\u{ed}\u{ee}\u{ef}";
const PLAIN: &str = "aaaaooooeeeeuuuuiiii";

fn minimal_english(w: &mut Word) {
    if w.len() < 3 || w.at(1) != 's' || matches!(w.at(2), 'u' | 's') {
        return;
    }
    if w.at(2) == 'e' {
        if w.len() > 3 && w.at(3) == 'i' && !matches!(w.at(4), 'a' | 'e') {
            w.swap(0, "ies", "y");
            return;
        }
        if matches!(w.at(3), 'i' | 'a' | 'o' | 'e') {
            return;
        }
    }
    w.cut(1);
}

fn light_french(w: &mut Word) {
    french(w);
    if w.len() > 4 {
        w.map("àáâôèéêùûîç", "aaaoeeeuuic");
        w.single(is_letter);
    }
    w.drop(4, "ie");
    if w.len() > 4 {
        for c in ['r', 'e', 'e'] {
            if w.at(1) == c {
                w.cut(1);
            }
        }
        if w.at(1) == w.at(2) && is_letter(w.at(1)) {
            w.cut(1);
        }
    }
}

fn french(w: &mut Word) {
    if w.len() > 5 && w.at(1) == 'x' {
        if w.at(3) == 'a' && w.at(2) == 'u' && w.at(4) != 'e' {
            w.set(2, 'l');
        }
        w.cut(1);
    }
    w.drop(3, "x");
    w.drop(3, "s");
    if w.swap(9, "issement", "ir") || w.swap(8, "issant", "ir") {
        return;
    }
    if w.swap(6, "ement", "e") {
        w.swap(3, "ive", "if");
        return;
    }
    if w.swap(11, "ficatrice", "fier")
        || w.swap(10, "ficateur", "fier")
        || w.swap(9, "catrice", "quer")
        || w.swap(8, "cateur", "quer")
        || w.swap(8, "atrice", "er")
        || w.swap(7, "ateur", "er")
    {
        return;
    }
    w.swap(6, "trice", "teur");
    if w.drop(5, "ième")
        || w.swap(7, "teuse", "ter")
        || w.swap(6, "teur", "ter")
        || w.swap(5, "euse", "eu")
        || w.swap(8, "ère", "er")
        || w.swap(7, "ive", "if")
        || w.swap(4, "folle", "fou")
        || w.swap(4, "molle", "mou")
        || w.swap(9, "nnelle", "n")
        || w.swap(9, "nnel", "n")
    {
        return;
    }
    w.swap(4, "ète", "et");
    w.drop(8, "ique");
    if w.swap(8, "esse", "e") || w.swap(7, "inage", "in") {
        return;
    }
    if w.drop(9, "isation") {
        w.swap(5, "ual", "uel");
        return;
    }
    let _ = w.drop(9, "isateur") || w.drop(8, "ation") || w.drop(8, "ition");
}

fn minimal_french(w: &mut Word) {
    if w.len() < 6 {
        return;
    }
    if w.at(1) == 'x' {
        if w.at(3) == 'a' && w.at(2) == 'u' {
            w.set(2, 'l');
        }
        return w.cut(1);
    }
    for c in ['s', 'r', 'e', 'é'] {
        if w.at(1) == c {
            w.cut(1);
        }
    }
    if w.at(1) == w.at(2) && is_letter(w.at(1)) {
        w.cut(1);
    }
}

fn light_german(w: &mut Word) {
    w.map("äàáâöòóôïìíîüùúû", "aaaaooooiiiiuuuu");
    let before_st = |c: char| "bdfghklmnt".contains(c);
    if !w.drop(5, "ern") && !w.drop(4, "em en er es") && !w.drop(3, "e") && before_st(w.at(2)) {
        w.drop(3, "s");
    }
    if !w.drop(5, "est") && !w.drop(4, "er en") && before_st(w.at(3)) {
        w.drop(4, "st");
    }
}

fn minimal_german(w: &mut Word) {
    if w.len() < 5 {
        return;
    }
    w.map("äöü", "aou");
    let _ = w.drop(6, "nen") || w.drop(5, "en se es er") || w.drop(0, "n e s r");
}

fn light_italian(w: &mut Word) {
    if w.len() < 6 {
        return;
    }
    w.map(MARKED, PLAIN);
    w.drop(0, "ie he hi ii ia io e i a o");
}

fn light_spanish(w: &mut Word) {
    if w.len() < 5 {
        return;
    }
    w.map(MARKED, PLAIN);
    if w.drop(0, "o a e") {
        return;
    }
    if w.ends("eses") {
        w.cut(2);
    } else if !w.swap(0, "ces", "z") {
        w.drop(0, "os as es");
    }
}

/// Words that have no other singular.
const SAME: &str = "abrebotellas abrecartas abrelatas afueras albatros albricias aledaños alexis alicates \
analisis andurriales antitesis añicos apendicitis apocalipsis arcoiris aries bilis boletus boris brindis \
cactus canutas caries cascanueces cascarrabias ciempies cifosis cortaplumas corpus cosmos cosquillas creces \
crisis cuatrocientas cuatrocientos cuelgacapas cuentacuentos cuentapasos cumpleaños doscientas doscientos \
dosis enseres entonces esponsales estatus exequias fauces forceps fotosintesis gafas gafotas gargaras gris \
honorarios ictus jueves lapsus lavacoches lavaplatos limpiabotas lunes maitines martes mondadientes \
novecientas novecientos nupcias ochocientas ochocientos pais paris parabrisas paracaidas parachoques \
paraguas pararrayos pisapapeles piscis portaaviones portamaletas portamantas quinientas quinientos \
quitamanchas recogepelotas rictus rompeolas sacacorchos sacapuntas saltamontes salvavidas seis seiscientas \
seiscientos setecientas setecientos sintesis tenis tifus trabalenguas vacaciones venus versus viacrucis \
virus viveres volandas";
const SPECIAL: &str = "yoes noes sies clubes faralaes albalaes itemes albumes sandwiches relojes bojes \
contrarreloj carcajes";

fn spanish_plural(w: &mut Word) {
    use std::sync::LazyLock;
    static SAMES: LazyLock<(Set, Set)> = LazyLock::new(|| {
        (Set::new(SAME.split_ascii_whitespace(), true), Set::new(SPECIAL.split_ascii_whitespace(), true))
    });
    if w.len() < 4 {
        return;
    }
    w.map(MARKED, PLAIN);
    let s: String = w.0.iter().collect();
    if SAMES.0.has(&s) {
        return;
    }
    if SAMES.1.has(&s) {
        return w.cut(2);
    }
    if w.at(1) != 's' {
        return;
    }
    let vowel = |c: char| "aeiou".contains(c);
    let (a, b, c) = (w.at(4), w.at(3), w.at(2));
    if !vowel(c) || a == 'q' || a == 'g' && b == 'u' && matches!(c, 'i' | 'e') {
        w.cut(1);
    } else if c == 'e'
        && (vowel(a) && "rdlnx".contains(b)
            || "yu".contains(b)
            || "ulrtn".contains(a) && b == 'i'
            || b == 's')
    {
        w.cut(2);
    } else if c == 'i' && (vowel(b) || b == 'd') {
        w.swap(0, "is", "y");
    } else if c == 'e' && b == 'c' {
        w.swap(0, "ces", "z");
    } else {
        w.cut(1);
    }
}

fn light_portuguese(w: &mut Word) {
    if w.len() < 4 {
        return;
    }
    portuguese_plural(w);
    if w.len() > 3 && w.at(1) == 'a' {
        if w.len() > 7 && ["inha", "iaca", "eira"].iter().any(|e| w.ends(e)) {
            w.set(1, 'o');
        } else if w.len() > 6 {
            if ["osa", "ica", "ida", "ada", "iva", "ama"].iter().any(|e| w.ends(e)) {
                w.set(1, 'o');
            } else {
                let _ = w.swap(0, "ona", "ão")
                    || w.swap(0, "ora", "or")
                    || w.swap(0, "esa", "ês")
                    || w.swap(0, "na", "no");
            }
        }
    }
    w.drop(4, "e a o");
    w.map(MARKED, PLAIN);
    w.map("ãõç", "aoc");
}

fn portuguese_plural(w: &mut Word) {
    if w.len() > 4 && w.ends("es") && matches!(w.at(3), 'r' | 's' | 'l' | 'z') {
        return w.cut(2);
    }
    let _ = w.swap(3, "ns", "m")
        || w.swap(4, "eis", "el")
        || w.swap(4, "éis", "el")
        || w.swap(4, "ais", "al")
        || w.swap(4, "óis", "ol")
        || w.swap(4, "is", "il")
        || w.swap(3, "ões", "ão")
        || w.swap(3, "ães", "ão")
        || w.drop(6, "mente")
        || w.drop(3, "s");
}

fn light_norwegian(w: &mut Word, bokmaal: bool, nynorsk: bool) {
    w.drop(4, "s");
    let _ = bokmaal && w.drop(7, "heter heten")
        || nynorsk && (w.drop(7, "heita") || w.drop(8, "heiter leiken leikar"))
        || w.drop(5, "dom")
        || bokmaal && w.drop(5, "het")
        || nynorsk && w.drop(6, "heit semd leik")
        || w.drop(7, "elser elsen")
        || bokmaal && w.drop(6, "ende else este eren")
        || nynorsk && w.drop(6, "ande else aste aren")
        || bokmaal && w.drop(5, "ere est ene")
        || nynorsk && w.drop(5, "are ast ene ane")
        || w.drop(4, "er en et")
        || nynorsk && w.drop(4, "ar")
        || bokmaal && w.drop(4, "st")
        || w.drop(4, "te")
        || w.drop(3, "a e n");
}

fn minimal_norwegian(w: &mut Word, nynorsk: bool) {
    w.drop(4, "s");
    let _ = w.drop(5, "ene")
        || nynorsk && w.drop(5, "ane")
        || w.drop(4, "er en et")
        || nynorsk && w.drop(4, "ar")
        || w.drop(3, "a e");
}

fn light_swedish(w: &mut Word) {
    w.drop(4, "s");
    let _ = w.drop(7, "elser heten")
        || w.drop(6, "arne erna ande else aste orna aren")
        || w.drop(5, "are ast het")
        || w.drop(4, "ar er or en at te et")
        || w.drop(3, "t a e n");
}

fn minimal_swedish(w: &mut Word) {
    w.drop(4, "s");
    let _ = w.drop(6, "arne erna arna orna aren")
        || w.drop(5, "are")
        || w.drop(4, "ar at er et or en")
        || w.drop(3, "a e n");
}

fn light_finnish(w: &mut Word) {
    if w.len() < 4 {
        return;
    }
    w.map("äåö", "aao");
    while w.drop(8, "kin ko") {}
    let _ = w.swap(11, "dellinen", "") || w.swap(11, "dellisuus", "");
    let _ = w.drop(5, "lla tse sti") || w.drop(5, "ni") || w.swap(5, "aa", "a");
    finnish_case(w);
    w.swap(5, "hde", "ksi");
    let _ = w.drop(4, "ei at") || w.drop(3, "t s j e a i");
    w.drop(8, "e o u");
    if w.len() > 4 {
        w.drop(4, "i");
        if w.len() > 4 {
            w.single(|c| matches!(c, 'k' | 'p' | 't'));
        }
    }
}

fn finnish_case(w: &mut Word) {
    let vowel = |c: char| "aeiouy".contains(c);
    if w.swap(8, "nnen", "s") || w.swap(8, "ntena", "s") || w.drop(8, "tten eiden") {
        return;
    }
    if w.drop(6, "neen niin seen teen inen") {
        return;
    }
    if w.len() > 6 && w.at(3) == 'h' && vowel(w.at(2)) && w.at(1) == 'n' {
        return w.cut(3);
    }
    let _ = w.swap(6, "den", "s")
        || w.swap(6, "ksen", "s")
        || w.drop(6, "ssa sta lla lta tta ksi lle")
        || w.drop(5, "na ne nei")
        || w.drop(4, "ja ta a")
        || w.len() > 4 && w.at(1) == 'n' && {
            w.cut(if vowel(w.at(2)) { 2 } else { 1 });
            true
        };
}

fn light_hungarian(w: &mut Word) {
    w.map("áëéíóőõöúűũûü", "aeeioooouuuuu");
    hungarian_case(w);
    hungarian_owner(w);
    if w.len() > 3 && w.at(1) == 'k' {
        w.cut(if w.len() > 4 && matches!(w.at(2), 'a' | 'o' | 'e') { 2 } else { 1 });
    }
    w.drop(3, "a e i o");
}

fn hungarian_case(w: &mut Word) {
    let vowel = |c: char| "aeiouy".contains(c);
    if w.drop(6, "kent") || w.drop(5, "nak nek val vel ert rol ban ben bol nal nel hoz hez tol") {
        return;
    }
    let double = |w: &Word, i: usize| !vowel(w.at(i)) && w.at(i) == w.at(i + 1);
    if w.len() > 5 && (w.ends("al") || w.ends("el")) && double(w, 3) {
        return w.cut(3);
    }
    if w.drop(4, "at et ot va ve ra re ba be ul ig") {
        return;
    }
    if w.len() > 4 {
        if (w.ends("on") || w.ends("en")) && !vowel(w.at(3)) {
            return w.cut(2);
        }
        match w.at(1) {
            't' | 'n' => w.cut(1),
            'a' | 'e' if double(w, 2) => w.cut(2),
            _ => {}
        }
    }
}

fn hungarian_owner(w: &mut Word) {
    let vowel = |c: char| "aeiouy".contains(c);
    let _ = !vowel(w.at(5)) && w.drop(6, "atok otok etek")
        || w.drop(6, "itek itok")
        || !vowel(w.at(4)) && w.drop(5, "unk tok tek")
        || vowel(w.at(4)) && w.drop(5, "juk")
        || w.drop(5, "ink")
        || !vowel(w.at(3)) && w.drop(4, "am em om ad ed od uk")
        || vowel(w.at(3)) && w.drop(4, "nk ja je")
        || w.drop(4, "im id ik")
        || !vowel(w.at(2)) && w.drop(3, "a e")
        || vowel(w.at(2)) && w.drop(3, "m d")
        || w.drop(3, "i");
}

fn light_russian(w: &mut Word) {
    let _ = w.drop(6, "иями оями")
        || w.drop(5, "иям иях оях ями оям оьв ами его ему ери ими ого ому ыми оев")
        || w.drop(
            4,
            "ая яя ях юю ах ею их ия ию ьв ою ую ям ых ея ам ем ей ём ев ий им ое ой ом ов ые ый ым ми",
        )
        || w.drop(3, "а е и о у й ы я ь");
    let _ = w.drop(3, "ь и") || w.len() > 3 && w.ends("нн") && w.swap(0, "нн", "н");
}
