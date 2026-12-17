//! A window's accessibility tree as AccessKit wants it: the viewer's own
//! window node as the root, with the remote tree beneath it (decision 5: the
//! viewer draws chrome, so it owns the root). Bounds go from logical pixels
//! to the window's physical pixels. Announcements go through a live region
//! the viewer adds under its window node: AccessKit announces a live
//! region's new name on every platform.
//!
//! Desktop mode's canvas has no tree of its own: each window placed on it is
//! grafted under the canvas's window node as an AccessKit subtree of its
//! own, its graft node's transform putting the window's coordinates where
//! the window is drawn ([`Grafts`]). An action in a subtree goes to its
//! window.

use accesskit::{Action, Live, Node, NodeId, Rect, Role, TextPosition, TextSelection, Toggled, TreeId, TreeInfo, TreeUpdate};
use pw_a11y::Tree;
use pw_proto::common::{A11yAction, A11yNode, A11yUpdate};

/// The viewer's window node and its announcement live region (remote ids
/// are never this large).
pub const WINDOW_NODE: NodeId = NodeId(u64::MAX);
pub const ANNOUNCE_NODE: NodeId = NodeId(u64::MAX - 1);

/// A window placed on desktop mode's canvas, as AccessKit sees it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Place {
    pub window: u64,
    /// Where it's drawn, in the canvas's logical pixels, and its own
    /// logical size (a tiled window's picture is scaled to its tile).
    pub rect: [f64; 4],
    pub size: (f64, f64),
}

/// The windows grafted under desktop mode's canvas: their trees (kept from
/// their updates, as a window's own native keeps its tree) and where they're
/// placed. Bound: one per session window (the viewer SDK's limit).
#[derive(Default)]
pub struct Grafts {
    trees: std::collections::BTreeMap<u64, Tree>,
    places: Vec<Place>,
    /// The window keys go to (its subtree's focus is the canvas's).
    focus: u64,
}

/// A window's subtree id.
fn tree_id(window: u64) -> TreeId {
    TreeId(accesskit::Uuid::from_u64_pair(0x7077_6772_6166_7400, window))
}

/// A window's graft node in the canvas's own tree (session window ids are small).
fn graft_node(window: u64) -> NodeId {
    NodeId((1 << 62) | window)
}

impl Grafts {
    /// Applies a window's tree update (the core checked it). The updates to
    /// push, in order: none if the window isn't placed or its tree is empty.
    pub fn update(&mut self, window: u64, update: &A11yUpdate, title: &str, announcer: &Announcer, scale: f64) -> Vec<TreeUpdate> {
        let tree = self.trees.entry(window).or_default();
        let had_root = tree.root() != 0;
        if tree.apply(update).is_err() {
            return Vec::new();
        }
        let has_root = tree.root() != 0;
        if !self.places.iter().any(|p| p.window == window) || !has_root {
            // A graft whose tree went empty goes with the root's next update.
            return if had_root { vec![self.root(title, announcer, scale, true)] } else { Vec::new() };
        }
        if !had_root || update.reset {
            // A new graft: its node first, then the whole subtree, then focus
            // (a graft can't hold focus before its subtree is there).
            return vec![self.root(title, announcer, scale, false), self.subtree_full(window, scale), self.focus_update()];
        }
        let tree = &self.trees[&window];
        let nodes = update.nodes.iter().filter_map(|c| tree.get(c.id)).map(|n| (NodeId(n.id), node(n, scale))).collect();
        vec![TreeUpdate { nodes, tree: None, tree_id: tree_id(window), focus: subtree_focus(tree) }]
    }

    /// A window went: its tree with it.
    pub fn remove(&mut self, window: u64) {
        self.trees.remove(&window);
    }

    /// New places and focus: the canvas's tree, then the windows newly
    /// grafted, whole.
    pub fn place(&mut self, places: Vec<Place>, focus: u64, title: &str, announcer: &Announcer, scale: f64) -> Vec<TreeUpdate> {
        let before: Vec<u64> = self.grafted().collect();
        (self.places, self.focus) = (places, focus);
        let new: Vec<u64> = self.grafted().filter(|w| !before.contains(w)).collect();
        let mut out = vec![self.root(title, announcer, scale, new.is_empty())];
        if !new.is_empty() {
            out.extend(new.into_iter().map(|w| self.subtree_full(w, scale)));
            out.push(self.focus_update());
        }
        out
    }

