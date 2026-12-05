// SPDX-License-Identifier: GPL-3.0
// sr835.js --- Live X and Y from an SR835's stream over WebSocket
// Copyright (c) 2026 Jakob Kastelic

const RING = 1 << 20;
const xs = new Float32Array(RING);
const ys = new Float32Array(RING);
let ws = null;
let written = 0;   // records received
let shown = 0;     // records handed to the plots
let nextIndex = -1;
let lost = 0;
let rate = 0;
let status = 'not connected';
let bytes = 0;      // bytes received
let mark = { t: 0, bytes: 0 };
let mbps = 0;

export function sr835Info() {
  return { status, rate, lost, records: written };
}

// The data received, in Mbit/s, over the last second or so.
export function sr835Mbps() {
  const t = performance.now();
  if (t - mark.t >= 1000) {
    mbps = (bytes - mark.bytes) * 8e-3 / (t - mark.t);
    mark = { t, bytes };
  }
  return mbps;
}

// Opens the stream at `address` (host or host:port), turns the stream on
// and asks its record rate, which is 0 while it is off.
export function sr835Connect(address, onRate) {
  if (ws) ws.close();
  const url = 'ws://' + (address.includes(':') ? address : address + ':9000');
  status = 'connecting';
  ws = new WebSocket(url);
  ws.binaryType = 'arraybuffer';
  ws.onopen = () => {
    status = 'connected';
    ws.send('STReam:ENABle ON');
    ws.send('STReam:SRATe?');
  };
  ws.onmessage = (m) => {
    bytes += typeof m.data === 'string' ? m.data.length : m.data.byteLength;
    if (typeof m.data === 'string') {
      const r = parseFloat(m.data);
      if (r > 0) { rate = r; onRate(r); }
      return;
    }
    const b = new DataView(m.data);
    if (b.getUint8(0) === 0x23) return;  // a block answer
    for (let o = 0; o + 1024 <= b.byteLength; o += 1024) block(b, o);
  };
  ws.onerror = () => { status = 'error'; };
  ws.onclose = () => { if (status !== 'error') status = 'closed'; ws = null; };
}

// A demodulator block (magic 0x5A3D): word 0 the chunk's header with its
// record count, word 1 its first record's index, then X, Y records.
function block(b, o) {
  if (b.getUint16(o, true) !== 0x5A3D) return;
  const head = b.getUint32(o + 4, true);
  const count = head & 0x1FFF;
  const index = b.getUint32(o + 8, true);
  if (count === 0 || (head >> 19) & 1) return;  // demodulator 2's
  if (nextIndex >= 0 && index !== nextIndex) lost += (index - nextIndex) >>> 0;
  nextIndex = (index + count) >>> 0;
  for (let i = 0; i < count; i++) {
    const at = written % RING;
    xs[at] = b.getFloat32(o + 12 + 8 * i, true);
    ys[at] = b.getFloat32(o + 16 + 8 * i, true);
    written++;
  }
}

// The records received since the last call, at most `most` of the newest,
// as X and Y traces on a time axis in seconds.
export function sr835Frame(most) {
  const n = Math.min(written - shown, most, RING);
  const from = written - n;
  shown = written;
  const x = new Float32Array(n), y = new Float32Array(n), t = new Float32Array(n);
  for (let i = 0; i < n; i++) {
    const at = (from + i) % RING;
    x[i] = xs[at];
    y[i] = ys[at];
    t[i] = rate > 0 ? ((from + i) / rate) % 1e4 : from + i;
  }
  return [{ label: 'X', data: x, xData: t }, { label: 'Y', data: y, xData: t }];
}
