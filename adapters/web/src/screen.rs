//! The page's screen: each remote window a panel with chrome the viewer
//! draws (its title, a close button; moved by its title, resized from its
//! corner), its picture on a canvas, and input from the canvas's DOM events
//! as the protocol has it (decision 23: `KeyboardEvent.code` and `.key` are
//! already W3C's).

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
};

use pw_proto::{
    common::{A11yAction, A11yNode, A11yUpdate, AppAction, InputEvent, Selection, WindowStates},
    vp::WindowId,
};
use pw_viewer_sdk::{Presenter, RemoteWindow, UiEvent};
use tokio::sync::mpsc;
use wasm_bindgen::{Clamped, JsCast, prelude::*};
use web_sys::{CanvasRenderingContext2d, Document, Element, HtmlCanvasElement, HtmlElement, ImageData};

/// A wheel's line, in logical pixels (as the desktop viewer's).
const LINE_PIXELS: f64 = 40.0;
/// Where new windows go: each a step down and right of the last.
const CASCADE: (i32, i32) = (32, 32);
const FIRST: (i32, i32) = (24, 24);

pub(crate) type Listener = Closure<dyn FnMut(web_sys::Event)>;

use crate::{
    aria::{Aria, aria},
    clipboard::{Clipboard, OFFERED},
    menus::{self, BarSlot, MenuView},
};

/// A mirrored node's element id: unique in the page.
fn mirror_id(window: WindowId, node: u64) -> String {
    format!("a11y-{window}-{node}")
}

/// The window and node a mirrored element stands for.
fn mirrored(id: &str) -> Option<(WindowId, u64)> {
    let (window, node) = id.strip_prefix("a11y-")?.split_once('-')?;
    Some((window.parse().ok()?, node.parse().ok()?))
}

/// A window's accessibility tree mirrored into the DOM: each node's element
/// and what was written into it. Bound: the window's tree's nodes (the
/// SDK's tree is bounded); nodes gone from the tree are dropped.
pub(crate) type Mirror = BTreeMap<u64, (web_sys::Element, Aria)>;

/// Mirrors `window`'s `tree` into `mirror` again: elements kept and changed
/// where their nodes are, made or dropped as nodes come and go. The root's
/// element, if the tree has one.
pub(crate) fn mirror_tree(
    document: &Document,
    mirror: &mut Mirror,
    window: WindowId,
    tree: &pw_viewer_sdk::A11yTree,
) -> Option<web_sys::Element> {
    // The nodes reachable from the root, parents first (at most the tree's).
    let mut order = Vec::with_capacity(tree.len());
    let mut seen = std::collections::BTreeSet::new();
    if tree.root() != 0 {
        order.push(tree.root());
        seen.insert(tree.root());
    }
    let mut next = 0;
    while next < order.len() {
        if let Some(node) = tree.get(order[next]) {
            for &child in &node.children {
                if tree.get(child).is_some() && seen.insert(child) {
                    order.push(child);
                }
            }
        }
        next += 1;
    }
    mirror.retain(|id, _| seen.contains(id));
    for &id in &order {
        let node = tree.get(id).expect("reachable nodes are in the tree");
        let wanted = aria(node);
        let fresh = match mirror.get(&id) {
            Some((_, had)) if *had == wanted => continue,
            Some((_, had)) => had.tag != wanted.tag,
            None => true,
        };
        let element: web_sys::Element = if fresh {
            document.create_element(wanted.tag).expect("a known element")
        } else {
            let element = mirror[&id].0.clone();
            for name in element.get_attribute_names().iter() {
                if let Some(name) = name.as_string() {
                    let _ = element.remove_attribute(&name);
                }
            }
            element
        };
        let _ = element.set_attribute("id", &mirror_id(window, id));
        if let Some(role) = wanted.role {
            let _ = element.set_attribute("role", role);
        }
        for (name, value) in &wanted.attributes {
            let _ = element.set_attribute(name, value);
        }
        if node.states & A11yNode::FOCUSABLE != 0 || node.actions & A11yNode::CAN_FOCUS != 0 {
            let _ = element.set_attribute("tabindex", "-1");
        }
        mirror.insert(id, (element, wanted));
    }
    // Each element's own text, then its children's elements, in order.
    for &id in &order {
        let node = tree.get(id).expect("reachable nodes are in the tree");
        let (element, aria) = &mirror[&id];
        let children = js_sys::Array::new();
        if let Some(text) = &aria.text {
            children.push(&document.create_text_node(text));
        }
        for child in &node.children {
            if let Some((child, _)) = mirror.get(child) {
                children.push(child);
            }
        }
        element.replace_children_with_node(&children);
    }
    mirror.get(&tree.root()).map(|(root, _)| root.clone())
}

/// Points `element`'s active descendant at `window`'s focused node, if it's
/// mirrored (none without a focus).
pub(crate) fn active_descendant(element: &web_sys::Element, window: WindowId, focus: u64, mirror: &Mirror) {
    match focus {
        0 => {
            let _ = element.remove_attribute("aria-activedescendant");
        }
        focus if mirror.contains_key(&focus) => {
            let _ = element.set_attribute("aria-activedescendant", &mirror_id(window, focus));
        }
        _ => {}
    }
}

/// A window's picture on a canvas, with what the SDK predicts drawn over
/// it (predictive echo): the panels' canvases, and desktop mode's (never
/// shown, drawn onto the desktop where the window is placed).
pub(crate) struct Painted {
    pub(crate) canvas: HtmlCanvasElement,
    context: CanvasRenderingContext2d,
    /// The picture as the canvas takes it (RGBA), kept between frames.
    rgba: Vec<u8>,
    /// The canvas's buffer size, in picture pixels.
    pub(crate) size: (u32, u32),
    /// Something predicted is drawn over the picture (so the next picture
    /// is drawn whole, which takes it away).
    overlaid: bool,
}

impl Painted {
    pub(crate) fn new(canvas: HtmlCanvasElement) -> Painted {
        let context = canvas.get_context("2d").ok().flatten().expect("a 2D context").unchecked_into();
        Painted { canvas, context, rgba: Vec::new(), size: (0, 0), overlaid: false }
    }

