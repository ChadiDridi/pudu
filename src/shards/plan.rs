//! Which nodes have which group of parts.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use crate::cluster::raft::Members;

/// Everything about the groups, the same on all nodes.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Plan {
    /// Counts the changes.
    pub version: u64,
    /// The last number a group got. They are never used again.
    pub last: u32,
    pub copies: usize,
    pub groups: BTreeMap<u32, Group>,
}

/// Some nodes that have the same parts of indices, and agree on every change of them.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Group {
    /// Who should take part.
    pub target: Members,
    /// Who began it. They all have to be there once, and never change.
    pub first: Members,
    /// It had a leader. Before that it gets no data.
    pub founded: bool,
    /// Until then: the lost groups whose place it takes, see `rescue`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub was: Vec<u32>,
}

impl Plan {
    /// Gives up a group. Another one takes its place, and a node begins that alone.
    pub fn renew(&mut self, g: u32, node: &str) {
        let Some(old) = self.groups.remove(&g) else { return };
        let version = old.target.version + 1;
        let mut was = if old.founded { vec![] } else { old.was };
        was.push(g);
        let new = Group {
            first: Members { data: vec![node.to_string()], witness: vec![], version },
            target: Members { version: version + 1, ..old.target },
            founded: false,
            was,
        };
        self.last += 1;
        self.groups.insert(self.last, new);
        self.version += 1;
    }

    /// Groups that can get data.
    pub fn ready(&self) -> impl Iterator<Item = u32> + '_ {
        self.groups.iter().filter(|(_, g)| g.founded).map(|(n, _)| *n)
    }

    /// Whether all groups can get data.
    pub fn is_ready(&self) -> bool {
        !self.groups.is_empty() && self.groups.values().all(|g| g.founded)
    }
}

/// Whether a group needs a node that only votes: with an even number of copies, half of them would
/// not be enough to go on without the other half.
pub fn wants_witness(nodes: usize, copies: usize) -> bool {
    copies % 2 == 0 && nodes > copies
}

#[derive(Clone)]
struct Draft {
    data: Vec<usize>,
    witness: Option<usize>,
    /// What each node did in it before.
    was_data: Vec<usize>,
    was_witness: Option<usize>,
    /// Those who begin it did not meet yet, so that nothing about it can change.
    fixed: bool,
}

