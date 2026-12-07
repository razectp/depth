//! Position insurance: protect a perp position with options bought on any option venue.
//! Long -> buy puts, short -> buy calls. Every quote is priced on the venue's real ask
//! (never mark or index), converted to USD, for the full position size.
use crate::agg::Chain;
use crate::{Exchange, Side};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Clone, Copy, Debug)]
pub struct Position {
    /// Buy = long, Sell = short
    pub side: Side,
    /// base units
    pub qty: f64,
    pub entry: f64,
    /// current price of the underlying (USD)
    pub mark: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct Filter {
    pub min_days: f64,
    pub max_days: f64,
    /// strikes from `mark * (1 - otm_max)` (puts) up to ATM; mirrored for calls
    pub otm_max: f64,
}

impl Default for Filter {
    fn default() -> Self { Filter { min_days: 1.0, max_days: 120.0, otm_max: 0.20 } }
}

/// Solve protected expiry P&L on both sides of the option strike. A partial fill can move the
/// long-put / short-call root into the ITM branch; a fully hedged ITM option can also leave no root.
fn breakeven(pos: &Position, strike: f64, call: bool, fill: f64, cost: f64) -> Option<f64> {
    let qty = pos.qty;
    if !(qty.is_finite() && qty > 0.0 && pos.entry.is_finite() && strike.is_finite()
        && strike >= 0.0 && fill.is_finite() && cost.is_finite()) { return None }

    let dir = if pos.side == Side::Buy { 1.0 } else { -1.0 };
    let fill = fill.clamp(0.0, qty);
    let (lo_slope, lo_intercept) = if call {
        (dir * qty, -dir * qty * pos.entry - cost)
    } else {
        (dir * qty - fill, -dir * qty * pos.entry + fill * strike - cost)
    };
    let mut roots = Vec::with_capacity(2);
    let lo = if lo_slope == 0.0 {
        (lo_intercept == 0.0).then_some(strike)
    } else {
        let px = -lo_intercept / lo_slope;
        (px >= 0.0 && px <= strike && px.is_finite()).then_some(px)
    };
    if let Some(px) = lo { roots.push(px); }

    let at_strike = dir * qty * (strike - pos.entry) - cost;
    let hi_slope = dir * qty + if call { fill } else { 0.0 };
    let hi = if hi_slope == 0.0 {
        (at_strike == 0.0).then_some(strike)
    } else {
        let px = strike - at_strike / hi_slope;
        (px >= strike && px.is_finite()).then_some(px)
    };
    if let Some(px) = hi { roots.push(px); }

    roots.into_iter().min_by(f64::total_cmp)
}

#[derive(Clone, Debug)]
pub struct Quote {
    pub ex: Exchange,
    pub symbol: Arc<str>,
    pub expiry_ms: i64,
    pub days: f64,
    pub strike: f64,
    pub call: bool,
    /// USD per 1 base unit of underlying
    pub ask: f64,
    pub ask_qty: f64,
    pub iv: Option<f64>,
    pub delta: f64,
    /// premium for the part the best ask can fill, USD
    pub cost: f64,
    /// size the best ask cannot price (0 when it covers the whole position); this remainder stays unhedged
    pub unpriced: f64,
    /// cost / notional of the part priced, at mark
    pub cost_pct: f64,
    /// cost_pct annualized over the days to expiry
    pub cost_apr: f64,
    /// worst-case further loss until expiry measured from `mark` (the open PnL is already sunk),
    /// premium included, USD; infinite when an unhedged short's tail is unbounded
    pub max_loss: f64,
    /// distance from mark to the strike (protection floor), fraction
    pub floor_dist: f64,
    /// nonnegative underlying price at expiry where protected P&L is zero; None when no root exists
    pub breakeven: Option<f64>,
    /// |delta| x qty: how much of the position the option offsets right now
    pub hedge_ratio: f64,
    /// the best ask alone can fill the whole size
    pub fillable: bool,
}

/// All protection quotes for `pos` across `chains`, cheapest first within each
/// (expiry, strike) and then by expiry and protection level.
/// `usd` converts a venue's option prices to USD (USDT-quoted venues).
pub fn quotes(chains: &HashMap<Exchange, Chain>, usd: impl Fn(Exchange) -> f64, pos: &Position, f: &Filter, now_ms: i64) -> Vec<Quote> {
    let long = pos.side == Side::Buy;
    let mut out = vec![];
    for (ex, chain) in chains {
        let k = usd(*ex);
        for (sym, o) in &chain.opts {
            if !o.has_info || o.call == long { continue; }
            let days = (o.expiry_ms - now_ms) as f64 / 86_400_000.0;
            if days < f.min_days || days > f.max_days { continue; }
            let m = o.strike / pos.mark;
            let in_range = if long { m >= 1.0 - f.otm_max && m <= 1.0 + 0.02 } else { m <= 1.0 + f.otm_max && m >= 1.0 - 0.02 };
            let Some((ask, ask_qty)) = o.ask.filter(|(a, _)| *a > 0.0) else { continue };
            if !in_range { continue; }
            let ask = ask * k;
            // Only what the best ask can fill is priced: the rest is flagged, not assumed filled
            // at the BBO (ask_qty 0 = the venue did not say: price the whole size, as before).
            let fill = if ask_qty > 0.0 { pos.qty.min(ask_qty) } else { pos.qty };
            let unpriced = (pos.qty - fill).max(0.0);
            let cost = ask * fill;
            let cost_pct = if fill * pos.mark > 0.0 { cost / (fill * pos.mark) } else { 0.0 };
            // an ITM strike makes gap negative: its intrinsic value offsets part of the premium
            let gap = if long { pos.mark - o.strike } else { o.strike - pos.mark };
            // worst case at expiry: a long's underlying can go to 0, a short with an unhedged
            // remainder has no finite bound (a fully covered one is capped at the strike)
            let max_loss = if long { pos.mark * pos.qty - o.strike * fill + cost } else if unpriced > 0.0 { f64::INFINITY } else { gap * pos.qty + cost };
            out.push(Quote {
                ex: *ex, symbol: sym.clone(), expiry_ms: o.expiry_ms, days, strike: o.strike, call: o.call,
                ask, ask_qty, iv: o.ask_iv.or(o.iv), delta: o.delta,
                cost, unpriced, cost_pct, cost_apr: cost_pct * 365.0 / days.max(1e-9),
                max_loss,
                floor_dist: (o.strike / pos.mark - 1.0).abs(),
                breakeven: breakeven(pos, o.strike, o.call, fill, cost),
                hedge_ratio: o.delta.abs(),
                fillable: ask_qty >= pos.qty,
            });
        }
    }
    out.sort_by(|a, b| a.expiry_ms.cmp(&b.expiry_ms)
        .then(a.floor_dist.total_cmp(&b.floor_dist))
        .then(a.cost.total_cmp(&b.cost)));
    out
}

/// Best coverage for each (expiry day, strike), then the lowest USD price per base unit.
pub fn best_per_contract(q: &[Quote]) -> Vec<Quote> {
    let mut best: HashMap<(i64, i64), Quote> = HashMap::new();
    for x in q {
        let key = (x.expiry_ms / 86_400_000, (x.strike * 100.0) as i64);
        let cmp = |a: &Quote, b: &Quote| b.fillable.cmp(&a.fillable)
            .then_with(|| a.unpriced.total_cmp(&b.unpriced))
            .then_with(|| a.ask.total_cmp(&b.ask))
            .then_with(|| a.cost.total_cmp(&b.cost));
        match best.get(&key) { Some(b) if cmp(x, b) != Ordering::Less => {} _ => { best.insert(key, x.clone()); } }
    }
    let mut v: Vec<Quote> = best.into_values().collect();
    v.sort_by(|a, b| a.expiry_ms.cmp(&b.expiry_ms).then(a.floor_dist.total_cmp(&b.floor_dist)));
    v
}

/// P&L at expiry for underlying price `px`: (unprotected, protected with `q`), USD. The option
/// covers only what the best ask could fill (`q.unpriced` is left unprotected).
pub fn payoff(pos: &Position, q: Option<&Quote>, px: f64) -> (f64, f64) {
    let dir = if pos.side == Side::Buy { 1.0 } else { -1.0 };
    let raw = (px - pos.entry) * dir * pos.qty;
    let Some(q) = q else { return (raw, raw) };
    let intrinsic = if q.call { (px - q.strike).max(0.0) } else { (q.strike - px).max(0.0) };
    (raw, raw + intrinsic * (pos.qty - q.unpriced).max(0.0) - q.cost)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agg::Opt;

    fn chain(opts: &[(&str, f64, bool, f64, f64)]) -> Chain {
        let mut c = Chain::default();
        for (s, strike, call, ask, qty) in opts {
            c.opts.insert((*s).into(), Opt {
                has_info: true, expiry_ms: 10 * 86_400_000, strike: *strike, call: *call,
                ask: Some((*ask, *qty)), delta: if *call { 0.4 } else { -0.4 }, ..Default::default()
            });
        }
        c
    }

    #[test]
    fn long_buys_cheapest_put_and_caps_loss() {
        let mut chains = HashMap::new();
        chains.insert(Exchange::Bybit, chain(&[("BY-P95", 95.0, false, 2.0, 5.0), ("BY-C105", 105.0, true, 1.0, 5.0)]));
        chains.insert(Exchange::Okx, chain(&[("OKX-P95", 95.0, false, 1.8, 0.5), ("OKX-P70", 70.0, false, 0.1, 9.0)]));
        let pos = Position { side: Side::Buy, qty: 2.0, entry: 100.0, mark: 100.0 };
        let q = quotes(&chains, |e| if e == Exchange::Okx { 1.0 } else { 0.999 }, &pos, &Filter::default(), 0);
        // calls and the 70 strike (30% OTM) are excluded
        assert_eq!(q.len(), 2);
        // the OKX ask holds 0.5 of the 2: only that part is priced, the rest is flagged
        let okx = q.iter().find(|x| x.ex == Exchange::Okx).unwrap();
        assert!((okx.cost - 0.9).abs() < 1e-9);
        assert!(!okx.fillable);
        assert!((okx.unpriced - 1.5).abs() < 1e-9);
        // max loss at expiry: the underlying can go to 0 (mark x qty - strike x priced + premium)
        assert!((okx.max_loss - 153.4).abs() < 1e-9, "{}", okx.max_loss);
        assert!((okx.cost_apr - 0.018 * 36.5).abs() < 1e-9);
        // at expiry the protected loss never exceeds max_loss, and the unpriced part stays bare
        let (raw, hedged) = payoff(&pos, Some(okx), 50.0);
        assert_eq!(raw, -100.0);
        assert!((hedged + 78.4).abs() < 1e-9, "{hedged}");
        assert!((payoff(&pos, Some(okx), 0.0).1 + okx.max_loss).abs() < 1e-9);
        let (_, up) = payoff(&pos, Some(okx), 120.0);
        assert!((up - 39.1).abs() < 1e-9);
        // an ask that covers the size prices it all: no unpriced remainder, the strike caps the loss
        let by = q.iter().find(|x| x.ex == Exchange::Bybit).unwrap();
        assert!(by.fillable && by.unpriced == 0.0);
        assert!((by.cost - 3.996).abs() < 1e-9 && (by.max_loss - 13.996).abs() < 1e-9, "{by:?}");
        // full coverage outranks the cheaper partial ask
        let best = best_per_contract(&q);
        assert_eq!(best.len(), 1);
        assert_eq!(best[0].ex, Exchange::Bybit);
    }

    #[test]
    fn short_buys_calls() {
        let mut chains = HashMap::new();
        chains.insert(Exchange::Gate, chain(&[("G-C110", 110.0, true, 1.5, 9.0), ("G-P90", 90.0, false, 1.0, 9.0)]));
        let pos = Position { side: Side::Sell, qty: 1.0, entry: 100.0, mark: 100.0 };
        let q = quotes(&chains, |_| 1.0, &pos, &Filter::default(), 0);
        assert_eq!(q.len(), 1);
        assert!(q[0].call);
        assert!((q[0].max_loss - 11.5).abs() < 1e-9);
        assert!((q[0].breakeven.unwrap() - 98.5).abs() < 1e-9);
    }

    #[test]
    fn floor_and_max_loss_follow_the_mark_given() {
        let mut chains = HashMap::new();
        chains.insert(Exchange::Bybit, chain(&[("BY-P95", 95.0, false, 2.0, 5.0)]));
        let q = |mark| quotes(&chains, |_| 1.0, &Position { side: Side::Buy, qty: 2.0, entry: 100.0, mark }, &Filter::default(), 0).remove(0);
        let (a, b) = (q(100.0), q(99.8));
        assert!((a.floor_dist - 0.05).abs() < 1e-9 && (b.floor_dist - (1.0 - 95.0 / 99.8)).abs() < 1e-9);
        // max loss = (mark - strike) * qty + premium 4
        assert!((a.max_loss - 14.0).abs() < 1e-9 && (b.max_loss - 13.6).abs() < 1e-9);
    }

    #[test]
    fn best_per_contract_compares_unit_price_and_coverage() {
        let mut chains = HashMap::new();
        chains.insert(Exchange::Gate, chain(&[("G-P95", 95.0, false, 1.9, 0.5)]));
        chains.insert(Exchange::Okx, chain(&[("OK-P95", 95.0, false, 2.0, 0.5)]));
        chains.insert(Exchange::Bybit, chain(&[("BY-P95", 95.0, false, 2.0, 2.0)]));
        let pos = Position { side: Side::Buy, qty: 2.0, entry: 100.0, mark: 100.0 };
        let q = quotes(&chains, |_| 1.0, &pos, &Filter::default(), 0);

        // Gate's thin ask is cheaper per unit and has the smallest total premium, but covers only
        // a quarter of the position. Full coverage ranks first; Okx ties Bybit per unit, so Bybit
        // wins their tie by covering the requested size.
        assert!(q.iter().find(|x| x.ex == Exchange::Gate).unwrap().cost < q.iter().find(|x| x.ex == Exchange::Bybit).unwrap().cost);
        let best = best_per_contract(&q);
        assert_eq!(best.len(), 1);
        assert_eq!(best[0].ex, Exchange::Bybit);
        assert!(best[0].fillable);
        assert_eq!(best[0].unpriced, 0.0);
    }

    #[test]
    fn breakeven_uses_the_itm_branch_for_partial_fills_and_can_be_absent() {
        let pos = Position { side: Side::Buy, qty: 2.0, entry: 100.0, mark: 110.0 };

        let mut partial = HashMap::new();
        partial.insert(Exchange::Bybit, chain(&[("BY-P110", 110.0, false, 4.0, 0.5)]));
        let q = quotes(&partial, |_| 1.0, &pos, &Filter::default(), 0).remove(0);
        let be = q.breakeven.unwrap();
        assert!((be - 98.0).abs() < 1e-9, "{be}");
        assert!(be < q.strike, "the root is in the ITM put branch");
        assert!(payoff(&pos, Some(&q), be).1.abs() < 1e-9);

        let mut covered = HashMap::new();
        covered.insert(Exchange::Bybit, chain(&[("BY-P110", 110.0, false, 5.0, 2.0)]));
        let q = quotes(&covered, |_| 1.0, &pos, &Filter::default(), 0).remove(0);
        assert!(q.breakeven.is_none(), "the fully hedged ITM put has positive payoff at every nonnegative price");
    }
}
