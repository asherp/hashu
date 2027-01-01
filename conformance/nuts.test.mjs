// Cashu NUT conformance checks for a running mine (MINT_URL).
//
// The mine's own info (NUT-06) decides what is checked: a NUT or a
// payment method it does not declare is skipped, with the reason, not
// failed. A mine may leave optional parts out (Hashu declares no bolt11
// melt, since it never pays out sats), and wallets read the same info to
// decide what to offer. Where the spec says a mine must refuse something
// it doesn't declare, that refusal is checked.
//
// Spec: https://github.com/cashubtc/nuts
import assert from "node:assert/strict";
import { before, describe, test } from "node:test";
import {
  Amount,
  OutputData,
  blindMessage,
  createHTLCHash,
  createHTLCsecret,
  deriveKeysetId,
  getPubKeyFromPrivKey,
  hashToCurve,
  hasValidDleq,
  signMintQuote,
  signP2PKProofs,
} from "@cashu/cashu-ts";
import { bytesToHex, randomBytes } from "@noble/hashes/utils.js";
import {
  MINT_URL,
  activeKeyset,
  bare,
  declares,
  get,
  info,
  isPoint,
  methodSetting,
  mintProofs,
  post,
  refusal,
  swap,
  waitPaid,
} from "./lib.mjs";

let inf;
/** The unit checked: the first one the mine sells over bolt11. */
let unit;
/** Smallest amount the mine issues for `unit` over bolt11. */
let minAmount;

before(async () => {
  inf = await info();
  const bolt11 = (inf.nuts?.["4"]?.methods ?? []).find((m) => m.method === "bolt11");
  unit = process.env.MINT_UNIT ?? bolt11?.unit ?? "sat";
  minAmount = Math.max(1, Number(methodSetting(inf, 4, "bolt11", unit)?.min_amount ?? 1));
  console.log(`# ${MINT_URL}: ${inf.name ?? "(no name)"}, unit ${unit}, min ${minAmount}`);
  console.log(`# declared NUTs: ${Object.keys(inf.nuts ?? {}).join(", ")}`);
});

const skipUnless = (t, nut, why = `the mine does not declare NUT-${nut}`) => {
  if (!declares(inf, nut)) {
    t.skip(why);
    return true;
  }
  return false;
};

/** A NUT-00 error body: {detail, code}. */
function assertErrorBody(err) {
  assert.equal(typeof err.body, "object", `error body is JSON: ${err.message}`);
  assert.equal(typeof err.body.detail, "string", "error has a detail");
  assert.equal(Number.isInteger(err.body.code), true, "error has an integer code");
  assert.ok(err.status >= 400 && err.status < 500, `client error status, got ${err.status}`);
}

describe("NUT-06 mint info", () => {
  test("has a pubkey, a nuts map and known fields of the right type", () => {
    assert.ok(isPoint(inf.pubkey), "pubkey is a compressed secp256k1 point");
    assert.equal(typeof inf.nuts, "object");
    for (const k of Object.keys(inf.nuts)) assert.match(k, /^\d+$/, `nut key ${k}`);
    for (const f of ["name", "description", "description_long", "motd", "icon_url", "tos_url"]) {
      if (inf[f] !== undefined && inf[f] !== null) assert.equal(typeof inf[f], "string", f);
    }
    if (inf.contact) assert.ok(Array.isArray(inf.contact), "contact is a list");
    if (inf.time !== undefined) assert.ok(Number.isInteger(inf.time), "time is an integer");
  });

  test("every NUT-04/05 method names a method and a unit the mine has keys for", async () => {
    const { keysets } = await get("/v1/keys");
    const units = new Set(keysets.map((k) => k.unit));
    for (const nut of ["4", "5"]) {
      for (const m of inf.nuts?.[nut]?.methods ?? []) {
        assert.equal(typeof m.method, "string");
        assert.equal(typeof m.unit, "string");
        assert.ok(units.has(m.unit), `NUT-${nut} ${m.method} unit ${m.unit} has an active keyset`);
        if (m.min_amount != null && m.max_amount != null) {
          assert.ok(m.min_amount <= m.max_amount, `NUT-${nut} ${m.method} min <= max`);
        }
      }
    }
  });
});

