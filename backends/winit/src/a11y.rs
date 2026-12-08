//! AccessKit trees through libap: a winit app's accessibility, as
//! accesskit_winit gives it on other platforms, sent to the host as AP tree
//! updates (decision 18: the host mirrors each window's tree; viewers'
//! screen readers query their copy).
//!
//! [`Adapter`] is accesskit_winit's `Adapter::with_direct_handlers` for a
//! pw-winit window: the app hands it AccessKit [`TreeUpdate`]s and gets
//! [`ActionRequest`]s back. The host always mirrors trees, so the adapter is
//! always active: the initial tree is asked for when the adapter is made,
//! and `update_if_active` always sends.
//!
//! [`Converter`] does the translation, without I/O:
//! - AccessKit sends whole nodes; AP sends what changed, so each node is
//!   diffed against a mirror of what the host has ([`pw_a11y::Tree`]), and
//!   the receiver drops nodes no longer reachable, as AccessKit does.
//! - AP's node 0 means "none", so AP ids are AccessKit's plus one
//!   (AccessKit's `u64::MAX` can't be sent and is left out).
//! - AccessKit's coordinates are the window's physical pixels, through each
//!   ancestor's transform; AP's are logical pixels from the window's corner.
//! - Per-character geometry (1/8 logical pixels from the run's start) goes
//!   only for the text runs a viewer's screen reader asked for.
//! - Only the root tree: subtrees (`tree_id` other than `TreeId::ROOT`) are
//!   left out.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, atomic::Ordering},
};

use accesskit::{
    Action, ActionData, ActionHandler, ActionRequest, ActivationHandler, Affine, DeactivationHandler, Node, NodeId, Role, Toggled, TreeId,
    TreeUpdate,
};
use pw_libap::{A11yAction, A11yNode, A11yTextSelection, A11yUpdate};
use winit_core::window::Window as CoreWindow;

use crate::{Shared, Window, WindowState};

/// Nodes a window's tree may hold: the host's limit.
pub const MAX_NODES: usize = pw_a11y::MAX_NODES;

/// Text runs whose per-character geometry is kept current: the protocol's
/// limit on one request (`ap::MAX_GEOMETRY_NODES`).
pub const MAX_GEOMETRY: usize = 1024;

/// How far up a node's ancestors are followed for transforms (a cycle, which
/// AccessKit forbids, ends there).
const MAX_DEPTH: usize = 1024;

/// AccessKit's id as AP's.
fn wire(id: NodeId) -> Option<u64> {
    id.0.checked_add(1)
}

/// AccessKit's tree, as the host has it.
#[derive(Default)]
pub struct Converter {
    /// AccessKit's nodes by AccessKit id. Bound: [`MAX_NODES`] (an update
    /// that would pass it is refused, and the next one resends the tree).
    nodes: BTreeMap<u64, Node>,
    /// Each node's parent. Bound: as `nodes`.
    parents: BTreeMap<u64, u64>,
    /// What the host has (AP ids).
    mirror: pw_a11y::Tree,
    root: Option<NodeId>,
    /// The window's scale the bounds were sent at.
    scale: f64,
    /// Whether the host has the whole tree (else the next update resets it).
    sent: bool,
    /// Text runs whose geometry is sent (AP ids). Bound: [`MAX_GEOMETRY`]
    /// (asked for beyond it, left out).
    geometry: BTreeSet<u64>,
}

