//! Measurement, not used by the mine: choosing redemption rentals by
//! replaying the router's rules ([`crate::eta`]) with candidate rigs added,
//! against the planner's 6-hour backlog rule (`hashu_mint::autorent::step`).
//!
//! Run: `cargo test -p hashu-proxy --release rent_search -- --ignored --nocapture`.
//!
//! Listings are a snapshot of MiningRigRentals' public sha256ab list taken
//! 2026-12-31 (`tests/fixtures/mrr-sha256ab-2026-12-31.json`: online,
//! available rigs with a BTC price). Orders are made up. Assumed, not
//! measured: how long a rental takes to start mining, how much of its
//! advertised hashrate it delivers, and how often a rented rig never shows.

use crate::eta::{finish_times_windowed, replay, SimOrder, SimRig};
use serde::Deserialize;
use std::time::Instant;

const TH: f64 = 1e12;
const PIH: f64 = (1u64 << 50) as f64;
const HOUR: f64 = 3600.0;

// The planner's defaults (hashu_mint::autorent::Settings, open PR #345).
const DAILY_SATS: f64 = 15_000.0;
const PER_RENTAL_SATS: f64 = 3_000.0;
const PRICE_CAP: f64 = 120.0;
const FEE: f64 = 1.03;
const MIN_CHARGE: f64 = 100.0;
const LANES: usize = 4;
const LANE_HOURS: f64 = 6.0;
const NEW_RIG_DELIVERY: f64 = 0.8;
const MAX_EXTRA_RIGS: usize = 10;
/// The planner counts a new rental as mining after this.
const PLAN_CONNECT: f64 = 15.0 * 60.0;
/// The mine's own rigs (Bitaxe, magicbg02), TH/s.
const OWN: [f64; 2] = [0.69, 6.33];

// Assumed truth for the outcome runs.
const DRAWS: usize = 60;
/// A rented rig that never mines.
const NO_SHOW: f64 = 0.05;
/// Seconds before a rental mines: uniform in this range.
const CONNECT: (f64, f64) = (3.0 * 60.0, 20.0 * 60.0);
/// Share of advertised a rig with no RPI delivers: uniform.
const NEW_RIG_TRUE: (f64, f64) = (0.4, 1.0);
/// A scored rig delivers RPI × this (uniform), at most 1.05 of advertised.
const SCORED_TRUE: (f64, f64) = (0.9, 1.05);

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
struct Listed {
    id: u64,
    ths: f64,
    sats_per_th_day: f64,
    min_hours: f64,
    max_hours: f64,
    rpi: Option<f64>,
}

impl Listed {
    fn delivery(&self) -> f64 {
        self.rpi
            .map(|r| (r / 100.0).clamp(0.5, 1.0))
            .unwrap_or(NEW_RIG_DELIVERY)
    }
    fn eff_price(&self) -> f64 {
        self.sats_per_th_day / self.delivery()
    }
    fn cost(&self, hours: f64) -> f64 {
        ((self.ths * self.sats_per_th_day * hours / 24.0).max(MIN_CHARGE) * FEE).ceil()
    }
    fn fits(&self, hours: f64) -> bool {
        self.min_hours <= hours + 1e-9 && hours <= self.max_hours + 1e-9
    }
}

fn listing() -> Vec<Listed> {
    let raw = include_str!("../tests/fixtures/mrr-sha256ab-2026-12-31.json");
    serde_json::from_str::<Vec<Listed>>(raw)
        .unwrap()
        .into_iter()
        .filter(|r| r.ths > 0.0 && r.sats_per_th_day > 0.0)
        .collect()
}

/// A rental the search may pick.
#[derive(Debug, Clone)]
struct Cand {
    rig: usize,
    hours: f64,
    cost: f64,
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
    fn range(&mut self, (a, b): (f64, f64)) -> f64 {
        a + (b - a) * self.next()
    }
}

/// The base: [`LANES`] rigs in doubling sizes bought with half the daily
/// budget, renewed every [`LANE_HOURS`] (as `autorent::size_base`, near
/// score included). Returns rig indexes and what the planner holds back
/// for the base's renewals in a rolling day.
fn base(l: &[Listed]) -> (Vec<usize>, f64) {
    let budget = DAILY_SATS * 0.5;
    let per_day = 24.0 / LANE_HOURS;
    let pick = |total: f64| -> Option<(Vec<usize>, f64)> {
        let first = total / (2f64.powi(LANES as i32) - 1.0);
        let mut used = Vec::new();
        let mut cost = 0.0;
        for i in 0..LANES {
            let size = first * 2f64.powi(i as i32);
            let (lo, hi) = (size / 2f64.sqrt(), size * 2f64.sqrt());
            let best = (0..l.len())
                .filter(|k| !used.contains(k))
                .filter(|k| l[*k].ths > lo && l[*k].ths <= hi && l[*k].fits(LANE_HOURS))
                .filter(|k| l[*k].sats_per_th_day <= PRICE_CAP)
                .filter(|k| l[*k].cost(LANE_HOURS) <= PER_RENTAL_SATS)
                .min_by(|a, b| {
                    let s = |k: usize| l[k].eff_price() * 2f64.powf((l[k].ths / size).log2().abs());
                    s(*a).total_cmp(&s(*b))
                })?;
            cost += l[best].cost(LANE_HOURS);
            used.push(best);
        }
        Some((used, cost))
    };
    let mut t = 2_000.0;
    while t >= 1.0 {
        if let Some((rigs, c)) = pick(t) {
            if c * per_day <= budget {
                // A lane renews 10 min early: 5 starts can land in a day.
                return (rigs, c * 5.0);
            }
        }
        t /= 1.02;
    }
    (Vec::new(), 0.0)
}

