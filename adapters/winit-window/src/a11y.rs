//! A window's accessibility tree as AccessKit wants it: the viewer's own
//! window node as the root, with the remote tree beneath it (decision 5: the
//! viewer draws chrome, so it owns the root). Bounds go from logical pixels
//! to the window's physical pixels.

use accesskit::{Action, Node, NodeId, Rect, Role, Toggled, TreeId, TreeInfo, TreeUpdate};
use pw_a11y::Tree;
use pw_proto::common::{A11yAction, A11yNode, A11yUpdate};

/// The viewer's window node (remote ids are never this large).
pub const WINDOW_NODE: NodeId = NodeId(u64::MAX);

/// The whole tree, for AccessKit's first request.
pub fn full(tree: &Tree, title: &str, scale: f64) -> TreeUpdate {
    let mut nodes: Vec<(NodeId, Node)> = tree.nodes().map(|n| (NodeId(n.id), node(n, scale))).collect();
    nodes.push((WINDOW_NODE, window(tree, title)));
    TreeUpdate { nodes, tree: Some(TreeInfo::new(WINDOW_NODE)), tree_id: TreeId::ROOT, focus: focus(tree) }
}

/// An update already applied to `tree`, for AccessKit.
pub fn incremental(tree: &Tree, update: &A11yUpdate, title: &str, scale: f64) -> TreeUpdate {
    if update.reset {
        return full(tree, title, scale);
    }
    let mut nodes: Vec<(NodeId, Node)> =
        update.nodes.iter().filter(|n| tree.get(n.id).is_some()).map(|n| (NodeId(n.id), node(n, scale))).collect();
    nodes.push((WINDOW_NODE, window(tree, title)));
    TreeUpdate { nodes, tree: None, tree_id: TreeId::ROOT, focus: focus(tree) }
}

/// What a screen reader asked, as an AP action (None for the viewer's own node).
pub fn action(request: &accesskit::ActionRequest) -> Option<A11yAction> {
    let node = request.target_node.0;
    if request.target_node == WINDOW_NODE {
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
    if tree.root() != 0 {
        n.set_children(vec![NodeId(tree.root())]);
    }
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
    if !a.value.is_empty() {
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
        tree.apply(&A11yUpdate { nodes: vec![root, button], removed: vec![], root: 1, focus: 2, reset: true }).unwrap();
        let update = full(&tree, "Files", 1.5);
        assert_eq!(update.focus, NodeId(2));
        let window = &update.nodes.iter().find(|(id, _)| *id == WINDOW_NODE).unwrap().1;
        assert_eq!(window.children(), &[NodeId(1)]);
        let button = &update.nodes.iter().find(|(id, _)| *id == NodeId(2)).unwrap().1;
        assert_eq!((button.role(), button.label()), (Role::Button, Some("Open")));
        assert_eq!(button.bounds(), Some(Rect { x0: 15.0, y0: 15.0, x1: 45.0, y1: 30.0 }));
        assert!(button.supports_action(Action::Click));
        assert_eq!(role("NotARole"), Role::GenericContainer);
    }
}
