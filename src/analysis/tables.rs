//! More stemmers, and what is done with letters in some languages before them. They follow those in
//! Apache Lucene, see NOTICE. The lists are taken from there.

use std::collections::HashMap;
use std::sync::LazyLock;

use super::stems::Word;
use super::tokenizers::{is_letter, Class};

const BENGALI: &[(usize, usize, &str)] = &[
    (9, 8, "িয়াছিলাম িতেছিলাম িতেছিলেন ইতেছিলেন িয়াছিলেন ইয়াছিলেন"),
    (8, 7, "িতেছিলি িতেছিলে িয়াছিলা িয়াছিলে িতেছিলা িয়াছিলি য়েদেরকে"),
    (7, 6, "িতেছিস িতেছেন িয়াছিস িয়াছেন েছিলাম েছিলেন েদেরকে"),
    (6, 5, "িতেছি িতেছা িতেছে ছিলাম ছিলেন িয়াছি িয়াছা িয়াছে েছিলে েছিলা য়েদের দেরকে"),
    (5, 4, "িলাম িলেন িতাম িতেন িবেন ছিলি ছিলে ছিলা তেছে িতেছ খানা খানি গুলো গুলি য়েরা েদের"),
    (
        4,
        3,
        "লাম িলি ইলি িলে ইলে লেন িলা ইলা তাম িতি ইতি িতে ইতে তেন িতা িবা ইবা িবি ইবি বেন িবে ইবে ছেন \
            য়োন য়ের েরা দের",
    ),
    (3, 2, "িস েন লি লে লা তি তে তা বি বে বা ছি ছা ছে ুন ুক টা টি নি ের তে রা কে"),
    (2, 1, "ি ী া ো ে ব ত"),
];

const HINDI: &[(usize, usize, &str)] = &[
    (6, 5, "ाएंगी ाएंगे ाऊंगी ाऊंगा ाइयाँ ाइयों ाइयां"),
    (5, 4, "ाएगी ाएगा ाओगी ाओगे एंगी ेंगी एंगे ेंगे ूंगी ूंगा ातीं नाओं नाएं ताओं ताएं ियाँ ियों ियां"),
    (4, 3, "ाकर ाइए ाईं ाया ेगी ेगा ोगी ोगे ाने ाना ाते ाती ाता तीं ाओं ाएं ुओं ुएं ुआं"),
    (3, 2, "कर ाओ िए ाई ाए ने नी ना ते ीं ती ता ाँ ां ों ें"),
    (2, 1, "ो े ू ु ी ि ा"),
];

const CZECH: &[(usize, usize, &str)] = &[
    (7, 5, "atech"),
    (6, 4, "ětem etem atům"),
    (
        5,
        3,
        "ech ich ích ého ěmi emi ému ěte ete ěti eti ího iho ími ímu imu ách ata aty ých ama ami ové \
            ovi ými",
    ),
    (4, 2, "em es ém ím ům at ám os us ým mi ou"),
];

const GREEK: &[(usize, usize, &str)] = &[
    (9, 9, "ιοντουσαν"),
    (8, 8, "ιομασταν ιοσασταν ιουμαστε οντουσαν"),
    (7, 7, "ιεμαστε ιεσαστε ιομουνα ιοσαστε ιοσουνα ιουνται ιουνταν ηθηκατε ομασταν οσασταν ουμαστε"),
    (6, 6, "ιομουν ιονταν ιοσουν ηθειτε ηθηκαν ομουνα οσαστε οσουνα ουνται ουνταν ουσατε"),
    (
        5,
        5,
        "αγατε ιεμαι ιεται ιεσαι ιοταν ιουμα ηθεισ ηθουν ηκατε ησατε ησουν ομουν ονται ονταν οσουν \
            ουμαι ουσαν",
    ),
    (4, 4, "αγαν αμαι ασαι αται ειτε εσαι εται ηδεσ ηδων ηθει ηκαν ησαν ησει ησεσ ομαι οταν"),
    (3, 3, "αει εισ ηθω ησω ουν ουσ"),
    (2, 2, "αν ασ αω ει εσ ησ οι οσ ου υσ ων"),
];