    /// Draws `window`'s latest picture: its damaged rows, or all of it when
    /// resized or something is (or was) predicted over it; a predicted
    /// scroll shifts the region's rows, and predicted text is drawn over
    /// it. Whether the canvas was resized; None if there's nothing to draw.
    pub(crate) fn paint(&mut self, window: &RemoteWindow) -> Option<bool> {
        let picture = window.picture.as_ref()?;
        if picture.gpu.is_some() || picture.pixels.is_empty() {
            return None;
        }
        let (width, height) = (picture.width, picture.height);
        let predicted = window.text_prediction.is_some() || window.scroll_prediction.is_some();
        let mut rows = match picture.damage {
            Some([_, y, _, h]) if self.size == (width, height) && !predicted && !self.overlaid => y.min(height)..(y + h).min(height),
            _ => 0..height,
        };
        self.overlaid = predicted;
        let resized = self.size != (width, height);
        if resized {
            self.canvas.set_width(width);
            self.canvas.set_height(height);
            self.rgba.resize(width as usize * height as usize * 4, 0);
            self.size = (width, height);
            rows = 0..height;
        }
        if rows.is_empty() {
            return Some(resized);
        }
        // BGRX (or premultiplied BGRA) to RGBA, the damaged rows only.
        let stride = width as usize * 4;
        let alpha = picture.alpha();
        let span = rows.start as usize * stride..rows.end as usize * stride;
        if window.scroll_prediction.is_some() {
            for (y, out) in (rows.start..rows.end).zip(self.rgba[span.clone()].chunks_exact_mut(stride)) {
                match window.predicted_row(y) {
                    Some(row) => to_rgba(out, row, alpha),
                    // Uncovered and never seen: the page's background.
                    None => out.as_chunks_mut::<4>().0.fill(UNKNOWN),
                }
            }
        } else {
            to_rgba(&mut self.rgba[span.clone()], &picture.pixels[span.clone()], alpha);
        }
        match ImageData::new_with_u8_clamped_array_and_sh(Clamped(&self.rgba[span]), width, rows.end - rows.start) {
            Ok(image) => {
                let _ = self.context.put_image_data(&image, 0.0, f64::from(rows.start));
            }
            Err(e) => tracing::warn!(error = ?e, "a picture the canvas didn't take"),
        }
        if let Some(text) = &window.text_prediction {
            crate::echo::draw(&self.context, &self.rgba, width as usize, height as usize, picture.scale, text);
        }
        Some(resized)
    }
}

/// A remote window's panel.
struct Panel {
    frame: HtmlElement,
    title: HtmlElement,
    picture: Painted,
    /// Kept alive while the panel's elements may call them.
    _listeners: Vec<Listener>,
    resize: (web_sys::ResizeObserver, Closure<dyn FnMut(js_sys::Array)>),
    /// The accessibility tree's mirror, inside the canvas (its fallback
    /// content, which browsers give screen readers).
    mirror: Mirror,
    /// The window's cursor, as the app set it.
    cursor: pw_proto::common::Cursor,
    canvas: HtmlCanvasElement,
    /// The window's menu bar, if it has one, and what the canvas's F10 enters.
    bar: Option<MenuView>,
    bar_slot: BarSlot,
    /// The menu the app last showed, while it's open.
    popup: Option<MenuView>,
    /// The caret the input method was last told (logical pixels in the
    /// window), so its candidates show by it.
    caret: Option<[f64; 4]>,
    /// The canvas's input method, if the browser gives it one, and the
    /// field's text it was last told (before and after the caret).
    ime: Option<crate::ime::Handle>,
    told: (String, String),
    /// The window's icon in its title (hidden without one), and the icon
    /// drawn there.
    icon: (HtmlCanvasElement, pw_proto::common::Icon),
    /// Its app's id, and the title's Actions button (hidden while the app
    /// has none, draft 49).
    app_id: String,
    actions: HtmlElement,
}

impl<'a> menus::Panel<'a> {
    fn of(document: &'a Document, ui: &'a mpsc::UnboundedSender<UiEvent>, window: WindowId, panel: &'a Panel) -> Self {
        menus::Panel { document, ui, window, frame: &panel.frame, canvas: panel.canvas.as_ref() }
    }
}

/// Draws a window's icon in its title: the picture nearest 16 logical
/// pixels at the page's density (the smallest at least that big, else the
/// biggest), or hides it.
fn show_icon(canvas: &HtmlCanvasElement, icon: &pw_proto::common::Icon) {
    let side = 16.0 * web_sys::window().map_or(1.0, |w| w.device_pixel_ratio());
    let size = |i: &&pw_proto::common::IconImage| i.width.min(i.height);
    let big_enough = icon.images.iter().filter(|i| f64::from(size(i)) >= side).min_by_key(size);
    let Some(image) = big_enough.or_else(|| icon.images.iter().max_by_key(size)) else {
        canvas.set_hidden(true);
        return;
    };
    canvas.set_width(image.width);
    canvas.set_height(image.height);
    let mut rgba = vec![0; image.pixels.len()];
    to_rgba(&mut rgba, &image.pixels, true);
    let drawn = ImageData::new_with_u8_clamped_array_and_sh(Clamped(&rgba), image.width, image.height)
        .ok()
        .zip(canvas.get_context("2d").ok().flatten().and_then(|c| c.dyn_into::<CanvasRenderingContext2d>().ok()))
        .map(|(data, context)| context.put_image_data(&data, 0.0, 0.0));
    canvas.set_hidden(drawn.is_none());
}

/// What a predicted scroll uncovers that was never seen (RGBA).
const UNKNOWN: [u8; 4] = [0x30, 0x30, 0x30, 0xff];

/// Picture pixels (BGRX, or with `alpha` premultiplied BGRA) as the
/// canvas takes them (RGBA, not premultiplied): a window's transparent parts
/// show what's under its canvas.
fn to_rgba(out: &mut [u8], bgrx: &[u8], alpha: bool) {
    for (out, p) in out.as_chunks_mut::<4>().0.iter_mut().zip(bgrx.as_chunks::<4>().0) {
        *out = match p[3] {
            _ if !alpha => [p[2], p[1], p[0], 0xff],
            0 => [0; 4],
            0xff => [p[2], p[1], p[0], 0xff],
            a => {
                let straight = |c: u8| ((u32::from(c) * 255 + u32::from(a) / 2) / u32::from(a)).min(255) as u8;
                [straight(p[2]), straight(p[1]), straight(p[0]), a]
            }
        };
    }
}

/// Requests of the page's own for the session's copied files, as paths to
/// download (below the SDK's `FILES_REQUEST`, above the clipboard's reads).
const DOWNLOAD_REQUEST: u32 = 1 << 29;