/// Rigs as the replay takes them: the mine's own, the base, then rentals.
struct World<'a> {
    l: &'a [Listed],
    base: Vec<usize>,
}

impl World<'_> {
    fn fixed(&self) -> Vec<(f64, f64)> {
        // (advertised TH/s, expected delivery)
        let mut v: Vec<(f64, f64)> = OWN.iter().map(|t| (*t, 1.0)).collect();
        v.extend(
            self.base
                .iter()
                .map(|k| (self.l[*k].ths, self.l[*k].delivery())),
        );
        v
    }

    fn live_ths(&self) -> f64 {
        self.fixed().iter().map(|(t, d)| t * d).sum()
    }

    /// Planned finish times: expected delivery, rentals mining after
    /// [`PLAN_CONNECT`] plus `lag`.
    fn plan(&self, orders: &[f64], picked: &[Cand], lag: f64) -> Vec<f64> {
        let mut rigs: Vec<(SimRig, f64, f64)> = self
            .fixed()
            .into_iter()
            .map(|(t, d)| {
                (
                    SimRig {
                        on: None,
                        rate: t * d * TH,
                    },
                    0.0,
                    f64::INFINITY,
                )
            })
            .collect();
        for c in picked {
            let r = &self.l[c.rig];
            let from = lag + PLAN_CONNECT;
            rigs.push((
                SimRig {
                    on: None,
                    rate: r.ths * r.delivery() * TH,
                },
                from,
                from + c.hours * HOUR,
            ));
        }
        run(orders, rigs).0
    }
}

/// Finish seconds per order (∞ past the horizon) and hashes each rig put on
/// orders.
fn run(orders: &[f64], rigs: Vec<(SimRig, f64, f64)>) -> (Vec<f64>, Vec<f64>) {
    let o = orders
        .iter()
        .map(|p| SimOrder {
            size: p * PIH,
            remaining: p * PIH,
            rate_cap: None,
            waited: 0.0,
            routable: true,
        })
        .collect();
    let r = finish_times_windowed(o, rigs, 72.0 * HOUR, 20_000);
    (
        r.done
            .into_iter()
            .map(|d| d.unwrap_or(f64::INFINITY))
            .collect(),
        r.used,
    )
}

/// Late work: each order's size times hours past the target, over all
/// work. 0 = everything in time.
fn late(orders: &[f64], finish: &[f64], target: f64) -> f64 {
    let all: f64 = orders.iter().sum();
    orders
        .iter()
        .zip(finish)
        .map(|(p, f)| p * ((f - target).max(0.0) / HOUR).min(1e4))
        .sum::<f64>()
        / all
}

fn cost(c: &[Cand]) -> f64 {
    c.iter().fold(0.0, |a, c| a + c.cost)
}

/// Drop rentals, dearest first, whose removal leaves nothing late; then
/// swap each for the cheapest one from `pool` that still leaves nothing
/// late.
fn trim(w: &World, orders: &[f64], s: &mut Vec<Cand>, pool: &[Cand], target: f64, n: &mut usize) {
    let mut ok = |s: &[Cand]| {
        *n += 1;
        late(orders, &w.plan(orders, s, 0.0), target) == 0.0
    };
    s.sort_by(|a, b| b.cost.total_cmp(&a.cost));
    let mut i = 0;
    while i < s.len() {
        let c = s.remove(i);
        if !ok(s) {
            s.insert(i, c);
            i += 1;
        }
    }
    for i in 0..s.len() {
        let mut cheaper: Vec<&Cand> = pool
            .iter()
            .filter(|c| c.cost < s[i].cost && !s.iter().any(|x| x.rig == c.rig))
            .collect();
        cheaper.sort_by(|a, b| a.cost.total_cmp(&b.cost));
        for c in cheaper {
            let old = std::mem::replace(&mut s[i], c.clone());
            if ok(s) {
                break;
            }
            s[i] = old;
        }
    }
}

/// Rentals the search may pick: every listed rig not in the base, under
/// the price and per-rental caps, for its shortest length (at least 3 h)
/// and for the target; in each doubling size class and length only the
/// three cheapest per delivered TH/s.
fn candidates(w: &World, target_h: f64) -> Vec<Cand> {
    let mut all: Vec<(i32, u32, f64, Cand)> = Vec::new();
    for (k, r) in w.l.iter().enumerate() {
        if w.base.contains(&k) || r.sats_per_th_day > PRICE_CAP {
            continue;
        }
        let mut lens = vec![r.min_hours.max(3.0)];
        if target_h > r.min_hours {
            lens.push(target_h);
        }
        for h in lens {
            if !r.fits(h) || h > 24.0 {
                continue;
            }
            let c = r.cost(h);
            if c > PER_RENTAL_SATS {
                continue;
            }
            let class = r.ths.log2().ceil() as i32;
            all.push((
                class,
                (h * 10.0) as u32,
                r.eff_price(),
                Cand {
                    rig: k,
                    hours: h,
                    cost: c,
                },
            ));
        }
    }
    all.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)).then(a.2.total_cmp(&b.2)));
    let mut out = Vec::new();
    let mut last = (i32::MIN, 0u32, 0);
    for (class, h, _, c) in all {
        if (class, h) != (last.0, last.1) {
            last = (class, h, 0);
        }
        if last.2 < 3 {
            out.push(c);
            last.2 += 1;
        }
    }
    out
}

