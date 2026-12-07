//! Depth data layer: every exchange feed is normalized into `Msg` and sent over one channel.
pub mod agg;
pub mod alias;
pub mod db;
pub mod demo;
pub mod l3;
pub mod algo;
pub mod algoscan;
pub mod ex;
pub mod hunter;
pub mod insure;
pub mod poly;
pub mod quant;
pub mod risk;
pub mod route;
pub mod sys;
pub mod trade;
pub mod ws;

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub enum Exchange { Binance, Bybit, Bitget, Okx, Mexc, Coinbase, Kraken, Gate, Hyperliquid, Lighter, Deribit, Bitfinex, Bitstamp }

impl Exchange {
    pub const ALL: [Exchange; 13] = [Self::Binance, Self::Bybit, Self::Bitget, Self::Okx, Self::Mexc,
        Self::Coinbase, Self::Kraken, Self::Gate, Self::Hyperliquid, Self::Lighter, Self::Deribit, Self::Bitfinex, Self::Bitstamp];
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|e| format!("{e:?}").eq_ignore_ascii_case(s))
    }
}

/// Margin shares the spot order book; it only adds borrow rates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Market { Spot, Margin, Perp, Option }

impl Market {
    pub fn parse(s: &str) -> Option<Self> {
        [Self::Spot, Self::Margin, Self::Perp, Self::Option].into_iter().find(|m| format!("{m:?}").eq_ignore_ascii_case(s))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub enum Side { Buy, Sell }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LsKind { Accounts, TopAccounts, TopPositions, TakerVolume }

#[derive(Clone, Debug)]
pub enum Event {
    /// side = aggressor
    Trade { px: f64, qty: f64, side: Side },
    /// snapshot=true replaces the whole book; qty 0 deletes a level
    Book { snapshot: bool, bids: Vec<(f64, f64)>, asks: Vec<(f64, f64)> },
    Bbo { bid: f64, bid_qty: f64, ask: f64, ask_qty: f64 },
    /// perp: mark/index/funding; option: mark + underlying index.
    /// `funding` is always the rate PER HOUR (venue rate / its funding interval in hours),
    /// so venues with 1h, 4h and 8h intervals are directly comparable.
    Mark { mark: f64, index: Option<f64>, funding: Option<f64>, next_funding_ms: Option<i64> },
    /// option: forward / underlying price for this contract's expiry, when the venue publishes it.
    /// Venues without it get a put-call-parity forward computed in `agg`.
    Forward { px: f64 },
    /// oi in base units; oi_usd only when the exchange provides it
    OpenInterest { oi: f64, oi_usd: Option<f64> },
    /// side = liquidation order side; Sell means a long was liquidated
    Liquidation { px: f64, qty: f64, side: Side },
    /// ratio = long/short; long_pct in 0..1
    LongShort { kind: LsKind, ratio: f64, long_pct: Option<f64> },
    Greeks { mark_iv: f64, bid_iv: Option<f64>, ask_iv: Option<f64>, delta: f64, gamma: f64, vega: f64, theta: f64 },
    /// option contract metadata from the exchange instrument list
    OptionInfo { underlying: String, expiry_ms: i64, strike: f64, call: bool },
    /// annualized borrow rate
    BorrowRate { asset: String, apr: f64 },
    /// the book levels just sent in `Book`, with how many orders rest on each (OKX): L3 inference
    Counts { snapshot: bool, bids: Vec<(f64, f64, u32)>, asks: Vec<(f64, f64, u32)> },
    /// the venue's best resting orders with ids, a full replacement of the top of each side (exact L3)
    Orders { bids: Vec<l3::Resting>, asks: Vec<l3::Resting> },
    /// a trade against the resting order `id` (its maker side)
    OrderFill { id: u64, qty: f64 },
}

impl Event {
    pub fn kind(&self) -> &'static str {
        match self {
            Event::Trade { .. } => "trade", Event::Book { .. } => "book", Event::Bbo { .. } => "bbo",
            Event::Mark { .. } => "mark", Event::OpenInterest { .. } => "oi", Event::Liquidation { .. } => "liq",
            Event::LongShort { .. } => "ls", Event::Greeks { .. } => "greeks", Event::OptionInfo { .. } => "optinfo",
            Event::BorrowRate { .. } => "borrow", Event::Forward { .. } => "forward",
            Event::Counts { .. } => "counts", Event::Orders { .. } => "orders", Event::OrderFill { .. } => "orderfill",
        }
    }

    /// Boundary check for connector data: no non-finite number enters the channel. A required
    /// field that is not finite discards the event; an optional one becomes None; book levels
    /// keep only their finite entries (one bad level must not lose the whole snapshot).
    fn sanitized(self) -> Option<Event> {
        let fin = |x: f64| x.is_finite().then_some(x);
        let clean = |mut lv: Vec<(f64, f64)>| {
            if !lv.iter().all(|(p, q)| p.is_finite() && q.is_finite()) { lv.retain(|(p, q)| p.is_finite() && q.is_finite()); }
            lv
        };
        Some(match self {
            Event::Trade { px, qty, side } => Event::Trade { px: fin(px)?, qty: fin(qty)?, side },
            Event::Book { snapshot, bids, asks } => Event::Book { snapshot, bids: clean(bids), asks: clean(asks) },
            Event::Bbo { bid, bid_qty, ask, ask_qty } => Event::Bbo { bid: fin(bid)?, bid_qty: fin(bid_qty)?, ask: fin(ask)?, ask_qty: fin(ask_qty)? },
            Event::Mark { mark, index, funding, next_funding_ms } => Event::Mark { mark: fin(mark)?, index: index.and_then(fin), funding: funding.and_then(fin), next_funding_ms },
            Event::Forward { px } => Event::Forward { px: fin(px)? },
            Event::OpenInterest { oi, oi_usd } => Event::OpenInterest { oi: fin(oi)?, oi_usd: oi_usd.and_then(fin) },
            Event::Liquidation { px, qty, side } => Event::Liquidation { px: fin(px)?, qty: fin(qty)?, side },
            Event::LongShort { kind, ratio, long_pct } => Event::LongShort { kind, ratio: fin(ratio)?, long_pct: long_pct.and_then(fin) },
            Event::Greeks { mark_iv, bid_iv, ask_iv, delta, gamma, vega, theta } => Event::Greeks {
                mark_iv: fin(mark_iv)?, bid_iv: bid_iv.and_then(fin), ask_iv: ask_iv.and_then(fin),
                delta: fin(delta)?, gamma: fin(gamma)?, vega: fin(vega)?, theta: fin(theta)? },
            Event::OptionInfo { underlying, expiry_ms, strike, call } => Event::OptionInfo { underlying, expiry_ms, strike: fin(strike)?, call },
            Event::BorrowRate { asset, apr } => Event::BorrowRate { asset, apr: fin(apr)? },
            Event::Counts { snapshot, mut bids, mut asks } => {
                for lv in [&mut bids, &mut asks] { lv.retain(|(p, q, _)| p.is_finite() && q.is_finite()); }
                Event::Counts { snapshot, bids, asks }
            }
            Event::Orders { mut bids, mut asks } => {
                // a valid order is kept even with a malformed `initial` (its own size stands in)
                for lv in [&mut bids, &mut asks] {
                    lv.retain(|o| o.px.is_finite() && o.qty.is_finite());
                    for o in lv { if !o.initial.is_finite() { o.initial = o.qty; } }
                }
                Event::Orders { bids, asks }
            }
            Event::OrderFill { id, qty } => Event::OrderFill { id, qty: fin(qty)? },
        })
    }
}

#[derive(Clone, Debug)]
pub struct Msg {
    pub ex: Exchange,
    pub market: Market,
    /// exchange-native symbol
    pub symbol: Arc<str>,
    /// exchange timestamp in ms, local time if the exchange gives none
    pub ts: i64,
    pub recv: i64,
    pub ev: Event,
}

/// One historical candle. Sizes in base units.
#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Kline {
    /// open time, ms
    pub t: i64,
    pub o: f64, pub h: f64, pub l: f64, pub c: f64,
    pub vol: f64,
    /// aggressor-buy volume, when the venue's candles carry it (e.g. Binance taker buy volume)
    pub buy: Option<f64>,
}

