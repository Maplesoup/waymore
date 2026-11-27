//! Predictive local echo, mosh-style: draw typed characters at the app's text
//! caret at once, instead of a round trip later, and let the real frame
//! replace them.
//!
//! Pure logic (no I/O, no clock): the UI feeds it keystrokes and caret
//! positions and asks what to draw. Predictions are only shown while they're
//! being confirmed: each caret update that reflects predicted keys is checked
//! against where the prediction said the caret would be. A miss (a password
//! prompt, `less`, vim's normal mode, key repeat) stops predictions until a
//! later keystroke is confirmed again.

use std::collections::VecDeque;

/// The caret's cell in the window, in physical pixels, and the last input the
/// app had applied when it was reported.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Caret {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub input_seq: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Edit {
    Insert(char),
    Backspace,
}

/// One cell to draw over the frame: a predicted character, or a predicted erase.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cell {
    pub x: i32,
    pub ch: Option<char>,
}

/// What to draw: cells on the caret's row, and where the cursor block goes.
#[derive(Clone, Debug, PartialEq)]
pub struct Overlay {
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub cells: Vec<Cell>,
    pub cursor_x: i32,
    /// Where the frame shows the cursor (the anchor caret).
    pub from_x: i32,
}

#[derive(Default)]
pub struct Predictor {
    /// The latest caret whose frame has been shown.
    anchor: Option<Caret>,
    /// Keystrokes the anchor doesn't reflect yet, by input seq.
    pending: VecDeque<(u64, Edit)>,
    /// An unpredictable key (Enter, arrows, shortcuts) was sent at this seq:
    /// nothing is predicted until the caret reflects it.
    barrier: u64,
    /// Recent predictions were confirmed: show new ones.
    trusted: bool,
    pub confirmed: u64,
    pub mispredicted: u64,
}

impl Predictor {
    /// A key press sent with input seq `seq`: a predictable edit, or None for
    /// anything whose effect can't be predicted.
    pub fn key(&mut self, seq: u64, edit: Option<Edit>) {
        match edit {
            Some(edit) => self.pending.push_back((seq, edit)),
            None => {
                self.pending.clear();
                self.barrier = seq;
            }
        }
    }

    /// A new caret, applied once the frame that shows it is on screen. None:
    /// the app has no active text input, so nothing can be predicted.
    pub fn caret(&mut self, caret: Option<Caret>) {
        let Some(caret) = caret else {
            self.anchor = None;
            self.pending.clear();
            return;
        };
        let mut applied = Vec::new();
        while let Some(&(seq, edit)) = self.pending.front()
            && seq <= caret.input_seq
        {
            applied.push(edit);
            self.pending.pop_front();
        }
        // Judge only keystrokes made from a known, post-barrier position.
        if let Some(anchor) = self.anchor
            && !applied.is_empty()
            && anchor.input_seq >= self.barrier
        {
            let expected = advance(anchor.x, anchor.w, &applied).0;
            if caret.y == anchor.y && (caret.x - expected).abs() <= 1 {
                self.trusted = true;
                self.confirmed += applied.len() as u64;
            } else {
                self.trusted = false;
                self.mispredicted += applied.len() as u64;
            }
        }
        self.anchor = Some(caret);
    }

    /// What to draw over the current frame, if anything. `width` clips
    /// predictions to the window (no guessing at line wraps).
    pub fn overlay(&self, width: i32) -> Option<Overlay> {
        let anchor = self.anchor?;
        if !self.trusted || self.pending.is_empty() || anchor.input_seq < self.barrier {
            return None;
        }
        let edits: Vec<Edit> = self.pending.iter().map(|&(_, e)| e).collect();
        let (cursor_x, cells) = advance(anchor.x, anchor.w, &edits);
        if cursor_x < 0 || cursor_x + anchor.w > width {
            return None;
        }
        Some(Overlay { y: anchor.y, w: anchor.w, h: anchor.h, cells, cursor_x, from_x: anchor.x })
    }
}

/// Applies edits from caret column `x`: the new caret x, and the cells drawn
/// on the way (a backspace erases a predicted character, or the cell before).
fn advance(mut x: i32, w: i32, edits: &[Edit]) -> (i32, Vec<Cell>) {
    let mut cells: Vec<Cell> = Vec::new();
    for edit in edits {
        match edit {
            Edit::Insert(ch) => {
                cells.retain(|c| c.x != x);
                cells.push(Cell { x, ch: Some(*ch) });
                x += w;
            }
            Edit::Backspace => {
                x -= w;
                cells.retain(|c| c.x != x);
                cells.push(Cell { x, ch: None });
            }
        }
    }
    (x, cells)
}

