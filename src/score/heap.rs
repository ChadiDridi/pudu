//! The heap of Apache Lucene, which decides who comes first among those that are at the same place.

/// Numbers of things that are ordered by something that may change for the first of them.
#[derive(Default)]
pub struct Heap(Vec<usize>);

impl Heap {
    pub fn size(&self) -> usize {
        self.0.len()
    }

    pub fn first(&self) -> Option<usize> {
        self.0.first().copied()
    }

    /// All of them, each before the one above it: as Lucene lists what is in the same document.
    pub fn backwards(&self) -> Vec<usize> {
        let (mut out, mut next) = (Vec::with_capacity(self.0.len()), vec![0]);
        while let Some(i) = next.pop().filter(|_| !self.0.is_empty()) {
            out.push(self.0[i]);
            next.extend((i * 2 + 1..=i * 2 + 2).rev().filter(|i| *i < self.0.len()));
        }
        out.reverse();
        out
    }

    pub fn push(&mut self, x: usize, before: impl Fn(usize, usize) -> bool) {
        let mut i = self.0.len();
        self.0.push(x);
        while i > 0 && before(x, self.0[(i - 1) / 2]) {
            self.0[i] = self.0[(i - 1) / 2];
            i = (i - 1) / 2;
        }
        self.0[i] = x;
    }

    /// Finds the place of the first one after it has changed.
    pub fn settle(&mut self, before: impl Fn(usize, usize) -> bool) {
        let Some(x) = self.first() else { return };
        let mut i = 0;
        loop {
            let mut next = i * 2 + 1;
            if next + 1 < self.0.len() && before(self.0[next + 1], self.0[next]) {
                next += 1;
            }
            if next >= self.0.len() || !before(self.0[next], x) {
                break;
            }
            self.0[i] = self.0[next];
            i = next;
        }
        self.0[i] = x;
    }

    pub fn pop(&mut self, before: impl Fn(usize, usize) -> bool) -> Option<usize> {
        let x = self.first()?;
        self.0.swap_remove(0);
        self.settle(before);
        Some(x)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn who_comes_first() {
        let mut l: Vec<u32> = (0..200u32).map(|i| i.wrapping_mul(2_654_435_761) >> 25).collect();
        let mut heap = Heap::default();
        for i in 0..l.len() {
            heap.push(i, |a, b| l[a] < l[b]);
        }
        let back = heap.backwards();
        assert_eq!((back.len(), heap.size(), back.last().copied()), (200, 200, heap.first()));
        // The first one gets later, as when it goes on to its next place.
        for _ in 0..50 {
            let i = heap.first().unwrap();
            l[i] += 40;
            heap.settle(|a, b| l[a] < l[b]);
        }
        let mut out = vec![];
        while let Some(i) = heap.pop(|a, b| l[a] < l[b]) {
            out.push(l[i]);
        }
        l.sort();
        assert_eq!(out, l);
        assert!(heap.backwards().is_empty());
    }

    #[test]
    fn those_that_are_the_same() {
        // In the order in which Lucene has them, which is not that in which they came.
        let mut heap = Heap::default();
        (0..5).for_each(|i| heap.push(i, |_, _| false));
        assert_eq!(heap.backwards(), [2, 4, 3, 1, 0]);
        let order: Vec<_> = std::iter::from_fn(|| heap.pop(|_, _| false)).collect();
        assert_eq!(order, [0, 4, 3, 2, 1]);
    }
}
