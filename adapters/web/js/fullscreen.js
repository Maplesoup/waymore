// Desktop mode's full screen with the keyboard locked: browsers keep keys
// for themselves (Super on most systems, Ctrl+W, Ctrl+T, Alt+Tab), and give
// them to a page only while it's full screen and has locked the keyboard
// (the Keyboard Lock API; Chromium-based browsers). Full screen needs a
// person's gesture, so it's a button's; the lock is taken once full screen
// and let go when it ends (the browser lets it go too). Locked, holding Esc
// leaves full screen; unlocked (other browsers), pressing it does.

// Wires `button` to enter full screen (the whole page) and lock the
// keyboard, then focus `canvas`; it's hidden while full screen. What
// happens is said in `said` (a live region).
export function offerFullscreen(button, canvas, said) {
  const lockable = typeof navigator.keyboard?.lock === "function";
  button.hidden = !document.fullscreenEnabled;
  button.title = lockable
    ? "Full screen: every key goes to the session, Super and Ctrl+W included. Hold Esc to leave."
    : "Full screen. Press Esc to leave.";
  button.addEventListener("click", async () => {
    try {
      await document.documentElement.requestFullscreen({ navigationUI: "hide" });
    } catch (e) {
      said.textContent = `Full screen refused: ${e.message ?? e}`;
      return;
    }
    // Only once full screen: the lock asks for it.
    if (lockable) {
      try {
        await navigator.keyboard.lock();
      } catch (e) {
        console.warn("the keyboard couldn't be locked", e);
      }
    }
    canvas.focus();
  });
  document.addEventListener("fullscreenchange", () => {
    const on = document.fullscreenElement != null;
    button.hidden = on || !document.fullscreenEnabled;
    if (on) {
      said.textContent = lockable
        ? "Full screen: every key goes to the session. Hold Escape to leave."
        : "Full screen. Press Escape to leave.";
    } else {
      navigator.keyboard?.unlock?.();
      said.textContent = "Left full screen.";
    }
  });
}