describe("NUT-00 errors", () => {
  test("a refused request answers {detail, code}", async () => {
    const err = await refusal(get(`/v1/mint/quote/bolt11/${crypto.randomUUID()}`));
    assertErrorBody(err);
  });

  // Known deviation, in cdk's HTTP layer: requests that fail to parse
  // (a malformed quote id, a body of the wrong shape) get a plain-text
  // 400/422 instead of a NUT-00 body. Reported here, not failed.
  test("a malformed request answers {detail, code}", { todo: "cdk answers parse errors in plain text" }, async () => {
    assertErrorBody(await refusal(get("/v1/mint/quote/bolt11/not-a-quote")));
    assertErrorBody(await refusal(post("/v1/swap", { inputs: "nope" })));
  });
});

describe("NUT-01 active keys", () => {
  test("/v1/keys lists only active keysets, with a point per power-of-two amount", async () => {
    const { keysets } = await get("/v1/keys");
    const listed = (await get("/v1/keysets")).keysets;
    assert.ok(keysets.length > 0, "at least one active keyset");
    for (const ks of keysets) {
      const meta = listed.find((k) => k.id === ks.id);
      assert.ok(meta, `${ks.id} is in /v1/keysets`);
      assert.equal(meta.active, true, `${ks.id} is active`);
      assert.equal(typeof ks.unit, "string");
      const amounts = Object.keys(ks.keys);
      assert.ok(amounts.length > 0);
      for (const a of amounts) {
        const n = BigInt(a);
        assert.ok(n > 0n && (n & (n - 1n)) === 0n, `amount ${a} is a power of two`);
        assert.ok(isPoint(ks.keys[a]), `key for ${a} is a point`);
      }
    }
  });
});

describe("NUT-02 keysets", () => {
  test("every keyset's id is derived from its keys", async () => {
    const { keysets } = await get("/v1/keysets");
    assert.ok(keysets.length > 0);
    for (const meta of keysets) {
      assert.match(meta.id, /^(00[0-9a-f]{14}|01[0-9a-f]{64})$/, `id ${meta.id} is v1 or v2`);
      assert.equal(typeof meta.active, "boolean");
      const fee = meta.input_fee_ppk ?? 0;
      assert.ok(Number.isInteger(fee) && fee >= 0, "input_fee_ppk is a non-negative integer");
      const { keysets: [ks] } = await get(`/v1/keys/${meta.id}`);
      assert.equal(ks.id, meta.id);
      assert.equal(ks.unit, meta.unit);
      const options = meta.id.startsWith("01")
        ? { versionByte: 1, unit: meta.unit, input_fee_ppk: fee, expiry: meta.final_expiry ?? undefined }
        : { versionByte: 0 };
      assert.equal(deriveKeysetId(ks.keys, options), meta.id, `${meta.id} re-derives`);
    }
  });
});

