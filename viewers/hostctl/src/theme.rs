//! `hostctl theme`: the session's theme as `key=value` lines, and edits to
//! it in the same words, so a desktop's theme switcher (a shell script)
//! can set it in one command and read it back:
//!
//!     hostctl theme set color-scheme=dark accent=#7aa2f7 interface-font='Inter 11' \
//!         org.gnome.desktop.interface.icon-theme=Yaru-blue org.omarchy.theme.gaps=10
//!
//! The record's own fields have plain names (`color-scheme`, `accent`...).
//! A name with dots is a desktop's own setting: the namespace, a dot, the
//! key. Its value is a flag (`true`, `false`), an integer, a number, or
//! text (`text:` first makes it text whatever it looks like).

use anyhow::{Context, Result, bail};
use pw_proto::common::{ColorScheme, Font, Setting, SettingValue, Theme, ThemeColors};

/// The colour roles, as named here, and their fields.
const COLOURS: [&str; 12] =
    ["background", "surface", "foreground", "muted", "accent", "border", "selection", "link", "success", "warning", "error", "cursor"];

fn colour_mut<'a>(c: &'a mut ThemeColors, name: &str) -> Option<&'a mut u32> {
    Some(match name {
        "background" => &mut c.background,
        "surface" => &mut c.surface,
        "foreground" => &mut c.foreground,
        "muted" => &mut c.muted,
        "accent" => &mut c.accent,
        "border" => &mut c.border,
        "selection" => &mut c.selection,
        "link" => &mut c.link,
        "success" => &mut c.success,
        "warning" => &mut c.warning,
        "error" => &mut c.error,
        "cursor" => &mut c.cursor,
        _ => return None,
    })
}

fn colour(c: &ThemeColors, name: &str) -> u32 {
    let mut c = c.clone();
    colour_mut(&mut c, name).map_or(0, |v| *v)
}

/// `#rrggbb`, `rrggbb`, or with alpha (`rrggbbaa`), as 0xRRGGBBAA.
fn parse_colour(s: &str) -> Result<u32> {
    let hex = s.strip_prefix('#').unwrap_or(s);
    let value = u32::from_str_radix(hex, 16).with_context(|| format!("{s:?} isn't a colour (#rrggbb or #rrggbbaa)"))?;
    match hex.len() {
        6 => Ok(value << 8 | 0xff),
        8 => Ok(value),
        _ => bail!("{s:?} isn't a colour (#rrggbb or #rrggbbaa)"),
    }
}

fn parse_flag(s: &str) -> Result<bool> {
    match s {
        "true" | "yes" | "on" | "1" => Ok(true),
        "false" | "no" | "off" | "0" => Ok(false),
        _ => bail!("{s:?} isn't true or false"),
    }
}

/// "Inter 11" (the size last, optional), or empty for none.
fn parse_font(s: &str) -> Option<Font> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (family, size) = match s.rsplit_once(' ') {
        Some((family, size)) if size.parse::<f64>().is_ok_and(|v| v.is_finite() && v > 0.0) => (family.trim(), size.parse().unwrap()),
        _ => (s, 0.0),
    };
    Some(Font { family: family.into(), size, ..Default::default() })
}

fn font_text(f: &Font) -> String {
    if f.size > 0.0 { format!("{} {}", f.family, f.size) } else { f.family.clone() }
}

/// A setting's value from its words: a flag, an integer, a number, else text.
fn parse_value(s: &str) -> SettingValue {
    if let Some(text) = s.strip_prefix("text:") {
        return SettingValue::Text(text.into());
    }
    if let Ok(b) = s.parse::<bool>() {
        return SettingValue::Flag(b);
    }
    if let Ok(i) = s.parse::<i64>() {
        return SettingValue::Integer(i);
    }
    match s.parse::<f64>() {
        Ok(n) if n.is_finite() => SettingValue::Number(n),
        _ => SettingValue::Text(s.into()),
    }
}

fn value_text(v: &SettingValue) -> String {
    match v {
        SettingValue::Flag(b) => b.to_string(),
        SettingValue::Integer(i) => i.to_string(),
        SettingValue::Number(n) => format!("{n:?}"),
        // Text that would read back as something else says it's text.
        SettingValue::Text(t) if !matches!(parse_value(t), SettingValue::Text(_)) || t.starts_with("text:") => format!("text:{t}"),
        SettingValue::Text(t) => t.clone(),
    }
}

