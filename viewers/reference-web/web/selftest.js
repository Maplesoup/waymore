// For testkit/tests/web_page.rs, loaded only with #selftest: reports what the
// page shows (the picture, the accessibility mirror) to the test's server,
// then clicks and types in the first window through the DOM, as a person
// would, and presses the mirrored button, as a screen reader would; then
// what the page's audio played, what it wrote to the clipboard, a paste, and
// the microphone shown on and off (Chromium's fake one, which the test fills).
async function report(what) {
  await fetch("/report", { method: "POST", body: JSON.stringify(what) });
}

// The page's console and errors, to the test, which prints them if it fails.
export function capture() {
  const send = (level, args) =>
    fetch("/report", { method: "POST", body: JSON.stringify({ step: "log", level, text: args.map(String).join(" ") }) });
  for (const level of ["log", "info", "warn", "error"]) {
    const original = console[level].bind(console);
    console[level] = (...args) => {
      original(...args);
      send(level, args);
    };
  }
  addEventListener("error", (e) => send("error", [e.message, `${e.filename}:${e.lineno}`]));
  addEventListener("unhandledrejection", (e) => send("error", ["unhandled", e.reason]));
  // The caret's bounds the page gives an input method, recorded.
  if (globalThis.EditContext) {
    const bounds = EditContext.prototype.updateSelectionBounds;
    EditContext.prototype.updateSelectionBounds = function (rect) {
      globalThis.waymoreSelectionBounds = { rect, of: this };
      return bounds.call(this, rect);
    };
  }
  // What the page writes to the browser's clipboard, recorded (and still written).
  globalThis.waymoreClipboardWrites = [];
  globalThis.waymoreClipboardItems = [];
  if (navigator.clipboard) {
    // Rich writes: each item's types and contents (text as text, others
    // by their bytes), recorded.
    const writeItems = navigator.clipboard.write.bind(navigator.clipboard);
    navigator.clipboard.write = async (items) => {
      for (const item of items) {
        const got = {};
        for (const type of item.types) {
          const blob = await item.getType(type);
          got[type] = type.startsWith("text/") ? await blob.text() : Array.from(new Uint8Array(await blob.arrayBuffer()));
        }
        globalThis.waymoreClipboardItems.push(got);
      }
      return writeItems(items);
    };
    const write = navigator.clipboard.writeText.bind(navigator.clipboard);
    navigator.clipboard.writeText = (text) => {
      globalThis.waymoreClipboardWrites.push(text);
      return write(text);
    };
  }
  // The microphone's streams, kept to see they're stopped; and refused, as
  // a browser refuses when the person says no, once the test asks.
  globalThis.waymoreMicStreams = [];
  globalThis.waymoreMicRefuse = false;
  if (navigator.mediaDevices) {
    const get = navigator.mediaDevices.getUserMedia.bind(navigator.mediaDevices);
    navigator.mediaDevices.getUserMedia = async (constraints) => {
      if (globalThis.waymoreMicRefuse) throw new DOMException("Permission denied", "NotAllowedError");
      const stream = await get(constraints);
      globalThis.waymoreMicStreams.push(stream);
      return stream;
    };
  }
  const status = document.getElementById("status");
  new MutationObserver(() => send("status", [status.textContent])).observe(status, { childList: true, characterData: true, subtree: true });
}

function firstCanvas() {
  return document.querySelector("#root .window > canvas");
}

// The page's whole picture of the first window, as RGBA.
function picture(canvas) {
  return Array.from(canvas.getContext("2d").getImageData(0, 0, canvas.width, canvas.height).data);
}

// With #selftest=lossy: a lossy window's two pictures, decoded by WebCodecs.
async function runLossy() {
  const decoded = () => globalThis.waymoreVideoStats?.decoded ?? 0;
  await waitFor(() => decoded() >= 1 && firstCanvas(), () => `decoded ${decoded()}`);
  // B has the app commit its second picture, predicted from the first.
  const canvas = firstCanvas();
  // Drawn: its last pixel opaque.
  await waitFor(() => picture(canvas).at(-1) === 255, () => "the first picture not drawn");
  const before = picture(canvas).join();
  for (const type of ["keydown", "keyup"]) canvas.dispatchEvent(new KeyboardEvent(type, { code: "KeyB", key: "b", bubbles: true }));
  // Decoded, then drawn (the count goes up as the picture goes to the viewer).
  await waitFor(() => decoded() >= 2 && picture(canvas).join() !== before, () => `decoded ${decoded()}`);
  await report({ step: "lossy", decoded: decoded(), width: canvas.width, height: canvas.height, pixels: picture(canvas) });
}