/// Two or three characters of an Indian script that are written as one, counted from the first of its
/// block, and the scripts in which it is so. 0xFF is a joiner.
const INDIC: &[(u8, u8, u8, u8, u16)] = &[
    (0x05, 0x3e, 0x45, 0x11, 9),
    (0x05, 0x3e, 0x46, 0x12, 1),
    (0x05, 0x3e, 0x47, 0x13, 9),
    (0x05, 0x3e, 0x48, 0x14, 9),
    (0x05, 0x3e, 0x00, 0x06, 31),
    (0x05, 0x45, 0x00, 0x72, 1),
    (0x05, 0x45, 0x00, 0x0d, 8),
    (0x05, 0x46, 0x00, 0x04, 1),
    (0x05, 0x47, 0x00, 0x0f, 8),
    (0x05, 0x48, 0x00, 0x10, 12),
    (0x05, 0x49, 0x00, 0x11, 9),
    (0x05, 0x4a, 0x00, 0x12, 1),
    (0x05, 0x4b, 0x00, 0x13, 9),
    (0x05, 0x4c, 0x00, 0x14, 13),
    (0x06, 0x45, 0x00, 0x11, 9),
    (0x06, 0x46, 0x00, 0x12, 1),
    (0x06, 0x47, 0x00, 0x13, 9),
    (0x06, 0x48, 0x00, 0x14, 9),
    (0x07, 0x57, 0x00, 0x08, 256),
    (0x09, 0x41, 0x00, 0x0a, 1),
    (0x09, 0x57, 0x00, 0x0a, 288),
    (0x0e, 0x46, 0x00, 0x10, 256),
    (0x0f, 0x45, 0x00, 0x0d, 1),
    (0x0f, 0x46, 0x00, 0x0e, 1),
    (0x0f, 0x47, 0x00, 0x10, 1),
    (0x0f, 0x57, 0x00, 0x10, 16),
    (0x12, 0x3e, 0x00, 0x13, 256),
    (0x12, 0x4c, 0x00, 0x14, 192),
    (0x12, 0x55, 0x00, 0x13, 64),
    (0x12, 0x57, 0x00, 0x14, 288),
    (0x13, 0x57, 0x00, 0x14, 16),
    (0x15, 0x3c, 0x00, 0x58, 1),
    (0x16, 0x3c, 0x00, 0x59, 5),
    (0x17, 0x3c, 0x00, 0x5a, 5),
    (0x1c, 0x3c, 0x00, 0x5b, 5),
    (0x21, 0x3c, 0x00, 0x5c, 19),
    (0x22, 0x3c, 0x00, 0x5d, 19),
    (0x23, 0x4d, 0xff, 0x7a, 256),
    (0x24, 0x4d, 0xff, 0x4e, 2),
    (0x28, 0x3c, 0x00, 0x29, 1),
    (0x28, 0x4d, 0xff, 0x7b, 256),
    (0x2b, 0x3c, 0x00, 0x5e, 5),
    (0x2f, 0x3c, 0x00, 0x5f, 3),
    (0x2c, 0x41, 0x41, 0x0b, 64),
    (0x30, 0x3c, 0x00, 0x31, 1),
    (0x30, 0x4d, 0xff, 0x7c, 256),
    (0x32, 0x4d, 0xff, 0x7d, 256),
    (0x33, 0x3c, 0x00, 0x34, 1),
    (0x33, 0x4d, 0xff, 0x7e, 256),
    (0x35, 0x41, 0x00, 0x2e, 64),
    (0x3e, 0x45, 0x00, 0x49, 9),
    (0x3e, 0x46, 0x00, 0x4a, 1),
    (0x3e, 0x47, 0x00, 0x4b, 9),
    (0x3e, 0x48, 0x00, 0x4c, 9),
    (0x3f, 0x55, 0x00, 0x40, 128),
    (0x41, 0x41, 0x00, 0x42, 4),
    (0x46, 0x3e, 0x00, 0x4a, 288),
    (0x46, 0x42, 0x55, 0x4b, 128),
    (0x46, 0x42, 0x00, 0x4a, 128),
    (0x46, 0x46, 0x00, 0x48, 256),
    (0x46, 0x55, 0x00, 0x47, 192),
    (0x46, 0x56, 0x00, 0x48, 192),
    (0x46, 0x57, 0x00, 0x4c, 288),
    (0x47, 0x3e, 0x00, 0x4b, 306),
    (0x47, 0x57, 0x00, 0x4c, 18),
    (0x4a, 0x55, 0x00, 0x4b, 128),
    (0x72, 0x3f, 0x00, 0x07, 4),
    (0x72, 0x40, 0x00, 0x08, 4),
    (0x72, 0x47, 0x00, 0x0f, 4),
    (0x73, 0x41, 0x00, 0x09, 4),
    (0x73, 0x42, 0x00, 0x0a, 4),
    (0x73, 0x4b, 0x00, 0x13, 4),
];

/// Ending, the least vowels, and whether the end of what is left changes.
const LATVIAN: &[(&str, usize, bool)] = &[
    ("ajiem", 3, false),
    ("ajai", 3, false),
    ("ajam", 2, false),
    ("ajām", 2, false),
    ("ajos", 2, false),
    ("ajās", 2, false),
    ("iem", 2, true),
    ("ajā", 2, false),
    ("ais", 2, false),
    ("ai", 2, false),
    ("ei", 2, false),
    ("ām", 1, false),
    ("am", 1, false),
    ("ēm", 1, false),
    ("īm", 1, false),
    ("im", 1, false),
    ("um", 1, false),
    ("us", 1, true),
    ("as", 1, false),
    ("ās", 1, false),
    ("es", 1, false),
    ("os", 1, true),
    ("ij", 1, false),
    ("īs", 1, false),
    ("ēs", 1, false),
    ("is", 1, false),
    ("ie", 1, false),
    ("u", 1, true),
    ("a", 1, true),
    ("i", 1, true),
    ("e", 1, false),
    ("ā", 1, false),
    ("ē", 1, false),
    ("ī", 1, false),
    ("ū", 1, false),
    ("o", 1, false),
    ("s", 0, false),
    ("š", 0, false),
];

/// Endings, where they have to be (1 and 2 for the regions, 3 for that of verbs), and what follows.
const BRAZILIAN: &[(&str, u8, &str)] = &[
    ("uciones", 2, "u"),
    ("imentos", 2, ""),
    ("amentos", 2, ""),
    ("adores", 2, ""),
    ("adoras", 2, ""),
    ("logias", 2, "logias"),
    ("encias", 2, "ente"),
    ("amente", 1, ""),
    ("idades", 2, ""),
    ("acoes", 2, ""),
    ("imento", 2, ""),
    ("amento", 2, ""),
    ("adora", 2, ""),
    ("ismos", 2, ""),
    ("istas", 2, ""),
    ("logia", 2, "log"),
    ("ucion", 2, "u"),
    ("encia", 2, "ente"),
    ("mente", 2, ""),
    ("idade", 2, ""),
    ("acao", 2, ""),
    ("ezas", 2, ""),
    ("icos", 2, ""),
    ("icas", 2, ""),
    ("ismo", 2, ""),
    ("avel", 2, ""),
    ("ivel", 2, ""),
    ("ista", 2, ""),
    ("osos", 2, ""),
    ("osas", 2, ""),
    ("ador", 2, ""),
    ("ivas", 2, ""),
    ("ivos", 2, ""),
    ("iras", 3, "ir"),
    ("eza", 2, ""),
    ("ico", 2, ""),
    ("ica", 2, ""),
    ("oso", 2, ""),
    ("osa", 2, ""),
    ("iva", 2, ""),
    ("ivo", 2, ""),
    ("ira", 3, "ir"),
];

