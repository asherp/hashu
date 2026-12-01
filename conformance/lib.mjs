// Small client for the conformance checks: plain HTTP to the mine, with
// cashu-ts only for the cryptography (blinding, unblinding, DLEQ, keyset
// ids, P2PK signatures). Requests are built here, not by a wallet, so a
// check sees exactly what the mine answers.
import { OutputData } from "@cashu/cashu-ts";

export const MINT_URL = (process.env.MINT_URL ?? "http://127.0.0.1:8088").replace(/\/$/, "");

/** JSON with cashu-ts Amount objects written as plain integers. */
export function wire(value) {
  // The replacer reads the raw value (this[k]): Amount.toJSON has already
  // turned `v` into a string.
  return JSON.stringify(value, function (k, v) {
    const raw = this[k];
    return raw && typeof raw === "object" && typeof raw.toNumber === "function" ? raw.toNumber() : v;
  });
}

export class MintError extends Error {
  constructor(status, body) {
    super(`HTTP ${status}: ${typeof body === "string" ? body : JSON.stringify(body)}`);
    this.status = status;
    this.body = body;
  }
}

/** Call the mine. Resolves to the JSON body; rejects with MintError on a
 * non-2xx answer (body kept, parsed when it is JSON). */
export async function call(method, path, body) {
  const res = await fetch(MINT_URL + path, {
    method,
    headers: body === undefined ? {} : { "content-type": "application/json" },
    body: body === undefined ? undefined : wire(body),
  });
  const text = await res.text();
  let parsed = text;
  try {
    parsed = JSON.parse(text);
  } catch {
    /* not JSON */
  }
  if (!res.ok) throw new MintError(res.status, parsed);
  return parsed;
}

export const get = (path) => call("GET", path);
export const post = (path, body) => call("POST", path, body);

/** The error a call fails with (throws if it succeeds). */
export async function refusal(promise) {
  try {
    await promise;
  } catch (e) {
    if (e instanceof MintError) return e;
    throw e;
  }
  throw new Error("expected the mine to refuse this request, but it succeeded");
}

let infoCache;
export async function info() {
  infoCache ??= await get("/v1/info");
  return infoCache;
}

/** Whether the mine declares `nut` (NUT-06): present and not disabled, and
 * for NUT-04/05 with at least one method. */
export function declares(inf, nut) {
  const entry = inf.nuts?.[String(nut)];
  if (!entry) return false;
  if (entry.disabled === true) return false;
  if (nut === 4 || nut === 5) return (entry.methods ?? []).length > 0;
  if ("supported" in entry) {
    return Array.isArray(entry.supported) ? entry.supported.length > 0 : entry.supported === true;
  }
  return true;
}

/** The NUT-04/05 method entry for (method, unit), if declared. */
export function methodSetting(inf, nut, method, unit) {
  return (inf.nuts?.[String(nut)]?.methods ?? []).find(
    (m) => m.method === method && m.unit === unit
  );
}

/** Active keyset of `unit`, with its keys (NUT-01). */
export async function activeKeyset(unit) {
  const { keysets } = await get("/v1/keys");
  const ks = keysets.find((k) => k.unit === unit);
  if (!ks) throw new Error(`no active keyset for unit ${unit}`);
  return ks;
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

/** Pay-and-wait for a bolt11 mint quote (the test mine's Lightning pays
 * its own invoices). */
export async function waitPaid(quote, timeoutMs = 20_000) {
  const end = Date.now() + timeoutMs;
  for (;;) {
    const q = await get(`/v1/mint/quote/bolt11/${quote}`);
    if (q.state === "PAID") return q;
    if (Date.now() > end) throw new Error(`quote ${quote} still ${q.state}`);
    await sleep(250);
  }
}

/** Fresh proofs of `amount` in `unit` over NUT-04 bolt11. */
export async function mintProofs(amount, unit) {
  const ks = await activeKeyset(unit);
  const q = await post("/v1/mint/quote/bolt11", { amount, unit });
  await waitPaid(q.quote);
  const outputs = OutputData.createRandomData(amount, ks);
  const res = await post("/v1/mint/bolt11", {
    quote: q.quote,
    outputs: outputs.map((o) => o.blindedMessage),
  });
  return {
    keyset: ks,
    signatures: res.signatures,
    proofs: res.signatures.map((s, i) => outputs[i].toProof(s, ks)),
  };
}

/** Swap `proofs` for fresh outputs of the same total (NUT-03). */
export async function swap(proofs, keyset, outputs) {
  const total = proofs.reduce((n, p) => n + Number(p.amount), 0);
  outputs ??= OutputData.createRandomData(total, keyset);
  const res = await post("/v1/swap", {
    inputs: proofs,
    outputs: outputs.map((o) => o.blindedMessage),
  });
  return {
    outputs,
    signatures: res.signatures,
    proofs: res.signatures.map((s, i) => outputs[i].toProof(s, keyset)),
  };
}

/** Proof fields as the mine takes them (no DLEQ, no witness unless set). */
export const bare = (p) => ({
  id: p.id,
  amount: Number(p.amount),
  secret: p.secret,
  C: p.C,
  // NUT-10: the witness travels as a JSON string.
  ...(p.witness
    ? { witness: typeof p.witness === "string" ? p.witness : JSON.stringify(p.witness) }
    : {}),
});

export const isPoint = (hex) => typeof hex === "string" && /^0[23][0-9a-f]{64}$/.test(hex);