/// The page's [`Presenter`]: panels in `root`, input sent to `ui`.
pub struct Screen {
    document: Document,
    root: HtmlElement,
    ui: mpsc::UnboundedSender<UiEvent>,
    panels: BTreeMap<WindowId, Panel>,
    next: (i32, i32),
    /// Live regions for apps' announcements: polite, assertive.
    live: [HtmlElement; 2],
    /// Says, plainly, while the session hears this device's microphone and
    /// for which apps (decision 8); a status, so screen readers say it too.
    microphone: MicrophoneStatus,
    /// A Mac's Command key as the session's Ctrl, and Control as its Super
    /// ([`pw_viewer_sdk::keys::command_as_control`]): on by default in a
    /// browser on a Mac. Shared with the key listeners.
    command_as_control: Rc<Cell<bool>>,
    /// What the input aids hold ([`pw_viewer_sdk::aids::Held::shown`]),
    /// shown while there is any; its changes are said through `live`, not
    /// by this, so a latch let go by its key isn't said again.
    held: HtmlElement,
    clipboard: Rc<RefCell<Clipboard>>,
    /// Files pasted into the page, offered to the session (draft 47).
    files: Rc<RefCell<crate::files::DeviceFiles>>,
    /// The PNG the device last pasted, read for the session's `image/png`.
    pasted_image: Rc<RefCell<Option<web_sys::File>>>,
    /// Large cursors: the size to show cursors at (None: the browser's).
    cursor_size: Option<f64>,
    /// Apps' actions by app id (draft 49), as the host last said, read by
    /// windows' Actions buttons. Bound: the SDK's `MAX_ACTION_APPS` (it
    /// passes on no more).
    actions: Rc<RefCell<BTreeMap<String, Vec<AppAction>>>>,
    /// The actions menu open, if one (opening another closes it).
    actions_menu: Rc<RefCell<Option<MenuView>>>,
    /// An app's copied files, pulled for downloading (draft 48), and the
    /// page's notice offering them while the session's clipboard has some.
    downloads: crate::downloads::Downloads,
    copied: HtmlElement,
    /// The last download's object URL, let go when another replaces it.
    download_url: Option<String>,
    /// The page's own listeners (its focus), kept alive with it.
    _page: Vec<Listener>,
}

/// Sends the input a paste shortcut held back, if it still is.
fn release_held(clipboard: &RefCell<Clipboard>, ui: &mpsc::UnboundedSender<UiEvent>) {
    let held = clipboard.borrow_mut().held.take();
    if let Some((window, events)) = held {
        for event in events {
            let _ = ui.send(UiEvent::Input { window, event });
        }
    }
}

/// Offers the device's text to the session, if it's new.
fn offer_device_text(clipboard: &RefCell<Clipboard>, ui: &mpsc::UnboundedSender<UiEvent>, text: String) {
    if clipboard.borrow_mut().device_text(text) {
        let types = OFFERED.iter().map(|t| t.to_string()).collect();
        let _ = ui.send(UiEvent::ClipboardOffer { selection: Selection::Clipboard, types });
    }
}

/// Writes the session's copy to the device; kept to write on focus if the
/// page isn't focused.
fn write_device(clipboard: Rc<RefCell<Clipboard>>, copy: crate::clipboard::Copy) {
    wasm_bindgen_futures::spawn_local(async move {
        let write = crate::clipboard::clipboard_write(copy.text.clone(), copy.html.clone(), copy.png.clone());
        if wasm_bindgen_futures::JsFuture::from(write).await.is_err() {
            clipboard.borrow_mut().unwritten = Some(copy);
        }
    });
}

/// The page's word on the microphone: on, and for whom, or refused and why.
/// The speaker holds one too, to say when the browser refuses it.
#[derive(Clone)]
pub struct MicrophoneStatus(HtmlElement);

impl MicrophoneStatus {
    fn show(&self, text: Option<&str>) {
        self.0.set_text_content(text);
        self.0.set_hidden(text.is_none());
    }

    /// The browser didn't give the microphone (`reason`, a DOMException's
    /// name) to `apps`: said until the session stops asking.
    pub fn refused(&self, reason: &str, apps: &str) {
        self.show(Some(&refusal(reason, apps)));
    }
}

/// What the page says when the browser refuses the microphone, by its reason.
pub fn refusal(reason: &str, apps: &str) -> String {
    match reason {
        "NotAllowedError" | "SecurityError" => {
            format!("Microphone blocked by the browser: {apps} can't hear you. Allow the microphone in this site's settings")
        }
        "NotFoundError" | "OverconstrainedError" => format!("No microphone found: {apps} can't hear you"),
        "NotReadableError" | "AbortError" => format!("The microphone is in use elsewhere: {apps} can't hear you"),
        _ => format!("Microphone unavailable: {apps} can't hear you"),
    }
}

fn element<T: JsCast>(document: &Document, tag: &str) -> T {
    document.create_element(tag).expect("a known element").unchecked_into()
}

fn px(v: impl std::fmt::Display) -> String {
    format!("{v}px")
}

impl Screen {
    /// The page's document.
    pub(crate) fn document(&self) -> &Document {
        &self.document
    }

    /// The element panels go in.
    pub(crate) fn root(&self) -> &HtmlElement {
        &self.root
    }

    /// Apps' actions (draft 49) as the session last gave them, by app id.
    pub(crate) fn known_actions(&self) -> Rc<RefCell<BTreeMap<String, Vec<AppAction>>>> {
        self.actions.clone()
    }

    /// The page's word on the microphone, for the speaker to say it's refused.
    pub fn microphone_status(&self) -> MicrophoneStatus {
        self.microphone.clone()
    }

