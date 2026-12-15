//! A persistent (structurally shared) ordered map keyed by bucket start time.
//!
//! [`crate::pipeline::RollupEngine`] keeps one of these per level. Cloning is O(1): it copies one
//! `Arc` pointer. Writes go through [`Arc::make_mut`] on each node along the path from the
//! root, so a node is copied only while a snapshot still shares it, and then only that node
//! (at most [`MAX_ENTRIES`] entries) rather than the whole map. Without any snapshot alive,
//! every node is uniquely owned and writes happen in place.
//!
//! The tree is a small B+tree: leaves hold `(key, value)` entries in order, inner nodes hold
//! `(smallest key of child, child)` pairs. Nodes split when they exceed [`MAX_ENTRIES`] but are
//! never merged: removal is done by rebuilding from the surviving entries (see
//! [`TimeMap::from_sorted`]), which is only needed when retention drops old buckets.

use std::sync::Arc;

use chrono::{DateTime, Utc};

type Key = DateTime<Utc>;

/// Maximum number of entries in a node before it splits.
const MAX_ENTRIES: usize = 32;

#[derive(Debug, Clone)]
enum Node<V> {
    Leaf(Vec<(Key, V)>),
    /// `(smallest key stored below the child, child)`, in key order.
    Inner(Vec<(Key, Arc<Node<V>>)>),
}

impl<V> Node<V> {
    fn first_key(&self) -> Key {
        match self {
            Node::Leaf(entries) => entries[0].0,
            Node::Inner(children) => children[0].0,
        }
    }
}

/// Index of the child whose range contains `key` (the last child whose smallest key is not
/// greater than `key`, or the first child when `key` is below all of them).
fn child_index<V>(children: &[(Key, Arc<Node<V>>)], key: &Key) -> usize {
    children
        .partition_point(|(smallest, _)| smallest <= key)
        .saturating_sub(1)
}

struct Outcome<V> {
    /// A new right sibling, with its smallest key, if the node split.
    split: Option<(Key, Arc<Node<V>>)>,
    /// `true` if a new key was added (as opposed to an existing one updated).
    inserted: bool,
}

fn modify_node<V, F, G>(node: &mut Arc<Node<V>>, key: Key, make: F, update: G) -> Outcome<V>
where
    V: Clone,
    F: FnOnce() -> V,
    G: FnOnce(&mut V),
{
    match Arc::make_mut(node) {
        Node::Leaf(entries) => match entries.binary_search_by(|(k, _)| k.cmp(&key)) {
            Ok(index) => {
                update(&mut entries[index].1);
                Outcome {
                    split: None,
                    inserted: false,
                }
            }
            Err(index) => {
                let mut value = make();
                update(&mut value);
                entries.insert(index, (key, value));
                let split = (entries.len() > MAX_ENTRIES).then(|| {
                    let right = entries.split_off(entries.len() / 2);
                    (right[0].0, Arc::new(Node::Leaf(right)))
                });
                Outcome {
                    split,
                    inserted: true,
                }
            }
        },
        Node::Inner(children) => {
            let index = child_index(children, &key);
            let outcome = modify_node(&mut children[index].1, key, make, update);
            if key < children[index].0 {
                // Only possible for the first child: the key is a new overall minimum.
                children[index].0 = key;
            }
            if let Some(sibling) = outcome.split {
                children.insert(index + 1, sibling);
            }
            let split = (children.len() > MAX_ENTRIES).then(|| {
                let right = children.split_off(children.len() / 2);
                (right[0].0, Arc::new(Node::Inner(right)))
            });
            Outcome {
                split,
                inserted: outcome.inserted,
            }
        }
    }
}

/// A persistent ordered map from bucket start time to `V`. Cloning is O(1).
#[derive(Debug)]
pub(crate) struct TimeMap<V> {
    root: Option<Arc<Node<V>>>,
    len: usize,
}

impl<V> Clone for TimeMap<V> {
    fn clone(&self) -> Self {
        Self {
            root: self.root.clone(),
            len: self.len,
        }
    }
}

