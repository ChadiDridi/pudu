//! Searches for words that count as much as in Elasticsearch, where Apache Lucene gives the scores: the same
//! statistics, the same formulas and the same way to round. Each query prints itself the way it does there.
//!
//! Without scores, most of this comes down to queries of Tantivy.

mod combine;
pub mod covering;
pub mod feature;
mod heap;
mod intervals;
pub mod joined;
pub mod numbers;
mod phrase;
mod spans;
mod stats;
mod words;

pub use combine::{gathered, Bool, Boosted, Constant, DisMax, Every, Maybe, Nothing, Same};
pub use heap::Heap;
pub use intervals::{Alike, Beside, Intervals, Source, Test, TooMany};
pub use joined::Joined;
pub use phrase::{frequency, places, Phrase, Slot};
pub use spans::{Hit, Span, Spans, Taken, Tree};
pub use stats::{length, rarity, rounded, Kind, Place, Totals};
pub use words::{AnyOf, Combined, Part};

pub type Q = Box<dyn tantivy::query::Query>;
