//! When open redemptions should finish: a replay of the router's rules
//! ([`crate::router`] module docs) on today's rigs at their measured
//! rates, run forward in time.
//!
//! The router decides one pass at a time; this runs the same decisions
//! (shares by size capped at [`TARGET_RUN`], free rigs slowest first,
//! an order's last rig staying until it is filled, waiting orders in
//! line oldest first, spares to orders starved past [`STARVE_AFTER`],
//! moves worth more than [`MOVE_GAIN`]) at each moment something can
//! change: an order finishing, a starve wait running out, and at least
//! every [`STEP`] while two orders are open. So a new order slows the
//! ones running when there are spare rigs, waits when there are none,
//! and freed rigs speed up the rest, as on the mine.
//!
//! Past [`DISCRETE_FOR`] of simulated time (or [`MAX_STEPS`] passes) it
//! goes on with the average: the rigs split over the open orders by
//! size, an order without a rig waiting for one. Rigs keep the rates
//! they have now, and switching costs no time.

use crate::router::{MOVE_GAIN, STARVE_AFTER, TARGET_RUN};

/// Longest step between passes while two orders are open: shares change
/// as orders near their end.
pub const STEP: f64 = 60.0;

/// How far ahead rig-by-rig passes run before the averaged tail.
pub const DISCRETE_FOR: f64 = 6.0 * 3600.0;
/// Most passes one simulation makes before the averaged tail.
pub const MAX_STEPS: usize = 2000;
/// Nothing is estimated past this: seconds.
pub const HORIZON: f64 = 90.0 * 86_400.0;

/// An open order as the simulation sees it, oldest first.
#[derive(Debug, Clone, PartialEq)]
pub struct SimOrder {
    /// Hashes redeemed in all: its weight in the split.
    pub size: f64,
    /// Hashes still owed.
    pub remaining: f64,
    /// Redeemer's rate cap, H/s.
    pub rate_cap: Option<f64>,
    /// Seconds it has had no rig (0 while it has one).
    pub waited: f64,
    /// Has a pool the proxy can dial now.
    pub routable: bool,
}

/// A rig filling this mint's orders.
#[derive(Debug, Clone, PartialEq)]
pub struct SimRig {
    /// Index of the order it is on, `None` when idle.
    pub on: Option<usize>,
    /// H/s.
    pub rate: f64,
}

struct Sim {
    orders: Vec<SimOrder>,
    rigs: Vec<SimRig>,
    /// Per rig: seconds from now it is here from and until (`0, ∞` for
    /// the mine's rigs; a rental arrives later and ends).
    win: Vec<(f64, f64)>,
    /// Per rig: hashes it put on orders.
    used: Vec<f64>,
    /// Per order: seconds from now it is redeemed (0 = open now).
    arrive: Vec<f64>,
    /// Per order: when it first had a rig.
    started: Vec<Option<f64>>,
    /// Rig-by-rig passes stop here.
    stop: f64,
    /// Seconds from now.
    t: f64,
    done: Vec<Option<f64>>,
}

/// What [`finish_times_windowed`] gives back.
#[derive(Debug, Clone, PartialEq)]
pub struct Replay {
    /// As [`finish_times`].
    pub done: Vec<Option<f64>>,
    /// Per rig given: hashes it put on orders in the rig-by-rig part.
    pub used: Vec<f64>,
    /// Per order: seconds from now it first had a rig, if it did in the
    /// rig-by-rig part.
    pub started: Vec<Option<f64>>,
    /// Per order: hashes still owed where the replay stopped.
    pub remaining: Vec<f64>,
}

/// Seconds from now until each order (same order as `orders`) should be
/// filled; `None` when it never should be within [`HORIZON`] (no rig
/// rates, no pool, or too far off).
pub fn finish_times(orders: Vec<SimOrder>, rigs: Vec<SimRig>) -> Vec<Option<f64>> {
    let rigs = rigs.into_iter().map(|r| (r, 0.0, f64::INFINITY)).collect();
    finish_times_windowed(orders, rigs, DISCRETE_FOR, MAX_STEPS).done
}

