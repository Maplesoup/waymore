// The page's audio output: an AudioWorklet playing a ring of 48 kHz stereo
// samples that the viewer (Rust, adapters/web/src/speaker.rs) renders ahead
// from the SDK's playout. The worklet runs on the browser's audio thread, so
// the main thread's pauses don't glitch what's already queued.

// The worklet's own code, loaded from a blob (it runs in its own scope).
const PROCESSOR = `
class WaymoreSpeaker extends AudioWorkletProcessor {
  constructor() {
    super();
    // 1 s of stereo at most; past it the oldest samples go.
    this.ring = new Float32Array(48000 * 2);
    this.read = 0;
    this.filled = 0;
    this.played = 0;
    this.underruns = 0;
    this.blocks = 0;
    // What was heard, for tests: frames not silent, the left channel's
    // rising zero crossings, its peak.
    this.audible = 0;
    this.crossings = 0;
    this.peak = 0;
    this.last = 0;
    // An empty message drops what's queued.
    this.port.onmessage = (e) => (e.data.length === 0 ? (this.filled = 0) : this.push(e.data));
  }

  push(samples) {
    const ring = this.ring;
    let write = (this.read + this.filled) % ring.length;
    for (let i = 0; i < samples.length; i++) {
      ring[write] = samples[i];
      write = (write + 1) % ring.length;
    }
    this.filled += samples.length;
    if (this.filled > ring.length) {
      this.read = (this.read + this.filled - ring.length) % ring.length;
      this.filled = ring.length;
    }
  }

  process(_inputs, outputs) {
    const [left, right] = outputs[0];
    const ring = this.ring;
    const frames = left.length;
    const have = Math.min(frames, this.filled / 2);
    for (let i = 0; i < have; i++) {
      const l = ring[this.read];
      const r = ring[this.read + 1];
      this.read = (this.read + 2) % ring.length;
      left[i] = l;
      if (right) right[i] = r;
      if (l !== 0 || r !== 0) this.audible++;
      if (this.last < 0 && l >= 0) this.crossings++;
      this.last = l;
      this.peak = Math.max(this.peak, Math.abs(l), Math.abs(r));
    }
    for (let i = have; i < frames; i++) {
      left[i] = 0;
      if (right) right[i] = 0;
    }
    this.filled -= have * 2;
    this.played += have;
    if (have < frames && this.played > 0) this.underruns++;
    if (++this.blocks % 4 === 0) {
      this.port.postMessage({
        played: this.played, underruns: this.underruns,
        audible: this.audible, crossings: this.crossings, peak: this.peak,
      });
    }
    return true;
  }
}
registerProcessor("waymore-speaker", WaymoreSpeaker);
`;

// Opens the output; resolves to a handle, or rejects without Web Audio.
// The context starts suspended until the person first presses something
// (browsers' autoplay rule), then resumes.
export async function speakerOpen() {
  const context = new AudioContext({ sampleRate: 48000, latencyHint: "interactive" });
  const url = URL.createObjectURL(new Blob([PROCESSOR], { type: "text/javascript" }));
  await context.audioWorklet.addModule(url);
  URL.revokeObjectURL(url);
  const node = new AudioWorkletNode(context, "waymore-speaker", { numberOfInputs: 0, outputChannelCount: [2] });
  node.connect(context.destination);
  const handle = { context, node, pushed: 0, played: 0 };
  node.port.onmessage = (e) => {
    handle.played = e.data.played;
    globalThis.waymoreSpeakerStats = e.data;
  };
  const resume = () => context.resume();
  for (const name of ["pointerdown", "keydown"]) addEventListener(name, resume, { capture: true });
  if (context.state !== "running") context.resume().catch(() => {});
  return handle;
}

// Whether the output is playing (not suspended).
export function speakerRunning(handle) {
  return handle.context.state === "running";
}

// Frames queued and not yet played (to within the worklet's last report).
export function speakerQueued(handle) {
  return Math.max(0, handle.pushed - handle.played);
}

// Seconds between a sample leaving the worklet and being heard.
export function speakerLatency(handle) {
  return handle.context.outputLatency || handle.context.baseLatency || 0;
}

// Queues interleaved stereo samples.
export function speakerPush(handle, samples) {
  handle.pushed += samples.length / 2;
  handle.node.port.postMessage(samples, [samples.buffer]);
}

// Drops what's queued (the session stopped sending this viewer audio).
export function speakerClear(handle) {
  handle.node.port.postMessage(new Float32Array(0));
  handle.pushed = handle.played;
}
