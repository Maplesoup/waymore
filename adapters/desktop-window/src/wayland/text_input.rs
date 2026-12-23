//! The desktop's input method for the session's windows (decision 23),
//! through text-input-v3: enabled on the window with the keys, as winit
//! enables it everywhere, and told the focused field the session mirrors
//! (its caret, purpose, and surrounding text unless it's sensitive), so
//! fcitx5's or IBus's candidates show by the caret and its edits can reach
//! around it. Its preedit goes as the protocol's preedit, its commits and
//! deletions (in bytes of what it was told) as commits, counted in
//! characters as the protocol counts.

use pw_proto::common::{TextEdit, TextField, TextPurpose};
use smithay_client_toolkit::reexports::protocols::wp::text_input::zv3::client::zwp_text_input_v3::{
    ChangeCause, ContentHint, ContentPurpose, ZwpTextInputV3,
};

/// v3's limit on surrounding text, in bytes.
const SURROUNDING_BYTES: usize = 4000;

/// What the input method was told around the caret, as sent.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Told {
    pub before: String,
    pub after: String,
}

/// An input method's edit, gathered until its `done`.
#[derive(Default)]
pub struct Pending {
    pub preedit: Option<(String, i32)>,
    pub commit: Option<String>,
    pub delete: (u32, u32),
}

/// The desktop's text input for the seat.
pub struct TextInput {
    pub object: ZwpTextInputV3,
    /// The window it's entered (the one with the keys), if any.
    pub entered: Option<pw_proto::vp::WindowId>,
    /// What it was told around the caret, for its deletions' bytes.
    pub told: Told,
    pub pending: Pending,
    /// Whether a preedit is shown, so an edit without one clears it.
    pub composing: bool,
}

impl TextInput {
    pub fn new(object: ZwpTextInputV3) -> Self {
        TextInput { object, entered: None, told: Told::default(), pending: Pending::default(), composing: false }
    }

    /// Enabled (again), and told `field`: v3 asks for the whole state at
    /// each enable. Surrounding text goes with it even before the app has
    /// a field (empty), since compositors (wlroots) take the features the
    /// enabling commit uses as all the text input will use.
    pub fn enable(&mut self, field: Option<&TextField>) {
        self.object.enable();
        self.tell_with(field, true);
    }

    /// Told the field as it now is (None: the app has none focused).
    pub fn tell(&mut self, field: Option<&TextField>) {
        self.tell_with(field, false);
    }

    fn tell_with(&mut self, field: Option<&TextField>, enabling: bool) {
        let field = field.filter(|f| f.enabled);
        let (hint, purpose) = content_type(field);
        self.object.set_content_type(hint, purpose);
        let (text, cursor, anchor, told) = surrounding(field);
        tracing::debug!(field = field.is_some(), before = told.before.len(), after = told.after.len(), "the desktop's input method told");
        self.told = told;
        let sensitive = field.is_some_and(|f| f.hints & 1 != 0);
        if !sensitive && (field.is_some() || enabling) {
            self.object.set_surrounding_text(text, cursor, anchor);
            self.object.set_text_change_cause(ChangeCause::Other);
        }
        if let Some(r) = field.and_then(|f| f.caret.as_ref()?.rect) {
            let i = |v: f64| v.round() as i32;
            self.object.set_cursor_rectangle(i(r.x), i(r.y), i(r.width).max(1), i(r.height).max(1));
        }
        self.object.commit();
    }

    /// The input method's edit is complete: what it means for the app.
    pub fn done(&mut self) -> Vec<TextEdit> {
        let pending = std::mem::take(&mut self.pending);
        let mut edits = Vec::new();
        let (before, after) = deletion(&self.told, pending.delete.0, pending.delete.1);
        if pending.commit.is_some() || before > 0 || after > 0 {
            let mut commit = TextEdit::commit(0, pending.commit.unwrap_or_default());
            if let TextEdit::Commit { delete_before, delete_after, .. } = &mut commit {
                (*delete_before, *delete_after) = (before, after);
            }
            edits.push(commit);
        }
        match pending.preedit {
            Some((text, at)) => {
                self.composing = true;
                // v3's cursor is a byte offset (-1: hidden); the protocol's counts characters.
                let at = usize::try_from(at).map_or(text.chars().count(), |at| {
                    let at = (0..=at.min(text.len())).rev().find(|&b| text.is_char_boundary(b)).unwrap_or(0);
                    text[..at].chars().count()
                });
                edits.push(TextEdit::Preedit { revision: 0, text, cursor: at as u32, segments: Vec::new() });
            }
            None if self.composing => {
                self.composing = false;
                edits.push(TextEdit::Preedit { revision: 0, text: String::new(), cursor: 0, segments: Vec::new() });
            }
            None => {}
        }
        edits
    }
}