/// [`finish_times`] with each rig here only from `.1` until `.2` seconds
/// from now (a rental not yet mining, or one that ends), running rig by
/// rig for `discrete_for` seconds or `max_steps` passes. The averaged tail
/// counts only rigs that never leave. For planning rentals: which rigs to
/// add so that orders finish in time.
pub fn finish_times_windowed(
    orders: Vec<SimOrder>,
    rigs: Vec<(SimRig, f64, f64)>,
    discrete_for: f64,
    max_steps: usize,
) -> Replay {
    let arrive = vec![0.0; orders.len()];
    replay(orders, arrive, rigs, discrete_for, max_steps, true)
}

/// [`finish_times_windowed`] with orders redeemed `arrive` seconds from
/// now, and without the averaged tail when `tail` is false (the replay
/// then stops at `discrete_for`, and `remaining` says where it got to).
pub fn replay(
    orders: Vec<SimOrder>,
    arrive: Vec<f64>,
    rigs: Vec<(SimRig, f64, f64)>,
    discrete_for: f64,
    max_steps: usize,
    tail: bool,
) -> Replay {
    let n = orders.len();
    assert_eq!(arrive.len(), n);
    let given = rigs.len();
    let keep: Vec<usize> = (0..given)
        .filter(|i| rigs[*i].0.rate > 0.0 && rigs[*i].2 > rigs[*i].1)
        .collect();
    let mut s = Sim {
        done: vec![None; n],
        orders,
        win: keep.iter().map(|i| (rigs[*i].1, rigs[*i].2)).collect(),
        used: vec![0.0; keep.len()],
        rigs: keep.iter().map(|i| rigs[*i].0.clone()).collect(),
        started: vec![None; n],
        arrive,
        stop: discrete_for,
        t: 0.0,
    };
    let out = |s: Sim| {
        let mut used = vec![0.0; given];
        for (k, i) in keep.iter().enumerate() {
            used[*i] = s.used[k];
        }
        Replay {
            done: s.done,
            used,
            started: s.started,
            remaining: s.orders.iter().map(|o| o.remaining.max(0.0)).collect(),
        }
    };
    for (i, o) in s.orders.iter().enumerate() {
        if o.remaining <= 0.0 {
            s.done[i] = Some(0.0);
        }
    }
    for r in &mut s.rigs {
        if r.on.is_some_and(|i| i >= n || s.done[i].is_some()) {
            r.on = None;
        }
    }
    for r in 0..s.rigs.len() {
        if let Some(k) = s.rigs[r].on {
            if s.here(r) && s.arrive[k] <= 0.0 {
                s.started[k] = Some(0.0);
            }
        }
    }
    if s.rigs.is_empty() {
        return out(s);
    }
    let mut steps = 0;
    while s.pending() && s.t < discrete_for && steps < max_steps {
        steps += 1;
        s.leave();
        s.pass();
        if !s.advance() {
            break;
        }
    }
    if tail {
        s.tail();
    }
    out(s)
}

