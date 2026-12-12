// Lossy windows' pictures (H.264, Annex B) decoded by the browser's
// WebCodecs, for the viewer (Rust, adapters/web/src/video.rs). WebCodecs
// answers later: each picture comes back through onPicture, in order, as
// packed BGRX at the window's size.

// Whether this browser has WebCodecs' video decoder.
export function videoSupported() {
  return typeof VideoDecoder === "function" && typeof EncodedVideoChunk === "function";
}

// A decoder for one window's pictures at width x height. onPicture(bytes,
// error): bytes a Uint8Array of BGRX, or null with what went wrong.
export function videoOpen(width, height, onPicture) {
  const handle = { width, height, configured: false, next: 0, chain: Promise.resolve(), decoded: 0, failed: false };
  const fail = (e) => {
    if (handle.failed) return;
    handle.failed = true;
    onPicture(null, String(e?.message ?? e));
  };
  handle.decoder = new VideoDecoder({
    output: (frame) => {
      // Copied in order, each after the one before.
      handle.chain = handle.chain.then(async () => {
        try {
          onPicture(await bgrx(handle, frame), "");
          handle.decoded++;
          globalThis.waymoreVideoStats = { decoded: (globalThis.waymoreVideoStats?.decoded ?? 0) + 1 };
        } catch (e) {
          fail(e);
        } finally {
          frame.close();
        }
      });
    },
    error: fail,
  });
  return handle;
}

// The picture as packed BGRX at the window's size: the frame's own
// conversion where the browser has it, else drawn on a canvas and read back.
async function bgrx(handle, frame) {
  const { width, height } = handle;
  const rect = { x: 0, y: 0, width, height };
  if (!handle.viaCanvas) {
    try {
      const out = new Uint8Array(width * height * 4);
      await frame.copyTo(out, { rect, format: "BGRX" });
      return out;
    } catch {
      handle.viaCanvas = true;
    }
  }
  handle.canvas ??= new OffscreenCanvas(width, height);
  const context = handle.canvas.getContext("2d", { willReadFrequently: true });
  context.drawImage(frame, 0, 0, width, height, 0, 0, width, height);
  const rgba = context.getImageData(0, 0, width, height).data;
  const out = new Uint8Array(rgba.length);
  for (let i = 0; i < rgba.length; i += 4) {
    out[i] = rgba[i + 2];
    out[i + 1] = rgba[i + 1];
    out[i + 2] = rgba[i];
    out[i + 3] = 255;
  }
  return out;
}

// Starts decoding an access unit; `codec` (avc1.PPCCLL) configures the
// decoder at its first picture, which is a key one.
export function videoDecode(handle, data, key, codec) {
  if (handle.failed) return;
  if (!handle.configured) {
    handle.decoder.configure({ codec, optimizeForLatency: true, codedWidth: handle.width, codedHeight: handle.height });
    handle.configured = true;
  }
  // Timestamps only order the pictures (each is shown as it comes).
  handle.decoder.decode(new EncodedVideoChunk({ type: key ? "key" : "delta", timestamp: handle.next++ * 1000, data }));
}

export function videoClose(handle) {
  handle.failed = true;
  try {
    handle.decoder.close();
  } catch {
    // Closed already (it failed).
  }
}