/// The field's purpose and hints as v3's content type.
fn content_type(field: Option<&TextField>) -> (ContentHint, ContentPurpose) {
    let Some(f) = field else { return (ContentHint::None, ContentPurpose::Normal) };
    let mut hint = ContentHint::None;
    if f.hints & 1 != 0 {
        hint |= ContentHint::SensitiveData | ContentHint::HiddenText;
    }
    if f.hints & 4 != 0 {
        hint |= ContentHint::Multiline;
    }
    if f.hints & 3 == 0 {
        hint |= ContentHint::Completion | ContentHint::Spellcheck;
    }
    let purpose = match TextPurpose::try_from(f.purpose).unwrap_or_default() {
        TextPurpose::Terminal => ContentPurpose::Terminal,
        TextPurpose::Password => ContentPurpose::Password,
        TextPurpose::Email => ContentPurpose::Email,
        TextPurpose::Number => ContentPurpose::Number,
        TextPurpose::Url => ContentPurpose::Url,
        TextPurpose::Normal => ContentPurpose::Normal,
    };
    (hint, purpose)
}

/// The text around the caret as v3 takes it (within its 4,000 bytes, the
/// caret's side kept nearest), the cursor's and anchor's byte offsets, and
/// what was told.
pub fn surrounding(field: Option<&TextField>) -> (String, i32, i32, Told) {
    let Some(f) = field.filter(|f| f.hints & 1 == 0) else { return (String::new(), 0, 0, Told::default()) };
    // Half the bytes each side, what one side leaves to the other.
    let fit = |chars: &mut dyn Iterator<Item = char>, budget: usize| {
        let mut used = 0;
        chars
            .take_while(|c| {
                used += c.len_utf8();
                used <= budget
            })
            .collect::<String>()
    };
    let half = SURROUNDING_BYTES / 2;
    let after_len = f.after.len().min(half);
    let before: String = fit(&mut f.before.chars().rev(), SURROUNDING_BYTES - after_len).chars().rev().collect();
    let after = fit(&mut f.after.chars(), SURROUNDING_BYTES - before.len());
    let cursor = before.len();
    // The anchor, characters from the caret, in what was kept.
    let anchor = match f.selection_anchor {
        n if n < 0 => {
            let back = before.chars().rev().take(n.unsigned_abs() as usize).map(char::len_utf8).sum::<usize>();
            cursor - back
        }
        n => cursor + after.chars().take(n as usize).map(char::len_utf8).sum::<usize>(),
    };
    let text = format!("{before}{after}");
    (text, cursor as i32, anchor as i32, Told { before, after })
}

/// An input method's deletion, bytes around the caret of what it was told,
/// as characters (bytes past what it was told count a character each).
pub fn deletion(told: &Told, before: u32, after: u32) -> (u32, u32) {
    let chars = |chars: &mut dyn Iterator<Item = char>, bytes: u32| {
        let (mut used, mut n) = (0usize, 0u32);
        for c in chars {
            if used >= bytes as usize {
                break;
            }
            used += c.len_utf8();
            n += 1;
        }
        n + (bytes as usize).saturating_sub(used) as u32
    };
    (chars(&mut told.before.chars().rev(), before), chars(&mut told.after.chars(), after))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(before: &str, after: &str, anchor: i32, hints: u32) -> TextField {
        TextField { enabled: true, before: before.into(), after: after.into(), selection_anchor: anchor, hints, ..Default::default() }
    }

    #[test]
    fn the_input_method_is_told_the_text_around_the_caret_in_bytes() {
        let (text, cursor, anchor, told) = surrounding(Some(&field("日本", "語", -1, 0)));
        assert_eq!((text.as_str(), cursor, anchor), ("日本語", 6, 3));
        assert_eq!(told, Told { before: "日本".into(), after: "語".into() });
        // A sensitive field: nothing.
        assert_eq!(surrounding(Some(&field("hunter", "2", 0, 1))).0, "");
    }

    #[test]
    fn surrounding_text_fits_v3s_limit_keeping_whats_nearest_the_caret() {
        let f = field(&"あ".repeat(1024), &"い".repeat(1024), 0, 0);
        let (text, cursor, _, told) = surrounding(Some(&f));
        assert!(text.len() <= SURROUNDING_BYTES, "{}", text.len());
        assert_eq!(&text[..cursor as usize], told.before);
        assert!(told.before.chars().all(|c| c == 'あ') && told.after.chars().all(|c| c == 'い'));
        // Short text after: the rest goes to what's before.
        let f = field(&"a".repeat(1024 * 4), "b", 0, 0);
        assert_eq!(surrounding(Some(&f)).3.before.len(), SURROUNDING_BYTES - 1);
    }

    #[test]
    fn deletions_in_bytes_are_characters() {
        let told = Told { before: "日本".into(), after: "語x".into() };
        assert_eq!(deletion(&told, 3, 4), (1, 2));
        assert_eq!(deletion(&told, 6, 0), (2, 0));
        // Past what it was told: a character a byte.
        assert_eq!(deletion(&Told::default(), 2, 0), (2, 0));
    }
}
