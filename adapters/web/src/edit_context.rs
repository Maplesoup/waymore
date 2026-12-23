//! What the page's EditContext holds (decision 23), pure: the focused
//! field's text around the caret, as the session mirrors it (none for a
//! sensitive field), and what the input method composes in it, in UTF-16
//! units as EditContext counts. Its updates become the protocol's edits:
//! text replaced around the caret a commit with the characters it deletes
//! before and after (a phone's autocorrect, a conversion redone), a
//! composition's text the preedit, and existing text taken into a
//! composition (reconverting a word) deleted from the app as it starts.

use pw_proto::common::TextEdit;

/// The most UTF-16 units the context holds: the protocol's surrounding
/// text each side at two units a character, and a composition.
pub const UNITS: usize = 4 * pw_proto::records::MAX_SURROUNDING + COMPOSED;
/// The most a composition holds (more than any input method's).
pub const COMPOSED: usize = 1024;

#[derive(Debug, Default)]
pub struct Context {
    /// The context's text (Bound: UNITS, cut at its end past it).
    text: Vec<u16>,
    /// Where the app's caret is in it.
    caret: usize,
    /// Composing, and its region once it has text.
    composing: bool,
    region: Option<(usize, usize)>,
    /// A field that came while composing, applied at its end.
    deferred: Option<(String, String)>,
}

/// What the browser's context is to be set to: its text and selection.
#[derive(Debug, PartialEq)]
pub struct Reset {
    pub text: String,
    pub selection: usize,
}

impl Context {
    /// The app's field as the session mirrors it (`before` and `after` the
    /// caret): the context's text from now, unless composing (then at its
    /// end). What to set the browser's to, if it changed.
    pub fn field(&mut self, before: &str, after: &str) -> Option<Reset> {
        if self.composing {
            self.deferred = Some((before.into(), after.into()));
            return None;
        }
        let mut text: Vec<u16> = before.encode_utf16().collect();
        let caret = text.len();
        text.extend(after.encode_utf16());
        text.truncate(UNITS);
        if text == self.text && caret == self.caret {
            return None;
        }
        (self.text, self.caret) = (text, caret.min(UNITS));
        Some(Reset { text: String::from_utf16_lossy(&self.text), selection: self.caret })
    }

    pub fn composition_start(&mut self) {
        (self.composing, self.region) = (true, None);
    }

    /// The input method replaced `start..end` (UTF-16 units) with `new`,
    /// its caret at `selection` after.
    pub fn update(&mut self, start: usize, end: usize, new: &str, selection: usize) -> Vec<TextEdit> {
        let len = self.text.len();
        let (start, end) = (start.min(len), end.min(len).max(start.min(len)));
        let new: Vec<u16> = new.encode_utf16().collect();
        let mut edits = Vec::new();
        if !self.composing {
            // Text replaced around the caret: what's between the range and
            // the caret goes too and comes back, so it's one edit there.
            let (from, to) = (start.min(self.caret), end.max(self.caret));
            let mut text = self.text[from..start].to_vec();
            text.extend(&new);
            text.extend(&self.text[end..to]);
            if !text.is_empty() || from < to {
                edits.push(TextEdit::Commit {
                    revision: 0,
                    text: String::from_utf16_lossy(&text),
                    delete_before: chars(&self.text[from..self.caret]),
                    delete_after: chars(&self.text[self.caret..to]),
                });
            }
            self.splice(start, end, &new);
            self.caret = selection.min(self.text.len());
            return edits;
        }
        // Composing: existing text the range takes in (outside the region)
        // is deleted from the app now, its composition shown as preedit.
        let (r0, r1) = self.region.unwrap_or((start, start));
        let (taken0, taken1) = (start.min(r0), end.max(r1));
        let existing = |a: usize, b: usize| (a < b).then_some((a, b));
        let outside = [existing(taken0, r0), existing(r1, taken1)];
        if outside.iter().any(Option::is_some) {
            // The app's text there, relative to its caret (outside the
            // region: the region isn't the app's).
            let before = outside.iter().flatten().map(|&(a, b)| chars(&self.text[a.min(self.caret)..b.min(self.caret)])).sum();
            let after = outside.iter().flatten().map(|&(a, b)| chars(&self.text[a.max(self.caret)..b.max(self.caret)])).sum();
            edits.push(TextEdit::Commit { revision: 0, text: String::new(), delete_before: before, delete_after: after });
        }
        // The app's caret is where its text was cut: the region's start.
        let mut composed = self.text[taken0..start].to_vec();
        composed.extend(&new);
        composed.extend(&self.text[end..taken1]);
        composed.truncate(COMPOSED);
        self.caret = if self.caret >= taken1 { self.caret - (taken1 - taken0) } else { self.caret.min(taken0) };
        self.splice(taken0, taken1, &composed);
        self.caret += if self.caret > taken0 { composed.len() } else { 0 };
        // Past the limit, both within what's kept.
        let kept = self.text.len();
        self.caret = self.caret.min(kept);
        self.region = Some((taken0.min(kept), (taken0 + composed.len()).min(kept)));
        let cursor = selection.clamp(taken0, taken0 + composed.len()) - taken0;
        edits.push(TextEdit::Preedit {
            revision: 0,
            text: String::from_utf16_lossy(&composed),
            cursor: chars(&composed[..cursor]),
            segments: Vec::new(),
        });
        edits
    }