// With #selftest=echo: predictive echo over a terminal-like window, whose
// cells are 8 × 16 from (8, 12) and whose caret is a white block.
// The echo test's window as the page shows it, in its own pixels: its
// panel's canvas, or with &desktop the desktop's, where the one window,
// tiled, fills the screen and each of its pixels is read from the middle of
// the block it's stretched to (W × H: the test's terminal).
async function echoView() {
  if (!location.hash.includes("&desktop")) {
    await waitFor(() => firstCanvas()?.width > 1 && picture(firstCanvas()).at(-1) === 255, () => "no window drawn");
    const canvas = firstCanvas();
    const context = canvas.getContext("2d");
    return {
      target: canvas,
      pixel: (x, y) => Array.from(context.getImageData(x, y, 1, 1).data),
      whole: () => picture(canvas),
    };
  }
  const [W, H] = [160, 40];
  await waitFor(() => document.querySelector("canvas.desktop"), () => "no desktop canvas");
  const canvas = document.querySelector("canvas.desktop");
  const context = canvas.getContext("2d");
  const middle = (x, y) => [Math.floor(((x + 0.5) * canvas.width) / W), Math.floor(((y + 0.5) * canvas.height) / H)];
  const pixel = (x, y) => Array.from(context.getImageData(...middle(x, y), 1, 1).data);
  const whole = () => {
    const all = context.getImageData(0, 0, canvas.width, canvas.height).data;
    const out = [];
    for (let y = 0; y < H; y++) {
      for (let x = 0; x < W; x++) {
        const [cx, cy] = middle(x, y);
        out.push(...all.subarray((cy * canvas.width + cx) * 4, (cy * canvas.width + cx) * 4 + 4));
      }
    }
    return out;
  };
  const at = (type, x, y) => {
    const rect = canvas.getBoundingClientRect();
    canvas.dispatchEvent(new PointerEvent(type, { clientX: rect.left + x, clientY: rect.top + y, bubbles: true, pointerId: 1, button: 0 }));
  };
  // Driven, the page tiles the window over the screen: the caret's block
  // (cells 8 to 16 across, 12 to 28 down) exactly where it should be.
  await waitFor(
    () => {
      at("pointermove", 5, 5);
      return [pixel(8, 12), pixel(15, 27)].every((p) => p[0] === 255) && [pixel(7, 20), pixel(16, 20), pixel(12, 11), pixel(12, 28)].every((p) => p[0] === 0x20);
    },
    () => `the caret ${pixel(8, 12)} ${pixel(15, 27)}, around it ${pixel(7, 20)} ${pixel(16, 20)}`,
  );
  // Clicked, keys go to it.
  const { width, height } = canvas.getBoundingClientRect();
  at("pointerdown", width / 2, height / 2);
  at("pointerup", width / 2, height / 2);
  return { target: canvas, pixel, whole };
}

async function runEcho() {
  const view = await echoView();
  const pixel = view.pixel;
  const type = (code, key) => {
    for (const t of ["keydown", "keyup"]) view.target.dispatchEvent(new KeyboardEvent(t, { code, key, bubbles: true }));
  };
  // Cell n's centre is (12 + 8n, 20). The first character: the app answers
  // it, which confirms the predictor.
  await waitFor(() => pixel(12, 20)[0] === 255, () => "the caret not drawn");
  type("KeyA", "a");
  await waitFor(() => pixel(12, 20)[0] === 0x80 && pixel(20, 20)[0] === 255, () => `the app's answer to a: ${pixel(12, 20)}`);
  // The second: the app holds its answer, so only a prediction shows it.
  type("KeyB", "b");
  await waitFor(() => pixel(28, 20)[0] === 255, () => `no predicted caret: ${pixel(28, 20)}`);
  let bright = 0;
  for (let y = 12; y < 28; y++) for (let x = 16; x < 24; x++) if (pixel(x, y)[0] > 0x80) bright++;
  await report({ step: "predicted", bright, caret: pixel(28, 20), answered: pixel(12, 20) });
  // F2 (which no one can predict): the app answers, and its picture replaces the prediction.
  type("F2", "F2");
  await waitFor(() => pixel(20, 20)[0] === 0x80, () => `the app's answer to b: ${pixel(20, 20)}`);
  await new Promise((r) => setTimeout(r, 100));
  await report({ step: "answered", pixels: view.whole() });
  // A third, which the app takes without drawing it (a password field):
  // predicted, then its answer changes only a status row and leaves the caret.
  type("KeyC", "c");
  const predicted = await waitFor(() => pixel(36, 20)[0] === 255, () => `no predicted caret: ${pixel(36, 20)}`);
  await waitFor(() => pixel(40, 34)[0] === 0x40, () => `no status row: ${pixel(40, 34)}`);
  await new Promise((r) => setTimeout(r, 100));
  await report({ step: "hidden", predicted, pixels: view.whole() });
}

