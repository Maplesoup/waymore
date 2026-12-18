//! Windows' icons (draft 45) for bridged apps, which name their icons
//! rather than draw them: the icon a toplevel's app's `.desktop` file
//! names (found by its app id, or a file whose `StartupWMClass` is it),
//! found as PNGs in the hicolor theme's fixed sizes or `pixmaps`, the
//! sizes nearest 16, 32, 48 and 256 kept. Scalable (SVG) icons aren't
//! drawn. See docs/design/window-icons.md.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use pw_libap::IconImage;

/// The sizes viewers show icons at (logical pixels): title bars, taskbars,
/// window lists, Alt+Tab at high density.
const WANTED: [u32; 4] = [16, 32, 48, 256];
/// The theme's fixed sizes looked for.
const SIZES: [u32; 9] = [16, 22, 24, 32, 48, 64, 96, 128, 256];
/// The most app ids whose icons are kept; past it the cache starts again.
const MAX_CACHED: usize = 256;
/// The largest `.desktop` file read, and the most files a search for a
/// `StartupWMClass` reads.
const MAX_DESKTOP_FILE: u64 = 64 << 10;
const MAX_SEARCHED: usize = 4096;

/// Icons by app id, found once.
pub struct Icons {
    /// The XDG data directories, the user's first.
    dirs: Vec<PathBuf>,
    /// Bound: MAX_CACHED; cleared when full.
    cache: HashMap<String, Option<Vec<IconImage>>>,
    /// Apps' actions (draft 49) by app id, found once.
    /// Bound: MAX_CACHED; cleared when full.
    actions: HashMap<String, Vec<crate::actions::DesktopAction>>,
}

impl Icons {
    /// Looking in the XDG data directories (`XDG_DATA_HOME`, `XDG_DATA_DIRS`).
    pub fn new() -> Icons {
        let home = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/share")));
        let system = std::env::var("XDG_DATA_DIRS").ok().filter(|d| !d.is_empty()).unwrap_or("/usr/local/share:/usr/share".into());
        Icons::in_dirs(home.into_iter().chain(system.split(':').map(PathBuf::from)).collect())
    }

    pub fn in_dirs(dirs: Vec<PathBuf>) -> Icons {
        Icons { dirs, cache: HashMap::new(), actions: HashMap::new() }
    }

    /// The pictures of `app_id`'s icon (none found: None).
    pub fn of(&mut self, app_id: &str) -> Option<Vec<IconImage>> {
        if app_id.is_empty() {
            return None;
        }
        if let Some(found) = self.cache.get(app_id) {
            return found.clone();
        }
        let found = self.find(app_id);
        if self.cache.len() >= MAX_CACHED {
            self.cache.clear();
        }
        self.cache.insert(app_id.to_string(), found.clone());
        found
    }

    fn find(&self, app_id: &str) -> Option<Vec<IconImage>> {
        // Its own desktop file's icon, else an icon named as the app.
        let icon = self.desktop_files(app_id).find_map(|text| entry(&text, "Icon"));
        self.named(&icon.unwrap_or_else(|| app_id.to_string()))
    }

    /// The app's actions (draft 49), from the first of its desktop files
    /// that declares some.
    pub fn actions(&mut self, app_id: &str) -> &[crate::actions::DesktopAction] {
        if !self.actions.contains_key(app_id) {
            let found = self.desktop_files(app_id).map(|text| crate::actions::of_desktop_file(&text)).find(|a| !a.is_empty());
            if self.actions.len() >= MAX_CACHED {
                self.actions.clear();
            }
            self.actions.insert(app_id.to_string(), found.unwrap_or_default());
        }
        &self.actions[app_id]
    }

