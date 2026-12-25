// A fake WebSocket and a fake audio backend for the tests: the test plays the server.

export function makeServer() {
  const sockets = [];
  const waiters = [];
  class FakeWebSocket {
    static CONNECTING = 0;
    static OPEN = 1;
    static CLOSING = 2;
    static CLOSED = 3;
    constructor(url) {
      this.url = url;
      this.readyState = 0;
      this.sent = [];
      this.binaryType = 'blob';
      this.closedBy = null;
      sockets.push(this);
      for (const w of waiters.splice(0)) w(this);
    }
    send(d) {
      if (this.readyState !== 1) throw new Error('not open');
      this.sent.push(typeof d === 'string' ? JSON.parse(d) : { binary: [...new Uint8Array(d.buffer ?? d, d.byteOffset ?? 0, d.byteLength)] });
    }
    close(code) {
      if (this.readyState === 3) return;
      this.readyState = 3;
      this.closedBy = 'client';
      queueMicrotask(() => this.onclose && this.onclose({ code: code ?? 1000, reason: '' }));
    }
    // The server's side.
    open() {
      this.readyState = 1;
      this.onopen && this.onopen({});
    }
    recv(m) {
      this.onmessage && this.onmessage({ data: JSON.stringify(m) });
    }
    recvBinary(bytes) {
      const b = bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength);
      this.onmessage && this.onmessage({ data: b });
    }
    drop() {
      if (this.readyState === 3) return;
      this.readyState = 3;
      this.closedBy = 'server';
      this.onclose && this.onclose({ code: 1006, reason: '' });
    }
    /** The text messages sent, without pings and without their `ref` (which `sent` has). */
    texts() {
      return this.sent.filter((m) => !m.binary && m.t !== 'ping').map(({ ref, ...m }) => m);
    }
    binaries() {
      return this.sent.filter((m) => m.binary).map((m) => m.binary);
    }
  }
  return {
    WebSocket: FakeWebSocket,
    sockets,
    /** The next socket the client makes (or the newest if `already` and one exists). */
    next() {
      return new Promise((resolve) => waiters.push(resolve));
    },
    get last() {
      return sockets[sockets.length - 1];
    },
  };
}

export function fakeAudio(opts = {}) {
  const a = {
    started: 0,
    stopped: 0,
    frameMs: [],
    received: [],
    limits: null,
    volumes: [],
    muted: null,
    onPacket: null,
    async capabilities() {
      return { talk: true, listen: true };
    },
    async startMic({ frameMs, onPacket }) {
      if (opts.refuse) {
        const e = new Error('Permission denied');
        e.name = 'NotAllowedError';
        throw e;
      }
      a.micFrameMs = frameMs;
      a.onPacket = onPacket;
      a.started++;
    },
    stopMic() {
      a.stopped++;
    },
    setFrameMs(ms) {
      a.frameMs.push(ms);
    },
    receive(f) {
      a.received.push(f);
    },
    setLimits(site, channels) {
      a.limits = { site, channels };
    },
    replayEnded() {
      a.replayEnds = (a.replayEnds || 0) + 1;
    },
    setVolume(c, v) {
      a.volumes.push([c, v]);
    },
    setMuted(m) {
      a.muted = m;
    },
    close() {
      a.closed = true;
    },
    /** The microphone makes a packet. */
    packet(...bytes) {
      if (a.onPacket) a.onPacket(new Uint8Array(bytes));
    },
  };
  return a;
}

export const tick = (ms = 0) => new Promise((r) => setTimeout(r, ms));

/** Waits until `cond()` holds (or fails after `ms`). */
export async function until(cond, ms = 2000, what = 'a condition') {
  const end = Date.now() + ms;
  while (!cond()) {
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    await tick(2);
  }
}

export function hello(extra = {}) {
  return {
    t: 'hello',
    sid: 17,
    me: { name: 'user-a', key: 'user-a', user: true, admin: false, dispatch: false, roles: [] },
    channels: [
      { id: 3, name: 'Dispatch', kind: 'walkie', half_duplex: true, latency: 'standard', frame_ms: 20, jitter_start_ms: 200, jitter_max_ms: 2000, may_talk: true, needs_password: false },
      { id: 4, name: 'Yard', kind: 'walkie', half_duplex: false, latency: 'low', frame_ms: 10, jitter_start_ms: 20, jitter_max_ms: 2000, may_talk: true, needs_password: true },
    ],
    joined: [],
    users: ['user-a', 'user-b'],
    settings: { instant_from: 'anyone' },
    latency: 'standard',
    frame_ms: 20,
    link: { ping_s: 10, idle_timeout_s: 30, resume_s: 120, jitter_start_ms: 200, jitter_max_ms: 2000, link_connect_ms: 3000, quic: null },
    ...extra,
  };
}
