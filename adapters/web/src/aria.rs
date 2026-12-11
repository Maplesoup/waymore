//! A window's accessibility tree as the browser's: each node an element with
//! an ARIA role, name, description, states and value (decision 18), so the
//! browser's screen reader, or the OS's through the browser, reads remote
//! apps. Pure: the screen writes what this says into the DOM.

use pw_proto::common::A11yNode;

/// What a node becomes in the DOM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Aria {
    pub tag: &'static str,
    /// None: no role of its own (text, or a container screen readers skip).
    pub role: Option<&'static str>,
    pub attributes: Vec<(&'static str, String)>,
    /// Its own text, before its children's elements.
    pub text: Option<String>,
}

/// ARIA's role for an AccessKit role name (the AP vocabulary), and the tag
/// it goes in. None: a plain container, or text.
fn role(name: &str) -> (Option<&'static str>, &'static str) {
    let role = match name {
        "Window" | "Application" => "application",
        "Dialog" => "dialog",
        "AlertDialog" => "alertdialog",
        "Alert" => "alert",
        "Button" | "DefaultButton" => "button",
        "Switch" | "ToggleButton" => "switch",
        "CheckBox" => "checkbox",
        "RadioButton" => "radio",
        "RadioGroup" => "radiogroup",
        "MenuItemCheckBox" => "menuitemcheckbox",
        "MenuItemRadio" => "menuitemradio",
        "MenuItem" => "menuitem",
        "Menu" => "menu",
        "MenuBar" => "menubar",
        "ComboBox" | "EditableComboBox" => "combobox",
        "TextInput" | "MultilineTextInput" | "PasswordInput" | "SearchInput" | "Terminal" => "textbox",
        "SpinButton" => "spinbutton",
        "Slider" => "slider",
        "ProgressIndicator" | "Meter" => "progressbar",
        "ScrollBar" => "scrollbar",
        "Heading" => "heading",
        "Paragraph" => "paragraph",
        "Link" => "link",
        "Image" => "img",
        "List" => "list",
        "ListBox" => "listbox",
        "ListItem" => "listitem",
        "ListBoxOption" => "option",
        "Table" => "table",
        "Grid" => "grid",
        "Row" => "row",
        "Cell" | "GridCell" => "cell",
        "ColumnHeader" => "columnheader",
        "RowHeader" => "rowheader",
        "Tree" => "tree",
        "TreeItem" => "treeitem",
        "TreeGrid" => "treegrid",
        "Tab" => "tab",
        "TabList" => "tablist",
        "TabPanel" => "tabpanel",
        "Toolbar" => "toolbar",
        "Status" => "status",
        "Tooltip" => "tooltip",
        "Splitter" => "separator",
        "Document" => "document",
        "Group" => "group",
        "Form" => "form",
        "Article" => "article",
        "Log" => "log",
        "Timer" => "timer",
        "Math" => "math",
        "Navigation" => "navigation",
        "Search" => "search",
        "Note" => "note",
        "Figure" => "figure",
        _ => return (None, if name == "TextRun" || name == "Label" { "span" } else { "div" }),
    };
    (Some(role), "div")
}

/// Whether a role's value is its text (text fields), else announced as the
/// value of a range (sliders) or not at all.
fn value_is_text(name: &str) -> bool {
    matches!(name, "TextInput" | "MultilineTextInput" | "SearchInput" | "Terminal" | "ComboBox" | "EditableComboBox" | "Label" | "TextRun")
}

fn ranged(name: &str) -> bool {
    matches!(name, "Slider" | "ProgressIndicator" | "Meter" | "SpinButton" | "ScrollBar")
}