    /// Everything, for AccessKit's first request.
    pub fn full(&self, title: &str, announcer: &Announcer, scale: f64) -> Vec<TreeUpdate> {
        let mut out = vec![self.root(title, announcer, scale, false)];
        out.extend(self.grafted().map(|w| self.subtree_full(w, scale)));
        out.push(self.focus_update());
        out
    }

    /// The canvas's focus alone: the keys' window's graft, once its subtree is there.
    fn focus_update(&self) -> TreeUpdate {
        TreeUpdate { nodes: Vec::new(), tree: None, tree_id: TreeId::ROOT, focus: self.root_focus() }
    }

    fn root_focus(&self) -> NodeId {
        if self.grafted().any(|w| w == self.focus) { graft_node(self.focus) } else { WINDOW_NODE }
    }

    /// The window an action in a subtree is for, and the action.
    pub fn action(&self, request: &accesskit::ActionRequest) -> Option<(u64, A11yAction)> {
        let window = self.grafted().find(|&w| tree_id(w) == request.target_tree)?;
        action(request).map(|a| (window, a))
    }

    /// Placed windows with a tree to graft, bottom to top.
    fn grafted(&self) -> impl Iterator<Item = u64> + '_ {
        self.places.iter().map(|p| p.window).filter(|w| self.trees.get(w).is_some_and(|t| t.root() != 0))
    }

    /// The canvas's own tree: its window node, a graft per placed window
    /// with a tree (transformed to where it's drawn), and the live region;
    /// focus on the keys' window if its subtree is there already (`grafted`).
    fn root(&self, title: &str, announcer: &Announcer, scale: f64, grafted_already: bool) -> TreeUpdate {
        let grafted: Vec<u64> = self.grafted().collect();
        let mut nodes = Vec::with_capacity(grafted.len() + 2);
        for &w in &grafted {
            let p = self.places.iter().find(|p| p.window == w).expect("grafted windows are placed");
            let [x, y, width, height] = p.rect;
            let (sx, sy) = (width / p.size.0.max(1.0), height / p.size.1.max(1.0));
            let mut g = Node::new(Role::GenericContainer);
            g.set_tree_id(tree_id(w));
            // Its subtree's coordinates are the window's own physical pixels.
            g.set_transform(accesskit::Affine::translate((x * scale, y * scale)) * accesskit::Affine::scale_non_uniform(sx, sy));
            nodes.push((graft_node(w), g));
        }
        let mut window = Node::new(Role::Window);
        window.set_label(title);
        let mut children: Vec<NodeId> = grafted.iter().map(|&w| graft_node(w)).collect();
        children.push(ANNOUNCE_NODE);
        window.set_children(children);
        nodes.push((WINDOW_NODE, window));
        nodes.push((ANNOUNCE_NODE, announcer.node()));
        let focus = if grafted_already { self.root_focus() } else { WINDOW_NODE };
        TreeUpdate { nodes, tree: Some(TreeInfo::new(WINDOW_NODE)), tree_id: TreeId::ROOT, focus }
    }

    fn subtree_full(&self, window: u64, scale: f64) -> TreeUpdate {
        let tree = &self.trees[&window];
        let nodes = tree.nodes().map(|n| (NodeId(n.id), node(n, scale))).collect();
        TreeUpdate { nodes, tree: Some(TreeInfo::new(NodeId(tree.root()))), tree_id: tree_id(window), focus: subtree_focus(tree) }
    }
}

fn subtree_focus(tree: &Tree) -> NodeId {
    NodeId(if tree.focus() != 0 { tree.focus() } else { tree.root() })
}

/// What the window's live region says (its last announcement).
#[derive(Clone, Debug, Default)]
pub struct Announcer {
    text: String,
    assertive: bool,
}

impl Announcer {
    /// Says `text`: the live region takes it as its name. The same text twice
    /// gets a zero-width space, toggled, so its name still changes and it's
    /// said again.
    pub fn say(&mut self, text: &str, assertive: bool) {
        let again = self.text.trim_end_matches('\u{200b}') == text && !self.text.ends_with('\u{200b}');
        self.text = if again { format!("{text}\u{200b}") } else { text.to_string() };
        self.assertive = assertive;
    }