// With #selftest=desktop (and &desktop): the session as one desktop. Driven,
// the page lays it out: two windows side by side; a click and keys go to
// the window clicked, and Super+Left moves the keys to the other.
async function runDesktop() {
  await waitFor(() => document.querySelector("canvas.desktop"), () => "no desktop canvas");
  const canvas = document.querySelector("canvas.desktop");
  const context = canvas.getContext("2d");
  const pixel = (x, y) => Array.from(context.getImageData(Math.round(x), Math.round(y), 1, 1).data);
  const at = (type, x, y) => {
    const rect = canvas.getBoundingClientRect();
    canvas.dispatchEvent(new PointerEvent(type, { clientX: rect.left + x, clientY: rect.top + y, bubbles: true, pointerId: 1, button: 0 }));
  };
  const key = (code, key, metaKey = false) => {
    for (const type of ["keydown", "keyup"]) canvas.dispatchEvent(new KeyboardEvent(type, { code, key, metaKey, bubbles: true }));
  };
  const { width, height } = canvas.getBoundingClientRect();
  const left = () => pixel(canvas.width / 4, canvas.height / 2);
  const right = () => pixel((3 * canvas.width) / 4, canvas.height / 2);
  // Driven (the pointer on it), it's the layout's authority, and tiles the windows.
  await waitFor(
    () => {
      at("pointermove", 5, 5);
      return left()[0] === 0xc0 && right()[1] === 0xc0;
    },
    () => `left ${left()}, right ${right()}`,
  );
  const groups = Array.from(canvas.children).map((g) => ({
    label: g.getAttribute("aria-label"),
    buttons: Array.from(g.querySelectorAll("[role=button]")).map((b) => b.getAttribute("aria-label") ?? b.textContent),
  }));
  await report({ step: "tiled", width, height, left: left(), right: right(), groups });
  // The right window clicked, and K typed: both its.
  at("pointermove", (3 * width) / 4, height / 2);
  at("pointerdown", (3 * width) / 4, height / 2);
  at("pointerup", (3 * width) / 4, height / 2);
  key("KeyK", "k");
  // (The page's input reaches the window manager on the next turn of the event loop.)
  const active = () => document.getElementById(canvas.getAttribute("aria-activedescendant") ?? "");
  const named = () => active()?.getAttribute("aria-label") ?? active()?.textContent ?? null;
  await waitFor(() => named() === "Right button", () => `the active descendant ${named()}`);
  const clicked = named();
  // Super+Left: the keys to the left window; L is its.
  key("ArrowLeft", "ArrowLeft", true);
  key("KeyL", "l");
  await waitFor(() => named() === "Left button", () => `the active descendant ${named()}`);
  await report({ step: "input", clicked, active: named() });
  // Full screen with the keyboard locked. What this browser offers, then
  // (a synthetic click is no person's gesture, so the browser would refuse
  // it) the two calls stood in for, firing fullscreenchange as it would.
  const button = document.querySelector("button.fullscreen");
  const said = () => document.querySelector("#root > [role=status]")?.textContent ?? null;
  const offered = { fullscreen: document.fullscreenEnabled, lock: typeof navigator.keyboard?.lock === "function" };
  const calls = [];
  let full = null;
  Object.defineProperty(document, "fullscreenElement", { configurable: true, get: () => full });
  const change = (to) => {
    full = to;
    document.dispatchEvent(new Event("fullscreenchange"));
  };
  document.documentElement.requestFullscreen = async () => {
    calls.push(full ? "fullscreen again" : "fullscreen");
    change(document.documentElement);
  };
  navigator.keyboard.lock = async () => calls.push(full ? "lock" : "lock before full screen");
  navigator.keyboard.unlock = () => calls.push("unlock");
  // First in the desktop's buttons, which come just before the canvas.
  const tabFirst = button?.parentElement?.firstElementChild === button && button?.parentElement?.nextElementSibling === canvas;
  const before = { hidden: button?.hidden ?? null, name: button?.textContent ?? null, tabFirst };
  canvas.blur();
  button.click();
  await waitFor(() => calls.includes("lock") && document.activeElement === canvas, () => `calls ${calls}`);
  const entered = { calls: [...calls], hidden: button.hidden, focused: document.activeElement === canvas, said: said() };
  change(null);
  await report({ step: "fullscreen", offered, before, entered, left: { calls: [...calls], hidden: button.hidden, said: said() } });
}

// With #selftest=pair, on the page the host serves (where reports can't be
// posted): once a window is drawn, P typed into it, which the app hears only
// if the link's code paired this browser.
async function runPair() {
  await waitFor(() => firstCanvas()?.width > 1 && picture(firstCanvas()).at(-1) === 255, () => "no window drawn");
  for (const type of ["keydown", "keyup"]) firstCanvas().dispatchEvent(new KeyboardEvent(type, { code: "KeyP", key: "p", bubbles: true }));
}

// With #selftest=reconnect, on the page a host serves: R typed into the
// first window (red); then, once the page has reconnected by itself to the
// host that replaced it (with a new certificate for browsers) and shows its
// window (green), G typed into that.
async function runReconnect() {
  // The panel showing the window in `red` or else green (the first's may
  // stay beside the second's).
  const shown = (red) =>
    Array.from(document.querySelectorAll("#root .window > canvas")).find((canvas) => {
      if (!(canvas.width > 1)) return false;
      const [r, g] = canvas.getContext("2d").getImageData(0, 0, 1, 1).data;
      return red ? r === 0xc0 && g === 0 : r === 0 && g === 0xc0;
    });
  const type = (canvas, code, key) => {
    for (const t of ["keydown", "keyup"]) canvas.dispatchEvent(new KeyboardEvent(t, { code, key, bubbles: true }));
  };
  await waitFor(() => shown(true), () => "no red window");
  type(shown(true), "KeyR", "r");
  const end = performance.now() + 60000;
  while (!shown(false) && performance.now() < end) await new Promise((r) => setTimeout(r, 100));
  if (shown(false)) type(shown(false), "KeyG", "g");
}

