//! The window model: every app's windows, with their titles, logical sizes
//! and latest pictures. Commits replace only the regions an app sends; the
//! rest of the picture is shared with the previous one (`pw_frame::Pixels`).
//! Pixels an app left in shared memory are read through a port
//! ([`SharedMemory`]) straight into band buffers recycled from a pool, so a
//! commit copies each changed byte once and allocates nothing in steady state.
//! Pixels in a GPU buffer are staged through the same port first (read off
//! the GPU once per region), then copied into bands the same way.
//!
//! Pure: apps' messages come in as values, and results go out as values.

use std::collections::BTreeMap;

use pw_frame::{BufferPool, Change, Pixels};
use pw_proto::{
    ap::{BufferId, Commit, LocalWindow, NewWindow, Source},
    common::{ConstraintKind, Menu, PixelFormat, Positioner, Rect, ScrollArea, TextField, WindowRole, WindowStates},
    vp::WindowId,
};

/// The largest width or height of a window's buffer, in pixels (the
/// protocol's).
pub use pw_proto::MAX_DIMENSION;

/// An app connection, numbered by the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AppId(pub u64);

/// A window's latest picture.
#[derive(Clone, Debug, PartialEq)]
pub struct Picture {
    pub pixels: Pixels,
    pub scale: f64,
    pub format: PixelFormat,
    /// Counts the window's commits from 1.
    pub commit: u64,
    /// The last input the app had applied when it drew this.
    pub input_serial: u64,
    /// When it's meant to be seen (host monotonic clock, µs); 0: now.
    pub pts_us: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    pub id: WindowId,
    pub app: AppId,
    /// The app's own number for the window.
    pub local: LocalWindow,
    pub title: String,
    /// For viewers' window rules: the window's own, else its app's.
    pub app_id: String,
    /// Logical size: what the app asked for, or what a viewer last configured.
    pub width: u32,
    pub height: u32,
    pub picture: Option<Picture>,
    /// A whole-buffer commit newer than `picture`, its pixels still in the
    /// app's buffer (draft 38; [`Windows::take_in`]).
    pub held: Option<Held>,
    pub role: WindowRole,
    /// The window it belongs to (0: none).
    pub parent: WindowId,
    /// Where the app would like it relative to its parent (decision 16).
    pub offset: Option<(f64, f64)>,
    /// A popup's placement rules.
    pub positioner: Option<Positioner>,
    /// Which of its rules `positioner` is (draft 41): 1 when it's made, one
    /// more each time the app changes them ([`Window::new_rules`]); 0 for a
    /// window without rules.
    pub rules: u32,
    pub grab: bool,
    /// What viewers show besides pixels: the menu bar, the focused text field
    /// (with the input serial it reflects), scroll areas, a pointer
    /// constraint, whether shortcuts go to it.
    pub menu_bar: Menu,
    /// Its icon (draft 45; no pictures: none). Bound: MAX_ICON_IMAGES,
    /// checked on decode.
    pub icon: pw_proto::common::Icon,
    pub text_field: Option<(TextField, u64)>,
    /// Bound: MAX_SCROLL_AREAS, checked on decode.
    pub scroll_areas: Vec<ScrollArea>,
    pub constraint: (ConstraintKind, Option<Rect>),
    pub inhibit_shortcuts: bool,
    /// The states the app was last told it's in (draft 34), with its size.
    pub states: WindowStates,
    /// The scale the app was last told to draw at (draft 35), with its size.
    pub scale: f64,
    /// The fullscreen and maximized states the app last asked for.
    pub wanted: WindowStates,
    /// The app's commits to it so far: each commit's number.
    pub commits: u64,
    /// Bound: ROW_HISTORY, fixed (a ring by commit number).
    /// The rows each of the last commits changed: (commit, first, last).
    history: [(u64, u32, u32); ROW_HISTORY],
}

/// Commits whose changed rows a window remembers (draft 38's passed
/// frames list the rows changed since a viewer's previous frame; past
/// these, every row).
pub const ROW_HISTORY: usize = 8;

/// A commit's size, format and timing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Meta {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub scale: f64,
    pub input_serial: u64,
    pub pts_us: u64,
}

/// The damage rectangles a held picture keeps at most; past them, all of it
/// is damaged (bounded state: one more is a whole copy, never a refusal).
pub const HELD_DAMAGE: usize = 16;

/// What changed since the picture in a window's model. Kept inline in the
/// window (boxing the rectangles would allocate per commit).
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Damage {
    /// Bound: HELD_DAMAGE rectangles `[x, y, width, height]`; another makes it [`Damage::All`].
    Rects([[u32; 4]; HELD_DAMAGE], usize),
    All,
}

impl Window {
    /// The app's new placement rules: numbered one more (never 0, which
    /// viewers' placements use for "not said").
    pub fn new_rules(&mut self, positioner: Positioner) {
        self.positioner = Some(positioner);
        self.rules = self.rules.wrapping_add(1).max(1);
    }
}

impl Damage {
    fn add(&mut self, rect: [u32; 4]) {
        if let Damage::Rects(rects, n) = self {
            if *n == HELD_DAMAGE {
                *self = Damage::All;
            } else {
                rects[*n] = rect;
                *n += 1;
            }
        }
    }
}

/// A whole-buffer commit the host holds instead of copying (draft 38).
#[derive(Clone, Debug, PartialEq)]
pub struct Held {
    /// The app's buffer: shared memory (offset and stride) or a GPU buffer's image (its position).
    pub whole: Source,
    pub meta: Meta,
    /// The commit's number (see [`Window::commits`]).
    pub commit: u64,
    /// The session passes it to viewers as it is (draft 38), so it isn't
    /// taken in for them.
    pub passed: bool,
    pub damage: Damage,
}

/// What a commit did: its window, and how many commits naming buffers it
/// released (a `CommitCopied` each, in order).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Committed {
    pub id: WindowId,
    pub released: u32,
}

