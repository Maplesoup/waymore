// The device's clipboard, as far as a page may use it: write the session's
// text, HTML and PNG (needs the page focused), and read text only where
// the person already allowed it (never asking: pasting brings the device's
// clipboard without asking, through the paste event).

export function clipboardWrite(text, html, png) {
  if (html == null && png == null) return navigator.clipboard.writeText(text ?? "");
  const items = {};
  if (text != null) items["text/plain"] = new Blob([text], { type: "text/plain" });
  if (html != null) items["text/html"] = new Blob([html], { type: "text/html" });
  if (png != null) items["image/png"] = new Blob([png], { type: "image/png" });
  return navigator.clipboard.write([new ClipboardItem(items)]);
}

// The clipboard's text if reading it is already allowed, else null.
export async function clipboardReadIfAllowed() {
  try {
    const status = await navigator.permissions.query({ name: "clipboard-read" });
    if (status.state !== "granted") return null;
    return await navigator.clipboard.readText();
  } catch {
    return null;
  }
}