const BRAZILIAN_VERBS: &str =
    "issemos essemos assemos ariamos eriamos iriamos iremos eremos aremos avamos iramos eramos aramos \
    asseis esseis isseis arieis erieis irieis irmos iamos armos ermos areis ereis ireis asses esses \
    isses astes assem essem issem ardes erdes irdes ariam eriam iriam arias erias irias estes istes \
    areis aveis aria eria iria asse esse isse aste este iste arei erei irei aram eram iram avam arem \
    erem irem ando endo indo arao erao irao adas idas aras eras iras avas ares eres ires ados idos amos \
    emos imos iras ieis ada ida ara era ira iam ado ido ias ais eis ira ear ia ei am em ar er ir as es \
    is eu iu iu ou";

/// Of those that are longer than the first number, takes off as many characters as the second one says.
fn cut_by(w: &mut Word, table: &[(usize, usize, &str)]) -> bool {
    for (than, n, endings) in table {
        if w.len() > *than && endings.split(' ').any(|e| w.ends(e)) {
            w.cut(*n);
            return true;
        }
    }
    false
}

fn is_one(w: &Word, list: &str) -> bool {
    list.split(' ').any(|e| w.is(e))
}

fn ends_one(w: &Word, list: &str) -> bool {
    list.split(' ').any(|e| w.ends(e))
}

pub fn bengali(w: &mut Word) {
    cut_by(w, BENGALI);
}

pub fn hindi(w: &mut Word) {
    cut_by(w, HINDI);
}

pub fn czech(w: &mut Word) {
    if !cut_by(w, CZECH) && w.len() > 3 && "aeiouůyáéíýě".contains(w.at(1)) {
        w.cut(1);
    }
    w.drop(5, "ov in ův");
    if w.swap(0, "čt", "ck") || w.swap(0, "št", "sk") {
        return;
    }
    match w.at(1) {
        'c' | 'č' => return w.set(1, 'k'),
        'z' | 'ž' => return w.set(1, 'h'),
        _ => {}
    }
    if w.len() > 1 && w.at(2) == 'e' {
        w.set(2, w.at(1));
        w.cut(1);
    } else if w.len() > 2 && w.at(2) == 'ů' {
        w.set(2, 'o');
    }
}

pub fn bulgarian(w: &mut Word) {
    if w.len() < 4 || w.drop(5, "ища") {
        return;
    }
    let _ = w.drop(6, "ият") || w.drop(5, "ът то те та ия") || w.drop(4, "ят");
    bulgarian_plural(w);
    if w.len() > 3 {
        w.drop(0, "я");
        w.drop(0, "а о е");
    }
    w.swap(4, "ен", "н");
    if w.len() > 5 && w.at(2) == 'ъ' {
        w.set(2, w.at(1));
        w.cut(1);
    }
}

fn bulgarian_plural(w: &mut Word) {
    if w.swap(6, "овци", "о") || w.drop(6, "ове") || w.swap(6, "еве", "й") {
        return;
    }
    if w.drop(5, "ища та") || w.swap(5, "ци", "к") || w.swap(5, "зи", "г") {
        return;
    }
    if w.len() > 5 && w.at(3) == 'е' && w.at(1) == 'и' {
        w.set(3, 'я');
        w.cut(1);
        return;
    }
    let _ = w.swap(4, "си", "х") || w.drop(4, "и");
}

pub fn arabic(w: &mut Word) {
    for start in ["ال", "وال", "بال", "كال", "فال", "لل", "و"] {
        let n = start.chars().count();
        if w.len() >= (if n == 1 { 4 } else { n + 2 }) && w.starts(start) {
            w.behead(n);
            break;
        }
    }
    for end in ["ها", "ان", "ات", "ون", "ين", "يه", "ية", "ه", "ة", "ي"] {
        w.drop(end.chars().count() + 1, end);
    }
}

pub fn persian(w: &mut Word) {
    for end in ["ات", "ان", "ترين", "تر", "يي", "ي", "ها", "\u{200c}"] {
        w.drop(end.chars().count() + 1, end);
    }
}

pub fn sorani(w: &mut Word) {
    let _ = w.drop(5, "دا") || w.swap(4, "نا", "ن") || w.drop(6, "ەوە");
    w.drop(6, "مان یان تان");
    let _ = w.drop(6, "ێکی")
        || w.drop(7, "یەکی")
        || w.drop(5, "ێک")
        || w.drop(6, "یەک")
        || w.drop(6, "ەکە")
        || w.drop(5, "کە")
        || w.drop(7, "ەکان")
        || w.drop(6, "کان")
        || w.drop(7, "یانی")
        || w.drop(6, "انی")
        || w.drop(6, "یان")
        || w.drop(5, "ان")
        || w.drop(7, "یانە")
        || w.drop(6, "انە")
        || w.swap(5, "ایە", "ا")
        || w.swap(5, "ەیە", "ە")
        || w.drop(4, "ە")
        || w.drop(4, "ی");
}

pub fn latvian(w: &mut Word) {
    let vowels = w.0.iter().filter(|c| "aeiouāīēū".contains(**c)).count();
    let fits = |(end, least, _): &&(&str, usize, bool)| {
        vowels > *least && w.len() >= end.chars().count() + 3 && w.ends(end)
    };
    let Some((end, _, changes)) = LATVIAN.iter().find(fits) else { return };
    w.cut(end.chars().count());
    if !changes || end.starts_with('u') && (w.swap(0, "kš", "kst") || w.swap(0, "ņņ", "nn")) {
        return;
    }
    for (from, to) in [
        ("pj", "p"),
        ("bj", "b"),
        ("mj", "m"),
        ("vj", "v"),
        ("šņ", "sn"),
        ("žņ", "zn"),
        ("šļ", "sl"),
        ("žļ", "zl"),
        ("ļņ", "ln"),
        ("ļļ", "ll"),
        ("č", "c"),
        ("ļ", "l"),
        ("ņ", "n"),
    ] {
        if w.swap(0, from, to) {
            return;
        }
    }
}

