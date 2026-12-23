//! A minimal text-input-v3 server: where each app's text caret is (its
//! cursor rectangle), so viewers can draw predicted keystrokes there
//! (decision 21), and the text the viewer's device composed (decision 23:
//! a dead key's é, an input method's commits and preedit), sent to the
//! focused client as the input method's. (Ported from the spike.) Each
//! text input is made for a seat, and follows that seat's keyboard: the
//! bridge's own (0) or a seat of another person's (draft 29), numbered by
//! the bridge (`Bridge::seat_key`); carets are told for the bridge's own.
//!
//! Smithay has text-input-v3, but it only forwards the cursor rectangle to an
//! input-method popup and gives the compositor no way to read it (see
//! docs/upstream.md).

use smithay::{
    reexports::{
        wayland_protocols::wp::text_input::zv3::server::zwp_text_input_v3::{self, ZwpTextInputV3},
        wayland_server::{Resource, protocol::wl_surface::WlSurface},
    },
    utils::{Logical, Rectangle},
};

/// What a text-input commit changed for the focused surface.
pub enum CaretChange {
    /// The field as the client last said it: its caret, surrounding text
    /// and content type.
    Moved(Field),
    /// Text input was disabled (or the surface lost focus).
    Gone,
}

/// A client's text field, as text-input-v3 says it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Field {
    /// The caret, in surface-local logical pixels (None: not said yet).
    pub rect: Option<Rectangle<i32, Logical>>,
    /// The text around the caret, and the caret's and the selection's
    /// other end's byte offsets in it.
    pub surrounding: Option<(String, u32, u32)>,
    /// v3's content hint bits and purpose.
    pub hint: u32,
    pub purpose: u32,
}

/// v3's content hints that make a field sensitive (hidden text, sensitive
/// data) or multiline, and its purposes.
const HIDDEN_TEXT: u32 = 0x40;
const SENSITIVE_DATA: u32 = 0x80;
const MULTILINE: u32 = 0x200;
const PURPOSE_DIGITS: u32 = 2;
const PURPOSE_NUMBER: u32 = 3;
const PURPOSE_PHONE: u32 = 4;
const PURPOSE_URL: u32 = 5;
const PURPOSE_EMAIL: u32 = 6;
const PURPOSE_PASSWORD: u32 = 8;
const PURPOSE_PIN: u32 = 9;
const PURPOSE_TERMINAL: u32 = 13;

impl Field {
    /// Whether it holds what mustn't leave the app: a password, a PIN.
    pub fn sensitive(&self) -> bool {
        self.hint & (HIDDEN_TEXT | SENSITIVE_DATA) != 0 || matches!(self.purpose, PURPOSE_PASSWORD | PURPOSE_PIN)
    }

    /// As the protocol's text field (decision 23), its caret's rectangle
    /// moved by `origin` (the window's geometry in the surface): purpose,
    /// hints (1 sensitive, 2 no suggestions, 4 multiline) and up to
    /// MAX_SURROUNDING scalar values each side of the caret, with the
    /// selection's other end, unless it's sensitive.
    pub fn text_field(&self, origin: (i32, i32), revision: u64) -> pw_libap::TextField {
        use pw_proto::common::{Rect, TextCaret, TextPurpose};
        let max = pw_proto::records::MAX_SURROUNDING;
        let sensitive = self.sensitive();
        let purpose = match self.purpose {
            _ if sensitive => TextPurpose::Password,
            PURPOSE_TERMINAL => TextPurpose::Terminal,
            PURPOSE_EMAIL => TextPurpose::Email,
            PURPOSE_DIGITS | PURPOSE_NUMBER | PURPOSE_PHONE => TextPurpose::Number,
            PURPOSE_URL => TextPurpose::Url,
            _ => TextPurpose::Normal,
        };
        let hints = if sensitive { 1 | 2 } else { 0 } | if self.hint & MULTILINE != 0 { 4 } else { 0 };
        let (mut before, mut after, mut anchor) = (String::new(), String::new(), 0);
        if let Some((text, cursor, other)) = self.surrounding.as_ref().filter(|_| !sensitive) {
            let at = |b: u32| (0..=(b as usize).min(text.len())).rev().find(|&b| text.is_char_boundary(b)).unwrap_or(0);
            let (cursor, other) = (at(*cursor), at(*other));
            let skip = text[..cursor].chars().count().saturating_sub(max);
            before = text[..cursor].chars().skip(skip).collect();
            after = text[cursor..].chars().take(max).collect();
            let between = |a: usize, b: usize| text[a..b].chars().count() as i64;
            let reach = if other < cursor { -between(other, cursor) } else { between(cursor, other) };
            anchor = reach.clamp(-(before.chars().count() as i64), after.chars().count() as i64) as i32;
        }
        let caret = self.rect.map(|r| TextCaret {
            rect: Some(Rect {
                x: f64::from(r.loc.x - origin.0),
                y: f64::from(r.loc.y - origin.1),
                width: f64::from(r.size.w),
                height: f64::from(r.size.h),
            }),
            ..Default::default()
        });
        pw_libap::TextField { enabled: true, purpose: purpose as i32, hints, caret, before, after, selection_anchor: anchor, revision }
    }
}

