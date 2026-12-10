//! pw-mcp: an MCP server (the Model Context Protocol, JSON-RPC over stdio)
//! that lets a coding agent see and drive the session's apps: list windows,
//! read a window's accessibility tree and act on its elements by id (press
//! a button, focus a field, set a value), type, press keys, click, take a
//! screenshot, focus and close windows. Bridged apps are included: their
//! trees come through the bridge.
//!
//! It's an app like any other (AP, on libap): every tool needs the
//! capability behind it (window control, assistive technology, input
//! injection, screen capture), which it asks for on first use, so the
//! host's prompt asks the user, naming this app id; a grant is remembered,
//! and the user revokes it with `hostctl grant ID CAPABILITY --revoke`. The
//! host's own windows (the prompt itself) refuse every app's control.
//! Password fields' values are never shown.
//!
//!     pw-mcp                                  # app id org.waymore.mcp
//!     pw-mcp --app-id org.waymore.claude      # an id (and grants) of its own per agent
//!     pw-mcp --only org.mozilla.firefox --for 3600   # asks to reach only Firefox, for an hour
//!     claude mcp add waymore -- pw-mcp --app-id org.waymore.claude

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufRead, Write},
    path::PathBuf,
    time::{Duration, Instant},
};

use pw_libap::{
    A11yAction, A11yNode, Capability, Connection, Event, InputEvent, Key, Modifiers, TextEdit,
    control::{ControlRequest, ScriptedInput, WindowCommand, control_reply::Result as Reply, control_request::Command},
};
use serde_json::{Value, json};

/// The MCP revisions this server speaks, newest last.
const PROTOCOL_VERSIONS: [&str; 4] = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
/// How long a reply from the host may take.
const REPLY_WITHIN: Duration = Duration::from_secs(5);
/// How long a window's tree may take to arrive once watching.
const TREE_WITHIN: Duration = Duration::from_secs(2);
/// Windows whose trees are kept; past it, new windows' trees aren't.
const MAX_TREES: usize = 1024;
/// A tree read out: at most this many nodes and bytes of text.
const MAX_NODES_SHOWN: usize = 2000;
const MAX_TEXT_SHOWN: usize = 64 * 1024;
/// A window's tree may hold at most this much (each).
const MAX_TREE_BYTES: usize = 8 << 20;

fn main() {
    let mut args = std::env::args().skip(1);
    let (mut app_id, mut socket, mut ask_for) = ("org.waymore.mcp".to_string(), None, Duration::from_secs(120));
    let mut scope = pw_libap::GrantScope::default();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--app-id" => app_id = args.next().unwrap_or(app_id),
            "--socket" => socket = args.next().map(PathBuf::from),
            "--only" => {
                scope.apps = args.next().map(|a| a.split(',').filter(|s| !s.is_empty()).map(String::from).collect()).unwrap_or_default()
            }
            "--for" => scope.for_seconds = args.next().and_then(|s| s.parse().ok()).unwrap_or(0),
            "--ask-timeout" => ask_for = args.next().and_then(|s| s.parse().ok()).map(Duration::from_secs).unwrap_or(ask_for),
            "-h" | "--help" => {
                println!(
                    "usage: pw-mcp [--app-id ID] [--only APP_ID,...] [--for SECONDS] [--socket PATH] [--ask-timeout SECONDS]   (MCP over stdio)"
                );
                return;
            }
            other => eprintln!("pw-mcp: ignoring {other:?}"),
        }
    }
    let mut server =
        Server { app_id, socket, ask_for, scope, conn: None, granted: BTreeSet::new(), trees: BTreeMap::new(), watching: false, next: 0 };
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(message) => server.message(&message),
            Err(e) => Some(error(Value::Null, -32700, &format!("not JSON: {e}"))),
        };
        if let Some(reply) = reply {
            let _ = writeln!(stdout, "{reply}").and_then(|()| stdout.flush());
        }
    }
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// A window's tree, kept while watching.
struct Watched {
    app_id: String,
    tree: pw_a11y::Tree,
}

