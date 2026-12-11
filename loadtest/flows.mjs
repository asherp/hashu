// The HTTP flows the load harness repeats, shared by the main process and
// its worker threads (a single JS thread can't blind and unblind fast
// enough to load the mine's swap path: it saturates first).
import { Recorder } from "./stats.mjs";
import { outputsFor, proofsFrom, yOf, sleep } from "./mint.mjs";

/** Wallet start-up reads, one endpoint per flow. */
export const READS = ["/v1/info", "/v1/keys", "/v1/keysets", "/v1/hashu/epochs"];

async function waitPaid(mint, quote, rec) {
  const end = Date.now() + 30_000;
  for (;;) {
    const q = await rec.time(() => mint.get(`/v1/mint/quote/bolt11/${quote}`));
    if (q.state === "PAID" || q.state === "ISSUED") return q;
    if (Date.now() > end) throw new Error(`quote ${quote} still ${q.state}`);
    await sleep(100);
  }
}

const scratch = () => ({ quote: new Recorder("q"), quoteState: new Recorder("s"), mint: new Recorder("m") });

/** One full buy over NUT-04 with fake Lightning: quote, wait paid, mint.
 * `recs` (quote, quoteState, mint, optional paid) time each step. */
export async function buy(mint, amount, recs = scratch()) {
  const ks = await mint.keyset("tih");
  const q = await recs.quote.time(() => mint.post("/v1/mint/quote/bolt11", { amount, unit: "tih" }));
  const t = performance.now();
  await waitPaid(mint, q.quote, recs.quoteState);
  recs.paid?.add(performance.now() - t);
  const outputs = outputsFor(amount, ks);
  const res = await recs.mint.time(() =>
    mint.post("/v1/mint/bolt11", { quote: q.quote, outputs: outputs.map((o) => o.blindedMessage) })
  );
  return proofsFrom(res.signatures, outputs, ks);
}

/** Swap `proofs` for fresh ones of the same total (NUT-03). */
export async function swap(mint, proofs, rec) {
  const ks = await mint.keyset("tih");
  const total = proofs.reduce((n, p) => n + p.amount, 0);
  const outputs = outputsFor(total, ks);
  const res = await rec.time(() =>
    mint.post("/v1/swap", { inputs: proofs, outputs: outputs.map((o) => o.blindedMessage) })
  );
  return proofsFrom(res.signatures, outputs, ks);
}

/**
 * Flows by name. Each has `recs()` (fresh recorders), an optional
 * `prepare(mint, concurrency)` run before timing starts, and
 * `step(mint, i, recs, state)` repeated by each of the loop's clients.
 */
export function flows({ poolPort, mintUrl }) {
  const out = {};
  for (const path of READS) {
    out[`GET ${path}`] = {
      recs: () => ({ get: new Recorder(`GET ${path}`) }),
      step: (mint, i, r) => r.get.time(() => mint.get(path)),
    };
  }
  out.mint = {
    recs: () => ({
      quote: new Recorder("POST /v1/mint/quote/bolt11"),
      quoteState: new Recorder("GET /v1/mint/quote/bolt11/{id}"),
      paid: new Recorder("quote -> PAID (fake Lightning)"),
      mint: new Recorder("POST /v1/mint/bolt11"),
    }),
    step: (mint, i, r) => buy(mint, 1024, r),
  };
  out.swap = {
    recs: () => ({ swap: new Recorder("POST /v1/swap"), check: new Recorder("POST /v1/checkstate") }),
    // Vouchers to swap, bought before the clock starts.
    prepare: async (mint, n) => {
      const held = [];
      for (let i = 0; i < n; i += 32) {
        held.push(...(await Promise.all(Array.from({ length: Math.min(32, n - i) }, () => buy(mint, 1024)))));
      }
      return held;
    },
    step: async (mint, i, r, held) => {
      held[i] = await swap(mint, held[i], r.swap);
      await r.check.time(() => mint.post("/v1/checkstate", { Ys: held[i].map(yOf) }));
    },
  };
  out.requests = {
    recs: () => ({
      buy: new Recorder("buy 1 voucher (incl. fake Lightning)"),
      create: new Recorder("POST /checkout/api/redeem-request"),
      pay: new Recorder("POST /checkout/api/redeem-request/{id}/pay"),
    }),
    step: async (mint, i, r) => {
      const t = performance.now();
      const proofs = await buy(mint, 1024);
      r.buy.add(performance.now() - t);
      const created = await r.create.time(() =>
        mint.post("/checkout/api/redeem-request", {
          pool_url: `stratum+tcp://127.0.0.1:${poolPort}`,
          worker_name: `req.w${i}.${Math.random().toString(16).slice(2, 8)}`,
          amount_tih: 1024,
        })
      );
      const id = created.id ?? created.request_id;
      await r.pay.time(() =>
        mint.post(`/checkout/api/redeem-request/${id}/pay`, { id, mint: mintUrl, unit: "tih", proofs })
      );
    },
  };
  return out;
}
