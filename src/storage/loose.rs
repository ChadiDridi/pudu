//! Documents that are in no index, but can be searched as if they were alone in one. That is how `percolate` finds out
//! which of the stored queries match a document.

use tantivy::directory::RamDirectory;
use tantivy::indexer::SingleSegmentIndexWriter;
use tantivy::tokenizer::TokenizerManager;
use tantivy::DocId;

use super::abroad::nothing;
use super::*;

/// Decides only how large the tables are that the words are counted in at first. They grow.
const ROOM: usize = 1 << 20;

pub struct Loose {
    /// That of the index they are for, with what was new in them.
    pub mapping: Mapping,
    pub fields: Fields,
    pub searcher: Searcher,
    pub sources: Vec<Value>,
    /// The number of each of them. Those between are objects of `nested` fields.
    own: Vec<DocId>,
}

impl Loose {
    pub fn new(mapping: &Mapping, docs: Vec<Value>) -> Result<Loose> {
        let mut mapping = mapping.clone();
        let (schema, fields) = schema();
        let words = if mapping.analyzed { unpack() } else { analyzer() };
        let known = TokenizerManager::default();
        known.register(TOKENIZER, words);
        let builder = Index::builder().schema(schema).tokenizers(known);
        let mut w: SingleSegmentIndexWriter =
            builder.single_segment_index_writer(RamDirectory::create(), ROOM)?;
        let (mut own, mut all) = (Vec::with_capacity(docs.len()), 0);
        for d in &docs {
            let mut flat = Flat::default();
            mapping.flatten(d.as_object().unwrap_or(&Map::new()), &mut flat)?;
            let mut l = raws(&fields, &mapping, "", flat, 1024)?;
            // Scripts can ask for it.
            l.iter_mut()
                .last()
                .into_iter()
                .for_each(|r| r.doc.add_bytes(fields.source, d.to_string().as_bytes()));
            all += l.len() as DocId;
            own.push(all - 1);
            l.into_iter().try_for_each(|r| w.add_document(r.finish()))?;
        }
        let reader = w.finalize()?.reader_builder().reload_policy(ReloadPolicy::Manual).try_into()?;
        Ok(Loose { mapping, fields, searcher: reader.searcher(), sources: docs, own })
    }

    /// Which of the documents has a number. `None` if it is an object inside of one.
    pub fn place(&self, d: DocId) -> Option<usize> {
        self.own.binary_search(&d).ok()
    }

    pub fn number(&self, place: usize) -> Option<DocId> {
        self.own.get(place).copied()
    }
}

/// A searcher that finds nothing, to see whether a query could be asked.
pub fn blank(analyzed: bool) -> Result<(Searcher, Fields)> {
    let (_, reader, fields) = nothing(analyzed)?;
    Ok((reader.searcher(), fields))
}