/// Why an app's request was refused (a protocol error by the app).
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum WindowError {
    #[error("no window {0}")]
    UnknownWindow(LocalWindow),
    #[error("window {0} already exists")]
    DuplicateWindow(LocalWindow),
    #[error("window size {0}x{1} is out of range")]
    BadSize(u32, u32),
    #[error("a region falls outside the {0}x{1} buffer")]
    RegionOutOfBounds(u32, u32),
    #[error("a region's pixels are {got} bytes, expected {expected}")]
    RegionSize { got: usize, expected: usize },
    #[error("the first commit, and any that changes the size, must include a region covering the whole buffer")]
    NeedsFullRegion,
    #[error("shared pixels: {0}")]
    Shared(String),
    #[error("{of} already has {limit} windows open")]
    TooMany { limit: usize, of: &'static str },
    #[error("window {0}'s parent {1} doesn't exist")]
    UnknownParent(LocalWindow, LocalWindow),
}

/// Reads pixels apps left in shared buffers (outbound port on the frame path,
/// implemented by the AP transport, which holds the buffers' handles).
pub trait SharedMemory {
    /// Fills `dst` from `offset` bytes into the app's buffer. An unknown buffer
    /// or a read past its end is an error, never a crash.
    fn read(&mut self, app: AppId, buffer: BufferId, offset: u64, dst: &mut [u8]) -> Result<(), String>;

    /// Reads the rectangle `[x, y, width, height]` of the app's GPU buffer
    /// into host memory as staged region `slot` (rows packed), for
    /// [`SharedMemory::read_staged`]. A commit stages its GPU regions in
    /// order from slot 0, which forgets what was staged before. An unknown
    /// buffer, one of another format or a rectangle outside its image is an
    /// error.
    fn stage_gpu(&mut self, app: AppId, buffer: BufferId, format: PixelFormat, rect: [u32; 4], slot: usize) -> Result<(), String> {
        let _ = (app, format, rect, slot);
        Err(format!("no GPU buffer {buffer}"))
    }

    /// Checks that a whole buffer (draft 38) holds a `width`×`height`
    /// picture: shared memory from its offset, rows `stride` apart, or a GPU
    /// buffer of `format` whose image has the rectangle at its position. By
    /// default, shared memory by reading the picture's last byte, and GPU
    /// buffers by staging its first pixel.
    fn check(&mut self, app: AppId, whole: &Source, format: PixelFormat, width: u32, height: u32) -> Result<(), String> {
        let bpp = format.bytes_per_pixel() as u64;
        match *whole {
            Source::Shared { buffer, offset, stride } => {
                if u64::from(stride) < u64::from(width) * bpp {
                    return Err(format!("stride {stride} for rows of {} bytes", u64::from(width) * bpp));
                }
                let last = u64::from(stride)
                    .checked_mul(u64::from(height - 1))
                    .and_then(|rows| rows.checked_add(offset)?.checked_add(u64::from(width) * bpp - 1))
                    .ok_or("a whole buffer's offset past 64 bits")?;
                self.read(app, buffer, last, &mut [0])
            }
            Source::Gpu { buffer, x, y } => {
                let (Some(r), Some(b)) = (x.checked_add(width - 1), y.checked_add(height - 1)) else {
                    return Err("a whole buffer's position past 32 bits".into());
                };
                self.stage_gpu(app, buffer, format, [r, b, 1, 1], 0)
            }
            Source::Inline(_) => Err("a whole buffer that's inline".into()),
        }
    }

    /// Fills `dst` from `offset` bytes into staged region `slot`.
    fn read_staged(&mut self, slot: usize, offset: u64, dst: &mut [u8]) -> Result<(), String> {
        let _ = (offset, dst);
        Err(format!("nothing staged in slot {slot}"))
    }

    /// A GPU buffer's format and layout (draft 38: whether viewers import
    /// it). None if the app has no such GPU buffer.
    fn gpu_layout(&self, app: AppId, buffer: BufferId) -> Option<(PixelFormat, u64)> {
        let _ = (app, buffer);
        None
    }

    /// A GPU buffer's description as the app shared it (draft 38: to pass
    /// it to viewers). None if the app has no such GPU buffer.
    fn gpu_buffer(&self, app: AppId, buffer: BufferId) -> Option<pw_proto::ap::GpuBuffer> {
        let _ = (app, buffer);
        None
    }
}

/// For hosts and tests with no shared buffers: every read fails.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoSharedMemory;

impl SharedMemory for NoSharedMemory {
    fn read(&mut self, _: AppId, buffer: BufferId, _: u64, _: &mut [u8]) -> Result<(), String> {
        Err(format!("no shared buffer {buffer}"))
    }
}

/// How many windows the host holds at most (bounded state). Each window
/// costs its picture (up to MAX_DIMENSION squared) and, per viewer, an
/// encoder; a host allows every app at least [`WINDOWS_PER_APP`]. Past a
/// limit, creating a window is an error (and the session closes the app).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowLimits {
    pub per_app: usize,
    pub total: usize,
}

/// The windows an app may have open at once, the protocol's floor (ap.proto,
/// CreateWindow).
pub const WINDOWS_PER_APP: usize = 256;

impl Default for WindowLimits {
    fn default() -> Self {
        Self { per_app: WINDOWS_PER_APP, total: 4096 }
    }
}

#[derive(Debug, Default)]
pub struct Windows {
    limits: WindowLimits,
    /// Bound: `limits.total` windows, `limits.per_app` per app; another is refused (WindowError::TooMany, and the session closes the app).
    windows: BTreeMap<WindowId, Window>,
    /// Bound: one entry per window: within `windows`.
    index: BTreeMap<(AppId, LocalWindow), WindowId>,
    last_id: WindowId,
    /// Band buffers for every window's pictures.
    pool: BufferPool,
    /// Bound: HELD_DAMAGE regions (one per damage rectangle), cleared before each use.
    /// A held picture's regions, kept between commits.
    regions: Vec<pw_proto::ap::Region>,
    /// Bytes of frame data copied into pictures from apps' commits (inline,
    /// shared memory or staged off the GPU), since the start: the host's
    /// CPU copies the zero-copy gate counts (docs/design/zero-copy.md).
    copied: u64,
}

impl Windows {
    pub fn with_limits(limits: WindowLimits) -> Self {
        Self { limits, ..Self::default() }
    }

    /// Changes the limits; windows already open stay.
    pub fn set_limits(&mut self, limits: WindowLimits) {
        self.limits = limits;
    }

    pub fn create(&mut self, app: AppId, new: NewWindow) -> Result<WindowId, WindowError> {
        let NewWindow { window: local, title, width, height, role, parent, offset, positioner, grab, app_id } = new;
        if self.index.contains_key(&(app, local)) {
            return Err(WindowError::DuplicateWindow(local));
        }
        if self.index.range((app, LocalWindow::MIN)..=(app, LocalWindow::MAX)).count() >= self.limits.per_app {
            return Err(WindowError::TooMany { limit: self.limits.per_app, of: "this app" });
        }
        if self.windows.len() >= self.limits.total {
            return Err(WindowError::TooMany { limit: self.limits.total, of: "the session" });
        }
        if !valid_size(width, height) {
            return Err(WindowError::BadSize(width, height));
        }
        let parent = match parent {
            0 => 0,
            p => *self.index.get(&(app, p)).ok_or(WindowError::UnknownParent(local, p))?,
        };
        self.last_id += 1;
        let id = self.last_id;
        self.index.insert((app, local), id);
        self.windows.insert(
            id,
            Window {
                id,
                app,
                local,
                title,
                app_id,
                width,
                height,
                picture: None,
                held: None,
                role,
                parent,
                offset,
                // A popup's first rules are 1; other windows have none.
                rules: u32::from(positioner.is_some()),
                positioner,
                grab,
                menu_bar: Menu::default(),
                icon: Default::default(),
                text_field: None,
                scroll_areas: Vec::new(),
                constraint: (ConstraintKind::None, None),
                inhibit_shortcuts: false,
                states: WindowStates::default(),
                scale: 1.0,
                wanted: WindowStates::default(),
                commits: 0,
                history: [(0, 0, 0); ROW_HISTORY],
            },
        );
        Ok(id)
    }

    /// Changes what viewers show besides the window's pixels.
    pub fn update(&mut self, app: AppId, local: LocalWindow, change: impl FnOnce(&mut Window)) -> Result<WindowId, WindowError> {
        let window = self.find_mut(app, local)?;
        change(window);
        Ok(window.id)
    }