pub fn indonesian(w: &mut Word, all: bool) {
    const KE: u8 = 1;
    const PENG: u8 = 2;
    const DI: u8 = 4;
    const MENG: u8 = 8;
    const TER: u8 = 16;
    const BER: u8 = 32;
    const PE: u8 = 64;
    let vowel = |c: char| "aeiou".contains(c);
    let mut syllables = w.0.iter().filter(|c| vowel(**c)).count() as i32;
    let mut less = |done: bool| {
        syllables -= i32::from(done);
        syllables > 2
    };
    if !less(false) {
        return;
    }
    let done = w.drop(0, "kah lah pun");
    if less(done) {
        let done = w.drop(0, "ku mu") || w.drop(0, "nya");
        less(done);
    }
    if !all || !less(false) {
        return;
    }
    let mut gone = 0;
    let first = |w: &mut Word, gone: &mut u8| {
        let next = |n: usize| w.0.get(n).is_some_and(|c| vowel(*c));
        let (n, what, put) = match () {
            _ if w.starts("meng") => (4, MENG, None),
            _ if w.starts("meny") && next(4) => (3, MENG, Some('s')),
            _ if w.starts("men") || w.starts("mem") => (3, MENG, None),
            _ if w.starts("me") => (2, MENG, None),
            _ if w.starts("peng") => (4, PENG, None),
            _ if w.starts("peny") && next(4) => (3, PENG, Some('s')),
            _ if w.starts("peny") => (4, PENG, None),
            _ if w.starts("pen") && next(3) => (2, PENG, Some('t')),
            _ if w.starts("pen") || w.starts("pem") => (3, PENG, None),
            _ if w.starts("di") => (2, DI, None),
            _ if w.starts("ter") => (3, TER, None),
            _ if w.starts("ke") => (2, KE, None),
            _ => return false,
        };
        w.behead(n);
        if let Some(c) = put {
            w.0[0] = c;
        }
        *gone |= what;
        true
    };
    let second = |w: &mut Word, gone: &mut u8| {
        let (n, what) = match () {
            _ if w.starts("ber") || w.is("belajar") => (3, BER),
            _ if w.starts("be") && w.len() > 4 && !vowel(w.0[2]) && w.0[3] == 'e' && w.0[4] == 'r' => {
                (2, BER)
            }
            _ if w.starts("per") || w.is("pelajar") => (3, 0),
            _ if w.starts("pe") => (2, PE),
            _ => return false,
        };
        w.behead(n);
        *gone |= what;
        true
    };
    let end = |w: &mut Word, gone: u8| {
        (gone & (KE | PENG | PE) == 0 && w.drop(0, "kan"))
            || (gone & (DI | MENG | TER) == 0 && w.drop(0, "an"))
            || (gone & (BER | KE | PENG) == 0 && !w.ends("si") && w.drop(0, "i"))
    };
    let done = first(w, &mut gone);
    if done {
        if less(true) && end(w, gone) && less(true) {
            second(w, &mut gone);
        }
    } else {
        let done = second(w, &mut gone);
        if less(done) {
            end(w, gone);
        }
    }
}

pub fn brazilian(w: &mut Word) {
    let mut c = Word(w.0.iter().collect::<String>().to_lowercase().chars().collect());
    c.map("áâãéêíóôõúüçñ", "aaaeeiooouucn");
    let edge = |c: char| "\"'-,;.?!".contains(c);
    if c.len() >= 2 && edge(c.0[0]) {
        c.behead(1);
    }
    if c.len() >= 2 && edge(c.at(1)) {
        c.cut(1);
    }
    // Neither very short nor very long words are changed at all.
    if c.len() <= 2 || c.len() >= 30 {
        return;
    }
    if c.0.iter().all(|l| is_letter(*l)) {
        brazilian_steps(&mut c);
    }
    *w = c;
}

fn brazilian_steps(w: &mut Word) {
    let vowel = |c: char| "aeiou".contains(c);
    // From where on there are the regions, counted from the end.
    let region = |w: &[char]| -> Option<usize> {
        let last = w.len().checked_sub(1)?;
        let a = w[..last].iter().position(|c| vowel(*c))?;
        let b = a + w[a..last].iter().position(|c| !vowel(*c))?;
        Some(w.len() - b - 1)
    };
    let all = w.0.clone();
    let one = region(&all);
    let two = one.and_then(|n| region(&all[all.len() - n..]));
    let last = all.len() - 1;
    let after =
        |want: bool| all[2.min(last)..last].iter().position(|c| vowel(*c) == want).map(|i| last - i - 2);
    let first = if !vowel(all[1]) { after(true) } else { None };
    let verb = first
        .or_else(|| if vowel(all[0]) && vowel(all[1]) { after(false) } else { None })
        .or_else(|| (all.len() > 3).then(|| all.len() - 3));
    let verb = verb.map(|n| Word(all[all.len() - n..].to_vec()));
    let mut done = false;
    for (end, place, by) in BRAZILIAN {
        let n = end.len();
        let there = match place {
            1 => one.is_some_and(|l| l >= n),
            2 => two.is_some_and(|l| l >= n),
            _ => verb.as_ref().is_some_and(|v| v.len() >= n) && w.at(n + 1) == 'e',
        };
        if there && w.swap(0, end, by) {
            done = true;
            break;
        }
    }
    let Some(verb) = verb else { return };
    if !done {
        if let Some(end) = BRAZILIAN_VERBS.split(' ').find(|e| verb.ends(e)) {
            // As it is in Lucene.
            w.drop(0, if end == "ira" { "ava" } else { end });
            done = true;
        }
    }
    if done {
        if verb.ends("ci") {
            w.drop(0, "i");
        }
    } else if let Some(end) = ["os", "a", "i", "o"].iter().find(|e| verb.ends(e)) {
        w.drop(0, end);
    }
    if verb.ends("e") {
        w.drop(0, "e");
        if verb.ends("gue") {
            w.drop(0, "u");
        } else if verb.ends("cie") {
            w.drop(0, "i");
        }
    }
}

