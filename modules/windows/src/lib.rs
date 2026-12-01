//! The window model: every app's windows, with their titles, logical sizes
//! and latest pictures. Commits replace only the regions an app sends; the
//! rest of the picture is shared with the previous one (`pw_frame::Pixels`).
//!
//! Pure: apps' messages come in as values, and results go out as values.

use std::collections::BTreeMap;

use pw_frame::Pixels;
use pw_proto::{
    ap::{Commit, LocalWindow},
    common::PixelFormat,
    vp::WindowId,
};

/// The largest width or height of a window's buffer, in pixels.
pub const MAX_DIMENSION: u32 = 16384;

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
}

#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    pub id: WindowId,
    pub app: AppId,
    /// The app's own number for the window.
    pub local: LocalWindow,
    pub title: String,
    /// Logical size: what the app asked for, or what a viewer last configured.
    pub width: u32,
    pub height: u32,
    pub picture: Option<Picture>,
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
}

#[derive(Debug, Default)]
pub struct Windows {
    windows: BTreeMap<WindowId, Window>,
    index: BTreeMap<(AppId, LocalWindow), WindowId>,
    last_id: WindowId,
}

impl Windows {
    pub fn create(&mut self, app: AppId, local: LocalWindow, title: String, width: u32, height: u32) -> Result<WindowId, WindowError> {
        if self.index.contains_key(&(app, local)) {
            return Err(WindowError::DuplicateWindow(local));
        }
        if !valid_size(width, height) {
            return Err(WindowError::BadSize(width, height));
        }
        self.last_id += 1;
        let id = self.last_id;
        self.index.insert((app, local), id);
        self.windows.insert(id, Window { id, app, local, title, width, height, picture: None });
        Ok(id)
    }

    pub fn set_title(&mut self, app: AppId, local: LocalWindow, title: String) -> Result<WindowId, WindowError> {
        let window = self.find_mut(app, local)?;
        window.title = title;
        Ok(window.id)
    }

    /// Applies a commit: regions in order over the previous picture.
    pub fn commit(&mut self, app: AppId, commit: &Commit) -> Result<WindowId, WindowError> {
        let (w, h) = (commit.width, commit.height);
        if !valid_size(w, h) {
            return Err(WindowError::BadSize(w, h));
        }
        let bpp = commit.format.bytes_per_pixel();
        for r in &commit.regions {
            if r.width == 0
                || r.height == 0
                || r.x.checked_add(r.width).is_none_or(|e| e > w)
                || r.y.checked_add(r.height).is_none_or(|e| e > h)
            {
                return Err(WindowError::RegionOutOfBounds(w, h));
            }
            let expected = r.width as usize * r.height as usize * bpp;
            if r.pixels.len() != expected {
                return Err(WindowError::RegionSize { got: r.pixels.len(), expected });
            }
        }
        let window = self.find_mut(app, commit.window)?;
        let prev = window.picture.as_ref().filter(|p| (p.pixels.width(), p.pixels.height()) == (w, h) && p.format == commit.format);
        if prev.is_none() && !commit.regions.iter().any(|r| (r.x, r.y, r.width, r.height) == (0, 0, w, h)) {
            return Err(WindowError::NeedsFullRegion);
        }
        let regions = &commit.regions;
        let pixels = Pixels::update(
            prev.map(|p| &p.pixels),
            w,
            h,
            |first, last| regions.iter().any(|r| r.y as usize <= last && (r.y + r.height) as usize > first),
            |y, row| {
                for r in regions.iter().filter(|r| (r.y as usize..(r.y + r.height) as usize).contains(&y)) {
                    let stride = r.width as usize * bpp;
                    let src = &r.pixels[(y - r.y as usize) * stride..][..stride];
                    row[r.x as usize * bpp..][..stride].copy_from_slice(src);
                }
            },
        );
        let commit_count = window.picture.as_ref().map_or(0, |p| p.commit) + 1;
        window.picture =
            Some(Picture { pixels, scale: commit.scale, format: commit.format, commit: commit_count, input_serial: commit.input_serial });
        Ok(window.id)
    }

    /// Records the logical size a viewer gave the window.
    pub fn configure(&mut self, id: WindowId, width: u32, height: u32) -> Result<&Window, WindowError> {
        if !valid_size(width, height) {
            return Err(WindowError::BadSize(width, height));
        }
        let window = self.windows.get_mut(&id).ok_or(WindowError::UnknownWindow(0))?;
        (window.width, window.height) = (width, height);
        Ok(window)
    }