struct Server {
    app_id: String,
    socket: Option<PathBuf>,
    /// How long to wait for the user to decide on a capability.
    ask_for: Duration,
    /// What it asks its grants to cover (draft 25): the apps, for how long.
    scope: pw_libap::GrantScope,
    conn: Option<Connection>,
    /// Bound: the capabilities there are (a handful).
    granted: BTreeSet<i32>,
    /// Bound: MAX_TREES (past it, new windows' trees aren't kept), each within MAX_TREE_BYTES.
    trees: BTreeMap<u64, Watched>,
    watching: bool,
    next: u64,
}

impl Server {
    /// One JSON-RPC message: a reply for requests, none for notifications.
    fn message(&mut self, m: &Value) -> Option<Value> {
        let id = m.get("id").cloned()?;
        let method = m.get("method").and_then(Value::as_str).unwrap_or("");
        let params = m.get("params").cloned().unwrap_or(Value::Null);
        let result = match method {
            "initialize" => {
                let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
                let version = PROTOCOL_VERSIONS.iter().find(|v| **v == asked).unwrap_or(&PROTOCOL_VERSIONS[PROTOCOL_VERSIONS.len() - 1]);
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "waymore", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": "See and drive the apps in the user's waymore session. Start with list_windows, then read_window to get a window's accessibility tree; act on elements by their [id] (prefer act over click: it doesn't depend on layout). Each kind of access is asked of the user the first time.",
                })
            }
            "ping" => json!({}),
            "tools/list" => json!({ "tools": tools() }),
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                match self.call(name, &args) {
                    Ok(content) => json!({ "content": content, "isError": false }),
                    Err(e) => json!({ "content": [{ "type": "text", "text": e }], "isError": true }),
                }
            }
            _ => return Some(error(id, -32601, &format!("no method {method:?}"))),
        };
        Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
    }

    fn call(&mut self, name: &str, args: &Value) -> Result<Vec<Value>, String> {
        let window = || args.get("window").and_then(Value::as_u64).ok_or("give the window's id (from list_windows)");
        let text = |s: String| Ok(vec![json!({ "type": "text", "text": s })]);
        match name {
            "list_windows" => {
                self.need(Capability::WindowControl, "to list your windows")?;
                let Reply::Windows(list) = self.control(Command::ListWindows(Default::default()))? else { return Err("no list".into()) };
                let lines: Vec<String> = list
                    .windows
                    .iter()
                    .map(|w| {
                        let parent = if w.parent != 0 { format!(" (belongs to {})", w.parent) } else { String::new() };
                        format!("{}\t{}\t{:?}\t{}x{}{parent}", w.window, w.app_id, w.title, w.width, w.height)
                    })
                    .collect();
                text(if lines.is_empty() { "no windows".into() } else { format!("id\tapp\ttitle\tsize\n{}", lines.join("\n")) })
            }
            "read_window" => {
                let window = window()?;
                self.watch()?;
                let until = Instant::now() + TREE_WITHIN;
                while !self.trees.contains_key(&window) && Instant::now() < until {
                    self.pump(until - Instant::now(), |_| false);
                }
                let w = self.trees.get(&window).ok_or("that window has no accessibility tree (or no such window)")?;
                text(format!("window {window} ({}):\n{}", w.app_id, render(&w.tree)))
            }
            "act" => {
                let (window, node) =
                    (window()?, args.get("node").and_then(Value::as_u64).ok_or("give the element's id (from read_window)")?);
                let action = match args.get("action").and_then(Value::as_str) {
                    Some("click") | None => A11yAction::Click { node },
                    Some("focus") => A11yAction::Focus { node },
                    Some("set_value") => {
                        A11yAction::SetValue { node, value: args.get("value").and_then(Value::as_str).ok_or("give the value")?.to_string() }
                    }
                    Some(other) => return Err(format!("no action {other:?} (click, focus, set_value)")),
                };
                self.watch()?;
                self.conn()?.act_on(window, action).map_err(|e| e.to_string())?;
                text("done".into())
            }
            "type_text" => {
                let window = window()?;
                let typed = args.get("text").and_then(Value::as_str).ok_or("give the text")?;
                self.need(Capability::InputInjection, "to type into your apps")?;
                self.input(window, typing(typed))?;
                text(format!("typed {} characters", typed.chars().count()))
            }
            "press_key" => {
                let window = window()?;
                let key = args.get("key").and_then(Value::as_str).ok_or("give the key's W3C code, such as Enter, KeyS or ArrowDown")?;
                let held: Vec<&str> = args
                    .get("modifiers")
                    .and_then(Value::as_array)
                    .map(|m| m.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let events = pressing(key, &held)?;
                self.need(Capability::InputInjection, "to press keys in your apps")?;
                self.input(window, events)?;
                text("pressed".into())
            }
            "click" => {
                let window = window()?;
                let (x, y) =
                    (args.get("x").and_then(Value::as_f64).ok_or("give x")?, args.get("y").and_then(Value::as_f64).ok_or("give y")?);
                let button = args.get("button").and_then(Value::as_u64).unwrap_or(0) as u32;
                self.need(Capability::InputInjection, "to click in your apps")?;
                let events = vec![
                    InputEvent::PointerMotion { x, y },
                    InputEvent::PointerButton { button, pressed: true },
                    InputEvent::PointerButton { button, pressed: false },
                ];
                self.input(window, events)?;
                text("clicked".into())
            }
            "screenshot" => {
                let window = window()?;
                self.need(Capability::ScreenCapture, "to see your windows")?;
                let Reply::Screenshot(shot) = self.control(Command::Screenshot(WindowCommand { window }))? else {
                    return Err("no picture".into());
                };
                let png = png_of(shot.width, shot.height, shot.format == 2, &shot.pixels)?;
                Ok(vec![json!({ "type": "image", "data": base64(&png), "mimeType": "image/png" })])
            }
            "focus_window" | "close_window" => {
                let window = window()?;
                self.need(Capability::WindowControl, "to manage your windows")?;
                let command = if name == "focus_window" {
                    Command::Focus(WindowCommand { window })
                } else {
                    Command::Close(WindowCommand { window })
                };
                self.control(command)?;
                text("done".into())
            }
            other => Err(format!("no tool {other:?}")),
        }
    }

    /// The connection to the host, made (or made again) as needed.
    fn conn(&mut self) -> Result<&mut Connection, String> {
        if self.conn.is_none() {
            let conn = match &self.socket {
                Some(path) => Connection::connect_to(path, &self.app_id),
                None => Connection::connect(&self.app_id),
            };
            self.conn = Some(conn.map_err(|e| format!("no waymore session to connect to: {e}"))?);
            self.granted.clear();
            self.trees.clear();
            self.watching = false;
        }
        Ok(self.conn.as_mut().expect("just made"))
    }

    /// Handles the host's events until `done` takes one, or `within` passes.
    fn pump(&mut self, within: Duration, mut done: impl FnMut(&Event) -> bool) -> Option<Event> {
        let until = Instant::now() + within;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            let event = self.conn.as_ref()?.wait_event(left.min(Duration::from_millis(100)));
            match event {
                Some(Event::Disconnected) => {
                    self.conn = None;
                    return None;
                }
                Some(e) => {
                    self.note(&e);
                    if done(&e) {
                        return Some(e);
                    }
                }
                None if left.is_zero() => return None,
                None => {}
            }
        }
    }

    /// Keeps what an event says: trees, grants.
    fn note(&mut self, e: &Event) {
        match e {
            Event::A11yTreeOf { window, app_id, update, .. } => {
                if update.reset && update.nodes.is_empty() {
                    self.trees.remove(window);
                    return;
                }
                if !self.trees.contains_key(window) && self.trees.len() >= MAX_TREES {
                    return;
                }
                let w = self
                    .trees
                    .entry(*window)
                    .or_insert_with(|| Watched { app_id: app_id.clone(), tree: pw_a11y::Tree::with_max_bytes(MAX_TREE_BYTES) });
                if w.tree.apply(update).is_err() {
                    self.trees.remove(window);
                }
            }
            Event::A11yWatchEnded { .. } => (self.watching, self.trees) = (false, BTreeMap::new()),
            Event::CapabilityResult { capability, granted: true, .. } => {
                self.granted.insert(*capability as i32);
            }
            Event::CapabilityResult { capability, granted: false, .. } => {
                self.granted.remove(&(*capability as i32));
                if *capability == Capability::AssistiveTechnology {
                    (self.watching, self.trees) = (false, BTreeMap::new());
                }
            }
            _ => {}
        }
    }

    /// Has the capability, asking the user (the host's prompt) if need be.
    fn need(&mut self, capability: Capability, why: &str) -> Result<(), String> {
        self.conn()?;
        self.pump(Duration::ZERO, |_| false);
        if self.granted.contains(&(capability as i32)) {
            return Ok(());
        }
        let reason = format!("An agent ({}) asks {why}", self.app_id);
        let scope = self.scope.clone();
        self.conn()?.request_capability_for(capability, &reason, &scope).map_err(|e| e.to_string())?;
        let answer = self.pump(self.ask_for, |e| matches!(e, Event::CapabilityResult { capability: c, .. } if *c == capability));
        match answer {
            Some(Event::CapabilityResult { granted: true, .. }) => Ok(()),
            Some(_) => Err(format!("the user didn't allow {} for {}", capability_name(capability), self.app_id)),
            None => Err(format!(
                "waiting for the user to decide on {} in the host's prompt; try again once they have",
                capability_name(capability)
            )),
        }
    }

    /// Watching every window's tree (assistive technology).
    fn watch(&mut self) -> Result<(), String> {
        self.need(Capability::AssistiveTechnology, "to read and operate your apps' controls")?;
        if !self.watching {
            self.conn()?.watch_trees(true).map_err(|e| e.to_string())?;
            self.watching = true;
            // The trees come whole at once.
            self.pump(Duration::from_millis(200), |_| false);
        }
        Ok(())
    }

    /// A control command; its result, or the host's error.
    fn control(&mut self, command: Command) -> Result<Reply, String> {
        self.next += 1;
        let id = self.next;
        self.conn()?.host_control(ControlRequest { id, command: Some(command) }).map_err(|e| e.to_string())?;
        match self.pump(REPLY_WITHIN, |e| matches!(e, Event::HostControlReply(r) if r.id == id)) {
            Some(Event::HostControlReply(r)) => match r.result {
                Some(Reply::Error(e)) => Err(e),
                Some(result) => Ok(result),
                None => Err("an empty reply".into()),
            },
            _ => Err("the host didn't answer".into()),
        }
    }

    fn input(&mut self, window: u64, events: Vec<InputEvent>) -> Result<(), String> {
        for event in events {
            self.control(Command::Input(ScriptedInput { window, event: Some(event.to_wire()) }))?;
        }
        Ok(())
    }
}

