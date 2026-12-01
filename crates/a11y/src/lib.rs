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
//! Changes are property-level ([`A11yNodeChange`]): [`diff`] makes the
//! smallest change between two versions of a node (a splice for an edited
//! value), and [`text_runs`] lays any text out as AccessKit text runs.
//!
//! Pure.

mod text;

use std::collections::{BTreeMap, BTreeSet};

use pw_proto::common::{A11yNode, A11yNodeChange, A11yProperty, A11yPropertyKind, A11yUpdate};
pub use text::{TextRun, position_in_runs, text_runs, text_runs_at};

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
    #[error("node {0}: a splice outside its value")]
    BadSplice(u64),
    #[error("text run {0}: {1}")]
    BadTextRun(u64, &'static str),
    #[error("node {0}: its text selection names {1}, which isn't a text run in the tree")]
    BadSelection(u64, u64),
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
        for change in &update.nodes {
            let node = next.nodes.entry(change.id).or_insert_with(|| A11yNode { id: change.id, ..Default::default() });
            apply_change(node, change)?;
        }
        (next.root, next.focus) = (update.root, update.focus);
        next.check()?;
        next.collect();
        *self = next;
        Ok(())
    }

    /// Moves the focus to a node the tree holds (a focus datagram arriving
    /// ahead of its update); false if it doesn't hold it.
    pub fn set_focus(&mut self, node: u64) -> bool {
        let held = self.nodes.contains_key(&node);
        if held {
            self.focus = node;
        }
        held
    }

    /// The whole tree as one update, for a viewer that attaches.
    pub fn snapshot(&self) -> A11yUpdate {
        A11yUpdate { nodes: self.nodes.values().map(whole).collect(), removed: Vec::new(), root: self.root, focus: self.focus, reset: true }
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
        // Text runs and selections as AccessKit requires them (it panics otherwise).
        for node in self.nodes.values() {
            if node.role == "TextRun" {
                let lengths: usize = node.character_lengths.iter().map(|&l| usize::from(l)).sum();
                if lengths != node.value.len() {
                    return Err(TreeError::BadTextRun(node.id, "character lengths don't sum to the value's length"));
                }
                let mut offset = 0;
                for &l in &node.character_lengths {
                    offset += usize::from(l);
                    if l == 0 || !node.value.is_char_boundary(offset) {
                        return Err(TreeError::BadTextRun(node.id, "a character length splits a character"));
                    }
                }
                let n = node.character_lengths.len();
                let (positions, widths) = (node.character_positions.len(), node.character_widths.len());
                if (positions != 0 && positions != n) || (widths != 0 && widths != n) || (positions != 0 && widths == 0) {
                    return Err(TreeError::BadTextRun(node.id, "geometry for a different number of characters"));
                }
                if !node.word_starts.windows(2).all(|w| w[0] < w[1])
                    || node.word_starts.last().is_some_and(|&w| usize::from(w) >= node.character_lengths.len())
                {
                    return Err(TreeError::BadTextRun(node.id, "word starts out of order or past the end"));
                }
            }
            if node.role != "TextRun" && !(node.character_positions.is_empty() && node.character_widths.is_empty()) {
                return Err(TreeError::BadTextRun(node.id, "character geometry on a node that isn't a text run"));
            }
            if let Some(s) = node.text_selection {
                for (run, index) in [(s.anchor_node, s.anchor_character), (s.focus_node, s.focus_character)] {
                    match self.nodes.get(&run) {
                        Some(r) if r.role == "TextRun" && index as usize <= r.character_lengths.len() => {}
                        _ => return Err(TreeError::BadSelection(node.id, run)),
                    }
                }
            }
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

/// Applies a change to a node.
fn apply_change(node: &mut A11yNode, change: &A11yNodeChange) -> Result<(), TreeError> {
    for kind in &change.cleared {
        match kind {
            A11yPropertyKind::Role => node.role.clear(),
            A11yPropertyKind::Label => node.label.clear(),
            A11yPropertyKind::Description => node.description.clear(),
            A11yPropertyKind::Value => node.value.clear(),
            A11yPropertyKind::Bounds => node.bounds = [0.0; 4],
            A11yPropertyKind::States => node.states = 0,
            A11yPropertyKind::Children => node.children.clear(),
            A11yPropertyKind::Actions => node.actions = 0,
            A11yPropertyKind::CharacterLengths => node.character_lengths.clear(),
            A11yPropertyKind::WordStarts => node.word_starts.clear(),
            A11yPropertyKind::TextSelection => node.text_selection = None,
            A11yPropertyKind::CharacterPositions => node.character_positions.clear(),
            A11yPropertyKind::CharacterWidths => node.character_widths.clear(),
        }
    }
    // Geometry belongs to the text it was measured on: new text without new
    // geometry drops it (rather than leave it describing other characters).
    let text_changed = change.cleared.iter().any(|k| matches!(k, A11yPropertyKind::Value | A11yPropertyKind::CharacterLengths))
        || change
            .set
            .iter()
            .any(|p| matches!(p, A11yProperty::Value(_) | A11yProperty::ValueSplice { .. } | A11yProperty::CharacterLengths(_)));
    let geometry_set = change.set.iter().any(|p| {
        matches!(p, A11yProperty::CharacterPositions(_) | A11yProperty::CharacterWidths(_) | A11yProperty::CharacterWidthsSplice { .. })
    });
    if text_changed && !geometry_set {
        node.character_positions.clear();
        node.character_widths.clear();
    }
    for p in &change.set {
        match p {
            A11yProperty::Role(v) => node.role.clone_from(v),
            A11yProperty::Label(v) => node.label.clone_from(v),
            A11yProperty::Description(v) => node.description.clone_from(v),
            A11yProperty::Value(v) => node.value.clone_from(v),
            A11yProperty::Bounds(v) => node.bounds = *v,
            A11yProperty::States(v) => node.states = *v,
            A11yProperty::Children(v) => node.children.clone_from(v),
            A11yProperty::Actions(v) => node.actions = *v,
            A11yProperty::CharacterLengths(v) => node.character_lengths.clone_from(v),
            A11yProperty::WordStarts(v) => node.word_starts.clone_from(v),
            A11yProperty::TextSelection(v) => node.text_selection = Some(*v),
            A11yProperty::CharacterPositions(v) => node.character_positions.clone_from(v),
            A11yProperty::CharacterWidths(v) => node.character_widths.clone_from(v),
            A11yProperty::CharacterWidthsSplice { start, delete, insert } => {
                let (start, delete) = (*start as usize, *delete as usize);
                if start.checked_add(delete).is_none_or(|end| end > node.character_widths.len()) {
                    return Err(TreeError::BadSplice(node.id));
                }
                node.character_widths.splice(start..start + delete, insert.iter().copied());
            }
            A11yProperty::ValueSplice { start, delete, insert } => {
                let (start, delete) = (*start as usize, *delete as usize);
                let chars = node.value.chars().count();
                if start.checked_add(delete).is_none_or(|end| end > chars) {
                    return Err(TreeError::BadSplice(node.id));
                }
                let at = |c: usize| node.value.char_indices().nth(c).map_or(node.value.len(), |(i, _)| i);
                let (from, to) = (at(start), at(start + delete));
                node.value.replace_range(from..to, insert);
            }
        }
    }
    Ok(())
}

/// A change that builds `node` from nothing: every property it sets.
pub fn whole(node: &A11yNode) -> A11yNodeChange {
    diff(&A11yNode { id: node.id, ..Default::default() }, node).unwrap_or(A11yNodeChange { id: node.id, ..Default::default() })
}

/// A run's character start positions: as sent, or (left out) each where
/// the one before ends.
pub fn character_positions(node: &A11yNode) -> std::borrow::Cow<'_, [u16]> {
    if !node.character_positions.is_empty() || node.character_widths.is_empty() {
        return std::borrow::Cow::Borrowed(&node.character_positions);
    }
    let mut at = 0u16;
    std::borrow::Cow::Owned(
        node.character_widths
            .iter()
            .map(|w| {
                let p = at;
                at = at.saturating_add(*w);
                p
            })
            .collect(),
    )
}

/// Values shorter than this are sent whole rather than spliced.
const SPLICE_FROM: usize = 16;

/// The smallest change from `old` to `new` (same id), or None if they're the
/// same. An edited value goes as a splice when that's shorter.
pub fn diff(old: &A11yNode, new: &A11yNode) -> Option<A11yNodeChange> {
    let mut set = Vec::new();
    let mut cleared = Vec::new();
    macro_rules! field {
        ($f:ident, $prop:ident, $kind:ident, $empty:expr) => {
            if old.$f != new.$f {
                if new.$f == $empty {
                    cleared.push(A11yPropertyKind::$kind);
                } else {
                    set.push(A11yProperty::$prop(new.$f.clone()));
                }
            }
        };
    }
    field!(role, Role, Role, "");
    field!(label, Label, Label, "");
    field!(description, Description, Description, "");
    if old.value != new.value {
        if new.value.is_empty() {
            cleared.push(A11yPropertyKind::Value);
        } else {
            set.push(value_change(&old.value, &new.value));
        }
    }
    field!(bounds, Bounds, Bounds, [0.0; 4]);
    field!(states, States, States, 0);
    field!(children, Children, Children, Vec::<u64>::new());
    field!(actions, Actions, Actions, 0);
    field!(character_lengths, CharacterLengths, CharacterLengths, Vec::<u8>::new());
    field!(word_starts, WordStarts, WordStarts, Vec::<u8>::new());
    if old.text_selection != new.text_selection {
        match new.text_selection {
            Some(t) => set.push(A11yProperty::TextSelection(t)),
            None => cleared.push(A11yPropertyKind::TextSelection),
        }
    }
    // Geometry. A text change drops it on the receiving side unless the
    // change sets some (see `apply_change`), so geometry that survives a
    // text change always sends its widths, as a splice (empty if they didn't
    // change).
    let text_changed = old.value != new.value || old.character_lengths != new.character_lengths;
    let (o, n) = (&old.character_widths, &new.character_widths);
    if n.is_empty() {
        if !o.is_empty() {
            cleared.push(A11yPropertyKind::CharacterWidths);
        }
    } else if o.is_empty() {
        set.push(A11yProperty::CharacterWidths(n.clone()));
    } else if o != n || text_changed {
        set.push(widths_change(o, n));
    }
    let (o, n) = (&old.character_positions, &new.character_positions);
    if n.is_empty() {
        if !o.is_empty() {
            cleared.push(A11yPropertyKind::CharacterPositions);
        }
    } else if o != n {
        set.push(A11yProperty::CharacterPositions(n.clone()));
    }
    (!set.is_empty() || !cleared.is_empty()).then_some(A11yNodeChange { id: new.id, set, cleared })
}

/// Widths whole, or a splice of the part that changed if that's shorter.
fn widths_change(old: &[u16], new: &[u16]) -> A11yProperty {
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let suffix = old[prefix..].iter().rev().zip(new[prefix..].iter().rev()).take_while(|(a, b)| a == b).count();
    let insert = &new[prefix..new.len() - suffix];
    // A splice costs its two counts besides what it inserts.
    if insert.len() + 4 >= new.len() {
        return A11yProperty::CharacterWidths(new.to_vec());
    }
    A11yProperty::CharacterWidthsSplice { start: prefix as u32, delete: (old.len() - prefix - suffix) as u32, insert: insert.to_vec() }
}

/// The value whole, or a splice of the part that changed if that's shorter.
fn value_change(old: &str, new: &str) -> A11yProperty {
    if old.is_empty() || new.len() < SPLICE_FROM {
        return A11yProperty::Value(new.to_string());
    }
    let (o, n): (Vec<char>, Vec<char>) = (old.chars().collect(), new.chars().collect());
    let prefix = o.iter().zip(&n).take_while(|(a, b)| a == b).count();
    let suffix = o[prefix..].iter().rev().zip(n[prefix..].iter().rev()).take_while(|(a, b)| a == b).count();
    let insert: String = n[prefix..n.len() - suffix].iter().collect();
    if insert.len() + 8 >= new.len() {
        return A11yProperty::Value(new.to_string());
    }
    A11yProperty::ValueSplice { start: prefix as u32, delete: (o.len() - prefix - suffix) as u32, insert }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn node(id: u64, children: &[u64]) -> A11yNode {
        A11yNode { id, role: "GenericContainer".into(), children: children.to_vec(), ..Default::default() }
    }

    fn update(nodes: Vec<A11yNode>, removed: &[u64], root: u64, focus: u64, reset: bool) -> A11yUpdate {
        A11yUpdate { nodes: nodes.iter().map(whole).collect(), removed: removed.to_vec(), root, focus, reset }
    }

    fn run(id: u64, text: &str) -> A11yNode {
        let r = &text_runs(text)[0];
        A11yNode {
            id,
            role: "TextRun".into(),
            value: r.text.clone(),
            character_lengths: r.character_lengths.clone(),
            word_starts: r.word_starts.clone(),
            ..Default::default()
        }
    }

    #[test]
    fn an_edit_in_a_long_line_sends_a_widths_splice() {
        let field = A11yNode { id: 1, role: "TextInput".into(), children: vec![2], ..Default::default() };
        let text: String = "word ".repeat(40);
        let mut old = run(2, &text);
        old.character_widths = (0..old.character_lengths.len()).map(|i| 40 + (i % 7) as u16).collect();
        let mut new = run(2, &format!("x{text}"));
        new.character_widths = std::iter::once(56).chain(old.character_widths.iter().copied()).collect();
        let change = diff(&old, &new).unwrap();
        assert!(
            change.set.iter().any(|p| matches!(p, A11yProperty::CharacterWidthsSplice { start: 0, delete: 0, insert } if insert == &[56]))
        );
        let mut t = Tree::default();
        t.apply(&update(vec![field.clone(), old.clone()], &[], 1, 0, true)).unwrap();
        t.apply(&A11yUpdate { nodes: vec![change], root: 1, ..Default::default() }).unwrap();
        assert_eq!(t.get(2).unwrap(), &new);
        // Same widths, new text (a letter replaced by one as wide): an empty
        // splice keeps them.
        let mut same = run(2, &format!("y{text}"));
        same.character_widths.clone_from(&new.character_widths);
        let change = diff(&new, &same).unwrap();
        t.apply(&A11yUpdate { nodes: vec![change], root: 1, ..Default::default() }).unwrap();
        assert_eq!(t.get(2).unwrap(), &same);
    }

    #[test]
    fn geometry_follows_its_text_or_goes() {
        let field = A11yNode { id: 1, role: "TextInput".into(), children: vec![2], ..Default::default() };
        let mut measured = run(2, "abc");
        measured.character_positions = vec![0, 56, 112];
        measured.character_widths = vec![56, 56, 56];
        let mut t = Tree::default();
        t.apply(&update(vec![field.clone(), measured.clone()], &[], 1, 0, true)).unwrap();
        assert_eq!(t.get(2).unwrap().character_positions, [0, 56, 112]);
        // Text edited without new geometry: the geometry goes.
        let edited = run(2, "abcd");
        t.apply(&A11yUpdate { nodes: vec![diff(&measured, &edited).unwrap()], root: 1, ..Default::default() }).unwrap();
        assert!(t.get(2).unwrap().character_positions.is_empty());
        // Edited with it: kept, and checked against the characters.
        let mut remeasured = edited.clone();
        remeasured.character_positions = vec![0, 56, 112, 168];
        remeasured.character_widths = vec![56; 4];
        let change = diff(&measured, &remeasured).unwrap();
        let mut t2 = Tree::default();
        t2.apply(&update(vec![field.clone(), measured.clone()], &[], 1, 0, true)).unwrap();
        t2.apply(&A11yUpdate { nodes: vec![change], root: 1, ..Default::default() }).unwrap();
        assert_eq!(t2.get(2).unwrap(), &remeasured);
        let mut wrong = edited;
        wrong.character_positions = vec![0];
        wrong.character_widths = vec![56];
        assert!(matches!(Tree::default().apply(&update(vec![field, wrong], &[], 1, 0, true)), Err(TreeError::BadTextRun(2, _))));
    }

    #[test]
    fn text_runs_must_be_what_accesskit_expects() {
        let run = |value: &str, lengths: Vec<u8>, words: Vec<u8>| A11yNode {
            id: 2,
            role: "TextRun".into(),
            value: value.into(),
            character_lengths: lengths,
            word_starts: words,
            ..Default::default()
        };
        let field =
            |selection| A11yNode { id: 1, role: "TextInput".into(), children: vec![2], text_selection: selection, ..Default::default() };
        let caret = |node, character| {
            Some(pw_proto::common::A11yTextSelection {
                anchor_node: node,
                anchor_character: character,
                focus_node: node,
                focus_character: character,
            })
        };
        let mut t = Tree::default();
        assert!(t.apply(&update(vec![field(caret(2, 0)), run("", vec![], vec![])], &[], 1, 1, true)).is_ok(), "an empty run is fine");
        assert!(t.apply(&update(vec![field(caret(2, 2)), run("hé", vec![1, 2], vec![0])], &[], 1, 1, true)).is_ok());
        assert!(matches!(
            t.apply(&update(vec![field(None), run("hé", vec![1, 1], vec![])], &[], 1, 1, true)),
            Err(TreeError::BadTextRun(2, _))
        ));
        assert!(matches!(
            t.apply(&update(vec![field(None), run("hé", vec![2, 1], vec![])], &[], 1, 1, true)),
            Err(TreeError::BadTextRun(2, _))
        ));
        assert!(matches!(
            t.apply(&update(vec![field(None), run("ab", vec![1, 1], vec![1, 0])], &[], 1, 1, true)),
            Err(TreeError::BadTextRun(2, _))
        ));
        assert_eq!(
            t.apply(&update(vec![field(caret(2, 3)), run("ab", vec![1, 1], vec![])], &[], 1, 1, true)),
            Err(TreeError::BadSelection(1, 2))
        );
        assert_eq!(
            t.apply(&update(vec![field(caret(1, 0)), run("ab", vec![1, 1], vec![])], &[], 1, 1, true)),
            Err(TreeError::BadSelection(1, 1))
        );
    }

    #[test]
    fn diffs_send_only_what_changed_and_splice_long_values() {
        let old =
            A11yNode { id: 5, role: "TextInput".into(), label: "Search".into(), value: "the quick brown fox".into(), ..Default::default() };
        let mut new = old.clone();
        assert_eq!(diff(&old, &new), None);
        new.value = "the quick brown fox!".into();
        new.label.clear();
        let change = diff(&old, &new).unwrap();
        assert_eq!(change.set, [A11yProperty::ValueSplice { start: 19, delete: 0, insert: "!".into() }]);
        assert_eq!(change.cleared, [A11yPropertyKind::Label]);
        // Applying the change to the old node gives the new one.
        let mut t = Tree::default();
        t.apply(&update(vec![old.clone()], &[], 5, 0, true)).unwrap();
        t.apply(&A11yUpdate { nodes: vec![change], removed: vec![], root: 5, focus: 0, reset: false }).unwrap();
        assert_eq!(t.get(5), Some(&new));
        // Splices count characters, not bytes.
        let mut t2 = Tree::default();
        let accented = A11yNode { id: 5, role: "TextInput".into(), value: "héllo wörld, again".into(), ..Default::default() };
        let mut edited = accented.clone();
        edited.value = "héllo wörld, again and again".into();
        t2.apply(&update(vec![accented.clone()], &[], 5, 0, true)).unwrap();
        t2.apply(&A11yUpdate { nodes: vec![diff(&accented, &edited).unwrap()], removed: vec![], root: 5, focus: 0, reset: false }).unwrap();
        assert_eq!(t2.get(5).unwrap().value, edited.value);
        let bad = A11yNodeChange {
            id: 5,
            set: vec![A11yProperty::ValueSplice { start: 100, delete: 1, insert: String::new() }],
            cleared: vec![],
        };
        assert_eq!(
            t2.apply(&A11yUpdate { nodes: vec![bad], removed: vec![], root: 5, focus: 0, reset: false }),
            Err(TreeError::BadSplice(5))
        );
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
                // A change made by diff reproduces any node from any other.
                if let (Some(a), Some(b)) = (t.get(1).cloned(), t.get(id).cloned()) {
                    let mut b2 = b.clone();
                    b2.id = a.id;
                    let mut x = Tree::default();
                    x.apply(&update(vec![A11yNode { children: vec![], ..a.clone() }], &[], a.id, 0, true)).unwrap();
                    if let Some(c) = diff(&A11yNode { children: vec![], ..a.clone() }, &A11yNode { children: vec![], ..b2.clone() }) {
                        x.apply(&A11yUpdate { nodes: vec![c], removed: vec![], root: a.id, focus: 0, reset: false }).unwrap();
                    }
                    prop_assert_eq!(x.get(a.id).map(|n| &n.label), Some(&b2.label));
                }
            }
            let mut copy = Tree::default();
            copy.apply(&t.snapshot()).unwrap();
            prop_assert_eq!(copy, t);
        }

        /// Whatever two versions of a text run, with or without geometry,
        /// applying their diff to the first gives the second exactly.
        #[test]
        fn run_diffs_carry_text_and_geometry(
            a in "[ab ]{1,40}", b in "[ab ]{1,40}",
            ga in prop::option::of((prop::collection::vec(0u16..200, 40), any::<bool>())),
            gb in prop::option::of((prop::collection::vec(0u16..200, 40), any::<bool>())),
        ) {
            let with = |text: &str, g: &Option<(Vec<u16>, bool)>| {
                let mut r = run(2, text);
                if let Some((widths, positioned)) = g {
                    let n = r.character_lengths.len();
                    r.character_widths = widths[..n].to_vec();
                    if *positioned {
                        r.character_positions = (0..n as u16).map(|i| i * 3).collect();
                    }
                }
                r
            };
            let (old, new) = (with(&a, &ga), with(&b, &gb));
            let field = A11yNode { id: 1, role: "TextInput".into(), children: vec![2], ..Default::default() };
            let mut t = Tree::default();
            t.apply(&update(vec![field, old.clone()], &[], 1, 0, true)).unwrap();
            if let Some(change) = diff(&old, &new) {
                t.apply(&A11yUpdate { nodes: vec![change], root: 1, ..Default::default() }).unwrap();
            }
            prop_assert_eq!(t.get(2).unwrap(), &new);
        }
    }
}