describe("NUT-04 mint over bolt11", () => {
  test("a quote has the NUT-23 fields and starts unpaid", async (t) => {
    if (!methodSetting(inf, 4, "bolt11", unit)) return t.skip(`no bolt11 mint for ${unit}`);
    const q = await post("/v1/mint/quote/bolt11", { amount: minAmount, unit });
    assert.equal(typeof q.quote, "string");
    assert.match(q.request, /^ln(bc|tb|tbs|bcrt)/i, "request is a bolt11 invoice");
    assert.equal(q.state, "UNPAID");
    assert.equal(Number(q.amount), minAmount);
    assert.equal(q.unit, unit);
  });

  test("refuses amounts outside the declared limits", async (t) => {
    const m = methodSetting(inf, 4, "bolt11", unit);
    if (!m) return t.skip(`no bolt11 mint for ${unit}`);
    if (m.min_amount > 1) {
      assertErrorBody(await refusal(post("/v1/mint/quote/bolt11", { amount: m.min_amount - 1, unit })));
    }
    if (m.max_amount != null) {
      assertErrorBody(await refusal(post("/v1/mint/quote/bolt11", { amount: m.max_amount + 1, unit })));
    }
  });

  test("refuses a unit it doesn't declare", async () => {
    assertErrorBody(await refusal(post("/v1/mint/quote/bolt11", { amount: minAmount, unit: "nosuchunit" })));
  });

  test("issues once a quote is paid, and only once", async (t) => {
    if (!methodSetting(inf, 4, "bolt11", unit)) return t.skip(`no bolt11 mint for ${unit}`);
    const ks = await activeKeyset(unit);
    const q = await post("/v1/mint/quote/bolt11", { amount: minAmount, unit });
    await waitPaid(q.quote);
    const outputs = OutputData.createRandomData(minAmount, ks);
    const res = await post("/v1/mint/bolt11", {
      quote: q.quote,
      outputs: outputs.map((o) => o.blindedMessage),
    });
    assert.equal(res.signatures.length, outputs.length);
    const total = res.signatures.reduce((n, s) => n + Number(s.amount), 0);
    assert.equal(total, minAmount);
    assert.equal((await get(`/v1/mint/quote/bolt11/${q.quote}`)).state, "ISSUED");
    const again = OutputData.createRandomData(minAmount, ks);
    assertErrorBody(
      await refusal(post("/v1/mint/bolt11", { quote: q.quote, outputs: again.map((o) => o.blindedMessage) }))
    );
  });

  test("refuses outputs worth more than the quote", async (t) => {
    if (!methodSetting(inf, 4, "bolt11", unit)) return t.skip(`no bolt11 mint for ${unit}`);
    const ks = await activeKeyset(unit);
    const q = await post("/v1/mint/quote/bolt11", { amount: minAmount, unit });
    await waitPaid(q.quote);
    const outputs = OutputData.createRandomData(minAmount * 2, ks);
    assertErrorBody(
      await refusal(post("/v1/mint/bolt11", { quote: q.quote, outputs: outputs.map((o) => o.blindedMessage) }))
    );
  });

  test("accepts a description when it declares description support", async (t) => {
    const m = methodSetting(inf, 4, "bolt11", unit);
    if (!m?.description) return t.skip("the mine does not declare bolt11 descriptions");
    const q = await post("/v1/mint/quote/bolt11", { amount: minAmount, unit, description: "conformance" });
    assert.equal(q.state, "UNPAID");
  });
});

describe("NUT-05 melt", () => {
  test("bolt11 melt: refused cleanly when not declared for the unit", async (t) => {
    if (methodSetting(inf, 5, "bolt11", unit)) {
      return t.skip("bolt11 melt is declared; paying invoices needs a funded Lightning peer");
    }
    // No method declared means wallets won't offer it; a wallet that asks
    // anyway must get a NUT-00 error, not a quote or a server error.
    const { proofs } = await mintProofs(minAmount, unit);
    const invoice = (await post("/v1/mint/quote/bolt11", { amount: minAmount, unit })).request;
    const err = await refusal(post("/v1/melt/quote/bolt11", { request: invoice, unit }));
    assertErrorBody(err);
    // The proofs stay spendable: nothing was reserved.
    const states = await post("/v1/checkstate", { Ys: proofs.map(yOf) });
    for (const s of states.states) assert.equal(s.state, "UNSPENT");
  });

  test("each declared melt method has a quote endpoint", async (t) => {
    const methods = inf.nuts?.["5"]?.methods ?? [];
    if (methods.length === 0) return t.skip("no melt methods declared");
    for (const m of methods) {
      // An empty request is wrong for every method: the endpoint must exist
      // and answer with a NUT-00 error (not 404/405, not 5xx).
      const err = await refusal(post(`/v1/melt/quote/${m.method}`, { unit: m.unit }));
      assert.notEqual(err.status, 404, `${m.method}: quote endpoint exists`);
      assert.notEqual(err.status, 405, `${m.method}: quote endpoint takes POST`);
      assert.ok(err.status < 500, `${m.method}: client error, got ${err.status}`);
    }
  });
});