/// Spreads the groups over the nodes: all get as many copies as the others, and as few as possible
/// have to move. Without anything to do, the result is what there was.
pub fn place(nodes: &[String], shards: usize, copies: usize, old: &Plan) -> Plan {
    let mut plan = old.clone();
    plan.copies = copies;
    let at: HashMap<&str, usize> = nodes.iter().enumerate().map(|(i, n)| (n.as_str(), i)).collect();
    let ids = |l: &[String]| l.iter().filter_map(|n| at.get(n.as_str()).copied()).collect::<Vec<_>>();
    // One that can never begin has no data either. Another one takes its place. But if it took the
    // place of one with data, there are indices that need it.
    plan.groups.retain(|_, g| {
        g.founded
            || !g.was.is_empty()
            || g.first.data.iter().chain(&g.first.witness).all(|n| at.contains_key(n.as_str()))
    });
    while plan.groups.len() < shards {
        plan.last += 1;
        plan.groups.insert(plan.last, Group::default());
    }
    let mut drafts: Vec<Draft> = plan
        .groups
        .values()
        .map(|g| {
            let (data, witness) = (ids(&g.target.data), ids(&g.target.witness).first().copied());
            let fixed = !g.founded && !g.first.data.is_empty();
            Draft { was_data: data.clone(), data, was_witness: witness, witness, fixed }
        })
        .collect();
    let copies = copies.min(nodes.len());
    let load = |l: &[Draft]| {
        let mut n = vec![0usize; nodes.len()];
        l.iter().flat_map(|d| &d.data).for_each(|i| n[*i] += 1);
        n
    };
    // How often two nodes have the same group. The fewer, the better the work of one that fails is
    // spread over the others.
    let together = |l: &[Draft], a: usize, with: &[usize]| {
        l.iter().filter(|d| d.data.contains(&a)).flat_map(|d| &d.data).filter(|b| with.contains(b)).count()
    };
    for g in 0..drafts.len() {
        if drafts[g].fixed {
            continue;
        }
        while drafts[g].data.len() > copies {
            let n = load(&drafts);
            let d = &mut drafts[g].data;
            let most = (0..d.len()).max_by_key(|i| n[d[*i]]).unwrap();
            d.remove(most);
        }
        while drafts[g].data.len() < copies {
            let n = load(&drafts);
            let d = &drafts[g];
            let best = (0..nodes.len()).filter(|i| !d.data.contains(i)).min_by_key(|i| {
                let turn = (i + nodes.len() - g % nodes.len()) % nodes.len();
                (d.was_witness == Some(*i), n[*i], together(&drafts, *i, &d.data), turn)
            });
            drafts[g].data.push(best.unwrap());
        }
    }
    // Each step makes the difference smaller.
    loop {
        let n = load(&drafts);
        let (hi, lo) = (
            (0..n.len()).max_by_key(|i| n[*i]).unwrap_or(0),
            (0..n.len()).min_by_key(|i| n[*i]).unwrap_or(0),
        );
        if n.is_empty() || n[hi] < n[lo] + 2 {
            break;
        }
        let can = |d: &&mut Draft| !d.fixed && d.data.contains(&hi) && !d.data.contains(&lo);
        // Best one where nobody has to change from voting to keeping data.
        let Some(d) = drafts.iter_mut().filter(can).min_by_key(|d| {
            (d.was_witness == Some(lo), !d.was_data.contains(&lo) && d.was_data.contains(&hi))
        }) else {
            break;
        };
        let i = d.data.iter().position(|i| *i == hi).unwrap();
        d.data[i] = lo;
    }
    let wants = wants_witness(nodes.len(), copies);
    let votes = |l: &[Draft]| {
        let mut n = vec![0usize; nodes.len()];
        l.iter().filter_map(|d| d.witness).for_each(|i| n[i] += 1);
        n
    };
    for g in 0..drafts.len() {
        let d = &mut drafts[g];
        if d.fixed || wants && d.witness.is_some_and(|w| !d.data.contains(&w)) {
            continue;
        }
        d.witness = None;
        if wants {
            let n = votes(&drafts);
            let d = &drafts[g];
            let free = (0..nodes.len()).filter(|i| !d.data.contains(i));
            let best = free.min_by_key(|i| (d.was_data.contains(i), n[*i], *i));
            drafts[g].witness = best;
        }
    }
    for _ in 0..drafts.len() * nodes.len() {
        let n = votes(&drafts);
        let (Some(hi), Some(lo)) = ((0..n.len()).max_by_key(|i| n[*i]), (0..n.len()).min_by_key(|i| n[*i]))
        else {
            break;
        };
        let can = |d: &&mut Draft| {
            !d.fixed && d.witness == Some(hi) && !d.data.contains(&lo) && !d.was_data.contains(&lo)
        };
        match drafts.iter_mut().find(can).filter(|_| n[hi] >= n[lo] + 2) {
            Some(d) => d.witness = Some(lo),
            None => break,
        }
    }
    for (g, d) in plan.groups.values_mut().zip(drafts) {
        if d.fixed {
            continue;
        }
        let names = |l: &[usize]| l.iter().map(|i| nodes[*i].clone()).collect::<Vec<_>>();
        let witness: Vec<usize> = d.witness.into_iter().collect();
        let new = Members { data: names(&d.data), witness: names(&witness), version: g.target.version };
        if g.first.data.is_empty() {
            g.first = Members { version: 1, ..new };
            g.target = g.first.clone();
        } else if !new.is(&g.target) {
            g.target = Members { version: new.version + 1, ..new };
        }
    }
    if plan != *old {
        plan.version += 1;
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(l: std::ops::Range<usize>) -> Vec<String> {
        l.map(|i| format!("n{i:02}")).collect()
    }

    fn check(nodes: &[String], shards: usize, copies: usize, p: &Plan) {
        assert!(p.groups.len() >= shards);
        let mut load: HashMap<&str, usize> = nodes.iter().map(|n| (n.as_str(), 0)).collect();
        for g in p.groups.values() {
            let t = &g.target;
            assert_eq!(t.data.len(), copies, "{t:?}");
            assert_eq!(t.witness.len(), usize::from(wants_witness(nodes.len(), copies)), "{t:?}");
            let mut all: Vec<_> = t.data.iter().chain(&t.witness).collect();
            all.sort();
            all.dedup();
            assert_eq!(all.len(), t.data.len() + t.witness.len(), "{t:?}");
            t.data.iter().for_each(|n| *load.get_mut(n.as_str()).unwrap() += 1);
            assert!(t.witness.iter().all(|n| nodes.contains(n)));
        }
        let (hi, lo) = (load.values().max().unwrap(), load.values().min().unwrap());
        assert!(hi - lo <= 1, "{load:?}");
    }

    fn found(p: &mut Plan) {
        p.groups.values_mut().for_each(|g| g.founded = true);
    }

    fn moved(a: &Plan, b: &Plan) -> usize {
        let old = |g: &u32, n: &String| a.groups.get(g).is_none_or(|g| g.target.data.contains(n));
        b.groups.iter().map(|(g, x)| x.target.data.iter().filter(|n| !old(g, n)).count()).sum()
    }

    #[test]
    fn everything_is_balanced() {
        for n in 1..9 {
            for copies in 1..=n {
                for shards in [1, 2, n, n + 1, 3 * n] {
                    let nodes = names(0..n);
                    let mut p = place(&nodes, shards, copies, &Plan::default());
                    check(&nodes, shards, copies, &p);
                    // Those that did not begin yet are left alone.
                    assert_eq!(place(&nodes, shards, copies, &p), p);
                    found(&mut p);
                    assert_eq!(place(&nodes, shards, copies, &p), p);
                    // One more.
                    let more = names(0..n + 1);
                    let q = place(&more, shards, copies, &p);
                    check(&more, shards, copies, &q);
                    assert!(moved(&p, &q) <= (shards * copies).div_ceil(n + 1), "{p:?} {q:?}");
                    assert!(q.groups.iter().all(|(g, x)| x.first == p.groups[g].first));
                    // One of them is replaced.
                    let other = names(1..n + 1);
                    let q = place(&other, shards, copies, &p);
                    check(&other, shards, copies, &q);
                    let had = p.groups.values().filter(|g| g.target.data.contains(&nodes[0])).count();
                    assert!(moved(&p, &q) <= had + 1, "{had} {p:?} {q:?}");
                }
            }
        }
    }

    #[test]
    fn three_nodes_and_two_copies() {
        let nodes = names(0..3);
        let mut p = place(&nodes, 3, 2, &Plan::default());
        let mut pairs: Vec<_> = p.groups.values().map(|g| g.target.witness[0].clone()).collect();
        pairs.sort();
        assert_eq!(pairs, nodes, "each node only votes in one group");
        // Without one of them for good, the others have everything.
        found(&mut p);
        let two = names(0..2);
        let q = place(&two, 2, 2, &p);
        check(&two, 3, 2, &q);
        assert_eq!(q.groups.len(), 3);
        // Then with four, there is one more group.
        let mut q = place(&names(0..4), 4, 2, &q);
        assert_eq!((q.last, q.groups.len()), (4, 4));
        assert!(q.groups[&4].target.version == 1 && !q.groups[&4].founded);
        // A node that leaves before the group began.
        let gone = q.groups[&4].first.data[0].clone();
        let left: Vec<String> = names(0..4).into_iter().filter(|n| *n != gone).collect();
        q = place(&left, 4, 2, &q);
        assert_eq!(q.groups.keys().copied().collect::<Vec<_>>(), [1, 2, 3, 5]);
        check(&left, 4, 2, &q);
    }

    #[test]
    fn any_order_of_changes() {
        let mut r = 1u64;
        let mut draw = |n: usize| {
            r = crate::sketch::mix(r);
            r as usize % n
        };
        for _ in 0..300 {
            let mut p = Plan::default();
            for _ in 0..8 {
                let mut nodes: Vec<String> = names(0..9).into_iter().filter(|_| draw(3) > 0).collect();
                if nodes.is_empty() {
                    nodes = names(0..1);
                }
                let copies = 1 + draw(nodes.len().min(4));
                let shards = 1 + draw(12);
                p = place(&nodes, shards, copies, &p);
                check(&nodes, shards, copies, &p);
                found(&mut p);
            }
        }
    }

    #[test]
    fn another_group_takes_the_place_of_a_lost_one() {
        let l = names(0..4);
        let mut p = place(&l, 4, 2, &Plan::default());
        found(&mut p);
        let old = p.groups[&2].clone();
        p.renew(2, &old.target.data[1]);
        let g = &p.groups[&5];
        assert_eq!((&g.first.data[..], &g.was[..], g.founded), (&old.target.data[1..], &[2][..], false));
        assert!(g.target.data == old.target.data && g.target.version > g.first.version);
        assert!(p.groups.len() == 4 && place(&l, 4, 2, &p) == p);
        // The one that should begin it is lost as well. Indices need the group all the same.
        let rest: Vec<String> = l.iter().filter(|n| **n != old.target.data[1]).cloned().collect();
        assert!(place(&rest, 4, 2, &p).groups.contains_key(&5));
        p.renew(5, &old.target.data[0]);
        assert_eq!(p.groups[&6].was, [2, 5]);
        found(&mut p);
        let p = place(&rest, 4, 2, &p);
        check(&rest, 4, 2, &p);
    }
}
