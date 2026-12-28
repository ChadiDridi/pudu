//! The routing of documents: which part of a divided index they are in, and which parts a request is about.

use super::*;

/// The most bytes that Elasticsearch takes, too.
pub(super) const MAX_ROUTING: usize = 32_766;

/// Which parts of indices are asked: those where documents with some routings are.
#[derive(Clone, Default, Debug)]
pub struct Routes {
    /// What the request says.
    given: Option<BTreeSet<String>>,
    /// The routings of the aliases by which an index was found, if it was found by nothing else.
    aliases: BTreeMap<String, Vec<BTreeSet<String>>>,
}

fn list(s: &str) -> BTreeSet<String> {
    s.split(',').map(str::trim).filter(|r| !r.is_empty()).map(str::to_string).collect()
}

impl Routes {
    /// What is known from the names of indices, by which way each of them was found. `None` is a way that has no
    /// routing.
    pub(super) fn by_ways(ways: impl Iterator<Item = (String, Vec<Option<String>>)>) -> Routes {
        let one = |(n, l): (String, Vec<Option<String>>)| {
            let l: Option<Vec<_>> = l.iter().map(|r| r.as_deref().map(list)).collect();
            Some((n, l.filter(|l| !l.is_empty())?))
        };
        Routes { given: None, aliases: ways.filter_map(one).collect() }
    }

    /// The same for a request that asks for some routings.
    pub fn asked(mut self, given: Option<&str>) -> Routes {
        self.given = given.map(list).filter(|l| !l.is_empty());
        self
    }

    /// Where one document is, by its routing or its id.
    pub fn to(by: &str) -> Routes {
        Routes { given: Some([by.to_string()].into()), aliases: BTreeMap::new() }
    }

    /// The routings that count for an index. `None` if it is about all of its documents.
    fn of(&self, index: &str) -> Option<BTreeSet<String>> {
        let Some(l) = self.aliases.get(index) else { return self.given.clone() };
        let both = |a: &BTreeSet<String>| match &self.given {
            Some(g) => a & g,
            None => a.clone(),
        };
        // As in Elasticsearch, a routing that no alias has asks for everything.
        Some(l.iter().flat_map(both).collect()).filter(|l: &BTreeSet<_>| !l.is_empty())
    }

    /// The parts of a divided index that are asked. `None` if that is all of them.
    pub fn parts(&self, i: &Idx) -> Option<BTreeSet<u32>> {
        let n = i.groups()?.len() as u32;
        if !i.is_routed() {
            return None;
        }
        Some(self.of(&i.name)?.iter().map(|r| part_of(r, n)).collect())
    }
}

impl Resolved {
    pub fn new(list: Vec<Arc<Idx>>, sights: Option<Value>) -> Resolved {
        Resolved { list, sights, clusters: None, routes: Routes::default() }
    }

    /// Whether some parts of indices are left out.
    pub fn is_routed(&self) -> bool {
        self.list.iter().any(|i| self.routes.parts(i).is_some())
    }
}

impl Op {
    pub fn set_routing(&mut self, r: Option<String>) {
        let (Op::Index { routing, .. } | Op::Update { routing, .. } | Op::Delete { routing, .. }) = self;
        *routing = r;
    }

    pub fn id(&self) -> Option<&str> {
        match self {
            Op::Index { id, .. } => id.as_deref(),
            Op::Update { id, .. } | Op::Delete { id, .. } => Some(id),
        }
    }

    pub fn routing(&self) -> Option<&str> {
        match self {
            Op::Index { routing, .. } | Op::Update { routing, .. } | Op::Delete { routing, .. } => {
                routing.as_deref()
            }
        }
    }
}

impl Doc {
    /// The routing it has after an update that comes with this one, which can be there to move it.
    pub fn routing_after(self, new: &Option<String>, moves: bool) -> Option<String> {
        new.clone().filter(|_| moves).or(self.routing)
    }
}

impl Idx {
    /// Whether the routing of a document says in which part it is, and not its id.
    pub fn is_routed(&self) -> bool {
        self.mapping.read().routed
    }

    /// What says in which part a document is.
    pub fn place_of<'a>(&self, id: &'a str, routing: Option<&'a str>) -> &'a str {
        routing.filter(|_| self.is_routed()).unwrap_or(id)
    }

    /// The routing that a stored document came with.
    pub fn routing(&self, s: &Searcher, a: DocAddress) -> Result<Option<String>> {
        let cols = self.stamp_columns(s.segment_reader(a.segment_ord))?;
        let Some((c, n)) = cols.routing.as_ref().and_then(|c| Some((c, c.ords().first(a.doc_id)?))) else {
            return Ok(None);
        };
        let mut out = String::new();
        c.ord_to_str(n, &mut out)?;
        Ok(Some(out))
    }
}

impl Engine {
    /// The routing for one document that is read or written under a name of an index: the one that it was asked for
    /// with, or the one that belongs to the name.
    pub fn routing_for(&self, name: &str, i: &Idx, given: Option<&str>) -> Result<Option<String>, EsError> {
        let given = given.filter(|r| !r.is_empty());
        let name = &*date_name(name).map_err(|e| EsError::of(&e))?;
        let own = {
            let s = self.state.read();
            let alias = s.sections.get("aliases").and_then(|l| l.get(name));
            alias.and_then(|a| a.get(&i.name)?.get("index_routing")?.as_str()).map(str::to_string)
        };
        if let (Some(own), Some(r)) = (&own, given.filter(|r| own.as_deref() != Some(*r))) {
            let m = format!(
                "Alias [{name}] has index routing associated with it [{own}], and was provided with routing value \
                 [{r}], rejecting operation"
            );
            return Err(EsError::bad("illegal_argument_exception", m));
        }
        Ok(own.or(given.map(str::to_string)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routings_of_requests_and_aliases() {
        let set = |l: &[&str]| Some(l.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>());
        let ways = |l: &[Option<&str>]| {
            let l = l.iter().map(|r| r.map(String::from)).collect();
            Routes::by_ways([("i".to_string(), l)].into_iter())
        };
        assert_eq!(Routes::default().of("i"), None);
        assert_eq!(Routes::default().asked(Some("a, b,,")).of("i"), set(&["a", "b"]));
        assert_eq!(Routes::default().asked(Some("")).of("i"), None);
        assert_eq!(ways(&[Some("a,b")]).of("i"), set(&["a", "b"]));
        assert_eq!(ways(&[Some("a,b")]).of("j"), None);
        assert_eq!(ways(&[Some("a"), Some("c")]).of("i"), set(&["a", "c"]));
        // Found by its own name as well, all of it counts.
        assert_eq!(ways(&[Some("a"), None]).of("i"), None);
        assert_eq!(ways(&[Some("a"), None]).asked(Some("b")).of("i"), set(&["b"]));
        assert_eq!(ways(&[Some("a,b")]).asked(Some("b,c")).of("i"), set(&["b"]));
        assert_eq!(ways(&[Some("a,b")]).asked(Some("c")).of("i"), None);
    }
}