    /// The composition ends: what it composed committed at the app's caret
    /// (none: the preedit cleared).
    pub fn composition_end(&mut self) -> (Vec<TextEdit>, Option<Reset>) {
        self.composing = false;
        let region = self.region.take();
        let composed = region.map(|(a, b)| self.text[a..b].to_vec()).unwrap_or_default();
        // The app's caret goes past what's committed, as the browser's does.
        if let Some((_, end)) = region.filter(|_| !composed.is_empty()) {
            self.caret = end;
        }
        let edit = match composed.is_empty() {
            true => TextEdit::Preedit { revision: 0, text: String::new(), cursor: 0, segments: Vec::new() },
            false => TextEdit::commit(0, String::from_utf16_lossy(&composed)),
        };
        let reset = self.deferred.take().and_then(|(before, after)| self.field(&before, &after));
        (vec![edit], reset)
    }

    fn splice(&mut self, start: usize, end: usize, new: &[u16]) {
        self.text.splice(start..end, new.iter().copied());
        self.text.truncate(UNITS);
    }
}

/// UTF-16 units as the protocol's characters (Unicode scalar values).
fn chars(units: &[u16]) -> u32 {
    char::decode_utf16(units.iter().copied()).count() as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(text: &str, before: u32, after: u32) -> TextEdit {
        TextEdit::Commit { revision: 0, text: text.into(), delete_before: before, delete_after: after }
    }

    fn preedit(text: &str, cursor: u32) -> TextEdit {
        TextEdit::Preedit { revision: 0, text: text.into(), cursor, segments: Vec::new() }
    }

    #[test]
    fn the_context_holds_the_fields_text_split_at_its_caret() {
        let mut c = Context::default();
        assert_eq!(c.field("日本", "語"), Some(Reset { text: "日本語".into(), selection: 2 }));
        // The same again: nothing to set.
        assert_eq!(c.field("日本", "語"), None);
        // An emoji is two units.
        assert_eq!(c.field("😀", ""), Some(Reset { text: "😀".into(), selection: 2 }));
    }

    #[test]
    fn text_replaced_around_the_caret_is_a_commit_with_its_deletions() {
        let mut c = Context::default();
        c.field("teh", "");
        // Autocorrect: "teh" for "the".
        assert_eq!(c.update(0, 3, "the", 3), [commit("the", 3, 0)]);
        // Inserted at the caret: a plain commit.
        assert_eq!(c.update(3, 3, " 😀", 6), [commit(" 😀", 0, 0)]);
        // A deletion after the caret (Delete, by the input method).
        c.field("ab", "cd");
        assert_eq!(c.update(2, 3, "", 2), [commit("", 0, 1)]);
        // A range away from the caret: what's between goes and comes back.
        c.field("ab", "cd");
        assert_eq!(c.update(3, 4, "X", 4), [commit("cX", 0, 2)]);
    }

    #[test]
    fn a_composition_is_preedit_then_its_commit() {
        let mut c = Context::default();
        c.field("a", "");
        c.composition_start();
        assert_eq!(c.update(1, 1, "に", 2), [preedit("に", 1)]);
        assert_eq!(c.update(2, 2, "ほ", 3), [preedit("にほ", 2)]);
        assert_eq!(c.update(1, 3, "日本", 3), [preedit("日本", 2)]);
        assert_eq!(c.composition_end(), (vec![commit("日本", 0, 0)], None));
        // The caret's past it: typing goes on at the end.
        assert_eq!(c.update(3, 3, "!", 4), [commit("!", 0, 0)]);
    }

    #[test]
    fn reconverting_a_word_deletes_it_from_the_app_as_its_composition_starts() {
        let mut c = Context::default();
        c.field("日本", "");
        c.composition_start();
        // The input method takes 本 back into a composition.
        assert_eq!(c.update(1, 2, "ほん", 3), [commit("", 1, 0), preedit("ほん", 2)]);
        assert_eq!(c.update(1, 3, "翻", 2), [preedit("翻", 1)]);
        // A field from the app meanwhile waits for the end.
        assert_eq!(c.field("日", ""), None);
        assert_eq!(c.composition_end(), (vec![commit("翻", 0, 0)], Some(Reset { text: "日".into(), selection: 1 })));
    }

    #[test]
    fn a_cancelled_composition_clears_the_preedit() {
        let mut c = Context::default();
        c.composition_start();
        assert_eq!(c.composition_end(), (vec![preedit("", 0)], None));
    }

    #[test]
    fn the_context_is_bounded() {
        let mut c = Context::default();
        let long = "a".repeat(UNITS + 10);
        c.field(&long, "");
        c.update(UNITS, UNITS, "b", UNITS + 1);
        assert!(c.text.len() <= UNITS);
        c.composition_start();
        c.update(0, 0, &"x".repeat(COMPOSED + 10), 0);
        assert!(c.text.len() <= UNITS && c.region.is_some_and(|(a, b)| b - a <= COMPOSED && b <= c.text.len()));
        assert!(c.caret <= c.text.len());
        // And it goes on working.
        c.update(0, 0, "y", 1);
        c.composition_end();
        c.update(0, 0, "z", 1);
    }
}
