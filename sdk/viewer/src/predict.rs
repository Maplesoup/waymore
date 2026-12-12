//! Predictive local echo and scrolling (decisions 21 and 22), mosh-style:
//! draw typed characters at the app's text caret at once instead of a round
//! trip later, and shift a scrolled picture at once, filling the rows it
//! uncovers from rows already shown; the real frame replaces both.
//!
//! Predictions show only while they're being confirmed: each caret the app
//! reports, once the frame showing it is on screen, is checked against where
//! the prediction put it, and each scroll against the scroll the codec found.
//! A miss (a password field, a pager, vim's normal mode, an app that
//! smooth-scrolls) stops predictions until one is confirmed again.
//!
//! Pure: the viewer core feeds it input, carets and frames; text is measured
//! through [`TextMeasure`], a port the platform implements with the app's
//! font.

use std::collections::{BTreeMap, VecDeque};

use pw_proto::{
    common::{InputEvent, Modifiers, TextEdit},
    vp::{RowRun, Zone},
};

/// Measures text in the app's font (a port: the platform implements it).
pub trait TextMeasure: Send {
    /// How far `ch` advances the caret in `font` at `size`, in logical pixels;
    /// None if unknown (the caret's width is used then: a terminal's cell).
    fn advance(&self, font: &str, size: f64, ch: char) -> Option<f64>;
}

/// Measures nothing: every character advances by the caret's width, which
/// is right for terminals (their caret is a cell).
#[derive(Clone, Copy, Debug, Default)]
pub struct CaretCells;

impl TextMeasure for CaretCells {
    fn advance(&self, _font: &str, _size: f64, _ch: char) -> Option<f64> {
        None
    }
}

/// The app's text caret, in logical pixels, with the text style at it and
/// the last input it reflects.
#[derive(Clone, Debug, PartialEq)]
pub struct Caret {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub font: String,
    pub size: f64,
    /// RGBA; 0 if the app didn't say.
    pub color: u32,
    /// Text just before the caret, if the app says (for the width of what a
    /// backspace erases; with none left, a backspace does nothing). None for
    /// apps that don't send surrounding text (terminals): a backspace then
    /// moves back one caret width.
    pub before: Option<String>,
    pub input_seq: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edit {
    Insert(char),
    Backspace,
}

/// What an input event does to text, as far as predicting goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextEffect {
    /// Nothing (a key release, a modifier, a printable key whose text comes
    /// as a commit).
    None,
    Edits(Vec<Edit>),
    /// Something whose effect can't be predicted (Enter, arrows, shortcuts,
    /// an input method's edit): no predictions until the caret reflects it.
    Unpredictable,
}

const MODIFIER_KEYS: &[&str] = &["Shift", "Control", "Alt", "AltGraph", "Meta", "Super", "Hyper", "CapsLock", "NumLock", "Fn"];

/// Classifies an input event for prediction (decision 23: text comes as
/// commits, keys are for everything else).
pub fn text_effect(event: &InputEvent) -> TextEffect {
    match event {
        InputEvent::Key(k) if !k.pressed || k.composing || MODIFIER_KEYS.contains(&k.key.as_str()) => TextEffect::None,
        InputEvent::Key(k)
            if k.modifiers.contains(Modifiers::CONTROL)
                || k.modifiers.contains(Modifiers::ALT)
                || k.modifiers.contains(Modifiers::META) =>
        {
            TextEffect::Unpredictable
        }
        InputEvent::Key(k) if k.key == "Backspace" => TextEffect::Edits(vec![Edit::Backspace]),
        // A printable key: its text follows as a commit.
        InputEvent::Key(k) if k.key.chars().count() == 1 => TextEffect::None,
        InputEvent::Key(_) => TextEffect::Unpredictable,
        InputEvent::Text(TextEdit::Commit { text, delete_before: 0, delete_after: 0, .. }) if !text.chars().any(char::is_control) => {
            TextEffect::Edits(text.chars().map(Edit::Insert).collect())
        }
        InputEvent::Text(_) => TextEffect::Unpredictable,
        _ => TextEffect::None,
    }
}

/// One predicted character to draw over the frame (or an erase: `ch` None).
#[derive(Clone, Debug, PartialEq)]
pub struct Cell {
    pub x: f64,
    pub w: f64,
    pub ch: Option<char>,
}