// With #selftest=cursors: the windows' cursors, "Picture"'s an app's
// picture and "Shape"'s a crosshair (with large cursors, the SDK's drawing
// of one). In panels each window's canvas has its own; on the desktop
// (&desktop) the canvas has the cursor of the window under the pointer,
// and the default over none.
async function runCursors() {
  const isPicture = (css) => css.includes('url("data:image/png');
  const isShape = (css) => css === "crosshair" || (css.includes('url("data:image/svg') && css.endsWith(", crosshair"));
  // A picture's size and pixels.
  const look = async (url) => {
    const image = new Image();
    image.src = url;
    await image.decode();
    const c = document.createElement("canvas");
    [c.width, c.height] = [image.width, image.height];
    const x = c.getContext("2d");
    x.drawImage(image, 0, 0);
    const pixels = Array.from(x.getImageData(0, 0, image.width, image.height).data);
    return { width: image.width, height: image.height, pixels };
  };
  // The picture behind a CSS url(...) cursor (or image-set(...)'s first,
  // with the others as "sharp"): its size, hotspot, fallback and pixels.
  const decode = async (css) => {
    if (!css.startsWith("url(") && !css.startsWith("image-set(")) return css;
    const end = /\) (\d+) (\d+), ([a-z-]+)$/.exec(css);
    if (!end) return { css: css.slice(0, 60) };
    const urls = Array.from(css.matchAll(/url\("([^"]*)"\)(?:\s+([\d.]+)x)?/g));
    const first = await look(urls[0][1]);
    const sharp = [];
    for (const [, url, density] of urls.slice(1)) sharp.push({ density: Number(density), ...(await look(url)) });
    return { ...first, hotspot: [Number(end[1]), Number(end[2])], fallback: end[3], sharp, devicePixelRatio };
  };
  if (!location.hash.includes("&desktop")) {
    const cursorOf = (title) =>
      Array.from(document.querySelectorAll("#root .window"))
        .find((w) => w.querySelector("header span")?.textContent === title)
        ?.querySelector(":scope > canvas")?.style.cursor ?? "";
    await waitFor(
      () => isPicture(cursorOf("Picture")) && isShape(cursorOf("Shape")),
      () => `Picture's ${cursorOf("Picture").slice(0, 40)}, Shape's ${cursorOf("Shape").slice(0, 40)}`,
    );
    await report({ step: "cursors", picture: await decode(cursorOf("Picture")), shape: await decode(cursorOf("Shape")) });
    return;
  }
  await waitFor(() => document.querySelector("canvas.desktop"), () => "no desktop canvas");
  const canvas = document.querySelector("canvas.desktop");
  const context = canvas.getContext("2d");
  const pixel = (x, y) => Array.from(context.getImageData(Math.round(x), Math.round(y), 1, 1).data);
  const at = (type, x, y) => {
    const rect = canvas.getBoundingClientRect();
    canvas.dispatchEvent(new PointerEvent(type, { clientX: rect.left + x, clientY: rect.top + y, bubbles: true, pointerId: 1 }));
  };
  const { width, height } = canvas.getBoundingClientRect();
  // Driven, tiled: Picture's red on the left, Shape's green on the right.
  await waitFor(
    () => {
      at("pointermove", 5, 5);
      return pixel(canvas.width / 4, canvas.height / 2)[0] === 0xc0 && pixel((3 * canvas.width) / 4, canvas.height / 2)[1] === 0xc0;
    },
    () => "not tiled",
  );
  const cursor = () => canvas.style.cursor;
  const over = async (x, done, what) => {
    at("pointermove", x, height / 2);
    return (await waitFor(done, () => `over ${what}: ${cursor().slice(0, 40)}`)) ? cursor() : null;
  };
  const picture = await over(width / 4, () => isPicture(cursor()), "Picture");
  const shape = await over((3 * width) / 4, () => isShape(cursor()), "Shape");
  const back = (await over(width / 4, () => isPicture(cursor()), "Picture again")) !== null;
  canvas.dispatchEvent(new PointerEvent("pointerleave", { bubbles: false, pointerId: 1 }));
  await waitFor(() => cursor() === "default", () => `left: ${cursor().slice(0, 40)}`);
  await report({ step: "cursors", picture: await decode(picture ?? ""), shape: await decode(shape ?? ""), back, left: cursor() });
}

// With #selftest=nonvisual (and &nonvisual): no pictures, so the window's
// panel is plain and its tree mirrored; then 20 keys typed into it, one
// every 150 ms, each held 70 ms (the test counts what the connection
// carries meanwhile), and the field as the mirror says.
async function runNonVisual() {
  await waitFor(() => firstCanvas()?.width > 1 && picture(firstCanvas()).at(-1) === 255, () => "no panel drawn");
  const canvas = firstCanvas();
  await waitFor(() => canvas.querySelector("[role=textbox]"), () => "no mirrored field");
  // The colours the panel shows.
  const colours = () => Array.from(new Set(picture(canvas).join().match(/\d+,\d+,\d+,\d+/g)));
  const nodes = Array.from(canvas.querySelectorAll("[role]")).map((e) => ({ role: e.getAttribute("role"), label: e.getAttribute("aria-label") }));
  await report({ step: "plain", width: canvas.width, height: canvas.height, colours: colours(), nodes });
  await report({ step: "typing" });
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const typed = "thequickbrownfoxjump";
  for (const key of typed) {
    canvas.dispatchEvent(new KeyboardEvent("keydown", { code: `Key${key.toUpperCase()}`, key, bubbles: true }));
    await sleep(70);
    canvas.dispatchEvent(new KeyboardEvent("keyup", { code: `Key${key.toUpperCase()}`, key, bubbles: true }));
    await sleep(80);
  }
  const field = () => canvas.querySelector("[role=textbox]")?.textContent ?? null;
  await waitFor(() => field() === typed, () => `the field says ${field()}`);
  await report({ step: "typed", typed, field: field(), colours: colours(), repeated: globalThis.waymoreInputRepeated ?? 0 });
}