impl Converter {
    /// The AP update for AccessKit's `update` at the window's `scale`, or
    /// None if there's nothing to send (a subtree's update, no tree yet, or
    /// one past the limits, refused).
    pub fn update(&mut self, update: TreeUpdate, scale: f64) -> Option<A11yUpdate> {
        if update.tree_id != TreeId::ROOT {
            return None;
        }
        if let Some(tree) = &update.tree {
            self.root = Some(tree.root);
        }
        let scale = if scale > 0.0 { scale } else { 1.0 };
        let mut changed: Vec<u64> = Vec::with_capacity(update.nodes.len());
        let mut moved: Vec<u64> = Vec::new();
        let added = update.nodes.iter().filter(|(id, _)| !self.nodes.contains_key(&id.0)).count();
        if self.nodes.len() + added > MAX_NODES {
            self.sent = false;
            return None;
        }
        for (id, node) in update.nodes {
            let old = self.nodes.get(&id.0);
            // A new transform moves the subtree; a new child may have moved
            // from another parent, with other transforms above it.
            if old.is_some_and(|o| o.transform() != node.transform()) {
                moved.push(id.0);
            }
            for child in node.children() {
                if old.is_none_or(|o| !o.children().contains(child)) {
                    moved.push(child.0);
                }
                self.parents.insert(child.0, id.0);
            }
            changed.push(id.0);
            self.nodes.insert(id.0, node);
        }
        let reset = !self.sent || scale != self.scale;
        self.scale = scale;
        let root = self.root.and_then(wire).unwrap_or(0);
        let focus = if root == 0 { 0 } else { wire(update.focus).unwrap_or(0) };
        let nodes = if reset {
            self.reachable().into_iter().filter_map(|id| self.convert(id)).map(|n| pw_a11y::whole(&n)).collect()
        } else {
            for id in moved {
                self.subtree(id, &mut changed);
            }
            changed.sort_unstable();
            changed.dedup();
            changed.into_iter().filter_map(|id| self.convert(id)).filter_map(|n| self.change(&n)).collect()
        };
        let update = A11yUpdate { nodes, removed: Vec::new(), root, focus, reset };
        self.apply(&update).then_some(update)
    }

    /// The whole tree, for the host's resync.
    pub fn full(&mut self) -> Option<A11yUpdate> {
        self.sent = false;
        let update = A11yUpdate {
            nodes: self.reachable().into_iter().filter_map(|id| self.convert(id)).map(|n| pw_a11y::whole(&n)).collect(),
            removed: Vec::new(),
            root: self.root.filter(|r| self.nodes.contains_key(&r.0)).and_then(wire).unwrap_or(0),
            focus: self.mirror.focus(),
            reset: true,
        };
        self.apply(&update).then_some(update)
    }

    /// A viewer's screen reader wants these text runs' geometry: the update
    /// that sends it.
    pub fn want_geometry(&mut self, nodes: &[u64]) -> Option<A11yUpdate> {
        let mut changed = Vec::new();
        for &id in nodes {
            if self.geometry.len() < MAX_GEOMETRY && self.mirror.get(id).is_some() && self.geometry.insert(id) {
                changed.push(id - 1);
            }
        }
        if changed.is_empty() || !self.sent {
            return None;
        }
        let nodes: Vec<_> = changed.into_iter().filter_map(|id| self.convert(id)).filter_map(|n| self.change(&n)).collect();
        let update = A11yUpdate { nodes, removed: Vec::new(), root: self.mirror.root(), focus: self.mirror.focus(), reset: false };
        (!update.nodes.is_empty() && self.apply(&update)).then_some(update)
    }

    /// Applies `update` to the mirror; nodes it dropped go from AccessKit's
    /// side too. False if the mirror refused it (so will the host).
    fn apply(&mut self, update: &A11yUpdate) -> bool {
        if self.mirror.apply(update).is_err() {
            self.sent = false;
            return false;
        }
        self.sent = true;
        if self.mirror.len() < self.nodes.len() {
            let mirror = &self.mirror;
            self.nodes.retain(|&id, _| wire(NodeId(id)).is_some_and(|w| mirror.get(w).is_some()));
            let nodes = &self.nodes;
            self.parents.retain(|child, parent| nodes.contains_key(child) && nodes.contains_key(parent));
            self.geometry.retain(|&id| mirror.get(id).is_some());
        }
        true
    }

    /// What changed in `node` from the host's copy (all of it if new).
    fn change(&self, node: &A11yNode) -> Option<pw_libap::A11yNodeChange> {
        match self.mirror.get(node.id) {
            Some(old) => pw_a11y::diff(old, node),
            None => Some(pw_a11y::whole(node)),
        }
    }

    /// The nodes reachable from the root, parents first.
    fn reachable(&self) -> Vec<u64> {
        let mut out = Vec::new();
        if let Some(root) = self.root.filter(|r| self.nodes.contains_key(&r.0)) {
            self.subtree(root.0, &mut out);
        }
        out
    }

