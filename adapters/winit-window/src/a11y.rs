//! A window's accessibility tree as AccessKit wants it: the viewer's own
//! window node as the root, with the remote tree beneath it (decision 5: the
//! viewer draws chrome, so it owns the root). Bounds go from logical pixels
//! to the window's physical pixels. Announcements go through a live region
//! the viewer adds under its window node: AccessKit announces a live
//! region's new name on every platform.

use accesskit::{Action, Live, Node, NodeId, Rect, Role, TextPosition, TextSelection, Toggled, TreeId, TreeInfo, TreeUpdate};
use pw_a11y::Tree;
use pw_proto::common::{A11yAction, A11yNode, A11yUpdate};

/// The viewer's window node and its announcement live region (remote ids
/// are never this large).
pub const WINDOW_NODE: NodeId = NodeId(u64::MAX);
pub const ANNOUNCE_NODE: NodeId = NodeId(u64::MAX - 1);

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
