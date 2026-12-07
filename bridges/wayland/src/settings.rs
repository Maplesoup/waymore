//! The session's theme as the settings portal's settings
//! (`org.freedesktop.portal.Settings`), for the bridge's apps: what the
//! record says overrides the desktop's own portal, and the desktop's portal
//! answers the rest (the bus, `bus.rs`).
//!
//! The record speaks where it's set to something:
//!
//! - `org.freedesktop.appearance`: `color-scheme` (1 dark, 2 light) unless
//!   no preference; `contrast` 1 when high contrast is on;
//!   `reduced-motion` 1 when reduced motion is on; `accent-color` (its
//!   red, green and blue, 0 to 1) when the accent colour is set.
//! - `org.gnome.desktop.interface`, as GTK reads it through the portal:
//!   `font-name`, `document-font-name` and `monospace-font-name` ("Family
//!   Size") for the fonts it names, and `text-scaling-factor` when the
//!   text scale is set.
//! - The desktop's own settings, as they are (they win over the above for
//!   the same key). Integers that fit are 32-bit, as GSettings' are.
//!
//! "Off" can't be told from "unset" for high contrast and reduced motion,
//! so the desktop's own value stands then.

use pw_proto::common::{ColorScheme, Font, SettingValue, Theme};

/// A setting's value as the portal sends it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Value {
    Text(String),
    Flag(bool),
    Int32(i32),
    Int64(i64),
    Number(f64),
    Unsigned(u32),
    /// Red, green and blue, 0 to 1.
    Colour(f64, f64, f64),
}

/// One setting: namespace, key, value.
pub(crate) type Entry = (String, String, Value);

pub(crate) const APPEARANCE: &str = "org.freedesktop.appearance";
const INTERFACE: &str = "org.gnome.desktop.interface";

fn font_name(f: &Font) -> Option<String> {
    if f.family.is_empty() {
        return None;
    }
    Some(if f.size > 0.0 { format!("{} {}", f.family, f.size) } else { f.family.clone() })
}

/// What the record says, one entry per namespace and key. At most the
/// record's settings (128, the protocol's limit) and eight of its own.
pub(crate) fn overlay(theme: &Theme) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    let mut put = |namespace: &str, key: &str, value: Value| {
        out.retain(|(n, k, _)| !(n == namespace && k == key));
        out.push((namespace.into(), key.into(), value));
    };
    match theme.color_scheme() {
        ColorScheme::Dark => put(APPEARANCE, "color-scheme", Value::Unsigned(1)),
        ColorScheme::Light => put(APPEARANCE, "color-scheme", Value::Unsigned(2)),
        ColorScheme::NoPreference => {}
    }
    if theme.high_contrast {
        put(APPEARANCE, "contrast", Value::Unsigned(1));
    }
    if theme.reduce_motion {
        put(APPEARANCE, "reduced-motion", Value::Unsigned(1));
    }
    if let Some(accent) = theme.colors.as_ref().map(|c| c.accent).filter(|&a| a != 0) {
        let channel = |shift: u32| f64::from((accent >> shift) & 0xff) / 255.0;
        put(APPEARANCE, "accent-color", Value::Colour(channel(24), channel(16), channel(8)));
    }
    for (key, font) in
        [("font-name", &theme.interface_font), ("document-font-name", &theme.document_font), ("monospace-font-name", &theme.monospace_font)]
    {
        if let Some(name) = font.as_ref().and_then(font_name) {
            put(INTERFACE, key, Value::Text(name));
        }
    }
    if theme.text_scale > 0.0 {
        put(INTERFACE, "text-scaling-factor", Value::Number(theme.text_scale));
    }
    for s in &theme.settings {
        let value = match &s.value {
            Some(SettingValue::Text(t)) => Value::Text(t.clone()),
            Some(SettingValue::Flag(b)) => Value::Flag(*b),
            Some(SettingValue::Integer(i)) => i32::try_from(*i).map_or(Value::Int64(*i), Value::Int32),
            Some(SettingValue::Number(n)) => Value::Number(*n),
            None => continue,
        };
        put(&s.namespace, &s.key, value);
    }
    out
}

/// The value the overlay holds for a namespace and key.
pub(crate) fn find<'a>(overlay: &'a [Entry], namespace: &str, key: &str) -> Option<&'a Value> {
    overlay.iter().find(|(n, k, _)| n == namespace && k == key).map(|(_, _, v)| v)
}