/// Recent history fetched over REST at startup to seed the chart, ascending by time.
/// Every field may be empty when the venue has no such endpoint.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct History {
    /// one-minute candles
    pub klines: Vec<Kline>,
    /// open interest in base units
    pub oi: Vec<(i64, f64)>,
    /// HOURLY funding rate, at each settlement (or sample) time
    pub funding: Vec<(i64, f64)>,
    /// accounts long/short ratio
    pub long_short: Vec<(i64, f64)>,
    /// (t, aggressor buy, aggressor sell) in base units, for venues whose candles lack the split
    pub taker: Vec<(i64, f64, f64)>,
}

/// subscription; for options only `base` (the underlying) is used
#[derive(Clone, Debug)]
pub struct Sub { pub market: Market, pub base: String, pub quote: String }

/// The one channel every connector feeds. Bounding it was evaluated and DEFERRED: the consumer
/// is a tight drain loop, and a bounded channel would either block the socket tasks (backpressure
/// into the venue connections, stalled heartbeats) or silently drop market data. The buffers that
/// could grow without bound are capped at their source instead (depth diffs, ws frames,
/// `Agg::pending`).
pub type Tx = tokio::sync::mpsc::UnboundedSender<Msg>;

pub fn now_ms() -> i64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64 }

/// exchanges often encode numbers as strings
pub fn num(v: &serde_json::Value) -> f64 {
    match v { serde_json::Value::String(s) => s.parse().unwrap_or(f64::NAN), v => v.as_f64().unwrap_or(f64::NAN) }
}
pub fn opt_num(v: &serde_json::Value) -> Option<f64> { let x = num(v); x.is_finite().then_some(x) }
/// parses [[px, qty, ...], ...]; object-shaped levels are handled by the caller.
/// Malformed rows (`num` gives NaN) are dropped instead of entering the book.
pub fn levels(v: &serde_json::Value) -> Vec<(f64, f64)> {
    v.as_array().map(|a| a.iter().filter_map(|l| {
        let (p, q) = (num(&l[0]), num(&l[1]));
        (p.is_finite() && q.is_finite()).then_some((p, q))
    }).collect()).unwrap_or_default()
}