/// A desktop's setting's name: the namespace and the key (after the last dot).
fn setting_name(name: &str) -> Option<(&str, &str)> {
    name.rsplit_once('.').filter(|(ns, key)| !ns.is_empty() && !key.is_empty())
}

/// Sets `name` to `value` in `theme` (`None`: back to unset, a setting gone).
pub fn edit(theme: &mut Theme, name: &str, value: Option<&str>) -> Result<()> {
    fn colours(theme: &mut Theme) -> &mut ThemeColors {
        theme.colors.get_or_insert_with(Default::default)
    }
    match (name, value) {
        ("color-scheme", v) => {
            let scheme = match v.unwrap_or("default") {
                "dark" => ColorScheme::Dark,
                "light" => ColorScheme::Light,
                "default" | "no-preference" => ColorScheme::NoPreference,
                other => bail!("{other:?} isn't a colour scheme (dark, light or default)"),
            };
            theme.set_color_scheme(scheme);
        }
        ("high-contrast", v) => theme.high_contrast = v.map(parse_flag).transpose()?.unwrap_or(false),
        ("reduce-motion", v) => theme.reduce_motion = v.map(parse_flag).transpose()?.unwrap_or(false),
        ("follow-device", v) => theme.follow_device = v.map(parse_flag).transpose()?.unwrap_or(false),
        ("text-scale", v) => {
            theme.text_scale = v.map(|s| s.parse::<f64>().with_context(|| format!("{s:?} isn't a number"))).transpose()?.unwrap_or(0.0);
            if !(theme.text_scale.is_finite() && theme.text_scale >= 0.0) {
                bail!("text-scale is a positive number (1 is normal)");
            }
        }
        ("interface-font", v) => theme.interface_font = v.and_then(parse_font),
        ("document-font", v) => theme.document_font = v.and_then(parse_font),
        ("monospace-font", v) => theme.monospace_font = v.and_then(parse_font),
        ("terminal", v) => {
            colours(theme).terminal = match v {
                None | Some("") => Vec::new(),
                Some(list) => list.split(',').map(|c| parse_colour(c.trim())).collect::<Result<_>>()?,
            };
            if colours(theme).terminal.len() > 16 {
                bail!("at most 16 terminal colours");
            }
        }
        (role, v) if COLOURS.contains(&role) => {
            let value = v.map(parse_colour).transpose()?.unwrap_or(0);
            *colour_mut(colours(theme), role).expect("a colour role") = value;
        }
        (name, v) => {
            let Some((namespace, key)) = setting_name(name) else {
                bail!("{name:?} is neither a field of the theme nor a setting (namespace.key)");
            };
            theme.settings.retain(|s| !(s.namespace == namespace && s.key == key));
            if let Some(v) = v {
                theme.settings.push(Setting { namespace: namespace.into(), key: key.into(), value: Some(parse_value(v)) });
            }
        }
    }
    Ok(())
}

/// Applies `key=value` edits in order.
pub fn apply(theme: &mut Theme, edits: &[String]) -> Result<()> {
    for e in edits {
        let Some((name, value)) = e.split_once('=') else { bail!("{e:?} isn't key=value") };
        edit(theme, name.trim(), Some(value))?;
    }
    Ok(())
}

