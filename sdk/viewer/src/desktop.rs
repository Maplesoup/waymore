//! Desktop mode's scene: where each of the session's windows goes on one
//! screen, mirroring the session layout record (decision 11), and which
//! window a point on that screen falls in. For viewers that show the whole
//! session as one desktop (full screen, the session's own window manager)
//! rather than each window as a native one. Pure.
//!
//! - The active workspace's tile tree fills the screen: splits share it by
//!   their relative sizes (equal where sizes are missing or not positive). A
//!   window the tree names that doesn't exist leaves its tile empty.
//! - Its floating windows go where the record says, kept on the screen.
//! - Toplevels in no workspace at all float at their own size, cascading
//!   from the top left (a window the layout's authority hasn't placed yet).
//! - Windows only in other workspaces aren't shown.
//! - Dialogs are centred over their parent; popups go where their
//!   positioner puts them beside their parent, kept on the screen
//!   ([`crate::place`]).
//!
//! The scene is listed bottom to top: tiles, floating windows (the focused
//! one last), unplaced toplevels, dialogs, popups.

use pw_proto::{
    common::{Positioner, Rect, WindowRole},
    vp::{LayoutNode, LayoutRecord, WindowId, layout_node::Node},
};

/// What the scene needs to know of a window.
#[derive(Clone, Debug, PartialEq)]
pub struct Shown {
    pub id: WindowId,
    /// Logical size.
    pub width: u32,
    pub height: u32,
    pub role: WindowRole,
    pub parent: WindowId,
    pub positioner: Option<Positioner>,
    /// Which of its rules `positioner` is (draft 41; RemoteWindow::rules).
    pub rules: u32,
}

/// A window's place on the screen, in logical pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct Placed {
    pub id: WindowId,
    pub rect: Rect,
    /// It's in the tile tree (its size is the tile's: the viewer asks the
    /// app for it).
    pub tiled: bool,
}

/// How far each unplaced toplevel cascades from the last.
const CASCADE: f64 = 32.0;
/// How deep a tile tree is followed (the protocol's limit).
const MAX_DEPTH: usize = pw_proto::records::MAX_LAYOUT_DEPTH;