fn capability_name(c: Capability) -> &'static str {
    match c {
        Capability::WindowControl => "window control",
        Capability::InputInjection => "input injection",
        Capability::ScreenCapture => "screen capture",
        Capability::AssistiveTechnology => "assistive technology",
        _ => "that",
    }
}

/// The tools, with their arguments (JSON Schema) and hints.
fn tools() -> Value {
    let window = json!({ "type": "integer", "description": "The window's id, from list_windows" });
    let read_only = json!({ "readOnlyHint": true });
    json!([
        { "name": "list_windows", "description": "List the session's windows: id, app id, title, size.", "inputSchema": { "type": "object", "properties": {} }, "annotations": read_only },
        { "name": "read_window", "description": "Read a window's accessibility tree: each element's role, [id], name, value and state. Password fields' values are hidden.", "inputSchema": { "type": "object", "properties": { "window": window }, "required": ["window"] }, "annotations": read_only },
        { "name": "act", "description": "Act on an element by its [id] from read_window: click (press a button, toggle a box), focus, or set_value (with value).", "inputSchema": { "type": "object", "properties": { "window": window, "node": { "type": "integer" }, "action": { "type": "string", "enum": ["click", "focus", "set_value"] }, "value": { "type": "string" } }, "required": ["window", "node"] } },
        { "name": "type_text", "description": "Type text into a window, as keys on a US keyboard (other characters as input-method text).", "inputSchema": { "type": "object", "properties": { "window": window, "text": { "type": "string" } }, "required": ["window", "text"] } },
        { "name": "press_key", "description": "Press a key (a W3C KeyboardEvent.code such as Enter, Escape, KeyS, ArrowDown) with modifiers held (control, shift, alt, meta).", "inputSchema": { "type": "object", "properties": { "window": window, "key": { "type": "string" }, "modifiers": { "type": "array", "items": { "type": "string", "enum": ["control", "shift", "alt", "meta"] } } }, "required": ["window", "key"] } },
        { "name": "click", "description": "Click at x, y (logical pixels from the window's top-left); button 0 left, 1 middle, 2 right.", "inputSchema": { "type": "object", "properties": { "window": window, "x": { "type": "number" }, "y": { "type": "number" }, "button": { "type": "integer" } }, "required": ["window", "x", "y"] } },
        { "name": "screenshot", "description": "A picture of a window (PNG).", "inputSchema": { "type": "object", "properties": { "window": window }, "required": ["window"] }, "annotations": read_only },
        { "name": "focus_window", "description": "Bring a window to the front and give it the keys.", "inputSchema": { "type": "object", "properties": { "window": window }, "required": ["window"] } },
        { "name": "close_window", "description": "Ask a window to close (its app may ask to save first).", "inputSchema": { "type": "object", "properties": { "window": window }, "required": ["window"] }, "annotations": { "destructiveHint": true } }
    ])
}