let swapped;
describe("NUT-03 swap", () => {
  test("swaps proofs for new ones of the same total", async () => {
    const { proofs, keyset } = await mintProofs(minAmount, unit);
    swapped = { inputs: proofs, ...(await swap(proofs.map(bare), keyset)), keyset };
    const total = swapped.signatures.reduce((n, s) => n + Number(s.amount), 0);
    assert.equal(total, minAmount);
  });

  test("refuses spent inputs", async () => {
    assert.ok(swapped, "needs the swap above");
    const err = await refusal(swap(swapped.inputs.map(bare), swapped.keyset));
    assertErrorBody(err);
  });

  test("refuses outputs worth more than the inputs", async () => {
    const { proofs, keyset } = await mintProofs(minAmount, unit);
    const outputs = OutputData.createRandomData(minAmount * 2, keyset);
    assertErrorBody(await refusal(swap(proofs.map(bare), keyset, outputs)));
  });

  test("refuses a forged proof", async () => {
    const { proofs, keyset } = await mintProofs(minAmount, unit);
    const forged = proofs.map(bare);
    forged[0] = { ...forged[0], secret: bytesToHex(randomBytes(32)) };
    assertErrorBody(await refusal(swap(forged, keyset)));
  });

  test("refuses the same input twice in one request", async () => {
    const { proofs, keyset } = await mintProofs(minAmount, unit);
    const p = bare(proofs[0]);
    const outputs = OutputData.createRandomData(Number(p.amount) * 2, keyset);
    assertErrorBody(await refusal(swap([p, p], keyset, outputs)));
  });
});

/** Y = hash_to_curve(secret), the NUT-07 id of a proof. */
const yOf = (p) => hashToCurve(new TextEncoder().encode(p.secret)).toHex(true);

describe("NUT-07 token state", () => {
  test("reports unspent, then spent after a swap", async (t) => {
    if (skipUnless(t, 7)) return;
    const { proofs, keyset } = await mintProofs(minAmount, unit);
    const Ys = proofs.map(yOf);
    let res = await post("/v1/checkstate", { Ys });
    assert.deepEqual(res.states.map((s) => s.Y), Ys);
    for (const s of res.states) assert.equal(s.state, "UNSPENT");
    await swap(proofs.map(bare), keyset);
    res = await post("/v1/checkstate", { Ys });
    for (const s of res.states) assert.equal(s.state, "SPENT");
  });
});

describe("NUT-08 fee return", () => {
  test("blank outputs on melt", (t) => {
    if (skipUnless(t, 8)) return;
    if (!methodSetting(inf, 5, "bolt11", unit)) {
      return t.skip("needs a bolt11 melt; the mine's own melt methods are tested in its Rust tests");
    }
    t.skip("paying invoices needs a funded Lightning peer");
  });
});

describe("NUT-09 restore", () => {
  test("returns the signatures for outputs it signed", async (t) => {
    if (skipUnless(t, 9)) return;
    const { proofs, keyset } = await mintProofs(minAmount, unit);
    const done = await swap(proofs.map(bare), keyset);
    const res = await post("/v1/restore", { outputs: done.outputs.map((o) => o.blindedMessage) });
    const got = new Map(res.outputs.map((o, i) => [o.B_, res.signatures[i].C_]));
    for (let i = 0; i < done.outputs.length; i++) {
      assert.equal(got.get(done.outputs[i].blindedMessage.B_), done.signatures[i].C_);
    }
  });
});

describe("NUT-10/11 P2PK", () => {
  test("a P2PK-locked proof needs the key's signature", async (t) => {
    if (skipUnless(t, 11)) return;
    const priv = bytesToHex(randomBytes(32));
    const pub = bytesToHex(getPubKeyFromPrivKey(Buffer.from(priv, "hex")));
    const { proofs, keyset } = await mintProofs(minAmount, unit);
    const locked = OutputData.createP2PKData({ pubkey: pub }, minAmount, keyset);
    const lockedProofs = (await swap(proofs.map(bare), keyset, locked)).proofs;
    assertErrorBody(await refusal(swap(lockedProofs.map(bare), keyset)));
    const signed = signP2PKProofs(lockedProofs, priv);
    const res = await swap(signed.map(bare), keyset);
    assert.equal(res.signatures.length > 0, true);
  });
});