impl<V> Default for TimeMap<V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<V> TimeMap<V> {
    pub(crate) fn new() -> Self {
        Self { root: None, len: 0 }
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn get(&self, key: &Key) -> Option<&V> {
        let mut node = self.root.as_deref()?;
        loop {
            match node {
                Node::Leaf(entries) => {
                    return entries
                        .binary_search_by(|(k, _)| k.cmp(key))
                        .ok()
                        .map(|index| &entries[index].1);
                }
                Node::Inner(children) => node = &children[child_index(children, key)].1,
            }
        }
    }

    /// The smallest key, if any.
    pub(crate) fn first_key(&self) -> Option<Key> {
        self.root.as_deref().map(Node::first_key)
    }

    /// The largest key, if any.
    pub(crate) fn last_key(&self) -> Option<Key> {
        let mut node = self.root.as_deref()?;
        loop {
            match node {
                Node::Leaf(entries) => return entries.last().map(|(k, _)| *k),
                Node::Inner(children) => node = &children.last()?.1,
            }
        }
    }

    /// Entries with a key `>= from`, in key order.
    pub(crate) fn range_from(&self, from: Key) -> Iter<'_, V> {
        let mut stack = Vec::new();
        let mut node = self.root.as_deref();
        while let Some(current) = node {
            match current {
                Node::Leaf(entries) => {
                    let start = entries.partition_point(|(k, _)| *k < from);
                    stack.push(Frame {
                        node: current,
                        next: start,
                    });
                    node = None;
                }
                Node::Inner(children) => {
                    let index = child_index(children, &from);
                    stack.push(Frame {
                        node: current,
                        next: index + 1,
                    });
                    node = Some(&children[index].1);
                }
            }
        }
        Iter { stack }
    }

    /// All entries in key order.
    pub(crate) fn iter(&self) -> Iter<'_, V> {
        let mut stack = Vec::new();
        if let Some(root) = self.root.as_deref() {
            stack.push(Frame {
                node: root,
                next: 0,
            });
        }
        Iter { stack }
    }
}

impl<V: Clone> TimeMap<V> {
    /// Get or create the entry for `key` with `make`, then apply `update` to it.
    ///
    /// Nodes shared with a clone of this map are copied on the way down; nodes that are not
    /// shared are modified in place.
    pub(crate) fn modify(
        &mut self,
        key: Key,
        make: impl FnOnce() -> V,
        update: impl FnOnce(&mut V),
    ) {
        let Some(root) = self.root.as_mut() else {
            let mut value = make();
            update(&mut value);
            self.root = Some(Arc::new(Node::Leaf(vec![(key, value)])));
            self.len = 1;
            return;
        };

        let outcome = modify_node(root, key, make, update);
        if outcome.inserted {
            self.len += 1;
        }
        if let Some(sibling) = outcome.split {
            let left = root.clone();
            let left_first = left.first_key();
            self.root = Some(Arc::new(Node::Inner(vec![(left_first, left), sibling])));
        }
    }

    /// Build a map from entries that are already sorted by strictly increasing key.
    pub(crate) fn from_sorted(entries: impl IntoIterator<Item = (Key, V)>) -> Self {
        let mut len = 0;
        let mut level: Vec<(Key, Arc<Node<V>>)> = Vec::new();
        let mut chunk: Vec<(Key, V)> = Vec::with_capacity(MAX_ENTRIES);
        for entry in entries {
            chunk.push(entry);
            len += 1;
            if chunk.len() == MAX_ENTRIES {
                let leaf = std::mem::replace(&mut chunk, Vec::with_capacity(MAX_ENTRIES));
                level.push((leaf[0].0, Arc::new(Node::Leaf(leaf))));
            }
        }
        if !chunk.is_empty() {
            level.push((chunk[0].0, Arc::new(Node::Leaf(chunk))));
        }

        while level.len() > 1 {
            let mut parents = Vec::with_capacity(level.len() / MAX_ENTRIES + 1);
            let mut children = level.into_iter();
            loop {
                let group: Vec<_> = children.by_ref().take(MAX_ENTRIES).collect();
                if group.is_empty() {
                    break;
                }
                parents.push((group[0].0, Arc::new(Node::Inner(group))));
            }
            level = parents;
        }

        Self {
            root: level.pop().map(|(_, node)| node),
            len,
        }
    }
}