    /// `id` and its descendants, onto `out` (each once).
    fn subtree(&self, id: u64, out: &mut Vec<u64>) {
        let mut seen = BTreeSet::new();
        let mut stack = vec![id];
        while let Some(id) = stack.pop() {
            let Some(node) = self.nodes.get(&id) else { continue };
            if !seen.insert(id) {
                continue;
            }
            out.push(id);
            stack.extend(node.children().iter().rev().map(|c| c.0));
        }
    }

    /// The transform from `id`'s coordinates to the window's: its own and
    /// every ancestor's.
    fn transform(&self, id: u64) -> Affine {
        let mut t = Affine::IDENTITY;
        let mut at = Some(id);
        for _ in 0..MAX_DEPTH {
            let Some(id) = at else { break };
            if let Some(own) = self.nodes.get(&id).and_then(|n| n.transform()) {
                t = *own * t;
            }
            at = self.parents.get(&id).copied();
        }
        t
    }

    /// AccessKit's node `id` as AP's.
    fn convert(&self, id: u64) -> Option<A11yNode> {
        let node = self.nodes.get(&id)?;
        let wire_id = wire(NodeId(id))?;
        let s = self.scale;
        let role = node.role();
        let bounds = node.bounds().map_or([0.0; 4], |r| {
            let r = self.transform(id).transform_rect_bbox(r);
            [r.x0 / s, r.y0 / s, r.width() / s, r.height() / s]
        });
        let mut states = 0;
        for (on, bit) in [
            (node.supports_action(Action::Focus), A11yNode::FOCUSABLE),
            (node.is_disabled(), A11yNode::DISABLED),
            (node.toggled() == Some(Toggled::True), A11yNode::CHECKED),
            (node.toggled() == Some(Toggled::Mixed), A11yNode::MIXED),
            (node.is_expanded() == Some(true), A11yNode::EXPANDED),
            (node.is_expanded() == Some(false), A11yNode::COLLAPSED),
            (node.is_selected() == Some(true), A11yNode::SELECTED),
            (node.supports_action(Action::SetValue) || editable(role), A11yNode::EDITABLE),
            (role == Role::MultilineTextInput, A11yNode::MULTILINE),
            (node.is_read_only(), A11yNode::READ_ONLY),
            (role == Role::PasswordInput, A11yNode::PROTECTED),
            (node.is_hidden(), A11yNode::OFFSCREEN),
            (node.is_required(), A11yNode::REQUIRED),
        ] {
            if on {
                states |= bit;
            }
        }
        let mut actions = 0;
        for (action, bit) in
            [(Action::Focus, A11yNode::CAN_FOCUS), (Action::Click, A11yNode::CAN_CLICK), (Action::SetValue, A11yNode::CAN_SET_VALUE)]
        {
            if node.supports_action(action) {
                actions |= bit;
            }
        }
        // 1/8 logical pixels from the run's start.
        let eighths = |v: &[f32]| v.iter().map(|&p| (f64::from(p) / s * 8.0).round().clamp(0.0, f64::from(u16::MAX)) as u16).collect();
        let geometry = self.geometry.contains(&wire_id);
        Some(A11yNode {
            id: wire_id,
            role: format!("{role:?}"),
            label: node.label().unwrap_or_default().to_string(),
            description: node.description().unwrap_or_default().to_string(),
            value: node.value().unwrap_or_default().to_string(),
            bounds,
            states,
            children: node.children().iter().filter_map(|&c| wire(c)).collect(),
            actions,
            character_lengths: node.character_lengths().to_vec(),
            word_starts: node.word_starts().to_vec(),
            text_selection: node.text_selection().and_then(|t| {
                Some(A11yTextSelection {
                    anchor_node: wire(t.anchor.node)?,
                    anchor_character: u32::try_from(t.anchor.character_index).ok()?,
                    focus_node: wire(t.focus.node)?,
                    focus_character: u32::try_from(t.focus.character_index).ok()?,
                })
            }),
            character_positions: if geometry { node.character_positions().map(eighths).unwrap_or_default() } else { Vec::new() },
            character_widths: if geometry { node.character_widths().map(eighths).unwrap_or_default() } else { Vec::new() },
        })
    }
}