/// The word has to be in small letters, without marks, and with only one kind of sigma.
pub fn greek(w: &mut Word) {
    if w.len() < 4 {
        return;
    }
    let before = w.len();
    greek_irregular(w);
    greek_plural(w);
    greek_verbs(w);
    let _ = w.swap(5, "ματων", "μα") || w.swap(5, "ματοσ", "μα") || w.swap(4, "ματα", "μα");
    if w.len() == before && !cut_by(w, GREEK) && w.len() > 1 && greek_vowel(w, true) {
        w.cut(1);
    }
    let _ = w.drop(0, "εστερ εστατ") || w.drop(0, "οτερ οτατ υτερ υτατ ωτερ ωτατ");
}

fn greek_vowel(w: &Word, y: bool) -> bool {
    "αεηιοω".contains(w.at(1)) || y && w.at(1) == 'υ'
}

fn greek_irregular(w: &mut Word) {
    for (from, n) in [
        ("καθεστωτοσ καθεστωτων γεγονοτοσ γεγονοτων", 4),
        ("καθεστωτα", 3),
        ("τατογιου τατογιων", 4),
        ("γεγονοτα", 3),
        ("καθεστωσ", 2),
        ("σκαγιου σκαγιων ολογιου ολογιων κρεατοσ κρεατων περατοσ περατων τερατοσ τερατων", 4),
        ("τατογια", 3),
        ("γεγονοσ", 2),
        ("φαγιου φαγιων σογιου σογιων", 4),
        ("σκαγια ολογια κρεατα περατα τερατα φαγια σογια φωτοσ φωτων", 3),
        ("κρεασ περασ τερασ φωτα", 2),
        ("φωσ", 1),
    ] {
        if ends_one(w, from) {
            return w.cut(n);
        }
    }
}

/// Takes off one of the endings, unless what is left is said to keep `stays` of it.
fn greek_rule(w: &mut Word, than: usize, endings: &str, stays: &str, keep: impl Fn(&Word) -> bool) -> bool {
    let done = w.drop(than, endings);
    if done && keep(w) {
        w.0.extend(stays.chars());
    }
    done
}

fn greek_plural(w: &mut Word) {
    greek_rule(w, 4, "αδεσ αδων", "αδ", |w| {
        !ends_one(w, "οκ μαμ μαν μπαμπ πατερ γιαγι νταντ κυρ θει πεθερ")
    });
    greek_rule(w, 4, "εδεσ εδων", "εδ", |w| ends_one(w, "οπ ιπ εμπ υπ γηπ δαπ κρασπ μιλ"));
    greek_rule(w, 5, "ουδεσ ουδων", "ουδ", |w| {
        ends_one(w, "αρκ καλιακ πεταλ λιχ πλεξ σκ σ φλ φρ βελ λουλ χν σπ τραγ φε")
    });
    greek_rule(w, 3, "εωσ εων", "ε", |w| is_one(w, "θ δ ελ γαλ ν π ιδ παρ"));
    let _ = greek_rule(w, 2, "ια", "ι", |w| greek_vowel(w, true))
        || greek_rule(w, 3, "ιου ιων", "ι", |w| greek_vowel(w, true));
    let keeps = |w: &Word| {
        let list = "αλ αδ ενδ αμαν αμμοχαλ ηθ ανηθ αντιδ φυσ βρωμ γερ εξωδ καλπ καλλιν καταδ μουλ μπαν \
                    μπαγιατ μπολ μποσ νιτ ξικ συνομηλ πετσ πιτσ πικαντ πλιατσ ποστελν πρωτοδ σερτ συναδ \
                    τσαμ υποδ φιλον φυλοδ χασ";
        greek_vowel(w, true) || is_one(w, list)
    };
    let _ = greek_rule(w, 3, "ικα ικο", "ικ", keeps) || greek_rule(w, 4, "ικου ικων", "ικ", keeps);
}

