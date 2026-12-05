// Unit tests for the harness's measurements: what it reports must be
// what it measured.
import assert from "node:assert/strict";
import { test } from "node:test";
import { Recorder, closedLoop, errorKind, percentile, saturated, split, summarize, table } from "./stats.mjs";
import { redemptionIdFor, hashrateRequest } from "./mint.mjs";
import { startPool, Miner } from "./stratum.mjs";

test("percentile is nearest-rank", () => {
  const s = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
  assert.equal(percentile(s, 50), 5);
  assert.equal(percentile(s, 90), 9);
  assert.equal(percentile(s, 99), 10);
  assert.equal(percentile(s, 0), 1);
  assert.equal(percentile([], 50), null);
  assert.equal(percentile([7], 99), 7);
});

test("summarize counts, rates and percentiles", () => {
  const r = summarize("op", [30, 10, 20], 1, 1000, new Map([["HTTP 500", 1]]));
  assert.equal(r.ok, 3);
  assert.equal(r.errors, 1);
  assert.equal(r.error_rate, 0.25);
  assert.equal(r.per_sec, 3);
  assert.equal(r.p50_ms, 20);
  assert.equal(r.max_ms, 30);
  assert.deepEqual(r.error_kinds, { "HTTP 500": 1 });
  const empty = summarize("none", [], 0, 0);
  assert.equal(empty.error_rate, 0);
  assert.equal(empty.per_sec, null);
  assert.equal(empty.p99_ms, null);
});

test("Recorder keeps successes and groups failures", async () => {
  const r = new Recorder("x");
  assert.equal(await r.time(async () => 42), 42);
  await assert.rejects(r.time(async () => {
    throw Object.assign(new Error("boom"), { status: 503, body: { detail: "busy" } });
  }));
  r.add(5);
  r.fail(new Error("plain"));
  const s = r.summary(1000);
  assert.equal(s.ok, 2);
  assert.equal(s.errors, 2);
  assert.deepEqual(s.error_kinds, { "HTTP 503 busy": 1, plain: 1 });
});

test("errorKind names HTTP, socket and other errors", () => {
  assert.equal(errorKind({ status: 400, body: { error: "bad" } }), "HTTP 400 bad");
  assert.equal(errorKind({ status: 502, body: "x" }), "HTTP 502");
  assert.equal(errorKind(new Error("x", { cause: { code: "ECONNRESET" } })), "ECONNRESET");
  assert.equal(errorKind({ code: "EMFILE" }), "EMFILE");
  assert.equal(errorKind("odd"), "odd");
});

test("saturated trips on errors or a slow p99", () => {
  const ok = summarize("a", [1, 2, 3], 0, 1000);
  assert.equal(saturated(ok), false);
  assert.equal(saturated(summarize("b", [1], 1, 1000)), true);
  assert.equal(saturated(summarize("c", [5000], 0, 1000)), true);
  assert.equal(saturated(summarize("d", [5000], 0, 1000), { maxP99Ms: 6000 }), false);
  assert.equal(saturated(summarize("e", [], 0, 1000)), false);
});

test("closedLoop runs every worker until time is up", async () => {
  const seen = new Set();
  const { iterations, wallMs } = await closedLoop(3, 50, async (i) => {
    seen.add(i);
    await new Promise((r) => setTimeout(r, 5));
    if (i === 2) throw new Error("ignored");
  });
  assert.deepEqual([...seen].sort(), [0, 1, 2]);
  assert.ok(iterations >= 3);
  assert.ok(wallMs >= 50);
});

test("table renders rows with extra columns", () => {
  const t = table([{ ...summarize("op", [1.25], 0, 1000), concurrency: 4 }], ["concurrency"]);
  const lines = t.split("\n");
  assert.equal(lines.length, 3);
  assert.match(lines[0], /\| op \| concurrency \| ok \|/);
  assert.match(lines[2], /\| op \| 4 \| 1 \| 0 \| 1 \| 1\.3 \|/);
  assert.match(table([{ name: "n", ok: null }]), /–/);
});

test("redemption ids match hashu_mint::melt::redemption_id_for", () => {
  // SHA-256("abc") = ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad
  assert.equal(redemptionIdFor("abc"), "ba7816bf8f01cfea414140de5dae2223");
  const req = JSON.parse(hashrateRequest("stratum+tcp://127.0.0.1:1", "w", 1024));
  assert.equal(req.amount_tih, 1024);
  assert.match(req.nonce, /^[0-9a-f]{16}$/);
});

test("a miner mines against the stand-in pool", async () => {
  const pool = await startPool({ difficulty: 2 });
  const submit = new Recorder("submit");
  const connect = new Recorder("connect");
  const m = new Miner({ port: pool.port, worker: "t.rig", intervalMs: 10, recorder: submit, connectRecorder: connect });
  await m.start();
  await new Promise((r) => setTimeout(r, 120));
  m.stop();
  await new Promise((r) => setTimeout(r, 20));
  assert.equal(connect.samples.length, 1);
  assert.ok(m.accepted > 0, "shares accepted");
  assert.equal(m.en2Size, 8);
  assert.equal(pool.stats.byWorker.get("t.rig"), pool.stats.shares);
  assert.equal(m.disconnects, 0);
  await pool.close();
});

test("split spreads clients over threads", () => {
  assert.deepEqual(split(14, 3), [5, 5, 4]);
  assert.deepEqual(split(2, 3), [1, 1]);
  assert.deepEqual(split(1, 1), [1]);
  assert.deepEqual(split(0, 4), [0]);
});

test("recorders merge across threads", () => {
  const a = new Recorder("op");
  a.add(1);
  a.fail(new Error("x"));
  const b = new Recorder("op");
  b.add(2);
  b.fail(new Error("x"));
  b.fail(new Error("y"));
  const sent = JSON.parse(JSON.stringify(b.toJSON()));
  a.merge(sent);
  assert.deepEqual(a.samples, [1, 2]);
  assert.equal(a.errors, 3);
  assert.deepEqual(Object.fromEntries(a.errorKinds), { x: 2, y: 1 });
});
