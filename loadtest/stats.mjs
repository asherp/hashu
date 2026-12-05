// Measurement helpers for the load harness: latency samples, percentiles
// and stage runners. Every number the harness reports comes from here and
// is measured, never estimated.

/** Latency recorder for one operation. */
export class Recorder {
  constructor(name) {
    this.name = name;
    this.samples = [];
    this.errors = 0;
    this.errorKinds = new Map();
    this.started = null;
    this.ended = null;
  }

  /** Time `fn`, keeping its latency on success and counting its error on failure. */
  async time(fn) {
    const t0 = performance.now();
    this.started ??= t0;
    try {
      const out = await fn();
      this.samples.push(performance.now() - t0);
      return out;
    } catch (e) {
      this.fail(e);
      throw e;
    } finally {
      this.ended = performance.now();
    }
  }

  /** Keep a latency measured elsewhere (ms). */
  add(ms) {
    this.samples.push(ms);
  }

  fail(e) {
    this.errors++;
    const kind = errorKind(e);
    this.errorKinds.set(kind, (this.errorKinds.get(kind) ?? 0) + 1);
  }

  /** Plain data, to send from a worker thread. */
  toJSON() {
    return { name: this.name, samples: this.samples, errors: this.errors, errorKinds: [...this.errorKinds] };
  }

  /** Add what another recorder of the same operation saw (its toJSON). */
  merge(other) {
    for (const s of other.samples) this.samples.push(s);
    this.errors += other.errors;
    for (const [k, n] of other.errorKinds) this.errorKinds.set(k, (this.errorKinds.get(k) ?? 0) + n);
    return this;
  }

  summary(wallMs) {
    return summarize(this.name, this.samples, this.errors, wallMs, this.errorKinds);
  }
}

/** Short label for an error, so many failures group into a few kinds. */
export function errorKind(e) {
  if (e && typeof e.status === "number") {
    const detail = e.body?.detail ?? e.body?.error ?? "";
    return `HTTP ${e.status}${detail ? ` ${String(detail).slice(0, 60)}` : ""}`;
  }
  if (e?.cause?.code) return e.cause.code;
  if (e?.code) return e.code;
  return String(e?.message ?? e).slice(0, 60);
}

/** The p-th percentile (0..100) of `sorted`, nearest-rank. */
export function percentile(sorted, p) {
  if (sorted.length === 0) return null;
  if (p <= 0) return sorted[0];
  const rank = Math.ceil((p / 100) * sorted.length);
  return sorted[Math.min(sorted.length, rank) - 1];
}

/** Count, throughput and latency percentiles of one operation. */
export function summarize(name, samples, errors, wallMs, errorKinds = new Map()) {
  const sorted = [...samples].sort((a, b) => a - b);
  const ok = sorted.length;
  const total = ok + errors;
  const round = (v) => (v === null ? null : Math.round(v * 10) / 10);
  return {
    name,
    ok,
    errors,
    error_rate: total === 0 ? 0 : errors / total,
    per_sec: wallMs > 0 ? round((ok * 1000) / wallMs) : null,
    p50_ms: round(percentile(sorted, 50)),
    p90_ms: round(percentile(sorted, 90)),
    p99_ms: round(percentile(sorted, 99)),
    max_ms: round(sorted.at(-1) ?? null),
    error_kinds: Object.fromEntries(errorKinds),
  };
}

/**
 * Run `worker(i, recorders)` in `concurrency` loops until `durationMs`
 * passes. Each loop starts its next iteration as soon as the last ends
 * (closed loop), so throughput is what the server sustains at that
 * concurrency. Errors are counted by the recorders, not thrown.
 */
export async function closedLoop(concurrency, durationMs, worker) {
  const end = performance.now() + durationMs;
  const t0 = performance.now();
  let iterations = 0;
  await Promise.all(
    Array.from({ length: concurrency }, async (_, i) => {
      while (performance.now() < end) {
        try {
          await worker(i);
        } catch {
          // counted by the recorder that saw it
        }
        iterations++;
      }
    })
  );
  return { wallMs: performance.now() - t0, iterations };
}

/** Split `c` clients over at most `threads` threads: [5, 5, 4] for 14 on 3. */
export function split(c, threads) {
  const n = Math.max(1, Math.min(threads, c));
  return Array.from({ length: n }, (_, i) => Math.floor(c / n) + (i < c % n ? 1 : 0));
}

/** Whether a stage counts as broken: too many errors or too slow. */
export function saturated(summary, { maxErrorRate = 0.01, maxP99Ms = 2000 } = {}) {
  if (summary.ok + summary.errors === 0) return false;
  if (summary.error_rate > maxErrorRate) return true;
  return summary.p99_ms !== null && summary.p99_ms > maxP99Ms;
}

/** Markdown table of summaries. */
export function table(rows, extra = []) {
  const cols = [...extra, "ok", "errors", "per_sec", "p50_ms", "p90_ms", "p99_ms", "max_ms"];
  const head = ["op", ...cols];
  const lines = [`| ${head.join(" | ")} |`, `|${head.map(() => "---").join("|")}|`];
  for (const r of rows) {
    lines.push(`| ${[r.name, ...cols.map((c) => fmt(r[c]))].join(" | ")} |`);
  }
  return lines.join("\n");
}

function fmt(v) {
  if (v === null || v === undefined) return "–";
  if (typeof v === "number" && !Number.isInteger(v)) return v.toFixed(1);
  return String(v);
}