/// Today's rule (`autorent::step` backlog check): rent enough TH/s that
/// the waiting work would be done in `target` at the live rate plus the
/// rentals, split over up to 10 rigs by size class, each the cheapest per
/// delivered TH/s in its class, for `target`.
fn today(w: &World, orders: &[f64], target_h: f64, budget: f64) -> Vec<Cand> {
    let need = orders.iter().sum::<f64>() * PIH / (target_h * HOUR) / TH;
    split_gap(w, need - w.live_ths(), target_h, budget, &[])
}

/// [`today`]'s split of a `left` TH/s gap, skipping rigs in `taken`.
fn split_gap(w: &World, mut left: f64, target_h: f64, budget: f64, taken: &[usize]) -> Vec<Cand> {
    let mut out: Vec<Cand> = Vec::new();
    let biggest = w.l.iter().map(|r| r.ths).fold(0.0, f64::max);
    let pick = |lo: f64, hi: f64, out: &[Cand]| -> Result<Cand, &'static str> {
        let mut fit: Vec<usize> = (0..w.l.len())
            .filter(|k| !w.base.contains(k) && !taken.contains(k))
            .filter(|k| !out.iter().any(|c| c.rig == *k))
            .filter(|k| w.l[*k].ths > lo && w.l[*k].ths <= hi && w.l[*k].fits(target_h))
            .collect();
        if fit.is_empty() {
            return Err("none");
        }
        fit.sort_by(|a, b| w.l[*a].eff_price().total_cmp(&w.l[*b].eff_price()));
        let k = fit
            .into_iter()
            .filter(|k| w.l[*k].sats_per_th_day <= PRICE_CAP)
            .find(|k| w.l[*k].cost(target_h) <= PER_RENTAL_SATS)
            .ok_or("cap")?;
        let c = w.l[k].cost(target_h);
        if cost(out) + c > budget {
            return Err("budget");
        }
        Ok(Cand {
            rig: k,
            hours: target_h,
            cost: c,
        })
    };
    while left > 0.01 && out.len() < MAX_EXTRA_RIGS {
        let per = left / (MAX_EXTRA_RIGS - out.len()) as f64;
        let class = if per <= 1.0 {
            1.0
        } else {
            2f64.powi(per.log2().ceil() as i32)
        };
        let mut c = class;
        let mut got = Err("none");
        while c / 2.0 < biggest {
            got = pick(c / 2.0, c, &out);
            if !matches!(got, Err("none")) {
                break;
            }
            c *= 2.0;
        }
        if matches!(got, Err("none")) {
            got = pick(0.0, class, &out);
        }
        match got {
            Ok(cand) => {
                left -= w.l[cand.rig].ths * w.l[cand.rig].delivery();
                out.push(cand);
            }
            Err(_) => break,
        }
    }
    out
}

struct Search {
    picked: Vec<Cand>,
    replays: usize,
}

/// Greedy: add the rental that cuts late work most per sat until nothing
/// is late (or nothing helps within budget), then [`trim`].
fn greedy(w: &World, orders: &[f64], pool: &[Cand], target: f64, budget: f64) -> Search {
    let mut s: Vec<Cand> = Vec::new();
    let mut n = 0;
    let mut eval = |s: &[Cand]| {
        n += 1;
        late(orders, &w.plan(orders, s, 0.0), target)
    };
    let mut cur = eval(&s);
    while cur > 0.0 {
        let spent = cost(&s);
        let mut best: Option<(f64, usize, f64)> = None;
        for (i, c) in pool.iter().enumerate() {
            if s.iter().any(|x| x.rig == c.rig) || spent + c.cost > budget {
                continue;
            }
            s.push(c.clone());
            let l = eval(&s);
            s.pop();
            let gain = (cur - l) / c.cost;
            if gain > 0.0
                && best.is_none_or(|b| {
                    gain > b.0 || (l == 0.0 && b.2 > 0.0 && c.cost <= pool[b.1].cost)
                })
            {
                best = Some((gain, i, l));
            }
            // Something that ends lateness on its own, cheapest wins.
            if l == 0.0 && best.is_some_and(|b| b.2 == 0.0 && c.cost < pool[b.1].cost) {
                best = Some((gain, i, l));
            }
        }
        let Some((_, i, l)) = best else { break };
        s.push(pool[i].clone());
        cur = l;
    }
    if cur == 0.0 {
        trim(w, orders, &mut s, pool, target, &mut n);
    }
    Search {
        picked: s,
        replays: n,
    }
}

/// The simpler greedy: add rentals cheapest per delivered TH/s first until
/// nothing is late, then [`trim`].
fn by_price(w: &World, orders: &[f64], pool: &[Cand], target: f64, budget: f64) -> Search {
    let mut order: Vec<&Cand> = pool.iter().collect();
    order.sort_by(|a, b| {
        let p = |c: &Cand| c.cost / (w.l[c.rig].ths * w.l[c.rig].delivery() * c.hours);
        p(a).total_cmp(&p(b))
    });
    let mut s: Vec<Cand> = Vec::new();
    let mut n = 1;
    let mut cur = late(orders, &w.plan(orders, &s, 0.0), target);
    for c in order {
        if cur == 0.0 {
            break;
        }
        if s.iter().any(|x| x.rig == c.rig) || cost(&s) + c.cost > budget {
            continue;
        }
        s.push(c.clone());
        n += 1;
        cur = late(orders, &w.plan(orders, &s, 0.0), target);
    }
    if cur == 0.0 {
        trim(w, orders, &mut s, pool, target, &mut n);
    }
    Search {
        picked: s,
        replays: n,
    }
}