// With #selftest=menus: the window's menu bar and the menus its app shows,
// as ARIA menus. The bar's lists reported; F10 and arrows walk it, as a
// keyboard and screen reader user would, to Zoom's Large, chosen by Enter;
// then the app's context menu (a right click) chosen from by a click, left
// by Escape, and left by the focus going back to the window.
// Files pasted into the page (draft 47): a click (so this device drives),
// then Ctrl+V and the browser's paste event carrying two files, a note
// and 300 KiB and 7 bytes, byte i being i mod 241; then a file dropped on
// the window, once the app says (in its title) it pasted.
async function runFiles() {
  // In desktop mode (&desktop), on the desktop's canvas, its window the
  // one under the drop.
  const desktop = location.hash.includes("&desktop");
  const find = () => (desktop ? document.querySelector("canvas.desktop") : firstCanvas());
  await waitFor(() => find()?.width > 1, () => "no canvas");
  const canvas = find();
  await waitFor(() => picture(canvas).some((v, i) => i % 4 === 0 && v === 0xd0), () => "no window drawn");
  const rect = canvas.getBoundingClientRect();
  for (const type of ["pointerdown", "pointerup"]) {
    canvas.dispatchEvent(new PointerEvent(type, { clientX: rect.left + 5, clientY: rect.top + 5, bubbles: true, pointerId: 1, button: 0 }));
  }
  canvas.focus();
  await new Promise((r) => setTimeout(r, 300));
  const ctrl = { code: "KeyV", key: "v", ctrlKey: true, bubbles: true, cancelable: true };
  canvas.dispatchEvent(new KeyboardEvent("keydown", ctrl));
  const data = new DataTransfer();
  data.items.add(new File(["remember the bread"], "a note.txt"));
  const big = new Uint8Array(300 * 1024 + 7);
  for (let i = 0; i < big.length; i++) big[i] = i % 241;
  data.items.add(new File([big], "big.raw"));
  canvas.dispatchEvent(new ClipboardEvent("paste", { clipboardData: data, bubbles: true, cancelable: true }));
  canvas.dispatchEvent(new KeyboardEvent("keyup", ctrl));
  await report({ step: "pasted", files: data.files.length });
  const title = () =>
    desktop
      ? canvas.querySelector(":scope > [aria-label]")?.getAttribute("aria-label")
      : canvas.closest(".window").querySelector("header span").textContent;
  await waitFor(() => title() === "Pasted", () => `titled ${title()}`);
  const drop = new DataTransfer();
  drop.items.add(new File(["dropped on the page"], "dropped.txt"));
  const at = { clientX: rect.left + 20, clientY: rect.top + 20, bubbles: true, cancelable: true, dataTransfer: drop };
  for (const type of ["dragenter", "dragover", "dragover", "drop"]) canvas.dispatchEvent(new DragEvent(type, at));
  await report({ step: "dropped" });
}

// Rich text and images (the page's clipboard, both ways): a click (so
// this device drives and is offered the app's copy), the app's text, HTML
// and PNG written to the browser's clipboard; then a paste of all three.
const PNG = new Uint8Array([137,80,78,71,13,10,26,10,0,0,0,13,73,72,68,82,0,0,0,2,0,0,0,2,8,6,0,0,0,114,182,13,36,0,0,0,17,73,68,65,84,120,156,99,248,207,192,0,66,255,25,96,12,0,67,206,7,249,88,237,102,160,0,0,0,0,73,69,78,68,174,66,96,130]);
async function runRich() {
  await waitFor(() => firstCanvas()?.width > 1, () => "no canvas");
  const canvas = firstCanvas();
  await waitFor(() => picture(canvas).some((v, i) => i % 4 === 0 && v === 0xd0), () => "no window drawn");
  const rect = canvas.getBoundingClientRect();
  for (const type of ["pointerdown", "pointerup"]) {
    canvas.dispatchEvent(new PointerEvent(type, { clientX: rect.left + 5, clientY: rect.top + 5, bubbles: true, pointerId: 1, button: 0 }));
  }
  canvas.focus();
  await waitFor(() => globalThis.waymoreClipboardItems.length > 0, () => "nothing written");
  await report({ step: "written", items: globalThis.waymoreClipboardItems });
  const ctrl = { code: "KeyV", key: "v", ctrlKey: true, bubbles: true, cancelable: true };
  canvas.dispatchEvent(new KeyboardEvent("keydown", ctrl));
  const data = new DataTransfer();
  data.setData("text/plain", "pasted words");
  data.setData("text/html", "<i>pasted</i> words");
  data.items.add(new File([PNG], "picture.png", { type: "image/png" }));
  canvas.dispatchEvent(new ClipboardEvent("paste", { clipboardData: data, bubbles: true, cancelable: true }));
  canvas.dispatchEvent(new KeyboardEvent("keyup", ctrl));
  await report({ step: "pasted" });
}

