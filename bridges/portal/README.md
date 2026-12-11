# xdg-desktop-portal-waymore: the session's windows for apps outside it

A portal backend for apps running directly on the desktop: OBS, a browser, a call, a screenshot tool. When such an app shares its screen or takes a screenshot through the desktop's xdg-desktop-portal, the host's prompt offers it the session's windows, captured straight from the host. That means no guest-viewer hop, and windows can be shared while hidden or on another workspace. The prompt also offers **Something on the desktop**, which hands the request to the desktop's own backend (Hyprland's, GNOME's), so monitors and the desktop's own windows still work. This is item 3 of the plan's migration path, "a portal backend that serves screen sharing, screenshots and global shortcuts through host capabilities, so legacy apps work whichever side they run on".

Apps inside the session don't use it: the Wayland bridge answers their portals on its own bus.

## What it serves

- **ScreenCast:**
  - A session window becomes a video source in the desktop's PipeWire (pw-cast's, as the bridge makes in its own), which the frontend lets the app read.
  - Pictures come as the window changes, at most 15 a second, until the app closes the session or the window goes. If the window goes, the app hears the session closed.
  - Source types offered are the session's windows plus whatever the desktop's backend offers.
- **Screenshot:** a session window's picture as a PNG in the runtime directory (`$XDG_RUNTIME_DIR/xdg-desktop-portal-waymore`, the last 16 kept).
- **Handed to the desktop's backend, with the same request and session handles:**
  - "Something on the desktop";
  - every request while the host isn't running;
  - an app the user doesn't allow to capture the session (the desktop's own picker still asks);
  - a session the desktop's backend restored before;
  - colour picking, always.

  The desktop backend's answer is the app's, and its session ending ends the app's.
- **Not served:** GlobalShortcuts stays with the desktop's backend, which already fires while a session window shown by the guest viewer has the keys. Everything else stays with the desktop's backend too.

The app is named to the host by the app id the desktop's portal gives. Apps it can't name (unsandboxed, outside a systemd scope) all share one, `org.waymore.PortalClient`, and so share its grant.

## Using it

1. Build it: `cargo build --release -p pw-portal`, and put `target/release/xdg-desktop-portal-waymore` on your PATH (for example `~/.local/bin`).
2. Install the portal file where xdg-desktop-portal reads them: a `xdg-desktop-portal/portals` directory under one of `XDG_DATA_DIRS`. That's `/usr/share/xdg-desktop-portal/portals/waymore.portal` system-wide, or a directory of your own added to `XDG_DATA_DIRS` in your session's environment.
3. Let the session bus start it: copy `data/org.freedesktop.impl.portal.desktop.waymore.service` to `~/.local/share/dbus-1/services/`, with `@bindir@` replaced by the binary's directory.
4. Opt in, per interface, in `~/.config/xdg-desktop-portal/hyprland-portals.conf` (named for your desktop), keeping your desktop's default:

   ```ini
   [preferred]
   default=hyprland;gtk
   org.freedesktop.impl.portal.ScreenCast=waymore
   org.freedesktop.impl.portal.Screenshot=waymore
   ```

5. Restart xdg-desktop-portal (`systemctl --user restart xdg-desktop-portal`).

To go back, remove the two lines and restart it. The desktop's backend is found from `XDG_CURRENT_DESKTOP` (`Hyprland` gives `org.freedesktop.impl.portal.desktop.hyprland`); `--next NAME` names another.

## Checked

`testkit/tests/portal.rs` runs the real xdg-desktop-portal in a sandbox: a private bus, a private PipeWire with WirePlumber (its device monitors off), a fake desktop backend, and the host with its prompt. An app outside the host shares the screen and takes screenshots, and a viewer's screen reader answers the prompt:
- The app gets a session window's own pictures through PipeWire, and its screenshot as a PNG.
- After "Something on the desktop", the desktop backend's stream and screenshot reach the app, with the app's session, sources and handles.
- The source goes with the session.
- With no host, every request goes to the desktop's backend at once.