    /// The host's id for an app's window.
    pub fn id_of(&self, app: AppId, local: LocalWindow) -> Option<WindowId> {
        self.index.get(&(app, local)).copied()
    }

    pub fn set_title(&mut self, app: AppId, local: LocalWindow, title: String) -> Result<WindowId, WindowError> {
        let window = self.find_mut(app, local)?;
        window.title = title;
        Ok(window.id)
    }

    /// Takes an app's commit. One with regions is applied at once, in order
    /// over the previous picture, shared pixels read through `shared` (and a
    /// held picture copied in first). A whole-buffer commit (draft 38) is
    /// only checked and held, its pixels left in the app's buffer until
    /// something reads the picture ([`Windows::take_in`]); it replaces a held
    /// one, which is released uncopied, its damage carried over. Returns the
    /// window and how many commits naming buffers were released (the
    /// `CommitCopied`s to send, in order).
    pub fn commit(&mut self, app: AppId, shared: &mut impl SharedMemory, commit: &Commit) -> Result<Committed, WindowError> {
        let (w, h) = (commit.width, commit.height);
        if !valid_size(w, h) {
            return Err(WindowError::BadSize(w, h));
        }
        let Some(&id) = self.index.get(&(app, commit.window)) else { return Err(WindowError::UnknownWindow(commit.window)) };
        let meta = Meta {
            width: w,
            height: h,
            format: commit.format,
            scale: commit.scale,
            input_serial: commit.input_serial,
            pts_us: commit.pts_us,
        };
        let number = self.number(id, w, h, commit.whole.is_some() && commit.regions.is_empty(), &commit.regions);
        let Some(whole) = &commit.whole else {
            let mut released = 0;
            if self.take_in(shared, id)? {
                released += 1;
            }
            self.apply(app, id, shared, meta, number, &commit.regions)?;
            if commit.regions.iter().any(|r| matches!(r.source, Source::Shared { .. } | Source::Gpu { .. })) {
                released += 1;
            }
            return Ok(Committed { id, released });
        };
        if commit.regions.iter().any(|r| !in_bounds(r.x, r.y, r.width, r.height, w, h)) {
            return Err(WindowError::RegionOutOfBounds(w, h));
        }
        if matches!(whole, Source::Inline(_)) {
            return Err(WindowError::Shared("a whole buffer that's inline".into()));
        }
        shared.check(app, whole, commit.format, w, h).map_err(WindowError::Shared)?;
        let window = self.windows.get_mut(&id).expect("index and windows agree");
        let old = window.held.take();
        let released = u32::from(old.is_some());
        // Damage since the picture in the model: the replaced one's too, unless the size changed.
        let mut damage = match old {
            Some(old) if (old.meta.width, old.meta.height, old.meta.format) == (w, h, commit.format) => old.damage,
            Some(_) => Damage::All,
            None => Damage::Rects([[0; 4]; HELD_DAMAGE], 0),
        };
        if commit.regions.is_empty() {
            damage = Damage::All;
        }
        for r in &commit.regions {
            damage.add([r.x, r.y, r.width, r.height]);
        }
        window.held = Some(Held { whole: whole.clone(), meta, commit: number, damage, passed: false });
        Ok(Committed { id, released })
    }

    /// Copies the window's held picture, if any, into its model: the
    /// damage since the model's picture, or all of it where the model's is
    /// another size. True if there was one (its buffer is then released:
    /// one `CommitCopied`). An error is the app's (its buffer no longer
    /// holds the picture).
    pub fn take_in(&mut self, shared: &mut impl SharedMemory, id: WindowId) -> Result<bool, WindowError> {
        let Some(window) = self.windows.get_mut(&id) else { return Ok(false) };
        let Some(held) = window.held.take() else { return Ok(false) };
        let Meta { width: w, height: h, format, .. } = held.meta;
        let fits = window.picture.as_ref().is_some_and(|p| (p.pixels.width(), p.pixels.height()) == (w, h) && p.format == format);
        let mut regions = std::mem::take(&mut self.regions);
        regions.clear();
        let all = [[0, 0, w, h]];
        let rects: &[[u32; 4]] = match &held.damage {
            Damage::Rects(rects, n) if fits => &rects[..*n],
            _ => &all,
        };
        for &[x, y, rw, rh] in rects {
            let source = match held.whole {
                Source::Shared { buffer, offset, stride } => Source::Shared {
                    buffer,
                    offset: offset + u64::from(y) * u64::from(stride) + u64::from(x) * format.bytes_per_pixel() as u64,
                    stride,
                },
                Source::Gpu { buffer, x: bx, y: by } => Source::Gpu { buffer, x: bx + x, y: by + y },
                Source::Inline(_) => unreachable!("refused when committed"),
            };
            regions.push(pw_proto::ap::Region { x, y, width: rw, height: rh, source });
        }
        let app = window.app;
        let result = self.apply(app, id, shared, held.meta, held.commit, &regions);
        self.regions = regions;
        result.map(|()| true)
    }

    /// Numbers a commit to the window and remembers the rows it changes:
    /// all of them for a new size or a commit that says all (`all`).
    fn number(&mut self, id: WindowId, w: u32, h: u32, all: bool, regions: &[pw_proto::ap::Region]) -> u64 {
        let window = self.windows.get_mut(&id).expect("index and windows agree");
        let size = |p: &Meta| (p.width, p.height);
        let before = window.held.as_ref().map(|h| size(&h.meta)).or(window.picture.as_ref().map(|p| (p.pixels.width(), p.pixels.height())));
        window.commits += 1;
        let number = window.commits;
        let (mut first, mut last) = (u32::MAX, 0);
        for r in regions {
            first = first.min(r.y);
            last = last.max(r.y.saturating_add(r.height).saturating_sub(1));
        }
        if all || before != Some((w, h)) || first > last {
            (first, last) = (0, h - 1);
        }
        window.history[(number % ROW_HISTORY as u64) as usize] = (number, first, last.min(h - 1));
        number
    }

    /// The rows of the window's picture changed by commits after commit
    /// `since`, in order and merged; None if those aren't all remembered
    /// (or `since` is 0), when every row should be taken as changed.
    pub fn rows_since(&self, id: WindowId, since: u64) -> Option<Vec<pw_proto::vp::RowRun>> {
        let window = self.windows.get(&id)?;
        if since == 0 || since > window.commits || window.commits - since > ROW_HISTORY as u64 {
            return None;
        }
        let mut spans = [(0u32, 0u32); ROW_HISTORY];
        let mut n = 0;
        for c in since + 1..=window.commits {
            let (at, first, last) = window.history[(c % ROW_HISTORY as u64) as usize];
            if at != c {
                return None;
            }
            spans[n] = (first, last);
            n += 1;
        }
        spans[..n].sort_unstable();
        let mut rows: Vec<pw_proto::vp::RowRun> = Vec::with_capacity(n);
        for &(first, last) in &spans[..n] {
            match rows.last_mut() {
                Some(r) if first <= r.last.saturating_add(1) => r.last = r.last.max(last),
                _ => rows.push(pw_proto::vp::RowRun { first, last }),
            }
        }
        Some(rows)
    }