/// Roles that take typed text.
fn editable(role: Role) -> bool {
    matches!(
        role,
        Role::TextInput
            | Role::MultilineTextInput
            | Role::SearchInput
            | Role::DateInput
            | Role::DateTimeInput
            | Role::WeekInput
            | Role::MonthInput
            | Role::TimeInput
            | Role::EmailInput
            | Role::NumberInput
            | Role::PasswordInput
            | Role::PhoneNumberInput
            | Role::UrlInput
    )
}

/// The host's action as AccessKit's request.
pub fn request(action: &A11yAction) -> Option<ActionRequest> {
    let target_node = NodeId(action.node().checked_sub(1)?);
    let (action, data) = match action {
        A11yAction::Focus { .. } => (Action::Focus, None),
        A11yAction::Click { .. } => (Action::Click, None),
        A11yAction::SetValue { value, .. } => (Action::SetValue, Some(ActionData::Value(value.as_str().into()))),
    };
    Some(ActionRequest { action, target_tree: TreeId::ROOT, target_node, data })
}

/// A window's accessibility, as the loop and its adapter share it.
pub(crate) struct A11yWindow {
    converter: Mutex<Converter>,
    actions: Mutex<Box<dyn ActionHandler + Send>>,
    deactivation: Mutex<Box<dyn DeactivationHandler + Send>>,
}

impl A11yWindow {
    /// The host asked a node to act: the app's handler hears it.
    pub(crate) fn act(&self, action: &A11yAction) {
        if let Some(request) = request(action) {
            self.actions.lock().unwrap().do_action(request);
        }
    }

    /// The host dropped the tree: the whole of it again.
    pub(crate) fn resync(&self, shared: &Shared, window: u32) {
        let update = self.converter.lock().unwrap().full();
        send(shared, window, update);
    }

    /// A viewer's screen reader wants these runs' geometry.
    pub(crate) fn want_geometry(&self, shared: &Shared, window: u32, nodes: &[u64]) {
        let update = self.converter.lock().unwrap().want_geometry(nodes);
        send(shared, window, update);
    }
}

fn send(shared: &Shared, window: u32, update: Option<A11yUpdate>) {
    if let Some(update) = update {
        let serial = shared.input_serial.load(Ordering::Acquire);
        let _ = shared.conn.lock().unwrap().a11y_update(window, update, serial);
    }
}

/// accesskit_winit's adapter for a pw-winit window: the app's AccessKit
/// trees go to the host, and the host's actions to the app's handler.
pub struct Adapter {
    shared: Arc<Shared>,
    state: Arc<WindowState>,
    window: Arc<A11yWindow>,
}

impl std::fmt::Debug for Adapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("pw_winit::a11y::Adapter").field("window", &self.state.ap).finish_non_exhaustive()
    }
}

impl Adapter {
    /// As accesskit_winit's `Adapter::with_direct_handlers`. `window` must be
    /// a pw-winit window (None otherwise). The host mirrors trees always, so
    /// `activation` is asked for the initial tree now.
    pub fn with_direct_handlers(
        window: &dyn CoreWindow,
        mut activation: impl ActivationHandler,
        actions: impl ActionHandler + Send + 'static,
        deactivation: impl DeactivationHandler + Send + 'static,
    ) -> Option<Adapter> {
        let ours = window.cast_ref::<Window>()?;
        let a11y = Arc::new(A11yWindow {
            converter: Mutex::default(),
            actions: Mutex::new(Box::new(actions)),
            deactivation: Mutex::new(Box::new(deactivation)),
        });
        ours.shared.a11y.lock().unwrap().insert(ours.state.ap, a11y.clone());
        let mut adapter = Adapter { shared: ours.shared.clone(), state: ours.state.clone(), window: a11y };
        if let Some(tree) = activation.request_initial_tree() {
            adapter.update_if_active(|| tree);
        }
        Some(adapter)
    }

    /// Sends the tree update `f` makes (always: the host is always active).
    pub fn update_if_active(&mut self, f: impl FnOnce() -> TreeUpdate) {
        let update = self.window.converter.lock().unwrap().update(f(), self.state.scale());
        send(&self.shared, self.state.ap, update);
    }