    fn node(&self) -> Node {
        // A label's text is its value in AccessKit (the AT-SPI adapter names
        // a Label from it, and announces a live region's name changing).
        let mut n = Node::new(Role::Label);
        if !self.text.is_empty() {
            n.set_value(self.text.as_str());
        }
        n.set_live(if self.assertive { Live::Assertive } else { Live::Polite });
        n
    }
}

/// The whole tree, for AccessKit's first request.
pub fn full(tree: &Tree, title: &str, announcer: &Announcer, scale: f64) -> TreeUpdate {
    let mut nodes: Vec<(NodeId, Node)> = tree.nodes().map(|n| (NodeId(n.id), node(n, scale))).collect();
    nodes.push((WINDOW_NODE, window(tree, title)));
    nodes.push((ANNOUNCE_NODE, announcer.node()));
    TreeUpdate { nodes, tree: Some(TreeInfo::new(WINDOW_NODE)), tree_id: TreeId::ROOT, focus: focus(tree) }
}

/// An update already applied to `tree`, for AccessKit.
pub fn incremental(tree: &Tree, update: &A11yUpdate, title: &str, announcer: &Announcer, scale: f64) -> TreeUpdate {
    if update.reset {
        return full(tree, title, announcer, scale);
    }
    // The tree already has the changes applied: AccessKit takes nodes whole.
    let mut nodes: Vec<(NodeId, Node)> =
        update.nodes.iter().filter_map(|c| tree.get(c.id)).map(|n| (NodeId(n.id), node(n, scale))).collect();
    nodes.push((WINDOW_NODE, window(tree, title)));
    TreeUpdate { nodes, tree: None, tree_id: TreeId::ROOT, focus: focus(tree) }
}

/// The live region's new text, for AccessKit to announce.
pub fn announcement(tree: &Tree, announcer: &Announcer) -> TreeUpdate {
    TreeUpdate { nodes: vec![(ANNOUNCE_NODE, announcer.node())], tree: None, tree_id: TreeId::ROOT, focus: focus(tree) }
}

/// What a screen reader asked, as an AP action (None for the viewer's own node).
pub fn action(request: &accesskit::ActionRequest) -> Option<A11yAction> {
    let node = request.target_node.0;
    if request.target_node == WINDOW_NODE || request.target_node == ANNOUNCE_NODE {
        return None;
    }
    Some(match (request.action, &request.data) {
        (Action::Focus, _) => A11yAction::Focus { node },
        (Action::Click, _) => A11yAction::Click { node },
        (Action::SetValue, Some(accesskit::ActionData::Value(v))) => A11yAction::SetValue { node, value: v.to_string() },
        _ => return None,
    })
}

fn focus(tree: &Tree) -> NodeId {
    if tree.focus() != 0 { NodeId(tree.focus()) } else { WINDOW_NODE }
}

fn window(tree: &Tree, title: &str) -> Node {
    let mut n = Node::new(Role::Window);
    n.set_label(title);
    let mut children = Vec::with_capacity(2);
    if tree.root() != 0 {
        children.push(NodeId(tree.root()));
    }
    children.push(ANNOUNCE_NODE);
    n.set_children(children);
    n
}