/// What to draw over the frame, in logical pixels: cells on the caret's line,
/// and where the caret goes.
#[derive(Clone, Debug, PartialEq)]
pub struct TextOverlay {
    pub y: f64,
    pub h: f64,
    /// Bound: one per character the pending edits insert: MAX_PENDING edits, each within MAX_INPUT_TEXT.
    pub cells: Vec<Cell>,
    pub cursor_x: f64,
    pub cursor_w: f64,
    /// Where the frame shows the caret now.
    pub from_x: f64,
    pub font: String,
    pub size: f64,
    pub color: u32,
}

/// The most input events either predictor holds unconfirmed. Past it the
/// host has stalled (at 150 ms typing leaves a handful pending), so the
/// predictor gives up its guesses as for an unpredictable key, and starts
/// again once the host catches up.
pub const MAX_PENDING: usize = 256;

/// Predicts typing at one window's caret.
#[derive(Debug, Default)]
pub struct TextPredictor {
    /// The latest caret whose frame has been shown.
    anchor: Option<Caret>,
    /// Bound: MAX_PENDING; past it, guesses stop until the host confirms (as for an unpredictable key).
    /// Edits the anchor doesn't reflect yet, by input seq.
    pending: VecDeque<(u64, Edit)>,
    /// Nothing is predicted until a caret reflects input this far.
    barrier: u64,
    /// Recent predictions were confirmed: show new ones.
    trusted: bool,
    pub confirmed: u64,
    pub mispredicted: u64,
    /// The last miss: where the caret was predicted (x, y) and where it was.
    pub last_miss: Option<((f64, f64), (f64, f64))>,
}

impl TextPredictor {
    /// Input sent with seq `seq`.
    pub fn input(&mut self, seq: u64, effect: TextEffect) {
        match effect {
            TextEffect::None => {}
            TextEffect::Edits(edits) if self.pending.len() + edits.len() <= MAX_PENDING => {
                self.pending.extend(edits.into_iter().map(|e| (seq, e)))
            }
            TextEffect::Edits(_) | TextEffect::Unpredictable => {
                self.pending.clear();
                self.barrier = seq;
            }
        }
    }

    /// A caret, once the frame showing it is on screen (None: no text input,
    /// nothing to predict). Judges the edits it reflects.
    pub fn caret(&mut self, caret: Option<Caret>, measure: &dyn TextMeasure) {
        let Some(caret) = caret else {
            self.anchor = None;
            self.pending.clear();
            return;
        };
        let mut applied = Vec::new();
        while let Some(&(seq, edit)) = self.pending.front()
            && seq <= caret.input_seq
        {
            applied.push((seq, edit));
            self.pending.pop_front();
        }
        // Judge only edits made from a known position past the barrier.
        if let Some(anchor) = &self.anchor
            && !applied.is_empty()
            && anchor.input_seq >= self.barrier
        {
            let edits: Vec<Edit> = applied.iter().map(|&(_, e)| e).collect();
            let at = |n: usize| advance(anchor, &edits[..n], measure).0;
            // Measured fonts may round differently from the app: allow a
            // pixel, or a tenth of the distance.
            let fits = |n: usize| {
                let expected = at(n);
                let tolerance = (0.1 * (expected - anchor.x).abs()).max(1.0);
                (caret.y - anchor.y).abs() < anchor.h / 2.0 && (caret.x - expected).abs() <= tolerance
            };
            // A caret may say it reflects input the app hasn't drawn yet (a
            // bridge stamps the last input it passed on): one that matches
            // the first edits only confirms those, and the rest stay pending.
            match (1..=edits.len()).rev().find(|&n| fits(n)) {
                Some(n) => {
                    self.trusted = true;
                    self.confirmed += n as u64;
                    for &item in applied[n..].iter().rev() {
                        self.pending.push_front(item);
                    }
                    if n < edits.len() {
                        // Judged from where the caret really is.
                        let mut caret = caret;
                        caret.input_seq = applied[n - 1].0;
                        self.anchor = Some(caret);
                        return;
                    }
                }
                None => {
                    self.trusted = false;
                    self.mispredicted += edits.len() as u64;
                    self.last_miss = Some(((at(edits.len()), anchor.y), (caret.x, caret.y)));
                }
            }
        }
        self.anchor = Some(caret);
    }

