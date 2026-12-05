// Load and stress test for a local Hashu mine. run.sh starts the mine
// (fake Lightning, epochs on, fixed price) and runs this; see README.md.
//
//   node load.mjs [scenario ...]   scenarios: reads mint swap proxy redeem streams requests (default: all)
//
// Environment: MINT_URL, STRATUM (host:port of the mine's proxy),
// CONTROL_URL, POOL_PORT (the mine's --upstream, started here),
// MINE_PID (sampled for CPU and memory), STAGE_SECONDS, OUT (JSON file).
// Every number written is measured in this run.
import { writeFileSync, readFileSync } from "node:fs";
import { Recorder, saturated, split, table } from "./stats.mjs";
import { startPool, Miner } from "./stratum.mjs";
import { Worker } from "node:worker_threads";
import { availableParallelism } from "node:os";
import { Mint, hashrateRequest, redemptionIdFor, sleep } from "./mint.mjs";
import { READS, buy, flows } from "./flows.mjs";

const MINT_URL = process.env.MINT_URL ?? "http://127.0.0.1:8088";
const [STRATUM_HOST, STRATUM_PORT] = (process.env.STRATUM ?? "127.0.0.1:3333").split(":");
const CONTROL_URL = process.env.CONTROL_URL ?? "http://127.0.0.1:3334";
const POOL_PORT = Number(process.env.POOL_PORT ?? 3340);
const MINE_PID = process.env.MINE_PID ? Number(process.env.MINE_PID) : null;
const STAGE_MS = Number(process.env.STAGE_SECONDS ?? 10) * 1000;
const OUT = process.env.OUT ?? "loadtest-results.json";
// Load threads for the HTTP flows; run.sh pins them off the mine's CPUs.
const THREADS = Number(process.env.THREADS ?? availableParallelism());
const list = (name, dflt) => (process.env[name] ?? dflt).split(",").map(Number);

const mint = new Mint(MINT_URL);
const results = { started: new Date().toISOString(), mint_url: MINT_URL, stage_seconds: STAGE_MS / 1000, scenarios: {} };
const report = [];
const log = (...a) => console.error(...a);

// --- Mine process sampling (Linux /proc) -------------------------------

const TICKS = 100; // USER_HZ on Linux
function procSample(pid) {
  try {
    const stat = readFileSync(`/proc/${pid}/stat`, "utf8");
    const f = stat.slice(stat.lastIndexOf(")") + 2).split(" ");
    const cpuTicks = Number(f[11]) + Number(f[12]);
    const status = readFileSync(`/proc/${pid}/status`, "utf8");
    const rssKb = Number(/VmRSS:\s+(\d+)/.exec(status)?.[1] ?? 0);
    const threads = Number(/Threads:\s+(\d+)/.exec(status)?.[1] ?? 0);
    let fds = null;
    try {
      fds = readdirCount(`/proc/${pid}/fd`);
    } catch {
      /* not ours */
    }
    return { t: performance.now(), cpuTicks, rssKb, threads, fds };
  } catch {
    return null;
  }
}
import { readdirSync } from "node:fs";
const readdirCount = (d) => readdirSync(d).length;

/** Sample the mine every second while `fn` runs; returns fn's result plus
 * the mine's mean CPU (% of one core), peak RSS and peak open files. */
async function sampled(fn) {
  if (!MINE_PID) return { out: await fn(), mine: null };
  const first = procSample(MINE_PID);
  let peakRss = first?.rssKb ?? 0;
  let peakFds = first?.fds ?? 0;
  const timer = setInterval(() => {
    const s = procSample(MINE_PID);
    if (s) {
      peakRss = Math.max(peakRss, s.rssKb);
      peakFds = Math.max(peakFds, s.fds ?? 0);
    }
  }, 1000);
  try {
    const out = await fn();
    const last = procSample(MINE_PID);
    const mine =
      first && last
        ? {
            cpu_pct: Math.round(((last.cpuTicks - first.cpuTicks) / TICKS / ((last.t - first.t) / 1000)) * 1000) / 10,
            peak_rss_mb: Math.round(Math.max(peakRss, last.rssKb) / 102.4) / 10,
            peak_fds: Math.max(peakFds, last.fds ?? 0),
            threads: last.threads,
            alive: true,
          }
        : { alive: !!last };
    return { out, mine };
  } finally {
    clearInterval(timer);
  }
}

