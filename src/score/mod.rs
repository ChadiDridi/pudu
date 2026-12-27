//! Searches for words that count as much as in Elasticsearch, where Apache Lucene gives the scores: the same
//! statistics, the same formulas and the same way to round. Each query prints itself the way it does there.
//!
//! Without scores, most of this comes down to queries of Tantivy.

mod combine;
mod phrase;
mod stats;
mod words;

pub use combine::{gathered, Bool, Boosted, Constant, DisMax, Every, Nothing};
pub use phrase::{near, places, At, Phrase, Slot, Span, Spans};
pub use stats::{Kind, Place};
pub use words::{AnyOf, Combined, Part};

pub type Q = Box<dyn tantivy::query::Query>;