/// builds and sends `Msg`; each connector owns one
#[derive(Clone)]
pub struct Emit { pub ex: Exchange, pub market: Market, pub tx: Tx }
impl Emit {
    pub fn send(&self, symbol: &str, ts: i64, ev: Event) {
        let Some(ev) = ev.sanitized() else { return };
        let recv = now_ms();
        let _ = self.tx.send(Msg { ex: self.ex, market: self.market, symbol: symbol.into(), ts: if ts > 0 { ts } else { recv }, recv, ev });
    }
}

/// One side of a book as a sorted array with the best level last: bids by ascending price, asks by descending.
/// Updates land near the touch, so an insert or a removal moves a few levels at the end and the touch is the last
/// element. Was a BTreeMap: its node allocations and pointer walks cost more per update, at about twice the bytes per level.
#[derive(Default, Clone)]
struct BookSide<const BID: bool>(Vec<(f64, f64)>);

impl<const BID: bool> BookSide<BID> {
    /// the sort key: ascending toward the best price
    fn key(p: f64) -> f64 { if BID { p } else { -p } }
    fn find(&self, p: f64) -> Result<usize, usize> { self.0.binary_search_by(|l| Self::key(l.0).total_cmp(&Self::key(p))) }
    /// qty > 0 sets the level, else removes it; the qty it had (0 when absent).
    /// Non-finite (or non-positive) prices and non-finite quantities are ignored: `total_cmp`
    /// would otherwise sort NaN as the best price.
    fn set(&mut self, p: f64, q: f64) -> f64 {
        if !(p.is_finite() && p > 0.0 && q.is_finite()) { return 0.0; }
        match self.find(p) {
            Ok(i) => { let was = self.0[i].1; if q > 0.0 { self.0[i].1 = q } else { self.0.remove(i); } was }
            Err(i) => { if q > 0.0 { self.0.insert(i, (p, q)) } 0.0 }
        }
    }
    fn get(&self, p: f64) -> f64 { p.is_finite().then(|| self.find(p).map_or(0.0, |i| self.0[i].1)).unwrap_or(0.0) }
    fn best(&self) -> Option<(f64, f64)> { self.0.last().copied() }
    /// a snapshot: these levels (qty > 0) and no others; best first (what venues send) is copied in one pass
    fn replace(&mut self, lv: &[(f64, f64)]) {
        self.0.clear();
        if lv.windows(2).all(|w| Self::key(w[0].0).total_cmp(&Self::key(w[1].0)).is_gt()) {
            self.0.extend(lv.iter().rev().filter(|l| l.0.is_finite() && l.0 > 0.0 && l.1.is_finite() && l.1 > 0.0));
        } else {
            for &(p, q) in lv { self.set(p, q); }
        }
    }
}