/// Every set from `pool` within budget (depth first, cheapest set kept):
/// the cheapest that leaves nothing late, or if none does, the least late.
fn every(w: &World, orders: &[f64], pool: &[Cand], target: f64, budget: f64) -> Search {
    let mut best: (f64, f64, Vec<Cand>) = (f64::INFINITY, f64::INFINITY, Vec::new());
    let mut n = 0;
    #[allow(clippy::too_many_arguments)]
    fn go(
        w: &World,
        orders: &[f64],
        pool: &[Cand],
        target: f64,
        budget: f64,
        from: usize,
        s: &mut Vec<Cand>,
        best: &mut (f64, f64, Vec<Cand>),
        n: &mut usize,
    ) {
        *n += 1;
        let l = late(orders, &w.plan(orders, s, 0.0), target);
        let c = cost(s);
        if (l, c) < (best.0, best.1) || (l == 0.0 && best.0 == 0.0 && c < best.1) {
            *best = (l, c, s.clone());
        }
        if l == 0.0 {
            return;
        }
        for i in from..pool.len() {
            let p = &pool[i];
            if c + p.cost > budget || s.iter().any(|x| x.rig == p.rig) {
                continue;
            }
            if best.0 == 0.0 && c + p.cost >= best.1 {
                continue;
            }
            s.push(p.clone());
            go(w, orders, pool, target, budget, i + 1, s, best, n);
            s.pop();
        }
    }
    go(
        w,
        orders,
        pool,
        target,
        budget,
        0,
        &mut Vec::new(),
        &mut best,
        &mut n,
    );
    Search {
        picked: best.2,
        replays: n,
    }
}

/// Outcome over `draws` draws of the assumed truth.
#[derive(Default)]
struct Outcome {
    cost: f64,
    rigs: usize,
    plan_late: f64,
    in_time: f64,
    all_in_time: f64,
    last_h: f64,
    unused: f64,
}

fn outcome(
    w: &World,
    orders: &[f64],
    picked: &[Cand],
    lag: f64,
    target: f64,
    seed: u64,
    draws: usize,
) -> Outcome {
    let mut rng = Rng(seed);
    let mut o = Outcome {
        cost: cost(picked),
        rigs: picked.len(),
        plan_late: late(orders, &w.plan(orders, picked, lag), target),
        ..Default::default()
    };
    let mut lasts = Vec::new();
    let truth = |r: &Listed, rng: &mut Rng| match r.rpi {
        Some(p) => ((p / 100.0) * rng.range(SCORED_TRUE)).min(1.05),
        None => rng.range(NEW_RIG_TRUE),
    };
    let (mut rented, mut used) = (0.0, 0.0);
    for _ in 0..draws {
        let mut rigs: Vec<(SimRig, f64, f64)> = OWN
            .iter()
            .map(|t| {
                (
                    SimRig {
                        on: None,
                        rate: t * TH,
                    },
                    0.0,
                    f64::INFINITY,
                )
            })
            .collect();
        for k in &w.base {
            let rate = w.l[*k].ths * truth(&w.l[*k], &mut rng) * TH;
            rigs.push((SimRig { on: None, rate }, 0.0, f64::INFINITY));
        }
        let first = rigs.len();
        let mut have = Vec::new();
        for c in picked {
            let r = &w.l[c.rig];
            let shows = rng.next() >= NO_SHOW;
            let rate = if shows {
                r.ths * truth(r, &mut rng) * TH
            } else {
                0.0
            };
            let from = lag + rng.range(CONNECT);
            rigs.push((SimRig { on: None, rate }, from, from + c.hours * HOUR));
            have.push(rate * c.hours * HOUR);
        }
        let (fin, u) = run(orders, rigs);
        let ok = fin.iter().filter(|f| **f <= target).count();
        o.in_time += ok as f64 / orders.len() as f64;
        o.all_in_time += (ok == orders.len()) as u8 as f64;
        lasts.push(fin.iter().cloned().fold(0.0, f64::max) / HOUR);
        rented += have.iter().sum::<f64>();
        used += u[first..].iter().sum::<f64>();
    }
    o.in_time /= draws as f64;
    o.all_in_time /= draws as f64;
    lasts.sort_by(f64::total_cmp);
    o.last_h = lasts[draws / 2];
    o.unused = if rented > 0.0 {
        (1.0 - used / rented).max(0.0)
    } else {
        0.0
    };
    o
}

/// One table row.
struct Row {
    scenario: String,
    target_h: f64,
    method: String,
    ms: f64,
    replays: usize,
    o: Outcome,
}

#[test]
#[ignore = "measurement: cargo test -p hashu-proxy --release rent_search -- --ignored --nocapture"]
fn rent_search() {
    let scenarios: Vec<(&str, Vec<f64>)> = vec![
        ("one 1,500 PiH", vec![1_500.0]),
        ("one 4,000 PiH", vec![4_000.0]),
        ("one 8,000 PiH", vec![8_000.0]),
        ("one 20,000 PiH", vec![20_000.0]),
        (
            "mixed 1-3,000 (5)",
            vec![3_000.0, 1_000.0, 100.0, 10.0, 1.0],
        ),
        ("five x 1,500", vec![1_500.0; 5]),
        (
            "big + small (6)",
            vec![6_000.0, 400.0, 200.0, 50.0, 20.0, 5.0],
        ),
    ];
    println!("| scenario | target | method | rigs | sats | search ms | replays | planned late | orders in time | all in time | last done h (median) | rented unused |");
    println!("|---|---|---|---|---|---|---|---|---|---|---|---|");
    for r in measure(&[3.0, 6.0, 12.0], &scenarios, DRAWS) {
        let o = &r.o;
        println!(
            "| {} | {} h | {} | {} | {:.0} | {:.1} | {} | {:.2} | {:.0}% | {:.0}% | {:.1} | {:.0}% |",
            r.scenario, r.target_h, r.method, o.rigs, o.cost, r.ms, r.replays, o.plan_late,
            o.in_time * 100.0, o.all_in_time * 100.0, o.last_h, o.unused * 100.0
        );
    }
}

