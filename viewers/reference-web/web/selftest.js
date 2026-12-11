// For testkit/tests/web_page.rs, loaded only with #selftest: reports what the
// page shows (the picture, the accessibility mirror) to the test's server,
// then clicks and types in the first window through the DOM, as a person
// would, and presses the mirrored button, as a screen reader would; then
// what the page's audio played, what it wrote to the clipboard, and a paste.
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
  // What the page writes to the browser's clipboard, recorded (and still written).
  globalThis.waymoreClipboardWrites = [];
  if (navigator.clipboard) {
    const write = navigator.clipboard.writeText.bind(navigator.clipboard);
    navigator.clipboard.writeText = (text) => {
      globalThis.waymoreClipboardWrites.push(text);
      return write(text);
    };
  }
  const status = document.getElementById("status");
  new MutationObserver(() => send("status", [status.textContent])).observe(status, { childList: true, characterData: true, subtree: true });
}

function firstCanvas() {
  return document.querySelector("#root .window canvas");
}

export async function run() {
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
}