async function runMenus() {
  const desktop = location.hash.includes("&desktop");
  if (!desktop) await waitFor(() => document.querySelector("#root .window .menubar [role=menuitem]"), () => "no menu bar");
  const find = () => (desktop ? document.querySelector("canvas.desktop") : firstCanvas());
  await waitFor(() => find()?.width > 1, () => "no canvas");
  const canvas = find();
  await waitFor(() => canvas.width > 1 && picture(canvas).some((v, i) => i % 4 === 0 && v === 0xd0), () => "no window drawn");
  const item = (e) => ({
    role: e.getAttribute("role"),
    label: e.querySelector(":scope > span:not([class])")?.textContent ?? "",
    checked: e.getAttribute("aria-checked"),
    disabled: e.getAttribute("aria-disabled") === "true",
    expanded: e.getAttribute("aria-expanded"),
    accel: e.querySelector(".accel")?.textContent ?? "",
  });
  const lists = () =>
    Array.from(document.querySelectorAll(".menus [role=menubar], .menus [role=menu]")).map((l) => ({
      role: l.getAttribute("role"),
      label: l.getAttribute("aria-label"),
      items: Array.from(l.children).map(item),
    }));
  const focused = () => (document.activeElement === canvas ? "canvas" : item(document.activeElement).label);
  const key = (target, k) => target.dispatchEvent(new KeyboardEvent("keydown", { key: k, code: k, bubbles: true, cancelable: true }));
  if (!desktop) await walkBar(canvas, lists, focused, key);
  // The app's context menu, at a right click.
  const rect = canvas.getBoundingClientRect();
  const popup = () => document.querySelector(".menus [role=menu]");
  const [x, y] = desktop ? [rect.width / 2, rect.height / 2] : [40, 20];
  const rightClick = async () => {
    for (const type of ["pointermove", "pointerdown", "pointerup"]) {
      canvas.dispatchEvent(new PointerEvent(type, { clientX: rect.left + x, clientY: rect.top + y, bubbles: true, pointerId: 1, button: 2 }));
    }
    await waitFor(popup, () => "no context menu");
    return popup();
  };
  let menu = await rightClick();
  const at = menu.getBoundingClientRect();
  const items = Array.from(menu.children).map(item);
  await report({ step: "popup", items, at: [at.left - rect.left - x, at.top - rect.top - y], focused: document.activeElement === menu });
  Array.from(menu.children).find((e) => item(e).label === "Copy").click();
  await waitFor(() => !popup(), () => "the context menu stayed");
  const chosen = focused();
  menu = await rightClick();
  key(document.activeElement, "Escape");
  const escaped = !popup();
  menu = await rightClick();
  canvas.focus();
  await report({ step: "left", chosen, escaped, left: !popup(), focused: focused() });
}

// With #selftest=downloads: an app's copied files (draft 48) as a
// download. The page's notice waited for and reported, its Download
// clicked; the download the page hands the browser (an <a download>'s
// click, caught here) read back from its Blob and reported, in hex.
async function runDownloads() {
  const notice = () => document.querySelector(".copied-files");
  await waitFor(() => notice() && !notice().hidden, () => "no notice of copied files");
  const n = notice();
  await report({ step: "notice", label: n.getAttribute("aria-label"), role: n.getAttribute("role"), button: n.querySelector("button").textContent });
  const saved = [];
  HTMLAnchorElement.prototype.click = function () {
    saved.push({ name: this.download, href: this.href });
  };
  n.querySelector("button").click();
  await waitFor(() => saved.length > 0, () => "nothing downloaded");
  const bytes = new Uint8Array(await (await fetch(saved[0].href)).arrayBuffer());
  const hex = Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
  await report({ step: "downloaded", name: saved[0].name, size: bytes.length, hex });
}

// With #selftest=actions: the app's actions (draft 49) behind its window's
// Actions button (in desktop mode, &desktop, the desktop's, for the focused
// window). The button reported, clicked, the menu of its actions
// reported, and the second chosen by a click; then, the app having taken
// its actions away, the button reported hidden.
async function runActions() {
  const desktop = location.hash.includes("&desktop");
  const canvas = () => (desktop ? document.querySelector("canvas.desktop") : firstCanvas());
  await waitFor(() => canvas()?.width > 1, () => "no canvas");
  const button = () => document.querySelector(desktop ? ".desktop-buttons button.actions" : "#root .window header button.actions");
  await waitFor(() => button() && !button().hidden, () => "no Actions button");
  const b = button();
  await report({ step: "button", label: b.getAttribute("aria-label"), haspopup: b.getAttribute("aria-haspopup") });
  b.click();
  const menu = () => document.querySelector(".menus [role=menu]");
  await waitFor(menu, () => "no actions menu");
  const items = Array.from(menu().children).map((e) => ({ role: e.getAttribute("role"), label: e.textContent }));
  const at = menu().getBoundingClientRect();
  const r = b.getBoundingClientRect();
  await report({ step: "menu", label: menu().getAttribute("aria-label"), items, focused: menu().contains(document.activeElement), below: at.top - r.bottom });
  Array.from(menu().children).find((e) => e.textContent.includes("New Window")).click();
  await waitFor(() => !menu(), () => "the actions menu stayed");
  await waitFor(() => button().hidden, () => "the button stayed after the app took its actions away");
  await report({ step: "gone", hidden: button().hidden });
}

// With #selftest=held (sticky keys on in the session's settings; &desktop
// too): Shift tapped on the window, then A. What the aids hold, shown and
// said, reported after each: Shift latched, then nothing (let go by A, and
// not said again).
async function runHeld() {
  const desktop = location.hash.includes("&desktop");
  const canvas = () => (desktop ? document.querySelector("canvas.desktop") : firstCanvas());
  await waitFor(() => canvas()?.width > 1, () => "no canvas");
  const target = canvas();
  if (desktop) {
    // Driven (the pointer on it) once the app's window is drawn, and that
    // clicked, so the keys go to it: before, they'd go to no window.
    const middle = () => Array.from(target.getContext("2d").getImageData(target.width >> 1, target.height >> 1, 1, 1).data);
    const at = (type) => {
      const r = target.getBoundingClientRect();
      target.dispatchEvent(new PointerEvent(type, { clientX: r.left + r.width / 2, clientY: r.top + r.height / 2, bubbles: true, pointerId: 1, button: 0 }));
    };
    await waitFor(() => (at("pointermove"), middle()[0] === 0xd0), () => `the window not drawn: ${middle()}`);
    at("pointerdown");
    at("pointerup");
  }
  target.focus();
  const type = (code, key) => {
    for (const t of ["keydown", "keyup"]) target.dispatchEvent(new KeyboardEvent(t, { code, key, bubbles: true }));
  };
  const held = () => document.querySelector(".aids-held");
  const polite = () => document.querySelector(".sr-only[aria-live=polite]")?.textContent ?? "";
  type("ShiftLeft", "Shift");
  await waitFor(() => held() && !held().hidden, () => "nothing shown held");
  await report({ step: "latched", shown: held().textContent, said: polite() });
  type("KeyA", "A");
  await waitFor(() => held().hidden, () => `still shown: ${held().textContent}`);
  await report({ step: "let go", hidden: held().hidden, said: polite() });
}