/// local order book fed by Event::Book
#[derive(Default, Clone)]
pub struct Book { bids: BookSide<true>, asks: BookSide<false> }

impl Book {
    pub fn apply(&mut self, snapshot: bool, bids: &[(f64, f64)], asks: &[(f64, f64)]) {
        if snapshot { self.bids.replace(bids); self.asks.replace(asks); return }
        for &(p, q) in bids { self.bids.set(p, q); }
        for &(p, q) in asks { self.asks.set(p, q); }
    }
    /// Size resting at exactly `px` on one side (0 when absent).
    pub fn qty_at(&self, bid: bool, px: f64) -> f64 { if bid { self.bids.get(px) } else { self.asks.get(px) } }
    pub fn best_bid(&self) -> Option<(f64, f64)> { self.bids.best() }
    pub fn best_ask(&self) -> Option<(f64, f64)> { self.asks.best() }
    pub fn depth(&self) -> (usize, usize) { (self.bids.0.len(), self.asks.0.len()) }
    pub fn bids(&self) -> impl Iterator<Item = (f64, f64)> + '_ { self.bids.0.iter().rev().copied() }
    pub fn asks(&self) -> impl Iterator<Item = (f64, f64)> + '_ { self.asks.0.iter().rev().copied() }
}

/// "2026-10-06T09:44:54.387165186Z" -> unix ms (UTC only); 0 if malformed
pub fn iso_ms(s: &str) -> i64 {
    let n = |a: usize, b: usize| s.get(a..b).and_then(|x| x.parse::<i64>().ok());
    let (Some(y), Some(m), Some(d), Some(hh), Some(mm), Some(ss)) = (n(0, 4), n(5, 7), n(8, 10), n(11, 13), n(14, 16), n(17, 19)) else { return 0 };
    let ms = s.get(19..).and_then(|f| f.strip_prefix('.')).map(|f| {
        let digits: String = f.chars().take_while(|c| c.is_ascii_digit()).chain("000".chars()).take(3).collect();
        digits.parse::<i64>().unwrap_or(0)
    }).unwrap_or(0);
    // days from civil (H. Hinnant)
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let days = era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468;
    ((days * 24 + hh) * 60 + mm) * 60_000 + ss * 1000 + ms
}

/// Sorts, dedups and forward-fills minutes without trades (o=h=l=c=previous close, vol 0) up to
/// `end` (open time of the current minute), keeping the last `n`. Venues omit empty candles.
pub fn continuous(k: Vec<Kline>, end: i64, n: usize) -> Vec<Kline> { continuous_tf(k, end, n, 1) }

/// `continuous` for `tf`-minute candles: `end` is the open time of the current candle.
pub fn continuous_tf(mut k: Vec<Kline>, end: i64, n: usize, tf: u32) -> Vec<Kline> {
    let step = tf as i64 * 60_000;
    k.sort_by_key(|x| x.t);
    k.dedup_by_key(|x| x.t);
    let flat = |p: Kline| Kline { t: p.t + step, o: p.c, h: p.c, l: p.c, c: p.c, vol: 0.0, buy: p.buy.map(|_| 0.0) };
    let mut out: Vec<Kline> = Vec::with_capacity(n);
    for x in k.into_iter().filter(|x| x.t <= end) {
        while let Some(p) = out.last().copied().filter(|p| p.t + step < x.t) { out.push(flat(p)) }
        out.push(x);
    }
    while let Some(p) = out.last().copied().filter(|p| p.t + step <= end) { out.push(flat(p)) }
    out.drain(..out.len().saturating_sub(n));
    out
}

/// open time of the current minute and of the first of the last `minutes`, in ms
pub fn window(minutes: usize) -> (i64, i64) { window_tf(1, minutes) }

/// open time of the current `tf`-minute candle and of the first of the last `bars` candles, in ms
/// (candles aligned to UTC multiples of `tf`, which is how every venue buckets 1m..4h)
pub fn window_tf(tf: u32, bars: usize) -> (i64, i64) { window_tf_until(tf, bars, None) }

/// `window_tf` ending at the candle containing `end_ms` (None = now): the page before a loaded one.
pub fn window_tf_until(tf: u32, bars: usize, end_ms: Option<i64>) -> (i64, i64) {
    let step = tf as i64 * 60_000;
    let end = end_ms.unwrap_or_else(now_ms) / step * step;
    (end - (bars.max(1) as i64 - 1) * step, end)
}

