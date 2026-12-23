//! The workflow parity suite, v0 (Stage 2: "runs nightly through the
//! bridges, so gaps show up years before Stage 7 depends on them"). The
//! workflows people cite for staying on X11, each checked through the real
//! Wayland bridge with a real GTK app and the real `hostctl`:
//!
//! - **xdotool-style scripts:** `hostctl type` and `key` into a text entry.
//! - **Force-quit:** `hostctl kill` ends an app at once.
//! - **Colour pick and screenshots:** `hostctl pick` and `screenshot` read
//!   a GTK window's pixels.
//! - **Global hotkeys and screen sharing for bridged apps:** the
//!   GlobalShortcuts and ScreenCast portals on the bridge's own bus.
//!
//! Others are checked elsewhere (`scripts/parity.sh` runs them all and
//! prints the table): multi-window apps (popups and dialogs), keyboard grab,
//! screen readers, one-command SSH remote, X11 desktops in rootful mode.
//! Some aren't possible yet and show as gaps there (global hotkeys outside
//! the session).
//!
//! Needs the bridge and hostctl built and GTK 4's Python bindings; without
//! them each test says so and passes.

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use pw_testkit::process::Running;

const GIVE_UP: Duration = Duration::from_secs(20);

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

fn binary(name: &str) -> Option<PathBuf> {
    ["debug", "release"].iter().map(|p| root().join("target").join(p).join(name)).find(|p| p.exists())
}

