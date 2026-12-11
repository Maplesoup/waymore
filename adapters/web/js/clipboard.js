// The device's clipboard, as far as a page may use it: write text (needs
// the page focused), and read it only where the person already allowed it
// (never asking: pasting brings the text without asking, through the
// paste event).

export function clipboardWrite(text) {
  return navigator.clipboard.writeText(text);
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