/// A tree read out, one element a line, indented by depth: role, [id],
/// "name", value, states, what can be done. Bounded in nodes and bytes.
fn render(tree: &pw_a11y::Tree) -> String {
    let mut out = String::new();
    let mut shown = 0;
    let mut stack = vec![(tree.root(), 0usize)];
    while let Some((id, depth)) = stack.pop() {
        let Some(n) = tree.get(id) else { continue };
        if shown >= MAX_NODES_SHOWN || out.len() >= MAX_TEXT_SHOWN {
            out.push_str("… (more elements not shown)\n");
            break;
        }
        shown += 1;
        out.push_str(&"  ".repeat(depth.min(32)));
        out.push_str(&line(n, id == tree.focus()));
        out.push('\n');
        stack.extend(n.children.iter().rev().map(|&c| (c, depth + 1)));
    }
    out
}

fn line(n: &A11yNode, focused: bool) -> String {
    let mut s = format!("{} [{}]", n.role, n.id);
    if !n.label.is_empty() {
        s.push_str(&format!(" {:?}", n.label));
    }
    if !n.value.is_empty() {
        let value = if n.states & A11yNode::PROTECTED != 0 { "(hidden)".to_string() } else { format!("{:?}", n.value) };
        s.push_str(&format!(" value={value}"));
    }
    if !n.description.is_empty() {
        s.push_str(&format!(" — {:?}", n.description));
    }
    let states: Vec<&str> = [
        (A11yNode::DISABLED, "disabled"),
        (A11yNode::CHECKED, "checked"),
        (A11yNode::MIXED, "mixed"),
        (A11yNode::EXPANDED, "expanded"),
        (A11yNode::COLLAPSED, "collapsed"),
        (A11yNode::SELECTED, "selected"),
        (A11yNode::EDITABLE, "editable"),
        (A11yNode::READ_ONLY, "read-only"),
        (A11yNode::PROTECTED, "password"),
        (A11yNode::REQUIRED, "required"),
    ]
    .iter()
    .filter(|(bit, _)| n.states & bit != 0)
    .map(|(_, name)| *name)
    .chain(focused.then_some("focused"))
    .collect();
    if !states.is_empty() {
        s.push_str(&format!(" ({})", states.join(", ")));
    }
    let actions: Vec<&str> = [(A11yNode::CAN_CLICK, "click"), (A11yNode::CAN_FOCUS, "focus"), (A11yNode::CAN_SET_VALUE, "set_value")]
        .iter()
        .filter(|(bit, _)| n.actions & bit != 0)
        .map(|(_, name)| *name)
        .collect();
    if !actions.is_empty() {
        s.push_str(&format!(" can: {}", actions.join(", ")));
    }
    s
}