/// Predictive scrolling: on a wheel event, shift the shown frame at once by
/// the distance the app will scroll, until the real frame arrives. The
/// distance per wheel unit isn't guessed: it's learned from the scroll the
/// codec found in frames that reflect earlier wheel events. Like keystrokes,
/// predictions show only while they're being confirmed, so apps that
/// smooth-scroll over many frames, or a scroll that hits the end of the
/// content, switch them off.
#[derive(Default)]
pub struct ScrollPredictor {
    /// Wheel events not yet reflected in a frame: (input seq, units, + = down).
    pending: VecDeque<(u64, f64)>,
    /// Content pixels moved per wheel unit, from the last confirmed scroll.
    ratio: Option<f64>,
    trusted: bool,
    pub confirmed: u64,
    pub mispredicted: u64,
}

impl ScrollPredictor {
    pub fn wheel(&mut self, seq: u64, units: f64) {
        self.pending.push_back((seq, units));
    }

    /// A frame reflecting input up to `input_seq` was shown. `shift` is how
    /// far its content moved up from the previous frame (rows), if known
    /// (None for keyframes, or codecs that don't detect scrolling).
    pub fn frame(&mut self, input_seq: u64, shift: Option<i32>) {
        let mut applied = 0.0;
        while let Some(&(seq, units)) = self.pending.front()
            && seq <= input_seq
        {
            applied += units;
            self.pending.pop_front();
        }
        let Some(shift) = shift else { return };
        if applied == 0.0 {
            return;
        }
        let observed = shift as f64;
        if let Some(ratio) = self.ratio {
            let expected = applied * ratio;
            if observed != 0.0 && (observed - expected).abs() <= (0.2 * expected.abs()).max(2.0) {
                self.trusted = true;
                self.confirmed += 1;
            } else {
                self.trusted = false;
                self.mispredicted += 1;
            }
        }
        if observed != 0.0 {
            self.ratio = Some(observed / applied);
        }
    }

    /// Rows to shift the shown frame up (negative: down), if predicting.
    pub fn offset(&self) -> Option<i32> {
        let ratio = self.ratio.filter(|_| self.trusted && !self.pending.is_empty())?;
        let units: f64 = self.pending.iter().map(|&(_, u)| u).sum();
        Some((units * ratio).round() as i32).filter(|&o| o != 0)
    }
}

/// How a window's scrolling is predicted. Real apps will declare which they
/// support (see the plan); in the spike the viewer picks per app id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum ScrollMode {
    /// No scroll prediction.
    None,
    /// Shift the frame at once; fill uncovered rows from rows seen before
    /// (background where nothing was seen yet).
    Remember,
    /// The app draws beyond the window and the viewer scrolls that locally.
    /// No app in the spike can, so this behaves like Remember.
    Beyond,
}

/// Rows that scrolled off screen, by document row, so a predicted scroll back
/// over them shows real content instead of a gap. Only rows leaving the
/// screen are copied (a few per frame), placed using the scroll the codec
/// found. Anything that breaks the row arithmetic (a keyframe, a codec that
/// doesn't detect scrolling, a resize) forgets everything.
#[derive(Default)]
pub struct RowCache {
    /// Document row of the frame's top row.
    top: i64,
    width: usize,
    height: usize,
    rows: std::collections::BTreeMap<i64, Box<[u32]>>,
    /// Remembered rows that came back on screen and matched the app's real
    /// rows exactly, or didn't (how trustworthy the remembered content is).
    pub matched: u64,
    pub mismatched: u64,
}

impl RowCache {
    /// Rows kept above and below the screen, in screens.
    const SCREENS: i64 = 4;