/// Every method on every scenario and target.
fn measure(targets: &[f64], scenarios: &[(&str, Vec<f64>)], draws: usize) -> Vec<Row> {
    let mut table = Vec::new();
    let l = listing();
    let (base, reserve) = base(&l);
    let w = World { l: &l, base };
    let budget = DAILY_SATS - reserve;
    println!(
        "listing: {} rigs; base {} rigs {:?} TH/s = {:.0} TH/s (+{:.1} own), renewals held back {:.0} sats/day, redemption budget {:.0} sats",
        l.len(),
        w.base.len(),
        w.base.iter().map(|k| l[*k].ths).collect::<Vec<_>>(),
        w.base.iter().map(|k| l[*k].ths).sum::<f64>(),
        OWN.iter().sum::<f64>(),
        reserve,
        budget
    );
    for &target_h in targets {
        let target = target_h * HOUR;
        let pool = candidates(&w, target_h);
        // For every set: the cheapest per delivered TH/s in each size class
        // for the target length, and the shortest length where it differs.
        let mut small: Vec<Cand> = Vec::new();
        for c in &pool {
            let class = w.l[c.rig].ths.log2().ceil() as i32;
            if !small
                .iter()
                .any(|x| w.l[x.rig].ths.log2().ceil() as i32 == class && x.hours == c.hours)
            {
                small.push(c.clone());
            }
        }
        small.sort_by(|a, b| a.cost.total_cmp(&b.cost));
        for (name, orders) in scenarios {
            let mut rows: Vec<(String, Vec<Cand>, f64, usize, f64)> = Vec::new();
            let t0 = Instant::now();
            let t = today(&w, orders, target_h, budget);
            let ms = t0.elapsed().as_secs_f64() * 1e3;
            rows.push(("today, check now".into(), t.clone(), ms, 0, 0.0));
            rows.push(("today, check 1.5 h later".into(), t, ms, 0, 1.5 * HOUR));
            // Planned to finish this much before the target, for rigs that
            // start late, deliver less or never show.
            for margin in [0.0, 0.15] {
                let plan_to = target * (1.0 - margin);
                let tag = format!("{:.0}% margin", margin * 100.0);
                let t0 = Instant::now();
                let p = by_price(&w, orders, &pool, plan_to, budget);
                rows.push((
                    format!("replay, cheapest TH/s first, {tag}"),
                    p.picked,
                    t0.elapsed().as_secs_f64() * 1e3,
                    p.replays,
                    0.0,
                ));
                if margin == 0.0 {
                    continue;
                }
                let t0 = Instant::now();
                let g = greedy(&w, orders, &pool, plan_to, budget);
                rows.push((
                    format!("replay, most gain per sat, {tag}"),
                    g.picked,
                    t0.elapsed().as_secs_f64() * 1e3,
                    g.replays,
                    0.0,
                ));
                let t0 = Instant::now();
                let p = by_price(&w, orders, &small, plan_to, budget);
                rows.push((
                    format!(
                        "replay, cheapest first, small pool ({}), {tag}",
                        small.len()
                    ),
                    p.picked,
                    t0.elapsed().as_secs_f64() * 1e3,
                    p.replays,
                    0.0,
                ));
                let t0 = Instant::now();
                let e = every(&w, orders, &small, plan_to, budget);
                rows.push((
                    format!("every set, small pool ({}), {tag}", small.len()),
                    e.picked,
                    t0.elapsed().as_secs_f64() * 1e3,
                    e.replays,
                    0.0,
                ));
            }
            for (m, picked, ms, n, lag) in rows {
                let o = outcome(&w, orders, &picked, lag, target, 0x5eed, draws);
                table.push(Row {
                    scenario: name.to_string(),
                    target_h,
                    method: m,
                    ms,
                    replays: n,
                    o,
                });
            }
        }
    }
    table
}

// ---- Days of redemptions ------------------------------------------------

/// What an idle TH/s earns in the default pool, sats per day (hashprice
/// 2026-12-30, assumed steady).
const HASHPRICE: f64 = 49.9;
/// An order is in time if filled within this of being redeemed.
const IN_TIME: f64 = 6.0 * HOUR;
/// Plan to finish this much sooner.
const MARGIN: f64 = 0.15;
/// The backlog check's period.
const CHECK: f64 = 3.0 * HOUR;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Rule {
    /// Replay search, on each redemption and each check.
    Replay,
    /// The backlog rule, on each check.
    Today,
}

/// A rental made in a day run: planned and true.
struct Made {
    c: Cand,
    at: f64,
    from: f64,
    until: f64,
    true_rate: f64,
}

#[derive(Default, Debug)]
struct DayStats {
    orders: usize,
    in_time: f64,
    first_med_min: f64,
    first_p90_min: f64,
    small_med_min: f64,
    small_p90_min: f64,
    rentals: usize,
    rental_sats_day: f64,
    base_sats_day: f64,
    earned_sats_day: f64,
}

/// Orders redeemed over `days`, `per_day` on average (Poisson), sizes
/// log-uniform 1 to 3,000 PiH: (redeemed at, PiH).
fn day_orders(per_day: f64, days: f64, rng: &mut Rng) -> Vec<(f64, f64)> {
    let mut out = Vec::new();
    let mut t = 0.0;
    loop {
        t += -(1.0 - rng.next()).ln() * 86_400.0 / per_day;
        if t >= days * 86_400.0 {
            return out;
        }
        out.push((t, (3_000f64.ln() * rng.next()).exp()));
    }
}