    /// Decides for each held picture whether it's passed to viewers as it
    /// is (draft 38): `passed(window)`.
    pub fn set_passed(&mut self, mut passed: impl FnMut(&Window) -> bool) {
        for window in self.windows.values_mut() {
            let p = window.held.is_some() && passed(window);
            if let Some(held) = &mut window.held {
                held.passed = p;
            }
        }
    }

    /// Whether the window has a held picture not yet in its model.
    pub fn holds(&self, id: WindowId) -> bool {
        self.windows.get(&id).is_some_and(|w| w.held.is_some())
    }

    /// Applies regions in order over the window's picture.
    fn apply(
        &mut self,
        app: AppId,
        id: WindowId,
        shared: &mut impl SharedMemory,
        meta: Meta,
        number: u64,
        regions: &[pw_proto::ap::Region],
    ) -> Result<(), WindowError> {
        let Meta { width: w, height: h, format, .. } = meta;
        let bpp = format.bytes_per_pixel();
        let fits = |p: &Picture| (p.pixels.width(), p.pixels.height()) == (w, h) && p.format == format;
        for r in regions {
            if !in_bounds(r.x, r.y, r.width, r.height, w, h) {
                return Err(WindowError::RegionOutOfBounds(w, h));
            }
            let row = r.width as usize * bpp;
            match &r.source {
                Source::Inline(pixels) if pixels.len() != row * r.height as usize => {
                    return Err(WindowError::RegionSize { got: pixels.len(), expected: row * r.height as usize });
                }
                Source::Shared { stride, offset, .. }
                    if (*stride as usize) < row || offset.checked_add(u64::from(*stride) * u64::from(r.height)).is_none() =>
                {
                    return Err(WindowError::Shared(format!("stride {stride} for rows of {row} bytes")));
                }
                _ => {}
            }
        }
        let window = self.windows.get_mut(&id).expect("index and windows agree");
        let prev = window.picture.as_ref().filter(|p| fits(p));
        if prev.is_none() && !regions.iter().any(|r| (r.x, r.y, r.width, r.height) == (0, 0, w, h)) {
            return Err(WindowError::NeedsFullRegion);
        }
        // GPU regions are read off the GPU first, one slot each, in order.
        let mut slots = 0;
        for r in regions {
            if let Source::Gpu { buffer, x, y } = r.source {
                shared.stage_gpu(app, buffer, format, [x, y, r.width, r.height], slots).map_err(WindowError::Shared)?;
                slots += 1;
            }
        }
        let stride = w as usize * bpp;
        let change = |first: usize, last: usize| {
            let overlaps = |r: &&pw_proto::ap::Region| r.y as usize <= last && (r.y + r.height) as usize > first;
            if !regions.iter().any(|r| overlaps(&r)) {
                Change::Unchanged
            } else if regions.iter().any(|r| r.x == 0 && r.width == w && r.y as usize <= first && (r.y + r.height) as usize > last) {
                Change::Wholly
            } else {
                Change::Partly
            }
        };
        let fill = |first: usize, band: &mut [u8]| -> Result<(), WindowError> {
            let last = first + band.len() / stride - 1;
            let mut slot = 0;
            for r in regions {
                let staged = slot;
                if matches!(r.source, Source::Gpu { .. }) {
                    slot += 1;
                }
                if !(r.y as usize <= last && (r.y + r.height) as usize > first) {
                    continue;
                }
                let (y0, y1) = ((r.y as usize).max(first), ((r.y + r.height) as usize).min(last + 1));
                let row = r.width as usize * bpp;
                let x = r.x as usize * bpp;
                match &r.source {
                    Source::Inline(pixels) => {
                        for y in y0..y1 {
                            band[(y - first) * stride + x..][..row].copy_from_slice(&pixels[(y - r.y as usize) * row..][..row]);
                        }
                    }
                    Source::Gpu { .. } => {
                        // Staged rows are packed: one read for the run, else row by row.
                        let at = |y: usize| ((y - r.y as usize) * row) as u64;
                        if x == 0 && row == stride {
                            shared
                                .read_staged(staged, at(y0), &mut band[(y0 - first) * stride..(y1 - first) * stride])
                                .map_err(WindowError::Shared)?;
                        } else {
                            for y in y0..y1 {
                                shared
                                    .read_staged(staged, at(y), &mut band[(y - first) * stride + x..][..row])
                                    .map_err(WindowError::Shared)?;
                            }
                        }
                    }
                    Source::Shared { buffer, offset, stride: src_stride } => {
                        let at = |y: usize| offset + (y - r.y as usize) as u64 * u64::from(*src_stride);
                        if x == 0 && row == stride && *src_stride as usize == stride {
                            // Whole rows, packed both sides: one read for the run.
                            shared
                                .read(app, *buffer, at(y0), &mut band[(y0 - first) * stride..(y1 - first) * stride])
                                .map_err(WindowError::Shared)?;
                        } else {
                            for y in y0..y1 {
                                shared
                                    .read(app, *buffer, at(y), &mut band[(y - first) * stride + x..][..row])
                                    .map_err(WindowError::Shared)?;
                            }
                        }
                    }
                }
            }
            Ok(())
        };
        let pixels = Pixels::update_in(prev.map(|p| &p.pixels), w, h, &mut self.pool, change, fill)?;
        self.copied += regions.iter().map(|r| u64::from(r.width) * u64::from(r.height) * bpp as u64).sum::<u64>();
        window.picture =
            Some(Picture { pixels, scale: meta.scale, format, commit: number, input_serial: meta.input_serial, pts_us: meta.pts_us });
        Ok(())
    }

    /// Bytes of frame data copied into pictures from apps' commits so far.
    pub fn copied_bytes(&self) -> u64 {
        self.copied
    }

    /// Records the logical size, scale and states a viewer gave the window.
    pub fn configure(&mut self, id: WindowId, width: u32, height: u32, scale: f64, states: WindowStates) -> Result<&Window, WindowError> {
        if !valid_size(width, height) {
            return Err(WindowError::BadSize(width, height));
        }
        let window = self.windows.get_mut(&id).ok_or(WindowError::UnknownWindow(0))?;
        (window.width, window.height, window.scale, window.states) = (width, height, scale, states);
        Ok(window)
    }

    /// Destroys a window and the windows belonging to it (its dialogs and
    /// popups go with it); returns them, children first (a held picture's
    /// buffer then released uncopied).
    pub fn destroy(&mut self, app: AppId, local: LocalWindow) -> Result<Vec<Window>, WindowError> {
        let id = *self.index.get(&(app, local)).ok_or(WindowError::UnknownWindow(local))?;
        let mut gone = Vec::new();
        let mut stack = vec![id];
        while let Some(w) = stack.pop() {
            gone.push(w);
            stack.extend(self.windows.values().filter(|c| c.parent == w).map(|c| c.id));
        }
        gone.reverse();
        let mut removed = Vec::with_capacity(gone.len());
        for w in &gone {
            if let Some(window) = self.windows.remove(w) {
                self.index.remove(&(window.app, window.local));
                removed.push(window);
            }
        }
        Ok(removed)
    }

    /// Removes every window of an app that went away.
    pub fn remove_app(&mut self, app: AppId) -> Vec<WindowId> {
        let ids: Vec<WindowId> = self.windows.values().filter(|w| w.app == app).map(|w| w.id).collect();
        for id in &ids {
            if let Some(w) = self.windows.remove(id) {
                self.index.remove(&(app, w.local));
            }
        }
        ids
    }