    /// What to draw over the current frame, if anything. `width` (logical)
    /// clips predictions to the window: no guessing at line wraps.
    pub fn overlay(&self, width: f64, measure: &dyn TextMeasure) -> Option<TextOverlay> {
        let anchor = self.anchor.as_ref()?;
        if !self.trusted || self.pending.is_empty() || anchor.input_seq < self.barrier {
            return None;
        }
        let edits: Vec<Edit> = self.pending.iter().map(|&(_, e)| e).collect();
        let (cursor_x, cells) = advance(anchor, &edits, measure);
        if cursor_x < 0.0 || cursor_x + anchor.w > width {
            return None;
        }
        Some(TextOverlay {
            y: anchor.y,
            h: anchor.h,
            cells,
            cursor_x,
            cursor_w: anchor.w,
            from_x: anchor.x,
            font: anchor.font.clone(),
            size: anchor.size,
            color: anchor.color,
        })
    }

    /// Edits not yet reflected by a shown caret.
    pub fn pending(&self) -> usize {
        self.pending.len()
    }
}

/// Applies edits from the caret: the new caret x, and the cells drawn on the
/// way (a backspace erases a predicted character, or the one before the
/// caret).
fn advance(caret: &Caret, edits: &[Edit], measure: &dyn TextMeasure) -> (f64, Vec<Cell>) {
    let width = |ch: char| measure.advance(&caret.font, caret.size, ch).unwrap_or(caret.w);
    let mut before: Option<Vec<char>> = caret.before.as_ref().map(|b| b.chars().collect());
    let (mut x, mut cells) = (caret.x, Vec::<Cell>::new());
    for edit in edits {
        match *edit {
            Edit::Insert(ch) => {
                let w = width(ch);
                cells.retain(|c| (c.x - x).abs() > 0.01);
                cells.push(Cell { x, w, ch: Some(ch) });
                if let Some(b) = &mut before {
                    b.push(ch);
                }
                x += w;
            }
            Edit::Backspace => {
                let w = match &mut before {
                    Some(b) => match b.pop() {
                        Some(ch) => width(ch),
                        // At the start of the text: nothing to erase.
                        None => continue,
                    },
                    None => caret.w,
                };
                x -= w;
                cells.retain(|c| (c.x - x).abs() > 0.01);
                cells.push(Cell { x, w, ch: None });
            }
        }
    }
    (x, cells)
}

/// Predicts wheel scrolling: shifts the shown frame at once by the distance
/// the app will scroll, learned from the scroll the codec found in frames
/// that reflect earlier wheel events. Shows only while confirmed, so apps
/// that smooth-scroll over many frames, or a scroll stopped by the end of the
/// content, switch it off.
#[derive(Debug, Default)]
pub struct ScrollPredictor {
    /// Bound: MAX_PENDING; past it, the pending movement is dropped and predictions wait for a frame.
    /// Wheel movement not yet reflected in a frame: (input seq, + = down).
    pending: VecDeque<(u64, f64)>,
    /// Picture rows moved per unit of wheel movement, from the last scroll.
    ratio: Option<f64>,
    trusted: bool,
    pub confirmed: u64,
    pub mispredicted: u64,
}

impl ScrollPredictor {
    pub fn wheel(&mut self, seq: u64, dy: f64) {
        if self.pending.len() >= MAX_PENDING {
            // Stalled: stop showing guesses until frames confirm again.
            self.pending.clear();
            self.trusted = false;
        }
        if dy != 0.0 {
            self.pending.push_back((seq, dy));
        }
    }

    /// A frame reflecting input up to `input_seq` was shown; its content
    /// moved up `shift` rows from the previous one, if known.
    pub fn frame(&mut self, input_seq: u64, shift: Option<i32>) {
        let mut applied = 0.0;
        while let Some(&(seq, dy)) = self.pending.front()
            && seq <= input_seq
        {
            applied += dy;
            self.pending.pop_front();
        }
        let Some(shift) = shift else { return };
        if applied == 0.0 {
            return;
        }
        let observed = f64::from(shift);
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

    /// Picture rows to shift the shown frame up (negative: down), if predicting.
    pub fn offset(&self) -> Option<i64> {
        let ratio = self.ratio.filter(|_| self.trusted && !self.pending.is_empty())?;
        let dy: f64 = self.pending.iter().map(|&(_, d)| d).sum();
        Some((dy * ratio).round() as i64).filter(|&o| o != 0)
    }
}

/// The scroll of a delta: its largest moving zone's shift (rows the content
/// moved up), or None if nothing moved.
pub fn delta_scroll(zones: &[Zone]) -> Option<&Zone> {
    zones.iter().filter(|z| z.shift != 0).max_by_key(|z| z.last - z.first)
}

/// Rows that scrolled out of a window's scrolling region, by document row,
/// so a predicted scroll back over them shows real content instead of a gap
/// (decision 22's remember mode). Only rows leaving the region are copied, a
/// few per frame, placed by the scroll the host's codec found: the region is
/// its moving zone, so rows that stay put (a status line) are never
/// remembered or shifted. A frame that replaces the region's content (a jump,
/// a keyframe, a resize, a new region) forgets everything.
#[derive(Debug, Default)]
pub struct RowCache {
    /// Document row of the region's top row.
    top: i64,
    stride: usize,
    height: u32,
    /// The scrolling region: picture rows `region.0..region.1`.
    region: (u32, u32),
    /// Bound: SCREENS screens either side of the region and MAX_BYTES; rows beyond are evicted into `spare`.
    rows: BTreeMap<i64, Box<[u8]>>,
    /// Bound: 64 buffers evicted from `rows`; others are dropped.
    /// Row buffers evicted, reused (steady scrolling allocates nothing).
    spare: Vec<Box<[u8]>>,
    /// Bound: the rows one delta scrolls out: one region at most.
    /// Rows from before the current delta that it scrolls out (filled by
    /// [`RowCache::before_delta`], stored by [`RowCache::after_delta`]).
    leaving: Vec<(i64, Box<[u8]>)>,
    /// Remembered rows that came back into view and matched the app's real
    /// rows exactly, or didn't.
    pub matched: u64,
    pub mismatched: u64,
}

impl RowCache {
    /// Rows kept above and below the region, in screens, and in bytes.
    const SCREENS: i64 = 4;
    const MAX_BYTES: usize = 32 << 20;