    /// The pictures of the icon `name` (a theme's name, or a file's path).
    pub fn named(&self, name: &str) -> Option<Vec<IconImage>> {
        if name.starts_with('/') {
            return Some(pick(vec![load(Path::new(&name))?]));
        }
        // Names are file names, never paths.
        if name.contains('/') || name.starts_with('.') {
            return None;
        }
        let mut found = Vec::new();
        for side in SIZES {
            let at = format!("{side}x{side}");
            if let Some(image) =
                self.dirs.iter().find_map(|d| load(&d.join("icons/hicolor").join(&at).join("apps").join(format!("{name}.png"))))
            {
                found.push(image);
            }
        }
        if found.is_empty() {
            found.extend(self.dirs.iter().find_map(|d| load(&d.join("pixmaps").join(format!("{name}.png")))));
        }
        (!found.is_empty()).then(|| pick(found))
    }

    /// The app's desktop files' contents, read as asked for: `<app
    /// id>.desktop` (or in lower case), then any whose `StartupWMClass` is
    /// the app id.
    fn desktop_files<'a>(&'a self, app_id: &'a str) -> impl Iterator<Item = String> + 'a {
        let safe = !app_id.contains('/') && !app_id.starts_with('.');
        let named = [app_id.to_string(), app_id.to_lowercase()];
        let direct = self
            .dirs
            .iter()
            .filter(move |_| safe)
            .flat_map(move |d| named.clone().into_iter().map(move |n| d.join("applications").join(format!("{n}.desktop"))))
            .filter_map(|p| read(&p));
        let by_class = self
            .dirs
            .iter()
            .filter(move |_| safe)
            .filter_map(|d| std::fs::read_dir(d.join("applications")).ok())
            .flatten()
            .flatten()
            .take(MAX_SEARCHED)
            .filter(|e| e.path().extension().is_some_and(|x| x == "desktop"))
            .filter_map(|e| read(&e.path()))
            .filter(move |text| entry(text, "StartupWMClass").is_some_and(|c| c.eq_ignore_ascii_case(app_id)));
        direct.chain(by_class)
    }
}

fn read(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    if file.metadata().ok()?.len() > MAX_DESKTOP_FILE {
        return None;
    }
    std::io::read_to_string(file).ok()
}

/// A key's value in a desktop file's `[Desktop Entry]` group.
fn entry(text: &str, key: &str) -> Option<String> {
    let mut in_entry = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
        } else if in_entry
            && let Some((k, v)) = line.split_once('=')
            && k.trim() == key
            && !v.trim().is_empty()
        {
            return Some(v.trim().to_string());
        }
    }
    None
}

/// A PNG as the protocol's picture (premultiplied BGRA), if it's one at
/// most 256 pixels a side.
fn load(path: &Path) -> Option<IconImage> {
    let file = std::fs::File::open(path).ok()?;
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let (width, height) = (reader.info().width, reader.info().height);
    let max = pw_proto::records::MAX_ICON_SIDE;
    if width == 0 || height == 0 || width > max || height > max {
        return None;
    }
    let mut buffer = vec![0; reader.output_buffer_size()];
    let frame = reader.next_frame(&mut buffer).ok()?;
    let data = &buffer[..frame.buffer_size()];
    let rgba: Vec<[u8; 4]> = match frame.color_type {
        png::ColorType::Rgba => data.as_chunks::<4>().0.to_vec(),
        png::ColorType::Rgb => data.as_chunks::<3>().0.iter().map(|&[r, g, b]| [r, g, b, 0xff]).collect(),
        png::ColorType::GrayscaleAlpha => data.as_chunks::<2>().0.iter().map(|&[g, a]| [g, g, g, a]).collect(),
        png::ColorType::Grayscale => data.iter().map(|&g| [g, g, g, 0xff]).collect(),
        png::ColorType::Indexed => return None,
    };
    if rgba.len() != width as usize * height as usize {
        return None;
    }
    let premultiply = |c: u8, a: u8| ((u32::from(c) * u32::from(a) + 127) / 255) as u8;
    let pixels: Vec<u8> = rgba.iter().flat_map(|&[r, g, b, a]| [premultiply(b, a), premultiply(g, a), premultiply(r, a), a]).collect();
    Some(IconImage { width, height, pixels: pixels.into() })
}