    /// Panels go in the element with id `root_id`.
    pub fn new(root_id: &str, ui: mpsc::UnboundedSender<UiEvent>) -> Result<Screen, String> {
        let document = web_sys::window().and_then(|w| w.document()).ok_or("no document")?;
        let root: HtmlElement = document.get_element_by_id(root_id).ok_or_else(|| format!("no element #{root_id}"))?.unchecked_into();
        let live = ["polite", "assertive"].map(|politeness| {
            let region: HtmlElement = element(&document, "div");
            region.set_class_name("sr-only");
            let _ = region.set_attribute("aria-live", politeness);
            let _ = root.after_with_node_1(&region);
            region
        });
        let microphone: HtmlElement = element(&document, "p");
        microphone.set_class_name("microphone");
        let _ = microphone.set_attribute("role", "status");
        microphone.set_hidden(true);
        let _ = root.after_with_node_1(&microphone);
        let microphone = MicrophoneStatus(microphone);
        let held: HtmlElement = element(&document, "p");
        held.set_class_name("aids-held");
        held.set_hidden(true);
        let _ = root.after_with_node_1(&held);
        // On the page's focus: the session's text it couldn't write, and the
        // device's text where reading it is already allowed.
        let clipboard = Rc::new(RefCell::new(Clipboard::default()));
        let mut page = Vec::new();
        let window: web_sys::EventTarget = web_sys::window().ok_or("no window")?.unchecked_into();
        let (shared, sender) = (clipboard.clone(), ui.clone());
        listen(&window, "focus", &mut page, move |_| {
            let unwritten = shared.borrow_mut().unwritten.take();
            if let Some(text) = unwritten {
                write_device(shared.clone(), text);
            }
            let (shared, sender) = (shared.clone(), sender.clone());
            wasm_bindgen_futures::spawn_local(async move {
                let read = wasm_bindgen_futures::JsFuture::from(crate::clipboard::clipboard_read_if_allowed()).await;
                if let Some(text) = read.ok().and_then(|t| t.as_string()) {
                    offer_device_text(&shared, &sender, text);
                }
            });
        });
        let (files, pasted_image) = (Rc::default(), Rc::default());
        // The session's copied files: a page can't put them on the device's
        // clipboard, so it offers them as a download.
        let copied: HtmlElement = element(&document, "div");
        copied.set_class_name("copied-files");
        let _ = copied.set_attribute("role", "group");
        let _ = copied.set_attribute("aria-label", "Copied files");
        let said: HtmlElement = element(&document, "span");
        said.set_text_content(Some("The session copied files. "));
        let download: HtmlElement = element(&document, "button");
        download.set_text_content(Some("Download"));
        let _ = copied.append_child(&said);
        let _ = copied.append_child(&download);
        copied.set_hidden(true);
        let _ = root.after_with_node_1(&copied);
        let (sender, asked) = (ui.clone(), std::cell::Cell::new(0u32));
        listen(download.as_ref(), "click", &mut page, move |_| {
            asked.set(asked.get().wrapping_add(1) & (DOWNLOAD_REQUEST - 1));
            let request = DOWNLOAD_REQUEST | asked.get();
            let mime = "text/uri-list".to_string();
            let _ = sender.send(UiEvent::ClipboardRead { request, selection: Selection::Clipboard, mime });
        });
        // What the keys type here, for bridges (decision 23).
        crate::layout::tell(ui.clone());
        Ok(Screen {
            document,
            root,
            ui,
            panels: BTreeMap::new(),
            next: FIRST,
            live,
            microphone,
            command_as_control: Rc::new(Cell::new(on_a_mac())),
            held,
            clipboard,
            files,
            pasted_image,
            cursor_size: None,
            actions: Rc::default(),
            actions_menu: Rc::default(),
            downloads: Default::default(),
            copied,
            download_url: None,
            _page: page,
        })
    }

    /// Hands `download` to the browser, which saves it as it saves any.
    fn save(&mut self, download: &crate::downloads::Download) {
        let parts = js_sys::Array::of1(&js_sys::Uint8Array::from(download.bytes.as_slice()));
        let Ok(blob) = web_sys::Blob::new_with_u8_array_sequence(&parts) else { return };
        let Ok(url) = web_sys::Url::create_object_url_with_blob(&blob) else { return };
        let link: web_sys::HtmlAnchorElement = element(&self.document, "a");
        link.set_href(&url);
        link.set_download(&download.name);
        link.click();
        if let Some(old) = self.download_url.replace(url) {
            let _ = web_sys::Url::revoke_object_url(&old);
        }
    }

    /// A window's Actions button shown while its app has actions.
    /// Whether a Mac's Command key is the session's Ctrl (and Control its
    /// Super), over the default (on on a Mac).
    pub fn set_command_as_control(&self, on: bool) {
        self.command_as_control.set(on);
    }

    /// Has screen readers say `text` (interrupting if assertive).
    fn say(&self, text: &str, assertive: bool) {
        let region = &self.live[usize::from(assertive)];
        region.set_text_content(None);
        region.set_text_content(Some(text));
    }

    fn show_actions(&self, id: WindowId) {
        let Some(panel) = self.panels.get(&id) else { return };
        let some = self.actions.borrow().get(&panel.app_id).is_some_and(|l| !l.is_empty());
        panel.actions.set_hidden(!some);
    }

    /// Where a new window goes: beside its parent if it has one, else the
    /// next step of the cascade.
    fn place(&mut self, window: &RemoteWindow) -> (i32, i32) {
        if let (Some(parent), Some((x, y))) = (self.panels.get(&window.parent), window.offset) {
            let (left, top) = (parent.frame.offset_left(), parent.frame.offset_top());
            return (left + x as i32, top + parent.title.offset_height() + y as i32);
        }
        let at = self.next;
        self.next = (at.0 + CASCADE.0, at.1 + CASCADE.1);
        if self.next.1 > 400 {
            self.next = FIRST;
        }
        at
    }
    /// Listens on `canvas` for drops on window `id` from the device (files
    /// and text from other programs or pages, draft 47): a drag over it is
    /// the device's drag into the session, offered with the types it has
    /// (files as their list), and a drop takes what it carried for the
    /// session's reads.
    pub(crate) fn listen_drops(&self, canvas: &HtmlCanvasElement, id: WindowId, listeners: &mut Vec<Listener>) {
        const COPY: u32 = 1;
        let target: &web_sys::EventTarget = canvas.as_ref();
        let entered = Rc::new(std::cell::Cell::new(false));
        for name in ["dragenter", "dragover"] {
            let (ui, entered) = (self.ui.clone(), entered.clone());
            listen(target, name, listeners, move |e| {
                let e: web_sys::DragEvent = e.unchecked_into();
                let Some(data) = e.data_transfer() else { return };
                let has = |t: &str| data.types().iter().any(|v| v.as_string().as_deref() == Some(t));
                let mut types = Vec::new();
                if has("Files") {
                    types.extend([pw_proto::records::FILE_LIST.to_string(), "text/uri-list".to_string()]);
                }
                if has("text/plain") {
                    types.extend(OFFERED.iter().map(|t| t.to_string()));
                }
                if types.is_empty() {
                    return;
                }
                e.prevent_default();
                data.set_drop_effect("copy");
                // Its types once, as it comes in; then where it is.
                let types = if entered.replace(true) { Vec::new() } else { types };
                let (x, y) = (f64::from(e.offset_x()), f64::from(e.offset_y()));
                let _ = ui.send(UiEvent::DragOver { window: id, x, y, types, actions: COPY });
            });
        }
        let (ui, left) = (self.ui.clone(), entered.clone());
        listen(target, "dragleave", listeners, move |_| {
            if left.replace(false) {
                let _ = ui.send(UiEvent::DragLeave { window: id });
            }
        });
        let (ui, clipboard, files) = (self.ui.clone(), self.clipboard.clone(), self.files.clone());
        listen(target, "drop", listeners, move |e| {
            let e: web_sys::DragEvent = e.unchecked_into();
            if !entered.replace(false) {
                return;
            }
            e.prevent_default();
            let Some(data) = e.data_transfer() else { return };
            let dropped: Vec<web_sys::File> = data.files().map(|l| (0..l.length()).filter_map(|i| l.item(i)).collect()).unwrap_or_default();
            let list = (!dropped.is_empty()).then(|| files.borrow_mut().offer(dropped)).flatten();
            let text = data.get_data("text/plain").ok().filter(|t| !t.is_empty() && t.len() <= crate::clipboard::MAX_TEXT);
            clipboard.borrow_mut().dropped = (list, text);
            let (x, y) = (f64::from(e.offset_x()), f64::from(e.offset_y()));
            let _ = ui.send(UiEvent::Drop { window: id, x, y, action: COPY });
        });
    }