    /// Before a delta is applied to `previous` (`stride` bytes a row): copies
    /// the rows it scrolls out of the region. `rows` are the rows it changes.
    pub fn before_delta(&mut self, previous: &[u8], stride: usize, height: u32, zones: &[Zone], rows: &[RowRun]) {
        self.leaving.clear();
        let changed_rows: usize = rows.iter().map(|r| (r.last - r.first) as usize + 1).sum();
        let Some(z) = delta_scroll(zones) else {
            // No scroll: a delta that rewrites most of the region replaced it.
            let len = (self.region.1 - self.region.0) as usize;
            if (stride, height) != (self.stride, self.height) || (len > 0 && changed_rows * 2 > len) {
                self.reset(stride, height);
            }
            return;
        };
        // The region: the moving zone and the rows its shift exposes, which
        // the codec puts in a zone of their own: the changed rows next to it
        // (not static ones, a terminal's padding, that happen to be there).
        let (first, end, shift) = (i64::from(z.first), i64::from(z.last) + 1, i64::from(z.shift));
        let changed = |y: i64| rows.iter().any(|r| (i64::from(r.first)..=i64::from(r.last)).contains(&y));
        let region = if shift > 0 {
            let exposed = (end..(end + shift).min(i64::from(height))).take_while(|&y| changed(y)).count() as i64;
            (first, end + exposed)
        } else {
            let exposed = (((first + shift).max(0))..first).rev().take_while(|&y| changed(y)).count() as i64;
            (first - exposed, end)
        };
        let region = (region.0 as u32, region.1 as u32);
        let (old0, old1) = self.region;
        let overlap = i64::from(region.1.min(old1)) - i64::from(region.0.max(old0));
        if (stride, height) != (self.stride, self.height) || overlap * 2 < i64::from(region.1 - region.0) {
            // New document coordinates: remember from this frame on.
            self.reset(stride, height);
            self.region = region;
        } else if region != self.region {
            // The same region, its edges read a little differently (the
            // codec's zones are fuzzy at blank rows): grow it, keeping
            // document rows where they are.
            let merged = (region.0.min(old0), region.1.max(old1));
            self.top -= i64::from(old0 - merged.0);
            self.region = merged;
        }
        let region = self.region;
        let (r0, r1, s) = (i64::from(region.0), i64::from(region.1), i64::from(z.shift));
        let gone = if s > 0 { r0..(r0 + s).min(r1) } else { (r1 + s).max(r0)..r1 };
        for row in gone {
            let Some(src) = previous.get(row as usize * stride..(row as usize + 1) * stride) else { continue };
            let mut buf = self.spare.pop().filter(|b| b.len() == stride).unwrap_or_else(|| vec![0; stride].into_boxed_slice());
            buf.copy_from_slice(src);
            self.leaving.push((self.top + row - r0, buf));
        }
        self.top += s;
    }