    pub fn get(&self, id: WindowId) -> Option<&Window> {
        self.windows.get(&id)
    }

    /// Windows in creation order.
    pub fn iter(&self) -> impl Iterator<Item = &Window> {
        self.windows.values()
    }

    fn find_mut(&mut self, app: AppId, local: LocalWindow) -> Result<&mut Window, WindowError> {
        let id = self.index.get(&(app, local)).ok_or(WindowError::UnknownWindow(local))?;
        Ok(self.windows.get_mut(id).expect("index and windows agree"))
    }
}

fn in_bounds(x: u32, y: u32, width: u32, height: u32, w: u32, h: u32) -> bool {
    width > 0 && height > 0 && x.checked_add(width).is_some_and(|e| e <= w) && y.checked_add(height).is_some_and(|e| e <= h)
}

fn valid_size(width: u32, height: u32) -> bool {
    (1..=MAX_DIMENSION).contains(&width) && (1..=MAX_DIMENSION).contains(&height)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new(window: LocalWindow, title: impl Into<String>, width: u32, height: u32) -> NewWindow {
        NewWindow { window, title: title.into(), width, height, ..Default::default() }
    }
    use bytes::Bytes;
    use proptest::prelude::*;
    use pw_proto::ap::Region;

    const APP: AppId = AppId(1);

    #[test]
    fn windows_per_app_and_in_all_have_limits() {
        let mut w = Windows::with_limits(WindowLimits { per_app: 2, total: 3 });
        let (a, b) = (AppId(1), AppId(2));
        w.create(a, new(1, "a1", 4, 4)).unwrap();
        w.create(a, new(2, "a2", 4, 4)).unwrap();
        assert!(matches!(w.create(a, new(3, "a3", 4, 4)), Err(WindowError::TooMany { limit: 2, .. })));
        w.create(b, new(1, "b1", 4, 4)).expect("another app has its own allowance");
        assert!(matches!(w.create(b, new(2, "b2", 4, 4)), Err(WindowError::TooMany { limit: 3, .. })), "the session's");
        w.destroy(a, 1).unwrap();
        w.create(b, new(2, "b2", 4, 4)).expect("room again");
    }

    fn region(x: u32, y: u32, width: u32, height: u32, value: u8) -> Region {
        Region { x, y, width, height, source: Source::Inline(Bytes::from(vec![value; (width * height * 4) as usize])) }
    }

    /// Shared buffers as plain vectors.
    #[derive(Default)]
    struct Buffers(BTreeMap<BufferId, Vec<u8>>);

    impl SharedMemory for Buffers {
        fn read(&mut self, _: AppId, buffer: BufferId, offset: u64, dst: &mut [u8]) -> Result<(), String> {
            let b = self.0.get(&buffer).ok_or("unknown buffer")?;
            let src = b.get(offset as usize..offset as usize + dst.len()).ok_or("read past the end")?;
            dst.copy_from_slice(src);
            Ok(())
        }
    }

    fn commit(width: u32, height: u32, regions: Vec<Region>) -> Commit {
        Commit { whole: None, window: 1, width, height, scale: 1.0, format: PixelFormat::Bgrx8888, regions, input_serial: 0, pts_us: 0 }
    }

    #[test]
    fn commits_replace_only_their_regions() {
        let mut windows = Windows::default();
        let id = windows.create(APP, new(1, "Paint", 4, 40)).unwrap();
        assert_eq!(
            windows.commit(APP, &mut NoSharedMemory, &commit(4, 40, vec![region(1, 1, 1, 1, 9)])),
            Err(WindowError::NeedsFullRegion)
        );
        windows.commit(APP, &mut NoSharedMemory, &commit(4, 40, vec![region(0, 0, 4, 40, 1)])).unwrap();
        let first = windows.get(id).unwrap().picture.clone().unwrap();
        windows.commit(APP, &mut NoSharedMemory, &commit(4, 40, vec![region(1, 20, 2, 1, 7)])).unwrap();
        let second = windows.get(id).unwrap().picture.clone().unwrap();
        assert!(second.commit > first.commit, "numbered in order");
        assert_eq!(second.pixels.row(20), &[1, 1, 1, 1, 7, 7, 7, 7, 7, 7, 7, 7, 1, 1, 1, 1]);
        assert!(second.pixels.shares_row(&first.pixels, 0), "untouched bands are shared");
        assert!(!second.pixels.shares_row(&first.pixels, 20));
    }

    #[test]
    fn bad_requests_are_refused() {
        let mut windows = Windows::default();
        windows.create(APP, new(1, String::new(), 4, 4)).unwrap();
        assert_eq!(windows.create(APP, new(1, String::new(), 4, 4)), Err(WindowError::DuplicateWindow(1)));
        assert_eq!(windows.create(APP, new(2, String::new(), 0, 4)), Err(WindowError::BadSize(0, 4)));
        assert_eq!(
            windows.commit(APP, &mut NoSharedMemory, &commit(4, 4, vec![region(3, 0, 2, 1, 0)])),
            Err(WindowError::RegionOutOfBounds(4, 4))
        );
        let mut short = region(0, 0, 4, 4, 0);
        short.source = Source::Inline(Bytes::from_static(&[0; 3]));
        assert_eq!(
            windows.commit(APP, &mut NoSharedMemory, &commit(4, 4, vec![short])),
            Err(WindowError::RegionSize { got: 3, expected: 64 })
        );
        assert_eq!(
            windows.commit(AppId(2), &mut NoSharedMemory, &commit(4, 4, vec![region(0, 0, 4, 4, 0)])),
            Err(WindowError::UnknownWindow(1))
        );
        assert_eq!(windows.remove_app(APP), vec![1]);
        assert_eq!(windows.iter().count(), 0);
    }

    /// GPU buffers as images (BGRX, `width` pixels a row), staged by copying.
    #[derive(Default)]
    struct Gpu {
        images: BTreeMap<BufferId, (u32, Vec<u8>)>,
        staged: Vec<Vec<u8>>,
    }

    impl SharedMemory for Gpu {
        fn read(&mut self, _: AppId, buffer: BufferId, _: u64, _: &mut [u8]) -> Result<(), String> {
            Err(format!("{buffer} is a GPU buffer"))
        }

        fn stage_gpu(&mut self, _: AppId, buffer: BufferId, format: PixelFormat, rect: [u32; 4], slot: usize) -> Result<(), String> {
            let (width, image) = self.images.get(&buffer).ok_or("unknown buffer")?;
            let [x, y, w, h] = rect.map(|v| v as usize);
            let width = *width as usize;
            if format != PixelFormat::Bgrx8888 || x + w > width || (y + h) * width * 4 > image.len() {
                return Err("outside the image".into());
            }
            if slot == 0 {
                self.staged.clear();
            }
            assert_eq!(slot, self.staged.len(), "slots in order");
            self.staged.push((y..y + h).flat_map(|row| image[(row * width + x) * 4..][..w * 4].to_vec()).collect());
            Ok(())
        }

        fn read_staged(&mut self, slot: usize, offset: u64, dst: &mut [u8]) -> Result<(), String> {
            let staged = self.staged.get(slot).ok_or("nothing staged")?;
            dst.copy_from_slice(staged.get(offset as usize..offset as usize + dst.len()).ok_or("past the end")?);
            Ok(())
        }
    }

    #[test]
    fn gpu_pixels_are_staged_then_read() {
        let mut windows = Windows::default();
        let id = windows.create(APP, new(1, String::new(), 4, 40)).unwrap();
        // An 8x40 image whose rows are their number; the window is its right half.
        let image: Vec<u8> = (0..40 * 32).map(|i| (i / 32) as u8).collect();
        let mut gpu = Gpu { images: BTreeMap::from([(3, (8, image))]), ..Gpu::default() };
        let whole = Region { x: 0, y: 0, width: 4, height: 40, source: Source::Gpu { buffer: 3, x: 4, y: 0 } };
        windows.commit(APP, &mut gpu, &commit(4, 40, vec![whole])).unwrap();
        assert_eq!(windows.get(id).unwrap().picture.as_ref().unwrap().pixels.row(30), &[30; 16]);
        // Two regions of the buffer in one commit, with an inline one between.
        gpu.images.get_mut(&3).unwrap().1[(20 * 8 + 5) * 4..(20 * 8 + 7) * 4].fill(99);
        gpu.images.get_mut(&3).unwrap().1[(39 * 8 + 4) * 4..(39 * 8 + 8) * 4].fill(77);
        let regions = vec![
            Region { x: 1, y: 20, width: 2, height: 1, source: Source::Gpu { buffer: 3, x: 5, y: 20 } },
            region(0, 0, 1, 1, 5),
            Region { x: 0, y: 39, width: 4, height: 1, source: Source::Gpu { buffer: 3, x: 4, y: 39 } },
        ];
        windows.commit(APP, &mut gpu, &commit(4, 40, regions)).unwrap();
        let pixels = &windows.get(id).unwrap().picture.as_ref().unwrap().pixels;
        assert_eq!(pixels.row(20), &[20, 20, 20, 20, 99, 99, 99, 99, 99, 99, 99, 99, 20, 20, 20, 20]);
        assert_eq!(pixels.row(39), &[77; 16]);
        assert_eq!(&pixels.row(0)[..8], &[5, 5, 5, 5, 0, 0, 0, 0]);
        // Outside the image, or a buffer it doesn't know: refused.
        for source in [Source::Gpu { buffer: 3, x: 6, y: 0 }, Source::Gpu { buffer: 4, x: 0, y: 0 }] {
            let r = Region { x: 0, y: 0, width: 4, height: 1, source };
            assert!(matches!(windows.commit(APP, &mut gpu, &commit(4, 40, vec![r])), Err(WindowError::Shared(_))));
        }
        let r = Region { x: 0, y: 0, width: 4, height: 1, source: Source::Gpu { buffer: 3, x: 0, y: 0 } };
        assert!(windows.commit(APP, &mut NoSharedMemory, &commit(4, 40, vec![r])).is_err(), "a host that reads no GPU buffers");
    }

    #[test]
    fn shared_pixels_are_read_in_place() {
        let mut windows = Windows::default();
        let id = windows.create(APP, new(1, String::new(), 4, 40)).unwrap();
        // The app's buffer: 4x40 pixels with a 32-byte stride (padding after each row).
        let buffer: Vec<u8> = (0..40 * 32).map(|i| (i / 32) as u8).collect();
        let mut shared = Buffers(BTreeMap::from([(7, buffer)]));
        let whole = Region { x: 0, y: 0, width: 4, height: 40, source: Source::Shared { buffer: 7, offset: 0, stride: 32 } };
        windows.commit(APP, &mut shared, &commit(4, 40, vec![whole])).unwrap();
        let first = windows.get(id).unwrap().picture.clone().unwrap();
        assert_eq!(first.pixels.row(5), &[5; 16]);
        // Two pixels of row 20, from wherever the app says they are.
        shared.0.get_mut(&7).unwrap()[20 * 32 + 4..20 * 32 + 12].fill(99);
        let part = Region { x: 1, y: 20, width: 2, height: 1, source: Source::Shared { buffer: 7, offset: 20 * 32 + 4, stride: 32 } };
        windows.commit(APP, &mut shared, &commit(4, 40, vec![part])).unwrap();
        let second = windows.get(id).unwrap().picture.clone().unwrap();
        assert_eq!(&second.pixels.row(20)[..12], &[20, 20, 20, 20, 99, 99, 99, 99, 99, 99, 99, 99]);
        assert!(second.pixels.shares_row(&first.pixels, 0));
        // Reading past the end, or a buffer that isn't there, refuses the commit.
        let past = Region { x: 0, y: 39, width: 4, height: 1, source: Source::Shared { buffer: 7, offset: 40 * 32, stride: 32 } };
        assert!(matches!(windows.commit(APP, &mut shared, &commit(4, 40, vec![past])), Err(WindowError::Shared(_))));
        let missing = Region { x: 0, y: 0, width: 1, height: 1, source: Source::Shared { buffer: 8, offset: 0, stride: 4 } };
        assert!(matches!(windows.commit(APP, &mut shared, &commit(4, 40, vec![missing])), Err(WindowError::Shared(_))));
        let narrow = Region { x: 0, y: 0, width: 4, height: 1, source: Source::Shared { buffer: 7, offset: 0, stride: 8 } };
        assert!(matches!(windows.commit(APP, &mut shared, &commit(4, 40, vec![narrow])), Err(WindowError::Shared(_))));
    }

    /// Draft 38: a whole-buffer commit is held, not copied, until taken in;
    /// then its damage is read from the buffer, or all of it on a window's
    /// first picture or a new size. One replaced before then is released
    /// uncopied, its damage carried over.
    #[test]
    fn whole_buffer_commits_are_held_until_taken_in() {
        let mut windows = Windows::default();
        let id = windows.create(APP, new(1, String::new(), 4, 40)).unwrap();
        // Rows hold their number; 32-byte stride from offset 64.
        let buffer: Vec<u8> = (0..64).map(|_| 0xee).chain((0..40 * 32).map(|i| (i / 32) as u8)).collect();
        let mut shared = Buffers(BTreeMap::from([(7, buffer)]));
        let whole = Source::Shared { buffer: 7, offset: 64, stride: 32 };
        let commit_whole = |width, height, damage: &[[u32; 4]]| {
            let regions = Commit::whole_regions(&whole, PixelFormat::Bgrx8888, width, height, damage.iter().copied()).unwrap();
            Commit { whole: Some(whole.clone()), ..commit(width, height, regions) }
        };
        let released = |c: Result<Committed, WindowError>| c.unwrap().released;
        // Held: nothing copied, nothing released, no picture yet.
        assert_eq!(released(windows.commit(APP, &mut shared, &commit_whole(4, 40, &[[1, 1, 1, 1]]))), 0);
        assert_eq!((windows.copied_bytes(), windows.holds(id)), (0, true));
        assert!(windows.get(id).unwrap().picture.is_none());
        // Taken in: all of it, though one pixel was damaged.
        assert!(windows.take_in(&mut shared, id).unwrap());
        assert!(!windows.take_in(&mut shared, id).unwrap(), "once");
        let first = windows.get(id).unwrap().picture.clone().unwrap();
        assert_eq!((first.pixels.row(0), first.pixels.row(39)), (&[0; 16][..], &[39; 16][..]));
        assert_eq!(windows.copied_bytes(), 4 * 40 * 4);
        // Two commits before it's needed: the first released uncopied, both damages read.
        let buf = |shared: &mut Buffers, row: usize, v: u8| shared.0.get_mut(&7).unwrap()[64 + row * 32..][..16].fill(v);
        buf(&mut shared, 20, 99);
        assert_eq!(released(windows.commit(APP, &mut shared, &commit_whole(4, 40, &[[0, 20, 4, 1]]))), 0);
        buf(&mut shared, 10, 97);
        buf(&mut shared, 30, 98);
        assert_eq!(released(windows.commit(APP, &mut shared, &commit_whole(4, 40, &[[0, 10, 4, 1]]))), 1);
        assert_eq!(windows.copied_bytes(), 4 * 40 * 4, "the replaced one copied nothing");
        assert!(windows.take_in(&mut shared, id).unwrap());
        let second = windows.get(id).unwrap().picture.clone().unwrap();
        assert_eq!((second.pixels.row(10), second.pixels.row(20), second.pixels.row(30)), (&[97; 16][..], &[99; 16][..], &[30; 16][..]));
        assert_eq!(windows.copied_bytes(), 4 * 40 * 4 + 32);
        assert!(second.pixels.shares_row(&first.pixels, 39));
        // Past HELD_DAMAGE rectangles, all of it.
        let many = [[0, 0, 1, 1]; HELD_DAMAGE + 1];
        windows.commit(APP, &mut shared, &commit_whole(4, 40, &many)).unwrap();
        windows.take_in(&mut shared, id).unwrap();
        assert_eq!(windows.get(id).unwrap().picture.as_ref().unwrap().pixels.row(30), &[98; 16]);
        assert_eq!(windows.copied_bytes(), 2 * 4 * 40 * 4 + 32);
        // No damage: all of it.
        buf(&mut shared, 35, 96);
        windows.commit(APP, &mut shared, &Commit { regions: vec![], ..commit_whole(4, 40, &[]) }).unwrap();
        windows.take_in(&mut shared, id).unwrap();
        assert_eq!(windows.get(id).unwrap().picture.as_ref().unwrap().pixels.row(35), &[96; 16]);
        // A commit with regions takes the held picture in first, then
        // releases both (one names a buffer), in order.
        windows.commit(APP, &mut shared, &commit_whole(4, 40, &[[0, 5, 4, 1]])).unwrap();
        let part = Region { x: 0, y: 6, width: 4, height: 1, source: Source::Shared { buffer: 7, offset: 64 + 6 * 32, stride: 32 } };
        assert_eq!(released(windows.commit(APP, &mut shared, &commit(4, 40, vec![part]))), 2);
        assert!(!windows.holds(id));
        // A new size: all of it again, whatever the damage.
        windows.commit(APP, &mut shared, &commit_whole(4, 20, &[[0, 0, 1, 1]])).unwrap();
        windows.take_in(&mut shared, id).unwrap();
        let third = windows.get(id).unwrap().picture.clone().unwrap();
        assert_eq!((third.pixels.height(), third.pixels.row(19)), (20, &[19; 16][..]));
        // Checked when committed: a buffer too short for the picture, or damage outside it.
        shared.0.get_mut(&7).unwrap().truncate(64 + 39 * 32 + 15);
        assert!(matches!(windows.commit(APP, &mut shared, &commit_whole(4, 40, &[])), Err(WindowError::Shared(_))));
        let mut outside = commit_whole(4, 20, &[]);
        outside.regions = vec![Region { x: 2, y: 0, width: 4, height: 1, source: whole.clone() }];
        assert_eq!(windows.commit(APP, &mut shared, &outside), Err(WindowError::RegionOutOfBounds(4, 20)));
    }

    /// Draft 38's passed frames: the rows changed since a commit, merged;
    /// all of them across a new size; unknown past ROW_HISTORY commits.
    #[test]
    fn rows_changed_since_a_commit_are_remembered() {
        use pw_proto::vp::RowRun;
        let mut windows = Windows::default();
        let id = windows.create(APP, new(1, String::new(), 4, 40)).unwrap();
        let rows = |v: &[(u32, u32)]| Some(v.iter().map(|&(first, last)| RowRun { first, last }).collect::<Vec<_>>());
        windows.commit(APP, &mut NoSharedMemory, &commit(4, 40, vec![region(0, 0, 4, 40, 0)])).unwrap();
        assert_eq!(windows.rows_since(id, 0), None, "a viewer with nothing: all of it");
        windows.commit(APP, &mut NoSharedMemory, &commit(4, 40, vec![region(1, 10, 1, 2, 1), region(0, 30, 4, 1, 1)])).unwrap();
        assert_eq!(windows.rows_since(id, 1), rows(&[(10, 30)]), "a commit's span");
        assert_eq!(windows.rows_since(id, 2), rows(&[]), "nothing since the latest");
        windows.commit(APP, &mut NoSharedMemory, &commit(4, 40, vec![region(0, 5, 4, 2, 2)])).unwrap();
        windows.commit(APP, &mut NoSharedMemory, &commit(4, 40, vec![region(0, 7, 4, 1, 2)])).unwrap();
        assert_eq!(windows.rows_since(id, 2), rows(&[(5, 7)]), "adjacent spans merged");
        assert_eq!(windows.rows_since(id, 1), rows(&[(5, 7), (10, 30)]), "apart ones kept apart, in order");
        // A new size: every row of it, whatever the damage says.
        let whole = Source::Shared { buffer: 7, offset: 0, stride: 16 };
        let regions = Commit::whole_regions(&whole, PixelFormat::Bgrx8888, 4, 20, std::iter::once([0, 3, 4, 1])).unwrap();
        let mut shared = Buffers(BTreeMap::from([(7, vec![3; 4 * 20 * 4])]));
        windows.commit(APP, &mut shared, &Commit { whole: Some(whole), ..commit(4, 20, regions) }).unwrap();
        windows.commit(APP, &mut shared, &commit(4, 20, vec![region(0, 2, 4, 1, 3)])).unwrap();
        assert_eq!(windows.rows_since(id, 4), rows(&[(0, 19)]));
        assert_eq!(windows.rows_since(id, 5), rows(&[(2, 2)]));
        // Older than the history: unknown.
        for _ in 0..ROW_HISTORY {
            windows.commit(APP, &mut NoSharedMemory, &commit(4, 20, vec![region(0, 1, 4, 1, 4)])).unwrap();
        }
        assert_eq!(windows.rows_since(id, 6), rows(&[(1, 1)]), "{ROW_HISTORY} commits ago: still known");
        assert_eq!(windows.rows_since(id, 5), None, "one more: not");
    }

    #[test]
    fn steady_commits_reuse_band_buffers() {
        let mut windows = Windows::default();
        windows.create(APP, new(1, String::new(), 64, 64)).unwrap();
        windows.commit(APP, &mut NoSharedMemory, &commit(64, 64, vec![region(0, 0, 64, 64, 0)])).unwrap();
        for v in 1..50 {
            windows.commit(APP, &mut NoSharedMemory, &commit(64, 64, vec![region(0, 0, 64, 64, v)])).unwrap();
        }
        // Two pictures' worth at most (the current one and the one being built).
        assert!(windows.pool.made() <= 8, "{} band buffers made", windows.pool.made());
    }

    proptest! {
        /// Whatever regions an app sends, the picture equals painting them in
        /// order onto a plain buffer.
        #[test]
        fn pictures_match_a_reference_painter(
            ops in prop::collection::vec((0u32..20, 0u32..50, 1u32..20, 1u32..50, any::<u8>(), any::<bool>()), 1..15)
        ) {
            let (w, h) = (20u32, 50u32);
            let mut windows = Windows::default();
            let id = windows.create(APP, new(1, String::new(), w, h)).unwrap();
            let mut reference = vec![0u8; (w * h * 4) as usize];
            windows.commit(APP, &mut NoSharedMemory, &commit(w, h, vec![region(0, 0, w, h, 0)])).unwrap();
            for (x, y, rw, rh, v, from_shared) in ops {
                let (rw, rh) = (rw.min(w - x), rh.min(h - y));
                // The same rectangle inline, or in a padded shared buffer.
                let (r, mut shared) = if from_shared {
                    let stride = rw * 4 + 12;
                    let r = Region { x, y, width: rw, height: rh, source: Source::Shared { buffer: 1, offset: 8, stride } };
                    (r, Buffers(BTreeMap::from([(1, vec![v; (8 + stride * rh) as usize])])))
                } else {
                    (region(x, y, rw, rh, v), Buffers::default())
                };
                windows.commit(APP, &mut shared, &commit(w, h, vec![r])).unwrap();
                for yy in y..y + rh {
                    for xx in x..x + rw {
                        let at = ((yy * w + xx) * 4) as usize;
                        reference[at..at + 4].fill(v);
                    }
                }
            }
            prop_assert_eq!(windows.get(id).unwrap().picture.as_ref().unwrap().pixels.to_packed(), reference);
        }

        /// Draft 38: an app drawing into three buffers in turn, each changed
        /// from its latest picture only where it says (and reused only once
        /// released), whatever it commits and whenever the host takes the
        /// picture in: the model then is the app's latest picture, and
        /// releases come no faster than its commits naming buffers.
        #[test]
        fn held_pictures_taken_in_are_the_apps_latest(
            ops in prop::collection::vec(
                (prop::collection::vec((0u32..8, 0u32..8, 1u32..8, 1u32..8), 0..20), any::<u8>(), 0u8..4),
                1..30,
            )
        ) {
            let (w, h) = (8u32, 8u32);
            let stride = w * 4;
            let mut windows = Windows::default();
            let id = windows.create(APP, new(1, String::new(), w, h)).unwrap();
            let mut shared = Buffers(BTreeMap::from([(1, vec![0; 256]), (2, vec![0; 256]), (3, vec![0; 256])]));
            let mut latest = vec![0u8; 256];
            // Buffers not yet released, in commit order (0: an inline commit's place).
            let mut in_flight: std::collections::VecDeque<BufferId> = Default::default();
            let release = |in_flight: &mut std::collections::VecDeque<BufferId>, n: u32| -> Result<(), TestCaseError> {
                for _ in 0..n {
                    prop_assert!(in_flight.pop_front().is_some(), "a release for no commit");
                }
                Ok(())
            };
            for (damage, v, op) in ops {
                let damage: Vec<[u32; 4]> = damage.into_iter().map(|(x, y, rw, rh)| [x, y, rw.min(w - x), rh.min(h - y)]).collect();
                // What the app draws, for a commit.
                for &[x, y, rw, rh] in damage.iter().filter(|_| op != 0) {
                    for row in y..y + rh {
                        latest[(row * stride + x * 4) as usize..][..(rw * 4) as usize].fill(v);
                    }
                }
                match op {
                    // The host reads the picture.
                    0 => {
                        let had = windows.holds(id);
                        prop_assert_eq!(windows.take_in(&mut shared, id).unwrap(), had);
                        release(&mut in_flight, u32::from(had))?;
                        if let Some(p) = &windows.get(id).unwrap().picture {
                            prop_assert_eq!(p.pixels.to_packed(), latest.clone());
                        }
                    }
                    // An inline commit of the damage (all of it the first time).
                    1 => {
                        let first = windows.get(id).unwrap().picture.is_none() && !windows.holds(id);
                        let rects = if first || damage.is_empty() { vec![[0, 0, w, h]] } else { damage };
                        let regions = rects
                            .iter()
                            .map(|&[x, y, rw, rh]| {
                                let px: Vec<u8> = (y..y + rh).flat_map(|row| latest[(row * stride + x * 4) as usize..][..(rw * 4) as usize].to_vec()).collect();
                                Region { x, y, width: rw, height: rh, source: Source::Inline(Bytes::from(px)) }
                            })
                            .collect();
                        let c = windows.commit(APP, &mut shared, &commit(w, h, regions)).unwrap();
                        release(&mut in_flight, c.released)?;
                        prop_assert_eq!(windows.get(id).unwrap().picture.as_ref().unwrap().pixels.to_packed(), latest.clone());
                    }
                    // A whole-buffer commit from a buffer that's free.
                    _ => {
                        let Some(buffer) = (1..=3).find(|b| !in_flight.contains(b)) else { continue };
                        shared.0.insert(buffer, latest.clone());
                        let whole = Source::Shared { buffer, offset: 0, stride };
                        let regions = Commit::whole_regions(&whole, PixelFormat::Bgrx8888, w, h, damage.iter().copied()).unwrap();
                        in_flight.push_back(buffer);
                        let c = windows.commit(APP, &mut shared, &Commit { whole: Some(whole), ..commit(w, h, regions) }).unwrap();
                        release(&mut in_flight, c.released)?;
                    }
                }
            }
            windows.take_in(&mut shared, id).unwrap();
            if let Some(p) = &windows.get(id).unwrap().picture {
                prop_assert_eq!(p.pixels.to_packed(), latest);
            }
        }
    }

    #[test]
    fn children_need_a_parent_and_go_with_it() {
        let mut windows = Windows::default();
        let main = windows.create(APP, new(1, "main", 4, 4)).unwrap();
        let dialog = NewWindow {
            window: 2,
            width: 4,
            height: 4,
            role: WindowRole::Dialog,
            parent: 1,
            offset: Some((5.0, 6.0)),
            ..Default::default()
        };
        let d = windows.create(APP, dialog).unwrap();
        assert_eq!(windows.get(d).unwrap().parent, main);
        let orphan = NewWindow { window: 3, width: 4, height: 4, parent: 9, ..Default::default() };
        assert_eq!(windows.create(APP, orphan), Err(WindowError::UnknownParent(3, 9)));
        let popup = NewWindow { window: 4, width: 4, height: 4, role: WindowRole::Popup, parent: 2, ..Default::default() };
        let p = windows.create(APP, popup).unwrap();
        assert_eq!(windows.destroy(APP, 1).unwrap().iter().map(|w| w.id).collect::<Vec<_>>(), vec![p, d, main], "children first");
        assert_eq!(windows.iter().count(), 0);
    }
}