/// Late work with a deadline per order (seconds from now).
fn late_by(sizes: &[f64], finish: &[f64], deadlines: &[f64]) -> f64 {
    let all: f64 = sizes.iter().sum::<f64>().max(1e-9);
    sizes
        .iter()
        .zip(finish)
        .zip(deadlines)
        .map(|((p, f), d)| p * ((f - d).max(0.0) / HOUR).min(1e4))
        .sum::<f64>()
        / all
}

/// Cheapest per delivered TH·h first, each kept only if it cuts late
/// work, until nothing is late; then [`trim`]'s drop and swap.
fn cheapest_first(
    w: &World,
    pool: &[Cand],
    budget: f64,
    eval: &mut dyn FnMut(&[Cand]) -> f64,
) -> Vec<Cand> {
    let mut order: Vec<&Cand> = pool.iter().collect();
    order.sort_by(|a, b| {
        let p = |c: &Cand| c.cost / (w.l[c.rig].ths * w.l[c.rig].delivery() * c.hours);
        p(a).total_cmp(&p(b))
    });
    let mut s: Vec<Cand> = Vec::new();
    let mut cur = eval(&s);
    for c in order {
        if cur == 0.0 {
            break;
        }
        if s.iter().any(|x| x.rig == c.rig) || cost(&s) + c.cost > budget {
            continue;
        }
        s.push(c.clone());
        let l = eval(&s);
        if l < cur - 1e-9 {
            cur = l;
        } else {
            s.pop();
        }
    }
    if cur == 0.0 {
        s.sort_by(|a, b| b.cost.total_cmp(&a.cost));
        let mut i = 0;
        while i < s.len() {
            let c = s.remove(i);
            if eval(&s) > 0.0 {
                s.insert(i, c);
                i += 1;
            }
        }
        for i in 0..s.len() {
            let mut cheaper: Vec<&Cand> = pool
                .iter()
                .filter(|c| c.cost < s[i].cost && !s.iter().any(|x| x.rig == c.rig))
                .collect();
            cheaper.sort_by(|a, b| a.cost.total_cmp(&b.cost));
            for c in cheaper {
                let old = std::mem::replace(&mut s[i], c.clone());
                if eval(&s) == 0.0 {
                    break;
                }
                s[i] = old;
            }
        }
    }
    s
}

fn pct(v: &mut [f64], q: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(f64::total_cmp);
    v[((v.len() - 1) as f64 * q).round() as usize]
}

