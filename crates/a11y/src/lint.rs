//! The accessibility lint (Stage 3: "every control has a name, a role and
//! keyboard focus; an app that fails does not ship"). It runs on a window's
//! tree as a viewer mirrors it, so it checks what assistive technology will
//! actually get, from any app in any language.

use pw_proto::common::A11yNode;

use crate::Tree;

/// Roles that are controls: the user acts on them, so they need a name and
/// must be reachable from the keyboard. (Nodes with a click or set-value
/// action count too, whatever their role.)
pub const CONTROL_ROLES: &[&str] = &[
    "Button",
    "CheckBox",
    "ColorWell",
    "ComboBox",
    "DateInput",
    "DisclosureTriangle",
    "EditableComboBox",
    "Link",
    "ListBoxOption",
    "MenuItem",
    "MenuItemCheckBox",
    "MenuItemRadio",
    "MultilineTextInput",
    "PasswordInput",
    "RadioButton",
    "ScrollBar",
    "SearchInput",
    "Slider",
    "SpinButton",
    "Switch",
    "Tab",
    "TextInput",
    "ToggleButton",
    "TreeItem",
];

/// Something assistive technology would get wrong.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    /// The window has no tree at all.
    NoTree,
    /// A node without a role.
    NoRole { node: u64 },
    /// A control a screen reader can only call by its role.
    Unnamed { node: u64, role: String },
    /// A control the keyboard can't reach: not focusable, or no focus action.
    NotFocusable { node: u64, role: String, label: String },
    /// A control with no size, which magnifiers and pointer users can't find.
    NoBounds { node: u64, role: String, label: String },
    /// The tree's focus is on a node that can't take it.
    FocusOnUnfocusable { node: u64 },
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Problem::NoTree => write!(f, "the window has no accessibility tree"),
            Problem::NoRole { node } => write!(f, "node {node} has no role"),
            Problem::Unnamed { node, role } => write!(f, "{role} {node} has no name"),
            Problem::NotFocusable { node, role, label } => write!(f, "{role} {node} {label:?} can't take keyboard focus"),
            Problem::NoBounds { node, role, label } => write!(f, "{role} {node} {label:?} has no size"),
            Problem::FocusOnUnfocusable { node } => write!(f, "the focus is on node {node}, which can't take it"),
        }
    }
}

/// Whether `node` is a control.
pub fn is_control(node: &A11yNode) -> bool {
    CONTROL_ROLES.contains(&node.role.as_str()) || node.actions & (A11yNode::CAN_CLICK | A11yNode::CAN_SET_VALUE) != 0
}

/// Every problem in `tree`, in node order. Disabled controls need a name but
/// not focus (toolkits skip them in the focus order); offscreen ones need no
/// size.
pub fn lint(tree: &Tree) -> Vec<Problem> {
    let mut out = Vec::new();
    if tree.is_empty() {
        return vec![Problem::NoTree];
    }
    for node in tree.nodes() {
        if node.role.trim().is_empty() {
            out.push(Problem::NoRole { node: node.id });
            continue;
        }
        if !is_control(node) {
            continue;
        }
        let (role, label) = (node.role.clone(), node.label.clone());
        if label.trim().is_empty() {
            out.push(Problem::Unnamed { node: node.id, role: role.clone() });
        }
        if !node.has(A11yNode::DISABLED) && !(node.has(A11yNode::FOCUSABLE) && node.actions & A11yNode::CAN_FOCUS != 0) {
            out.push(Problem::NotFocusable { node: node.id, role: role.clone(), label: label.clone() });
        }
        // Scrolled out of view: no place on screen, rightly.
        if !node.has(A11yNode::OFFSCREEN) && !(node.bounds[2] > 0.0 && node.bounds[3] > 0.0) {
            out.push(Problem::NoBounds { node: node.id, role, label });
        }
    }
    let focus = tree.focus();
    if focus != 0 && focus != tree.root() && tree.get(focus).is_some_and(|n| is_control(n) && !n.has(A11yNode::FOCUSABLE)) {
        out.push(Problem::FocusOnUnfocusable { node: focus });
    }
    out
}

#[cfg(test)]
mod tests {
    use pw_proto::common::A11yUpdate;

    use super::*;
    use crate::whole;

    fn tree(nodes: &[A11yNode], focus: u64) -> Tree {
        let mut t = Tree::default();
        let update = A11yUpdate { nodes: nodes.iter().map(whole).collect(), root: 1, focus, reset: true, ..Default::default() };
        t.apply(&update).unwrap();
        t
    }

    fn node(id: u64, role: &str, label: &str, states: u32, actions: u32, children: Vec<u64>) -> A11yNode {
        A11yNode {
            id,
            role: role.into(),
            label: label.into(),
            bounds: [0.0, 0.0, 80.0, 24.0],
            states,
            actions,
            children,
            ..Default::default()
        }
    }

    const FOCUS: u32 = A11yNode::FOCUSABLE;
    const ACT: u32 = A11yNode::CAN_FOCUS | A11yNode::CAN_CLICK;

    #[test]
    fn a_good_dialog_passes() {
        let t = tree(
            &[
                node(1, "Dialog", "Allow?", 0, 0, vec![2, 3, 4, 5]),
                node(2, "Label", "The app wants the microphone", 0, 0, vec![]),
                node(3, "Button", "Allow", FOCUS, ACT, vec![]),
                node(4, "Button", "Don't allow", FOCUS | A11yNode::DISABLED, 0, vec![]),
                A11yNode { bounds: [0.0; 4], ..node(5, "ListItem", "Scrolled away", FOCUS | A11yNode::OFFSCREEN, ACT, vec![]) },
            ],
            3,
        );
        assert_eq!(lint(&t), []);
    }

    #[test]
    fn each_problem_is_found() {
        assert_eq!(lint(&Tree::default()), [Problem::NoTree]);
        let mut sized = node(5, "Slider", "Volume", FOCUS, A11yNode::CAN_FOCUS | A11yNode::CAN_SET_VALUE, vec![]);
        sized.bounds = [0.0, 0.0, 0.0, 10.0];
        let t = tree(
            &[
                node(1, "Window", "", 0, 0, vec![2, 3, 4, 5, 6]),
                node(2, "", "", 0, 0, vec![]),
                node(3, "Button", "", FOCUS, ACT, vec![]),
                node(4, "Button", "OK", 0, A11yNode::CAN_CLICK, vec![]),
                sized,
                // A clickable generic node is a control too.
                node(6, "GenericContainer", "", 0, A11yNode::CAN_CLICK, vec![]),
            ],
            4,
        );
        let problems = lint(&t);
        assert_eq!(
            problems,
            [
                Problem::NoRole { node: 2 },
                Problem::Unnamed { node: 3, role: "Button".into() },
                Problem::NotFocusable { node: 4, role: "Button".into(), label: "OK".into() },
                Problem::NoBounds { node: 5, role: "Slider".into(), label: "Volume".into() },
                Problem::Unnamed { node: 6, role: "GenericContainer".into() },
                Problem::NotFocusable { node: 6, role: "GenericContainer".into(), label: String::new() },
                Problem::FocusOnUnfocusable { node: 4 },
            ]
        );
        assert!(problems.iter().all(|p| !p.to_string().is_empty()));
    }
}
