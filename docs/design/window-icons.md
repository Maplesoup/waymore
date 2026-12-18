# Window icons (AP/VP draft 45)

Stage 4 asks every remote window to behave like a native one. A native
window has its app's icon: in its title bar, the taskbar or dock, Alt+Tab
and the window list. Until draft 45 the session had no icons, so a Windows
viewer showed every remote window with its own program's icon.

## The protocol

- `common.Icon`: up to 4 pictures of the same icon at different sizes
  (`IconImage`: `width` x `height`, each 1 to 256, premultiplied BGRA rows
  packed top to bottom, as cursors' pictures). No pictures: no icon of its
  own (the viewer's default). Checked by `pw_proto::records::icon`.
- AP `SetWindowIcon { window, icon }`: an app sets a window's icon, or
  takes it away. Apps that want one icon for all their windows set it on
  each.
- VP `WindowIcon { window, icon }`: the host tells each viewer shown the
  window when it changes, and after attaching (with the window's menu bar
  and the rest of what it shows besides pixels).
- The host keeps the latest per window, gone with it.

Icons are pictures, not names: viewers on Windows, macOS and the web have
no freedesktop icon theme, and apps never see the viewer's platform (rule
2). Names are resolved where they mean something, on the Linux side.

## Who sets them

- libap: `Connection::set_window_icon(window, &[IconImage])`; its C ABI
  `pw_ap_set_window_icon(conn, window, width, height, pixels)`, one
  picture (null pixels: none), which viewers scale.
- SDL's waymore driver: `SDL_SetWindowIcon`'s surface, premultiplied by
  `SDL_PremultiplyAlpha` and scaled down past 256 pixels a side.
- pw-winit: winit's `set_window_icon` and `with_window_icon` (an
  `RgbaIcon`), likewise.
- The Wayland bridge (`bridges/wayland/src/icons.rs`): the icon its app's
  `.desktop` file names, found by the app id (or, for X11 classes, a file
  whose `StartupWMClass` is it), else an icon named as the app; found as
  PNGs in hicolor's fixed sizes or `pixmaps` in the XDG data directories,
  the user's first. Of those, the smallest at least 16, 32, 48 and 256
  pixels (else the biggest) are kept, each once. Set on toplevels and
  dialogs when they show and when their app id changes. Scalable (SVG)
  icons aren't drawn, and themes besides hicolor aren't searched.
- A toplevel's own icon (`xdg-toplevel-icon-v1`, which winit, SDL, Qt and
  GTK clients set) takes the app's place: its shared-memory pictures (at
  most 256 a side, the sizes advertised 16, 32, 48 and 256), else the
  theme icon it names, found as above (never a path). Sent when the
  window shows and at the commit after it changes; taken away, the app's
  again.
- An X11 window's own icon (`_NET_WM_ICON`, which X11 toolkits set)
  likewise takes its app's place: read through our Smithay fork's
  `X11Surface::icon` (at most 512 Ki pixels), its straight ARGB
  premultiplied, pictures over 256 a side left, and sent again when the
  window changes it.

## Viewers

- Windows and X11 (the desktop window adapter's winit backend,
  `adapters/desktop-window/src/icon.rs`): on Windows the window's small
  icon (title bar, at 16 logical pixels) and big icon (taskbar and Alt+Tab,
  at 32), each the smallest picture at least that big at the window's
  scale, else the biggest; on X11 the biggest, as `_NET_WM_ICON`. No
  pictures: the program's own again.
- The Wayland desktop (the adapter's smithay-client-toolkit backend):
  `xdg-toplevel-icon-v1` where the desktop has it (KWin, our bridge),
  every square picture as a shared-memory buffer, set before the window's
  first commit and again when its icon changes; none: the desktop's own
  choice again. Desktops without it show what they find by the app id.
- The web page: the panel's title shows the picture nearest 16 pixels at
  the page's density, hidden from screen readers (the title names the
  window).

## Testing

- The schema's round trips and refusals (too many pictures, too big,
  short of pixels), in `pw-proto`; the session core telling viewers shown
  the window, those attaching later, and taking it away; the conformance
  suite's menus case; libap's suite (the call's message, its refusals).
- `testkit/tests/icons.rs`: foot through the bridge with data directories
  of the test's own, whose `foot.desktop` names an icon the test drew at 16
  and 48 pixels, and with a `foot` icon in other colours. foot 1.28 names
  `foot` as its window's own icon (`xdg-toplevel-icon-v1`), so the viewer
  is told those pictures exactly, premultiplied; a foot without the
  protocol, the desktop file's.
- The web page's menus test reads the icon drawn in the panel's title.
- The reference viewer on a Wayland desktop: our bridge is that desktop
  (`the_reference_viewer_gives_its_windows_their_apps_icons_on_a_wayland_desktop`).
  A libap app on one host sets an icon; `pw-viewer`, attached to it, runs
  as the bridge's client into a second host, whose viewer is told the
  icon the reference viewer gave its window: the app's pictures.
- SDL's cursor test app sets a 4x4 icon, read by the viewer exactly
  (`an_sdl_apps_cursors_and_text_input_area_reach_the_viewer`); pw-winit's
  conversion is unit tested.
- An X11 window this test makes on the bridge's Xwayland (x11rb) with a
  `_NET_WM_ICON` of 16 pixels red and 32 half-transparent blue: the viewer
  is told both, premultiplied, then the 16-pixel green one it changes to
  (`an_x11_apps_window_has_the_icon_it_set`). Its window is cleared again
  and again while the test waits, as an app redraws when exposed: the
  server's painting at the map may come before Xwayland may commit it.
- The winit checkers app sets a 16x16 icon at its window's creation:
  natively through pw-winit and, as the twin on real winit 0.31, through
  the bridge's `xdg-toplevel-icon-v1`, the viewer is told the same picture
  (`a_winit_app_runs_natively_on_the_host_and_matches_itself_through_the_bridge`).
- The adapter's picture choice and colour conversion, unit tested; on
  Windows, checked in the VM: `scripts/windows-vm.sh icon Menus` reads
  the menus example's window's icons through `WM_GETICON` on the desktop
  (`testkit/vm/windows/icon.ps1`), the example's 16-pixel picture as its
  small icon and its 32-pixel one as its big (each a colour of its own).
