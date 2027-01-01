//! What is stored of a document, read without a copy of all in the form that Tantivy has for documents.

use tantivy::schema::document::{
    DeserializeError, DocumentDeserialize, DocumentDeserializer, ValueDeserialize, ValueDeserializer,
    ValueVisitor,
};

/// The id is the only text that is stored, and all else are sources.
#[derive(Default)]
pub struct Row {
    pub id: Option<String>,
    /// The one that is shown, and what is kept beside it.
    pub sources: Vec<Vec<u8>>,
}

enum Piece {
    Id(String),
    Source(Vec<u8>),
}

struct Pieces;

impl ValueVisitor for Pieces {
    type Value = Piece;

    fn visit_string(&self, s: String) -> Result<Piece, DeserializeError> {
        Ok(Piece::Id(s))
    }

    fn visit_bytes(&self, b: Vec<u8>) -> Result<Piece, DeserializeError> {
        Ok(Piece::Source(b))
    }
}

impl ValueDeserialize for Piece {
    fn deserialize<'de, D: ValueDeserializer<'de>>(d: D) -> Result<Piece, DeserializeError> {
        d.deserialize_any(Pieces)
    }
}

impl DocumentDeserialize for Row {
    fn deserialize<'de, D: DocumentDeserializer<'de>>(mut d: D) -> Result<Row, DeserializeError> {
        let mut out = Row::default();
        while let Some((_, piece)) = d.next_field()? {
            match piece {
                Piece::Id(s) => out.id = out.id.or(Some(s)),
                Piece::Source(b) => out.sources.push(b),
            }
        }
        Ok(out)
    }
}

impl Row {
    /// The source that is shown. Objects of nested fields have none, and it is empty if the index does not keep it.
    pub fn source(self) -> Option<Vec<u8>> {
        self.sources.into_iter().next()
    }
}