fn node(a: &A11yNode, scale: f64) -> Node {
    let role = role(&a.role);
    let mut n = Node::new(role);
    if !a.label.is_empty() {
        n.set_label(a.label.as_str());
    }
    if !a.description.is_empty() {
        n.set_description(a.description.as_str());
    }
    // A text run always has a value, empty or not (AccessKit unwraps it).
    if !a.value.is_empty() || role == Role::TextRun {
        n.set_value(a.value.as_str());
    } else if role == Role::Label {
        // AccessKit's platform adapters (UI Automation's and AT-SPI's alike)
        // name a label by its value, while AP's name is the label: without
        // this a screen reader read apps' labels as nothing.
        n.set_value(a.label.as_str());
    }
    let [x, y, w, h] = a.bounds;
    if w > 0.0 && h > 0.0 {
        n.set_bounds(Rect { x0: x * scale, y0: y * scale, x1: (x + w) * scale, y1: (y + h) * scale });
    }
    n.set_children(a.children.iter().map(|&c| NodeId(c)).collect::<Vec<_>>());
    if a.has(A11yNode::DISABLED) {
        n.set_disabled();
    }
    if a.has(A11yNode::READ_ONLY) {
        n.set_read_only();
    }
    if a.has(A11yNode::REQUIRED) {
        n.set_required();
    }
    if a.has(A11yNode::SELECTED) {
        n.set_selected(true);
    }
    if a.has(A11yNode::EXPANDED) {
        n.set_expanded(true);
    } else if a.has(A11yNode::COLLAPSED) {
        n.set_expanded(false);
    }
    if a.has(A11yNode::MIXED) {
        n.set_toggled(Toggled::Mixed);
    } else if a.has(A11yNode::CHECKED) {
        n.set_toggled(Toggled::True);
    } else if matches!(role, Role::CheckBox | Role::Switch | Role::RadioButton | Role::MenuItemCheckBox | Role::MenuItemRadio) {
        n.set_toggled(Toggled::False);
    }
    if !a.character_lengths.is_empty() {
        n.set_character_lengths(a.character_lengths.clone());
    }
    if !a.word_starts.is_empty() {
        n.set_word_starts(a.word_starts.clone());
    }
    // The geometry tier: 1/8 logical pixels from the run's start, to physical.
    if !a.character_widths.is_empty() {
        let px = |v: &[u16]| v.iter().map(|&p| (f64::from(p) / 8.0 * scale) as f32).collect::<Vec<f32>>();
        n.set_character_positions(px(&pw_a11y::character_positions(a)));
        n.set_character_widths(px(&a.character_widths));
        // AccessKit reads geometry only along a direction; AP doesn't carry
        // one yet, so runs are taken as left to right.
        n.set_text_direction(accesskit::TextDirection::LeftToRight);
    }
    if let Some(t) = a.text_selection {
        n.set_text_selection(TextSelection {
            anchor: TextPosition { node: NodeId(t.anchor_node), character_index: t.anchor_character as usize },
            focus: TextPosition { node: NodeId(t.focus_node), character_index: t.focus_character as usize },
        });
    }
    for (bit, action) in
        [(A11yNode::CAN_FOCUS, Action::Focus), (A11yNode::CAN_CLICK, Action::Click), (A11yNode::CAN_SET_VALUE, Action::SetValue)]
    {
        if a.actions & bit != 0 {
            n.add_action(action);
        }
    }
    n
}

macro_rules! roles {
    ($($r:ident)*) => {
        /// AP role names are AccessKit's `Role` variant names; unknown ones are generic.
        fn role(name: &str) -> Role {
            match name {
                $(stringify!($r) => Role::$r,)*
                _ => Role::GenericContainer,
            }
        }
    };
}