/// What changed from `old` to `new`: each namespace and key now said
/// differently (its new value), or no longer said (None: the desktop's
/// value stands again).
pub(crate) fn changes(old: &[Entry], new: &[Entry]) -> Vec<(String, String, Option<Value>)> {
    let mut out: Vec<_> =
        new.iter().filter(|(n, k, v)| find(old, n, k) != Some(v)).map(|(n, k, v)| (n.clone(), k.clone(), Some(v.clone()))).collect();
    out.extend(old.iter().filter(|(n, k, _)| find(new, n, k).is_none()).map(|(n, k, _)| (n.clone(), k.clone(), None)));
    out
}

/// Whether ReadAll's namespaces take `namespace`: none given is all; one
/// ending in `*` takes those beginning with what's before it.
pub(crate) fn wanted(namespaces: &[String], namespace: &str) -> bool {
    namespaces.is_empty()
        || namespaces.iter().any(|n| match n.strip_suffix('*') {
            Some(prefix) => namespace.starts_with(prefix),
            None => n == namespace,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pw_proto::common::{Setting, ThemeColors};

    fn setting(namespace: &str, key: &str, value: SettingValue) -> Setting {
        Setting { namespace: namespace.into(), key: key.into(), value: Some(value) }
    }

    #[test]
    fn the_record_speaks_where_its_set() {
        assert!(overlay(&Theme::default()).is_empty(), "an unset record says nothing: the desktop's stand");
        let theme = Theme {
            color_scheme: ColorScheme::Dark as i32,
            high_contrast: true,
            text_scale: 1.25,
            colors: Some(ThemeColors { accent: 0x3366ffff, ..Default::default() }),
            interface_font: Some(Font { family: "Inter".into(), size: 11.0, ..Default::default() }),
            monospace_font: Some(Font { family: "JetBrains Mono".into(), ..Default::default() }),
            settings: vec![
                setting("org.gnome.desktop.interface", "icon-theme", SettingValue::Text("Yaru".into())),
                setting("org.omarchy.theme", "gaps", SettingValue::Integer(10)),
                setting("org.omarchy.theme", "huge", SettingValue::Integer(1 << 40)),
                // The desktop's own setting wins over the record's font.
                setting("org.gnome.desktop.interface", "font-name", SettingValue::Text("Cantarell 10".into())),
            ],
            ..Default::default()
        };
        let o = overlay(&theme);
        assert_eq!(find(&o, APPEARANCE, "color-scheme"), Some(&Value::Unsigned(1)));
        assert_eq!(find(&o, APPEARANCE, "contrast"), Some(&Value::Unsigned(1)));
        assert_eq!(find(&o, APPEARANCE, "reduced-motion"), None, "off: the desktop's stands");
        assert_eq!(find(&o, APPEARANCE, "accent-color"), Some(&Value::Colour(0.2, 0.4, 1.0)));
        assert_eq!(find(&o, INTERFACE, "font-name"), Some(&Value::Text("Cantarell 10".into())));
        assert_eq!(find(&o, INTERFACE, "monospace-font-name"), Some(&Value::Text("JetBrains Mono".into())));
        assert_eq!(find(&o, INTERFACE, "text-scaling-factor"), Some(&Value::Number(1.25)));
        assert_eq!(find(&o, INTERFACE, "icon-theme"), Some(&Value::Text("Yaru".into())));
        assert_eq!(find(&o, "org.omarchy.theme", "gaps"), Some(&Value::Int32(10)));
        assert_eq!(find(&o, "org.omarchy.theme", "huge"), Some(&Value::Int64(1 << 40)));
        assert_eq!(o.iter().filter(|(n, k, _)| n == INTERFACE && k == "font-name").count(), 1);
    }

    #[test]
    fn changes_name_what_differs_and_what_went() {
        let dark = overlay(&Theme { color_scheme: ColorScheme::Dark as i32, high_contrast: true, ..Default::default() });
        let light = overlay(&Theme { color_scheme: ColorScheme::Light as i32, high_contrast: true, ..Default::default() });
        assert_eq!(changes(&dark, &light), [(APPEARANCE.into(), "color-scheme".into(), Some(Value::Unsigned(2)))]);
        assert_eq!(changes(&dark, &dark), []);
        let mut gone = changes(&dark, &[]);
        gone.sort_by(|a, b| a.1.cmp(&b.1));
        assert_eq!(gone, [(APPEARANCE.into(), "color-scheme".into(), None), (APPEARANCE.into(), "contrast".into(), None)]);
    }

    #[test]
    fn read_all_takes_namespaces_whole_or_by_prefix() {
        assert!(wanted(&[], "org.example"));
        let asked = ["org.gnome.*".to_string(), "org.freedesktop.appearance".to_string()];
        assert!(wanted(&asked, "org.gnome.desktop.interface"));
        assert!(wanted(&asked, APPEARANCE));
        assert!(!wanted(&asked, "org.freedesktop.appearance.more"));
        assert!(!wanted(&asked, "org.omarchy.theme"));
    }
}