#[derive(Default)]
struct Pending {
    enable: Option<bool>,
    rect: Option<Rectangle<i32, Logical>>,
    surrounding: Option<(String, u32, u32)>,
    content_type: Option<(u32, u32)>,
}

struct Instance {
    object: ZwpTextInputV3,
    /// The seat it was made for (`Bridge::seat_key`).
    seat: usize,
    pending: Pending,
    enabled: bool,
    /// Commits received; `done` echoes it, as the protocol asks.
    commits: u32,
    /// The field as the client last said it: the text around the caret,
    /// and the caret's and anchor's byte offsets in it (Bound: the
    /// protocol's 4,000 bytes, as wl_display's messages; replaced at each
    /// commit that sets it), the caret and the content type.
    field: Field,
}

pub struct TextInputs {
    /// Clients' text inputs (Bound: one per object clients make, as any
    /// Wayland object; gone with it).
    instances: Vec<Instance>,
    /// Each seat's keyboard focus, which its text inputs follow (Bound:
    /// the seats, set at construction; a seat past them has none).
    focus: Vec<Option<WlSurface>>,
}

impl TextInputs {
    /// For `seats` seats: the bridge's own (0) and others'.
    pub fn new(seats: usize) -> Self {
        TextInputs { instances: Vec::new(), focus: vec![None; seats] }
    }

    /// The bridge's own seat's focus (its caret's surface).
    pub fn focus(&self) -> Option<&WlSurface> {
        self.focus[0].as_ref()
    }

    pub fn add(&mut self, object: ZwpTextInputV3, seat: usize) {
        let focus = self.focus.get(seat).and_then(Option::as_ref);
        tracing::debug!(seat, focused = focus.is_some(), "text-input created");
        if let Some(focus) = focus
            && object.id().same_client_as(&focus.id())
        {
            object.enter(focus);
        }
        self.instances.push(Instance { object, seat, pending: Pending::default(), enabled: false, commits: 0, field: Field::default() });
    }

    pub fn remove(&mut self, object: &ZwpTextInputV3) {
        self.instances.retain(|i| i.object != *object);
    }

    /// Follows a seat's keyboard focus: leave the old surface's client,
    /// enter the new one's.
    pub fn set_focus(&mut self, seat: usize, focus: Option<&WlSurface>) {
        let Some(current) = self.focus.get(seat) else { return };
        if current.as_ref() == focus {
            return;
        }
        let old = current.clone();
        for instance in self.instances.iter_mut().filter(|i| i.seat == seat) {
            if let Some(old) = &old
                && instance.object.id().same_client_as(&old.id())
            {
                instance.object.leave(old);
                instance.enabled = false;
            }
            if let Some(new) = focus
                && instance.object.id().same_client_as(&new.id())
            {
                instance.object.enter(new);
            }
        }
        self.focus[seat] = focus.cloned();
    }

