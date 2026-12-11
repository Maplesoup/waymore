// The browser's device key (docs/design/web-viewer.md): an ECDSA P-256 key
// pair made once with WebCrypto, non-extractable, kept in IndexedDB. The page
// can sign with it; nothing, the page included, can read the private key.

const DB = "waymore";
const STORE = "device";

function request(r) {
  return new Promise((resolve, reject) => {
    r.onsuccess = () => resolve(r.result);
    r.onerror = () => reject(r.error);
  });
}

async function open() {
  const r = indexedDB.open(DB, 1);
  r.onupgradeneeded = () => r.result.createObjectStore(STORE);
  return request(r);
}

async function keyPair() {
  const db = await open();
  let pair = await request(db.transaction(STORE).objectStore(STORE).get("key"));
  if (!pair) {
    pair = await crypto.subtle.generateKey({ name: "ECDSA", namedCurve: "P-256" }, false, ["sign", "verify"]);
    await request(db.transaction(STORE, "readwrite").objectStore(STORE).put(pair, "key"));
  }
  return pair;
}

// The device's public key (65 bytes, an uncompressed point) and a signature
// (64 bytes, r‖s) over `message`.
export async function deviceSign(message) {
  const pair = await keyPair();
  const publicKey = new Uint8Array(await crypto.subtle.exportKey("raw", pair.publicKey));
  const signature = new Uint8Array(await crypto.subtle.sign({ name: "ECDSA", hash: "SHA-256" }, pair.privateKey, message));
  return [publicKey, signature];
}
