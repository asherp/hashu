//! When open redemptions should finish: a replay of the router's rules
//! ([`crate::router`] module docs) on today's rigs at their measured
//! rates, run forward in time.
//!
//! The router decides one pass at a time; this runs the same decisions
//! (shares by size capped at [`TARGET_RUN`], free rigs slowest first,
//! spares to orders starved past [`STARVE_AFTER`], moves worth more than
//! [`MOVE_GAIN`], lone rigs taking turns after [`TURN`]) at each moment
//! something can change: an order finishing, a turn or a starve wait
//! running out, and at least every [`TURN`] while two orders are open.
//! So a new order slows the ones running, and freed rigs speed up the
//! rest, as on the mine.
//!
//! Past [`DISCRETE_FOR`] of simulated time (or [`MAX_STEPS`] passes) it
//! goes on with the average the turns add up to: each order its share by
//! size, none above its cap. Rigs keep the rates they have now, and
//! switching costs no time.

use crate::router::{MOVE_GAIN, STARVE_AFTER, TARGET_RUN, TURN};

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
    /// Hashes its share owed it minus what it got (router's deficit).
    pub deficit: f64,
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
    /// Seconds on that order so far.
    pub stint: f64,
    /// Seconds it stays before taking turns.
    pub turn: f64,
}

struct Sim {
    orders: Vec<SimOrder>,
    rigs: Vec<SimRig>,
    /// Seconds from now.
    t: f64,
    /// When a lone rig was handed on (seconds from now, past ones <= 0).
    turns: Vec<f64>,
    done: Vec<Option<f64>>,
}