fn key(code: &str, key: &str, modifiers: u32, pressed: bool) -> InputEvent {
    InputEvent::Key(Key { code: code.into(), key: key.into(), pressed, modifiers: Modifiers(modifiers), ..Default::default() })
}

/// Text as key presses on a US keyboard (Shift where it takes one); a
/// character no key types goes as input-method text.
fn typing(text: &str) -> Vec<InputEvent> {
    let mut out = Vec::new();
    for ch in text.chars() {
        let Some((code, shift)) = pw_keymap::us_key(ch) else {
            out.push(InputEvent::Text(TextEdit::commit(0, ch.to_string())));
            continue;
        };
        let mods = if shift { Modifiers::SHIFT } else { 0 };
        if shift {
            out.push(key("ShiftLeft", "Shift", mods, true));
        }
        out.push(key(code, &ch.to_string(), mods, true));
        out.push(key(code, &ch.to_string(), mods, false));
        if shift {
            out.push(key("ShiftLeft", "Shift", 0, false));
        }
    }
    out
}

/// A key pressed and released with modifiers held around it.
fn pressing(code: &str, held: &[&str]) -> Result<Vec<InputEvent>, String> {
    if pw_keymap::evdev_from_code(code).is_none() {
        return Err(format!("no key {code:?} (W3C codes: Enter, Escape, KeyS, ArrowDown...)"));
    }
    let held: Vec<(&str, u32)> = held
        .iter()
        .map(|m| match *m {
            "shift" => Ok(("ShiftLeft", Modifiers::SHIFT)),
            "control" | "ctrl" => Ok(("ControlLeft", Modifiers::CONTROL)),
            "alt" => Ok(("AltLeft", Modifiers::ALT)),
            "meta" | "super" => Ok(("MetaLeft", Modifiers::META)),
            other => Err(format!("no modifier {other:?}")),
        })
        .collect::<Result<_, _>>()?;
    let mods = held.iter().fold(0, |m, (_, bit)| m | bit);
    let mut out: Vec<InputEvent> = held.iter().map(|(c, _)| key(c, c, mods, true)).collect();
    out.push(key(code, code, mods, true));
    out.push(key(code, code, mods, false));
    out.extend(held.iter().rev().map(|(c, _)| key(c, c, 0, false)));
    Ok(out)
}