fn greek_verbs(w: &mut Word) {
    // Rules 7 to 9, for the first and second persons.
    if w.is("αγαμε") {
        w.cut(1);
    } else {
        let _ = w.drop(7, "ηθηκαμε") || w.drop(6, "ουσαμε") || w.drop(5, "αγαμε ησαμε ηκαμε");
        greek_rule(w, 3, "αμε", "αμ", |w| {
            is_one(w, "αναπ αποθ αποκ αποστ βουβ ξεθ ουλ πεθ πικρ ποτ σιχ χ")
        });
    }
    let done = w.drop(8, "ιουντανε")
        || w.drop(7, "ιοντανε")
        || w.drop(0, "ουντανε ηθηκανε")
        || w.drop(6, "ιοτανε")
        || w.drop(0, "οντανε ουσανε")
        || w.drop(5, "αγανε")
        || w.drop(0, "ησανε οτανε ηκανε");
    if done && is_one(w, "τρ τσ") {
        w.0.extend("αγαν".chars());
    }
    greek_rule(w, 3, "ανε", "αν", |w| {
        let list = "βετερ βουλκ βραχμ γ δραδουμ θ καλπουζ καστελ κορμορ λαοπλ μωαμεθ μ μουσουλμ ν ουλ π \
                    πελεκ πλ πολισ πορτολ σαρακατσ σουλτ τσαρλατ ορφ τσιγγ τσοπ φωτοστεφ χ ψυχοπλ αγ ορφ \
                    γαλ γερ δεκ διπλ αμερικαν ουρ πιθ πουριτ σ ζωντ ικ καστ κοπ λιχ λουθηρ μαιντ μελ σιγ \
                    σπ στεγ τραγ τσαγ φ ερ αδαπ αθιγγ αμηχ ανικ ανοργ απηγ απιθ ατσιγγ βασ βασκ βαθυγαλ \
                    βιομηχ βραχυκ διατ διαφ ενοργ θυσ καπνοβιομηχ καταγαλ κλιβ κοιλαρφ λιβ μεγλοβιομηχ \
                    μικροβιομηχ νταβ ξηροκλιβ ολιγοδαμ ολογαλ πενταρφ περηφ περιτρ πλατ πολυδαπ πολυμηχ \
                    στεφ ταβ τετ υπερηφ υποκοπ χαμηλοδαπ ψηλοταβ";
        greek_vowel(w, false) || is_one(w, list)
    });
    w.drop(5, "ησετε");
    greek_rule(w, 3, "ετε", "ετ", |w| {
        let list = "αβαρ βεν εναρ αβρ αδ αθ αν απλ βαρον ντρ σκ κοπ μπορ νιφ παγ παρακαλ σερπ σκελ συρφ \
                    τοκ υ δ εμ θαρρ θ";
        let ends = "οδ αιρ φορ ταθ διαθ σχ ενδ ευρ τιθ υπερθ ραθ ενθ ροθ σθ πυρ αιν συνδ συν συνθ χωρ \
                    πον βρ καθ ευθ εκθ νετ ρον αρκ βαρ βολ ωφελ";
        is_one(w, list) || greek_vowel(w, false) || ends_one(w, ends)
    });
    // Rules 10 to 12.
    if w.drop(5, "οντασ ωντασ") {
        if w.is("αρχ") {
            w.0.extend("οντ".chars());
        }
        if w.ends("κρε") {
            w.0.extend("ωντ".chars());
        }
    }
    let _ = greek_rule(w, 6, "ομαστε", "ομαστ", |w| w.is("ον"))
        || greek_rule(w, 7, "ιομαστε", "ομαστ", |w| w.is("ον"));
    greek_rule(w, 5, "ιεστε", "ιεστ", |w| is_one(w, "π απ συμπ ασυμπ ακαταπ αμεταμφ"));
    greek_rule(w, 4, "εστε", "εστ", |w| is_one(w, "αλ αρ εκτελ ζ μ ξ παρακαλ αρ προ νισ"));
    // Rules 13 to 19, for the past.
    let _ = w.drop(6, "ηθηκεσ") || w.drop(5, "ηθηκα ηθηκε");
    let keeps =
        |w: &Word| is_one(w, "διαθ θ παρακαταθ προσθ συνθ") || ends_one(w, "σκωλ σκουλ ναρθ σφ οθ πιθ");
    let _ = greek_rule(w, 4, "ηκεσ", "ηκ", keeps) || greek_rule(w, 3, "ηκα ηκε", "ηκ", keeps);
    let keeps = |w: &Word| {
        let list = "φαρμακ χαδ αγκ αναρρ βρομ εκλιπ λαμπιδ λεχ μ πατ ρ λ μεδ μεσαζ υποτειν αμ αιθ ανηκ \
                    δεσποζ ενδιαφερ δε δευτερευ καθαρευ πλε τσα";
        let ends = "ποδαρ βλεπ πανταχ φρυδ μαντιλ μαλλ κυματ λαχ ληγ φαγ ομ πρωτ";
        is_one(w, list) || greek_vowel(w, true) || ends_one(w, ends)
    };
    let _ = greek_rule(w, 5, "ουσεσ", "ουσ", keeps) || greek_rule(w, 4, "ουσα ουσε", "ουσ", keeps);
    let keeps = |w: &Word| {
        let list = "αβαστ πολυφ αδηφ παμφ ρ ασπ αφ αμαλ αμαλλι ανυστ απερ ασπαρ αχαρ δερβεν δροσοπ ξεφ \
                    νεοπ νομοτ ολοπ ομοτ προστ προσωποπ συμπ συντ τ υποτ χαρ αειπ αιμοστ ανυπ αποτ αρτιπ \
                    διατ εν επιτ κροκαλοπ σιδηροπ λ ναυ ουλαμ ουρ π τρ μ";
        let ends = "οφ πελ χορτ λλ σφ ρπ φρ πρ λοχ σμην";
        (is_one(w, list) || ends_one(w, ends)) && !is_one(w, "ψοφ ναυλοχ") && !w.ends("κολλ")
    };
    let _ = greek_rule(w, 4, "αγεσ", "αγ", keeps) || greek_rule(w, 3, "αγα αγε", "αγ", keeps);
    let keeps = |w: &Word| is_one(w, "ν χερσον δωδεκαν ερημον μεγαλον επταν");
    let _ = greek_rule(w, 4, "ησου", "ησ", keeps) || greek_rule(w, 3, "ησε ησα", "ησ", keeps);
    greek_rule(w, 4, "ηστε", "ηστ", |w| {
        is_one(w, "ασβ σβ αχρ χρ απλ αειμν δυσχρ ευχρ κοινοχρ παλιμψ")
    });
    let keeps = |w: &Word| is_one(w, "ν ρ σπι στραβομουτσ κακομουτσ εξων");
    let _ = greek_rule(w, 6, "ησουνε ηθουνε", "ουν", keeps) || greek_rule(w, 4, "ουνε", "ουν", keeps);
    let keeps = |w: &Word| is_one(w, "παρασουσ φ χ ωριοπλ αζ αλλοσουσ ασουσ");
    let _ = greek_rule(w, 6, "ησουμε ηθουμε", "ουμ", keeps) || greek_rule(w, 4, "ουμε", "ουμ", keeps);
}