/// The scene for `windows` on a `screen` (width, height) mirroring `record`.
pub fn scene(record: &LayoutRecord, windows: &[Shown], screen: (f64, f64)) -> Vec<Placed> {
    let exists = |id: WindowId| windows.iter().any(|w| w.id == id);
    let full = Rect { x: 0.0, y: 0.0, width: screen.0, height: screen.1 };
    let mut out: Vec<Placed> = Vec::new();
    let workspace = record.workspaces.iter().find(|w| w.id == record.active_workspace).or(record.workspaces.first());
    if let Some(ws) = workspace {
        if let Some(tiles) = &ws.tiles {
            tile(tiles, full, 0, &mut |id, rect| {
                if exists(id) && !out.iter().any(|p| p.id == id) {
                    out.push(Placed { id, rect, tiled: true });
                }
            });
        }
        let mut floating: Vec<&pw_proto::vp::FloatingWindow> = ws.floating.iter().filter(|f| exists(f.window)).collect();
        // The focused window floats above the others.
        floating.sort_by_key(|f| f.window == record.focus);
        for f in floating {
            if out.iter().any(|p| p.id == f.window) {
                continue;
            }
            let size = windows.iter().find(|w| w.id == f.window).map_or((1.0, 1.0), |w| (f64::from(w.width), f64::from(w.height)));
            let rect = f.rect.unwrap_or(Rect { x: 0.0, y: 0.0, width: size.0, height: size.1 });
            out.push(Placed { id: f.window, rect: keep_on(rect, screen), tiled: false });
        }
        // The fullscreen window over the whole screen, above the rest (draft 30).
        if ws.fullscreen != 0 && exists(ws.fullscreen) {
            out.retain(|p| p.id != ws.fullscreen);
            out.push(Placed { id: ws.fullscreen, rect: full, tiled: true });
        }
    }
    // Toplevels the layout doesn't mention anywhere: cascading, at their size.
    let in_layout = |id: WindowId| {
        record
            .workspaces
            .iter()
            .any(|ws| ws.fullscreen == id || ws.floating.iter().any(|f| f.window == id) || names(ws.tiles.as_ref(), id, 0))
    };
    let mut cascade = 0.0;
    for w in windows.iter().filter(|w| w.parent == 0 && !in_layout(w.id)) {
        let rect = Rect { x: cascade, y: cascade, width: f64::from(w.width), height: f64::from(w.height) };
        out.push(Placed { id: w.id, rect: keep_on(rect, screen), tiled: false });
        cascade = (cascade + CASCADE) % (screen.0.min(screen.1) / 2.0).max(CASCADE);
    }
    // Children over their parents: dialogs centred, then popups by their rules
    // (a popup's parent may itself be a popup, so as many rounds as it takes).
    for _ in 0..windows.len() {
        let mut added = false;
        for w in windows {
            if w.parent == 0 || out.iter().any(|p| p.id == w.id) {
                continue;
            }
            let Some(parent) = out.iter().find(|p| p.id == w.parent).map(|p| p.rect) else { continue };
            let (width, height) = (f64::from(w.width), f64::from(w.height));
            let rect = match &w.positioner {
                Some(rules) if matches!(w.role, WindowRole::Popup | WindowRole::Tooltip) => {
                    // The positioner works in the parent's coordinates; the space is the screen there.
                    let space = Rect { x: -parent.x, y: -parent.y, width: screen.0, height: screen.1 };
                    let r = crate::place::place(rules, space);
                    Rect { x: parent.x + r.x, y: parent.y + r.y, ..r }
                }
                _ => Rect { x: parent.x + (parent.width - width) / 2.0, y: parent.y + (parent.height - height) / 2.0, width, height },
            };
            out.push(Placed { id: w.id, rect: keep_on(rect, screen), tiled: false });
            added = true;
        }
        if !added {
            break;
        }
    }
    // Popups and tooltips above dialogs.
    let popup = |id: WindowId| windows.iter().any(|w| w.id == id && matches!(w.role, WindowRole::Popup | WindowRole::Tooltip));
    let (mut rest, popups): (Vec<Placed>, Vec<Placed>) = out.into_iter().partition(|p| !popup(p.id));
    rest.extend(popups);
    rest
}

/// Lays `node` over `rect`, handing each window its tile.
fn tile(node: &LayoutNode, rect: Rect, depth: usize, place: &mut impl FnMut(WindowId, Rect)) {
    if depth > MAX_DEPTH {
        return;
    }
    match &node.node {
        Some(Node::Window(id)) => place(*id, rect),
        Some(Node::Split(split)) if !split.children.is_empty() => {
            let weights: Vec<f64> = (0..split.children.len())
                .map(|i| split.sizes.get(i).copied().filter(|s| s.is_finite() && *s > 0.0).unwrap_or(1.0))
                .collect();
            let total: f64 = weights.iter().sum();
            let (length, mut at) = if split.vertical { (rect.height, rect.y) } else { (rect.width, rect.x) };
            for (i, (child, weight)) in split.children.iter().zip(&weights).enumerate() {
                // The last child takes what's left, so tiles meet exactly.
                let end = if i + 1 == weights.len() {
                    if split.vertical { rect.y + rect.height } else { rect.x + rect.width }
                } else {
                    at + length * weight / total
                };
                let part = if split.vertical {
                    Rect { x: rect.x, y: at, width: rect.width, height: end - at }
                } else {
                    Rect { x: at, y: rect.y, width: end - at, height: rect.height }
                };
                tile(child, part, depth + 1, place);
                at = end;
            }
        }
        _ => {}
    }
}

/// Whether the tile tree names `id`.
fn names(node: Option<&LayoutNode>, id: WindowId, depth: usize) -> bool {
    match node.and_then(|n| n.node.as_ref()) {
        _ if depth > MAX_DEPTH => false,
        Some(Node::Window(w)) => *w == id,
        Some(Node::Split(s)) => s.children.iter().any(|c| names(Some(c), id, depth + 1)),
        None => false,
    }
}

/// `rect` moved (and if need be shrunk) to lie on the screen.
fn keep_on(rect: Rect, screen: (f64, f64)) -> Rect {
    let width = rect.width.clamp(1.0, screen.0.max(1.0));
    let height = rect.height.clamp(1.0, screen.1.max(1.0));
    let x = if rect.x.is_finite() { rect.x.clamp(0.0, (screen.0 - width).max(0.0)) } else { 0.0 };
    let y = if rect.y.is_finite() { rect.y.clamp(0.0, (screen.1 - height).max(0.0)) } else { 0.0 };
    Rect { x, y, width, height }
}