    /// Listens on `canvas` for input to window `id` (its pointer, wheel,
    /// keys, paste and focus, and a screen reader's actions on the mirror
    /// inside it), sent to the shell; `page_height`, what a wheel's page is.
    /// The canvas's input, and its input method's handle if the browser
    /// gives it one (`ime`).
    pub(crate) fn listen_input(
        &self,
        canvas: &HtmlCanvasElement,
        id: WindowId,
        page_height: u32,
        listeners: &mut Vec<Listener>,
    ) -> Option<crate::ime::Handle> {
        let input = {
            let ui = self.ui.clone();
            move |event: InputEvent| {
                let _ = ui.send(UiEvent::Input { window: id, event });
            }
        };
        let target: &web_sys::EventTarget = canvas.as_ref();
        // The browser's input method, where it gives a canvas one.
        let ime = crate::ime::attach(canvas, listeners, std::rc::Rc::new(input.clone()));
        let placed = canvas.clone();
        listen(target, "focus", listeners, move |_| crate::ime::place(&placed));
        let send = input.clone();
        listen(target, "pointermove", listeners, move |e| {
            let e: web_sys::MouseEvent = e.unchecked_into();
            send(InputEvent::PointerMotion { x: f64::from(e.offset_x()), y: f64::from(e.offset_y()) });
        });
        let (send, focus) = (input.clone(), canvas.clone());
        listen(target, "pointerdown", listeners, move |e| {
            let e: web_sys::PointerEvent = e.unchecked_into();
            e.prevent_default();
            let _ = focus.focus();
            let _ = focus.set_pointer_capture(e.pointer_id());
            send(InputEvent::PointerMotion { x: f64::from(e.offset_x()), y: f64::from(e.offset_y()) });
            send(InputEvent::PointerButton { button: e.button().max(0) as u32, pressed: true });
        });
        let send = input.clone();
        listen(target, "pointerup", listeners, move |e| {
            let e: web_sys::PointerEvent = e.unchecked_into();
            send(InputEvent::PointerButton { button: e.button().max(0) as u32, pressed: false });
        });
        let send = input.clone();
        listen(target, "pointerleave", listeners, move |_| send(InputEvent::PointerLeave));
        let (send, height) = (input.clone(), page_height);
        listen(target, "wheel", listeners, move |e| {
            let e: web_sys::WheelEvent = e.unchecked_into();
            e.prevent_default();
            let unit = match e.delta_mode() {
                web_sys::WheelEvent::DOM_DELTA_LINE => LINE_PIXELS,
                web_sys::WheelEvent::DOM_DELTA_PAGE => f64::from(height),
                _ => 1.0,
            };
            send(InputEvent::Scroll { dx: e.delta_x() * unit, dy: e.delta_y() * unit });
        });
        listen(target, "contextmenu", listeners, |e| e.prevent_default());
        for (name, pressed) in [("keydown", true), ("keyup", false)] {
            let send = input.clone();
            let (clipboard, ui, command) = (self.clipboard.clone(), self.ui.clone(), self.command_as_control.clone());
            listen(target, name, listeners, move |e| {
                let e: web_sys::KeyboardEvent = e.unchecked_into();
                let modifiers = pw_viewer_sdk::keys::modifiers(e.shift_key(), e.ctrl_key(), e.alt_key(), e.meta_key());
                let text = if pressed { typed(&e) } else { None };
                let mut events = pw_viewer_sdk::keys::events(e.code(), e.key(), pressed, e.repeat(), modifiers, text.as_deref());
                if command.get() {
                    events = events.into_iter().map(pw_viewer_sdk::keys::command_as_control).collect();
                }
                // A key the input method takes ("Process" while it
                // composes): marked so, and left to it, its text coming as
                // the composition's (`ime`).
                if e.is_composing() || e.key() == "Process" {
                    for mut event in events {
                        if let InputEvent::Key(k) = &mut event {
                            k.composing = true;
                        }
                        send(event);
                    }
                    return;
                }
                let paste = pressed && crate::clipboard::is_paste(&e.code(), e.ctrl_key(), e.shift_key(), e.alt_key(), e.meta_key());
                if paste {
                    // Held for the paste event the browser fires next (its
                    // default action), which offers the device's text first;
                    // sent anyway if none comes.
                    release_held(&clipboard, &ui);
                    clipboard.borrow_mut().held = Some((id, events));
                    let (clipboard, ui) = (clipboard.clone(), ui.clone());
                    wasm_bindgen_futures::spawn_local(async move {
                        crate::sleep_ms(0).await;
                        release_held(&clipboard, &ui);
                    });
                    return;
                }
                e.prevent_default();
                release_held(&clipboard, &ui);
                for event in events {
                    send(event);
                }
            });
        }
        let (clipboard, ui, files, image) = (self.clipboard.clone(), self.ui.clone(), self.files.clone(), self.pasted_image.clone());
        listen(target, "paste", listeners, move |e| {
            e.prevent_default();
            let e: web_sys::ClipboardEvent = e.unchecked_into();
            let data = e.clipboard_data();
            let get = |t: &str| data.as_ref().and_then(|d| d.get_data(t).ok()).filter(|s| !s.is_empty());
            let (text, html) = (get("text/plain"), get("text/html"));
            // Files (a browser gives their contents, never paths): listed
            // for the session, read from here when an app pastes them. A
            // PNG among them (a copied picture comes as one) is offered as
            // an image too.
            let pasted: Vec<web_sys::File> =
                data.as_ref().and_then(|d| d.files()).map(|l| (0..l.length()).filter_map(|i| l.item(i)).collect()).unwrap_or_default();
            let png = pasted.iter().find(|f| f.type_() == crate::clipboard::PNG).cloned();
            let list = (!pasted.is_empty()).then(|| files.borrow_mut().offer(pasted)).flatten();
            let types = clipboard.borrow_mut().device_paste(text, html, png.is_some(), list);
            if let Some(types) = types {
                *image.borrow_mut() = png;
                let _ = ui.send(UiEvent::ClipboardOffer { selection: Selection::Clipboard, types });
            }
            release_held(&clipboard, &ui);
        });
        for (name, focused) in [("focus", true), ("blur", false)] {
            let send = input.clone();
            listen(target, name, listeners, move |_| send(InputEvent::KeyboardFocus { focused }));
        }
        // A screen reader's clicks and focus moves on the mirror, as the
        // app's own accessibility actions (its window's, by the element).
        for (name, click) in [("click", true), ("focusin", false)] {
            let ui = self.ui.clone();
            listen(target, name, listeners, move |e| {
                let node = e.target().and_then(|t| t.dyn_into::<web_sys::Element>().ok()).and_then(|t| mirrored(&t.id()));
                if let Some((window, node)) = node {
                    let action = if click { A11yAction::Click { node } } else { A11yAction::Focus { node } };
                    let _ = ui.send(UiEvent::A11yAction { window, action });
                }
            });
        }
        ime
    }
}