fn gtk4_python() -> bool {
    Command::new("python3")
        .args(["-c", "import gi; gi.require_version('Gtk', '4.0'); from gi.repository import Gtk"])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// What a [`Setup`] adds: the bridge's PipeWire (`--audio on`), the host's prompt.
#[derive(Default)]
struct Extras {
    audio: bool,
    prompt: bool,
    /// The bridge's Xwayland on, and the app on GTK's X11 backend.
    x11: bool,
}

/// A host (as host/src/main.rs wires it), the bridge running `app`
/// (`testkit/apps/<app>.py`), and a way to run hostctl against them.
struct Setup {
    dir: PathBuf,
    addr: SocketAddr,
    hostctl: PathBuf,
    bridge: Option<Running>,
    _runtime: tokio::runtime::Runtime,
    /// The test's own session and accessibility bus (dropped after the bridge).
    _bus: pw_testkit::bus::PrivateBus,
}

impl Setup {
    fn new(name: &str, app: &str) -> Option<Setup> {
        Self::granting(name, app, &[])
    }

    /// As [`Setup::new`], with capabilities granted to app ids.
    fn granting(name: &str, app: &str, grants: &[(&str, pw_proto::common::Capability)]) -> Option<Setup> {
        Self::with(name, app, grants, Extras::default())
    }

    /// As [`Setup::granting`], with the bridge's PipeWire or the host's prompt.
    fn with(name: &str, app: &str, grants: &[(&str, pw_proto::common::Capability)], extras: Extras) -> Option<Setup> {
        let prompt = match extras.prompt {
            true => match binary("pw-prompt") {
                Some(p) => Some(p),
                None => {
                    println!("parity: pw-prompt isn't built: skipped");
                    return None;
                }
            },
            false => None,
        };
        let grants: Vec<(String, pw_proto::common::Capability)> = grants.iter().map(|(a, c)| (a.to_string(), *c)).collect();
        let (Some(bridge), Some(hostctl)) = (binary("pw-bridge-wayland"), binary("hostctl")) else {
            println!("parity: the bridge or hostctl isn't built: skipped");
            return None;
        };
        if !gtk4_python() {
            println!("parity: GTK 4's Python bindings aren't installed: skipped");
            return None;
        }
        let dir = std::env::temp_dir().join(format!("{name}{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (socket, cert) = (dir.join("host.sock"), dir.join("host.der"));
        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let addr = runtime.block_on(async {
            let (sink, events) = pw_session_shell::channel();
            let (apps, accept_apps) = pw_ap_socket::bind(&socket, sink.clone()).unwrap();
            let options = pw_quic::server::ServerOptions { new_coder: pw_fec_rs::ReedSolomon::default, sender: Default::default() };
            let viewers = pw_quic::server::listen("127.0.0.1:0".parse().unwrap(), &cert, sink, options).unwrap();
            tokio::spawn(accept_apps);
            tokio::spawn(viewers.accept);
            if let Some(prompt) = prompt {
                pw_ap_socket::run_system_client(prompt, socket.clone(), apps.system_clients());
            }
            let session = pw_session::Session::with_shared_memory(pw_codec_zstd::Zstd::new(1).unwrap(), apps.shared_memory())
                .with_permissions(pw_session::Permissions::new(grants));
            tokio::spawn(pw_session_shell::run(session, events, apps, viewers.server));
            viewers.local_addr
        });
        let Some(bus) = pw_testkit::bus::PrivateBus::start(&dir) else {
            println!("parity: no dbus-daemon for a bus of the test's own: skipped");
            return None;
        };
        let mut cmd = Command::new(bridge);
        bus.apply(&mut cmd);
        let audio = if extras.audio { "on" } else { "off" };
        let x11 = if extras.x11 { "on" } else { "off" };
        cmd.arg("--socket").arg(&socket).args(["--x11", x11, "--audio", audio, "--"]);
        cmd.arg("python3").arg(root().join(format!("testkit/apps/{app}.py")));
        cmd.envs([("GTK_THEME", "Adwaita"), ("GSETTINGS_BACKEND", "memory"), ("GSK_RENDERER", "cairo")]).env("XDG_RUNTIME_DIR", &dir);
        if extras.x11 {
            cmd.envs([("GDK_BACKEND", "x11"), ("GDK_SCALE", "1")]);
        }
        let log = std::fs::File::create(dir.join("bridge.log")).unwrap();
        cmd.stdout(log.try_clone().unwrap()).stderr(log);
        let bridge = Running::spawn(cmd).unwrap();
        Some(Setup { dir, addr, hostctl, bridge: Some(bridge), _runtime: runtime, _bus: bus })
    }

    fn hostctl(&self, args: &[&str]) -> (bool, String, String) {
        let out = Command::new(&self.hostctl)
            .arg("--connect")
            .arg(self.addr.to_string())
            .arg("--cert")
            .arg(self.dir.join("host.der"))
            .args(args)
            .env("XDG_CONFIG_HOME", &self.dir)
            .env("XDG_RUNTIME_DIR", &self.dir)
            .output()
            .unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
    }

    /// The window of app id `app_id`, once it shows (and has drawn).
    fn window(&self, app_id: &str) -> Result<String, String> {
        let started = Instant::now();
        while started.elapsed() < GIVE_UP {
            let (_, out, _) = self.hostctl(&["list"]);
            if let Some(line) = out.lines().find(|l| l.contains(app_id)) {
                std::thread::sleep(Duration::from_millis(300));
                return Ok(line.split_whitespace().next().unwrap_or_default().to_string());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err(format!("{app_id}'s window didn't show"))
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("bridge.log")).unwrap_or_default()
    }

    /// Fails with the bridge's log, or cleans up.
    fn finish(mut self, outcome: Result<(), String>) {
        self.bridge = None;
        if let Err(e) = outcome {
            panic!("{e}\n--- bridge.log ---\n{}", self.log());
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    /// Waits for a line starting `prefix` in the app's output: the line.
    fn wait_for_start(&self, prefix: &str) -> Option<String> {
        let started = Instant::now();
        while started.elapsed() < GIVE_UP {
            if let Some(line) = self.log().lines().map(str::trim).find(|l| l.starts_with(prefix)) {
                return Some(line.to_string());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }

    /// Waits for `line` in the app's output (the bridge's log carries it).
    fn wait_for(&self, line: &str) -> bool {
        let started = Instant::now();
        while started.elapsed() < GIVE_UP {
            if self.log().lines().any(|l| l.trim() == line) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }
}

#[test]
fn an_xdotool_style_script_types_into_a_bridged_app() {
    let Some(s) = Setup::new("pwpt", "entry") else { return };
    let outcome = (|| {
        let w = s.window("org.waymore.EntryTest")?;
        let (ok, _, err) = s.hostctl(&["type", &w, "Hello, World! 42"]);
        if !ok {
            return Err(format!("hostctl type: {err}"));
        }
        if !s.wait_for("text: Hello, World! 42") {
            return Err("the entry didn't get the typed text".into());
        }
        let (ok, _, err) = s.hostctl(&["key", &w, "Enter"]);
        if !ok || !s.wait_for("activated") {
            return Err(format!("Enter didn't activate the entry: {err}"));
        }
        // Control+A then typing replaces it: a modifier held.
        let (ok, _, err) = s.hostctl(&["key", &w, "KeyA", "--with", "control"]);
        if !ok {
            return Err(format!("hostctl key --with control: {err}"));
        }
        s.hostctl(&["type", &w, "x"]);
        if !s.wait_for("text: x") {
            return Err("Control+A didn't select all".into());
        }
        let (ok, _, err) = s.hostctl(&["type", &w, "é"]);
        if ok || !err.contains("US keyboard") {
            return Err(format!("a character no key types was accepted: {err}"));
        }
        Ok(())
    })();
    s.finish(outcome);
}

#[test]
fn force_quit_ends_a_bridged_app_at_once() {
    let Some(s) = Setup::new("pwpk", "entry") else { return };
    let outcome = (|| {
        let w = s.window("org.waymore.EntryTest")?;
        let (ok, _, err) = s.hostctl(&["kill", &w]);
        if !ok {
            return Err(format!("hostctl kill: {err}"));
        }
        let started = Instant::now();
        while started.elapsed() < GIVE_UP {
            let (_, out, _) = s.hostctl(&["list"]);
            if !out.contains("org.waymore.EntryTest") {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err("the app's window stayed".into())
    })();
    s.finish(outcome);
}

#[test]
fn colour_pick_and_screenshots_read_a_bridged_apps_pixels() {
    let Some(s) = Setup::new("pwpc", "gpu") else { return };
    let outcome = (|| {
        let w = s.window("org.waymore.GpuTest")?;
        let (ok, out, err) = s.hostctl(&["pick", &w, "50", "50"]);
        // gpu.py is one flat colour: rgb(200, 30, 90).
        if !ok || out.trim() != "c81e5aff" {
            return Err(format!("pick: {out} {err}"));
        }
        let shot = s.dir.join("shot.png");
        let (ok, _, err) = s.hostctl(&["screenshot", &w, shot.to_str().unwrap()]);
        if !ok {
            return Err(format!("screenshot: {err}"));
        }
        let mut reader =
            png::Decoder::new(std::fs::File::open(&shot).map_err(|e| e.to_string())?).read_info().map_err(|e| e.to_string())?;
        let mut rgba = vec![0; reader.output_buffer_size()];
        let info = reader.next_frame(&mut rgba).map_err(|e| e.to_string())?;
        let middle = ((info.height / 2 * info.width + info.width / 2) * 4) as usize;
        if rgba[middle..middle + 3] != [200, 30, 90] {
            return Err(format!("the screenshot's middle is {:?}", &rgba[middle..middle + 4]));
        }
        Ok(())
    })();
    s.finish(outcome);
}

#[test]
fn a_screen_reader_reads_a_bridged_apps_tree() {
    use pw_viewer_sdk::{Effect, Viewer};
    let Some(s) = Setup::new("pwpa", "entry") else { return };
    let outcome = s._runtime.block_on(async {
        let mut host = pw_quic::client::connect(s.addr, &std::fs::read(s.dir.join("host.der")).unwrap(), pw_fec_rs::ReedSolomon::default)
            .await
            .map_err(|e| e.to_string())?;
        let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
        host.outgoing.send(viewer.hello("reading")).map_err(|e| e.to_string())?;
        // This viewer's screen reader runs: it gets the windows' trees.
        host.outgoing.send(viewer.screen_reader(true)).map_err(|e| e.to_string())?;
        let started = Instant::now();
        while started.elapsed() < GIVE_UP {
            if let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(100), host.incoming.recv()).await {
                for effect in viewer.handle(msg).map_err(|e| e.to_string())? {
                    if let Effect::Send(m) = effect {
                        host.outgoing.send(m).map_err(|e| e.to_string())?;
                    }
                }
            }
            let entry = viewer.windows().find(|w| w.app_id == "org.waymore.EntryTest").and_then(|w| {
                let roles: Vec<String> = w.a11y.nodes().map(|n| n.role.clone()).collect();
                roles.iter().any(|r| r == "TextInput").then(|| (w.a11y.nodes().count(), roles))
            });
            if let Some((nodes, roles)) = entry {
                println!("parity: the entry's tree: {nodes} nodes, roles {roles:?}");
                return Ok(());
            }
        }
        Err("no tree with the entry's text input reached the viewer".to_string())
    });
    s.finish(outcome);
}

#[test]
fn an_automation_app_finds_and_types_into_a_bridged_app() {
    use pw_libap::control::{ControlRequest, ScriptedInput, control_reply::Result as R, control_request::Command as C};
    use pw_proto::common::{Capability, InputEvent, Key};
    let grants = [("org.waymore.Automation", Capability::WindowControl), ("org.waymore.Automation", Capability::InputInjection)];
    let Some(s) = Setup::granting("pwpi", "entry", &grants) else { return };
    let outcome = (|| {
        s.window("org.waymore.EntryTest")?;
        // An app of the session's own (xdotool and wmctrl as an app): it
        // lists the windows, finds the entry, and types into it.
        let mut conn = pw_libap::Connection::connect_to(&s.dir.join("host.sock"), "org.waymore.Automation").map_err(|e| e.to_string())?;
        let ask = |conn: &mut pw_libap::Connection, id, command| -> Result<R, String> {
            conn.host_control(ControlRequest { id, command: Some(command) }).map_err(|e| e.to_string())?;
            let started = Instant::now();
            while started.elapsed() < GIVE_UP {
                if let Some(pw_libap::Event::HostControlReply(r)) = conn.wait_event(Duration::from_millis(100))
                    && r.id == id
                {
                    return r.result.ok_or_else(|| "an empty reply".to_string());
                }
            }
            Err("no reply".into())
        };
        let R::Windows(list) = ask(&mut conn, 1, C::ListWindows(Default::default()))? else { return Err("no window list".into()) };
        let entry = list.windows.iter().find(|w| w.app_id == "org.waymore.EntryTest").ok_or("the entry isn't listed")?.window;
        for (i, ch) in "hi".chars().enumerate() {
            for pressed in [true, false] {
                let key = InputEvent::Key(Key {
                    code: format!("Key{}", ch.to_ascii_uppercase()),
                    key: ch.to_string(),
                    pressed,
                    ..Default::default()
                });
                let reply = ask(
                    &mut conn,
                    10 + i as u64 * 2 + u64::from(pressed),
                    C::Input(ScriptedInput { window: entry, event: Some(key.to_wire()) }),
                )?;
                if !matches!(reply, R::Ok(true)) {
                    return Err(format!("input refused: {reply:?}"));
                }
            }
        }
        if !s.wait_for("text: hi") {
            return Err("the entry didn't get what the automation app typed".into());
        }
        // Screen capture wasn't granted: no screenshot for it.
        match ask(&mut conn, 99, C::Screenshot(pw_libap::control::WindowCommand { window: entry }))? {
            R::Error(e) if e.contains("screen-capture") => Ok(()),
            other => Err(format!("a screenshot without the grant: {other:?}")),
        }
    })();
    s.finish(outcome);
}

#[test]
fn an_assistive_app_reads_a_bridged_apps_tree() {
    use pw_proto::common::Capability;
    let Some(s) = Setup::granting("pwpr", "entry", &[("org.waymore.Reader", Capability::AssistiveTechnology)]) else { return };
    let outcome = (|| {
        s.window("org.waymore.EntryTest")?;
        // An in-session screen reader, say: it watches every window's tree.
        let mut conn = pw_libap::Connection::connect_to(&s.dir.join("host.sock"), "org.waymore.Reader").map_err(|e| e.to_string())?;
        conn.watch_trees(true).map_err(|e| e.to_string())?;
        let started = Instant::now();
        while started.elapsed() < GIVE_UP {
            match conn.wait_event(Duration::from_millis(100)) {
                Some(pw_libap::Event::A11yTreeOf { app_id, update, .. }) if app_id == "org.waymore.EntryTest" => {
                    if update
                        .nodes
                        .iter()
                        .any(|n| n.set.iter().any(|p| matches!(p, pw_proto::common::A11yProperty::Role(r) if r == "TextInput")))
                    {
                        println!("parity: the reader got the entry's tree ({} nodes)", update.nodes.len());
                        return Ok(());
                    }
                }
                Some(pw_libap::Event::A11yWatchEnded { reason, .. }) => return Err(format!("not watching: {reason}")),
                _ => {}
            }
        }
        Err("no tree with the entry's text input reached the reader".into())
    })();
    s.finish(outcome);
}

/// Agents drive apps through MCP: pw-mcp, as a coding agent would run it,
/// lists the windows, reads the bridged GTK entry's tree and types into
/// it; screen capture wasn't granted, so a screenshot waits on the user.
#[test]
fn an_agent_drives_a_bridged_app_through_mcp() {
    use pw_proto::common::Capability;
    use std::io::{BufRead, Write};
    let Some(mcp) = binary("pw-mcp") else { return println!("parity: pw-mcp isn't built: skipped") };
    let agent = "org.waymore.Agent";
    let grants = [(agent, Capability::WindowControl), (agent, Capability::InputInjection), (agent, Capability::AssistiveTechnology)];
    let Some(s) = Setup::granting("pwpm", "entry", &grants) else { return };
    let outcome = (|| {
        s.window("org.waymore.EntryTest")?;
        // Through env, a wrapper: the host names pw-mcp for this test, behind it.
        let mut child = std::process::Command::new("env")
            .arg(&mcp)
            .args(["--app-id", agent, "--ask-timeout", "1", "--socket"])
            .arg(s.dir.join("host.sock"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut id = 0;
        let mut call = |method: &str, params: serde_json::Value| -> Result<serde_json::Value, String> {
            id += 1;
            let request = serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
            writeln!(stdin, "{request}").map_err(|e| e.to_string())?;
            let mut line = String::new();
            stdout.read_line(&mut line).map_err(|e| e.to_string())?;
            let reply: serde_json::Value = serde_json::from_str(&line).map_err(|e| format!("{e}: {line:?}"))?;
            Ok(reply["result"].clone())
        };
        let tool =
            |call: &mut dyn FnMut(&str, serde_json::Value) -> Result<serde_json::Value, String>, name: &str, args: serde_json::Value| {
                let result = call("tools/call", serde_json::json!({ "name": name, "arguments": args }))?;
                let text = result["content"][0]["text"].as_str().unwrap_or_default().to_string();
                Ok::<_, String>((result["isError"] == true, text))
            };
        call("initialize", serde_json::json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test" } }))?;
        let (failed, list) = tool(&mut call, "list_windows", serde_json::json!({}))?;
        let entry: u64 = list
            .lines()
            .find(|l| l.contains("org.waymore.EntryTest"))
            .and_then(|l| l.split('\t').next()?.parse().ok())
            .ok_or(format!("the entry isn't listed (error {failed}): {list}"))?;
        let (_, tree) = tool(&mut call, "read_window", serde_json::json!({ "window": entry }))?;
        if !tree.contains("TextInput [") {
            return Err(format!("the entry's tree has no text input: {tree}"));
        }
        let (failed, typed) = tool(&mut call, "type_text", serde_json::json!({ "window": entry, "text": "hi" }))?;
        if failed || !s.wait_for("text: hi") {
            return Err(format!("the entry didn't get what the agent typed: {typed}"));
        }
        // Not granted: asked of the user (the prompt), who isn't here to answer.
        let (failed, shot) = tool(&mut call, "screenshot", serde_json::json!({ "window": entry }))?;
        if !failed || !shot.contains("waiting for the user") {
            return Err(format!("a screenshot without the grant: {shot}"));
        }
        let (_, pending, _) = s.hostctl(&["permissions"]);
        if !pending.contains(agent) {
            return Err(format!("the request isn't waiting for the user: {pending}"));
        }
        // Asked by pw-mcp for the program behind it (B: grants for the agent, not the broker).
        let me = std::env::current_exe().map_err(|e| e.to_string())?;
        let program = format!("(from {} for {})", mcp.display(), me.display());
        if !pending.contains(&program) {
            return Err(format!("the request doesn't name {program}: {pending}"));
        }
        drop(stdin);
        let _ = child.wait();
        Ok(())
    })();
    s.finish(outcome);
}

/// A stand-in desktop portal (only so the desktop has one: the bridge then
/// holds the portal's name on its bus and answers global shortcuts itself).
struct FakePortal;

#[zbus::interface(name = "org.freedesktop.portal.Settings")]
impl FakePortal {
    fn read_all(
        &self,
        _namespaces: Vec<String>,
    ) -> std::collections::HashMap<String, std::collections::HashMap<String, zbus::zvariant::OwnedValue>> {
        Default::default()
    }
}

/// Global hotkeys for bridged apps (the bridge's bus): a GTK app binds
/// Ctrl+Alt+K through the GlobalShortcuts portal, as Chromium, OBS and
/// Discord do; pressed in the session (another device driving it), the app
/// hears Activated.
#[test]
fn a_bridged_app_binds_a_global_shortcut_through_the_portal() {
    use pw_proto::common::{Capability, InputEvent, Key, Modifiers};
    use pw_viewer_sdk::{Effect, Viewer};
    let Some(s) = Setup::granting("pwps", "shortcuts", &[("org.waymore.ShortcutTest", Capability::GlobalShortcut)]) else { return };
    let outcome = (|| {
        // The desktop has a portal: the bridge holds its name for its apps.
        let _portal = s
            ._runtime
            .block_on(async {
                zbus::connection::Builder::address(s._bus.address())?
                    .name("org.freedesktop.portal.Desktop")?
                    .serve_at("/org/freedesktop/portal/desktop", FakePortal)?
                    .build()
                    .await
            })
            .map_err(|e| e.to_string())?;
        if !s.wait_for("bound: Ctrl+Alt+K") {
            return Err(format!("the app didn't bind its shortcut through the portal:\n{}", s.log()));
        }
        // Another device drives the session and presses Ctrl+Alt+K in the app's window.
        s._runtime.block_on(async {
            let mut host =
                pw_quic::client::connect(s.addr, &std::fs::read(s.dir.join("host.der")).unwrap(), pw_fec_rs::ReedSolomon::default)
                    .await
                    .map_err(|e| e.to_string())?;
            let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
            host.outgoing.send(viewer.hello("pressing")).map_err(|e| e.to_string())?;
            let started = Instant::now();
            let mut pressed = false;
            while started.elapsed() < GIVE_UP && !pressed {
                if let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(100), host.incoming.recv()).await {
                    for effect in viewer.handle(msg).map_err(|e| e.to_string())? {
                        if let Effect::Send(m) = effect {
                            host.outgoing.send(m).map_err(|e| e.to_string())?;
                        }
                    }
                }
                let found = viewer.windows().find(|w| w.app_id == "org.waymore.ShortcutTest").map(|w| w.id);
                if let Some(window) = found {
                    let both = Modifiers(Modifiers::CONTROL | Modifiers::ALT);
                    for down in [true, false] {
                        let key = InputEvent::Key(Key {
                            code: "KeyK".into(),
                            key: "k".into(),
                            pressed: down,
                            modifiers: both,
                            ..Default::default()
                        });
                        host.outgoing.send(viewer.input(window, key)).map_err(|e| e.to_string())?;
                    }
                    pressed = true;
                }
            }
            if pressed { Ok(()) } else { Err("the app's window never showed".to_string()) }
        })?;
        if !s.wait_for("activated: talk") {
            return Err(format!("the press didn't reach the app as Activated:\n{}", s.log()));
        }
        Ok(())
    })();
    s.finish(outcome);
}

/// Screen sharing for bridged apps (the bridge's bus and PipeWire): a GTK
/// app asks the ScreenCast portal, as Zoom, OBS and browsers do; the user
/// picks a native app's window in the host's prompt (through its
/// accessibility tree); the app reads the window's picture from the stream
/// Start named, with GStreamer's pipewiresrc through the remote
/// OpenPipeWireRemote gave. Asked again, the user refuses (Escape): the app
/// hears it was cancelled.
#[test]
fn a_bridged_app_shares_a_window_through_the_screencast_portal() {
    use pw_proto::common::{A11yAction, Capability, InputEvent, Key};
    use pw_viewer_sdk::{Effect, Viewer};
    let has =
        |c: &str| Command::new("sh").args(["-c", &format!("command -v {c}")]).stdout(Stdio::null()).status().is_ok_and(|s| s.success());
    if !has("pipewire") || !has("gst-launch-1.0") {
        return println!("parity: PipeWire or GStreamer isn't installed: skipped");
    }
    let extras = Extras { audio: true, prompt: true, x11: false };
    let Some(s) = Setup::with("pwsc", "screencast", &[("org.waymore.CastTest", Capability::ScreenCapture)], extras) else { return };
    let outcome = (|| {
        let _portal = s
            ._runtime
            .block_on(async {
                zbus::connection::Builder::address(s._bus.address())?
                    .name("org.freedesktop.portal.Desktop")?
                    .serve_at("/org/freedesktop/portal/desktop", FakePortal)?
                    .build()
                    .await
            })
            .map_err(|e| e.to_string())?;
        // The window to share: "Notes", one flat colour (BGRX), a native app.
        let socket = s.dir.join("host.sock");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let notes_stop = stop.clone();
        let notes = std::thread::spawn(move || {
            let mut conn = pw_libap::Connection::connect_to(&socket, "org.waymore.Notes").unwrap();
            let window = conn.create_window("Notes", 40, 30).unwrap();
            conn.commit(window, 40, 30, 1.0, &[0x11, 0x88, 0xee, 0xff].repeat(40 * 30), &[], 0).unwrap();
            while !notes_stop.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = conn.wait_event(Duration::from_millis(100));
            }
        });
        // The user, on another device with a screen reader: picks "Notes" in
        // the prompt, then refuses the second ask.
        let shared: Result<(), String> = s._runtime.block_on(async {
            let mut host =
                pw_quic::client::connect(s.addr, &std::fs::read(s.dir.join("host.der")).unwrap(), pw_fec_rs::ReedSolomon::default)
                    .await
                    .map_err(|e| e.to_string())?;
            let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
            host.outgoing.send(viewer.hello("sharing")).map_err(|e| e.to_string())?;
            host.outgoing.send(viewer.screen_reader(true)).map_err(|e| e.to_string())?;
            let (started, mut step) = (Instant::now(), 0);
            let has = |line: &str| s.log().lines().any(|l| l.trim() == line);
            while started.elapsed() < GIVE_UP * 2 {
                if let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(100), host.incoming.recv()).await {
                    for effect in viewer.handle(msg).map_err(|e| e.to_string())? {
                        if let Effect::Send(m) = effect {
                            host.outgoing.send(m).map_err(|e| e.to_string())?;
                        }
                    }
                }
                let picker = viewer.windows().find(|w| w.system && w.picture.is_some() && w.a11y.nodes().any(|n| n.role == "List"));
                match step {
                    // Press the "Notes" row through the tree.
                    0 => {
                        let Some(w) = picker else { continue };
                        let Some(row) = w.a11y.nodes().find(|n| n.role == "ListItem" && n.label.starts_with("Notes")).map(|n| n.id) else {
                            continue;
                        };
                        host.outgoing.send(viewer.a11y_action(w.id, A11yAction::Click { node: row })).map_err(|e| e.to_string())?;
                        step = 1;
                    }
                    // Asked again once the app has its picture: Escape doesn't share.
                    1 if has("got: 4800 ee8811") => {
                        let Some(w) = picker else { continue };
                        let id = w.id;
                        let key =
                            |pressed| InputEvent::Key(Key { code: "Escape".into(), key: "Escape".into(), pressed, ..Default::default() });
                        for pressed in [true, false] {
                            host.outgoing.send(viewer.input(id, key(pressed))).map_err(|e| e.to_string())?;
                        }
                        step = 2;
                    }
                    2 if has("refused: 1") => {
                        let log = s.log();
                        let said: Vec<&str> =
                            log.lines().filter(|l| ["started:", "got:", "refused:"].iter().any(|p| l.starts_with(p))).collect();
                        println!("parity: the app said {said:?}");
                        return Ok(());
                    }
                    _ => {}
                }
            }
            match step {
                0 => Err("the prompt never offered the Notes window".to_string()),
                1 => match s.wait_for_start("started: ") {
                    None => Err("the portal's Start never answered with a stream".to_string()),
                    Some(l) => Err(format!("the app didn't read the Notes window's picture (40x30, ee8811) from the stream ({l})")),
                },
                _ => Err("refusing in the prompt didn't reach the app as cancelled".to_string()),
            }
        });
        let shared = shared.and_then(|()| match s.wait_for_start("started: ") {
            Some(l) if l.ends_with(" 40x30") => Ok(()),
            l => Err(format!("the stream isn't the window's size (40x30): {l:?}")),
        });
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = notes.join();
        shared
    })();
    s.finish(outcome);
}

/// A viewer driven by the test: its SDK core pumped on the setup's runtime,
/// input sent to a window by its title.
struct TestViewer {
    send: tokio::sync::mpsc::UnboundedSender<(String, pw_proto::common::InputEvent)>,
    titles: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    /// Each window's text field, by title, as the session sent it.
    fields: std::sync::Arc<std::sync::Mutex<Vec<(String, pw_proto::common::TextField)>>>,
}

impl TestViewer {
    fn attach(s: &Setup, name: &str, own_seat: bool) -> TestViewer {
        Self::attach_with(s, name, own_seat, None)
    }

    /// As [`TestViewer::attach`], its device's keyboard layout table sent.
    fn attach_with(s: &Setup, name: &str, own_seat: bool, layout: Option<pw_proto::common::KeyboardLayout>) -> TestViewer {
        let (send, mut inputs) = tokio::sync::mpsc::unbounded_channel::<(String, pw_proto::common::InputEvent)>();
        let titles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let fields = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (addr, cert, name, seen) = (s.addr, std::fs::read(s.dir.join("host.der")).unwrap(), name.to_string(), titles.clone());
        let fielded = fields.clone();
        s._runtime.spawn(async move {
            let mut host = pw_quic::client::connect(addr, &cert, pw_fec_rs::ReedSolomon::default).await.unwrap();
            let mut viewer = pw_viewer_sdk::Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
            viewer.set_own_seat(own_seat);
            host.outgoing.send(viewer.hello(&name)).unwrap();
            if let Some(layout) = layout {
                let _ = host.outgoing.send(viewer.keyboard_layout(layout));
            }
            let by_title = |viewer: &pw_viewer_sdk::Viewer<_>, title: &str| viewer.windows().find(|w| w.title == title).map(|w| w.id);
            loop {
                tokio::select! {
                    msg = host.incoming.recv() => {
                        let Some(msg) = msg else { return };
                        for effect in viewer.handle(msg).unwrap_or_default() {
                            if let pw_viewer_sdk::Effect::Send(m) = effect {
                                let _ = host.outgoing.send(m);
                            }
                        }
                        *seen.lock().unwrap() = viewer.windows().map(|w| w.title.clone()).collect();
                        *fielded.lock().unwrap() =
                            viewer.windows().filter_map(|w| Some((w.title.clone(), w.text_field.as_ref()?.0.clone()))).collect();
                    }
                    Some((title, event)) = inputs.recv() => {
                        if let Some(id) = by_title(&viewer, &title) {
                            let _ = host.outgoing.send(viewer.input(id, event));
                        }
                    }
                }
            }
        });
        TestViewer { send, titles, fields }
    }

    /// A window's text field as the session last sent it.
    fn field(&self, title: &str) -> Option<pw_proto::common::TextField> {
        self.fields.lock().unwrap().iter().find(|(t, _)| t == title).map(|(_, f)| f.clone())
    }

    /// Waits for a window's text field to be as `wanted` says.
    fn wait_field(&self, title: &str, wanted: impl Fn(&pw_proto::common::TextField) -> bool) -> Result<(), String> {
        let started = Instant::now();
        while !self.field(title).is_some_and(|f| wanted(&f)) {
            if started.elapsed() > GIVE_UP {
                return Err(format!("{title}'s text field was never as wanted: {:?}", self.field(title)));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }

    fn has(&self, title: &str) -> bool {
        self.titles.lock().unwrap().iter().any(|t| t == title)
    }

    fn key(&self, title: &str, code: &str, pressed: bool) {
        let key = pw_proto::common::Key { code: code.into(), pressed, ..Default::default() };
        self.send.send((title.into(), pw_proto::common::InputEvent::Key(key))).unwrap();
        std::thread::sleep(Duration::from_millis(60));
    }

    fn click(&self, title: &str) {
        for pressed in [true, false] {
            let event = pw_proto::common::InputEvent::PointerButton { button: 0, pressed };
            self.send((title.into(), pw_proto::common::InputEvent::PointerMotion { x: 20.0, y: 20.0 }));
            self.send((title.into(), event));
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    fn send(&self, input: (String, pw_proto::common::InputEvent)) {
        self.send.send(input).unwrap();
    }
}

/// The focused field's text reaches the driving viewer (decision 23), so
/// its device's input method can work on it: the bridge sends a GTK
/// entry's surrounding text, from text-input-v3, split at the caret, with
/// the selection's other end.
#[test]
fn a_fields_surrounding_text_reaches_the_driving_viewer() {
    use pw_proto::common::{InputEvent, TextEdit};
    let Some(s) = Setup::new("pwfield", "entry") else { return };
    let outcome = (|| {
        s.window("org.waymore.EntryTest")?;
        let me = TestViewer::attach(&s, "me", false);
        let started = Instant::now();
        while !me.has("Entry") {
            if started.elapsed() > GIVE_UP {
                return Err("my viewer never had the window".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        me.click("Entry");
        me.send(("Entry".into(), InputEvent::Text(TextEdit::commit(0, "日本語"))));
        if !s.wait_for("text: 日本語") {
            return Err("the entry didn't get 日本語".into());
        }
        me.wait_field("Entry", |f| f.enabled && f.before == "日本語" && f.after.is_empty())?;
        // The caret one back (Left), then Shift+Home selecting what's before.
        me.key("Entry", "ArrowLeft", true);
        me.key("Entry", "ArrowLeft", false);
        me.wait_field("Entry", |f| f.before == "日本" && f.after == "語" && f.selection_anchor == 0)?;
        me.key("Entry", "ShiftLeft", true);
        me.key("Entry", "Home", true);
        me.key("Entry", "Home", false);
        me.key("Entry", "ShiftLeft", false);
        // The caret at the start, the selection's other end 2 ahead.
        me.wait_field("Entry", |f| f.before.is_empty() && f.after == "日本語" && f.selection_anchor == 2)?;
        Ok(())
    })();
    s.finish(outcome);
}

/// A password's text never leaves the app: a GTK password entry's field
/// reaches the viewer as sensitive, its purpose a password's, with no text.
#[test]
fn a_password_fields_text_stays_in_the_app() {
    use pw_proto::common::{InputEvent, TextEdit, TextPurpose};
    let Some(s) = Setup::new("pwfieldpw", "password_entry") else { return };
    let outcome = (|| {
        s.window("org.waymore.PasswordTest")?;
        let me = TestViewer::attach(&s, "me", false);
        let started = Instant::now();
        while !me.has("Password") {
            if started.elapsed() > GIVE_UP {
                return Err("my viewer never had the window".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        me.click("Password");
        me.send(("Password".into(), InputEvent::Text(TextEdit::commit(0, "hunter2"))));
        if !s.wait_for("length: 7") {
            return Err("the password entry didn't get the text".into());
        }
        me.wait_field("Password", |f| f.enabled && f.purpose == TextPurpose::Password as i32)?;
        let f = me.field("Password").unwrap_or_default();
        if !f.before.is_empty() || !f.after.is_empty() || f.hints & 1 == 0 {
            return Err(format!("the password's field said its text, or not that it's sensitive: {f:?}"));
        }
        Ok(())
    })();
    s.finish(outcome);
}

/// Each person types by their own keyboard layout (draft 50): the guest's
/// German table is their seat's keymap, so the key US calls Y types "z"
/// for them and "y" for me, at once, in two windows.
#[test]
fn two_people_type_by_their_own_keyboard_layouts() {
    use pw_proto::common::{KeyLevels, KeyboardLayout};
    let Some(s) = Setup::new("pwseatkb", "seats") else { return };
    let outcome = (|| {
        s.window("org.waymore.SeatsTest")?;
        let german = KeyboardLayout {
            keys: vec![
                KeyLevels { code: "KeyY".into(), levels: vec!["z".into(), "Z".into()], dead: vec![] },
                KeyLevels { code: "KeyZ".into(), levels: vec!["y".into(), "Y".into()], dead: vec![] },
            ],
        };
        // I attach first, so I drive (alone, the guest would, by their table).
        let me = TestViewer::attach(&s, "me", false);
        let started = Instant::now();
        while !me.has("Seat A") {
            if started.elapsed() > GIVE_UP {
                return Err("my viewer never had the windows".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let guest = TestViewer::attach_with(&s, "guest", true, Some(german));
        while !(me.has("Seat A") && guest.has("Seat B")) {
            if started.elapsed() > GIVE_UP {
                return Err("the viewers never had both windows".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        me.click("Seat A");
        guest.click("Seat B");
        for (viewer, window) in [(&guest, "Seat B"), (&me, "Seat A")] {
            for (code, pressed) in [("KeyY", true), ("KeyY", false), ("Enter", true), ("Enter", false)] {
                viewer.key(window, code, pressed);
            }
        }
        if !s.wait_for("Seat B: z") {
            return Err("the guest's KeyY didn't type \"z\" by their German layout".into());
        }
        if !s.wait_for("Seat A: y") {
            return Err("my KeyY didn't type \"y\": the guest's layout reached my seat".into());
        }
        Ok(())
    })();
    s.finish(outcome);
}

/// What a guest's device composes reaches the client their seat focuses
/// (its text input, made for that seat): a dead acute then E and an input
/// method's commit type "é日" in the guest's foot, while I type "a" in mine.
#[test]
fn a_guests_composed_text_reaches_their_seats_client() {
    use pw_proto::common::{InputEvent, TextEdit};
    let Some(s) = Setup::new("pwseattext", "seats") else { return };
    let outcome = (|| {
        s.window("org.waymore.SeatsTest")?;
        let me = TestViewer::attach(&s, "me", false);
        let started = Instant::now();
        while !me.has("Seat A") {
            if started.elapsed() > GIVE_UP {
                return Err("my viewer never had the windows".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let guest = TestViewer::attach(&s, "guest", true);
        while !guest.has("Seat B") {
            if started.elapsed() > GIVE_UP {
                return Err("the guest's viewer never had the windows".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        me.click("Seat A");
        guest.click("Seat B");
        let typed = |viewer: &TestViewer, window: &str, code: &str, name: &str, text: Option<&str>| {
            for pressed in [true, false] {
                let events =
                    pw_viewer_sdk::keys::events(code.into(), name.into(), pressed, false, Default::default(), text.filter(|_| pressed));
                for event in events {
                    viewer.send((window.into(), event));
                    std::thread::sleep(Duration::from_millis(40));
                }
            }
        };
        typed(&guest, "Seat B", "Equal", "Dead", None);
        typed(&guest, "Seat B", "KeyE", "é", Some("é"));
        typed(&me, "Seat A", "KeyA", "a", Some("a"));
        guest.send(("Seat B".into(), InputEvent::Text(TextEdit::commit(0, "日"))));
        std::thread::sleep(Duration::from_millis(100));
        typed(&guest, "Seat B", "Enter", "Enter", None);
        typed(&me, "Seat A", "Enter", "Enter", None);
        if !s.wait_for("Seat B: é日") {
            return Err("the guest's foot didn't get \"é日\" from their text".into());
        }
        if !s.wait_for("Seat A: a") {
            return Err("my foot didn't get \"a\"".into());
        }
        Ok(())
    })();
    s.finish(outcome);
}

/// A guest's text for a client without text input (foot with its input
/// method off, on the guest's seat): typed by the guest's seat's own spare
/// keys, as the bridge's own seat's are for X11 apps; my terminal, its
/// input method on, still takes mine as text.
#[test]
fn a_guests_text_reaches_a_client_without_text_input_by_their_spare_keys() {
    use pw_proto::common::{InputEvent, TextEdit};
    let Some(s) = Setup::new("pwseatspare", "seats_no_ime") else { return };
    let outcome = (|| {
        s.window("org.waymore.SeatsTest")?;
        let me = TestViewer::attach(&s, "me", false);
        let started = Instant::now();
        while !me.has("Seat A") {
            if started.elapsed() > GIVE_UP {
                return Err("my viewer never had the windows".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let guest = TestViewer::attach(&s, "guest", true);
        while !guest.has("Seat B") {
            if started.elapsed() > GIVE_UP {
                return Err("the guest's viewer never had the windows".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        me.click("Seat A");
        guest.click("Seat B");
        let typed = |viewer: &TestViewer, window: &str, code: &str, name: &str, text: Option<&str>| {
            for pressed in [true, false] {
                let events =
                    pw_viewer_sdk::keys::events(code.into(), name.into(), pressed, false, Default::default(), text.filter(|_| pressed));
                for event in events {
                    viewer.send((window.into(), event));
                    std::thread::sleep(Duration::from_millis(40));
                }
            }
        };
        typed(&guest, "Seat B", "KeyA", "a", Some("a"));
        guest.send(("Seat B".into(), InputEvent::Text(TextEdit::commit(0, "日本"))));
        me.send(("Seat A".into(), InputEvent::Text(TextEdit::commit(0, "語"))));
        std::thread::sleep(Duration::from_millis(100));
        typed(&guest, "Seat B", "Enter", "Enter", None);
        typed(&me, "Seat A", "Enter", "Enter", None);
        if !s.wait_for("Seat B: a日本") {
            return Err("the guest's foot (input method off) didn't get \"a日本\"".into());
        }
        if !s.wait_for("Seat A: 語") {
            return Err("my foot didn't get \"語\"".into());
        }
        Ok(())
    })();
    s.finish(outcome);
}

/// Two people at once (draft 29): one holds Shift in one terminal while the
/// other, on a seat of their own, types into another. Each gets only its
/// typist's keys, with its own modifiers (foot binds every seat).
#[test]
fn two_people_type_into_two_windows_at_once_on_seats_of_their_own() {
    let Some(s) = Setup::new("pwpz", "seats") else { return };
    let outcome = (|| {
        s.window("org.waymore.SeatsTest")?;
        let (me, guest) = (TestViewer::attach(&s, "me", false), TestViewer::attach(&s, "guest", true));
        let started = Instant::now();
        while !(me.has("Seat A") && guest.has("Seat B")) {
            if started.elapsed() > GIVE_UP {
                return Err("the viewers never had both windows".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        me.click("Seat A");
        guest.click("Seat B");
        me.key("Seat A", "ShiftLeft", true);
        // The guest types while my Shift is down: theirs is lower case.
        for code in ["KeyB", "KeyB"] {
            guest.key("Seat B", code, true);
            guest.key("Seat B", code, false);
        }
        me.key("Seat A", "KeyA", true);
        me.key("Seat A", "KeyA", false);
        me.key("Seat A", "ShiftLeft", false);
        me.key("Seat A", "KeyA", true);
        me.key("Seat A", "KeyA", false);
        guest.key("Seat B", "Enter", true);
        guest.key("Seat B", "Enter", false);
        me.key("Seat A", "Enter", true);
        me.key("Seat A", "Enter", false);
        if !s.wait_for("Seat B: bb") {
            return Err("the guest's window didn't get \"bb\": my Shift reached it, or its keys went elsewhere".into());
        }
        if !s.wait_for("Seat A: Aa") {
            return Err("my window didn't get \"Aa\": my Shift was let go, or the guest's keys reached it".into());
        }
        Ok(())
    })();
    s.finish(outcome);
}

/// A client that binds only the first seat (GTK 4) still gets a guest's
/// keys, on the bridge's own seat.
#[test]
fn a_guests_keys_reach_an_app_that_binds_one_seat() {
    let Some(s) = Setup::new("pwpg", "entry") else { return };
    let outcome = (|| {
        s.window("org.waymore.EntryTest")?;
        let guest = TestViewer::attach(&s, "guest", true);
        let started = Instant::now();
        while !guest.has("Entry") {
            if started.elapsed() > GIVE_UP {
                return Err("the guest never had the window".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        for code in ["KeyH", "KeyI"] {
            guest.key("Entry", code, true);
            guest.key("Entry", code, false);
        }
        if !s.wait_for("text: hi") {
            return Err("the guest's keys didn't reach the entry".into());
        }
        Ok(())
    })();
    s.finish(outcome);
}

/// Key repeat comes only from the viewer (decision 23): a key held 800 ms
/// types one character into a bridged GTK entry (the app doesn't repeat it
/// itself, so a late release can't run on), and a key the viewer repeats
/// twice types three.
/// What a device types or composes reaches a GTK entry behind the bridge
/// as text (decision 23), though the bridge's keymap (US, no table sent)
/// types something else for those keys: a German device's Z, its dead
/// acute then E, and Ö held (a repeat) type "zéöö"; A held, a key the
/// keymap types alike, goes as the key, its commits not typed twice;
/// AltGr+Q as browsers on Windows report it (Control and Alt held) types
/// "@", where
/// Ctrl+Alt+A stays a shortcut; and an input method's preedit, then its
/// commit, type "日本".
#[test]
fn what_the_device_composes_reaches_the_app_as_text() {
    use pw_proto::common::{InputEvent, TextEdit};
    use pw_viewer_sdk::{Effect, Viewer};
    let Some(s) = Setup::new("pwcommit", "entry") else { return };
    let outcome = (|| {
        s._runtime.block_on(async {
            let mut host =
                pw_quic::client::connect(s.addr, &std::fs::read(s.dir.join("host.der")).unwrap(), pw_fec_rs::ReedSolomon::default)
                    .await
                    .map_err(|e| e.to_string())?;
            let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
            host.outgoing.send(viewer.hello("composing")).map_err(|e| e.to_string())?;
            let started = Instant::now();
            let window = loop {
                if started.elapsed() > GIVE_UP {
                    return Err("the entry's window never showed".to_string());
                }
                if let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(100), host.incoming.recv()).await {
                    for effect in viewer.handle(msg).map_err(|e| e.to_string())? {
                        if let Effect::Send(m) = effect {
                            host.outgoing.send(m).map_err(|e| e.to_string())?;
                        }
                    }
                }
                if let Some(w) = viewer.windows().find(|w| w.app_id == "org.waymore.EntryTest").map(|w| w.id) {
                    break w;
                }
            };
            tokio::time::sleep(Duration::from_millis(500)).await;
            // As the SDK makes them: the key, then (pressed) the text it types.
            let typed = |code: &str, name: &str, text: Option<&str>| {
                let mut events = pw_viewer_sdk::keys::events(code.into(), name.into(), true, false, Default::default(), text);
                events.extend(pw_viewer_sdk::keys::events(code.into(), name.into(), false, false, Default::default(), None));
                events
            };
            // The desktop focuses the window first (draft 37), so the entry
            // turns its text input on.
            host.outgoing.send(viewer.input(window, InputEvent::KeyboardFocus { focused: true })).map_err(|e| e.to_string())?;
            tokio::time::sleep(Duration::from_millis(300)).await;
            let mut typing = Vec::new();
            typing.extend(typed("KeyY", "z", Some("z")));
            typing.extend(typed("Equal", "Dead", None));
            typing.extend(typed("KeyE", "é", Some("é")));
            // Each held a while: a repeat and the commit the SDK paces with it.
            let repeated = |code: &str, name: &str| {
                let mut events = pw_viewer_sdk::keys::events(code.into(), name.into(), true, true, Default::default(), None);
                events.push(InputEvent::Text(TextEdit::commit(0, name)));
                events
            };
            let held = |code: &str, name: &str| {
                let mut events = typed(code, name, Some(name));
                let release = events.pop().unwrap();
                events.extend(repeated(code, name));
                events.push(release);
                events
            };
            typing.extend(held("Semicolon", "ö"));
            typing.extend(held("KeyA", "a"));
            // AltGr+Q as browsers on Windows report it, Control and Alt held:
            // "@" is text;
            // Ctrl+Alt+A is still a shortcut, typing nothing.
            let with = |code: &str, name: &str, pressed: bool, text: Option<&str>| {
                pw_viewer_sdk::keys::events(
                    code.into(),
                    name.into(),
                    pressed,
                    false,
                    pw_viewer_sdk::keys::modifiers(false, true, true, false),
                    text,
                )
            };
            typing.extend(pw_viewer_sdk::keys::events(
                "ControlLeft".into(),
                "Control".into(),
                true,
                false,
                pw_viewer_sdk::keys::modifiers(false, true, false, false),
                None,
            ));
            typing.extend(with("AltRight", "AltGraph", true, None));
            typing.extend(with("KeyQ", "@", true, Some("@")));
            typing.extend(with("KeyQ", "@", false, None));
            typing.extend(with("KeyA", "a", true, None));
            typing.extend(with("KeyA", "a", false, None));
            typing.extend(with("AltRight", "AltGraph", false, None));
            typing.extend(pw_viewer_sdk::keys::events("ControlLeft".into(), "Control".into(), false, false, Default::default(), None));
            typing.push(InputEvent::Text(TextEdit::Preedit { revision: 0, text: "にほ".into(), cursor: 2, segments: vec![] }));
            typing.push(InputEvent::Text(TextEdit::commit(0, "日本")));
            // An input method replacing the last character (a conversion
            // redone): deleted through the entry's surrounding text.
            typing.push(InputEvent::Text(TextEdit::Commit { revision: 0, text: "語".into(), delete_before: 1, delete_after: 0 }));
            for event in typing {
                host.outgoing.send(viewer.input(window, event)).map_err(|e| e.to_string())?;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            Ok(())
        })?;
        if !s.wait_for("text: zéööaa@日語") {
            return Err(format!("the entry didn't end as \"zéööaa@日語\":\n{}", s.log()));
        }
        if s.log().lines().any(|l| l.contains("text: zéööaaa")) {
            return Err(format!("a commit typed what its key had:\n{}", s.log()));
        }
        Ok(())
    })();
    s.finish(outcome);
}

/// What the device composes reaches an X11 app too, which has no text
/// input: an input method's commit, a dead key's é and a euro sign typed
/// by keys the bridge binds to them in its keymap (spare keys no viewer
/// sends), its own keys still typing as they did, in GTK's X11 entry
/// through the bridge's Xwayland.
#[test]
fn what_the_device_composes_reaches_an_x11_app() {
    use pw_proto::common::{InputEvent, TextEdit};
    use pw_viewer_sdk::{Effect, Viewer};
    if Command::new("Xwayland").arg("-version").stderr(Stdio::null()).status().map_or(true, |s| !s.success()) {
        return println!("parity: Xwayland isn't installed: skipped");
    }
    let extras = Extras { x11: true, ..Extras::default() };
    let Some(s) = Setup::with("pwcommitx", "entry", &[], extras) else { return };
    let outcome = (|| {
        s._runtime.block_on(async {
            let mut host =
                pw_quic::client::connect(s.addr, &std::fs::read(s.dir.join("host.der")).unwrap(), pw_fec_rs::ReedSolomon::default)
                    .await
                    .map_err(|e| e.to_string())?;
            let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
            host.outgoing.send(viewer.hello("composing")).map_err(|e| e.to_string())?;
            let started = Instant::now();
            let window = loop {
                if started.elapsed() > GIVE_UP {
                    return Err("the entry's window never showed".to_string());
                }
                if let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(100), host.incoming.recv()).await {
                    for effect in viewer.handle(msg).map_err(|e| e.to_string())? {
                        if let Effect::Send(m) = effect {
                            host.outgoing.send(m).map_err(|e| e.to_string())?;
                        }
                    }
                }
                // The app's only window (its app id is X11's class there).
                if let Some(w) = viewer.windows().next().map(|w| w.id) {
                    break w;
                }
            };
            tokio::time::sleep(Duration::from_millis(500)).await;
            let typed = |code: &str, name: &str, text: Option<&str>| {
                let mut events = pw_viewer_sdk::keys::events(code.into(), name.into(), true, false, Default::default(), text);
                events.extend(pw_viewer_sdk::keys::events(code.into(), name.into(), false, false, Default::default(), None));
                events
            };
            host.outgoing.send(viewer.input(window, InputEvent::KeyboardFocus { focused: true })).map_err(|e| e.to_string())?;
            tokio::time::sleep(Duration::from_millis(300)).await;
            let mut typing = Vec::new();
            typing.extend(typed("KeyA", "a", Some("a")));
            typing.extend(typed("Equal", "Dead", None));
            typing.extend(typed("KeyE", "é", Some("é")));
            typing.push(InputEvent::Text(TextEdit::Preedit { revision: 0, text: "にほ".into(), cursor: 2, segments: vec![] }));
            typing.push(InputEvent::Text(TextEdit::commit(0, "日本")));
            typing.push(InputEvent::Text(TextEdit::commit(0, "€é")));
            typing.extend(typed("KeyB", "b", Some("b")));
            // A commit deleting two characters first: by Backspace keys.
            typing.push(InputEvent::Text(TextEdit::Commit { revision: 0, text: "Ω".into(), delete_before: 2, delete_after: 0 }));
            // AltGr+Q as browsers on Windows report it, Control and Alt
            // held: "@", its spare key typed with them let go.
            let mods = pw_viewer_sdk::keys::modifiers(false, true, true, false);
            let with = |code: &str, name: &str, pressed: bool, text: Option<&str>| {
                pw_viewer_sdk::keys::events(code.into(), name.into(), pressed, false, mods, text)
            };
            let control = pw_viewer_sdk::keys::modifiers(false, true, false, false);
            typing.extend(pw_viewer_sdk::keys::events("ControlLeft".into(), "Control".into(), true, false, control, None));
            typing.extend(with("AltRight", "AltGraph", true, None));
            typing.extend(with("KeyQ", "@", true, Some("@")));
            typing.extend(with("KeyQ", "@", false, None));
            typing.extend(with("AltRight", "AltGraph", false, None));
            typing.extend(pw_viewer_sdk::keys::events("ControlLeft".into(), "Control".into(), false, false, Default::default(), None));
            for event in typing {
                host.outgoing.send(viewer.input(window, event)).map_err(|e| e.to_string())?;
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            Ok(())
        })?;
        if !s.wait_for("text: aé日本€Ω@") {
            return Err(format!("the entry didn't end as \"aé日本€Ω@\":\n{}", s.log()));
        }
        Ok(())
    })();
    s.finish(outcome);
}

/// A viewer's keyboard layout table (decision 23) is the bridge's keymap: a
/// German table's Z (`KeyY`), Shift+7 and AltGr+Q type "z/@" in a GTK
/// entry, where the bridge's own US layout typed "y" for the same key
/// before. (Dead keys come from viewers as composing keys and a commit,
/// which the bridge doesn't deliver yet.)
#[test]
fn a_viewers_layout_table_is_the_bridges_keymap() {
    use pw_proto::common::{InputEvent, Key, KeyLevels, KeyboardLayout, Modifiers};
    use pw_viewer_sdk::{Effect, Viewer};
    let Some(s) = Setup::new("pwlayout", "entry") else { return };
    let outcome = (|| {
        s._runtime.block_on(async {
            let mut host =
                pw_quic::client::connect(s.addr, &std::fs::read(s.dir.join("host.der")).unwrap(), pw_fec_rs::ReedSolomon::default)
                    .await
                    .map_err(|e| e.to_string())?;
            let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
            host.outgoing.send(viewer.hello("german")).map_err(|e| e.to_string())?;
            let started = Instant::now();
            let window = loop {
                if started.elapsed() > GIVE_UP {
                    return Err("the entry's window never showed".to_string());
                }
                if let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(100), host.incoming.recv()).await {
                    for effect in viewer.handle(msg).map_err(|e| e.to_string())? {
                        if let Effect::Send(m) = effect {
                            host.outgoing.send(m).map_err(|e| e.to_string())?;
                        }
                    }
                }
                if let Some(w) = viewer.windows().find(|w| w.app_id == "org.waymore.EntryTest").map(|w| w.id) {
                    break w;
                }
            };
            tokio::time::sleep(Duration::from_millis(500)).await;
            let key = |code: &str, name: &str, pressed: bool, modifiers: u32| {
                InputEvent::Key(Key { code: code.into(), key: name.into(), pressed, modifiers: Modifiers(modifiers), ..Default::default() })
            };
            let tap = |code: &str, name: &str, modifiers: u32| [key(code, name, true, modifiers), key(code, name, false, modifiers)];
            // The bridge's own layout first: the key German calls Z types y.
            for event in tap("KeyY", "z", 0) {
                host.outgoing.send(viewer.input(window, event)).map_err(|e| e.to_string())?;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            let levels = |code: &str, levels: &[&str], dead: &[bool]| KeyLevels {
                code: code.into(),
                levels: levels.iter().map(|l| l.to_string()).collect(),
                dead: dead.to_vec(),
            };
            let german = KeyboardLayout {
                keys: vec![
                    levels("KeyY", &["z", "Z", "←", "¥"], &[]),
                    levels("KeyZ", &["y", "Y", "»", "›"], &[]),
                    levels("KeyQ", &["q", "Q", "@", "Ω"], &[]),
                    levels("Digit7", &["7", "/", "{", "⅞"], &[]),
                ],
            };
            // The driving viewer's (this one's, since it typed), to the bridge.
            host.outgoing.send(viewer.keyboard_layout(german)).map_err(|e| e.to_string())?;
            tokio::time::sleep(Duration::from_millis(500)).await;
            const SHIFT: u32 = Modifiers::SHIFT;
            let mut typing = Vec::new();
            typing.extend(tap("KeyY", "z", 0));
            typing.push(key("ShiftLeft", "Shift", true, SHIFT));
            typing.extend(tap("Digit7", "/", SHIFT));
            typing.push(key("ShiftLeft", "Shift", false, 0));
            // AltGr as a Wayland desktop reports it: Right Alt, no Alt bit.
            typing.push(key("AltRight", "AltGraph", true, 0));
            typing.extend(tap("KeyQ", "@", 0));
            typing.push(key("AltRight", "AltGraph", false, 0));
            for event in typing {
                host.outgoing.send(viewer.input(window, event)).map_err(|e| e.to_string())?;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            Ok(())
        })?;
        if !s.wait_for("text: yz/@") {
            return Err(format!("the entry didn't end as \"yz/@\":\n{}", s.log()));
        }
        Ok(())
    })();
    s.finish(outcome);
}

#[test]
fn held_keys_repeat_from_the_viewer_not_the_app() {
    use pw_proto::common::{InputEvent, Key};
    use pw_viewer_sdk::{Effect, Viewer};
    let Some(s) = Setup::new("pwrp", "entry") else { return };
    let outcome = (|| {
        s._runtime.block_on(async {
            let mut host =
                pw_quic::client::connect(s.addr, &std::fs::read(s.dir.join("host.der")).unwrap(), pw_fec_rs::ReedSolomon::default)
                    .await
                    .map_err(|e| e.to_string())?;
            let mut viewer = Viewer::new(pw_codec_zstd::Zstd::new(1).unwrap());
            host.outgoing.send(viewer.hello("repeating")).map_err(|e| e.to_string())?;
            let started = Instant::now();
            let window = loop {
                if started.elapsed() > GIVE_UP {
                    return Err("the entry's window never showed".to_string());
                }
                if let Ok(Some(msg)) = tokio::time::timeout(Duration::from_millis(100), host.incoming.recv()).await {
                    for effect in viewer.handle(msg).map_err(|e| e.to_string())? {
                        if let Effect::Send(m) = effect {
                            host.outgoing.send(m).map_err(|e| e.to_string())?;
                        }
                    }
                }
                if let Some(w) = viewer.windows().find(|w| w.app_id == "org.waymore.EntryTest").map(|w| w.id) {
                    break w;
                }
            };
            tokio::time::sleep(Duration::from_millis(500)).await;
            let key = |code: &str, pressed: bool, repeat: bool| {
                InputEvent::Key(Key { code: code.into(), key: code[3..].to_lowercase(), pressed, repeat, ..Default::default() })
            };
            host.outgoing.send(viewer.input(window, key("KeyA", true, false))).map_err(|e| e.to_string())?;
            tokio::time::sleep(Duration::from_millis(800)).await;
            host.outgoing.send(viewer.input(window, key("KeyA", false, false))).map_err(|e| e.to_string())?;
            host.outgoing.send(viewer.input(window, key("KeyB", true, false))).map_err(|e| e.to_string())?;
            for _ in 0..2 {
                tokio::time::sleep(Duration::from_millis(40)).await;
                host.outgoing.send(viewer.input(window, key("KeyB", true, true))).map_err(|e| e.to_string())?;
            }
            host.outgoing.send(viewer.input(window, key("KeyB", false, false))).map_err(|e| e.to_string())?;
            tokio::time::sleep(Duration::from_millis(300)).await;
            Ok(())
        })?;
        if !s.wait_for("text: abbb") {
            return Err(format!("the entry didn't end as \"abbb\":\n{}", s.log()));
        }
        if s.log().lines().any(|l| l.trim().starts_with("text: aa")) {
            return Err(format!("the app repeated the held key itself:\n{}", s.log()));
        }
        Ok(())
    })();
    s.finish(outcome);
}