describe("NUT-12 DLEQ", () => {
  test("mint and swap signatures carry valid DLEQ proofs", async (t) => {
    if (skipUnless(t, 12)) return;
    const { proofs, keyset } = await mintProofs(minAmount, unit);
    for (const p of proofs) assert.ok(hasValidDleq(p, keyset, { require: true }), "mint DLEQ");
    const done = await swap(proofs.map(bare), keyset);
    for (const p of done.proofs) assert.ok(hasValidDleq(p, keyset, { require: true }), "swap DLEQ");
  });
});

describe("NUT-14 HTLC", () => {
  test("an HTLC-locked proof needs the preimage", async (t) => {
    if (skipUnless(t, 14)) return;
    const { hash, preimage } = createHTLCHash();
    const { proofs, keyset } = await mintProofs(minAmount, unit);
    // One output of the whole amount when it is a denomination, else the
    // standard split, each locked to the same hash.
    const amounts = splitPow2(minAmount);
    const outputs = amounts.map((a) => {
      const secret = new TextEncoder().encode(createHTLCsecret(hash));
      const { B_, r } = blindMessage(secret);
      return new OutputData({ amount: Amount.from(a), id: keyset.id, B_: B_.toHex(true) }, r, secret);
    });
    const locked = (await swap(proofs.map(bare), keyset, outputs)).proofs;
    assertErrorBody(await refusal(swap(locked.map(bare), keyset)));
    const withPreimage = locked.map((p) => ({ ...bare(p), witness: JSON.stringify({ preimage, signatures: [] }) }));
    const res = await swap(withPreimage, keyset);
    assert.ok(res.signatures.length > 0);
  });

  // A locked trade: the seller locks to the buyer's key and an invoice's
  // payment hash, with the seller's own key as the refund after a lock time.
  const keypair = () => {
    const priv = bytesToHex(randomBytes(32));
    return { priv, pub: bytesToHex(getPubKeyFromPrivKey(Buffer.from(priv, "hex"))) };
  };
  /** Proofs of `minAmount` locked to `hash`, the buyer's key and a refund
   * to the seller's key once `locktime` (unix seconds) has passed. */
  async function lockTrade(hash, buyer, seller, locktime) {
    const { proofs, keyset } = await mintProofs(minAmount, unit);
    const tags = [
      ["pubkeys", buyer.pub],
      ["locktime", String(locktime)],
      ["refund", seller.pub],
    ];
    const outputs = splitPow2(minAmount).map((a) => {
      const secret = new TextEncoder().encode(createHTLCsecret(hash, tags));
      const { B_, r } = blindMessage(secret);
      return new OutputData({ amount: Amount.from(a), id: keyset.id, B_: B_.toHex(true) }, r, secret);
    });
    return { keyset, locked: (await swap(proofs.map(bare), keyset, outputs)).proofs };
  }
  /** A signature by `priv` on each proof's secret, with `preimage` if given. */
  const witness = (proofs, priv, preimage) =>
    proofs.map((p) => {
      const signed = signP2PKProofs([{ ...bare(p), witness: undefined }], priv, undefined)[0];
      const w = typeof signed.witness === "string" ? JSON.parse(signed.witness) : signed.witness;
      const signatures = w?.signatures ?? [];
      return { ...bare(p), witness: JSON.stringify(preimage ? { preimage, signatures } : { signatures }) };
    });
  const now = () => Math.floor(Date.now() / 1000);

  test("a locked trade: the buyer claims with the preimage and their key", async (t) => {
    if (skipUnless(t, 14)) return;
    const { hash, preimage } = createHTLCHash();
    const buyer = keypair();
    const seller = keypair();
    const { keyset, locked } = await lockTrade(hash, buyer, seller, now() + 3600);
    // The preimage alone, the buyer's key alone, or a wrong preimage: refused.
    const noSig = locked.map((p) => ({ ...bare(p), witness: JSON.stringify({ preimage, signatures: [] }) }));
    assertErrorBody(await refusal(swap(noSig, keyset)));
    assertErrorBody(await refusal(swap(witness(locked, buyer.priv), keyset)));
    const wrong = createHTLCHash().preimage;
    assertErrorBody(await refusal(swap(witness(locked, buyer.priv, wrong), keyset)));
    // The seller can't take it back before the lock time.
    assertErrorBody(await refusal(swap(witness(locked, seller.priv), keyset)));
    const res = await swap(witness(locked, buyer.priv, preimage), keyset);
    assert.equal(res.signatures.reduce((n, s) => n + Number(s.amount), 0), minAmount);
  });

  test("a locked trade: the seller takes it back after the lock time", async (t) => {
    if (skipUnless(t, 14)) return;
    const { hash } = createHTLCHash();
    const buyer = keypair();
    const seller = keypair();
    const { keyset, locked } = await lockTrade(hash, buyer, seller, now() - 60);
    // Someone else's key is still refused.
    assertErrorBody(await refusal(swap(witness(locked, keypair().priv), keyset)));
    const res = await swap(witness(locked, seller.priv), keyset);
    assert.equal(res.signatures.reduce((n, s) => n + Number(s.amount), 0), minAmount);
  });

  test("a locked trade: after the lock time the buyer can still claim, and only one side wins", async (t) => {
    if (skipUnless(t, 14)) return;
    const { hash, preimage } = createHTLCHash();
    const buyer = keypair();
    const seller = keypair();
    const { keyset, locked } = await lockTrade(hash, buyer, seller, now() - 60);
    const results = await Promise.allSettled([
      swap(witness(locked, buyer.priv, preimage), keyset),
      swap(witness(locked, seller.priv), keyset),
    ]);
    const won = results.filter((r) => r.status === "fulfilled");
    assert.equal(won.length, 1, `exactly one of claim and refund is signed: ${results.map((r) => r.status)}`);
    const lost = results.find((r) => r.status === "rejected").reason;
    assertErrorBody(lost);
    const res = await post("/v1/checkstate", { Ys: locked.map(yOf) });
    for (const s of res.states) assert.equal(s.state, "SPENT");
  });
});