/// Candles kept per cached timeframe above 1m (1m keeps `agg::BAR_CAP`).
pub const TF_CAP: usize = 5000;
pub fn bar_cap(tf: u32) -> usize { if tf <= 1 { agg::BAR_CAP } else { TF_CAP } }

impl History {
    /// Cache blob: MessagePack (7 days of 1m bars are ~3x smaller than JSON); `decode` also reads the JSON of older versions.
    pub fn encode(&self) -> Option<Vec<u8>> { rmp_serde::to_vec(self).ok() }
    pub fn decode(b: &[u8]) -> Option<History> { rmp_serde::from_slice(b).ok().or_else(|| serde_json::from_slice(b).ok()) }

    /// Recorded open interest (`db::oi_get`, oldest first) fills what the venue's own series lacks:
    /// before its first point, after its last and across holes wider than `gap` ms. The venue's
    /// points always win.
    pub fn fill_oi(&mut self, rec: &[(i64, f64)], gap: i64) {
        let v = &self.oi;
        let add: Vec<_> = rec.iter().copied().filter(|&(t, _)| {
            let i = v.partition_point(|p| p.0 <= t);
            !(i > 0 && (v[i - 1].0 == t || (i < v.len() && v[i].0 - v[i - 1].0 <= gap)))
        }).collect();
        self.oi.extend(add);
        self.oi.sort_by_key(|p| p.0);
    }

    /// `self` (older, e.g. from the local cache) updated with `newer` (a fresh fetch): rows are
    /// merged by time with the newer value winning, then trimmed to the last `bars` candles.
    /// A hole between the two (the venue could not reach back to the cache's tip) leaves `newer` alone.
    pub fn merge(mut self, newer: History, bars: usize, tf: u32) -> History {
        let step = tf as i64 * 60_000;
        if let (Some(a), Some(b)) = (self.klines.last(), newer.klines.first()) { if b.t > a.t + step { return newer; } }
        fn m<T: Copy>(a: &mut Vec<T>, b: Vec<T>, t: impl Fn(&T) -> i64) {
            let cut = b.first().map(&t).unwrap_or(i64::MAX);
            a.retain(|x| t(x) < cut);
            a.extend(b);
        }
        m(&mut self.klines, newer.klines, |k| k.t);
        m(&mut self.oi, newer.oi, |x| x.0);
        m(&mut self.funding, newer.funding, |x| x.0);
        m(&mut self.long_short, newer.long_short, |x| x.0);
        m(&mut self.taker, newer.taker, |x| x.0);
        self.klines.drain(..self.klines.len().saturating_sub(bars));
        // side series keep one step before the first candle so it starts covered
        let start = self.klines.first().map(|k| k.t - tf as i64 * 60_000 * 8).unwrap_or(i64::MIN);
        let keep = |v: &mut Vec<(i64, f64)>| { let i = v.iter().rposition(|x| x.0 <= start).unwrap_or(0); v.drain(..i); };
        keep(&mut self.oi); keep(&mut self.funding); keep(&mut self.long_short);
        if let Some(i) = self.taker.iter().rposition(|x| x.0 <= start) { self.taker.drain(..i); }
        self
    }
}