    /// For accesskit_winit's API: nothing to do here (focus and size reach
    /// the host from the window itself).
    pub fn process_event(&mut self, _window: &dyn CoreWindow, _event: &winit_core::event::WindowEvent) {}
}

impl Drop for Adapter {
    fn drop(&mut self) {
        let mut windows = self.shared.a11y.lock().unwrap();
        if windows.get(&self.state.ap).is_some_and(|w| Arc::ptr_eq(w, &self.window)) {
            windows.remove(&self.state.ap);
        }
        drop(windows);
        self.window.deactivation.lock().unwrap().deactivate_accessibility();
    }
}

#[cfg(test)]
mod tests {
    use accesskit::{Rect, TextPosition, TextSelection, TreeInfo};

    use super::*;

    fn tree(nodes: Vec<(NodeId, Node)>, focus: u64) -> TreeUpdate {
        TreeUpdate { nodes, tree: Some(TreeInfo::new(NodeId(0))), tree_id: TreeId::ROOT, focus: NodeId(focus) }
    }

    fn button(label: &str, x: f64) -> Node {
        let mut b = Node::new(Role::Button);
        b.set_label(label);
        b.set_bounds(Rect { x0: x, y0: 10.0, x1: x + 40.0, y1: 30.0 });
        b.add_action(Action::Click);
        b.add_action(Action::Focus);
        b
    }

    fn window(children: &[u64]) -> Node {
        let mut w = Node::new(Role::Window);
        w.set_children(children.iter().map(|&c| NodeId(c)).collect::<Vec<_>>());
        w
    }

    #[test]
    fn the_first_tree_goes_whole_with_ids_shifted_and_bounds_logical() {
        let mut c = Converter::default();
        let u = c.update(tree(vec![(NodeId(0), window(&[1])), (NodeId(1), button("Open", 20.0))], 1), 2.0).unwrap();
        assert!(u.reset);
        assert_eq!((u.root, u.focus), (1, 2));
        let mut host = pw_a11y::Tree::default();
        host.apply(&u).unwrap();
        let b = host.get(2).unwrap();
        assert_eq!((b.role.as_str(), b.label.as_str()), ("Button", "Open"));
        assert_eq!(b.bounds, [10.0, 5.0, 20.0, 10.0]);
        assert_eq!(b.actions, A11yNode::CAN_CLICK | A11yNode::CAN_FOCUS);
        assert_eq!(b.states, A11yNode::FOCUSABLE);
        assert_eq!(host.get(1).unwrap().children, [2]);
    }

    #[test]
    fn later_updates_send_only_what_changed_and_removed_nodes_go() {
        let mut c = Converter::default();
        let mut host = pw_a11y::Tree::default();
        host.apply(
            &c.update(tree(vec![(NodeId(0), window(&[1, 2])), (NodeId(1), button("A", 0.0)), (NodeId(2), button("B", 50.0))], 1), 1.0)
                .unwrap(),
        )
        .unwrap();
        // A relabelled: one property of one node.
        let u = c
            .update(TreeUpdate { nodes: vec![(NodeId(1), button("A2", 0.0))], tree: None, tree_id: TreeId::ROOT, focus: NodeId(1) }, 1.0)
            .unwrap();
        assert!(!u.reset);
        assert_eq!(u.nodes.len(), 1);
        assert_eq!(u.nodes[0].set, [pw_libap::A11yProperty::Label("A2".into())]);
        host.apply(&u).unwrap();
        // B removed from the window: the receiver drops it, and so does the converter.
        let u = c
            .update(TreeUpdate { nodes: vec![(NodeId(0), window(&[1]))], tree: None, tree_id: TreeId::ROOT, focus: NodeId(1) }, 1.0)
            .unwrap();
        host.apply(&u).unwrap();
        assert!(host.get(3).is_none());
        assert_eq!(c.nodes.len(), 2);
        // An unchanged node sent again sends nothing for it.
        let u = c
            .update(TreeUpdate { nodes: vec![(NodeId(1), button("A2", 0.0))], tree: None, tree_id: TreeId::ROOT, focus: NodeId(1) }, 1.0)
            .unwrap();
        assert!(u.nodes.is_empty());
        // Subtrees aren't sent.
        let sub = TreeUpdate { nodes: vec![], tree: None, tree_id: TreeId(accesskit::Uuid::from_u64_pair(1, 2)), focus: NodeId(0) };
        assert!(c.update(sub, 1.0).is_none());
    }