/// The steps for Portuguese and Galician that are known as RSLP, from lists of rules: a line with a
/// name, the least length, whether exceptions are whole words, and endings one of which has to be
/// there; then a line for each rule with ending, least length of the rest, what follows, exceptions.
struct Step {
    least: usize,
    whole: bool,
    only: Vec<&'static str>,
    rules: Vec<(&'static str, usize, &'static str, Vec<&'static str>)>,
}

type Steps = HashMap<&'static str, Step>;

fn steps(rules: &'static str) -> Steps {
    let list = |s: &'static str| s.split(',').filter(|s| !s.is_empty()).collect::<Vec<_>>();
    let (mut out, mut name) = (Steps::new(), "");
    for line in rules.lines() {
        let mut l = line.trim_start().split('|');
        let mut next = || l.next().unwrap_or_default();
        if line.starts_with(' ') {
            let rule = (next(), next().parse().unwrap_or(0), next(), list(next()));
            out.get_mut(name).expect("a step comes before its rules").rules.push(rule);
        } else {
            name = next();
            let least = next().parse().unwrap_or(0);
            out.insert(name, Step { least, whole: next() == "1", only: list(next()), rules: vec![] });
        }
    }
    for s in out.values_mut().filter(|s| s.least == 0) {
        s.least = s.rules.iter().map(|r| r.0.chars().count() + r.1).min().unwrap_or(0);
    }
    out
}

static PORTUGUESE: LazyLock<Steps> = LazyLock::new(|| steps(include_str!("portuguese.txt")));
static GALICIAN: LazyLock<Steps> = LazyLock::new(|| steps(include_str!("galician.txt")));

/// Whether the word is another one after it.
fn step(w: &mut Word, steps: &Steps, name: &str) -> bool {
    let s = &steps[name];
    if w.len() < s.least || !s.only.is_empty() && !s.only.iter().any(|e| w.ends(e)) {
        return false;
    }
    let found = s.rules.iter().find(|(end, least, _, but)| {
        w.len() >= end.chars().count() + least
            && w.ends(end)
            && !but.iter().any(|e| if s.whole { w.is(e) } else { w.ends(e) })
    });
    found.is_some_and(|(end, _, by, _)| {
        let n = w.len();
        w.swap(0, end, by);
        w.len() != n
    })
}

pub fn portuguese_plural(w: &mut Word) {
    step(w, &PORTUGUESE, "Plural");
}

pub fn galician_plural(w: &mut Word) {
    step(w, &GALICIAN, "Plural");
}

pub fn portuguese(w: &mut Word) {
    for s in ["Plural", "Adverb", "Feminine", "Augmentative"] {
        step(w, &PORTUGUESE, s);
    }
    let _ = step(w, &PORTUGUESE, "Noun") || step(w, &PORTUGUESE, "Verb") || step(w, &PORTUGUESE, "Vowel");
    w.map("àáâãäåçèéêëìíîïñòóôõöùúûüýÿ", "aaaaaaceeeeiiiinooooouuuuyy");
}

pub fn galician(w: &mut Word) {
    for s in ["Plural", "Unification", "Adverb"] {
        step(w, &GALICIAN, s);
    }
    while step(w, &GALICIAN, "Augmentative") {}
    let _ = step(w, &GALICIAN, "Noun") || step(w, &GALICIAN, "Verb");
    step(w, &GALICIAN, "Vowel");
    w.map("áéêíóú", "aeeiou");
}

/// Characters that are replaced or, where there is nothing for them, left out.
fn replace(s: &str, from: &str, to: &str, not: &str) -> String {
    let one = |c: char| match from.chars().position(|f| f == c) {
        Some(i) => to.chars().nth(i),
        None => (!not.contains(c)).then_some(c),
    };
    s.chars().filter_map(one).collect()
}

/// Vowel signs and the like, which most texts are written without.
const HARAKAT: &str = "\u{640}\u{64b}\u{64c}\u{64d}\u{64e}\u{64f}\u{650}\u{651}\u{652}";

pub fn arabic_letters(s: &str) -> String {
    replace(s, "\u{622}\u{623}\u{625}\u{649}\u{629}", "\u{627}\u{627}\u{627}\u{64a}\u{647}", HARAKAT)
}

pub fn persian_letters(s: &str) -> String {
    replace(s, "\u{6cc}\u{6d2}\u{6a9}\u{6c0}\u{6c1}", "\u{64a}\u{64a}\u{643}\u{647}\u{647}", "\u{654}")
}

pub fn sorani_letters(s: &str) -> String {
    static FORMAT: LazyLock<Class> = LazyLock::new(|| Class::new(r"\p{Cf}"));
    let (mut l, mut i): (Vec<char>, _) = (s.chars().collect(), 0);
    while i < l.len() {
        match l[i] {
            '\u{64a}' | '\u{649}' => l[i] = '\u{6cc}',
            '\u{643}' => l[i] = '\u{6a9}',
            '\u{647}' if i + 1 == l.len() => l[i] = '\u{6d5}',
            '\u{629}' => l[i] = '\u{6d5}',
            '\u{6be}' => l[i] = '\u{647}',
            '\u{631}' if i == 0 => l[i] = '\u{695}',
            '\u{692}' => l[i] = '\u{695}',
            c if HARAKAT.contains(c) || FORMAT.has(c) => {
                if c == '\u{200c}' && i > 0 && l[i - 1] == '\u{647}' {
                    l[i - 1] = '\u{6d5}';
                }
                l.remove(i);
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    l.into_iter().collect()
}

pub fn hindi_letters(s: &str) -> String {
    let s = s.replace("\u{928}\u{94d}", "\u{902}");
    let from = "\u{901}\u{929}\u{931}\u{934}\u{958}\u{959}\u{95a}\u{95b}\u{95c}\u{95d}\u{95e}\u{95f}\
                \u{945}\u{946}\u{949}\u{94a}\u{90d}\u{90e}\u{911}\u{912}\u{972}\u{906}\u{908}\u{90a}\
                \u{960}\u{961}\u{910}\u{914}\u{940}\u{942}\u{944}\u{963}\u{948}\u{94c}";
    let to = "\u{902}\u{928}\u{930}\u{933}\u{915}\u{916}\u{917}\u{91c}\u{921}\u{922}\u{92b}\u{92f}\
              \u{947}\u{947}\u{94b}\u{94b}\u{90f}\u{90f}\u{913}\u{913}\u{905}\u{905}\u{907}\u{909}\
              \u{90b}\u{90c}\u{90f}\u{913}\u{93f}\u{941}\u{943}\u{962}\u{947}\u{94b}";
    replace(&s, from, to, "\u{93c}\u{200d}\u{200c}\u{94d}")
}

pub fn indic_letters(s: &str) -> String {
    // The nine scripts follow each other in blocks of 128.
    let script = |c: char| (0x900..0xd80).contains(&(c as u32)).then(|| (c as u32 - 0x900) / 0x80);
    let (mut l, mut i): (Vec<char>, _) = (s.chars().collect(), 0);
    while i < l.len() {
        let (a, b, c) = (l[i], l.get(i + 1).copied(), l.get(i + 2).copied());
        i += 1;
        let (Some(n), Some(b)) = (script(a), b) else { continue };
        if script(b) != Some(n) {
            continue;
        }
        let place = |c: char| (c as u32 % 0x80) as u8;
        let c = match c {
            Some('\u{200d}') => 0xff,
            Some(c) if script(c) == Some(n) => place(c),
            _ => 0,
        };
        let found = INDIC.iter().find(|(x, y, z, _, scripts)| {
            *x == place(a) && *y == place(b) && (*z == 0 || *z == c) && scripts & (1 << n) != 0
        });
        if let Some((_, _, z, to, _)) = found {
            l[i - 1] = char::from_u32(0x900 + n * 0x80 + *to as u32).unwrap_or(a);
            l.drain(i..i + 1 + usize::from(*z != 0));
        }
    }
    l.into_iter().collect()
}

pub fn bengali_letters(s: &str) -> String {
    let mut l: Vec<char> = s.chars().collect();
    let mut i = 0isize;
    while (i as usize) < l.len() {
        let n = i as usize;
        let back = |k: usize| n.checked_sub(k).map(|i| l[i]);
        match l[n] {
            '\u{981}' => {
                l.remove(n);
                i -= 1;
            }
            '\u{9c0}' => l[n] = '\u{9bf}',
            '\u{9c2}' => l[n] = '\u{9c1}',
            '\u{995}' if l[n..].starts_with(&['\u{995}', '\u{9cd}', '\u{9bf}']) => {
                l.remove(n + 2);
                if n == 0 {
                    l[0] = '\u{996}';
                    l.remove(1);
                } else {
                    l[n + 1] = '\u{996}';
                }
            }
            '\u{999}' => l[n] = '\u{982}',
            '\u{9af}' if back(1) == Some('\u{9cd}') => {
                if n == 2 {
                    l[1] = '\u{9c7}';
                    if l.get(3) == Some(&'\u{9be}') {
                        l.remove(3);
                    }
                    l.remove(2);
                    i -= 1;
                } else {
                    l.drain(n - 1..=n);
                    i -= 2;
                }
            }
            '\u{9ac}' if back(1) == Some('\u{9cd}') => {
                if n == 2 || n >= 5 && back(3) == Some('\u{9cd}') {
                    l.drain(n - 1..=n);
                    i -= 2;
                } else if n >= 2 {
                    l[n - 1] = l[n - 2];
                    l.remove(n);
                    i -= 1;
                }
            }
            '\u{983}' if n + 1 < l.len() => l[n] = l[n + 1],
            '\u{983}' if l.len() <= 3 => l[n] = '\u{9b9}',
            '\u{983}' => {
                l.remove(n);
            }
            '\u{9b6}' | '\u{9b7}' => l[n] = '\u{9b8}',
            '\u{9a3}' => l[n] = '\u{9a8}',
            '\u{9dc}' | '\u{9dd}' => l[n] = '\u{9b0}',
            '\u{9ce}' => l[n] = '\u{9a4}',
            _ => {}
        }
        i += 1;
    }
    l.into_iter().collect()
}

/// An older stemmer for German, by Jörg Caumanns.
pub fn german_old(w: &mut Word) {
    let lower = w.0.iter().collect::<String>().to_lowercase();
    w.0 = lower.chars().collect();
    if !w.0.iter().all(|c| is_letter(*c)) {
        return;
    }
    let mut more = 0;
    let mut i = 0;
    while i < w.len() {
        let c = w.0[i];
        if i > 0 && c == w.0[i - 1] {
            w.0[i] = '*';
        } else {
            match c {
                'ä' => w.0[i] = 'a',
                'ö' => w.0[i] = 'o',
                'ü' => w.0[i] = 'u',
                'ß' => {
                    w.0[i] = 's';
                    w.0.insert(i + 1, 's');
                    more += 1;
                }
                _ => {}
            }
        }
        let next = |n: usize| w.0.get(i + n).copied();
        let (by, n) = match (w.0[i], next(1)) {
            ('s', Some('c')) if next(2) == Some('h') => ('$', 2),
            ('c', Some('h')) => ('§', 1),
            ('e', Some('i')) => ('%', 1),
            ('i', Some('e')) => ('&', 1),
            ('i', Some('g')) => ('#', 1),
            ('s', Some('t')) => ('!', 1),
            (c, _) => (c, 0),
        };
        w.0[i] = by;
        w.0.drain(i + 1..i + 1 + n);
        more += n;
        i += 1;
    }
    let strip = |w: &mut Word| {
        while w.len() > 3 {
            let n = w.len() + more;
            let two = n > 5 && w.ends("nd") || n > 4 && (w.ends("em") || w.ends("er"));
            if two {
                w.cut(2);
            } else if matches!(w.at(1), 'e' | 's' | 'n' | 't') {
                w.cut(1);
            } else {
                break;
            }
        }
    };
    strip(w);
    if w.len() > 5 && w.ends("erin*") {
        w.cut(1);
        strip(w);
    }
    w.swap(0, "z", "x");
    let mut out: Vec<char> = Vec::with_capacity(w.len() + more);
    for c in &w.0 {
        match c {
            '*' => out.extend(out.last().copied()),
            '$' => out.extend("sch".chars()),
            '§' => out.extend("ch".chars()),
            '%' => out.extend("ei".chars()),
            '&' => out.extend("ie".chars()),
            '#' => out.extend("ig".chars()),
            '!' => out.extend("st".chars()),
            c => out.push(*c),
        }
    }
    if out.len() > 4 {
        if let Some(i) = out.windows(4).position(|w| w == ['g', 'e', 'g', 'e']) {
            out.drain(i..i + 2);
        }
    }
    w.0 = out;
}