// --- Closed-loop stages on worker threads -----------------------------

/** One stage of `flow` with `c` clients spread over THREADS threads. */
async function stage(flow, c) {
  const parts = split(c, THREADS);
  const workers = parts.map(
    (concurrency) =>
      new Worker(new URL("./thread.mjs", import.meta.url), {
        workerData: { flow, concurrency, durationMs: STAGE_MS, mintUrl: MINT_URL, poolPort: pool.port },
      })
  );
  const message = (w, key) =>
    new Promise((resolve, reject) => {
      const on = (m) => {
        if (m[key]) {
          w.off("message", on);
          resolve(m);
        }
      };
      w.on("message", on);
      w.once("error", reject);
    });
  await Promise.all(workers.map((w) => message(w, "ready")));
  const { out, mine } = await sampled(async () => {
    const done = workers.map((w) => message(w, "done"));
    for (const w of workers) w.postMessage("go");
    return Promise.all(done);
  });
  await Promise.all(workers.map((w) => w.terminate()));
  const recs = flowsByName[flow].recs();
  for (const part of out) for (const [k, r] of Object.entries(part.recs)) recs[k].merge(r);
  return { recs, wallMs: Math.max(...out.map((p) => p.wallMs)), mine };
}

function ramp(name, levels, flow = name) {
  return async () => {
    const stages = [];
    for (const c of levels) {
      log(`${name}: concurrency ${c} for ${STAGE_MS / 1000}s on ${split(c, THREADS).length} thread(s)`);
      const { recs, wallMs, mine } = await stage(flow, c);
      const rows = Object.values(recs).map((r) => ({ ...r.summary(wallMs), concurrency: c }));
      const st = { concurrency: c, ops: rows, mine };
      stages.push(st);
      const broke = rows.some((r) => !r.name.includes("fake Lightning") && saturated(r));
      log(table(rows, ["concurrency"]), mine ? `\nmine ${JSON.stringify(mine)}` : "");
      for (const r of rows) if (r.errors) log(`  ${r.name} errors: ${JSON.stringify(r.error_kinds)}`);
      if (broke) {
        st.saturated = true;
        log(`${name}: saturated at concurrency ${c}`);
        break;
      }
    }
    results.scenarios[name] = { threads: THREADS, stages };
    report.push(`### ${name}\n\n${stageTable(stages)}`);
  };
}

function stageTable(stages) {
  const rows = stages.flatMap((s) =>
    s.ops.map((o) => ({ ...o, mine_cpu: s.mine?.cpu_pct ?? null, mine_rss: s.mine?.peak_rss_mb ?? null }))
  );
  return table(rows, ["concurrency", "mine_cpu", "mine_rss"]);
}

// --- Scenarios ---------------------------------------------------------

/** Wallet start-up reads, one endpoint at a time so each gets its own
 * ceiling. */
async function reads() {
  for (const path of READS) await ramp(`GET ${path}`, list("READ_LEVELS", "1,8,32,128,512"))();
}

/** Buying: quote, wait for (fake) Lightning to pay, mint. */
const mintFlow = ramp("mint", list("MINT_LEVELS", "1,4,16,64,256"));

/** Swapping and checking state, on vouchers bought beforehand: each client
 * swaps its own proofs again and again (a wallet splitting and
 * receiving), then checks their state. */
const swapFlow = ramp("swap", list("SWAP_LEVELS", "1,4,16,64,256"));

/** NUT-18 redeem requests: create, then pay from a "stock wallet". */
const requests = ramp("requests", list("REQUEST_LEVELS", "1,4,16,64"));

