//! A new window kept on its monitor: the session keeps each window's size
//! (the driving viewer's, from when it was last shown, maximised perhaps),
//! and a window shown again at it on a smaller or more scaled monitor ran
//! off the screen, under the taskbar (seen on Windows at 125%). As Windows
//! does with a program's remembered placement, a window not wholly inside
//! the monitor's work area (where the platform says it, else most of the
//! monitor) is shrunk to fit, frame and all, and centred; the smaller size
//! reaches the app as any resize does.

/// Where the work area isn't known: the share of the monitor a window may
/// take, leaving room for the desktop's panels.
pub const SHARE: f64 = 0.9;

/// A logical rectangle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Area {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Area {
    /// The middle `SHARE` of a monitor's area.
    pub fn share_of(monitor: Area) -> Area {
        let (width, height) = (monitor.width * SHARE, monitor.height * SHARE);
        Area { x: monitor.x + (monitor.width - width) / 2.0, y: monitor.y + (monitor.height - height) / 2.0, width, height }
    }
}

/// A new window, its frame's outer rectangle at `outer` and its content
/// (`inner`, the size the app draws) the rest: `None` if it's inside
/// `area`, else the content's new size (as much of it as fits each way)
/// and the frame's new position, centring it in `area`.
pub fn fit(outer: Area, inner: (f64, f64), area: Area) -> Option<((u32, u32), (f64, f64))> {
    const SLACK: f64 = 0.5;
    let inside = outer.x >= area.x - SLACK
        && outer.y >= area.y - SLACK
        && outer.x + outer.width <= area.x + area.width + SLACK
        && outer.y + outer.height <= area.y + area.height + SLACK;
    let frame = ((outer.width - inner.0).max(0.0), (outer.height - inner.1).max(0.0));
    let most = ((area.width - frame.0).floor(), (area.height - frame.1).floor());
    if inside || most.0 < 1.0 || most.1 < 1.0 {
        return None;
    }
    let (w, h) = (inner.0.min(most.0).floor(), inner.1.min(most.1).floor());
    let at = (area.x + ((area.width - w - frame.0) / 2.0).floor(), area.y + ((area.height - h - frame.1) / 2.0).floor());
    Some(((w as u32, h as u32), at))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The VM's 1280 by 800 at 125%, less its taskbar (48 logical).
    const WORK: Area = Area { x: 0.0, y: 0.0, width: 1024.0, height: 592.0 };
    /// Windows 11's frame at 125%, roughly: a title bar and thin edges.
    const FRAME: (f64, f64) = (2.0, 31.0);

    fn window(x: f64, y: f64, w: f64, h: f64) -> (Area, (f64, f64)) {
        (Area { x, y, width: w + FRAME.0, height: h + FRAME.1 }, (w, h))
    }

    #[test]
    fn a_window_inside_the_work_area_is_left_alone() {
        let (outer, inner) = window(27.0, 31.0, 320.0, 200.0);
        assert_eq!(fit(outer, inner, WORK), None);
        let (outer, inner) = window(0.0, 0.0, 1022.0, 561.0);
        assert_eq!(fit(outer, inner, WORK), None, "filling it exactly");
    }

    #[test]
    fn a_window_too_big_is_shrunk_frame_and_all_and_centred() {
        // The window maximised at 100% (1280 by 729), shown again at 125%
        // where Windows put it.
        let (outer, inner) = window(84.0, 84.0, 1024.0, 569.0);
        assert_eq!(fit(outer, inner, WORK), Some(((1022, 561), (0.0, 0.0))));
        // Only the way it's too big is shrunk.
        let (outer, inner) = window(0.0, 0.0, 300.0, 1000.0);
        assert_eq!(fit(outer, inner, WORK), Some(((300, 561), (361.0, 0.0))));
    }

    #[test]
    fn a_window_that_fits_but_was_put_partly_off_is_centred() {
        let (outer, inner) = window(900.0, 500.0, 320.0, 200.0);
        assert_eq!(fit(outer, inner, WORK), Some(((320, 200), (351.0, 180.0))));
    }

    #[test]
    fn without_a_work_area_most_of_the_monitor_is_used() {
        let share = Area::share_of(Area { x: 1024.0, y: -100.0, width: 1000.0, height: 600.0 });
        assert_eq!(share, Area { x: 1074.0, y: -70.0, width: 900.0, height: 540.0 });
        let (outer, inner) = window(1024.0, -100.0, 2000.0, 2000.0);
        assert_eq!(fit(outer, inner, share), Some(((898, 509), (1074.0, -70.0))));
    }

    #[test]
    fn an_area_too_small_for_the_frame_leaves_it() {
        let (outer, inner) = window(0.0, 0.0, 300.0, 300.0);
        assert_eq!(fit(outer, inner, Area { x: 0.0, y: 0.0, width: 2.0, height: 20.0 }), None);
    }
}