/// Candle periods the chart offers, in minutes.
pub const TIMEFRAMES: [u32; 5] = [1, 5, 15, 60, 240];

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn continuous_fills_gaps_and_tail() {
        let k = |t: i64, c: f64| Kline { t: t * 60_000, o: c, h: c, l: c, c, vol: 1.0, buy: None };
        let out = continuous(vec![k(3, 3.0), k(1, 1.0), k(1, 1.0)], 5 * 60_000, 4);
        assert_eq!(out.iter().map(|x| (x.t / 60_000, x.c, x.vol)).collect::<Vec<_>>(),
            vec![(2, 1.0, 0.0), (3, 3.0, 1.0), (4, 3.0, 0.0), (5, 3.0, 0.0)]);
        let h = |t: i64| Kline { t: t * 3_600_000, o: 1.0, h: 1.0, l: 1.0, c: 1.0, vol: 1.0, buy: None };
        let out = continuous_tf(vec![h(1), h(4)], 5 * 3_600_000, 10, 60);
        assert_eq!(out.iter().map(|x| x.t / 3_600_000).collect::<Vec<_>>(), vec![1, 2, 3, 4, 5]);
    }
    #[test]
    fn iso_ms_parses_utc() {
        assert_eq!(iso_ms("1970-01-01T00:00:00Z"), 0);
        assert_eq!(iso_ms("2026-10-06T09:44:54.387165186Z"), 1791279894387);
        assert_eq!(iso_ms("2024-02-29T23:59:59.5Z"), 1709251199500);
        assert_eq!(iso_ms("garbage"), 0);
    }
    #[test]
    fn history_merge_prefers_newer_and_trims() {
        let k = |i: i64, c: f64| Kline { t: i * 60_000, o: c, h: c, l: c, c, vol: 1.0, buy: None };
        let old = History { klines: (0..5).map(|i| k(i, 1.0)).collect(), oi: vec![(0, 1.0), (3 * 60_000, 3.0)], ..Default::default() };
        let new = History { klines: (4..7).map(|i| k(i, 2.0)).collect(), oi: vec![(4 * 60_000, 4.0)], ..Default::default() };
        let h = old.merge(new, 5, 1);
        assert_eq!(h.klines.iter().map(|x| (x.t / 60_000, x.c)).collect::<Vec<_>>(), vec![(2, 1.0), (3, 1.0), (4, 2.0), (5, 2.0), (6, 2.0)]);
        assert_eq!(h.oi.last(), Some(&(4 * 60_000, 4.0)));
    }

    #[test]
    fn history_merge_keeps_old_rows_under_a_larger_cap_and_drops_a_stale_cache() {
        let k = |i: i64, c: f64| Kline { t: i * 60_000, o: c, h: c, l: c, c, vol: 1.0, buy: None };
        let old = History { klines: (0..5).map(|i| k(i, 1.0)).collect(), ..Default::default() };
        let new = History { klines: (4..7).map(|i| k(i, 2.0)).collect(), ..Default::default() };
        // the cap exceeds both inputs: nothing is trimmed, the overlap takes the newer value
        let h = old.clone().merge(new.clone(), 100, 1);
        assert_eq!(h.klines.iter().map(|x| (x.t / 60_000, x.c)).collect::<Vec<_>>(), vec![(0, 1.0), (1, 1.0), (2, 1.0), (3, 1.0), (4, 2.0), (5, 2.0), (6, 2.0)]);
        // a hole between the cache tip and the fetch (the venue could not reach back): the fetch stands alone
        let far = History { klines: (9..12).map(|i| k(i, 3.0)).collect(), ..Default::default() };
        assert_eq!(old.clone().merge(far, 100, 1).klines.iter().map(|x| x.t / 60_000).collect::<Vec<_>>(), vec![9, 10, 11]);
        // adjacent (no overlap, no hole) still merges
        let next = History { klines: (5..8).map(|i| k(i, 3.0)).collect(), ..Default::default() };
        assert_eq!(old.merge(next, 100, 1).klines.len(), 8);
    }

    #[test]
    fn recorded_oi_fills_gaps_and_never_overrides_the_venue() {
        const M: i64 = 60_000;
        let rec: Vec<_> = [(0, 9.0), (5, 9.0), (10, 9.0), (15, 9.0), (30, 7.0), (35, 7.0), (55, 7.0), (60, 9.0), (70, 8.0), (75, 8.0)].iter().map(|&(m, x)| (m * M, x)).collect();
        // the venue serves 10..20 and 60..65, a 40 minute hole between; gaps over 15 minutes are holes
        let venue = vec![(10 * M, 1.0), (15 * M, 2.0), (20 * M, 3.0), (60 * M, 4.0), (65 * M, 5.0)];
        let mut h = History { oi: venue.clone(), ..Default::default() };
        h.fill_oi(&rec, 15 * M);
        assert_eq!(h.oi.iter().map(|&(t, x)| (t / M, x)).collect::<Vec<_>>(),
            vec![(0, 9.0), (5, 9.0), (10, 1.0), (15, 2.0), (20, 3.0), (30, 7.0), (35, 7.0), (55, 7.0), (60, 4.0), (65, 5.0), (70, 8.0), (75, 8.0)]);
        // a venue with no OI history gets the whole recording; no recording changes nothing
        let mut none = History::default();
        none.fill_oi(&rec, 15 * M);
        assert_eq!(none.oi, rec);
        let mut same = History { oi: venue.clone(), ..Default::default() };
        same.fill_oi(&[], 15 * M);
        assert_eq!(same.oi, venue);
    }

    #[test]
    fn window_tf_until_aligns_end() {
        // 2026-01-01T10:07:30Z; a 15m window ending in the candle containing it
        let t = 1_767_262_050_000;
        let (start, end) = window_tf_until(15, 4, Some(t));
        assert_eq!(end % 900_000, 0);
        assert!(end <= t && t < end + 900_000);
        assert_eq!(end - start, 3 * 900_000);
        let (s, e) = window_tf(15, 4);
        assert_eq!((e - s, e % 900_000), (3 * 900_000, 0));
        assert_eq!(bar_cap(1), agg::BAR_CAP);
        assert_eq!(bar_cap(60), TF_CAP);
    }

    #[test]
    fn history_blob_is_msgpack_and_reads_old_json() {
        let k = |i: i64| Kline { t: 1_767_262_000_000 + i * 60_000, o: 67123.456789, h: 67200.123456, l: 67001.987654, c: 67150.314159, vol: 31.271828, buy: (i % 2 == 0).then_some(12.345678) };
        let h = History { klines: (0..50).map(k).collect(), oi: vec![(0, 5.0)], funding: vec![(0, 1e-5)], long_short: vec![(0, 1.2)], taker: vec![(0, 1.0, 2.0)] };
        let b = h.encode().unwrap();
        let json = serde_json::to_vec(&h).unwrap();
        assert!(b.len() * 3 < json.len() * 2, "{} vs {}", b.len(), json.len());
        for blob in [&b, &json] {
            let back = History::decode(blob).unwrap();
            assert_eq!((back.klines.len(), back.klines[3].buy, back.oi, back.taker), (50, None, vec![(0, 5.0)], vec![(0, 1.0, 2.0)]));
        }
        assert!(History::decode(b"garbage").is_none());
    }

    #[test]
    fn book_snapshot_then_delta() {
        let mut b = Book::default();
        b.apply(true, &[(100.0, 1.0), (99.0, 2.0)], &[(101.0, 1.0)]);
        b.apply(false, &[(100.0, 0.0), (99.5, 3.0)], &[(100.5, 1.0)]);
        assert_eq!(b.best_bid(), Some((99.5, 3.0)));
        assert_eq!(b.best_ask(), Some((100.5, 1.0)));
        b.apply(true, &[(1.0, 1.0)], &[]);
        assert_eq!(b.depth(), (1, 0));
    }

    #[test]
    fn book_sides_sorted_best_last() {
        let mut b = Book::default();
        b.apply(true, &[(99.0, 2.0), (100.0, 1.0), (98.0, 0.0), (99.0, 5.0)], &[(103.0, 1.0), (101.0, 4.0), (102.0, 2.0)]);
        assert_eq!(b.bids().collect::<Vec<_>>(), [(100.0, 1.0), (99.0, 5.0)]);
        assert_eq!(b.asks().collect::<Vec<_>>(), [(101.0, 4.0), (102.0, 2.0), (103.0, 1.0)]);
        b.apply(true, &[(100.0, 1.0), (99.0, 2.0), (97.0, 3.0)], &[(101.0, 1.0), (104.0, 2.0)]); // best first: one pass
        assert_eq!(b.bids().collect::<Vec<_>>(), [(100.0, 1.0), (99.0, 2.0), (97.0, 3.0)]);
        b.apply(false, &[(99.0, 0.0), (98.0, 7.0), (50.0, 0.0)], &[(101.0, 0.0), (100.5, 9.0)]);
        assert_eq!(b.bids().collect::<Vec<_>>(), [(100.0, 1.0), (98.0, 7.0), (97.0, 3.0)]);
        assert_eq!(b.asks().collect::<Vec<_>>(), [(100.5, 9.0), (104.0, 2.0)]);
        assert_eq!((b.qty_at(true, 98.0), b.qty_at(true, 99.0), b.qty_at(false, 104.0)), (7.0, 0.0, 2.0));
        assert_eq!(b.bids.set(100.0, 0.0), 1.0);
        assert_eq!(b.best_bid(), Some((98.0, 7.0)));
        assert_eq!(b.depth(), (2, 2));
    }

    #[test]
    fn book_drops_non_finite_levels() {
        let mut b = Book::default();
        b.apply(true, &[(f64::NAN, 1.0), (100.0, f64::NAN), (99.0, 2.0)], &[(f64::INFINITY, 1.0), (101.0, 1.0)]);
        assert_eq!(b.depth(), (1, 1));
        assert_eq!((b.best_bid(), b.best_ask()), (Some((99.0, 2.0)), Some((101.0, 1.0))));
        // a NaN delta cannot insert, delete or change a level
        b.apply(false, &[(99.0, f64::NAN), (f64::NAN, 5.0)], &[(101.0, f64::NAN)]);
        assert_eq!((b.best_bid(), b.best_ask(), b.qty_at(true, 99.0)), (Some((99.0, 2.0)), Some((101.0, 1.0)), 2.0));
        // ... nor can a NaN level in a snapshot
        b.apply(true, &[(f64::NAN, 1.0), (98.0, 3.0)], &[(f64::NAN, 1.0), (102.0, 4.0)]);
        assert_eq!(b.bids().collect::<Vec<_>>(), [(98.0, 3.0)]);
        assert_eq!(b.asks().collect::<Vec<_>>(), [(102.0, 4.0)]);
    }

    #[test]
    fn levels_drop_malformed_rows() {
        let v = serde_json::json!([["100.5", "2"], [null, 1], ["101", "bad"], [102.0, 3.0]]);
        assert_eq!(levels(&v), vec![(100.5, 2.0), (102.0, 3.0)]);
        assert!(levels(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn emit_rejects_non_finite_events() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let e = Emit { ex: Exchange::Binance, market: Market::Spot, tx };
        e.send("X", 1, Event::Trade { px: f64::NAN, qty: 1.0, side: Side::Buy });
        e.send("X", 1, Event::Bbo { bid: f64::NAN, bid_qty: 1.0, ask: 101.0, ask_qty: 1.0 });
        e.send("X", 1, Event::Book { snapshot: true, bids: vec![(f64::NAN, 1.0), (99.0, 2.0)], asks: vec![(101.0, 1.0)] });
        e.send("X", 1, Event::Mark { mark: 100.0, index: Some(f64::NAN), funding: Some(f64::NAN), next_funding_ms: None });
        e.send("X", 1, Event::Trade { px: 100.0, qty: 1.0, side: Side::Buy });
        match rx.try_recv().unwrap().ev {
            Event::Book { bids, .. } => assert_eq!(bids, vec![(99.0, 2.0)]),
            _ => panic!("expected book"),
        }
        match rx.try_recv().unwrap().ev {
            Event::Mark { mark, index, funding, next_funding_ms } => assert_eq!((mark, index, funding, next_funding_ms), (100.0, None, None, None)),
            _ => panic!("expected mark"),
        }
        assert!(matches!(rx.try_recv().unwrap().ev, Event::Trade { px, .. } if px == 100.0));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn orders_and_counts_keep_the_valid_levels() {
        let order = |id: u64, px: f64, qty: f64, initial: f64| crate::l3::Resting { id, px, qty, initial, seq: 0 };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let e = Emit { ex: Exchange::Lighter, market: Market::Perp, tx };
        e.send("X", 1, Event::Orders {
            bids: vec![order(1, f64::NAN, 2.0, 2.0), order(2, 100.0, 3.0, f64::NAN)],
            asks: vec![order(3, 101.0, f64::INFINITY, 1.0), order(4, 102.0, 1.0, 1.0)],
        });
        e.send("X", 1, Event::Counts {
            snapshot: true,
            bids: vec![(f64::NAN, 1.0, 1), (99.0, 2.0, 3)],
            asks: vec![(101.0, f64::NAN, 2), (102.0, 1.0, 1)],
        });
        match rx.try_recv().unwrap().ev {
            Event::Orders { bids, asks } => {
                // the malformed sibling is dropped, the valid one stays (and a NaN initial falls back to qty)
                assert_eq!(bids.len(), 1);
                assert_eq!((bids[0].id, bids[0].px, bids[0].qty, bids[0].initial), (2, 100.0, 3.0, 3.0));
                assert_eq!(asks.len(), 1);
                assert_eq!((asks[0].id, asks[0].px), (4, 102.0));
            }
            _ => panic!("expected orders"),
        }
        match rx.try_recv().unwrap().ev {
            Event::Counts { bids, asks, .. } => {
                assert_eq!(bids, vec![(99.0, 2.0, 3)]);
                assert_eq!(asks, vec![(102.0, 1.0, 1)]);
            }
            _ => panic!("expected counts"),
        }
        assert!(rx.try_recv().is_err());
    }
}