    /// After the delta: stores the rows that left, checks remembered rows
    /// that came back against `current`, and forgets rows too far away.
    pub fn after_delta(&mut self, current: &[u8]) {
        for (row, buf) in self.leaving.drain(..) {
            if let Some(old) = self.rows.insert(row, buf) {
                self.spare.push(old);
            }
        }
        let (r0, len) = (i64::from(self.region.0), i64::from(self.region.1 - self.region.0));
        if len == 0 {
            return;
        }
        let top = self.top;
        for (&r, remembered) in self.rows.range(top..top + len) {
            let at = (r0 + r - top) as usize * self.stride;
            match current.get(at..at + self.stride) {
                Some(real) if real == &remembered[..] => self.matched += 1,
                _ => self.mismatched += 1,
            }
        }
        let keep = (Self::SCREENS * len).min((Self::MAX_BYTES / self.stride.max(1)) as i64 / 2);
        let stale: Vec<i64> =
            self.rows.keys().copied().filter(|&r| (r >= top && r < top + len) || r < top - keep || r >= top + len + keep).collect();
        for r in stale {
            if let Some(b) = self.rows.remove(&r) {
                self.spare.push(b);
            }
        }
        self.spare.truncate(64);
    }

    /// A picture that isn't a delta (keyframe, lossy, resize): forget all.
    pub fn forget(&mut self) {
        let (stride, height) = (self.stride, self.height);
        self.reset(stride, height);
    }

    fn reset(&mut self, stride: usize, height: u32) {
        let rows = std::mem::take(&mut self.rows);
        self.spare.extend(rows.into_values().filter(|b| b.len() == stride));
        self.spare.truncate(64);
        (self.top, self.stride, self.height, self.region) = (0, stride, height, (0, 0));
    }

    /// The scrolling region (picture rows), once a scroll showed where it is.
    pub fn region(&self) -> Option<(u32, u32)> {
        (self.region.1 > self.region.0).then_some(self.region)
    }

    /// A remembered row by its position relative to the region's top
    /// (negative: above it).
    pub fn row(&self, region_row: i64) -> Option<&[u8]> {
        self.rows.get(&(self.top + region_row)).map(|r| &r[..])
    }

