// The page: reads where the host is from the link's fragment, which stays
// in the browser: #host=address:port&hash=<hex SHA-256 of the host's
// certificate for browsers>, and to pair this browser, &code=<one-time code>.
// Then starts the viewer.
import init, { start } from "./pw_viewer_web.js";

const params = new URLSearchParams(location.hash.slice(1));
const status = document.getElementById("status");
const host = params.get("host");
const hash = params.get("hash");

if (!host || !hash) {
  status.textContent = "Open this page from a link that names the host (#host=…&hash=…).";
} else {
  const selftest = params.has("selftest") ? await import("./selftest.js") : null;
  selftest?.capture();
  await init();
  selftest?.run(params.get("selftest"));
  status.textContent = `Attaching to ${host}…`;
  start(host, hash, params.get("name") ?? navigator.userAgent.split(" ").pop(), params.get("code") ?? "")
    .then(() => (status.textContent = "Closed."))
    .catch((e) => (status.textContent = `Stopped: ${e}`));
}