impl Sim {
    fn open(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.orders.len()).filter(|i| {
            self.done[*i].is_none() && self.orders[*i].routable && self.arrive[*i] <= self.t + 1e-9
        })
    }

    /// An order open now or still to be redeemed.
    fn pending(&self) -> bool {
        (0..self.orders.len()).any(|i| self.done[i].is_none() && self.orders[i].routable)
    }

    /// Rig `r` is mining now.
    fn here(&self, r: usize) -> bool {
        let (from, until) = self.win[r];
        self.t >= from && self.t < until
    }

    /// Rigs not here now drop their orders.
    fn leave(&mut self) {
        for r in 0..self.rigs.len() {
            if !self.here(r) {
                self.rigs[r].on = None;
            }
        }
    }

    fn total(&self) -> f64 {
        (0..self.rigs.len())
            .filter(|r| self.here(*r))
            .map(|r| self.rigs[r].rate)
            .sum()
    }

    /// Per order: rigs on it and their summed rate.
    fn loads(&self) -> Vec<(usize, f64)> {
        let mut l = vec![(0, 0.0); self.orders.len()];
        for r in &self.rigs {
            if let Some(i) = r.on {
                l[i].0 += 1;
                l[i].1 += r.rate;
            }
        }
        l
    }

    /// Each open order's share (router's `targets`).
    fn targets(&self) -> Vec<f64> {
        let run = TARGET_RUN.as_secs_f64();
        let items: Vec<(usize, f64, f64)> = self
            .open()
            .map(|i| {
                let o = &self.orders[i];
                let mut cap = o.remaining / run;
                if let Some(c) = o.rate_cap {
                    cap = cap.min(c);
                }
                (i, o.size, cap.max(0.0))
            })
            .collect();
        let mut out = vec![0.0; self.orders.len()];
        for (i, v) in split(self.total(), &items) {
            out[i] = v;
        }
        out
    }

    /// One router pass: free rigs placed, placed rigs moved.
    fn pass(&mut self) {
        let target = self.targets();
        let mut by_rate: Vec<usize> = (0..self.rigs.len()).filter(|r| self.here(*r)).collect();
        by_rate.sort_by(|a, b| {
            self.rigs[*a]
                .rate
                .total_cmp(&self.rigs[*b].rate)
                .then(a.cmp(b))
        });
        let mut skip = vec![false; self.orders.len()];
        for r in by_rate {
            let to = match self.rigs[r].on {
                Some(j) => {
                    let to = self.rebalance(r, j, &target, &skip);
                    if let Some(k) = to {
                        skip[k] = true;
                    }
                    to
                }
                None => self.pick(r, &target),
            };
            if let Some(k) = to {
                self.rigs[r].on = Some(k);
                self.orders[k].waited = 0.0;
                self.started[k].get_or_insert(self.t);
            }
        }
    }

    /// Router's `rebalance` for rig `r` on order `j`.
    fn rebalance(&self, r: usize, j: usize, target: &[f64], skip: &[bool]) -> Option<usize> {
        let load = self.loads();
        let rig = &self.rigs[r];
        // An order's last rig stays until it is filled.
        if load[j].0 < 2 {
            return None;
        }
        // An order keeps its fastest rig.
        let fastest = (0..self.rigs.len())
            .filter(|x| self.rigs[*x].on == Some(j) && self.here(*x))
            .min_by(|a, b| {
                self.rigs[*b]
                    .rate
                    .total_cmp(&self.rigs[*a].rate)
                    .then(a.cmp(b))
            });
        if fastest == Some(r) {
            return None;
        }
        // The line: the oldest order with no rig past the starve wait.
        let starve = STARVE_AFTER.as_secs_f64();
        if let Some(k) = self
            .open()
            .find(|k| *k != j && !skip[*k] && load[*k].0 == 0 && self.orders[*k].waited >= starve)
        {
            return Some(k);
        }
        let h = rig.rate;
        let (tj, aj) = (target[j], load[j].1);
        let give = (aj - h - tj).abs() - (aj - tj).abs();
        self.open()
            .filter(|k| *k != j && !skip[*k] && load[*k].0 > 0)
            .map(|k| {
                let (tk, ak) = (target[k], load[k].1);
                (k, give + (ak + h - tk).abs() - (ak - tk).abs())
            })
            .filter(|(_, gain)| *gain < -MOVE_GAIN * h)
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(k, _)| k)
    }

    /// Router's `pick_route` for idle rig `r`.
    fn pick(&self, r: usize, target: &[f64]) -> Option<usize> {
        let load = self.loads();
        let h = self.rigs[r].rate;
        self.open()
            .filter(|k| {
                let room = target[*k] - load[*k].1;
                let fits = self.orders[*k].rate_cap.is_none() || load[*k].0 == 0 || h <= room;
                (load[*k].0 == 0 || room > 0.0) && fits
            })
            .min_by(|a, b| {
                let (la, lb) = (load[*a].0 > 0, load[*b].0 > 0);
                match (la, lb) {
                    (false, false) => a.cmp(b),
                    (false, true) => std::cmp::Ordering::Less,
                    (true, false) => std::cmp::Ordering::Greater,
                    (true, true) => {
                        let ra = target[*a] - load[*a].1;
                        let rb = target[*b] - load[*b].1;
                        rb.total_cmp(&ra)
                            .then(load[*a].0.cmp(&load[*b].0))
                            .then(a.cmp(b))
                    }
                }
            })
    }

    /// Run on to the next moment a pass could decide something new.
    /// False when nothing moves any more.
    fn advance(&mut self) -> bool {
        let load = self.loads();
        let open: Vec<usize> = self.open().collect();
        let waiting = open.iter().any(|k| load[*k].0 == 0);
        let spare = open.iter().any(|k| load[*k].0 > 1);
        let mut dt = f64::INFINITY;
        for k in &open {
            if load[*k].1 > 0.0 {
                dt = dt.min(self.orders[*k].remaining / load[*k].1);
            }
        }
        if waiting && spare {
            let starve = STARVE_AFTER.as_secs_f64();
            for k in &open {
                if load[*k].0 == 0 && self.orders[*k].waited < starve {
                    dt = dt.min(starve - self.orders[*k].waited);
                }
            }
        }
        if open.len() > 1 {
            dt = dt.min(STEP);
        }
        if self.stop > self.t + 1e-9 {
            dt = dt.min(self.stop - self.t);
        }
        // An order redeemed.
        for (i, a) in self.arrive.iter().enumerate() {
            if *a > self.t + 1e-9 && self.done[i].is_none() {
                dt = dt.min(a - self.t);
            }
        }
        // A rig arriving or leaving.
        for &(from, until) in &self.win {
            for edge in [from, until] {
                if edge > self.t + 1e-9 && edge.is_finite() {
                    dt = dt.min(edge - self.t);
                }
            }
        }
        if !dt.is_finite() {
            return false;
        }
        let dt = dt.max(1e-3);
        for r in 0..self.rigs.len() {
            if let Some(k) = self.rigs[r].on {
                // An order filled part way through the step took only
                // what it still owed.
                let (n, rate) = (load[k].0, load[k].1);
                let owed = self.orders[k].remaining.max(0.0);
                let got = (rate * dt).min(owed);
                if n > 0 && rate > 0.0 {
                    self.used[r] += got * self.rigs[r].rate / rate;
                }
            }
        }
        for k in open {
            let got = load[k].1;
            let o = &mut self.orders[k];
            if got == 0.0 {
                o.waited += dt;
            }
            o.remaining -= got * dt;
            // Within a millionth of the order (or a hash): filled.
            if o.remaining <= (o.size * 1e-9).max(1.0) {
                o.remaining = 0.0;
                self.done[k] = Some(self.t + dt);
            }
        }
        self.t += dt;
        let done = &self.done;
        for r in &mut self.rigs {
            match r.on {
                Some(j) if done[j].is_some() => r.on = None,
                _ => {}
            }
        }
        true
    }

    /// The rest on average: no more orders served than there are rigs
    /// (those with a rig now, then the waiting ones oldest first as
    /// others are filled), the rigs' hashrate split over them by size,
    /// each capped at what finishes it within [`TARGET_RUN`] but never
    /// below the slowest rig (an order's last rig stays on it to the
    /// end).
    fn tail(&mut self) {
        let load = self.loads();
        let mut serving: Vec<bool> = (0..self.orders.len()).map(|k| load[k].0 > 0).collect();
        let run = TARGET_RUN.as_secs_f64();
        let stays = |r: usize| self.win[r].1 == f64::INFINITY;
        let total: f64 = (0..self.rigs.len())
            .filter(|r| stays(*r))
            .map(|r| self.rigs[r].rate)
            .sum();
        let slowest = (0..self.rigs.len())
            .filter(|r| stays(*r))
            .map(|r| self.rigs[r].rate)
            .fold(f64::INFINITY, f64::min);
        if total <= 0.0 {
            return;
        }
        while self.t < HORIZON {
            let open: Vec<usize> = self.open().collect();
            let mut room = (0..self.rigs.len())
                .filter(|r| stays(*r))
                .count()
                .saturating_sub(open.iter().filter(|k| serving[**k]).count());
            for k in &open {
                if room > 0 && !serving[*k] {
                    serving[*k] = true;
                    room -= 1;
                }
            }
            let items: Vec<(usize, f64, f64)> = open
                .into_iter()
                .filter(|k| serving[*k])
                .map(|i| {
                    let o = &self.orders[i];
                    let mut cap = (o.remaining / run).max(slowest.min(total));
                    if let Some(c) = o.rate_cap {
                        cap = cap.min(c);
                    }
                    (i, o.size, cap)
                })
                .collect();
            if items.is_empty() {
                break;
            }
            let rates = split(total, &items);
            let Some(dt) = rates
                .iter()
                .filter(|(_, v)| *v > 0.0)
                .map(|(i, v)| self.orders[*i].remaining / v)
                .min_by(f64::total_cmp)
            else {
                break;
            };
            let dt = dt.max(1e-3);
            for (i, v) in rates {
                let o = &mut self.orders[i];
                o.remaining -= v * dt;
                if o.remaining <= (o.size * 1e-9).max(1.0) {
                    o.remaining = 0.0;
                    self.done[i] = Some(self.t + dt);
                }
            }
            self.t += dt;
        }
        for d in &mut self.done {
            if d.is_some_and(|s| s > HORIZON) {
                *d = None;
            }
        }
    }
}