    /// A new frame (`current`, BGRX, `width` × `height`) replaces `previous`;
    /// its content moved up `shift` rows from it, if known.
    pub fn frame(&mut self, previous: Option<&[u8]>, current: &[u8], width: usize, height: usize, shift: Option<i32>) {
        let (Some(previous), Some(shift)) = (previous, shift) else {
            self.reset(width, height);
            return;
        };
        if (width, height) != (self.width, self.height) || previous.len() != width * height * 4 {
            self.reset(width, height);
            return;
        }
        let shift = shift as i64;
        let h = height as i64;
        // Rows of the previous frame that are now off screen.
        let gone = if shift > 0 { 0..shift.min(h) } else { (h + shift).max(0)..h };
        for row in gone {
            let pixels = &previous[row as usize * width * 4..][..width * 4];
            let xrgb = pixels.chunks_exact(4).map(|p| u32::from_le_bytes([p[0], p[1], p[2], 0])).collect();
            self.rows.insert(self.top + row, xrgb);
        }
        self.top += shift;
        // Rows back on screen: check what we remembered against the real thing.
        for (&r, remembered) in self.rows.range(self.top..self.top + h) {
            let real = &current[(r - self.top) as usize * width * 4..][..width * 4];
            let same = real.chunks_exact(4).zip(remembered.iter()).all(|(p, &x)| u32::from_le_bytes([p[0], p[1], p[2], 0]) == x);
            if same { self.matched += 1 } else { self.mismatched += 1 }
        }
        // Rows back on screen come from the frame now; drop what's far away.
        let (top, keep) = (self.top, Self::SCREENS * h);
        self.rows.retain(|&r, _| (r < top || r >= top + h) && r >= top - keep && r < top + h + keep);
    }

    fn reset(&mut self, width: usize, height: usize) {
        let (matched, mismatched) = (self.matched, self.mismatched);
        *self = Self { width, height, matched, mismatched, ..Self::default() };
    }

    /// A remembered off-screen row, by its position relative to the screen's top.
    pub fn row(&self, screen_row: i64) -> Option<&[u32]> {
        self.rows.get(&(self.top + screen_row)).map(|r| &r[..])
    }

