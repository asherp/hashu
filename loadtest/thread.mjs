// One load thread: prepares, waits for "go", runs its share of a stage's
// clients in a closed loop, and sends back its recorders.
import { parentPort, workerData } from "node:worker_threads";
import { closedLoop } from "./stats.mjs";
import { Mint } from "./mint.mjs";
import { flows } from "./flows.mjs";

const { flow, concurrency, durationMs, mintUrl, poolPort } = workerData;
const mint = new Mint(mintUrl);
const f = flows({ poolPort, mintUrl })[flow];
const recs = f.recs();
const state = f.prepare ? await f.prepare(mint, concurrency) : undefined;
parentPort.postMessage({ ready: true });
parentPort.once("message", async () => {
  const { wallMs } = await closedLoop(concurrency, durationMs, (i) => f.step(mint, i, recs, state));
  parentPort.postMessage({ done: true, wallMs, recs: Object.fromEntries(Object.entries(recs).map(([k, r]) => [k, r.toJSON()])) });
});