/// A screenshot (BGRX, or premultiplied BGRA) as an RGBA PNG.
fn png_of(width: u32, height: u32, alpha: bool, pixels: &[u8]) -> Result<Vec<u8>, String> {
    if pixels.len() != width as usize * height as usize * 4 {
        return Err(format!("a picture of {} bytes for {width}x{height}", pixels.len()));
    }
    let rgba: Vec<u8> = pixels.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0], if alpha { p[3] } else { 255 }]).collect();
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header().and_then(|mut w| w.write_image_data(&rgba)).map_err(|e| e.to_string())?;
    Ok(png)
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
        for _ in chunk.len()..3 {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use pw_libap::A11yUpdate;

    fn server() -> Server {
        Server {
            app_id: "test".into(),
            socket: Some("/nonexistent".into()),
            ask_for: Duration::ZERO,
            scope: Default::default(),
            conn: None,
            granted: BTreeSet::new(),
            trees: BTreeMap::new(),
            watching: false,
            next: 0,
        }
    }

    #[test]
    fn it_speaks_mcp_initialize_tools_and_errors() {
        let mut s = server();
        let init = s
            .message(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18" } }))
            .unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18", "the client's revision, when known");
        let newer = s
            .message(&json!({ "jsonrpc": "2.0", "id": 2, "method": "initialize", "params": { "protocolVersion": "2099-01-01" } }))
            .unwrap();
        assert_eq!(newer["result"]["protocolVersion"], PROTOCOL_VERSIONS[PROTOCOL_VERSIONS.len() - 1]);
        assert!(s.message(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).is_none(), "notifications get no reply");
        let listed = s.message(&json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" })).unwrap();
        let names: Vec<&str> = listed["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            ["list_windows", "read_window", "act", "type_text", "press_key", "click", "screenshot", "focus_window", "close_window"]
        );
        assert_eq!(s.message(&json!({ "jsonrpc": "2.0", "id": 4, "method": "nope" })).unwrap()["error"]["code"], -32601);
        // No session: a tool error the agent can read, not a protocol error.
        let call = s
            .message(&json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": { "name": "list_windows", "arguments": {} } }))
            .unwrap();
        assert_eq!(call["result"]["isError"], true);
        assert!(call["result"]["content"][0]["text"].as_str().unwrap().starts_with("no waymore session"));
    }

    #[test]
    fn trees_read_out_with_ids_states_and_actions_and_passwords_hidden() {
        let node = |id, role: &str, label: &str, children: Vec<u64>| A11yNode {
            id,
            role: role.into(),
            label: label.into(),
            children,
            ..Default::default()
        };
        let save = A11yNode { actions: A11yNode::CAN_CLICK | A11yNode::CAN_FOCUS, ..node(3, "Button", "Save", vec![]) };
        let password = A11yNode {
            value: "hunter2".into(),
            states: A11yNode::PROTECTED | A11yNode::EDITABLE,
            ..node(4, "TextInput", "Password", vec![])
        };
        let nodes = [node(1, "Window", "Login", vec![2]), node(2, "Group", "", vec![3, 4]), save, password];
        let mut tree = pw_a11y::Tree::default();
        tree.apply(&A11yUpdate { nodes: nodes.iter().map(pw_a11y::whole).collect(), root: 1, focus: 4, reset: true, ..Default::default() })
            .unwrap();
        let shown = render(&tree);
        assert_eq!(
            shown,
            "Window [1] \"Login\"\n  Group [2]\n    Button [3] \"Save\" can: click, focus\n    TextInput [4] \"Password\" value=(hidden) (editable, password, focused)\n"
        );
        assert!(!shown.contains("hunter2"));
    }

    #[test]
    fn typing_is_us_keys_with_shift_and_text_for_the_rest() {
        let events = typing("Hé");
        assert_eq!(events.len(), 5, "Shift down, H down and up, Shift up, then é as text");
        assert!(matches!(&events[4], InputEvent::Text(TextEdit::Commit { text, .. }) if text == "é"));
        assert_eq!(pressing("KeyS", &["control"]).unwrap().len(), 4);
        assert!(pressing("NoSuchKey", &[]).is_err());
        assert!(pressing("KeyS", &["hyper"]).is_err());
    }

    #[test]
    fn screenshots_are_pngs_and_base64_is_standard() {
        let png = png_of(1, 1, false, &[1, 2, 3, 0]).unwrap();
        assert_eq!(&png[1..4], b"PNG");
        assert!(png_of(2, 2, false, &[0; 4]).is_err());
        assert_eq!(base64(b"Man"), "TWFu");
        assert_eq!(base64(b"Ma"), "TWE=");
    }
}