    /// Clamps a predicted scroll (rows, + = content up) to the remembered
    /// rows next to the region, so a prediction only shows content that
    /// exists: no strip of background where new content will come, nothing
    /// past either end of the document. Zero until the region is known.
    pub fn clamp(&self, offset: i64) -> i64 {
        let Some((r0, r1)) = self.region() else { return 0 };
        let len = i64::from(r1 - r0);
        let run = |start: i64, step: i64, limit: i64| (0..limit).take_while(|i| self.rows.contains_key(&(start + i * step))).count() as i64;
        if offset > 0 { offset.min(run(self.top + len, 1, offset)) } else { offset.max(-run(self.top - 1, -1, -offset)) }
    }
}

impl TextOverlay {
    /// The overlay where its window is shown with its origin at `(x, y)`,
    /// stretched by `(sx, sy)` (a desktop mode's canvas, where windows are
    /// drawn in their places): positions and widths across by `sx`, the
    /// line and the font's size by `sy`.
    pub fn placed(&self, (x, y): (f64, f64), (sx, sy): (f64, f64)) -> TextOverlay {
        TextOverlay {
            y: y + self.y * sy,
            h: self.h * sy,
            cells: self.cells.iter().map(|c| Cell { x: x + c.x * sx, w: c.w * sx, ch: c.ch }).collect(),
            cursor_x: x + self.cursor_x * sx,
            cursor_w: self.cursor_w * sx,
            from_x: x + self.from_x * sx,
            font: self.font.clone(),
            size: self.size * sy,
            color: self.color,
        }
    }
}

/// The text and background colours (0RGB) to draw a text overlay in, read
/// from what's drawn at the caret: `at(x, y)` the pixel there (0RGB; out of
/// range clamps or reads 0), the caret at `(x, y, w, h)` in the same pixels,
/// `stated` the colour the app said (RGBA; 0 if it didn't). A block caret (a
/// terminal's) is drawn in the text colour, with the background just after
/// it; a thin one shows the background beside it.
pub fn overlay_colours(at: impl Fn(usize, usize) -> u32, (x, y, w, h): (usize, usize, usize, usize), stated: u32) -> (u32, u32) {
    let bg = at(x + w + 1, y + h / 2);
    let fg = if stated != 0 {
        let [r, g, b, _] = stated.to_be_bytes();
        u32::from_be_bytes([0, r, g, b])
    } else if w >= 4 {
        at(x + w / 2, y + h / 2)
    } else {
        // A thin caret's colour, or failing that, whatever stands out.
        let c = at(x, y + h / 2);
        if c != bg {
            c
        } else if bg & 0x80_80_80 == 0 {
            0x00ff_ffff
        } else {
            0
        }
    };
    (fg, bg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn an_overlay_placed_moves_and_stretches_with_its_window() {
        let overlay = TextOverlay {
            y: 12.0,
            h: 16.0,
            cells: vec![Cell { x: 16.0, w: 8.0, ch: Some('b') }],
            cursor_x: 24.0,
            cursor_w: 8.0,
            from_x: 16.0,
            font: "Mono".into(),
            size: 0.0,
            color: 0xffff_ffff,
        };
        let placed = overlay.placed((100.0, 50.0), (2.0, 3.0));
        assert_eq!((placed.y, placed.h, placed.cursor_x, placed.cursor_w, placed.from_x), (86.0, 48.0, 148.0, 16.0, 132.0));
        assert_eq!(placed.cells, [Cell { x: 132.0, w: 16.0, ch: Some('b') }]);
        assert_eq!((placed.font.as_str(), placed.size, placed.color), ("Mono", 0.0, 0xffff_ffff), "a terminal's font still fits the line");
        let sized = TextOverlay { size: 14.0, ..overlay.clone() }.placed((0.0, 0.0), (1.0, 1.5));
        assert_eq!(sized.size, 21.0);
        assert_eq!(overlay.placed((0.0, 0.0), (1.0, 1.0)), overlay, "unmoved, unchanged");
    }

    fn caret(x: f64, input_seq: u64) -> Option<Caret> {
        Some(Caret { x, y: 100.0, w: 10.0, h: 20.0, font: String::new(), size: 0.0, color: 0, before: None, input_seq })
    }

    fn typed(s: &str) -> TextEffect {
        TextEffect::Edits(s.chars().map(Edit::Insert).collect())
    }

    #[test]
    fn predictions_show_only_once_one_is_confirmed() {
        let mut p = TextPredictor::default();
        p.caret(caret(0.0, 0), &CaretCells);
        p.input(1, typed("a"));
        assert_eq!(p.overlay(1000.0, &CaretCells), None, "not trusted yet");
        p.caret(caret(10.0, 1), &CaretCells);
        assert_eq!(p.confirmed, 1);
        p.input(2, typed("b"));
        let o = p.overlay(1000.0, &CaretCells).unwrap();
        assert_eq!((o.from_x, o.cursor_x), (10.0, 20.0));
        assert_eq!(o.cells, [Cell { x: 10.0, w: 10.0, ch: Some('b') }]);
    }

    #[test]
    fn the_row_cache_keeps_a_few_screens_either_side() {
        const W: usize = 2;
        const H: u32 = 10;
        let doc_row = |r: i64| -> Vec<u8> { (0..W * 4).map(|i| (r * 31 + i as i64).rem_euclid(251) as u8).collect() };
        let picture = |top: i64| -> Vec<u8> { (0..H as i64).flat_map(|y| doc_row(top + y)).collect() };
        let mut cache = RowCache::default();
        let mut top = 0i64;
        let mut current = picture(top);
        // Scroll a long document down, 4 rows a frame, 500 frames.
        for _ in 0..500 {
            let zones = [Zone { first: 0, last: H - 5, shift: 4 }, Zone { first: H - 4, last: H - 1, shift: 0 }];
            cache.before_delta(&current, W * 4, H, &zones, &[RowRun { first: H - 4, last: H - 1 }]);
            top += 4;
            current = picture(top);
            cache.after_delta(&current);
        }
        // Rows above and below the region, up to SCREENS screens each side.
        let len = i64::from(H);
        assert!(cache.rows.len() as i64 <= 2 * RowCache::SCREENS * len, "{} rows kept", cache.rows.len());
        assert!(cache.rows.len() as i64 >= RowCache::SCREENS * len - 4, "the screens above are kept");
        assert!(cache.spare.len() <= 64);
        assert_eq!(cache.mismatched, 0);
    }

    #[test]
    fn a_host_that_confirms_nothing_stops_predictions_at_the_limit() {
        let mut p = TextPredictor::default();
        p.caret(caret(0.0, 0), &CaretCells);
        p.input(1, typed("a"));
        p.caret(caret(10.0, 1), &CaretCells);
        // The host stalls: no caret comes back while typing goes on.
        for seq in 2..=(MAX_PENDING as u64 + 1) {
            p.input(seq, typed("x"));
        }
        assert_eq!(p.pending.len(), MAX_PENDING);
        assert!(p.overlay(1e9, &CaretCells).is_some(), "still guessing at the limit");
        p.input(MAX_PENDING as u64 + 2, typed("y"));
        assert!(p.pending.is_empty());
        assert_eq!(p.overlay(1e9, &CaretCells), None, "nothing shown past the limit");
        // Typing on waits for the host to catch up, then predicts again.
        p.input(MAX_PENDING as u64 + 3, typed("z"));
        assert_eq!(p.overlay(1e9, &CaretCells), None);
        p.caret(caret(30.0, MAX_PENDING as u64 + 2), &CaretCells);
        assert!(p.overlay(1e9, &CaretCells).is_some());

        let mut s = ScrollPredictor::default();
        for seq in 1..=(MAX_PENDING as u64 + 1) {
            s.wheel(seq, 1.0);
        }
        assert_eq!(s.pending.len(), 1, "cleared at the limit, then the newest kept");
        assert!(!s.trusted);
    }

    #[test]
    fn a_miss_stops_predictions_and_a_barrier_holds_them() {
        let mut p = TextPredictor::default();
        p.caret(caret(0.0, 0), &CaretCells);
        p.input(1, typed("a"));
        p.caret(caret(10.0, 1), &CaretCells);
        // A password field: the caret doesn't move.
        p.input(2, typed("b"));
        p.caret(caret(10.0, 2), &CaretCells);
        assert_eq!(p.mispredicted, 1);
        p.input(3, typed("c"));
        assert_eq!(p.overlay(1000.0, &CaretCells), None);
        // Confirmed again; then Enter: nothing until the caret reflects it.
        p.caret(caret(20.0, 3), &CaretCells);
        p.input(4, TextEffect::Unpredictable);
        p.input(5, typed("d"));
        assert_eq!(p.overlay(1000.0, &CaretCells), None);
        p.caret(caret(0.0, 4), &CaretCells);
        assert!(p.overlay(1000.0, &CaretCells).is_some());
    }

    #[test]
    fn a_caret_behind_its_label_confirms_what_it_shows_and_keeps_the_rest() {
        let mut p = TextPredictor::default();
        p.caret(caret(0.0, 0), &CaretCells);
        p.input(1, typed("a"));
        p.caret(caret(10.0, 1), &CaretCells);
        p.input(2, typed("b"));
        p.input(3, typed("c"));
        // Labelled 3, but the app has drawn only "b".
        p.caret(caret(20.0, 3), &CaretCells);
        assert_eq!((p.confirmed, p.mispredicted), (2, 0));
        assert_eq!(p.pending(), 1);
        let o = p.overlay(1000.0, &CaretCells).unwrap();
        assert_eq!((o.from_x, o.cursor_x), (20.0, 30.0), "c still predicted");
        p.caret(caret(30.0, 3), &CaretCells);
        assert_eq!((p.confirmed, p.mispredicted, p.pending()), (3, 0, 0));
    }

    #[test]
    fn keys_and_commits_classify_as_decision_23_has_it() {
        use pw_proto::common::Key;
        let key = |k: &str, modifiers: u32| {
            InputEvent::Key(Key { key: k.into(), pressed: true, modifiers: Modifiers(modifiers), ..Default::default() })
        };
        assert_eq!(text_effect(&key("a", 0)), TextEffect::None, "its text comes as a commit");
        assert_eq!(text_effect(&InputEvent::Text(TextEdit::commit(0, "a"))), typed("a"));
        assert_eq!(text_effect(&key("Backspace", 0)), TextEffect::Edits(vec![Edit::Backspace]));
        assert_eq!(text_effect(&key("Shift", Modifiers::SHIFT)), TextEffect::None);
        assert_eq!(text_effect(&key("c", Modifiers::CONTROL)), TextEffect::Unpredictable);
        assert_eq!(text_effect(&key("Enter", 0)), TextEffect::Unpredictable);
    }

    /// A proportional font: widths by character.
    struct Widths;
    impl TextMeasure for Widths {
        fn advance(&self, _: &str, _: f64, ch: char) -> Option<f64> {
            Some(match ch {
                'i' | 'l' => 3.5,
                'm' | 'w' => 11.0,
                _ => 7.25,
            })
        }
    }

    proptest! {
        /// An app that echoes exactly (its caret moves by the font's widths)
        /// has every edit confirmed, and the overlay always ends where the
        /// app's caret will be.
        #[test]
        fn exact_echo_is_always_confirmed(keys in prop::collection::vec(prop::sample::select(vec!['a', 'i', 'm', ' ', '\u{8}']), 1..60), lag in 0usize..4) {
            let mut p = TextPredictor::default();
            let mut app_x = 50.0;
            let mut app_text: Vec<char> = "abc".chars().collect();
            let caret_at = |x: f64, text: &[char], seq| Some(Caret { x, y: 10.0, w: 2.0, h: 16.0, font: "Sans".into(), size: 11.0, color: 0, before: Some(text.iter().collect()), input_seq: seq });
            p.caret(caret_at(app_x, &app_text, 0), &Widths);
            let mut history = vec![(app_x, app_text.clone())];
            for (i, &k) in keys.iter().enumerate() {
                let seq = i as u64 + 1;
                let effect = if k == '\u{8}' { TextEffect::Edits(vec![Edit::Backspace]) } else { typed(&k.to_string()) };
                p.input(seq, effect);
                if k == '\u{8}' {
                    if let Some(c) = app_text.pop() { app_x -= Widths.advance("", 0.0, c).unwrap(); }
                } else {
                    app_text.push(k);
                    app_x += Widths.advance("", 0.0, k).unwrap();
                }
                history.push((app_x, app_text.clone()));
                // The app's caret arrives `lag` keystrokes behind.
                if let Some(shown) = seq.checked_sub(lag as u64) {
                    let (x, text) = &history[shown as usize];
                    p.caret(caret_at(*x, text, shown), &Widths);
                    if let Some(o) = p.overlay(10_000.0, &Widths) {
                        prop_assert!((o.cursor_x - app_x).abs() < 1e-9, "the overlay ends at the app's next caret");
                    }
                }
            }
            prop_assert_eq!(p.mispredicted, 0);
        }

        /// Scrolling a document by any shifts through the cache: remembered
        /// rows that come back always match the real ones, and a clamped
        /// prediction only reaches remembered rows.
        #[test]
        fn remembered_rows_are_the_real_rows(shifts in prop::collection::vec(-6i32..=6, 1..40)) {
            const W: usize = 2;
            const H: u32 = 10;
            let doc_row = |r: i64| -> Vec<u8> { (0..W * 4).map(|i| (r * 31 + i as i64).rem_euclid(251) as u8).collect() };
            // Row 0 is a status line that never moves; rows 1..H scroll.
            let picture = |top: i64| -> Vec<u8> {
                let mut p = vec![0xee; W * 4];
                for y in 1..H as i64 { p.extend(doc_row(top + y - 1)); }
                p
            };
            let mut cache = RowCache::default();
            let mut top = 1000i64;
            let mut current = picture(top);
            for s in shifts.into_iter().filter(|&s| s != 0) {
                // As the codec has it: the rows that moved are one zone, the
                // rows the scroll exposes another (they're new).
                let k = s.unsigned_abs().min(H - 2);
                let zones = if s > 0 {
                    vec![Zone { first: 0, last: 0, shift: 0 }, Zone { first: 1, last: H - 1 - k, shift: s }, Zone { first: H - k, last: H - 1, shift: 0 }]
                } else {
                    vec![Zone { first: 0, last: k, shift: 0 }, Zone { first: 1 + k, last: H - 1, shift: s }]
                };
                let exposed = if s > 0 { RowRun { first: H - k, last: H - 1 } } else { RowRun { first: 1, last: k } };
                cache.before_delta(&current, W * 4, H, &zones, &[exposed]);
                top += i64::from(s);
                current = picture(top);
                cache.after_delta(&current);
                prop_assert_eq!(cache.mismatched, 0);
                prop_assert_eq!(cache.region(), Some((1, H)));
                for offset in [-20i64, 20] {
                    let c = cache.clamp(offset);
                    let rows: Vec<i64> = if c > 0 { (0..c).map(|i| i64::from(H) - 1 + i).collect() } else { (1..=-c).map(|i| -i).collect() };
                    for r in rows {
                        prop_assert_eq!(cache.row(r).map(<[u8]>::to_vec), Some(doc_row(top + r)));
                    }
                }
            }
        }
    }

    #[test]
    fn scrolling_is_predicted_once_the_ratio_is_confirmed() {
        let mut p = ScrollPredictor::default();
        p.wheel(1, 40.0);
        p.frame(1, Some(60));
        assert_eq!(p.offset(), None, "learned, not confirmed");
        p.wheel(2, 40.0);
        p.frame(2, Some(60));
        p.wheel(3, -80.0);
        assert_eq!(p.offset(), Some(-120));
        // A smooth-scrolling app moves a little per frame: no longer trusted.
        p.frame(3, Some(-10));
        p.wheel(4, 40.0);
        assert_eq!(p.offset(), None);
    }
}