/** Miners through the proxy to the default pool, ramping miners. */
async function proxy() {
  const levels = list("MINER_LEVELS", "10,100,500,1000,2000");
  const interval = Number(process.env.SHARE_INTERVAL_MS ?? 1000);
  const stages = [];
  for (const n of levels) {
    log(`proxy: ${n} miners, one share every ${interval} ms each`);
    const submit = new Recorder("mining.submit round trip");
    const connect = new Recorder("connect+subscribe+authorize");
    const before = { ...pool.stats };
    const { out, mine } = await sampled(async () => {
      const miners = [];
      const t0 = performance.now();
      // CONNECT_RATE (miners per second) staggers the connects; by default
      // they all connect at once, as after a mine restart.
      const rate = Number(process.env.CONNECT_RATE ?? 0);
      const starts = await Promise.allSettled(
        Array.from({ length: n }, async (_, i) => {
          if (rate > 0) await sleep((i * 1000) / rate);
          const m = new Miner({
            host: STRATUM_HOST,
            port: Number(STRATUM_PORT),
            worker: `load.rig${i}`,
            intervalMs: interval,
            recorder: submit,
            connectRecorder: connect,
          });
          miners.push(m);
          return m.start();
        })
      );
      const failedStarts = starts.filter((s) => s.status === "rejected");
      for (const f of failedStarts) connect.fail(f.reason);
      const connectedMs = performance.now() - t0;
      submit.samples.length = 0;
      const m0 = performance.now();
      await sleep(STAGE_MS);
      const wallMs = performance.now() - m0;
      const disconnects = miners.reduce((a, m) => a + m.disconnects, 0);
      for (const m of miners) m.stop();
      await sleep(1000);
      return { wallMs, connectedMs, disconnects, failed: failedStarts.length };
    });
    const sub = submit.summary(out.wallMs);
    const stage = {
      miners: n,
      offered_shares_per_sec: Math.round((n * 1000) / interval),
      ops: [{ ...sub, miners: n }, { ...connect.summary(out.connectedMs), miners: n }],
      pool_shares: pool.stats.shares - before.shares,
      pool_connections: pool.stats.connections - before.connections,
      disconnects: out.disconnects,
      failed_connects: out.failed,
      mine,
    };
    stages.push(stage);
    log(table(stage.ops, ["miners"]), `\npool got ${stage.pool_shares} shares; disconnects ${out.disconnects}`, mine ? `\nmine ${JSON.stringify(mine)}` : "");
    if (saturated(sub) || out.failed > n * 0.01 || out.disconnects > n * 0.01 || (mine && !mine.alive)) {
      stage.saturated = true;
      log(`proxy: saturated at ${n} miners`);
      break;
    }
  }
  results.scenarios.proxy = { share_interval_ms: interval, pool_difficulty: POOL_DIFF, connect_rate: Number(process.env.CONNECT_RATE ?? 0), stages };
  const rows = stages.flatMap((s) =>
    s.ops.map((o) => ({ ...o, offered: s.offered_shares_per_sec, mine_cpu: s.mine?.cpu_pct ?? null, mine_rss: s.mine?.peak_rss_mb ?? null, drops: s.disconnects }))
  );
  report.push(`### proxy (miners -> mine -> pool, ${interval} ms per share per miner)\n\n${table(rows, ["miners", "offered", "drops", "mine_cpu", "mine_rss"])}`);
}