/// The window under the point (x, y) of the screen, top first, and the
/// point in that window's own coordinates.
pub fn hit(scene: &[Placed], x: f64, y: f64) -> Option<(WindowId, f64, f64)> {
    scene
        .iter()
        .rev()
        .find(|p| x >= p.rect.x && y >= p.rect.y && x < p.rect.x + p.rect.width && y < p.rect.y + p.rect.height)
        .map(|p| (p.id, x - p.rect.x, y - p.rect.y))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pw_proto::vp::{FloatingWindow, Split, Workspace};

    fn window(id: WindowId, width: u32, height: u32) -> Shown {
        Shown { id, width, height, role: WindowRole::Toplevel, parent: 0, positioner: None, rules: 0 }
    }

    fn leaf(id: WindowId) -> LayoutNode {
        LayoutNode { node: Some(Node::Window(id)) }
    }

    fn split(vertical: bool, sizes: Vec<f64>, children: Vec<LayoutNode>) -> LayoutNode {
        LayoutNode { node: Some(Node::Split(Split { vertical, sizes, children })) }
    }

    fn record(tiles: LayoutNode, floating: Vec<FloatingWindow>) -> LayoutRecord {
        LayoutRecord {
            workspaces: vec![Workspace { id: 1, name: "one".into(), tiles: Some(tiles), floating, fullscreen: 0 }],
            active_workspace: 1,
            focus: 0,
            ..Default::default()
        }
    }

    fn rect(x: f64, y: f64, width: f64, height: f64) -> Rect {
        Rect { x, y, width, height }
    }

    #[test]
    fn tiles_share_the_screen_by_their_sizes() {
        let tree = split(false, vec![2.0, 1.0], vec![leaf(1), split(true, vec![], vec![leaf(2), leaf(3)])]);
        let windows = [window(1, 10, 10), window(2, 10, 10), window(3, 10, 10)];
        let s = scene(&record(tree, vec![]), &windows, (1200.0, 800.0));
        assert_eq!(
            s.iter().map(|p| (p.id, p.rect, p.tiled)).collect::<Vec<_>>(),
            [
                (1, rect(0.0, 0.0, 800.0, 800.0), true),
                (2, rect(800.0, 0.0, 400.0, 400.0), true),
                (3, rect(800.0, 400.0, 400.0, 400.0), true),
            ]
        );
    }

    #[test]
    fn floating_unplaced_and_children_go_on_top() {
        let tree = split(false, vec![], vec![leaf(1), leaf(9)]);
        let floating = vec![FloatingWindow { window: 2, rect: Some(rect(-50.0, 100.0, 300.0, 200.0)) }];
        let positioner = Positioner {
            anchor: Some(rect(10.0, 20.0, 40.0, 10.0)),
            anchor_edge: 2 | 4,
            gravity: 2 | 8,
            width: 100.0,
            height: 50.0,
            ..Default::default()
        };
        let windows = [
            window(1, 10, 10),
            window(2, 10, 10),
            window(3, 400, 300),
            Shown { id: 4, width: 100, height: 50, role: WindowRole::Popup, parent: 2, positioner: Some(positioner), rules: 1 },
            Shown { id: 5, width: 200, height: 100, role: WindowRole::Dialog, parent: 1, positioner: None, rules: 0 },
        ];
        let s = scene(&record(tree, floating), &windows, (1000.0, 600.0));
        let ids: Vec<WindowId> = s.iter().map(|p| p.id).collect();
        assert_eq!(ids, [1, 2, 3, 5, 4], "tiles, floating, unplaced, dialogs, popups; window 9 doesn't exist");
        let at = |id| s.iter().find(|p| p.id == id).unwrap().rect;
        assert_eq!(at(1), rect(0.0, 0.0, 500.0, 600.0), "an empty tile keeps its half");
        assert_eq!(at(2), rect(0.0, 100.0, 300.0, 200.0), "kept on the screen");
        assert_eq!(at(3), rect(0.0, 0.0, 400.0, 300.0), "unplaced: at its size, top left");
        assert_eq!(at(5), rect(150.0, 250.0, 200.0, 100.0), "centred over its parent");
        assert_eq!(at(4), rect(10.0, 130.0, 100.0, 50.0), "below its anchor, in the parent at (0, 100)");
        assert_eq!(hit(&s, 20.0, 140.0), Some((4, 10.0, 10.0)), "the popup is on top");
        assert_eq!(hit(&s, 600.0, 10.0), None, "the empty tile");
    }

    #[test]
    fn other_workspaces_arent_shown() {
        let mut r = record(leaf(1), vec![]);
        r.workspaces.push(Workspace { id: 2, name: "two".into(), tiles: Some(leaf(2)), floating: vec![], fullscreen: 0 });
        let windows = [window(1, 10, 10), window(2, 10, 10)];
        assert_eq!(scene(&r, &windows, (100.0, 100.0)).iter().map(|p| p.id).collect::<Vec<_>>(), [1]);
        r.active_workspace = 2;
        assert_eq!(scene(&r, &windows, (100.0, 100.0)).iter().map(|p| p.id).collect::<Vec<_>>(), [2]);
        assert_eq!(scene(&LayoutRecord::default(), &windows, (100.0, 100.0)).len(), 2, "no layout: every toplevel floats");
    }

    proptest::proptest! {
        /// Whatever the sizes, tiles lie on the screen and don't overlap,
        /// and every point of the screen is in exactly one tile.
        #[test]
        fn tiles_cover_the_screen_without_overlapping(sizes in proptest::collection::vec(-1.0f64..5.0, 0..5), inner in proptest::collection::vec(0.0f64..3.0, 0..4), x in 0.0f64..640.0, y in 0.0f64..480.0) {
            let n = sizes.len().max(1);
            let mut children: Vec<LayoutNode> = (0..n as u64).map(|i| leaf(i + 1)).collect();
            children.push(split(true, inner.clone(), (0..inner.len().max(1) as u64).map(|i| leaf(100 + i)).collect()));
            let tree = split(false, sizes, children);
            let windows: Vec<Shown> = (1..=n as u64).chain(100..100 + inner.len().max(1) as u64).map(|id| window(id, 10, 10)).collect();
            let s = scene(&record(tree, vec![]), &windows, (640.0, 480.0));
            for p in &s {
                proptest::prop_assert!(p.rect.x >= 0.0 && p.rect.y >= 0.0 && p.rect.x + p.rect.width <= 640.0 + 1e-6 && p.rect.y + p.rect.height <= 480.0 + 1e-6);
            }
            let containing = s.iter().filter(|p| x >= p.rect.x && y >= p.rect.y && x < p.rect.x + p.rect.width && y < p.rect.y + p.rect.height).count();
            proptest::prop_assert_eq!(containing, 1);
        }
    }

    #[test]
    fn a_fullscreen_window_covers_the_screen_above_the_rest_and_its_dialogs_above_it() {
        let tiles =
            LayoutNode { node: Some(Node::Split(Split { vertical: false, sizes: vec![1.0, 1.0], children: vec![leaf(1), leaf(2)] })) };
        let mut r = record(tiles, vec![FloatingWindow { window: 3, rect: Some(Rect { x: 10.0, y: 10.0, width: 50.0, height: 50.0 }) }]);
        r.workspaces[0].fullscreen = 1;
        let dialog = Shown { parent: 1, ..window(4, 100, 100) };
        let shown = [window(1, 400, 300), window(2, 400, 300), window(3, 50, 50), dialog];
        let placed = scene(&r, &shown, (800.0, 600.0));
        let order: Vec<WindowId> = placed.iter().map(|p| p.id).collect();
        assert_eq!(order, [2, 3, 1, 4], "the fullscreen window above the tiles and floating ones, its dialog above it");
        let full = placed.iter().find(|p| p.id == 1).unwrap();
        assert_eq!((full.rect, full.tiled), (Rect { x: 0.0, y: 0.0, width: 800.0, height: 600.0 }, true), "sized to the screen");
        r.workspaces[0].fullscreen = 9;
        assert_eq!(scene(&r, &shown[..3], (800.0, 600.0)).len(), 3, "a fullscreen window that's gone changes nothing");
    }
}
