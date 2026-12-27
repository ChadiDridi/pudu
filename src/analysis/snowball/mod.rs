//! Stemmers that Snowball (https://snowballstem.org, BSD licence) generated. The files are those of the
//! crate `tantivy-stemmers` 0.4.0, see LICENSE, and for Serbian of `rust-stemmers` 2.0.0 (MIT). Places
//! where they were changed so that the results are those of Lucene say `Changed`.

#![allow(dead_code)]

mod among;
pub mod env;
mod arabic;
mod armenian;
mod basque;
mod catalan;
mod danish;
mod dutch;
mod english;
mod estonian;
mod finnish;
mod french;
mod german;
mod hungarian;
mod irish;
mod italian;
mod lithuanian;
mod lovins;
mod norwegian;
mod porter;
mod portuguese;
mod romanian;
mod russian;
mod serbian;
mod spanish;
mod swedish;
mod turkish;

pub type Stemmer = fn(&mut env::SnowballEnv) -> bool;

pub fn stemmer(name: &str) -> Option<Stemmer> {
    Some(match name {
        "arabic" => arabic::stem,
        "armenian" => armenian::stem,
        "basque" => basque::stem,
        "catalan" => catalan::stem,
        "danish" => danish::stem,
        "dutch" => dutch::stem,
        "english" => english::stem,
        "estonian" => estonian::stem,
        "finnish" => finnish::stem,
        "french" => french::stem,
        "german" => german::stem,
        "hungarian" => hungarian::stem,
        "irish" => irish::stem,
        "italian" => italian::stem,
        "lithuanian" => lithuanian::stem,
        "lovins" => lovins::stem,
        "norwegian" => norwegian::stem,
        "porter" => porter::stem,
        "portuguese" => portuguese::stem,
        "romanian" => romanian::stem,
        "russian" => russian::stem,
        "serbian" => serbian::stem,
        "spanish" => spanish::stem,
        "swedish" => swedish::stem,
        "turkish" => turkish::stem,
        _ => return None,
    })
}