/// Up to four of `found`: for each wanted size the smallest at least that
/// big, else the biggest; each once.
pub fn pick(found: Vec<IconImage>) -> Vec<IconImage> {
    let mut kept: Vec<IconImage> = Vec::with_capacity(WANTED.len());
    for want in WANTED {
        let side = |i: &&IconImage| i.width.min(i.height);
        let best = found.iter().filter(|i| side(i) >= want).min_by_key(side).or_else(|| found.iter().max_by_key(side));
        if let Some(best) = best
            && !kept.contains(best)
        {
            kept.push(best.clone());
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A square PNG of one colour (RGBA).
    fn png(path: &Path, side: u32, colour: [u8; 4]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = std::fs::File::create(path).unwrap();
        let mut encoder = png::Encoder::new(file, side, side);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.write_header().unwrap().write_image_data(&colour.repeat((side * side) as usize)).unwrap();
    }

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("pwicons-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }

    #[test]
    fn an_apps_icon_is_its_desktop_files_found_in_the_theme_at_the_sizes_viewers_show() {
        let dir = scratch("theme");
        let (user, system) = (dir.0.join("user"), dir.0.join("system"));
        std::fs::create_dir_all(system.join("applications")).unwrap();
        std::fs::write(system.join("applications/org.example.Edit.desktop"), "[Desktop Entry]\nName=Edit\nIcon=edit-icon\n").unwrap();
        for side in [16, 24, 64, 256] {
            png(&system.join(format!("icons/hicolor/{side}x{side}/apps/edit-icon.png")), side, [0xff, 0, 0, 0x80]);
        }
        // A user's own icon at one size comes before the system's.
        png(&user.join("icons/hicolor/16x16/apps/edit-icon.png"), 16, [0, 0xff, 0, 0xff]);
        let mut icons = Icons::in_dirs(vec![user, system]);
        let found = icons.of("org.example.Edit").expect("found");
        let sides: Vec<u32> = found.iter().map(|i| i.width).collect();
        assert_eq!(sides, [16, 64, 256], "16, then 64 for both 32 and 48, then 256");
        assert_eq!(&found[0].pixels[..4], [0, 0xff, 0, 0xff], "the user's, as BGRA");
        assert_eq!(&found[1].pixels[..4], [0, 0, 0x80, 0x80], "premultiplied");
        assert!(icons.of("org.example.Nothing").is_none());
        assert!(icons.of("").is_none());
        assert!(icons.of("../etc").is_none(), "app ids aren't paths");
    }

    #[test]
    fn an_x11_class_finds_its_desktop_file_by_startup_wm_class_and_pixmaps_serve() {
        let dir = scratch("class");
        std::fs::create_dir_all(dir.0.join("applications")).unwrap();
        let file = "[Desktop Action New]\nIcon=wrong\n[Desktop Entry]\nIcon=xterm-color\nStartupWMClass=XTerm\n";
        std::fs::write(dir.0.join("applications/xterm.desktop"), file).unwrap();
        png(&dir.0.join("pixmaps/xterm-color.png"), 48, [1, 2, 3, 0xff]);
        let found = Icons::in_dirs(vec![dir.0.clone()]).of("XTerm").expect("found by its class");
        assert_eq!((found.len(), found[0].width), (1, 48));
    }

    #[test]
    fn an_icon_named_as_the_app_serves_without_a_desktop_file_and_big_pictures_are_left() {
        let dir = scratch("named");
        png(&dir.0.join("icons/hicolor/48x48/apps/foot.png"), 48, [9, 9, 9, 0xff]);
        png(&dir.0.join("icons/hicolor/256x256/apps/big.png"), 300, [9, 9, 9, 0xff]);
        let mut icons = Icons::in_dirs(vec![dir.0.clone()]);
        assert_eq!(icons.of("foot").map(|f| f.len()), Some(1));
        assert!(icons.of("big").is_none(), "past 256 a side");
    }
}
