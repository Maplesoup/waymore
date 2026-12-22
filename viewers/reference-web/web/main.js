// The page: reads where the host is from the link's fragment, which stays
// in the browser. Served by the host itself (a link from `hostctl pair
// --web`: https://<host>:<port>/#code=<one-time code>), it attaches to the
// host it came from, asking it for the hash of its certificate for browsers.
// Served from elsewhere (localhost, for development and tests): #host=
// address:port&hash=<hex SHA-256 of that certificate>. &code=<one-time code>
// pairs this browser; &desktop shows the session as one desktop filling the
// page; &nonvisual takes no pictures (accessibility trees, input and audio,
// for a screen reader or braille display on a poor link); &command=control
// makes a Mac's Command key the session's Ctrl (and Control its Super), as
// it is by default in a browser on a Mac, and &command=super leaves it be.
// Then starts the viewer.
import init, { start } from "./pw_viewer_web.js";

const params = new URLSearchParams(location.hash.slice(1));
const status = document.getElementById("status");
const code = params.get("code") ?? "";
// A code is good once: it isn't kept in the address (history, bookmarks).
if (params.has("code")) {
  params.delete("code");
  history.replaceState(null, "", `${location.pathname}${location.search}#${params}`);
}
const served = !params.has("host") && location.protocol === "https:";
const host = params.get("host") ?? (served ? location.host : null);
const hash = params.get("hash") ?? (served ? await fetch("/web-cert-hash", { cache: "no-store" }).then((r) => (r.ok ? r.text() : null)).catch(() => null) : null);

if (!host || !hash) {
  status.textContent = served
    ? "This host didn't say which certificate to trust; reload the page to try again."
    : "Open this page from a link that names the host (#host=…&hash=…), or from the host itself.";
} else {
  const selftest = params.has("selftest") ? await import("./selftest.js") : null;
  selftest?.capture();
  await init();
  selftest?.run(params.get("selftest"));
  status.textContent = `Attaching to ${host}…`;
  // Served by the host, the page asks it for the hash again before every
  // connection (it changes when the host restarts or reissues).
  const name = params.get("name") ?? navigator.userAgent.split(" ").pop();
  start(host, hash.trim(), name, code, params.has("desktop"), params.has("nonvisual"), served ? "/web-cert-hash" : "", params.get("command") ?? "")
    .then(() => (status.textContent = "Closed."))
    .catch((e) => (status.textContent = `Stopped: ${e}`));
}