/// Whether the browser runs on a Mac (or an iPad or iPhone, whose
/// keyboards have Command too).
fn on_a_mac() -> bool {
    let platform = web_sys::window().and_then(|w| w.navigator().platform().ok()).unwrap_or_default();
    platform.starts_with("Mac") || platform.starts_with("iP")
}

/// The text a key types, if any: a single character, unless a shortcut
/// modifier is held (AltGr's characters type, though browsers report it as
/// Control and Alt on some systems).
fn typed(event: &web_sys::KeyboardEvent) -> Option<String> {
    let key = event.key();
    let shortcut = (event.ctrl_key() || event.meta_key()) && !event.get_modifier_state("AltGraph");
    (key.chars().count() == 1 && !shortcut).then_some(key)
}

/// The focused text field's caret to the input method, if it moved, so its
/// candidates show by it.
fn tell_caret(panel: &mut Panel, window: &RemoteWindow) {
    let caret = window
        .text_field
        .as_ref()
        .filter(|(field, _)| field.enabled)
        .and_then(|(field, _)| field.caret.as_ref()?.rect.map(|r| [r.x, r.y, r.width, r.height]));
    if caret != panel.caret {
        panel.caret = caret;
        if let Some(caret) = caret {
            crate::ime::caret(&panel.canvas, caret);
        }
    }
    // And its text, for the input method's edits around the caret.
    let (before, after) = field_text(window);
    if let Some(ime) = &panel.ime
        && (before, after) != (panel.told.0.as_str(), panel.told.1.as_str())
    {
        panel.told = (before.to_string(), after.to_string());
        crate::ime::field(ime, before, after);
    }
}

/// A window's focused field's text before and after the caret, as the
/// session mirrors it (none: no field, or a sensitive one).
pub(crate) fn field_text(window: &RemoteWindow) -> (&str, &str) {
    match window.text_field.as_ref().map(|(f, _)| f).filter(|f| f.enabled && f.hints & 1 == 0) {
        Some(f) => (f.before.as_str(), f.after.as_str()),
        None => ("", ""),
    }
}

pub(crate) fn listen(target: &web_sys::EventTarget, name: &str, listeners: &mut Vec<Listener>, f: impl FnMut(web_sys::Event) + 'static) {
    let listener = Closure::<dyn FnMut(web_sys::Event)>::new(f);
    target.add_event_listener_with_callback(name, listener.as_ref().unchecked_ref()).expect("listening");
    listeners.push(listener);
}

impl Presenter for Screen {
    fn app_actions(&mut self, app_id: &str, actions: &[AppAction]) {
        let mut known = self.actions.borrow_mut();
        if actions.is_empty() {
            known.remove(app_id);
        } else {
            known.insert(app_id.to_string(), actions.to_vec());
        }
        drop(known);
        // An open menu of what's changed goes (its items were the old ones).
        *self.actions_menu.borrow_mut() = None;
        let ids: Vec<WindowId> = self.panels.iter().filter(|(_, p)| p.app_id == app_id).map(|(&id, _)| id).collect();
        for id in ids {
            self.show_actions(id);
        }
    }