/// What `node` becomes.
pub fn aria(node: &A11yNode) -> Aria {
    let (role, tag) = role(&node.role);
    let mut attributes = Vec::new();
    let flag = |bit: u32| node.states & bit != 0;
    if !node.label.is_empty() {
        attributes.push(("aria-label", node.label.clone()));
    }
    if !node.description.is_empty() {
        attributes.push(("aria-description", node.description.clone()));
    }
    let checkable = matches!(role, Some("checkbox" | "radio" | "switch" | "menuitemcheckbox" | "menuitemradio"));
    if flag(A11yNode::MIXED) {
        attributes.push(("aria-checked", "mixed".into()));
    } else if checkable {
        attributes.push(("aria-checked", flag(A11yNode::CHECKED).to_string()));
    }
    for (bit, name) in [
        (A11yNode::DISABLED, "aria-disabled"),
        (A11yNode::SELECTED, "aria-selected"),
        (A11yNode::READ_ONLY, "aria-readonly"),
        (A11yNode::REQUIRED, "aria-required"),
    ] {
        if flag(bit) {
            attributes.push((name, "true".into()));
        }
    }
    if flag(A11yNode::EXPANDED) {
        attributes.push(("aria-expanded", "true".into()));
    } else if flag(A11yNode::COLLAPSED) {
        attributes.push(("aria-expanded", "false".into()));
    }
    if node.role == "MultilineTextInput" || (role == Some("textbox") && flag(A11yNode::MULTILINE)) {
        attributes.push(("aria-multiline", "true".into()));
    }
    if flag(A11yNode::OFFSCREEN) {
        attributes.push(("aria-hidden", "true".into()));
    }
    // A password's text never goes into the page.
    let secret = node.role == "PasswordInput" || flag(A11yNode::PROTECTED);
    let mut text = None;
    if !node.value.is_empty() && !secret {
        if ranged(&node.role) {
            attributes.push(("aria-valuetext", node.value.clone()));
        } else if value_is_text(&node.role) {
            text = Some(node.value.clone());
        } else {
            attributes.push(("aria-valuetext", node.value.clone()));
        }
    }
    if text.is_none() && role.is_none() && !node.label.is_empty() && node.children.is_empty() {
        // Plain text with only a label (a static label): its text is the label.
        text = Some(node.label.clone());
        attributes.retain(|(name, _)| *name != "aria-label");
    }
    Aria { tag, role, attributes, text }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(role: &str, label: &str, value: &str, states: u32) -> A11yNode {
        A11yNode { id: 1, role: role.into(), label: label.into(), value: value.into(), states, ..Default::default() }
    }

    fn attribute<'a>(aria: &'a Aria, name: &str) -> Option<&'a str> {
        aria.attributes.iter().find(|(n, _)| *n == name).map(|(_, v)| v.as_str())
    }

    #[test]
    fn every_role_the_bridge_sends_has_an_aria_role_or_is_text_or_a_container() {
        // The vocabulary the Wayland bridge maps AT-SPI to (bridges/wayland/src/a11y.rs).
        let vocabulary = [
            "Dialog",
            "Window",
            "Alert",
            "Button",
            "Switch",
            "CheckBox",
            "RadioButton",
            "MenuItemCheckBox",
            "MenuItemRadio",
            "MenuItem",
            "Menu",
            "MenuBar",
            "ComboBox",
            "MultilineTextInput",
            "TextInput",
            "PasswordInput",
            "SpinButton",
            "Slider",
            "ProgressIndicator",
            "ScrollBar",
            "Heading",
            "Paragraph",
            "Link",
            "Image",
            "List",
            "ListBox",
            "ListItem",
            "Table",
            "Row",
            "Cell",
            "ColumnHeader",
            "RowHeader",
            "Tree",
            "TreeItem",
            "Tab",
            "TabList",
            "Toolbar",
            "Status",
            "Tooltip",
            "Splitter",
            "Terminal",
            "Document",
            "Group",
            "Form",
            "Article",
            "Log",
            "Timer",
            "Math",
            "Application",
        ];
        for name in vocabulary {
            assert!(role(name).0.is_some(), "{name} has no ARIA role");
        }
        for (name, tag) in [("Label", "span"), ("TextRun", "span"), ("GenericContainer", "div"), ("ScrollView", "div"), ("TitleBar", "div")]
        {
            assert_eq!(role(name), (None, tag), "{name}");
        }
    }

    #[test]
    fn names_states_and_values_become_aria_attributes() {
        let ok = aria(&node("Button", "OK", "", A11yNode::FOCUSABLE | A11yNode::DISABLED));
        assert_eq!((ok.tag, ok.role), ("div", Some("button")));
        assert_eq!(attribute(&ok, "aria-label"), Some("OK"));
        assert_eq!(attribute(&ok, "aria-disabled"), Some("true"));
        let check = aria(&node("CheckBox", "Wrap", "", 0));
        assert_eq!(attribute(&check, "aria-checked"), Some("false"), "a checkbox always says whether it's checked");
        assert_eq!(attribute(&aria(&node("CheckBox", "Wrap", "", A11yNode::CHECKED)), "aria-checked"), Some("true"));
        assert_eq!(attribute(&aria(&node("CheckBox", "Wrap", "", A11yNode::MIXED)), "aria-checked"), Some("mixed"));
        assert_eq!(attribute(&aria(&node("TreeItem", "src", "", A11yNode::COLLAPSED)), "aria-expanded"), Some("false"));
        assert_eq!(attribute(&aria(&node("TreeItem", "src", "", A11yNode::EXPANDED)), "aria-expanded"), Some("true"));
        let slider = aria(&node("Slider", "Volume", "40%", 0));
        assert_eq!((attribute(&slider, "aria-valuetext"), slider.text.as_deref()), (Some("40%"), None));
        let field = aria(&node("MultilineTextInput", "Notes", "hello", A11yNode::EDITABLE));
        assert_eq!(
            (field.role, field.text.as_deref(), attribute(&field, "aria-multiline")),
            (Some("textbox"), Some("hello"), Some("true"))
        );
        let run = aria(&node("TextRun", "", "a line", 0));
        assert_eq!((run.tag, run.role, run.text.as_deref()), ("span", None, Some("a line")));
        let label = aria(&node("Label", "The app wants the microphone", "", 0));
        assert_eq!(
            (label.text.as_deref(), attribute(&label, "aria-label")),
            (Some("The app wants the microphone"), None),
            "a label reads as text"
        );
        assert_eq!(attribute(&aria(&node("Group", "", "", A11yNode::OFFSCREEN)), "aria-hidden"), Some("true"));
    }

    #[test]
    fn passwords_never_reach_the_page() {
        for secret in [node("PasswordInput", "Password", "hunter2", 0), node("TextInput", "PIN", "1234", A11yNode::PROTECTED)] {
            let aria = aria(&secret);
            assert_eq!(aria.text, None);
            assert!(aria.attributes.iter().all(|(_, v)| !v.contains("hunter2") && !v.contains("1234")), "{aria:?}");
            assert_eq!(aria.role, Some("textbox"));
        }
    }
}