/// The theme as `key=value` lines, what's set only, settings last: what
/// `hostctl theme set` takes back.
pub fn lines(theme: &Theme) -> Vec<String> {
    let mut out = Vec::new();
    match theme.color_scheme() {
        ColorScheme::Dark => out.push("color-scheme=dark".to_string()),
        ColorScheme::Light => out.push("color-scheme=light".to_string()),
        ColorScheme::NoPreference => {}
    }
    for (name, on) in
        [("high-contrast", theme.high_contrast), ("reduce-motion", theme.reduce_motion), ("follow-device", theme.follow_device)]
    {
        if on {
            out.push(format!("{name}=true"));
        }
    }
    if theme.text_scale > 0.0 {
        out.push(format!("text-scale={}", theme.text_scale));
    }
    if let Some(c) = &theme.colors {
        for role in COLOURS {
            let v = colour(c, role);
            if v != 0 {
                out.push(format!("{role}=#{v:08x}"));
            }
        }
        if !c.terminal.is_empty() {
            out.push(format!("terminal={}", c.terminal.iter().map(|v| format!("#{v:08x}")).collect::<Vec<_>>().join(",")));
        }
    }
    for (name, font) in
        [("interface-font", &theme.interface_font), ("document-font", &theme.document_font), ("monospace-font", &theme.monospace_font)]
    {
        if let Some(f) = font {
            out.push(format!("{name}={}", font_text(f)));
        }
    }
    for s in &theme.settings {
        if let Some(v) = &s.value {
            out.push(format!("{}.{}={}", s.namespace, s.key, value_text(v)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edited(edits: &[&str]) -> Theme {
        let mut t = Theme::default();
        apply(&mut t, &edits.iter().map(|e| e.to_string()).collect::<Vec<_>>()).unwrap();
        t
    }

    #[test]
    fn edits_set_the_fields_and_settings_they_name() {
        let t = edited(&[
            "color-scheme=dark",
            "accent=#7aa2f7",
            "selection=33467cc0",
            "interface-font=Noto Sans 11",
            "monospace-font=JetBrainsMono Nerd Font",
            "text-scale=1.25",
            "org.gnome.desktop.interface.icon-theme=Yaru-blue",
            "org.omarchy.theme.gaps=10",
            "org.omarchy.theme.blur=true",
            "org.omarchy.theme.radius=8.5",
            "org.omarchy.theme.name=text:10",
        ]);
        assert_eq!(t.color_scheme(), ColorScheme::Dark);
        let c = t.colors.as_ref().unwrap();
        assert_eq!((c.accent, c.selection), (0x7aa2f7ff, 0x33467cc0));
        assert_eq!(t.interface_font.as_ref().map(|f| (f.family.as_str(), f.size)), Some(("Noto Sans", 11.0)));
        assert_eq!(t.monospace_font.as_ref().map(|f| (f.family.as_str(), f.size)), Some(("JetBrainsMono Nerd Font", 0.0)));
        let values: Vec<_> = t.settings.iter().map(|s| (s.namespace.as_str(), s.key.as_str(), s.value.clone().unwrap())).collect();
        assert_eq!(
            values,
            [
                ("org.gnome.desktop.interface", "icon-theme", SettingValue::Text("Yaru-blue".into())),
                ("org.omarchy.theme", "gaps", SettingValue::Integer(10)),
                ("org.omarchy.theme", "blur", SettingValue::Flag(true)),
                ("org.omarchy.theme", "radius", SettingValue::Number(8.5)),
                ("org.omarchy.theme", "name", SettingValue::Text("10".into())),
            ]
        );
        pw_proto::records::check_theme(&t).expect("a theme the protocol takes");
    }

    #[test]
    fn what_it_prints_reads_back_the_same() {
        let t = edited(&[
            "color-scheme=light",
            "high-contrast=true",
            "foreground=#c0caf5",
            "terminal=#000000,#ff0000",
            "document-font=Inter 12",
            "org.example.a=text:true",
            "org.example.b=-3",
            "org.example.c=hello world",
        ]);
        let printed = lines(&t);
        assert!(printed.contains(&"org.example.a=text:true".to_string()), "{printed:?}");
        let mut again = Theme::default();
        apply(&mut again, &printed).unwrap();
        assert_eq!(again, t);
    }

    #[test]
    fn unsetting_clears_a_field_or_drops_a_setting() {
        let mut t = edited(&["color-scheme=dark", "accent=#123456", "org.omarchy.theme.gaps=10", "org.omarchy.theme.blur=true"]);
        edit(&mut t, "color-scheme", None).unwrap();
        edit(&mut t, "accent", None).unwrap();
        edit(&mut t, "org.omarchy.theme.gaps", None).unwrap();
        assert_eq!(t.color_scheme(), ColorScheme::NoPreference);
        assert_eq!(t.colors.unwrap().accent, 0);
        assert_eq!(t.settings.len(), 1);
        // Setting one again replaces it in place of adding a second.
        let mut t = edited(&["org.omarchy.theme.gaps=10", "org.omarchy.theme.gaps=4"]);
        assert_eq!(t.settings.pop().and_then(|s| s.value), Some(SettingValue::Integer(4)));
        assert!(t.settings.is_empty());
    }

    #[test]
    fn nonsense_is_refused_with_its_name() {
        let mut t = Theme::default();
        for bad in ["color-scheme=purple", "accent=#12345", "accent=blue", "text-scale=-1", "high-contrast=maybe", "gaps=10", "noequals"] {
            assert!(apply(&mut t, &[bad.to_string()]).is_err(), "{bad} accepted");
        }
        let seventeen = vec!["#000000"; 17].join(",");
        assert!(apply(&mut t, &[format!("terminal={seventeen}")]).is_err());
    }
}