/// `days` of `orders` with or without the base, one rule, one draw of the
/// assumed truth.
fn run_days(
    l: &[Listed],
    with_base: bool,
    rule: Rule,
    orders: &[(f64, f64)],
    days: f64,
    seed: u64,
) -> DayStats {
    let mut rng = Rng(seed);
    let (base_rigs, reserve) = if with_base {
        base(l)
    } else {
        (Vec::new(), 0.0)
    };
    let w = World { l, base: base_rigs };
    let budget = DAILY_SATS - reserve;
    let truth = |r: &Listed, rng: &mut Rng| match r.rpi {
        Some(p) => ((p / 100.0) * rng.range(SCORED_TRUE)).min(1.05),
        None => rng.range(NEW_RIG_TRUE),
    };
    // Rigs that never leave: (true rate, expected rate), H/s.
    let mut fixed: Vec<(f64, f64)> = OWN.iter().map(|t| (t * TH, t * TH)).collect();
    for k in &w.base {
        let r = &l[*k];
        fixed.push((r.ths * truth(r, &mut rng) * TH, r.ths * r.delivery() * TH));
    }
    let n_fixed = fixed.len();
    let pool = candidates(&w, 6.0);
    let sim_orders = |rem: Option<&[f64]>| -> Vec<SimOrder> {
        orders
            .iter()
            .enumerate()
            .map(|(i, (_, p))| SimOrder {
                size: p * PIH,
                remaining: rem.map_or(p * PIH, |r| r[i]),
                rate_cap: None,
                waited: 0.0,
                routable: true,
            })
            .collect()
    };
    let true_rigs = |made: &[Made]| -> Vec<(SimRig, f64, f64)> {
        let mut v: Vec<(SimRig, f64, f64)> = fixed
            .iter()
            .map(|(t, _)| (SimRig { on: None, rate: *t }, 0.0, f64::INFINITY))
            .collect();
        v.extend(made.iter().map(|m| {
            (
                SimRig {
                    on: None,
                    rate: m.true_rate,
                },
                m.from,
                m.until,
            )
        }));
        v
    };
    let arrive: Vec<f64> = orders.iter().map(|o| o.0).collect();
    // Decision times: each redemption (replay rule) and each check.
    let mut times: Vec<f64> = (0..)
        .map(|i| i as f64 * CHECK)
        .take_while(|t| *t < days * 86_400.0)
        .collect();
    if rule == Rule::Replay {
        times.extend(arrive.iter().copied());
    }
    times.sort_by(f64::total_cmp);
    let mut made: Vec<Made> = Vec::new();
    for &tk in &times {
        // Where things stand now, from the true run so far.
        let now = replay(
            sim_orders(None),
            arrive.clone(),
            true_rigs(&made),
            tk,
            1_000_000,
            false,
        );
        let open: Vec<usize> = (0..orders.len())
            .filter(|i| orders[*i].0 <= tk + 1e-6 && now.remaining[*i] > 0.0)
            .collect();
        if open.is_empty() {
            continue;
        }
        let spent: f64 = made
            .iter()
            .filter(|m| m.at > tk - 86_400.0)
            .map(|m| m.c.cost)
            .sum();
        let left = budget - spent;
        let taken: Vec<usize> = made
            .iter()
            .filter(|m| m.until > tk)
            .map(|m| m.c.rig)
            .collect();
        // The mine's view: expected rates, rentals it has with their times.
        let mut view: Vec<(SimRig, f64, f64)> = fixed
            .iter()
            .map(|(_, e)| (SimRig { on: None, rate: *e }, 0.0, f64::INFINITY))
            .collect();
        for m in made.iter().filter(|m| m.until > tk) {
            let r = &l[m.c.rig];
            let from = (m.at + PLAN_CONNECT - tk).max(0.0);
            view.push((
                SimRig {
                    on: None,
                    rate: r.ths * r.delivery() * TH,
                },
                from,
                m.until - tk,
            ));
        }
        let new: Vec<Cand> = match rule {
            Rule::Replay => {
                let sizes: Vec<f64> = open.iter().map(|i| orders[*i].1).collect();
                let deadlines: Vec<f64> = open
                    .iter()
                    .map(|i| orders[*i].0 + IN_TIME * (1.0 - MARGIN) - tk)
                    .collect();
                let os: Vec<SimOrder> = open
                    .iter()
                    .map(|i| SimOrder {
                        size: orders[*i].1 * PIH,
                        remaining: now.remaining[*i],
                        rate_cap: None,
                        waited: 0.0,
                        routable: true,
                    })
                    .collect();
                let free: Vec<Cand> = pool
                    .iter()
                    .filter(|c| !taken.contains(&c.rig))
                    .cloned()
                    .collect();
                let mut eval = |s: &[Cand]| {
                    let mut rigs = view.clone();
                    for c in s {
                        let r = &l[c.rig];
                        rigs.push((
                            SimRig {
                                on: None,
                                rate: r.ths * r.delivery() * TH,
                            },
                            PLAN_CONNECT,
                            c.hours * HOUR,
                        ));
                    }
                    let f = finish_times_windowed(os.clone(), rigs, 72.0 * HOUR, 20_000)
                        .done
                        .into_iter()
                        .map(|d| d.unwrap_or(f64::INFINITY))
                        .collect::<Vec<_>>();
                    late_by(&sizes, &f, &deadlines)
                };
                cheapest_first(&w, &free, left, &mut eval)
            }
            Rule::Today => {
                if (tk / CHECK).fract().abs() > 1e-9 {
                    continue;
                }
                let owed: f64 = open.iter().map(|i| now.remaining[*i]).sum();
                let need = owed / IN_TIME / TH;
                let have: f64 = fixed.iter().map(|(_, e)| e / TH).sum::<f64>()
                    + made
                        .iter()
                        .filter(|m| m.until > tk && m.at + PLAN_CONNECT > tk)
                        .map(|m| l[m.c.rig].ths * l[m.c.rig].delivery())
                        .sum::<f64>();
                let mut gap = need - have;
                // Rentals already mining are in the live rate.
                gap -= made
                    .iter()
                    .filter(|m| m.until > tk && m.at + PLAN_CONNECT <= tk)
                    .map(|m| m.true_rate / TH)
                    .sum::<f64>();
                split_gap(&w, gap, 6.0, left, &taken)
            }
        };
        for c in new {
            let r = &l[c.rig];
            let shows = rng.next() >= NO_SHOW;
            let rate = if shows {
                r.ths * truth(r, &mut rng) * TH
            } else {
                0.0
            };
            made.push(Made {
                from: tk + rng.range(CONNECT),
                until: tk + c.hours * HOUR,
                at: tk,
                true_rate: rate,
                c,
            });
        }
    }
    let end = replay(
        sim_orders(None),
        arrive.clone(),
        true_rigs(&made),
        30.0 * 86_400.0,
        10_000_000,
        true,
    );
    let mut st = DayStats {
        orders: orders.len(),
        rentals: made.len(),
        ..Default::default()
    };
    let (mut first, mut small) = (Vec::new(), Vec::new());
    for (i, (at, p)) in orders.iter().enumerate() {
        let done = end.done[i].unwrap_or(f64::INFINITY);
        st.in_time += (done - at <= IN_TIME) as u8 as f64;
        if let Some(s) = end.started[i] {
            first.push((s - at) / 60.0);
        }
        if *p < 30.0 {
            small.push((done - at) / 60.0);
        }
    }
    st.in_time /= orders.len().max(1) as f64;
    st.first_med_min = pct(&mut first, 0.5);
    st.first_p90_min = pct(&mut first, 0.9);
    st.small_med_min = pct(&mut small, 0.5);
    st.small_p90_min = pct(&mut small, 0.9);
    st.rental_sats_day = made.iter().map(|m| m.c.cost).sum::<f64>() / days;
    st.base_sats_day =
        w.base.iter().map(|k| l[*k].cost(LANE_HOURS)).sum::<f64>() * 24.0 / LANE_HOURS;
    // Idle hashrate mines to the default pool: base rigs over the days,
    // rentals over their time, less what went on orders in that time.
    let span = days * 86_400.0;
    let mut within: Vec<Made> = Vec::new();
    for m in &made {
        within.push(Made {
            c: m.c.clone(),
            at: m.at,
            from: m.from.min(span),
            until: m.until.min(span),
            true_rate: m.true_rate,
        });
    }
    let by_end = replay(
        sim_orders(None),
        arrive.clone(),
        true_rigs(&within),
        span,
        10_000_000,
        false,
    );
    let mut idle = 0.0;
    for k in 2..n_fixed {
        idle += (fixed[k].0 * span - by_end.used[k]).max(0.0);
    }
    for (j, m) in within.iter().enumerate() {
        let here = (m.until - m.from).max(0.0);
        idle += (m.true_rate * here - by_end.used[n_fixed + j]).max(0.0);
    }
    st.earned_sats_day = idle / TH / 86_400.0 * HASHPRICE / days;
    st
}