    /// Clamps a predicted scroll (rows, + = content moves up) to the
    /// remembered rows next to the screen, so a prediction only ever shows
    /// content that exists: no strip of background where new content will
    /// appear, and no scrolling past the start or end of the document (there's
    /// nothing remembered beyond it).
    pub fn clamp(&self, offset: i64) -> i64 {
        let h = self.height as i64;
        let run = |start: i64, step: i64, limit: i64| (0..limit).take_while(|i| self.rows.contains_key(&(start + i * step))).count() as i64;
        if offset > 0 {
            offset.min(run(self.top + h, 1, offset))
        } else {
            offset.max(-run(self.top - 1, -1, -offset))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caret(x: i32, input_seq: u64) -> Option<Caret> {
        Some(Caret { x, y: 100, w: 10, h: 20, input_seq })
    }

    #[test]
    fn predictions_show_only_after_one_is_confirmed() {
        let mut p = Predictor::default();
        p.caret(caret(20, 1));
        p.key(2, Some(Edit::Insert('a')));
        assert_eq!(p.overlay(1000), None, "untrusted at first");
        p.caret(caret(30, 2)); // the app moved the caret one cell: confirmed
        assert_eq!(p.confirmed, 1);
        p.key(3, Some(Edit::Insert('b')));
        p.key(4, Some(Edit::Insert('c')));
        let o = p.overlay(1000).unwrap();
        assert_eq!(o.cells, vec![Cell { x: 30, ch: Some('b') }, Cell { x: 40, ch: Some('c') }]);
        assert_eq!(o.cursor_x, 50);
        // The frame reflecting 'b' arrives: only 'c' is still predicted.
        p.caret(caret(40, 3));
        assert_eq!(p.overlay(1000).unwrap().cells, vec![Cell { x: 40, ch: Some('c') }]);
    }

    #[test]
    fn a_miss_stops_predictions_until_confirmed_again() {
        let mut p = Predictor::default();
        p.caret(caret(20, 1));
        p.key(2, Some(Edit::Insert('a')));
        p.caret(caret(30, 2));
        // In `less`, 'j' scrolls instead of echoing: the caret doesn't move.
        p.key(3, Some(Edit::Insert('j')));
        p.caret(caret(30, 3));
        assert_eq!(p.mispredicted, 1);
        p.key(4, Some(Edit::Insert('k')));
        assert_eq!(p.overlay(1000), None);
    }

    #[test]
    fn backspace_erases_predictions_then_cells_before_the_caret() {
        let (x, cells) = advance(20, 10, &[Edit::Insert('a'), Edit::Backspace, Edit::Backspace]);
        assert_eq!(x, 10);
        assert_eq!(cells, vec![Cell { x: 20, ch: None }, Cell { x: 10, ch: None }]);
    }

    #[test]
    fn unpredictable_keys_suspend_predictions_until_reflected() {
        let mut p = Predictor::default();
        p.caret(caret(20, 1));
        p.key(2, Some(Edit::Insert('a')));
        p.caret(caret(30, 2));
        p.key(3, None); // Enter
        p.key(4, Some(Edit::Insert('b')));
        assert_eq!(p.overlay(1000), None, "caret predates the Enter");
        // The caret after Enter is on a new row; predictions resume from there.
        p.caret(Some(Caret { x: 0, y: 120, w: 10, h: 20, input_seq: 3 }));
        assert_eq!(p.overlay(1000).unwrap().cells, vec![Cell { x: 0, ch: Some('b') }]);
    }

    #[test]
    fn no_guessing_past_the_window_edge() {
        let mut p = Predictor::default();
        p.caret(caret(20, 1));
        p.key(2, Some(Edit::Insert('a')));
        p.caret(caret(30, 2));
        p.key(3, Some(Edit::Insert('b')));
        assert!(p.overlay(45).is_none());
    }

    #[test]
    fn scrolling_learns_its_distance_then_predicts() {
        let mut p = ScrollPredictor::default();
        p.wheel(1, 15.0);
        assert_eq!(p.offset(), None, "nothing learned yet");
        p.frame(1, Some(66)); // three 22 px lines per notch
        p.wheel(2, 15.0);
        assert_eq!(p.offset(), None, "learned, but not confirmed yet");
        p.frame(2, Some(66));
        assert_eq!(p.confirmed, 1);
        p.wheel(3, 15.0);
        p.wheel(4, -30.0);
        assert_eq!(p.offset(), Some(-66));
        p.frame(4, Some(-66));
        assert_eq!(p.offset(), None, "all reflected");
    }

    #[test]
    fn scrolling_stops_predicting_at_the_end_of_the_content() {
        let mut p = ScrollPredictor::default();
        for seq in 1..=3 {
            p.wheel(seq, 15.0);
            p.frame(seq, Some(66));
        }
        p.wheel(4, 15.0);
        p.frame(4, Some(0)); // hit the bottom: nothing moved
        assert_eq!(p.mispredicted, 1);
        p.wheel(5, 15.0);
        assert_eq!(p.offset(), None);
    }

    #[test]
    fn rows_scrolled_off_screen_are_remembered() {
        // BGRX rows whose pixels all hold their row number in blue.
        let frame = |first: u8| -> Vec<u8> { (first..first + 4).flat_map(|r| [r, 0, 0, 0, r, 0, 0, 0]).collect() };
        let mut c = RowCache::default();
        c.frame(None, &frame(0), 2, 4, None);
        // Scroll down two rows: rows 0 and 1 leave the top.
        c.frame(Some(&frame(0)), &frame(2), 2, 4, Some(2));
        assert_eq!(c.row(-2), Some(&[0, 0][..]));
        assert_eq!(c.row(-1), Some(&[1, 1][..]));
        assert_eq!(c.row(0), None, "on screen: the frame has it");
        // Back up one row: row 1 is on screen again, row 5 left the bottom.
        c.frame(Some(&frame(2)), &frame(1), 2, 4, Some(-1));
        assert_eq!((c.matched, c.mismatched), (1, 0), "row 1 came back as remembered");
        assert_eq!(c.row(-1), Some(&[0, 0][..]));
        assert_eq!(c.row(4), Some(&[5, 5][..]));
        // A keyframe forgets everything.
        c.frame(Some(&frame(1)), &frame(1), 2, 4, None);
        assert_eq!(c.row(-1), None);
    }

    #[test]
    fn predictions_only_reach_remembered_rows() {
        let frame = |first: u8| -> Vec<u8> { (first..first + 4).flat_map(|r| [r, 0, 0, 0, r, 0, 0, 0]).collect() };
        let mut c = RowCache::default();
        c.frame(None, &frame(0), 2, 4, None);
        // At the top of the document: nothing above, nothing below seen yet.
        assert_eq!((c.clamp(-3), c.clamp(3)), (0, 0));
        // Scroll down 3: rows 0-2 remembered above.
        c.frame(Some(&frame(0)), &frame(3), 2, 4, Some(3));
        assert_eq!((c.clamp(-5), c.clamp(2)), (-3, 0));
        // Back up 2: rows 5-6 left the bottom, so 2 rows below are known.
        c.frame(Some(&frame(3)), &frame(1), 2, 4, Some(-2));
        assert_eq!((c.clamp(-5), c.clamp(5)), (-1, 2));
    }
}