    pub fn destroy(&mut self, app: AppId, local: LocalWindow) -> Result<WindowId, WindowError> {
        let id = self.index.remove(&(app, local)).ok_or(WindowError::UnknownWindow(local))?;
        self.windows.remove(&id);
        Ok(id)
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

fn valid_size(width: u32, height: u32) -> bool {
    (1..=MAX_DIMENSION).contains(&width) && (1..=MAX_DIMENSION).contains(&height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use proptest::prelude::*;
    use pw_proto::ap::Region;

    const APP: AppId = AppId(1);

    fn region(x: u32, y: u32, width: u32, height: u32, value: u8) -> Region {
        Region { x, y, width, height, pixels: Bytes::from(vec![value; (width * height * 4) as usize]) }
    }

    fn commit(width: u32, height: u32, regions: Vec<Region>) -> Commit {
        Commit { window: 1, width, height, scale: 1.0, format: PixelFormat::Bgrx8888, regions, input_serial: 0 }
    }

    #[test]
    fn commits_replace_only_their_regions() {
        let mut windows = Windows::default();
        let id = windows.create(APP, 1, "Paint".into(), 4, 40).unwrap();
        assert_eq!(windows.commit(APP, &commit(4, 40, vec![region(1, 1, 1, 1, 9)])), Err(WindowError::NeedsFullRegion));
        windows.commit(APP, &commit(4, 40, vec![region(0, 0, 4, 40, 1)])).unwrap();
        let first = windows.get(id).unwrap().picture.clone().unwrap();
        windows.commit(APP, &commit(4, 40, vec![region(1, 20, 2, 1, 7)])).unwrap();
        let second = windows.get(id).unwrap().picture.clone().unwrap();
        assert_eq!(second.commit, 2);
        assert_eq!(second.pixels.row(20), &[1, 1, 1, 1, 7, 7, 7, 7, 7, 7, 7, 7, 1, 1, 1, 1]);
        assert!(second.pixels.shares_row(&first.pixels, 0), "untouched bands are shared");
        assert!(!second.pixels.shares_row(&first.pixels, 20));
    }

    #[test]
    fn bad_requests_are_refused() {
        let mut windows = Windows::default();
        windows.create(APP, 1, String::new(), 4, 4).unwrap();
        assert_eq!(windows.create(APP, 1, String::new(), 4, 4), Err(WindowError::DuplicateWindow(1)));
        assert_eq!(windows.create(APP, 2, String::new(), 0, 4), Err(WindowError::BadSize(0, 4)));
        assert_eq!(windows.commit(APP, &commit(4, 4, vec![region(3, 0, 2, 1, 0)])), Err(WindowError::RegionOutOfBounds(4, 4)));
        let mut short = region(0, 0, 4, 4, 0);
        short.pixels = Bytes::from_static(&[0; 3]);
        assert_eq!(windows.commit(APP, &commit(4, 4, vec![short])), Err(WindowError::RegionSize { got: 3, expected: 64 }));
        assert_eq!(windows.commit(AppId(2), &commit(4, 4, vec![region(0, 0, 4, 4, 0)])), Err(WindowError::UnknownWindow(1)));
        assert_eq!(windows.remove_app(APP), vec![1]);
        assert_eq!(windows.iter().count(), 0);
    }

    proptest! {
        /// Whatever regions an app sends, the picture equals painting them in
        /// order onto a plain buffer.
        #[test]
        fn pictures_match_a_reference_painter(
            ops in prop::collection::vec((0u32..20, 0u32..50, 1u32..20, 1u32..50, any::<u8>()), 1..15)
        ) {
            let (w, h) = (20u32, 50u32);
            let mut windows = Windows::default();
            let id = windows.create(APP, 1, String::new(), w, h).unwrap();
            let mut reference = vec![0u8; (w * h * 4) as usize];
            windows.commit(APP, &commit(w, h, vec![region(0, 0, w, h, 0)])).unwrap();
            for (x, y, rw, rh, v) in ops {
                let (rw, rh) = (rw.min(w - x), rh.min(h - y));
                windows.commit(APP, &commit(w, h, vec![region(x, y, rw, rh, v)])).unwrap();
                for yy in y..y + rh {
                    for xx in x..x + rw {
                        let at = ((yy * w + xx) * 4) as usize;
                        reference[at..at + 4].fill(v);
                    }
                }
            }
            prop_assert_eq!(windows.get(id).unwrap().picture.as_ref().unwrap().pixels.to_packed(), reference);
        }
    }
}