// With #selftest=command: Cmd+C and Control+Left typed on the window as a
// Mac's browser reports them (Command is metaKey), then Q to say they're
// done; the test reads what the app heard (with &command=control, Ctrl+C
// and Super+Left).
async function runCommand() {
  await waitFor(() => firstCanvas()?.width > 1, () => "no canvas");
  const target = firstCanvas();
  target.focus();
  const send = (type, code, key, mods = {}) => target.dispatchEvent(new KeyboardEvent(type, { code, key, bubbles: true, ...mods }));
  send("keydown", "MetaLeft", "Meta", { metaKey: true });
  send("keydown", "KeyC", "c", { metaKey: true });
  send("keyup", "KeyC", "c", { metaKey: true });
  send("keyup", "MetaLeft", "Meta");
  send("keydown", "ControlLeft", "Control", { ctrlKey: true });
  send("keydown", "ArrowLeft", "ArrowLeft", { ctrlKey: true });
  send("keyup", "ArrowLeft", "ArrowLeft", { ctrlKey: true });
  send("keyup", "ControlLeft", "Control");
  send("keydown", "KeyQ", "q");
  send("keyup", "KeyQ", "q");
  await report({ step: "typed" });
}

// An input method on the canvas's EditContext, as Chromium fires its
// events: a key it takes ("Process"), a composition of にほ converted to
// 日本, then an emoji inserted outside one, then Q.
async function runIme() {
  // In desktop mode (&desktop), the desktop's canvas, the caret where its
  // window is on it.
  const desktop = location.hash.includes("&desktop");
  const find = () => (desktop ? document.querySelector("canvas.desktop") : firstCanvas());
  await waitFor(() => find()?.width > 1, () => "no canvas");
  const canvas = find();
  canvas.focus();
  const context = canvas.editContext;
  await report({ step: "editcontext", has: !!context });
  if (!context) return;
  // The app's caret, as the context's selection bounds, in the window.
  await waitFor(() => globalThis.waymoreSelectionBounds?.of === context, () => "no selection bounds");
  const at = canvas.getBoundingClientRect();
  const { rect } = globalThis.waymoreSelectionBounds;
  await report({ step: "caret", rect: [rect.x - at.x, rect.y - at.y, rect.width, rect.height], width: at.width });
  const key = (type, code, key, isComposing) =>
    canvas.dispatchEvent(new KeyboardEvent(type, { code, key, isComposing, bubbles: true, cancelable: true }));
  const update = (text, start, end, at) =>
    context.dispatchEvent(
      new TextUpdateEvent("textupdate", { text, updateRangeStart: start, updateRangeEnd: end, selectionStart: at, selectionEnd: at }),
    );
  key("keydown", "KeyN", "Process", false);
  context.dispatchEvent(new CompositionEvent("compositionstart", {}));
  update("に", 0, 0, 1);
  key("keyup", "KeyN", "n", true);
  update("ほ", 1, 1, 2);
  update("日本", 0, 2, 2);
  context.dispatchEvent(new CompositionEvent("compositionend", {}));
  update("😀", 2, 2, 4);
  key("keydown", "KeyQ", "q", false);
  key("keyup", "KeyQ", "q", false);
  await report({ step: "typed" });
  // Then the app's field has 日本 before the caret: the context holds it,
  // and an input method corrects 本 to 語.
  await waitFor(() => context.text === "日本", () => `the context holds ${JSON.stringify(context.text)}`);
  await report({ step: "surrounding", text: context.text, selection: context.selectionStart });
  update("語", 1, 2, 2);
  key("keydown", "KeyW", "w", false);
  key("keyup", "KeyW", "w", false);
  await report({ step: "corrected" });
}

// The window's menu bar, reported, then walked by keys to Zoom's Large.
async function walkBar(canvas, lists, focused, key) {
  // The window's icon in its title, too.
  const shown = () => document.querySelector("#root .window header canvas.icon:not([hidden])");
  await waitFor(shown, () => "no icon in the title");
  const icon = shown();
  const iconPixel = Array.from(icon.getContext("2d").getImageData(0, 0, 1, 1).data);
  await report({ step: "bar", lists: lists(), icon: [icon.width, icon.height, ...iconPixel] });
  canvas.focus();
  key(canvas, "F10");
  const walked = [focused()];
  for (const k of ["ArrowDown", "ArrowRight", "ArrowDown", "ArrowDown", "ArrowRight"]) {
    key(document.activeElement, k);
    walked.push(focused());
  }
  const open = lists();
  for (const k of ["ArrowDown", "Enter"]) {
    key(document.activeElement, k);
    walked.push(focused());
  }
  await report({ step: "walked", walked, open, after: lists().length });
}