struct Frame<'a, V> {
    node: &'a Node<V>,
    /// Index of the next entry (leaf) or child (inner node) to visit.
    next: usize,
}

/// In-order iterator over a [`TimeMap`].
pub(crate) struct Iter<'a, V> {
    stack: Vec<Frame<'a, V>>,
}

impl<'a, V> Iterator for Iter<'a, V> {
    type Item = (&'a Key, &'a V);

    fn next(&mut self) -> Option<Self::Item> {
        while let Some(frame) = self.stack.last_mut() {
            match frame.node {
                Node::Leaf(entries) => {
                    if let Some((key, value)) = entries.get(frame.next) {
                        frame.next += 1;
                        return Some((key, value));
                    }
                    self.stack.pop();
                }
                Node::Inner(children) => {
                    if let Some((_, child)) = children.get(frame.next) {
                        frame.next += 1;
                        self.stack.push(Frame {
                            node: child,
                            next: 0,
                        });
                    } else {
                        self.stack.pop();
                    }
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::{Duration, TimeZone};

    use super::*;

    fn key(n: i64) -> Key {
        Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap() + Duration::seconds(n)
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    fn contents<V: Clone>(map: &TimeMap<V>) -> Vec<(Key, V)> {
        map.iter().map(|(k, v)| (*k, v.clone())).collect()
    }

    fn oracle_contents<V: Clone>(map: &BTreeMap<Key, V>) -> Vec<(Key, V)> {
        map.iter().map(|(k, v)| (*k, v.clone())).collect()
    }

    /// Check every observable property of `map` against the oracle.
    fn assert_same(map: &TimeMap<u64>, oracle: &BTreeMap<Key, u64>) {
        assert_eq!(map.len(), oracle.len());
        assert_eq!(contents(map), oracle_contents(oracle));
        assert_eq!(map.first_key(), oracle.keys().next().copied());
        assert_eq!(map.last_key(), oracle.keys().next_back().copied());
    }

    #[test]
    fn empty_map() {
        let map: TimeMap<u64> = TimeMap::new();
        assert_eq!(map.len(), 0);
        assert!(map.get(&key(1)).is_none());
        assert!(map.first_key().is_none() && map.last_key().is_none());
        assert_eq!(map.iter().count(), 0);
        assert_eq!(map.range_from(key(0)).count(), 0);
    }

    #[test]
    fn matches_btreemap_under_random_inserts_updates_and_ranges() {
        for seed in 1..=40u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let mut map: TimeMap<u64> = TimeMap::new();
            let mut oracle: BTreeMap<Key, u64> = BTreeMap::new();
            // A mix of ascending keys (the common case), random ones and re-visits.
            let span = [50, 400, 3000][(seed % 3) as usize];
            for step in 0..2500u64 {
                let k = match rng.next() % 4 {
                    0 => key((rng.next() % span) as i64),
                    1 => key(step as i64),
                    2 => key(-((rng.next() % span) as i64)),
                    _ => key((step / 2) as i64),
                };
                let add = rng.next() % 1000;
                map.modify(k, || 0, |v| *v += add);
                *oracle.entry(k).or_insert(0) += add;

                if step % 211 == 0 {
                    assert_same(&map, &oracle);
                    let probe = key((rng.next() % (2 * span)) as i64 - span as i64);
                    assert_eq!(map.get(&probe), oracle.get(&probe));
                    assert_eq!(
                        map.range_from(probe)
                            .map(|(k, v)| (*k, *v))
                            .collect::<Vec<_>>(),
                        oracle
                            .range(probe..)
                            .map(|(k, v)| (*k, *v))
                            .collect::<Vec<_>>()
                    );
                }
            }
            assert_same(&map, &oracle);
            for (k, v) in &oracle {
                assert_eq!(map.get(k), Some(v));
            }
        }
    }

    #[test]
    fn clones_are_isolated_from_later_writes() {
        let mut map: TimeMap<u64> = TimeMap::new();
        let mut oracle: BTreeMap<Key, u64> = BTreeMap::new();
        for n in 0..500i64 {
            map.modify(key(n), || 0, |v| *v += 1);
            *oracle.entry(key(n)).or_insert(0) += 1;
        }

        let snapshot = map.clone();
        let frozen = oracle.clone();

        // Update existing keys, add new ones in the middle, before and after.
        for n in (0..500i64).step_by(3) {
            map.modify(key(n), || 0, |v| *v += 100);
        }
        for n in [-5i64, -1, 250, 499, 500, 9_999] {
            map.modify(key(n), || 7, |v| *v += 1);
        }

        assert_same(&snapshot, &frozen);
        assert!(snapshot.len() < map.len());
        assert_eq!(map.get(&key(0)), Some(&101));
        assert_eq!(snapshot.get(&key(0)), Some(&1));
    }

    #[test]
    fn cloning_does_not_copy_nodes_and_writes_copy_only_one_path() {
        let mut map: TimeMap<u64> = TimeMap::new();
        for n in 0..5_000i64 {
            map.modify(key(n), || 0, |v| *v += 1);
        }
        let snapshot = map.clone();
        // Same root allocation: the clone shared everything.
        assert!(Arc::ptr_eq(
            map.root.as_ref().unwrap(),
            snapshot.root.as_ref().unwrap()
        ));

        map.modify(key(2_500), || 0, |v| *v += 1);

        // The root was copied (it is on the path) but most of the tree is still shared.
        let (Node::Inner(a), Node::Inner(b)) = (
            &**map.root.as_ref().unwrap(),
            &**snapshot.root.as_ref().unwrap(),
        ) else {
            panic!("expected an inner root for 5,000 entries");
        };
        let shared = a
            .iter()
            .zip(b.iter())
            .filter(|((_, x), (_, y))| Arc::ptr_eq(x, y))
            .count();
        assert!(
            shared >= a.len() - 1,
            "only {shared} of {} children shared",
            a.len()
        );
    }

    #[test]
    fn from_sorted_builds_equivalent_maps_of_every_size() {
        for size in [0usize, 1, 2, 31, 32, 33, 64, 65, 1023, 1024, 1025, 5000] {
            let entries: Vec<(Key, u64)> =
                (0..size as i64).map(|n| (key(n * 2), n as u64)).collect();
            let map = TimeMap::from_sorted(entries.clone());
            assert_eq!(map.len(), size);
            assert_eq!(contents(&map), entries);
            for (k, v) in &entries {
                assert_eq!(map.get(k), Some(v));
                assert_eq!(map.get(&(*k + Duration::seconds(1))), None);
            }
            assert_eq!(map.first_key(), entries.first().map(|(k, _)| *k));
            assert_eq!(map.last_key(), entries.last().map(|(k, _)| *k));
            // A built map must accept further writes like any other.
            let mut map = map;
            map.modify(key(-10), || 1, |v| *v += 1);
            map.modify(key(size as i64 * 2 + 10), || 1, |v| *v += 1);
            assert_eq!(map.len(), size + 2);
        }
    }

    #[test]
    fn range_from_starts_at_the_first_key_not_below_the_bound() {
        let entries: Vec<(Key, u64)> = (0..300i64).map(|n| (key(n * 10), n as u64)).collect();
        let map = TimeMap::from_sorted(entries.clone());
        for bound in [-5i64, 0, 1, 9, 10, 11, 1500, 2990, 2991, 5000] {
            let expected: Vec<_> = entries
                .iter()
                .filter(|(k, _)| *k >= key(bound))
                .cloned()
                .collect();
            let got: Vec<_> = map.range_from(key(bound)).map(|(k, v)| (*k, *v)).collect();
            assert_eq!(got, expected, "bound {bound}");
        }
    }
}
