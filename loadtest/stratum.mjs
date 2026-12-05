// Stratum V1 pieces for the load harness: a stand-in pool that accepts
// every share and counts what reaches it, and simulated miners that submit
// shares through the mine's proxy at a set rate.
//
// The shares are not real proof of work: the pool accepts whatever it is
// sent. That is enough to load the proxy (parsing, forwarding, routing,
// crediting, the share journal), which does not check the hash itself; it
// trusts the pool's verdict as it does in production.
import { createServer, connect } from "node:net";
import { once } from "node:events";

/** Newline-delimited JSON reader on a socket. */
function lines(sock, onMessage) {
  let buf = "";
  sock.setEncoding("utf8");
  sock.on("data", (chunk) => {
    buf += chunk;
    let i;
    while ((i = buf.indexOf("\n")) >= 0) {
      const line = buf.slice(0, i).trim();
      buf = buf.slice(i + 1);
      if (!line) continue;
      let msg;
      try {
        msg = JSON.parse(line);
      } catch {
        continue;
      }
      onMessage(msg);
    }
  });
}

/**
 * A pool on 127.0.0.1:`port` (0 = any) that takes any worker, sends one
 * job at `difficulty` and accepts every share. Extranonce2 is 8 bytes so
 * the proxy can give each miner its own slice (seamless switching).
 * Resolves to `{ port, stats, close }`; `stats.byWorker` counts accepted
 * shares per worker name.
 */
export async function startPool({ port = 0, difficulty = 1, label = "pool" } = {}) {
  const stats = { connections: 0, open: 0, authorizes: 0, shares: 0, byWorker: new Map() };
  const sockets = new Set();
  const server = createServer((sock) => {
    stats.connections++;
    stats.open++;
    sockets.add(sock);
    sock.setNoDelay(true);
    let en1 = (stats.connections & 0xffffffff).toString(16).padStart(8, "0");
    const send = (o) => sock.write(JSON.stringify(o) + "\n");
    lines(sock, (msg) => {
      const { id, method, params } = msg;
      if (method === "mining.subscribe") {
        send({ id, result: [[["mining.notify", label]], en1, 8], error: null });
      } else if (method === "mining.configure") {
        send({ id, result: { "version-rolling": true, "version-rolling.mask": "1fffe000" }, error: null });
      } else if (method === "mining.authorize") {
        stats.authorizes++;
        send({ id, result: true, error: null });
        send({ id: null, method: "mining.set_difficulty", params: [difficulty] });
        send({
          id: null,
          method: "mining.notify",
          params: [label, "11".repeat(32), "01000000010000", "ffffffff", [], "20000000", "1d00ffff", nowHex(), true],
        });
      } else if (method === "mining.submit") {
        stats.shares++;
        const w = String(params?.[0] ?? "");
        stats.byWorker.set(w, (stats.byWorker.get(w) ?? 0) + 1);
        send({ id, result: true, error: null });
      } else if (id !== undefined && id !== null) {
        send({ id, result: true, error: null });
      }
    });
    sock.on("error", () => {});
    sock.on("close", () => {
      stats.open--;
      sockets.delete(sock);
    });
  });
  // A deep backlog: the proxy dials the pool once per miner, and thousands
  // of miners connecting at once would otherwise overflow Node's default
  // (511) and fail here rather than in the mine.
  server.listen({ port, host: "127.0.0.1", backlog: 8192 });
  await once(server, "listening");
  return {
    port: server.address().port,
    stats,
    close: () => {
      for (const s of sockets) s.destroy();
      return new Promise((r) => server.close(r));
    },
  };
}

const nowHex = () => Math.floor(Date.now() / 1000).toString(16).padStart(8, "0");

/**
 * One simulated miner: subscribes and authorizes as `worker` through the
 * proxy at `host:port`, then submits a share every `intervalMs` while it
 * has a job. Each submit's round trip (proxy -> pool -> proxy) goes to
 * `recorder`. Follows `mining.notify` and `mining.set_extranonce`, so it
 * keeps working across the proxy's seamless pool switches.
 */
export class Miner {
  constructor({ host = "127.0.0.1", port, worker, intervalMs = 1000, recorder, connectRecorder }) {
    Object.assign(this, { host, port, worker, intervalMs, recorder, connectRecorder });
    this.nextId = 1;
    this.pending = new Map();
    this.job = null;
    this.en2Size = 4;
    this.accepted = 0;
    this.rejected = 0;
    this.disconnects = 0;
    this.notifies = 0;
    this.stopped = false;
    this.timer = null;
  }

  async start() {
    const t0 = performance.now();
    this.sock = connect({ host: this.host, port: this.port });
    this.sock.setNoDelay(true);
    this.sock.on("error", () => {});
    this.sock.on("close", () => {
      if (!this.stopped) this.disconnects++;
      for (const { reject } of this.pending.values()) reject(new Error("closed"));
      this.pending.clear();
      clearInterval(this.timer);
    });
    lines(this.sock, (m) => this.onMessage(m));
    await once(this.sock, "connect");
    // Subscribe and authorize back to back, as Bitaxe firmware does: the
    // proxy waits up to 2 s for an authorize before placing the miner.
    const [sub, auth] = await Promise.all([
      this.request("mining.subscribe", ["hashu-loadtest/1"]),
      this.request("mining.authorize", [this.worker, "x"]),
    ]);
    this.en2Size = Number(sub?.[2] ?? 4);
    if (auth !== true) throw new Error(`authorize refused: ${JSON.stringify(auth)}`);
    this.connectRecorder?.add(performance.now() - t0);
    this.timer = setInterval(() => this.submit(), this.intervalMs);
  }

  onMessage(m) {
    if (m.id !== null && m.id !== undefined && this.pending.has(m.id)) {
      const p = this.pending.get(m.id);
      this.pending.delete(m.id);
      if (m.error) p.reject(Object.assign(new Error(JSON.stringify(m.error)), { stratum: m.error }));
      else p.resolve(m.result);
      return;
    }
    if (m.method === "mining.notify") {
      this.job = m.params;
      this.notifies++;
    } else if (m.method === "mining.set_extranonce") {
      this.en2Size = Number(m.params?.[1] ?? this.en2Size);
    }
  }

  request(method, params) {
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      this.sock.write(JSON.stringify({ id, method, params }) + "\n");
    });
  }

  async submit() {
    if (!this.job || this.sock.destroyed) return;
    const en2 = Math.floor(Math.random() * 2 ** 32)
      .toString(16)
      .padStart(this.en2Size * 2, "0")
      .slice(-this.en2Size * 2);
    const nonce = Math.floor(Math.random() * 2 ** 32).toString(16).padStart(8, "0");
    const t0 = performance.now();
    try {
      const ok = await this.request("mining.submit", [this.worker, this.job[0], en2, this.job[7], nonce]);
      if (ok === true) {
        this.accepted++;
        this.recorder?.add(performance.now() - t0);
      } else {
        this.rejected++;
        this.recorder?.fail(new Error("share rejected"));
      }
    } catch (e) {
      // A submit cut off by our own stop() at the end of a stage is not
      // the proxy's failure.
      if (this.stopped) return;
      this.rejected++;
      this.recorder?.fail(e);
    }
  }

  stop() {
    this.stopped = true;
    clearInterval(this.timer);
    this.sock?.destroy();
  }
}