export async function run(mode) {
  if (mode === "menus") return runMenus();
  if (mode === "actions") return runActions();
  if (mode === "held") return runHeld();
  if (mode === "command") return runCommand();
  if (mode === "ime") return runIme();
  if (mode === "downloads") return runDownloads();
  if (mode === "nonvisual") return runNonVisual();
  if (mode === "cursors") return runCursors();
  if (mode === "reconnect") return runReconnect();
  if (mode === "pair") return runPair();
  if (mode === "desktop") return runDesktop();
  if (mode === "lossy") return runLossy();
  if (mode === "echo") return runEcho();
  if (mode === "files") return runFiles();
  if (mode === "rich") return runRich();
  // Wait for a window with its picture drawn (its last pixel opaque).
  let canvas;
  for (;;) {
    canvas = firstCanvas();
    if (canvas && canvas.width > 1) {
      const last = canvas.getContext("2d").getImageData(canvas.width - 1, canvas.height - 1, 1, 1).data;
      if (last[3] === 255) break;
    }
    await new Promise((r) => setTimeout(r, 50));
  }
  const context = canvas.getContext("2d");
  const pixel = (x, y) => Array.from(context.getImageData(x, y, 1, 1).data);
  const panel = canvas.closest(".window");
  await report({
    step: "shown",
    title: panel.querySelector("header span").textContent,
    label: canvas.getAttribute("aria-label"),
    width: canvas.width,
    height: canvas.height,
    first: pixel(0, 0),
    last: pixel(canvas.width - 1, canvas.height - 1),
  });
  // The accessibility mirror (the canvas's fallback content), once it's there.
  while (!canvas.querySelector("[role]")) await new Promise((r) => setTimeout(r, 50));
  const nodes = Array.from(canvas.querySelectorAll("[role]")).map((e) => ({
    role: e.getAttribute("role"),
    label: e.getAttribute("aria-label"),
    checked: e.getAttribute("aria-checked"),
  }));
  const focused = document.getElementById(canvas.getAttribute("aria-activedescendant"));
  await report({ step: "a11y", nodes, focused: focused?.getAttribute("aria-label") ?? null });
  const rect = canvas.getBoundingClientRect();
  const at = { clientX: rect.left + 5, clientY: rect.top + 6, bubbles: true, pointerId: 1, button: 0 };
  canvas.dispatchEvent(new PointerEvent("pointerdown", at));
  canvas.dispatchEvent(new PointerEvent("pointerup", at));
  for (const type of ["keydown", "keyup"]) {
    canvas.dispatchEvent(new KeyboardEvent(type, { code: "KeyA", key: "a", bubbles: true }));
  }
  // A screen reader pressing the mirrored button.
  canvas.querySelector("[role=button]").click();
  await report({ step: "input" });
  // The app's tone, once half a second of it has played (or 20 s went by).
  const until = performance.now() + 20000;
  while (((globalThis.waymoreSpeakerStats?.audible ?? 0) < 24000) && performance.now() < until) {
    await new Promise((r) => setTimeout(r, 50));
  }
  await report({ step: "audio", ...(globalThis.waymoreSpeakerStats ?? {}) });
  // The app copied after the screen reader's press: its text, written.
  const copied = performance.now() + 20000;
  while (globalThis.waymoreClipboardWrites.length === 0 && performance.now() < copied) {
    await new Promise((r) => setTimeout(r, 50));
  }
  await report({ step: "clipboard", written: globalThis.waymoreClipboardWrites });
  // Paste as the browser does it: Ctrl+V, then its paste event with the
  // device's text.
  canvas.focus();
  const ctrl = { code: "KeyV", key: "v", ctrlKey: true, bubbles: true, cancelable: true };
  canvas.dispatchEvent(new KeyboardEvent("keydown", ctrl));
  const data = new DataTransfer();
  data.setData("text/plain", "from the browser");
  canvas.dispatchEvent(new ClipboardEvent("paste", { clipboardData: data, bubbles: true, cancelable: true }));
  canvas.dispatchEvent(new KeyboardEvent("keyup", ctrl));
  await report({ step: "pasted" });
  // The app opens the microphone after the paste: the page says so while
  // the session hears it, and stops the device's microphone after.
  const mic = document.querySelector(".microphone");
  const seen = () => `shown ${!mic.hidden} ("${mic.textContent}"), streams ${globalThis.waymoreMicStreams.length}`;
  await waitFor(() => !mic.hidden && globalThis.waymoreMicStreams.length > 0, seen);
  await report({ step: "microphone", text: mic.textContent, role: mic.getAttribute("role") });
  const ended = () => globalThis.waymoreMicStreams.every((s) => s.getTracks().every((t) => t.readyState === "ended"));
  await waitFor(() => mic.hidden && ended(), seen);
  await report({ step: "microphone off", hidden: mic.hidden, ended: ended(), streams: globalThis.waymoreMicStreams.length });
  // The person says no this time: M has the app ask again, N stop asking.
  globalThis.waymoreMicRefuse = true;
  const press = (code) => {
    for (const type of ["keydown", "keyup"]) canvas.dispatchEvent(new KeyboardEvent(type, { code, key: code.slice(3).toLowerCase(), bubbles: true }));
  };
  press("KeyM");
  await waitFor(() => !mic.hidden && mic.textContent.includes("blocked"), seen);
  await report({ step: "microphone blocked", text: mic.textContent });
  press("KeyN");
  await waitFor(() => mic.hidden, seen);
  await report({ step: "microphone unasked", hidden: mic.hidden, streams: globalThis.waymoreMicStreams.length });
}

// Waits for `done` (15 s at most, less than the test waits), saying what
// it last saw (`seen`) if it gives up.
// Whether `done` came true within 15 s (if not, says what was seen).
async function waitFor(done, seen) {
  const end = performance.now() + 15000;
  while (!done()) {
    if (performance.now() > end) {
      console.warn(`gave up waiting: ${seen()}`);
      return false;
    }
    await new Promise((r) => setTimeout(r, 50));
  }
  return true;
}