    /// Whether `surface`'s client has a seat's keyboard focus and text
    /// input enabled on it, so it takes text as an input method's.
    pub fn enabled_on(&self, seat: usize, surface: &WlSurface) -> bool {
        let focus = self.focus.get(seat).and_then(Option::as_ref);
        focus.is_some_and(|f| f.id().same_client_as(&surface.id())) && self.enabled(seat).next().is_some()
    }

    /// The text inputs a seat's focused client enabled.
    fn enabled(&self, seat: usize) -> impl Iterator<Item = &Instance> {
        let focus = self.focus.get(seat).and_then(Option::as_ref);
        self.instances.iter().filter(move |i| i.seat == seat && i.enabled && focus.is_some_and(|f| i.object.id().same_client_as(&f.id())))
    }

    /// Whether every client text input a seat's commit would reach knows
    /// its surrounding text, so a commit's deletions (in characters) can be
    /// told it in its bytes.
    pub fn knows_surrounding(&self, seat: usize) -> bool {
        let mut enabled = self.enabled(seat).peekable();
        enabled.peek().is_some() && enabled.all(|i| i.field.surrounding.is_some())
    }

    /// `text` committed at a seat's caret, replacing any preedit, as the
    /// input method's, `before` and `after` characters around the caret
    /// deleted first (each client's surrounding text gives their bytes; a
    /// client that sent none deletes nothing: see `knows_surrounding`).
    /// Whether a client took it.
    pub fn commit(&self, seat: usize, text: &str, before: u32, after: u32) -> bool {
        let mut sent = false;
        for i in self.enabled(seat) {
            i.object.preedit_string(None, 0, 0);
            if let Some((around, cursor, _)) = i.field.surrounding.as_ref().filter(|_| before > 0 || after > 0) {
                let at = (*cursor as usize).min(around.len());
                let at = (0..=at).rev().find(|&b| around.is_char_boundary(b)).unwrap_or(0);
                let bytes =
                    |chars: &mut dyn Iterator<Item = char>, n: u32| chars.take(n as usize).map(char::len_utf8).sum::<usize>() as u32;
                let (b, a) = (bytes(&mut around[..at].chars().rev(), before), bytes(&mut around[at..].chars(), after));
                i.object.delete_surrounding_text(b, a);
            }
            i.object.commit_string(Some(text.to_string()));
            i.object.done(i.commits);
            sent = true;
        }
        sent
    }

    /// Text being composed, shown at the caret with the cursor `cursor`
    /// scalar values into it (empty: none). Whether a client took it.
    pub fn preedit(&self, seat: usize, text: &str, cursor: u32) -> bool {
        // text-input-v3 counts bytes.
        let at = text.char_indices().nth(cursor as usize).map_or(text.len(), |(i, _)| i) as i32;
        let mut sent = false;
        for i in self.enabled(seat) {
            i.object.preedit_string((!text.is_empty()).then(|| text.to_string()), at, at);
            i.object.done(i.commits);
            sent = true;
        }
        sent
    }

