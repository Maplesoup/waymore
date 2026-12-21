# Apps' actions (AP/VP draft 49)

Stage 4 asks for "`actions` metadata mapped to Windows jump lists". A
native program offers things to do beyond its windows where its platform
shows them: "New window" or "New private window" in its jump list on
Windows, its dock menu on macOS, the actions a Linux launcher shows from
its `.desktop` file. Before draft 49 the session carried none, so a remote
app's taskbar button offered only the viewer's own entries.

## The protocol

- `common.AppAction { id, label }`: the app's own name for the action
  (1 to 64 bytes) and the words shown (1 to 256). Checked by
  `pw_proto::records::actions`: at most 16, their ids different.
- AP `SetActions { actions }`: an app sets its actions, replacing any
  before; none takes them away. The host keeps them while it's connected.
- AP `ActionInvoked { action, token }`: the person invoked one, with an
  activation token (draft 31) for the window it opens or raises.
- VP `AppActions { app_id, actions }`: viewers are told an app id's actions
  when they change and after attaching; none when it has none or has gone.
- VP `InvokeAction { app_id, action }`: a viewer that may control invokes
  one. It is the person's act, as input is, so the viewer drives from
  then on (a viewer with a seat of its own doesn't take the session over),
  and the token is minted for it. A view-only device's is dropped.

Viewers know apps by app id, not connection: a taskbar button is an app
id's (`Waymore.<app id>`, `windows_taskbar.rs`), and one app id may be
several connections (a program run twice, each of the bridge's clients).
Viewers see the actions of the connection that set some last, and an
invoke goes to it; when it goes, another's are shown, or none. The session
keeps each app's on its record (`modules/session/src/actions.rs`), so no
collection of its own.

Apps are told only the action's id, never where it came from (rule 2): a
jump list, a dock menu and a web page's menu look the same to them.

## Who sets them

- libap: `Connection::set_actions(&[AppAction])` and
  `Event::ActionInvoked { action, token }` (spend the token with
  `activate`). Its C ABI: `pw_ap_set_actions(conn, "id\tlabel\n...")`; an
  invoke comes as `PwApEventOther`, for which `pw_ap_last_action` gives
  the id and token (a new event kind would have broken the frozen Rust
  API's exhaustive enum), and `pw_ap_activate(conn, window, token)` spends
  it. Example: `cargo run -p pw-libap --example actions`.
- The Wayland bridge (`bridges/wayland/src/actions.rs`): each client's
  app is given its `.desktop` file's actions, found as its icon is (by app
  id, or `StartupWMClass`): the `Actions` key's groups, `[Desktop Action
  ID]`, labelled by their unlocalized `Name`, those without a name or an
  `Exec` left out. Invoking one runs its `Exec` on the bridge's displays,
  PipeWire and bus, as a launcher would, with the token in
  `XDG_ACTIVATION_TOKEN`; field codes for files and URLs are dropped (an
  action is run with none). Cached by app id, as icons are.

## Viewers

- **Windows** (`adapters/desktop-window/src/jump_list.rs`,
  `windows_jump.rs`): each app id's actions are the tasks of its taskbar
  button's jump list (`ICustomDestinationList` for `Waymore.<app id>`,
  written on a thread of its own in its own COM apartment). A task is a
  shell link to the viewer with the arguments it was started with (but
  `--pair`'s code, good once) and `--action APP ACTION`. That process
  hands the action to the viewer already running with those arguments,
  over a named pipe named from them (FNV-1a; `PIPE_REJECT_REMOTE_CLIENTS`,
  the first instance only, the default ACL letting only this user write),
  passes on its right to take the foreground (it was started by the
  person's click), and ends. With no viewer running it runs as the
  viewer, and invokes the action once the host has told it that app's
  actions. The window the action raises comes forward: the presenter now
  acts on the session's `FocusWindow` (a spent token), which it had
  ignored.
- **The web page** (`adapters/web/src/menus.rs`, `screen.rs`): an
  Actions button in the title of each window whose app has actions,
  opening them as an ARIA menu; a choice invokes it. In desktop mode
  (`desktop.rs`) one Actions button beside Full screen offers the
  focused window's app's.
- Windows' desktop mode is one window with one taskbar button, the
  desktop's (`org.post-wayland.Desktop`'s), so its jump list has every
  app's actions, each titled with its app's name, the app id's last part
  ("Actions: Take a Note"; the whole id where two apps' would be the same;
  `jump_list::desktop_tasks`). Each task is an app's own, as above. The
  action's window comes forward on the canvas: desktop mode now acts on
  the session's `FocusWindow` (`Canvas::activate`: the window takes the
  keys, and the authority shows its workspace and floats it above the
  others), which it had ignored. The button is reachable when the canvas
  isn't covering the taskbar (another monitor, or another program in
  front).
- Others don't offer them yet: macOS's dock menus would. On a Linux
  desktop the reference viewer has nowhere standard to put them (a
  launcher shows a `.desktop` file's actions, and the remote app has
  none on the device).

## Testing

- `pw_proto`: round trips, and the checks' refusals (too many, empty or
  long ids and labels, repeated ids).
- The session core: actions reach viewers by app id and those attaching
  later; an invoke from a viewer that isn't driving takes it over and gets
  a token that focuses the window there; unknown actions and app ids go
  nowhere; a second connection of the same app id shows its own, and the
  first's again when it goes.
- The conformance suite and libap's suite (both messages through the
  real library, and the refusals); the SDK's bound on app ids kept.
- The bridge's parsing (`actions.rs`: listed groups only, unlocalized
  names, `Exec`'s quoting and field codes, at most 16).
- `testkit/tests/actions.rs`: foot through the bridge, with a `.desktop`
  file of the test's own; a viewer is told its action, invokes it, and
  its command runs with a 32-character token.
- In headless Chromium (`testkit/tests/web_page.rs`): the Actions button
  and its menu's roles and labels, a choice reaching the app with a
  token, and the button hidden when the app takes its actions away; the
  same through the desktop's button in desktop mode.
- In the Windows VM, with the actions example: the jump list written
  (Windows' `CustomDestinations` file holds both titles and the
  `--action` command lines); a task's command run from another session
  handed to the running viewer over the pipe; with no viewer running, the
  task's process attaching and invoking it; and the taskbar button
  right-clicked (SendInput) showing "Tasks: Take a Note, New Window",
  each clicked reaching the app with a token, and the app's window
  raised above the console in front (its pixels on top after, the
  console's before).
- In the VM in desktop mode, with the actions and pattern examples: the
  desktop's jump list written with "Actions: Take a Note" and "Actions:
  New Window" and their command lines; the Actions window moved to
  workspace 2 (Super+Shift+2 by SendInput), the pattern alone on
  workspace 1; the "Take a Note" task's command reaching the app with a
  32-character token, and the canvas showing workspace 2, the Actions
  window filling it. The canvas's test: the focused window's workspace
  shown, the layout's focus written, the keys moving from one window to
  the other, nothing for a window that isn't there, and a mirror moving
  only the keys.