/// Seconds from now until each order (same order as `orders`) should be
/// filled; `None` when it never should be within [`HORIZON`] (no rig
/// rates, no pool, or too far off).
pub fn finish_times(
    orders: Vec<SimOrder>,
    rigs: Vec<SimRig>,
    past_turns: Vec<f64>,
) -> Vec<Option<f64>> {
    let n = orders.len();
    let mut s = Sim {
        done: vec![None; n],
        orders,
        rigs: rigs.into_iter().filter(|r| r.rate > 0.0).collect(),
        t: 0.0,
        turns: past_turns,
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
    if s.rigs.is_empty() {
        return s.done;
    }
    let mut steps = 0;
    while s.open().next().is_some() && s.t < DISCRETE_FOR && steps < MAX_STEPS {
        steps += 1;
        s.pass();
        if !s.advance() {
            break;
        }
    }
    s.tail();
    s.done
}

impl Sim {
    fn open(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.orders.len()).filter(|i| self.done[*i].is_none() && self.orders[*i].routable)
    }

    fn total(&self) -> f64 {
        self.rigs.iter().map(|r| r.rate).sum()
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

    fn behind(&self, i: usize, target: &[f64]) -> f64 {
        if target[i] > 0.0 {
            self.orders[i].deficit / target[i]
        } else {
            0.0
        }
    }

    /// One router pass: free rigs placed, placed rigs moved.
    fn pass(&mut self) {
        let target = self.targets();
        let mut by_rate: Vec<usize> = (0..self.rigs.len()).collect();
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
                    let lone = self.loads()[j].0 < 2;
                    let to = self.rebalance(r, j, &target, &skip);
                    if let Some(k) = to {
                        skip[k] = true;
                        if lone {
                            self.turns.push(self.t);
                        }
                    }
                    to
                }
                None => self.pick(r, &target),
            };
            if let Some(k) = to {
                self.rigs[r].on = Some(k);
                self.rigs[r].stint = 0.0;
                self.orders[k].waited = 0.0;
            }
        }
    }

    /// Waiting orders other than `j`: open, no rig, not sent one this
    /// pass; furthest behind first, oldest on a tie.
    fn waiting(
        &self,
        j: usize,
        target: &[f64],
        skip: &[bool],
        load: &[(usize, f64)],
    ) -> Vec<usize> {
        let mut w: Vec<usize> = self
            .open()
            .filter(|k| *k != j && !skip[*k] && load[*k].0 == 0)
            .collect();
        w.sort_by(|a, b| self.behind(*b, target).total_cmp(&self.behind(*a, target)));
        w
    }

    /// Router's `rebalance` for rig `r` on order `j`.
    fn rebalance(&self, r: usize, j: usize, target: &[f64], skip: &[bool]) -> Option<usize> {
        let load = self.loads();
        let rig = &self.rigs[r];
        if load[j].0 < 2 {
            if rig.stint < rig.turn {
                return None;
            }
            let waiting_now = self.open().filter(|k| load[*k].0 == 0).count();
            let recent = self
                .turns
                .iter()
                .filter(|t| self.t - **t < rig.turn)
                .count();
            if recent >= waiting_now {
                return None;
            }
            let ahead = self
                .open()
                .filter(|k| load[*k].0 > 0)
                .map(|k| self.behind(k, target))
                .fold(f64::INFINITY, f64::min);
            let mine = self.behind(j, target);
            if mine > ahead {
                return None;
            }
            let lead = rig.turn / 2.0;
            return self
                .waiting(j, target, skip, &load)
                .into_iter()
                .next()
                .filter(|k| self.behind(*k, target) - mine > lead);
        }
        // An order keeps its fastest rig.
        let fastest = (0..self.rigs.len())
            .filter(|x| self.rigs[*x].on == Some(j))
            .min_by(|a, b| {
                self.rigs[*b]
                    .rate
                    .total_cmp(&self.rigs[*a].rate)
                    .then(a.cmp(b))
            });
        if fastest == Some(r) {
            return None;
        }
        let starve = STARVE_AFTER.as_secs_f64();
        if let Some(k) = self
            .waiting(j, target, skip, &load)
            .into_iter()
            .find(|k| self.orders[*k].waited >= starve)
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
                    (false, false) => self
                        .behind(*b, target)
                        .total_cmp(&self.behind(*a, target))
                        .then(a.cmp(b)),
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
        if waiting {
            for r in &self.rigs {
                if r.on.is_some_and(|j| load[j].0 == 1) && r.stint < r.turn {
                    dt = dt.min(r.turn - r.stint);
                }
            }
            if spare {
                let starve = STARVE_AFTER.as_secs_f64();
                for k in &open {
                    if load[*k].0 == 0 && self.orders[*k].waited < starve {
                        dt = dt.min(starve - self.orders[*k].waited);
                    }
                }
            }
        }
        if open.len() > 1 {
            dt = dt.min(TURN.as_secs_f64());
        }
        if !dt.is_finite() {
            return false;
        }
        let dt = dt.max(1e-3);
        let target = self.targets();
        let turn = TURN.as_secs_f64();
        for k in open {
            let got = load[k].1;
            let o = &mut self.orders[k];
            let ahead = target[k] * turn;
            o.deficit = (o.deficit + (target[k] - got) * dt).clamp(-ahead.min(o.size), o.size);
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
                Some(j) if done[j].is_some() => {
                    r.on = None;
                    r.stint = 0.0;
                }
                Some(_) => r.stint += dt,
                None => {}
            }
        }
        true
    }

    /// The rest on average: shares by size, each capped at what finishes
    /// it within [`TARGET_RUN`] but never below the slowest rig (an
    /// order's last rig stays on it to the end).
    fn tail(&mut self) {
        let run = TARGET_RUN.as_secs_f64();
        let total = self.total();
        let slowest = self
            .rigs
            .iter()
            .map(|r| r.rate)
            .fold(f64::INFINITY, f64::min);
        if total <= 0.0 {
            return;
        }
        while self.t < HORIZON {
            let items: Vec<(usize, f64, f64)> = self
                .open()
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
            deficit: 0.0,
            waited: 0.0,
            routable: true,
        }
    }

    fn rig(th: f64, on: Option<usize>) -> SimRig {
        SimRig {
            on,
            rate: th * TH,
            stint: 0.0,
            turn: TURN.as_secs_f64(),
        }
    }

    fn near(a: Option<f64>, want: f64, tol: f64) {
        let a = a.expect("an estimate");
        assert!((a - want).abs() <= tol, "{a} vs {want}");
    }

    #[test]
    fn a_lone_order_finishes_at_its_rigs_rate() {
        let f = finish_times(
            vec![order(3600.0 * 10.0 * TH)],
            vec![rig(10.0, Some(0))],
            vec![],
        );
        near(f[0], 3600.0, 1.0);
    }

    #[test]
    fn no_rigs_or_no_pool_means_no_estimate() {
        assert_eq!(finish_times(vec![order(TH)], vec![], vec![]), vec![None]);
        let mut o = order(TH);
        o.routable = false;
        assert_eq!(
            finish_times(vec![o], vec![rig(1.0, None)], vec![]),
            vec![None]
        );
    }

    #[test]
    fn two_equal_orders_on_one_rig_take_turns_and_finish_near_together() {
        // 1 h of work each at 10 TH/s: about 2 h for both, not 1 h then 2 h.
        let size = 3600.0 * 10.0 * TH;
        let f = finish_times(
            vec![order(size), order(size)],
            vec![rig(10.0, Some(0))],
            vec![],
        );
        near(f[0], 7200.0, 120.0);
        near(f[1], 7200.0, 120.0);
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
            vec![],
        );
        near(alone[0], 3600.0, 1.0);
        let f = finish_times(
            vec![order(big), order(big / 4.0)],
            vec![rig(10.0, Some(0)), rig(10.0, Some(0))],
            vec![],
        );
        // Order 1: 10 s wait + 900 TH·s/10 TH/s... 0.25 h of 20 TH/s = 1800 s on one rig.
        near(f[1], 10.0 + 1800.0, 2.0);
        // Order 0: everything done in (big + big/4) / 20 TH/s.
        near(f[0], 3600.0 * 1.25, 2.0);
    }

    #[test]
    fn a_small_order_finishes_before_a_big_one_beside_it() {
        // Proportional shares on one rig: the small one gets about a fifth
        // of the turns and finishes well before the big one.
        let unit = 600.0 * 10.0 * TH;
        let f = finish_times(
            vec![order(4.0 * unit), order(unit)],
            vec![rig(10.0, Some(0))],
            vec![],
        );
        let (a, b) = (f[0].unwrap(), f[1].unwrap());
        assert!(b < a, "{b} < {a}");
        near(Some(a), 5.0 * 600.0, 120.0);
    }

    #[test]
    fn a_rate_cap_holds_an_order_back() {
        let mut o = order(3600.0 * TH);
        o.rate_cap = Some(0.5 * TH);
        let f = finish_times(vec![o], vec![rig(10.0, None)], vec![]);
        // Its one rig runs at 10 TH/s: a cap only limits extra rigs.
        near(f[0], 360.0, 1.0);
    }

    #[test]
    fn far_off_orders_go_on_averaged_and_past_the_horizon_have_none() {
        // 100 days of work: no estimate.
        let f = finish_times(
            vec![order(100.0 * 86_400.0 * TH)],
            vec![rig(1.0, Some(0))],
            vec![],
        );
        assert_eq!(f, vec![None]);
        // 10 h of work for two orders on one rig: passes stop at 6 h, the
        // tail averages the rest.
        let size = 5.0 * 3600.0 * TH;
        let f = finish_times(
            vec![order(size), order(size)],
            vec![rig(1.0, Some(0))],
            vec![],
        );
        near(f[0], 36_000.0, 300.0);
        near(f[1], 36_000.0, 300.0);
    }

    #[test]
    fn a_small_order_beside_a_whale_gets_a_whole_rig() {
        // Bitaxe + magicbg02 on 500 PiH; 1 PiH more takes the Bitaxe
        // (the spare) after the starve wait: under half an hour, not the
        // whale's 22 h.
        const PIH: f64 = (1u64 << 50) as f64;
        let rigs = vec![rig(0.69, Some(0)), rig(6.33, Some(0))];
        let f = finish_times(vec![order(500.0 * PIH), order(PIH)], rigs, vec![]);
        near(f[1], 10.0 + PIH / (0.69 * TH), 2.0);
        near(f[0], 501.0 * PIH / (7.02 * TH), 60.0);
    }

    #[test]
    fn split_passes_capped_shares_on() {
        let s = split(100.0, &[(0, 1.0, 10.0), (1, 1.0, f64::INFINITY)]);
        assert!(s.contains(&(0, 10.0)) && s.contains(&(1, 90.0)));
        let s = split(100.0, &[(0, 0.0, 1.0)]);
        assert_eq!(s, vec![(0, 0.0)]);
    }
}