roles! {
    Unknown TextRun Cell Label Image Link Row ListItem ListMarker TreeItem ListBoxOption MenuItem MenuListOption Paragraph
    GenericContainer CheckBox RadioButton TextInput Button DefaultButton Pane RowHeader ColumnHeader RowGroup List Table
    LayoutTableCell LayoutTableRow LayoutTable Switch Menu MultilineTextInput SearchInput DateInput DateTimeInput WeekInput
    MonthInput TimeInput EmailInput NumberInput PasswordInput PhoneNumberInput UrlInput Abbr Alert AlertDialog Application
    Article Audio Banner Blockquote Canvas Caption Caret Code ColorWell ComboBox EditableComboBox Complementary Comment
    ContentDeletion ContentInsertion ContentInfo Definition DescriptionList Details Dialog DisclosureTriangle Document
    EmbeddedObject Emphasis Feed FigureCaption Figure Footer Form Grid GridCell Group Header Heading Iframe
    IframePresentational ImeCandidate Keyboard Legend LineBreak ListBox Log Main Mark Marquee Math MenuBar MenuItemCheckBox
    MenuItemRadio MenuListPopup Meter Navigation Note PluginObject ProgressIndicator RadioGroup Region RootWebArea Ruby
    RubyAnnotation ScrollBar ScrollView Search Section SectionFooter SectionHeader Slider SpinButton Splitter Status Strong
    Suggestion SvgRoot Tab TabList TabPanel Term Time Timer TitleBar Toolbar Tooltip Tree TreeGrid Video WebView Window
    ListGrid Terminal
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_remote_tree_hangs_under_the_window_node() {
        let mut tree = Tree::default();
        let button = A11yNode {
            id: 2,
            role: "Button".into(),
            label: "Open".into(),
            bounds: [10.0, 10.0, 20.0, 10.0],
            actions: A11yNode::CAN_CLICK,
            ..Default::default()
        };
        let root = A11yNode { id: 1, role: "Pane".into(), children: vec![2], ..Default::default() };
        let nodes = [root, button].iter().map(pw_a11y::whole).collect();
        tree.apply(&A11yUpdate { nodes, removed: vec![], root: 1, focus: 2, reset: true }).unwrap();
        let update = full(&tree, "Files", &Announcer::default(), 1.5);
        assert_eq!(update.focus, NodeId(2));
        let window = &update.nodes.iter().find(|(id, _)| *id == WINDOW_NODE).unwrap().1;
        assert_eq!(window.children(), &[NodeId(1), ANNOUNCE_NODE], "the remote root, then the live region for announcements");
        let button = &update.nodes.iter().find(|(id, _)| *id == NodeId(2)).unwrap().1;
        assert_eq!((button.role(), button.label()), (Role::Button, Some("Open")));
        assert_eq!(button.bounds(), Some(Rect { x0: 15.0, y0: 15.0, x1: 45.0, y1: 30.0 }));
        assert!(button.supports_action(Action::Click));
        assert_eq!(role("NotARole"), Role::GenericContainer);
    }

    struct Quiet;
    impl accesskit_consumer::TreeChangeHandler for Quiet {
        fn node_added(&mut self, _: &accesskit_consumer::NodeRef) {}
        fn node_updated(&mut self, _: &accesskit_consumer::NodeRef, _: &accesskit_consumer::NodeRef) {}
        fn focus_moved(&mut self, _: Option<&accesskit_consumer::NodeRef>, _: Option<&accesskit_consumer::NodeRef>) {}
        fn node_removed(&mut self, _: &accesskit_consumer::NodeRef) {}
    }

    /// A window's tree: a pane with one button, `label`, at (10, 10, 20, 10).
    fn window_tree(label: &str) -> A11yUpdate {
        let button = A11yNode {
            id: 2,
            role: "Button".into(),
            label: label.into(),
            bounds: [10.0, 10.0, 20.0, 10.0],
            actions: A11yNode::CAN_CLICK,
            ..Default::default()
        };
        let root = A11yNode { id: 1, role: "Pane".into(), children: vec![2], ..Default::default() };
        A11yUpdate { nodes: [root, button].iter().map(pw_a11y::whole).collect(), removed: vec![], root: 1, focus: 2, reset: true }
    }

    #[test]
    fn desktop_modes_windows_are_grafted_where_theyre_drawn_and_actions_go_back_to_them() {
        let (announcer, scale) = (Announcer::default(), 2.0);
        let mut grafts = Grafts::default();
        // Two windows' trees, then their places: 7 at (100, 50) drawn at half
        // its size, 8 at (0, 0) as is; the keys go to 8.
        assert!(grafts.update(7, &window_tree("Seven"), "Session", &announcer, scale).is_empty(), "not placed yet");
        grafts.update(8, &window_tree("Eight"), "Session", &announcer, scale);
        let places = vec![
            Place { window: 8, rect: [0.0, 0.0, 400.0, 300.0], size: (400.0, 300.0) },
            Place { window: 7, rect: [100.0, 50.0, 200.0, 150.0], size: (400.0, 300.0) },
        ];
        let mut updates = grafts.place(places, 8, "Session", &announcer, scale).into_iter();
        let mut tree = accesskit_consumer::Tree::new(updates.next().unwrap(), true);
        for u in updates {
            tree.update_and_process_changes(u, &mut Quiet);
        }
        let state = tree.state();
        let button = |window: u64| state.node_by_tree_local_id(NodeId(2), tree_id(window)).expect("grafted");
        // Seven's button: (10, 10, 20, 10) logical in the window, half size,
        // then at (100, 50) on the canvas; physical pixels at scale 2.
        let seven = button(7).bounding_box().unwrap();
        assert_eq!((seven.x0, seven.y0, seven.x1, seven.y1), (210.0, 110.0, 230.0, 120.0));
        assert_eq!(button(8).bounding_box().map(|r| (r.x0, r.y0)), Some((20.0, 20.0)));
        assert_eq!(button(7).label().as_deref(), Some("Seven"));
        assert_eq!(state.focus().map(|f| f.label()), Some(Some("Eight".to_string())), "the keys' window's focus");
        // A click on Seven's button goes to window 7.
        let click = accesskit::ActionRequest { action: Action::Click, target_tree: tree_id(7), target_node: NodeId(2), data: None };
        assert_eq!(grafts.action(&click), Some((7, A11yAction::Click { node: 2 })));
        // Seven's label changes: an update to its subtree alone.
        let relabel = A11yUpdate {
            nodes: vec![pw_a11y::whole(&A11yNode { id: 2, role: "Button".into(), label: "Seven!".into(), ..Default::default() })],
            root: 1,
            focus: 2,
            ..Default::default()
        };
        let updates = grafts.update(7, &relabel, "Session", &announcer, scale);
        assert_eq!(updates.iter().map(|u| u.tree_id).collect::<Vec<_>>(), [tree_id(7)]);
        for u in updates {
            tree.update_and_process_changes(u, &mut Quiet);
        }
        let label = |tree: &accesskit_consumer::Tree, w| tree.state().node_by_tree_local_id(NodeId(2), tree_id(w)).and_then(|n| n.label());
        assert_eq!(label(&tree, 7).as_deref(), Some("Seven!"));
        // Window 7 goes off the canvas (another workspace): its graft goes, 8's stays.
        let only_eight = vec![Place { window: 8, rect: [0.0, 0.0, 400.0, 300.0], size: (400.0, 300.0) }];
        for u in grafts.place(only_eight, 8, "Session", &announcer, scale) {
            tree.update_and_process_changes(u, &mut Quiet);
        }
        assert_eq!((label(&tree, 7), label(&tree, 8).as_deref()), (None, Some("Eight")));
    }

    #[test]
    fn a_labels_text_is_its_name_as_screen_readers_read_it() {
        let mut tree = Tree::default();
        let label = A11yNode { id: 2, role: "Label".into(), label: "Press any key".into(), ..Default::default() };
        let root = A11yNode { id: 1, role: "Pane".into(), children: vec![2], ..Default::default() };
        let nodes = [root, label].iter().map(pw_a11y::whole).collect();
        tree.apply(&A11yUpdate { nodes, removed: vec![], root: 1, focus: 0, reset: true }).unwrap();
        let tree = accesskit_consumer::Tree::new(full(&tree, "Announcer", &Announcer::default(), 1.0), true);
        let label = tree.state().node_by_tree_local_id(NodeId(2), TreeId::ROOT).unwrap();
        // What UI Automation's Name and AT-SPI's name are made from.
        assert!(label.label_comes_from_value());
        assert_eq!(label.value().as_deref(), Some("Press any key"));
    }

    #[test]
    fn geometry_goes_to_physical_pixels_and_announcements_always_change_the_name() {
        let run = A11yNode {
            id: 3,
            role: "TextRun".into(),
            value: "ab".into(),
            character_lengths: vec![1, 1],
            character_positions: vec![0, 60],
            character_widths: vec![60, 60],
            ..Default::default()
        };
        let n = node(&run, 2.0);
        assert_eq!(n.character_positions(), Some(&[0.0, 15.0][..]));
        assert_eq!(n.character_widths(), Some(&[15.0, 15.0][..]));
        let mut a = Announcer::default();
        a.say("Saved", false);
        let first = a.node().value().map(str::to_string);
        a.say("Saved", false);
        assert_ne!(a.node().value().map(str::to_string), first, "said again");
        a.say("Saved", true);
        assert_eq!(a.node().value(), Some("Saved"));
        assert_eq!(a.node().live(), Some(Live::Assertive));
    }
}