    /// The focused surface, if text input on it just changed.
    pub fn request(&mut self, object: &ZwpTextInputV3, request: zwp_text_input_v3::Request) -> Option<(WlSurface, CaretChange)> {
        let instance = self.instances.iter_mut().find(|i| i.object == *object)?;
        tracing::debug!(?request, "text-input request");
        match request {
            zwp_text_input_v3::Request::Enable => instance.pending.enable = Some(true),
            zwp_text_input_v3::Request::Disable => instance.pending.enable = Some(false),
            zwp_text_input_v3::Request::SetSurroundingText { text, cursor, anchor } => {
                instance.pending.surrounding = Some((text, cursor.max(0) as u32, anchor.max(0) as u32));
            }
            zwp_text_input_v3::Request::SetContentType { hint, purpose } => {
                instance.pending.content_type = Some((hint.into(), purpose.into()));
            }
            zwp_text_input_v3::Request::SetCursorRectangle { x, y, width, height } => {
                instance.pending.rect = Some(Rectangle::new((x, y).into(), (width, height).into()));
            }
            zwp_text_input_v3::Request::Commit => {
                // Acknowledge every commit: some clients (Chromium) send their
                // cursor rectangle only once the compositor has.
                instance.commits = instance.commits.wrapping_add(1);
                instance.object.done(instance.commits);
                let pending = std::mem::take(&mut instance.pending);
                let was_enabled = instance.enabled;
                let before = instance.field.clone();
                if let Some(enable) = pending.enable {
                    instance.enabled = enable;
                    // Enabling starts afresh (v3: state is reset): the
                    // field is what this commit says.
                    instance.field = Field::default();
                }
                if pending.surrounding.is_some() {
                    instance.field.surrounding = pending.surrounding;
                }
                if let Some((hint, purpose)) = pending.content_type {
                    (instance.field.hint, instance.field.purpose) = (hint, purpose);
                }
                if pending.rect.is_some() {
                    instance.field.rect = pending.rect;
                }
                // Text fields are the bridge's own seat's (the driving
                // viewer's).
                if instance.seat != 0 {
                    return None;
                }
                let focus = self.focus[0].clone().filter(|f| object.id().same_client_as(&f.id()))?;
                let instance = self.instances.iter().find(|i| i.object == *object)?;
                let changed = instance.field != before || (instance.enabled && !was_enabled);
                return match instance.enabled {
                    true if changed && instance.field.rect.is_some() => Some((focus, CaretChange::Moved(instance.field.clone()))),
                    false if was_enabled => Some((focus, CaretChange::Gone)),
                    _ => None,
                };
            }
            // The change's cause: not needed.
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(text: &str, cursor: usize, anchor: usize, hint: u32, purpose: u32) -> Field {
        Field {
            rect: Some(Rectangle::new((5, 7).into(), (2, 16).into())),
            surrounding: Some((text.into(), cursor as u32, anchor as u32)),
            hint,
            purpose,
        }
    }

    #[test]
    fn a_fields_surrounding_text_is_split_at_its_caret_in_characters() {
        // "日本|語x", the selection back to before 本 (bytes: 6, 3).
        let f = field("日本語x", 6, 3, 0, 0).text_field((1, 2), 9);
        assert_eq!((f.before.as_str(), f.after.as_str(), f.selection_anchor, f.revision), ("日本", "語x", -1, 9));
        assert_eq!(f.caret.and_then(|c| c.rect).map(|r| (r.x, r.y)), Some((4.0, 5.0)));
        // A cursor inside a character: at its start.
        let f = field("日本", 4, 4, 0x200, 13).text_field((0, 0), 0);
        assert_eq!(
            (f.before.as_str(), f.after.as_str(), f.hints, f.purpose),
            ("日", "本", 4, pw_proto::common::TextPurpose::Terminal as i32)
        );
    }

    #[test]
    fn a_sensitive_field_sends_no_text() {
        for (hint, purpose) in [(0, PURPOSE_PASSWORD), (0, PURPOSE_PIN), (HIDDEN_TEXT, 0), (SENSITIVE_DATA, 0)] {
            let f = field("hunter2", 7, 7, hint, purpose).text_field((0, 0), 0);
            assert_eq!((f.before.as_str(), f.after.as_str(), f.hints & 3), ("", "", 3));
            assert_eq!(f.purpose, pw_proto::common::TextPurpose::Password as i32);
        }
    }

    #[test]
    fn surrounding_text_is_cut_to_the_protocols_limit_each_side() {
        let max = pw_proto::records::MAX_SURROUNDING;
        let text = "a".repeat(max + 5) + &"b".repeat(max + 5);
        let f = field(&text, max + 5, 0, 0, 0).text_field((0, 0), 0);
        assert_eq!((f.before.chars().count(), f.after.chars().count()), (max, max));
        assert!(f.after.starts_with('b') && f.before.ends_with('a'));
        // The anchor beyond what's sent: at what's sent's end.
        assert_eq!(f.selection_anchor, -(max as i32));
    }
}