/** Open redemptions while rigs mine, and watch them fill at a second pool. */
async function redeem() {
  const levels = list("REDEEM_LEVELS", "1,10,50,200");
  const rigs = Number(process.env.REDEEM_RIGS ?? 400);
  const interval = Number(process.env.SHARE_INTERVAL_MS ?? 1000);
  const amount = Number(process.env.REDEEM_TIH ?? 1024);
  const redeemPool = await startPool({ difficulty: POOL_DIFF, label: "redeem" });
  const poolUrl = `stratum+tcp://127.0.0.1:${redeemPool.port}`;
  const miners = await startMiners(rigs, interval);
  log(`redeem: ${rigs} rigs mining; warming up the router's rate estimates`);
  await sleep(15_000);
  const stages = [];
  for (const n of levels) {
    const recs = {
      buy: new Recorder("buy 1 voucher (incl. fake Lightning)"),
      quote: new Recorder("POST /v1/melt/quote/hashrate"),
      melt: new Recorder("POST /v1/melt/hashrate (answers when filled)"),
      status: new Recorder("GET /checkout/api/redemption/{id}"),
      fill: new Recorder("redemption open -> filled"),
    };
    const buyRecs = { quote: new Recorder("q"), quoteState: new Recorder("s"), mint: new Recorder("m") };
    log(`redeem: ${n} redemptions of ${amount} TiH at once`);
    let meltWaitTimeouts = 0;
    const { out, mine } = await sampled(async () => {
      const t0 = performance.now();
      const ids = await Promise.all(
        Array.from({ length: n }, async (_, i) => {
          try {
            const tb = performance.now();
            const proofs = await buy(mint, amount, buyRecs);
            recs.buy.add(performance.now() - tb);
            const request = hashrateRequest(poolUrl, `redeem${n}.w${i}`, amount);
            const q = await recs.quote.time(() => mint.post("/v1/melt/quote/hashrate", { method: "hashrate", request, unit: "tih" }));
            const opened = performance.now();
            // cdk answers the melt when the redemption fills, or with
            // code 20005 after its wait times out (still open, still filling).
            const tm = performance.now();
            try {
              await mint.post("/v1/melt/hashrate", { quote: q.quote, inputs: proofs });
              recs.melt.add(performance.now() - tm);
            } catch (e) {
              if (e.body?.code !== 20005) {
                recs.melt.fail(e);
                throw e;
              }
              meltWaitTimeouts++;
            }
            return { id: redemptionIdFor(request), opened, quote: q.quote };
          } catch (e) {
            return null;
          }
        })
      );
      const open = ids.filter(Boolean);
      const deadline = performance.now() + Number(process.env.REDEEM_TIMEOUT_S ?? 180) * 1000;
      const pending = new Set(open);
      while (pending.size && performance.now() < deadline) {
        await Promise.all(
          [...pending].map(async (r) => {
            try {
              const s = await recs.status.time(() => mint.get(`/checkout/api/redemption/${r.id}`));
              if (s.state === "completed" || s.complete === true || s.state === "PAID" || s.done === true) {
                recs.fill.add(performance.now() - r.opened);
                pending.delete(r);
              }
            } catch {
              /* counted */
            }
          })
        );
        await sleep(1000);
      }
      for (const r of pending) recs.fill.fail(new Error("not filled before timeout"));
      return { wallMs: performance.now() - t0, opened: open.length, unfilled: pending.size };
    });
    const ops = Object.values(recs).map((r) => ({ ...r.summary(out.wallMs), redemptions: n }));
    const stage = { redemptions: n, amount_tih: amount, rigs, opened: out.opened, unfilled: out.unfilled, melt_wait_timeouts: meltWaitTimeouts, ops, mine };
    stages.push(stage);
    log(table(ops, ["redemptions"]), `\nunfilled ${out.unfilled}`, mine ? `\nmine ${JSON.stringify(mine)}` : "");
    // Fill time and the melt's answer are set by the router's pacing
    // (an order is spread over about a minute), not by load: judge only
    // the API calls, and whether everything filled.
    const paced = [recs.fill.name, recs.melt.name, recs.buy.name];
    if (out.unfilled > 0 || ops.some((o) => !paced.includes(o.name) && saturated(o))) {
      stage.saturated = true;
      break;
    }
  }
  const lastFilled = { shares_at_redeem_pool: redeemPool.stats.shares, redeem_pool_connections: redeemPool.stats.connections };
  for (const m of miners) m.stop();
  await redeemPool.close();
  results.scenarios.redeem = { rigs, share_interval_ms: interval, pool_difficulty: POOL_DIFF, stages, ...lastFilled };
  const rows = stages.flatMap((s) => s.ops.map((o) => ({ ...o, unfilled: s.unfilled, mine_cpu: s.mine?.cpu_pct ?? null })));
  report.push(`### redeem (${rigs} rigs, ${amount} TiH each, pool difficulty ${POOL_DIFF})\n\n${table(rows, ["redemptions", "unfilled", "mine_cpu"])}`);
}

async function startMiners(n, interval) {
  const miners = Array.from(
    { length: n },
    (_, i) => new Miner({ host: STRATUM_HOST, port: Number(STRATUM_PORT), worker: `load.bg${i}`, intervalMs: interval })
  );
  await Promise.allSettled(miners.map((m) => m.start()));
  return miners;
}