/// Average [`DayStats`] over seeds for each day type and setup.
fn measure_days(
    kinds: &[(&str, f64)],
    days: f64,
    seeds: &[u64],
) -> Vec<(String, String, DayStats)> {
    let l = listing();
    let setups = [
        ("half base, replay", true, Rule::Replay),
        ("no base, replay", false, Rule::Replay),
        ("half base, today's rule", true, Rule::Today),
        ("no base, today's rule", false, Rule::Today),
    ];
    let mut out = Vec::new();
    for (kind, per_day) in kinds {
        for (name, with_base, rule) in setups {
            let mut avg = DayStats::default();
            for seed in seeds {
                let orders = day_orders(*per_day, days, &mut Rng(*seed));
                let s = run_days(&l, with_base, rule, &orders, days, seed ^ 0x9e37);
                let k = seeds.len() as f64;
                avg.orders += s.orders;
                avg.in_time += s.in_time / k;
                avg.first_med_min += s.first_med_min / k;
                avg.first_p90_min += s.first_p90_min / k;
                avg.small_med_min += s.small_med_min / k;
                avg.small_p90_min += s.small_p90_min / k;
                avg.rentals += s.rentals;
                avg.rental_sats_day += s.rental_sats_day / k;
                avg.base_sats_day += s.base_sats_day / k;
                avg.earned_sats_day += s.earned_sats_day / k;
            }
            out.push((kind.to_string(), name.to_string(), avg));
        }
    }
    out
}

#[test]
#[ignore = "measurement: cargo test -p hashu-proxy --release rent_days -- --ignored --nocapture"]
fn rent_days() {
    let kinds = [("quiet", 3.0), ("normal", 12.0), ("busy", 40.0)];
    let seeds = [0x5eed, 0xbeef, 0xcafe];
    println!("| day | setup | orders | in time | first share median / p90 min | small (<30 PiH) filled median / p90 min | rentals | rentals sats/day | base sats/day | idle earns sats/day | net sats/day |");
    println!("|---|---|---|---|---|---|---|---|---|---|---|");
    for (kind, name, s) in measure_days(&kinds, 3.0, &seeds) {
        println!(
            "| {kind} | {name} | {} | {:.0}% | {:.0} / {:.0} | {:.0} / {:.0} | {} | {:.0} | {:.0} | {:.0} | {:.0} |",
            s.orders, s.in_time * 100.0, s.first_med_min, s.first_p90_min, s.small_med_min, s.small_p90_min,
            s.rentals, s.rental_sats_day, s.base_sats_day, s.earned_sats_day,
            s.rental_sats_day + s.base_sats_day - s.earned_sats_day
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_loads_and_has_small_and_big_rigs() {
        let l = listing();
        assert!(l.len() > 1_000);
        assert!(l.iter().any(|r| r.ths < 8.0));
        assert!(l.iter().any(|r| r.ths > 500.0));
    }

    #[test]
    fn replay_search_beats_the_backlog_rule_on_a_small_run() {
        let rows = measure(&[6.0], &[("one 4,000 PiH", vec![4_000.0])], 4);
        let get = |m: &str| rows.iter().find(|r| r.method.starts_with(m)).unwrap();
        let today = get("today, check now");
        let replay = get("replay, cheapest TH/s first, 15%");
        // Today's rule is late on paper; the replay's plan is not.
        assert!(today.o.plan_late > 0.0);
        assert_eq!(replay.o.plan_late, 0.0);
        assert!(replay.o.in_time >= today.o.in_time);
        // Every set is never dearer than cheapest first on the same pool.
        let every = get("every set");
        let first = get("replay, cheapest first, small pool");
        assert!(every.o.cost <= first.o.cost);
        assert!(rows.iter().all(|r| r.o.unused >= 0.0 && r.o.unused <= 1.0));
    }

    #[test]
    fn nothing_is_rented_when_the_base_is_enough_or_all_is_late() {
        let rows = measure(&[12.0, 3.0], &[("small", vec![100.0, 1.0])], 2);
        for r in rows.iter().filter(|r| r.target_h == 12.0) {
            assert_eq!(r.o.rigs, 0, "{}", r.method);
        }
        // A target no budget can meet still returns a best effort.
        let rows = measure(&[3.0], &[("huge", vec![30_000.0])], 2);
        assert!(rows.iter().all(|r| r.o.plan_late > 0.0));
    }

    #[test]
    fn a_short_day_runs_every_setup() {
        let rows = measure_days(&[("test", 6.0)], 0.5, &[7]);
        assert_eq!(rows.len(), 4);
        for (_, name, st) in &rows {
            assert!((0.0..=1.0).contains(&st.in_time), "{name}");
            assert!(
                st.rental_sats_day >= 0.0 && st.earned_sats_day >= 0.0,
                "{name}"
            );
            // Rentals stay within the daily cap (per half day here).
            assert!(st.rental_sats_day * 0.5 <= DAILY_SATS, "{name}");
        }
        let with = |n: &str| &rows.iter().find(|r| r.1 == n).unwrap().2;
        assert_eq!(with("no base, replay").base_sats_day, 0.0);
        assert!(with("half base, replay").base_sats_day > 0.0);
    }
}
