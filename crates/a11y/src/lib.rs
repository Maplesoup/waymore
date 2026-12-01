//! A window's accessibility tree, mirrored (decision 18): the host keeps one
//! per window for viewers that attach later, and each viewer keeps one to
//! answer its screen reader's queries locally.
//!
//! Updates come from untrusted apps, and a malformed one makes AccessKit's
//! consumer panic (`docs/design/accessibility-over-network.md`, risks), so
//! [`Tree::apply`] checks every update before it takes effect: children
//! exist, no node has two parents, the root and focus exist. Nodes no longer
//! reachable from the root are dropped, so a sender that forgets to list a
//! removed subtree can't leak it.
//!
//! Pure.

use std::collections::{BTreeMap, BTreeSet};

use pw_proto::common::{A11yNode, A11yUpdate};

/// The most nodes a tree may hold (a 60 K-node browser page fits).
pub const MAX_NODES: usize = 200_000;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TreeError {
    #[error("node {0} names child {1}, which isn't in the tree")]
    MissingChild(u64, u64),
    #[error("node {0} has two parents")]
    TwoParents(u64),
    #[error("the root {0} isn't in the tree")]
    MissingRoot(u64),
    #[error("the focus {0} isn't in the tree")]
    MissingFocus(u64),
    #[error("the root {0} is someone's child")]
    RootIsChild(u64),
    #[error("more than {MAX_NODES} nodes")]
    TooBig,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tree {
    nodes: BTreeMap<u64, A11yNode>,
    root: u64,
    focus: u64,
}

impl Tree {
    /// Applies an update; on error the tree is unchanged.
    pub fn apply(&mut self, update: &A11yUpdate) -> Result<(), TreeError> {
        let mut next = if update.reset { Tree::default() } else { self.clone() };
        for id in &update.removed {
            next.nodes.remove(id);
        }
        for node in &update.nodes {
            next.nodes.insert(node.id, node.clone());
        }
        (next.root, next.focus) = (update.root, update.focus);
        next.check()?;
        next.collect();
        *self = next;
        Ok(())
    }

    /// The whole tree as one update, for a viewer that attaches.
    pub fn snapshot(&self) -> A11yUpdate {
        A11yUpdate { nodes: self.nodes.values().cloned().collect(), removed: Vec::new(), root: self.root, focus: self.focus, reset: true }
    }

    pub fn get(&self, id: u64) -> Option<&A11yNode> {
        self.nodes.get(&id)
    }

    pub fn root(&self) -> u64 {
        self.root
    }

    pub fn focus(&self) -> u64 {
        self.focus
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn nodes(&self) -> impl Iterator<Item = &A11yNode> {
        self.nodes.values()
    }

    fn check(&self) -> Result<(), TreeError> {
        if self.nodes.len() > MAX_NODES {
            return Err(TreeError::TooBig);
        }
        let mut parented = BTreeSet::new();
        for node in self.nodes.values() {
            for &child in &node.children {
                if !self.nodes.contains_key(&child) {
                    return Err(TreeError::MissingChild(node.id, child));
                }
                if !parented.insert(child) {
                    return Err(TreeError::TwoParents(child));
                }
            }
        }
        if self.root != 0 {
            if !self.nodes.contains_key(&self.root) {
                return Err(TreeError::MissingRoot(self.root));
            }
            if parented.contains(&self.root) {
                return Err(TreeError::RootIsChild(self.root));
            }
        }
        if self.focus != 0 && !self.nodes.contains_key(&self.focus) {
            return Err(TreeError::MissingFocus(self.focus));
        }
        Ok(())
    }

    /// Drops nodes the root no longer reaches (and so any cycle).
    fn collect(&mut self) {
        let mut reached = BTreeSet::new();
        let mut stack: Vec<u64> = if self.root != 0 { vec![self.root] } else { Vec::new() };
        while let Some(id) = stack.pop() {
            if reached.insert(id)
                && let Some(n) = self.nodes.get(&id)
            {
                stack.extend(&n.children);
            }
        }
        if reached.len() != self.nodes.len() {
            self.nodes.retain(|id, _| reached.contains(id));
            if !reached.contains(&self.focus) {
                self.focus = 0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn node(id: u64, children: &[u64]) -> A11yNode {
        A11yNode { id, role: "GenericContainer".into(), children: children.to_vec(), ..Default::default() }
    }

    fn update(nodes: Vec<A11yNode>, removed: &[u64], root: u64, focus: u64, reset: bool) -> A11yUpdate {
        A11yUpdate { nodes, removed: removed.to_vec(), root, focus, reset }
    }

    #[test]
    fn updates_replace_nodes_and_drop_what_the_root_no_longer_reaches() {
        let mut t = Tree::default();
        t.apply(&update(vec![node(1, &[2, 3]), node(2, &[4]), node(3, &[]), node(4, &[])], &[], 1, 4, true)).unwrap();
        assert_eq!(t.len(), 4);
        // The parent drops 2 without listing it (or 4) as removed: both go anyway.
        t.apply(&update(vec![node(1, &[3])], &[], 1, 3, false)).unwrap();
        assert_eq!((t.len(), t.focus()), (2, 3));
        assert_eq!(t.snapshot().nodes.len(), 2);
    }

    #[test]
    fn bad_updates_are_refused_and_change_nothing() {
        let mut t = Tree::default();
        t.apply(&update(vec![node(1, &[2]), node(2, &[])], &[], 1, 0, true)).unwrap();
        let before = t.clone();
        assert_eq!(t.apply(&update(vec![node(1, &[2, 9])], &[], 1, 0, false)), Err(TreeError::MissingChild(1, 9)));
        assert_eq!(t.apply(&update(vec![node(3, &[2]), node(1, &[2, 3])], &[], 1, 0, false)), Err(TreeError::TwoParents(2)));
        assert_eq!(t.apply(&update(vec![], &[], 7, 0, false)), Err(TreeError::MissingRoot(7)));
        assert_eq!(t.apply(&update(vec![], &[], 1, 8, false)), Err(TreeError::MissingFocus(8)));
        assert_eq!(t.apply(&update(vec![node(2, &[1])], &[], 1, 0, false)), Err(TreeError::RootIsChild(1)));
        assert_eq!(t, before);
    }

    proptest! {
        /// Whatever valid updates arrive, a snapshot rebuilds the same tree.
        #[test]
        fn snapshots_rebuild_the_tree(edits in prop::collection::vec((1u64..30, prop::collection::vec(1u64..30, 0..4)), 1..40)) {
            let mut t = Tree::default();
            t.apply(&update(vec![node(1, &[])], &[], 1, 0, true)).unwrap();
            for (id, kids) in edits {
                // Build a valid change: `id` (made a child of the root if new) takes fresh children.
                let mut kids: Vec<u64> = kids.into_iter().filter(|k| *k != id && *k != 1 && t.get(*k).is_none()).collect();
                kids.sort();
                kids.dedup();
                let mut nodes: Vec<A11yNode> = kids.iter().map(|&k| node(k, &[])).collect();
                if t.get(id).is_none() && id != 1 {
                    let mut root = t.get(1).unwrap().clone();
                    root.children.push(id);
                    nodes.push(root);
                }
                let mut n = t.get(id).cloned().unwrap_or_else(|| node(id, &[]));
                n.children.extend(&kids);
                nodes.push(n);
                prop_assert!(t.apply(&update(nodes, &[], 1, 0, false)).is_ok());
            }
            let mut copy = Tree::default();
            copy.apply(&t.snapshot()).unwrap();
            prop_assert_eq!(copy, t);
        }
    }
}