    fn window_added(&mut self, window: &RemoteWindow) {
        let id = window.id;
        let (left, top) = self.place(window);
        let frame: HtmlElement = element(&self.document, "section");
        frame.set_class_name("window");
        let style = frame.style();
        let _ = style.set_property("left", &px(left));
        let _ = style.set_property("top", &px(top));
        let title: HtmlElement = element(&self.document, "header");
        let icon: HtmlCanvasElement = element(&self.document, "canvas");
        icon.set_class_name("icon");
        let _ = icon.set_attribute("aria-hidden", "true");
        icon.set_hidden(true);
        let _ = title.append_child(&icon);
        let name: HtmlElement = element(&self.document, "span");
        name.set_text_content(Some(&window.title));
        let close: HtmlElement = element(&self.document, "button");
        close.set_text_content(Some("×"));
        let _ = close.set_attribute("aria-label", "Close");
        // The app's actions (draft 49), as a jump list on Windows.
        let actions: HtmlElement = element(&self.document, "button");
        actions.set_class_name("actions");
        actions.set_text_content(Some("⋯"));
        let _ = actions.set_attribute("aria-label", "Actions");
        let _ = actions.set_attribute("aria-haspopup", "menu");
        actions.set_hidden(true);
        let _ = title.append_child(&name);
        let _ = title.append_child(&actions);
        let _ = title.append_child(&close);
        let canvas: HtmlCanvasElement = element(&self.document, "canvas");
        let _ = canvas.set_attribute("tabindex", "0");
        let _ = canvas.set_attribute("role", "application");
        let _ = canvas.set_attribute("aria-roledescription", "remote window");
        let _ = canvas.set_attribute("aria-label", &window.title);
        let _ = frame.set_attribute("aria-label", &window.title);
        canvas.set_width(window.width.max(1));
        canvas.set_height(window.height.max(1));
        let _ = canvas.style().set_property("width", &px(window.width));
        let _ = canvas.style().set_property("height", &px(window.height));
        let _ = frame.append_child(&title);
        let _ = frame.append_child(&canvas);
        let _ = self.root.append_child(&frame);
        let mut listeners = Vec::new();
        // F10 enters the window's menu bar, if it has one (before the
        // window's own keys, which then don't hear it).
        let bar_slot = BarSlot::default();
        let slot = bar_slot.clone();
        listen(canvas.as_ref(), "keydown", &mut listeners, move |e| {
            let k: &web_sys::KeyboardEvent = e.unchecked_ref();
            let plain = !(k.shift_key() || k.ctrl_key() || k.alt_key() || k.meta_key());
            if k.key() == "F10" && plain && crate::menus::enter(&slot) {
                e.prevent_default();
                e.stop_immediate_propagation();
            }
        });
        let ime = self.listen_input(&canvas, id, window.height, &mut listeners);
        self.listen_drops(&canvas, id, &mut listeners);
        let ui = self.ui.clone();
        listen(close.as_ref(), "click", &mut listeners, move |_| {
            let _ = ui.send(UiEvent::Close { window: id });
        });
        {
            let (document, ui, app_id, known) = (self.document.clone(), self.ui.clone(), window.app_id.clone(), self.actions.clone());
            let (frame, canvas, button, open) = (frame.clone(), canvas.clone(), actions.clone(), self.actions_menu.clone());
            listen(actions.as_ref(), "click", &mut listeners, move |_| {
                let known = known.borrow();
                let Some(list) = known.get(&app_id).filter(|l| !l.is_empty()) else { return };
                let r = button.get_bounding_client_rect();
                let panel = menus::Panel { document: &document, ui: &ui, window: id, frame: &frame, canvas: canvas.as_ref() };
                // One open at a time: another's goes.
                *open.borrow_mut() = Some(MenuView::actions(&panel, &app_id, list, (r.left(), r.bottom())));
            });
        }
        // Moved by its title: the viewer's own, nothing to tell the session.
        // Not from its buttons, whose clicks the pointer's capture would take.
        let dragging = std::rc::Rc::new(std::cell::Cell::new(None::<(i32, i32)>));
        let (from, header) = (dragging.clone(), title.clone());
        listen(title.as_ref(), "pointerdown", &mut listeners, move |e| {
            let on_button =
                e.target().and_then(|t| t.dyn_into::<Element>().ok()).is_some_and(|t| t.closest("button").ok().flatten().is_some());
            if on_button {
                return;
            }
            let e: web_sys::PointerEvent = e.unchecked_into();
            from.set(Some((e.client_x(), e.client_y())));
            let _ = header.set_pointer_capture(e.pointer_id());
        });
        let (from, moved) = (dragging.clone(), frame.clone());
        listen(title.as_ref(), "pointermove", &mut listeners, move |e| {
            let e: web_sys::PointerEvent = e.unchecked_into();
            if let Some((x, y)) = from.get() {
                let (dx, dy) = (e.client_x() - x, e.client_y() - y);
                let _ = moved.style().set_property("left", &px(moved.offset_left() + dx));
                let _ = moved.style().set_property("top", &px(moved.offset_top() + dy));
                from.set(Some((e.client_x(), e.client_y())));
            }
        });
        let from = dragging;
        listen(title.as_ref(), "pointerup", &mut listeners, move |_| from.set(None));
        // Resized from its corner (CSS): the canvas's new logical size goes to the app.
        let (ui, shown) = (self.ui.clone(), std::cell::Cell::new((window.width, window.height)));
        let observer = Closure::<dyn FnMut(js_sys::Array)>::new(move |entries: js_sys::Array| {
            let Some(entry) = entries.get(0).dyn_into::<web_sys::ResizeObserverEntry>().ok() else { return };
            let rect = entry.content_rect();
            let size = (rect.width().round().max(1.0) as u32, rect.height().round().max(1.0) as u32);
            if size != shown.get() {
                shown.set(size);
                let scale = web_sys::window().map_or(1.0, |w| w.device_pixel_ratio());
                let _ = ui.send(UiEvent::Resize { window: id, width: size.0, height: size.1, scale, states: WindowStates::default() });
            }
        });
        let resize = web_sys::ResizeObserver::new(observer.as_ref().unchecked_ref()).expect("a resize observer");
        resize.observe(&canvas);
        // Draw at the device's pixel density, so text stays sharp.
        let scale = web_sys::window().map_or(1.0, |w| w.device_pixel_ratio());
        if scale != 1.0 {
            let _ = self.ui.send(UiEvent::Resize {
                window: id,
                width: window.width,
                height: window.height,
                scale,
                states: WindowStates::default(),
            });
        }
        self.panels.insert(
            id,
            Panel {
                frame,
                title: name,
                picture: Painted::new(canvas.clone()),
                _listeners: listeners,
                resize: (resize, observer),
                mirror: BTreeMap::new(),
                cursor: Default::default(),
                canvas,
                bar: None,
                bar_slot,
                popup: None,
                caret: None,
                ime,
                told: Default::default(),
                icon: (icon, Default::default()),
                app_id: window.app_id.clone(),
                actions,
            },
        );
        self.show_actions(id);
        self.window_changed(window);
    }

    /// The window's menu bar drawn, changed or taken away as the app has it.
    fn window_changed(&mut self, window: &RemoteWindow) {
        let Some(panel) = self.panels.get_mut(&window.id) else { return };
        tell_caret(panel, window);
        if panel.icon.1 != window.icon {
            panel.icon.1 = window.icon.clone();
            show_icon(&panel.icon.0, &window.icon);
        }
        let wanted = &window.menu_bar;
        if panel.bar.as_ref().map(|b| b.menu()).as_ref() == Some(wanted) || (panel.bar.is_none() && wanted.items.is_empty()) {
            return;
        }
        *panel.bar_slot.borrow_mut() = None;
        panel.bar = None;
        if !wanted.items.is_empty() {
            let bar = MenuView::bar(&menus::Panel::of(&self.document, &self.ui, window.id, panel), wanted.clone());
            *panel.bar_slot.borrow_mut() = Some(bar.slot());
            panel.bar = Some(bar);
        }
    }

    /// A menu the app shows, drawn at its anchor (any it showed before gone).
    fn show_menu(&mut self, window: &RemoteWindow, menu: u32, items: &pw_proto::common::Menu, anchor: pw_proto::common::Rect) {
        let Some(panel) = self.panels.get_mut(&window.id) else {
            let _ = self.ui.send(UiEvent::MenuChoice { window: window.id, menu, item: 0 });
            return;
        };
        panel.popup = None;
        let r = panel.canvas.get_bounding_client_rect();
        let place = pw_proto::common::Rect { x: r.left(), y: r.top(), width: r.width(), height: r.height() };
        let at = menus::below(anchor, place, (f64::from(window.width), f64::from(window.height)));
        let view = MenuView::popup(&menus::Panel::of(&self.document, &self.ui, window.id, panel), menu, items.clone(), at);
        panel.popup = Some(view);
    }

    fn window_removed(&mut self, id: WindowId) {
        if let Some(panel) = self.panels.remove(&id) {
            panel.resize.0.disconnect();
            panel.frame.remove();
        }
    }

    fn title_changed(&mut self, window: &RemoteWindow) {
        if let Some(panel) = self.panels.get(&window.id) {
            panel.title.set_text_content(Some(&window.title));
            let _ = panel.picture.canvas.set_attribute("aria-label", &window.title);
            let _ = panel.frame.set_attribute("aria-label", &window.title);
        }
    }

    fn present(&mut self, window: &RemoteWindow) {
        let Some(panel) = self.panels.get_mut(&window.id) else { return };
        // Predictive echo (the SDK's) is drawn over the picture.
        if panel.picture.paint(window) == Some(true) {
            let style = panel.picture.canvas.style();
            let _ = style.set_property("width", &px(window.width));
            let _ = style.set_property("height", &px(window.height));
        }
        tell_caret(panel, window);
    }