/// Split `total` over `(index, weight, cap)` in proportion to weight,
/// none above its cap; what a capped item can't take goes to the others
/// (as [`crate::router::proportional_split`]).
fn split(total: f64, items: &[(usize, f64, f64)]) -> Vec<(usize, f64)> {
    let mut out: Vec<(usize, f64)> = Vec::new();
    let mut left = total.max(0.0);
    let mut open: Vec<&(usize, f64, f64)> = items.iter().collect();
    while !open.is_empty() {
        let w: f64 = open.iter().map(|x| x.1).sum();
        if w <= 0.0 {
            break;
        }
        let capped: Vec<_> = open
            .iter()
            .filter(|x| left * x.1 / w >= x.2)
            .copied()
            .collect();
        if capped.is_empty() {
            out.extend(open.iter().map(|x| (x.0, left * x.1 / w)));
            break;
        }
        for x in capped {
            out.push((x.0, x.2));
            left = (left - x.2).max(0.0);
        }
        open.retain(|x| !out.iter().any(|o| o.0 == x.0));
    }
    for x in items {
        if !out.iter().any(|o| o.0 == x.0) {
            out.push((x.0, 0.0));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const TH: f64 = 1e12;

    fn order(size: f64) -> SimOrder {
        SimOrder {
            size,
            remaining: size,
            rate_cap: None,
            waited: 0.0,
            routable: true,
        }
    }

    fn rig(th: f64, on: Option<usize>) -> SimRig {
        SimRig { on, rate: th * TH }
    }

    fn near(a: Option<f64>, want: f64, tol: f64) {
        let a = a.expect("an estimate");
        assert!((a - want).abs() <= tol, "{a} vs {want}");
    }

    #[test]
    fn a_lone_order_finishes_at_its_rigs_rate() {
        let f = finish_times(vec![order(3600.0 * 10.0 * TH)], vec![rig(10.0, Some(0))]);
        near(f[0], 3600.0, 1.0);
    }

    #[test]
    fn no_rigs_or_no_pool_means_no_estimate() {
        assert_eq!(finish_times(vec![order(TH)], vec![]), vec![None]);
        let mut o = order(TH);
        o.routable = false;
        assert_eq!(finish_times(vec![o], vec![rig(1.0, None)]), vec![None]);
    }

    #[test]
    fn with_one_rig_the_second_order_waits_for_the_first() {
        // 1 h of work each at 10 TH/s: the rig stays on the first to the
        // end, then fills the second.
        let size = 3600.0 * 10.0 * TH;
        let f = finish_times(vec![order(size), order(size)], vec![rig(10.0, Some(0))]);
        near(f[0], 3600.0, 1.0);
        near(f[1], 7200.0, 1.0);
    }

    #[test]
    fn many_small_orders_wait_behind_a_running_one() {
        // A big order on the only rig, then fifty small ones: it still
        // finishes as if alone, and they go one after another behind it.
        let big = 3600.0 * 10.0 * TH;
        let small = 60.0 * 10.0 * TH;
        let mut orders = vec![order(big)];
        orders.extend((0..50).map(|_| order(small)));
        let f = finish_times(orders, vec![rig(10.0, Some(0))]);
        near(f[0], 3600.0, 1.0);
        near(f[1], 3660.0, 1.0);
        near(f[50], 3600.0 + 50.0 * 60.0, 5.0);
    }

    #[test]
    fn a_new_order_slows_the_running_one_and_freed_rigs_speed_the_rest() {
        // Two 10 TH/s rigs. Order 0 alone: 1 h of both. Order 1, a
        // quarter its size, takes a rig after the starve wait; once it is
        // done order 0 gets both back.
        let big = 3600.0 * 20.0 * TH;
        let alone = finish_times(
            vec![order(big)],
            vec![rig(10.0, Some(0)), rig(10.0, Some(0))],
        );
        near(alone[0], 3600.0, 1.0);
        let f = finish_times(
            vec![order(big), order(big / 4.0)],
            vec![rig(10.0, Some(0)), rig(10.0, Some(0))],
        );
        // Order 1: 10 s wait + 900 TH·s/10 TH/s... 0.25 h of 20 TH/s = 1800 s on one rig.
        near(f[1], 10.0 + 1800.0, 2.0);
        // Order 0: everything done in (big + big/4) / 20 TH/s.
        near(f[0], 3600.0 * 1.25, 2.0);
    }

    #[test]
    fn a_small_order_waits_for_a_big_one_holding_the_only_rig() {
        let unit = 600.0 * 10.0 * TH;
        let f = finish_times(
            vec![order(4.0 * unit), order(unit)],
            vec![rig(10.0, Some(0))],
        );
        near(f[0], 4.0 * 600.0, 1.0);
        near(f[1], 5.0 * 600.0, 1.0);
    }

    #[test]
    fn a_rate_cap_holds_an_order_back() {
        let mut o = order(3600.0 * TH);
        o.rate_cap = Some(0.5 * TH);
        let f = finish_times(vec![o], vec![rig(10.0, None)]);
        // Its one rig runs at 10 TH/s: a cap only limits extra rigs.
        near(f[0], 360.0, 1.0);
    }

    #[test]
    fn far_off_orders_go_on_averaged_and_past_the_horizon_have_none() {
        // 100 days of work: no estimate.
        let f = finish_times(vec![order(100.0 * 86_400.0 * TH)], vec![rig(1.0, Some(0))]);
        assert_eq!(f, vec![None]);
        // 10 h of work for two orders on one rig: passes stop at 6 h
        // (after the first is filled at 5 h), the tail runs the rest.
        let size = 5.0 * 3600.0 * TH;
        let f = finish_times(vec![order(size), order(size)], vec![rig(1.0, Some(0))]);
        near(f[0], 18_000.0, 1.0);
        near(f[1], 36_000.0, 1.0);
    }

    #[test]
    fn a_small_order_beside_a_whale_gets_a_whole_rig() {
        // Bitaxe + magicbg02 on 500 PiH; 1 PiH more takes the Bitaxe
        // (the spare) after the starve wait: under half an hour, not the
        // whale's 22 h.
        const PIH: f64 = (1u64 << 50) as f64;
        let rigs = vec![rig(0.69, Some(0)), rig(6.33, Some(0))];
        let f = finish_times(vec![order(500.0 * PIH), order(PIH)], rigs);
        near(f[1], 10.0 + PIH / (0.69 * TH), 2.0);
        near(f[0], 501.0 * PIH / (7.02 * TH), 60.0);
    }

    #[test]
    fn a_rig_counts_only_while_it_is_here() {
        // 1 h of 10 TH/s work; the rig arrives after 30 min.
        let size = 3600.0 * 10.0 * TH;
        let r = finish_times_windowed(
            vec![order(size)],
            vec![(rig(10.0, None), 1800.0, f64::INFINITY)],
            DISCRETE_FOR,
            MAX_STEPS,
        );
        near(r.done[0], 5400.0, 1.0);
        // Two rigs, the second leaving after 10 min: 12,000 TH done by
        // then, the other 24,000 on one rig.
        let r = finish_times_windowed(
            vec![order(size)],
            vec![
                (rig(10.0, None), 0.0, f64::INFINITY),
                (rig(10.0, None), 0.0, 600.0),
            ],
            DISCRETE_FOR,
            MAX_STEPS,
        );
        near(r.done[0], 3000.0, 1.0);
        assert!((r.used[0] / TH - 30_000.0).abs() < 1.0, "{:?}", r.used);
        assert!((r.used[1] / TH - 6_000.0).abs() < 1.0, "{:?}", r.used);
    }

    #[test]
    fn rigs_with_no_rate_or_no_time_are_left_out_but_keep_their_place() {
        let r = finish_times_windowed(
            vec![order(600.0 * 10.0 * TH)],
            vec![
                (rig(0.0, None), 0.0, f64::INFINITY),
                (rig(5.0, None), 100.0, 100.0),
                (rig(10.0, None), 0.0, f64::INFINITY),
            ],
            DISCRETE_FOR,
            MAX_STEPS,
        );
        near(r.done[0], 600.0, 1.0);
        assert_eq!(r.used.len(), 3);
        assert_eq!((r.used[0], r.used[1]), (0.0, 0.0));
    }

    #[test]
    fn a_later_order_waits_to_be_redeemed_and_a_replay_can_stop_part_way() {
        // One 10 TH/s rig; 10 min of work redeemed at 0 and another at
        // 30 min. The first is filled at 600 s, the second starts at 1800 s.
        let unit = 600.0 * 10.0 * TH;
        let rigs = || vec![(rig(10.0, None), 0.0, f64::INFINITY)];
        let r = replay(
            vec![order(unit), order(unit)],
            vec![0.0, 1800.0],
            rigs(),
            86_400.0,
            MAX_STEPS,
            true,
        );
        near(r.done[0], 600.0, 1.0);
        near(r.started[1], 1800.0, 1.0);
        near(r.done[1], 2400.0, 1.0);
        // Stopped at 2100 s with no tail: half of the second is left.
        let r = replay(
            vec![order(unit), order(unit)],
            vec![0.0, 1800.0],
            rigs(),
            2100.0,
            MAX_STEPS,
            false,
        );
        assert_eq!(r.done[1], None);
        assert!(
            (r.remaining[1] / unit - 0.5).abs() < 1e-3,
            "{:?}",
            r.remaining
        );
        assert_eq!(r.remaining[0], 0.0);
    }

    #[test]
    fn split_passes_capped_shares_on() {
        let s = split(100.0, &[(0, 1.0, 10.0), (1, 1.0, f64::INFINITY)]);
        assert!(s.contains(&(0, 10.0)) && s.contains(&(1, 90.0)));
        let s = split(100.0, &[(0, 0.0, 1.0)]);
        assert_eq!(s, vec![(0, 0.0)]);
    }
}