/** Many wallets watching one redemption's share stream (WebSocket). */
async function streams() {
  const levels = list("STREAM_LEVELS", "10,100,250,300");
  const interval = Number(process.env.SHARE_INTERVAL_MS ?? 1000);
  const rigs = Number(process.env.STREAM_RIGS ?? 50);
  const redeemPool = await startPool({ difficulty: POOL_DIFF, label: "stream" });
  const miners = await startMiners(rigs, interval);
  await sleep(15_000);
  // One redemption big enough to stay open through every stage.
  const amount = Number(process.env.STREAM_TIH ?? 1 << 22);
  const proofs = await buy(mint, amount);
  const request = hashrateRequest(`stratum+tcp://127.0.0.1:${redeemPool.port}`, "stream", amount);
  const q = await mint.post("/v1/melt/quote/hashrate", { method: "hashrate", request, unit: "tih" });
  // The melt answers only when the redemption fills (or cdk's wait times
  // out), so don't wait for it: the redemption is open once it lands.
  mint.post("/v1/melt/hashrate", { quote: q.quote, inputs: proofs }).catch(() => {});
  await sleep(1000);
  const id = redemptionIdFor(request);
  const wsUrl = `${MINT_URL.replace(/^http/, "ws")}/checkout/api/redemption/${id}/shares/ws?from=0`;
  const stages = [];
  for (const n of levels) {
    const open = new Recorder("WebSocket open");
    const lag = new Recorder("share credited -> wallet receives");
    let messages = 0;
    const { out, mine } = await sampled(async () => {
      const sockets = await Promise.all(
        Array.from({ length: n }, () =>
          open
            .time(
              () =>
                new Promise((resolve, reject) => {
                  const ws = new WebSocket(wsUrl);
                  ws.onopen = () => resolve(ws);
                  ws.onerror = () => reject(new Error("websocket refused"));
                  ws.onmessage = (ev) => {
                    messages++;
                    try {
                      const m = JSON.parse(ev.data);
                      if (m.type === "share" && m.credited_ms) lag.add(Date.now() - m.credited_ms);
                    } catch {
                      /* not JSON */
                    }
                  };
                })
            )
            .catch(() => null)
        )
      );
      const t0 = performance.now();
      await sleep(STAGE_MS);
      for (const ws of sockets) ws?.close();
      return { wallMs: performance.now() - t0, opened: sockets.filter(Boolean).length };
    });
    const ops = [open.summary(out.wallMs), lag.summary(out.wallMs)].map((o) => ({ ...o, watchers: n }));
    const stage = { watchers: n, opened: out.opened, messages, ops, mine };
    stages.push(stage);
    log(table(ops, ["watchers"]), `\nopened ${out.opened}/${n}, messages ${messages}`, mine ? `\nmine ${JSON.stringify(mine)}` : "");
  }
  for (const m of miners) m.stop();
  await redeemPool.close();
  results.scenarios.streams = { rigs, stages };
  const rows = stages.flatMap((s) => s.ops.map((o) => ({ ...o, opened: s.opened, mine_cpu: s.mine?.cpu_pct ?? null })));
  report.push(`### streams (WebSocket share stream, ${rigs} rigs filling one redemption)\n\n${table(rows, ["watchers", "opened", "mine_cpu"])}`);
}

// --- Main --------------------------------------------------------------

const POOL_DIFF = Number(process.env.POOL_DIFFICULTY ?? 4096);
const pool = await startPool({ port: POOL_PORT, difficulty: POOL_DIFF, label: "default" });
const flowsByName = flows({ poolPort: pool.port, mintUrl: MINT_URL });
const all = { reads, mint: mintFlow, swap: swapFlow, proxy, redeem, streams, requests };
const chosen = process.argv.slice(2).length ? process.argv.slice(2) : Object.keys(all);

for (const name of chosen) {
  if (!all[name]) throw new Error(`unknown scenario ${name}; have ${Object.keys(all).join(", ")}`);
  try {
    await all[name]();
  } catch (e) {
    log(`${name} failed: ${e.stack ?? e}`);
    results.scenarios[name] = { error: String(e.message ?? e) };
    report.push(`### ${name}\n\nfailed: ${e.message ?? e}`);
  }
  writeFileSync(OUT, JSON.stringify(results, null, 2));
}
results.ended = new Date().toISOString();
writeFileSync(OUT, JSON.stringify(results, null, 2));
writeFileSync(OUT.replace(/\.json$/, ".md"), report.join("\n\n") + "\n");
console.log(report.join("\n\n"));
await pool.close();
process.exit(0);