describe("NUT-17 WebSockets", () => {
  test("subscriptions", (t) => {
    if (skipUnless(t, 17, "the mine declares no WebSocket subscriptions")) return;
    t.todo("WebSocket checks are not written yet");
  });
});

describe("NUT-20 signed mint quotes", () => {
  test("a quote locked to a key needs its signature to mint", async (t) => {
    if (skipUnless(t, 20)) return;
    if (!methodSetting(inf, 4, "bolt11", unit)) return t.skip(`no bolt11 mint for ${unit}`);
    const priv = bytesToHex(randomBytes(32));
    const pub = bytesToHex(getPubKeyFromPrivKey(Buffer.from(priv, "hex")));
    const ks = await activeKeyset(unit);
    const q = await post("/v1/mint/quote/bolt11", { amount: minAmount, unit, pubkey: pub });
    assert.equal(q.pubkey, pub);
    await waitPaid(q.quote);
    const outputs = OutputData.createRandomData(minAmount, ks).map((o) => o.blindedMessage);
    assertErrorBody(await refusal(post("/v1/mint/bolt11", { quote: q.quote, outputs })));
    const signature = signMintQuote(priv, q.quote, outputs);
    const res = await post("/v1/mint/bolt11", { quote: q.quote, outputs, signature });
    assert.equal(res.signatures.length, outputs.length);
  });
});

function splitPow2(n) {
  const out = [];
  for (let b = 1; n > 0; b *= 2, n = Math.floor(n / 2)) if (n % 2) out.push(b);
  return out;
}