    #[test]
    fn transforms_move_descendants_and_a_new_scale_resends() {
        let mut c = Converter::default();
        let mut host = pw_a11y::Tree::default();
        let mut scroll = window(&[2]);
        scroll.set_role(Role::ScrollView);
        host.apply(
            &c.update(tree(vec![(NodeId(0), window(&[1])), (NodeId(1), scroll.clone()), (NodeId(2), button("In", 10.0))], 2), 1.0).unwrap(),
        )
        .unwrap();
        scroll.set_transform(Affine::translate((0.0, -100.0)));
        let u =
            c.update(TreeUpdate { nodes: vec![(NodeId(1), scroll)], tree: None, tree_id: TreeId::ROOT, focus: NodeId(2) }, 1.0).unwrap();
        host.apply(&u).unwrap();
        assert_eq!(host.get(3).unwrap().bounds, [10.0, -90.0, 40.0, 20.0], "the button moved with its scroll view");
        let u = c.update(TreeUpdate { nodes: vec![], tree: None, tree_id: TreeId::ROOT, focus: NodeId(2) }, 2.0).unwrap();
        assert!(u.reset, "a new scale resends the tree");
        host.apply(&u).unwrap();
        assert_eq!(host.get(3).unwrap().bounds, [5.0, -45.0, 20.0, 10.0]);
    }

    #[test]
    fn text_runs_carry_selection_and_geometry_only_when_asked() {
        let mut c = Converter::default();
        let mut host = pw_a11y::Tree::default();
        let mut run = Node::new(Role::TextRun);
        run.set_value("hi");
        run.set_bounds(Rect { x0: 0.0, y0: 0.0, x1: 16.0, y1: 10.0 });
        run.set_character_lengths(vec![1, 1]);
        run.set_word_starts(vec![0]);
        run.set_character_positions(vec![0.0, 8.0]);
        run.set_character_widths(vec![8.0, 8.0]);
        let mut input = window(&[2]);
        input.set_role(Role::TextInput);
        let caret = TextPosition { node: NodeId(2), character_index: 1 };
        input.set_text_selection(TextSelection { anchor: caret, focus: caret });
        let u = c.update(tree(vec![(NodeId(0), window(&[1])), (NodeId(1), input), (NodeId(2), run)], 1), 2.0).unwrap();
        host.apply(&u).unwrap();
        let sel = host.get(2).unwrap().text_selection.unwrap();
        assert_eq!((sel.anchor_node, sel.focus_character), (3, 1));
        assert_ne!(host.get(2).unwrap().states & A11yNode::EDITABLE, 0);
        assert!(host.get(3).unwrap().character_widths.is_empty(), "not asked for");
        let u = c.want_geometry(&[3, 99]).unwrap();
        host.apply(&u).unwrap();
        // 8 physical pixels at scale 2: 4 logical, 32 eighths.
        assert_eq!(host.get(3).unwrap().character_widths, [32, 32]);
        assert_eq!(host.get(3).unwrap().character_positions, [0, 32]);
        assert!(c.want_geometry(&[3]).is_none(), "already sent");
    }

    #[test]
    fn a_resync_sends_the_whole_tree_and_actions_map_back() {
        let mut c = Converter::default();
        c.update(tree(vec![(NodeId(0), window(&[1])), (NodeId(1), button("A", 0.0))], 1), 1.0).unwrap();
        let u = c.full().unwrap();
        assert!(u.reset);
        assert_eq!((u.nodes.len(), u.root, u.focus), (2, 1, 2));
        let r = request(&A11yAction::SetValue { node: 2, value: "x".into() }).unwrap();
        assert_eq!((r.action, r.target_node, r.data), (Action::SetValue, NodeId(1), Some(ActionData::Value("x".into()))));
        assert!(request(&A11yAction::Click { node: 0 }).is_none());
    }
}
