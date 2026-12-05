// Small HTTP client for the mine, with cashu-ts only for blinding and
// unblinding. Requests are built by hand, as in conformance/, so the
// harness times exactly the mine's endpoints.
import { createHash, randomBytes } from "node:crypto";
import { OutputData, hashToCurve } from "@cashu/cashu-ts";

export class MintError extends Error {
  constructor(status, body) {
    super(`HTTP ${status}: ${typeof body === "string" ? body.slice(0, 200) : JSON.stringify(body)}`);
    this.status = status;
    this.body = body;
  }
}

/** JSON with cashu-ts Amount objects written as plain integers. */
export function wire(value) {
  return JSON.stringify(value, function (k, v) {
    const raw = this[k];
    return raw && typeof raw === "object" && typeof raw.toNumber === "function" ? raw.toNumber() : v;
  });
}

export class Mint {
  constructor(url) {
    this.url = url.replace(/\/$/, "");
    this.keysets = new Map();
  }

  async call(method, path, body, headers = {}) {
    const res = await fetch(this.url + path, {
      method,
      headers: body === undefined ? headers : { "content-type": "application/json", ...headers },
      body: body === undefined ? undefined : typeof body === "string" ? body : wire(body),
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

  get(path) {
    return this.call("GET", path);
  }

  post(path, body, headers) {
    return this.call("POST", path, body, headers);
  }

  /** Active keyset of `unit` with its keys, fetched once. */
  async keyset(unit = "tih") {
    if (!this.keysets.has(unit)) {
      const { keysets } = await this.get("/v1/keys");
      const ks = keysets.find((k) => k.unit === unit);
      if (!ks) throw new Error(`no active keyset for unit ${unit}`);
      this.keysets.set(unit, ks);
    }
    return this.keysets.get(unit);
  }
}

/** Fresh blank outputs worth `amount` on `keyset`. */
export const outputsFor = (amount, keyset) => OutputData.createRandomData(amount, keyset);

/** Proofs from signatures on `outputs`. */
export const proofsFrom = (signatures, outputs, keyset) =>
  signatures.map((s, i) => {
    const p = outputs[i].toProof(s, keyset);
    return { id: p.id, amount: Number(p.amount), secret: p.secret, C: p.C };
  });

/** Y = hash_to_curve(secret) of a proof, for NUT-07 checkstate. */
export const yOf = (p) => hashToCurve(new TextEncoder().encode(p.secret)).toHex(true);

/** Hashu's redemption id for a hashrate melt request string (hex of the
 * first 16 bytes of its SHA-256, as `hashu_mint::melt::redemption_id_for`). */
export function redemptionIdFor(request) {
  return createHash("sha256").update(request).digest().subarray(0, 16).toString("hex");
}

/** Hashrate melt request for `amount_tih` to `pool_url` under `worker`. */
export function hashrateRequest(pool_url, worker_name, amount_tih) {
  return JSON.stringify({ pool_url, worker_name, amount_tih, nonce: randomBytes(8).toString("hex") });
}

export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