    /// The tree mirrored again into the canvas: elements kept and changed
    /// where their nodes are, made or dropped as nodes come and go.
    fn accessibility_changed(&mut self, window: &RemoteWindow, _update: &A11yUpdate) {
        let Some(panel) = self.panels.get_mut(&window.id) else { return };
        match mirror_tree(&self.document, &mut panel.mirror, window.id, &window.a11y) {
            Some(root) => panel.picture.canvas.replace_children_with_node_1(&root),
            None => panel.picture.canvas.replace_children_with_node_0(),
        }
        active_descendant(&panel.picture.canvas, window.id, window.a11y.focus(), &panel.mirror);
    }

    fn clipboard_offered(&mut self, selection: Selection, types: &[String]) {
        if selection == Selection::Clipboard {
            self.copied.set_hidden(!types.iter().any(|t| t == pw_proto::records::FILE_LIST));
        }
        let reads = self.clipboard.borrow_mut().session_offered(selection, types);
        for (request, mime) in reads {
            let _ = self.ui.send(UiEvent::ClipboardRead { request, selection, mime });
        }
    }

    fn clipboard_request(&mut self, request: u32, selection: Selection, mime: &str) -> bool {
        // The pasted picture, read from its File.
        let image = (selection == Selection::Clipboard && mime == crate::clipboard::PNG && self.clipboard.borrow().device_png)
            .then(|| self.pasted_image.borrow().clone())
            .flatten();
        if let Some(file) = image {
            let ui = self.ui.clone();
            wasm_bindgen_futures::spawn_local(async move {
                let data = wasm_bindgen_futures::JsFuture::from(file.array_buffer())
                    .await
                    .ok()
                    .and_then(|b| b.dyn_into::<js_sys::ArrayBuffer>().ok())
                    .map(|b| bytes::Bytes::from(js_sys::Uint8Array::new(&b).to_vec()))
                    .filter(|d| d.len() <= crate::clipboard::MAX_TEXT);
                let _ = ui.send(UiEvent::ClipboardData { request, data });
            });
            return true;
        }
        let data = self.clipboard.borrow().answer_data(selection, mime);
        let _ = self.ui.send(UiEvent::ClipboardData { request, data });
        true
    }

    fn file_read(&mut self, read: u32, transfer: u32, entry: u32, offset: u64, length: u32) -> bool {
        self.files.borrow().read(read, transfer, entry, offset, length, &self.ui)
    }

    fn file_store(&mut self, op: &pw_files::Store) {
        self.downloads.apply(op);
    }

    fn clipboard_contents(&mut self, request: u32, data: Option<&[u8]>) {
        if request & DOWNLOAD_REQUEST != 0 {
            let download = data.and_then(|d| self.downloads.download(&bytes::Bytes::copy_from_slice(d)));
            match download {
                Some(d) => self.save(&d),
                None => tracing::warn!("the session's copied files couldn't be pulled"),
            }
            return;
        }
        let copy = self.clipboard.borrow_mut().session_data(request, data);
        if let Some(copy) = copy {
            write_device(self.clipboard.clone(), copy);
        }
    }

    fn microphone_in_use(&mut self, apps: &[String]) {
        let on = (!apps.is_empty()).then(|| format!("Microphone on: heard by {}", apps.join(", ")));
        self.microphone.show(on.as_deref());
    }

    fn announce(&mut self, _window: &RemoteWindow, text: &str, assertive: bool) {
        self.say(text, assertive);
    }

    /// Shown at the page's top left; each change said.
    fn aids_held(&mut self, held: &pw_viewer_sdk::aids::Held, before: &pw_viewer_sdk::aids::Held) {
        let shown = held.shown();
        self.held.set_text_content(shown.as_deref());
        self.held.set_hidden(shown.is_none());
        if let Some(told) = held.told(before) {
            self.say(&told, false);
        }
    }

    fn focus(&mut self, window: &RemoteWindow) {
        if let Some(panel) = self.panels.get(&window.id) {
            let _ = panel.picture.canvas.focus();
        }
    }

    /// The pointer over the window's canvas looks as the app says.
    fn cursor(&mut self, window: &RemoteWindow, cursor: &pw_proto::common::Cursor) {
        if let Some(panel) = self.panels.get_mut(&window.id) {
            panel.cursor = cursor.clone();
            let _ = panel.picture.canvas.style().set_property("cursor", &crate::cursor::css(&self.document, cursor, self.cursor_size));
        }
    }

    /// Large cursors: every window's cursor again at the new size.
    fn settings_changed(&mut self, settings: &pw_proto::common::AccessibilitySettings) {
        let size = crate::cursor::size(settings.cursor_size, 1.0);
        if size == self.cursor_size {
            return;
        }
        self.cursor_size = size;
        for panel in self.panels.values() {
            let css = crate::cursor::css(&self.document, &panel.cursor, size);
            let _ = panel.picture.canvas.style().set_property("cursor", &css);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transparent_parts_reach_the_canvas_unpremultiplied() {
        // Clear, half-transparent red, opaque blue; then the same pixels
        // said opaque (the fourth byte unused).
        let picture = [0, 0, 0, 0, 0, 0, 128, 128, 255, 0, 0, 255];
        let mut out = [0; 12];
        to_rgba(&mut out, &picture, true);
        assert_eq!(out, [0, 0, 0, 0, 255, 0, 0, 128, 0, 0, 255, 255]);
        to_rgba(&mut out, &picture, false);
        assert_eq!(out, [0, 0, 0, 255, 128, 0, 0, 255, 0, 0, 255, 255]);
    }

    #[test]
    fn a_refused_microphone_says_why_and_for_whom() {
        let says = |reason| refusal(reason, "org.example.Call");
        assert!(says("NotAllowedError").contains("blocked by the browser") && says("NotAllowedError").contains("site's settings"));
        assert!(says("NotFoundError").starts_with("No microphone found"));
        assert!(says("NotReadableError").contains("in use elsewhere"));
        assert!(says("").starts_with("Microphone unavailable"));
        for reason in ["NotAllowedError", "NotFoundError", "NotReadableError", "TypeError"] {
            assert!(says(reason).contains("org.example.Call can't hear you"), "{reason}");
        }
    }

    #[test]
    fn mirrored_elements_name_their_nodes() {
        assert_eq!(mirrored(&mirror_id(7, 12345)), Some((7, 12345)));
        for other in ["", "a11y-", "a11y-7", "a11y-7-x", "a11y-x-7", "root", "a11y7-1"] {
            assert_eq!(mirrored(other), None, "{other}");
        }
    }
}
