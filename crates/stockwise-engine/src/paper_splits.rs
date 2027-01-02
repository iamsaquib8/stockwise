//! Splits, bonus issues and reverse splits of the shares in the paper account.
//!
//! Fills stay stored as they were made. `splits` has the last fill stored when a split was booked. Those up
//! to it that were made before the split are turned into new shares whenever the account is loaded. A split has one row, so
//! it cannot count twice, whatever program finds it again.

use crate::error::EngineError;
use crate::ledger::PortfolioLedger;
use crate::paper::{PaperBackplane, load_fills, load_waiting_from_conn, update_waiting};
use crate::sim::OpenOrder;
use crate::sizing::quantity_step;
use rusqlite::{Connection, OptionalExtension, params};
use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;
use stockwise_types::{
    Currency, Fill, InstrumentId, OrderType, Position, Price, Qty, Side, Split, SplitRatio,
};

/// An older program must not open the file: it would show and sell the old number of shares, and fill
/// orders that are for new ones.
pub(crate) const MIGRATE_TO_V7_SQL: &str = "
CREATE TABLE IF NOT EXISTS splits (
    instrument TEXT NOT NULL,
    ex_ns      INTEGER NOT NULL,
    new_shares INTEGER NOT NULL,
    old_shares INTEGER NOT NULL,
    after_fill INTEGER NOT NULL,
    PRIMARY KEY (instrument, ex_ns)
);
CREATE TABLE IF NOT EXISTS split_checks (
    instrument TEXT PRIMARY KEY,
    checked_ns INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS split_notes (
    instrument TEXT NOT NULL,
    ex_ns      INTEGER NOT NULL,
    PRIMARY KEY (instrument, ex_ns)
);
PRAGMA user_version = 7;
";

/// The newest price that came with the last answered look for splits, see [`PaperBackplane::note_look_price`]. A table
/// of its own, because `last_prices` counts for the daily loss. Older programs do not need it, so it is no new version.
const LOOK_PRICES_SQL: &str = "
CREATE TABLE IF NOT EXISTS split_look_prices (
    instrument TEXT PRIMARY KEY,
    price      TEXT NOT NULL,
    ts_ns      INTEGER NOT NULL
);
";

fn has_look_prices(conn: &Connection) -> Result<bool, EngineError> {
    let sql = "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'split_look_prices'";
    Ok(conn.query_row(sql, [], |_| Ok(())).optional()?.is_some())
}

/// The prices of [`PaperBackplane::note_look_price`], and when they were made.
pub(crate) fn look_prices(
    conn: &Connection,
) -> Result<BTreeMap<InstrumentId, (Price, i64)>, EngineError> {
    let mut all = BTreeMap::new();
    if !has_look_prices(conn)? {
        return Ok(all);
    }
    let mut stmt = conn.prepare_cached("SELECT instrument, price, ts_ns FROM split_look_prices")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        // One that cannot be read is only a missing help.
        let price = Decimal::from_str(&row.get::<_, String>(1)?).ok();
        if let Some(price) = price.and_then(|price| Price::try_new(price).ok()) {
            all.insert(row.get::<_, String>(0)?.parse()?, (price, row.get(2)?));
        }
    }
    Ok(all)
}

/// A venue can move a split by some days. Two of one share this close are one.
const SAME_SPLIT_NS: i64 = 10 * 86_400 * 1_000_000_000;

/// Sessions open on a quarter of an hour, and only then can a split take effect.
const QUARTER_NS: i64 = 15 * 60 * 1_000_000_000;

/// A stored fill: its id, what was traded, and the day it was booked on.
pub(crate) type StoredFill = (i64, Fill, i64);

struct Booked {
    ex_ns: i64,
    ratio: SplitRatio,
    after_fill: i64,
}

fn booked(conn: &Connection, instrument: &str) -> Result<Vec<Booked>, EngineError> {
    let mut stmt = conn.prepare_cached(
        "SELECT ex_ns, new_shares, old_shares, after_fill FROM splits
         WHERE instrument = ?1 ORDER BY ex_ns",
    )?;
    let rows = stmt.query_map([instrument], |r| {
        let sides: (i64, i64) = (r.get(1)?, r.get(2)?);
        Ok((r.get(0)?, sides, r.get(3)?))
    })?;
    let mut found = Vec::new();
    for row in rows {
        let (ex_ns, (new, old), after_fill) = row?;
        let ratio = SplitRatio::try_new(new.into(), old.into()).ok_or_else(|| {
            EngineError::InvalidParameter {
                name: "paper account",
                detail: format!("invalid stored split {new} for {old}"),
            }
        })?;
        found.push(Booked {
            ex_ns,
            ratio,
            after_fill,
        });
    }
    Ok(found)
}

/// See [`PaperBackplane::last_split`].
pub(crate) fn last_split(
    conn: &Connection,
    instrument: &InstrumentId,
) -> Result<Option<(i64, SplitRatio)>, EngineError> {
    let last = booked(conn, &instrument.canonical().to_string())?.pop();
    Ok(last.map(|split| (split.ex_ns, split.ratio)))
}

/// Whether two prices of a share are so far apart that a split can lie between them. A bonus issue of 1 for 5
/// makes 100 to 83. A smaller one values a holding wrong by little.
#[must_use]
pub fn price_jumped(before: Price, now: Price) -> bool {
    const FALL: Decimal = dec!(0.85);
    let (before, now) = (before.as_decimal(), now.as_decimal());
    let fell = |from: Decimal, to: Decimal| from.checked_mul(FALL).is_some_and(|least| to < least);
    fell(before, now) || fell(now, before)
}

/// The last price known of a holding, in the shares that are held: one that was `seen`, that of the last look, or
/// that of its last trade. An order that waited leaves only that one.
pub(crate) fn last_known(
    ledger: &PortfolioLedger,
    instrument: &InstrumentId,
    seen: Option<(Price, i64)>,
    looked: Option<(Price, i64)>,
) -> Option<(Price, i64)> {
    let traded = ledger.fills.iter().rfind(|f| f.instrument == *instrument);
    let traded = traded.map(|fill| (fill.fill_price, fill.ts_ns));
    let known = seen.into_iter().chain(looked).chain(traded);
    known.max_by_key(|(_, ts_ns)| *ts_ns)
}

/// How long after a split somebody can still hand in a price from before it that has no time.
const LEFT_OVER_NS: i64 = 5 * 24 * 3_600 * 1_000_000_000;

/// Whether a price made at `made_ns` is one of a share from before the `last` split that is booked.
pub(crate) fn is_of_old_share(made_ns: Option<i64>, last: Option<&(i64, SplitRatio)>) -> bool {
    made_ns
        .zip(last)
        .is_some_and(|(made_ns, (ex_ns, _))| made_ns < *ex_ns)
}

/// Shares of which it is not known whether they were split since the account was corrected last.
#[derive(Debug, Default)]
pub(crate) struct Unknown {
    /// With the last price from before the doubt, where the caller has one.
    shares: BTreeMap<InstrumentId, Option<Price>>,
    /// When all of them were looked up last. A price of a session that opened since then can be of new shares.
    looked_ns: Option<i64>,
}

impl Unknown {
    /// Whether the price `now`, made at `made_ns`, can be of other shares than the holding. It then values nothing.
    /// `seen` is the last price that the account noted, also from a look for splits. It can be an old one.
    pub(crate) fn is_of_other_shares(
        &self,
        instrument: &InstrumentId,
        (seen, now): (Option<Price>, Price),
        made_ns: Option<i64>,
        last: Option<&(i64, SplitRatio)>,
        now_ns: i64,
    ) -> bool {
        if is_of_old_share(made_ns, last) {
            return true;
        }
        let jumped = |before: Option<Price>| before.is_some_and(|p| price_jumped(p, now));
        if let Some(before) = self.shares.get(instrument) {
            return jumped(before.or(seen));
        }
        let quarter = |ns: i64| ns.div_euclid(QUARTER_NS);
        let opened_since = |looked_ns: i64| {
            !instrument.is_crypto_pair()
                && made_ns.is_some_and(|ns| quarter(ns) > quarter(looked_ns))
        };
        if self.looked_ns.is_some_and(opened_since) {
            return jumped(seen);
        }
        // Without a time: one of an old share fits again once it is restated.
        let is_left_over = |(ex_ns, ratio): &(i64, SplitRatio)| {
            let restated = ratio.price(now.as_decimal()).map(Price::try_new);
            (0..LEFT_OVER_NS).contains(&(now_ns - ex_ns))
                && jumped(seen)
                && restated.is_some_and(|new| {
                    new.is_ok_and(|new| !seen.is_none_or(|seen| price_jumped(seen, new)))
                })
        };
        made_ns.is_none() && last.is_some_and(is_left_over)
    }
}

/// [`last_split`] of every share that has one.
pub(crate) fn last_splits(
    conn: &Connection,
) -> Result<BTreeMap<InstrumentId, (i64, SplitRatio)>, EngineError> {
    let mut stmt = conn.prepare_cached("SELECT DISTINCT instrument FROM splits")?;
    let names = stmt.query_map([], |r| r.get::<_, String>(0))?;
    let mut all = BTreeMap::new();
    for name in names {
        let id: InstrumentId = name?.parse()?;
        if let Some(last) = last_split(conn, &id)? {
            all.insert(id, last);
        }
    }
    Ok(all)
}

/// What to tell somebody whose order was meant for the shares from before a split. `held` is what is held
/// after it.
#[must_use]
pub fn split_since(instrument: &InstrumentId, ratio: SplitRatio, held: Decimal) -> String {
    let id = instrument.to_string();
    format!(
        "{} was split {ratio} since you traded it. After the correction you hold {}",
        id.trim_start_matches("AUTO:"),
        held.normalize()
    )
}

/// Turn the fills from before each split into new shares, at the price of a new share.
///
/// Rounding goes by what is held after each fill, so that a position that was closed stays closed.
pub(crate) fn in_new_shares(
    conn: &Connection,
    fills: &mut Vec<StoredFill>,
) -> Result<(), EngineError> {
    in_shares_as_of(conn, fills, None)
}

/// Restate fills applying only booked splits with `ex_ns <= as_of_ns` (or all splits when `None`).
pub(crate) fn in_shares_as_of(
    conn: &Connection,
    fills: &mut Vec<StoredFill>,
    as_of_ns: Option<i64>,
) -> Result<(), EngineError> {
    let mut stmt = conn.prepare("SELECT DISTINCT instrument FROM splits")?;
    let split = stmt.query_map([], |r| r.get::<_, String>(0))?;
    for name in split {
        let name = name?;
        let instrument: InstrumentId = name.parse()?;
        for split in booked(conn, &name)? {
            if as_of_ns.is_some_and(|cutoff| split.ex_ns > cutoff) {
                continue;
            }
            let mut held = Decimal::ZERO;
            for (id, fill, _) in &mut *fills {
                let old = *id <= split.after_fill && fill.ts_ns < split.ex_ns;
                if !old || fill.instrument != instrument {
                    continue;
                }
                let overflow = || EngineError::Overflow("split quantity");
                let qty = fill.fill_qty.as_decimal();
                let paid = qty
                    .checked_mul(fill.fill_price.as_decimal())
                    .ok_or_else(overflow)?;
                let before = split.ratio.qty(held).ok_or_else(overflow)?;
                held = held
                    .checked_add(fill.side.sign() * qty)
                    .ok_or_else(overflow)?;
                let after = split.ratio.qty(held).ok_or_else(overflow)?;
                let qty = (after - before).abs();
                fill.fill_qty = Qty::new(qty);
                // Too little to be a share at all: dropped below.
                if !qty.is_zero() {
                    let price = paid.checked_div(qty).ok_or_else(overflow)?;
                    fill.fill_price = Price::try_new(price.normalize())?;
                }
            }
        }
    }
    fills.retain(|(_, fill, _)| !fill.fill_qty.is_zero());
    Ok(())
}

/// What became of a split that a venue names.
#[derive(Debug, Clone, PartialEq)]
pub enum SplitOutcome {
    /// It is booked already, has not come yet, or concerns nothing held or ordered.
    Nothing,
    /// The account was corrected.
    Booked(BookedSplit),
    /// Nothing was changed, and the user has to know why.
    Unclear(String),
}

/// A correction, for the user.
#[derive(Debug, Clone, PartialEq)]
pub struct BookedSplit {
    pub instrument: InstrumentId,
    pub ratio: SplitRatio,
    /// Quantity and average cost before and after, when something is held.
    pub held: Option<[(Decimal, Decimal); 2]>,
    /// Each order that waited, and what it is now. `None` for one that was cancelled.
    pub orders: Vec<(OpenOrder, Option<OpenOrder>)>,
}

fn short_name(instrument: &InstrumentId) -> String {
    let name = instrument.to_string();
    name.strip_prefix("AUTO:").unwrap_or(&name).to_string()
}

fn terms(order: &OpenOrder) -> String {
    let side = match order.side {
        Side::Buy => "buy",
        Side::Sell => "sell",
    };
    let price = match order.order_type {
        OrderType::Market => String::new(),
        OrderType::Limit { price } => format!(" at {price}"),
        OrderType::Stop { trigger } => format!(" from {trigger}"),
        OrderType::StopLimit { trigger, limit } => format!(" from {trigger} at {limit}"),
    };
    format!("{side} {}{price}", order.qty.as_decimal().normalize())
}

impl fmt::Display for BookedSplit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = if self.ratio.new_shares() < self.ratio.old_shares() {
            "a reverse split"
        } else {
            "a split or bonus issue"
        };
        let name = short_name(&self.instrument);
        write!(f, "{name} had {kind} of {}", self.ratio)?;
        if let Some([(old, old_cost), (new, new_cost)]) = self.held {
            let cost = |cost: Decimal| cost.round_dp(4).normalize();
            write!(
                f,
                ". You held {} at an average of {} and now hold {} at {}, for the same total cost",
                old.normalize(),
                cost(old_cost),
                new.normalize(),
                cost(new_cost)
            )?;
        }
        for (old, new) in &self.orders {
            write!(
                f,
                ". Waiting order {} ({}) ",
                old.client_order_id,
                terms(old)
            )?;
            match new {
                Some(new) => write!(f, "is now to {}", terms(new))?,
                None => f.write_str("was cancelled: it does not come to whole shares")?,
            }
        }
        Ok(())
    }
}

/// A share to look for splits of, see [`PaperBackplane::split_checks`].
#[derive(Debug, Clone, PartialEq)]
pub struct SplitCheck {
    pub instrument: InstrumentId,
    /// When the oldest of what is held was bought or the oldest waiting order was placed.
    pub since_ns: i64,
    /// Its last known price and when that was made.
    pub seen: Option<(Price, i64)>,
    /// The price of the last look, see [`PaperBackplane::note_look_price`].
    pub looked: Option<(Price, i64)>,
}

/// `order` for new shares. `None` when they are no whole number and `closes` is not set, because then
/// they are no part of a holding, which can be a fraction now.
fn corrected(order: &OpenOrder, ratio: SplitRatio, closes: bool) -> Option<OpenOrder> {
    let step = quantity_step(&order.instrument);
    let whole = |qty: Decimal| qty.checked_rem(step).is_some_and(|rest| rest.is_zero());
    let old = order.qty.as_decimal();
    let qty = ratio.qty(old)?;
    if qty.is_zero() || (whole(old) && !whole(qty) && !closes) {
        return None;
    }
    // Rounded so that the order never accepts a worse price than before.
    let way = match order.side {
        Side::Buy => RoundingStrategy::ToZero,
        Side::Sell => RoundingStrategy::AwayFromZero,
    };
    let price = |old: Price| {
        let new = ratio.price(old.as_decimal())?;
        Price::try_new(new.round_dp_with_strategy(6, way).normalize()).ok()
    };
    let order_type = match order.order_type {
        OrderType::Market => OrderType::Market,
        OrderType::Limit { price: limit } => OrderType::Limit {
            price: price(limit)?,
        },
        OrderType::Stop { trigger } => OrderType::Stop {
            trigger: price(trigger)?,
        },
        OrderType::StopLimit { trigger, limit } => OrderType::StopLimit {
            trigger: price(trigger)?,
            limit: price(limit)?,
        },
    };
    Some(OpenOrder {
        qty: Qty::new(qty),
        order_type,
        ..order.clone()
    })
}

/// Quantity and average cost of what is held.
fn held(position: Option<&Position>) -> Option<(Decimal, Decimal)> {
    let position = position?;
    Some((position.net_qty(), position.avg_unit_cost()?))
}

impl PaperBackplane {
    /// The shares to look for splits of: held or ordered, and not looked up since the last quarter of
    /// an hour. Those with a waiting order take turns with the others, and of both those looked up longest
    /// ago come first. So a look that runs out of time goes on elsewhere next time, and neither kind can
    /// take all of it.
    pub fn split_checks(&self, now_ns: i64) -> Result<Vec<SplitCheck>, EngineError> {
        let quarter = |ns: i64| ns.div_euclid(QUARTER_NS);
        self.checks_of(|_, checked| {
            checked.is_none_or(|checked| quarter(checked) != quarter(now_ns))
        })
    }

    /// The same for those of `instruments` that are held or ordered, whenever they were looked up last.
    pub fn split_checks_of(
        &self,
        instruments: &BTreeSet<InstrumentId>,
    ) -> Result<Vec<SplitCheck>, EngineError> {
        self.checks_of(|instrument, _| instruments.contains(instrument))
    }

    /// The checks for which `wanted` holds, given the share and what `split_checks` has for it.
    fn checks_of(
        &self,
        wanted: impl Fn(&InstrumentId, Option<i64>) -> bool,
    ) -> Result<Vec<SplitCheck>, EngineError> {
        let orders = self.open_orders()?;
        let mut checks = Vec::new();
        for (instrument, since_ns) in self.held_or_ordered()? {
            let checked: Option<i64> = self
                .connection()
                .query_row(
                    "SELECT checked_ns FROM split_checks WHERE instrument = ?1",
                    [instrument.canonical().to_string()],
                    |r| r.get(0),
                )
                .optional()?;
            if wanted(&instrument, checked) {
                let ordered = orders.iter().any(|o| o.instrument == instrument);
                let check = self.split_check(instrument, since_ns)?;
                // One without an answer was tried then, see [`Self::note_split_attempt`].
                checks.push((!ordered, checked.map(i64::saturating_abs), check));
            }
        }
        checks.sort_by_key(|(no_order, checked, _)| (*no_order, *checked));
        let mut turn = [0, 0];
        let mut turns = Vec::with_capacity(checks.len());
        for (no_order, _, check) in checks {
            let kind = usize::from(no_order);
            turns.push((turn[kind], no_order, check));
            turn[kind] += 1;
        }
        turns.sort_by_key(|(turn, no_order, _)| (*turn, *no_order));
        Ok(turns.into_iter().map(|(.., check)| check).collect())
    }

    /// The last split booked for `instrument`: when it took effect, and its ratio.
    pub fn last_split(
        &self,
        instrument: &InstrumentId,
    ) -> Result<Option<(i64, SplitRatio)>, EngineError> {
        last_split(self.connection(), instrument)
    }

    /// Say of which shares it is not known whether they were split, with the last price from before the doubt if
    /// there is one. While the price of one is far from that, it does not value the holding: orders that add risk
    /// in that currency wait or are refused.
    pub fn set_unknown_splits(&mut self, shares: BTreeMap<InstrumentId, Option<Price>>) {
        self.split_unknown.shares = shares;
    }

    /// [`Self::set_unknown_splits`] for one more share. [`Self::note_split_check`] takes it out again.
    pub fn set_split_unknown(&mut self, share: InstrumentId) {
        self.split_unknown.shares.entry(share).or_insert(None);
    }

    /// Holdings whose price in `marks` does not value them now, because it can be of other shares than are held: nobody
    /// knows whether they were split. Buys in their currency wait. The times of the prices are those said before.
    pub fn doubts(
        &self,
        marks: &BTreeMap<InstrumentId, Price>,
        now_ns: i64,
    ) -> Result<Vec<(InstrumentId, Currency)>, EngineError> {
        let splits = last_splits(self.connection())?;
        let mut doubts = Vec::new();
        for (instrument, position) in &self.ledger().positions {
            let Some(price) = marks.get(instrument) else {
                continue;
            };
            let check = self.split_check(instrument.clone(), 0)?;
            let seen = last_known(self.ledger(), instrument, check.seen, check.looked);
            let doubted = !position.net_qty().is_zero()
                && self.split_unknown.is_of_other_shares(
                    instrument,
                    (seen.map(|(price, _)| price), *price),
                    self.quote_times.get(instrument).copied(),
                    splits.get(instrument),
                    now_ns,
                );
            if doubted {
                doubts.push((instrument.clone(), position.currency));
            }
        }
        Ok(doubts)
    }

    /// Holdings of which it is not known whether they were split.
    #[must_use]
    pub fn unknown_holdings(&self) -> Vec<InstrumentId> {
        let held = |id: &&InstrumentId| {
            let position = self.ledger().position(id);
            position.is_some_and(|p| !p.net_qty().is_zero())
        };
        let unknown = self.split_unknown.shares.keys();
        unknown.filter(held).cloned().collect()
    }

    /// Remember the newest price that the venue gave when it was asked for splits of `instrument`, with an answer, and
    /// the session it is from. When a later look has no answer, a price is compared with it: without it a share that
    /// is only held is compared with what it cost, perhaps years ago.
    ///
    /// It has to be one of the shares that are held. Without `sure` it can be one of new shares, because the venue has
    /// restated its prices and names no split or no ratio. It then counts only when nothing newer than ten days is known.
    pub fn note_look_price(
        &self,
        instrument: &InstrumentId,
        (price, ts_ns): (Price, i64),
        sure: bool,
    ) -> Result<(), EngineError> {
        let conn = self.connection();
        conn.execute_batch(LOOK_PRICES_SQL)?;
        let name = instrument.canonical().to_string();
        let price = price.as_decimal().to_string();
        if !sure {
            let check = self.split_check(instrument.clone(), 0)?;
            let known = last_known(self.ledger(), instrument, check.seen, check.looked);
            if known.is_some_and(|(_, known_ns)| ts_ns.saturating_sub(known_ns) < SAME_SPLIT_NS) {
                return Ok(());
            }
        }
        conn.execute(
            "INSERT INTO split_look_prices (instrument, price, ts_ns) VALUES (?1, ?2, ?3)
             ON CONFLICT(instrument) DO UPDATE SET price = excluded.price, ts_ns = excluded.ts_ns
             WHERE excluded.ts_ns >= ts_ns",
            params![name, price, ts_ns],
        )?;
        Ok(())
    }

    /// Say that every share was looked up at `now_ns`, for a caller that asks for prices after that.
    pub fn set_looked_for_splits(&mut self, now_ns: i64) {
        self.split_unknown.looked_ns = Some(now_ns);
    }

    /// [`Self::last_split`] of every share that has one.
    pub fn last_splits(&self) -> Result<BTreeMap<InstrumentId, (i64, SplitRatio)>, EngineError> {
        last_splits(self.connection())
    }

    /// The check of one share, whenever it was looked up last. `None` when it is not held or ordered.
    pub fn split_check_of(
        &self,
        instrument: &InstrumentId,
    ) -> Result<Option<SplitCheck>, EngineError> {
        let since = self.held_or_ordered()?.remove(instrument);
        since
            .map(|since_ns| self.split_check(instrument.clone(), since_ns))
            .transpose()
    }

    fn split_check(
        &self,
        instrument: InstrumentId,
        since_ns: i64,
    ) -> Result<SplitCheck, EngineError> {
        let seen: Option<(String, i64)> = self
            .connection()
            .query_row(
                "SELECT price, ts_ns FROM last_prices WHERE instrument = ?1",
                [instrument.canonical().to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        // What is booked needs no other look.
        let last = booked(self.connection(), &instrument.canonical().to_string())?.pop();
        let since_ns = last.map_or(since_ns, |split| since_ns.max(split.ex_ns));
        let price = |raw: &str| Price::try_new(Decimal::from_str(raw).ok()?).ok();
        let looked = look_prices(self.connection())?.remove(&instrument);
        Ok(SplitCheck {
            instrument,
            since_ns,
            seen: seen.and_then(|(raw, ts_ns)| Some((price(&raw)?, ts_ns))),
            looked,
        })
    }

    /// Since when each share is held or ordered. Coins are not split.
    fn held_or_ordered(&self) -> Result<BTreeMap<InstrumentId, i64>, EngineError> {
        let lots = self.ledger().positions.values().flat_map(|p| {
            let open = p.lots.iter().filter(|lot| !lot.qty.is_zero());
            open.map(|lot| (p.instrument.clone(), lot.opened_ts_ns))
        });
        let orders = self.open_orders()?.into_iter();
        let orders = orders.map(|o| (o.instrument, o.placed_ns));
        let mut since = BTreeMap::new();
        for (instrument, ts_ns) in lots.chain(orders) {
            if !instrument.is_crypto_pair() {
                let first = since.entry(instrument).or_insert(ts_ns);
                *first = ts_ns.min(*first);
            }
        }
        Ok(since)
    }

    /// Remember that `instrument` was looked up.
    pub fn note_split_check(
        &mut self,
        instrument: &InstrumentId,
        now_ns: i64,
    ) -> Result<(), EngineError> {
        self.save_split_look(instrument, now_ns)?;
        self.split_unknown.shares.remove(instrument);
        Ok(())
    }

    fn save_split_look(
        &self,
        instrument: &InstrumentId,
        checked_ns: i64,
    ) -> Result<(), EngineError> {
        self.connection().execute(
            "INSERT INTO split_checks (instrument, checked_ns) VALUES (?1, ?2)
             ON CONFLICT(instrument) DO UPDATE SET checked_ns = excluded.checked_ns",
            params![instrument.canonical().to_string(), checked_ns],
        )?;
        Ok(())
    }

    /// Remember that a look for `instrument` gave no answer. It stays due, and others come first. The time is
    /// saved below zero, which is no quarter of an hour of today, also for an older version.
    pub fn note_split_attempt(
        &self,
        instrument: &InstrumentId,
        now_ns: i64,
    ) -> Result<(), EngineError> {
        self.save_split_look(instrument, -now_ns)
    }

    /// Show the waiting orders of `instrument` no price from before `from_ns`, because the venue has
    /// restated those.
    pub fn hide_prices_before(
        &self,
        instrument: &InstrumentId,
        from_ns: i64,
    ) -> Result<(), EngineError> {
        let name = instrument.canonical().to_string();
        hide_prices_before(self.connection(), &name, from_ns)
    }

    /// Correct what is held and ordered for `split`. Call it once a price of a new share is known and
    /// before that price is used.
    ///
    /// What was held when the split took effect becomes new shares at the same total cost. Later fills
    /// were in new shares already. Orders from before it are corrected, or cancelled when they do not
    /// come to whole shares, and then see only prices from after it.
    pub fn book_split(&mut self, split: &Split, now_ns: i64) -> Result<SplitOutcome, EngineError> {
        if split.ex_ns > now_ns {
            return Ok(SplitOutcome::Nothing);
        }
        let instrument = split.instrument.clone();
        let name = instrument.canonical().to_string();
        let mut outcome = SplitOutcome::Nothing;
        let done = self.with_current(|conn, ledger| {
            let own: Vec<_> = load_fills(conn)?
                .into_iter()
                .filter(|(_, fill, _)| fill.instrument == instrument)
                .collect();
            let after_fill = own.last().map_or(0, |(id, ..)| *id);
            let held_then = own
                .iter()
                .filter(|(_, fill, _)| fill.ts_ns < split.ex_ns)
                .try_fold(Decimal::ZERO, |sum, (_, fill, _)| {
                    sum.checked_add(fill.side.sign() * fill.fill_qty.as_decimal())
                })
                .ok_or(EngineError::Overflow("position quantity"))?;
            let mut orders: Vec<_> = load_waiting_from_conn(conn, ledger)?
                .into_iter()
                .map(|(waiting, _)| waiting)
                .filter(|w| w.order.instrument == instrument && w.order.placed_ns < split.ex_ns)
                .collect();
            let near = booked(conn, &name)?
                .into_iter()
                .find(|b| b.ex_ns.abs_diff(split.ex_ns) < SAME_SPLIT_NS.unsigned_abs());
            if (held_then.is_zero() && orders.is_empty())
                || near.as_ref().is_some_and(|b| Some(b.ratio) == split.ratio)
            {
                return Ok(());
            }
            let ratio = match (split.ratio, near) {
                (Some(ratio), None) => ratio,
                (said, near) => {
                    if said.is_none() {
                        // Earlier prices are restated for it, whatever it was.
                        hide_prices_before(conn, &name, split.ex_ns)?;
                    }
                    let known = conn.execute(
                        "INSERT OR IGNORE INTO split_notes (instrument, ex_ns) VALUES (?1, ?2)",
                        params![name, split.ex_ns],
                    )? == 0;
                    // Repeated for some days, and then no more.
                    if !known || now_ns - split.ex_ns < SAME_SPLIT_NS {
                        outcome = SplitOutcome::Unclear(unclear(&instrument, said, near));
                    }
                    return Ok(());
                }
            };

            conn.execute(
                "INSERT INTO splits (instrument, ex_ns, new_shares, old_shares, after_fill)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    name,
                    split.ex_ns,
                    ratio.new_shares(),
                    ratio.old_shares(),
                    after_fill
                ],
            )?;
            let mut changes = Vec::new();
            for waiting in &mut orders {
                let old = waiting.order.clone();
                let new = corrected(&old, ratio, waiting.closes_only);
                match &new {
                    Some(new) => {
                        waiting.order = new.clone();
                        waiting.eligible_ns = waiting.eligible_ns.max(split.ex_ns);
                        let size = waiting.cost_model.size.take();
                        waiting.cost_model.size = size.and_then(|size| size.after_split(ratio));
                        update_waiting(conn, waiting)?;
                    }
                    None => {
                        conn.execute(
                            "UPDATE orders SET status = 'cancelled' WHERE client_order_id = ?1",
                            [&old.client_order_id],
                        )?;
                    }
                }
                changes.push((old, new));
            }
            correct_last_price(conn, &name, split.ex_ns, ratio)?;
            if has_look_prices(conn)? {
                // The look that found this split gives a new one.
                conn.execute(
                    "DELETE FROM split_look_prices WHERE instrument = ?1",
                    [&name],
                )?;
            }
            // The next price says what the day began at. Until then the loss since the purchase counts.
            conn.execute("DELETE FROM day_start WHERE instrument = ?1", [&name])?;
            outcome = SplitOutcome::Booked(BookedSplit {
                instrument: instrument.clone(),
                ratio,
                held: held(ledger.position(&instrument)).map(|before| [before, before]),
                orders: changes,
            });
            Ok(())
        });
        done?;
        if let SplitOutcome::Booked(booked) = &mut outcome {
            let after = held(self.ledger().position(&booked.instrument));
            booked.held = booked
                .held
                .zip(after)
                .map(|([before, _], after)| [before, after]);
            for (order, _) in booked.orders.iter().filter(|(_, new)| new.is_none()) {
                self.tell_cancelled(order);
            }
        }
        Ok(outcome)
    }
}

fn hide_prices_before(conn: &Connection, name: &str, from_ns: i64) -> Result<(), EngineError> {
    // One without a time is from an older program, and sees only prices from when it is loaded on.
    conn.execute(
        "UPDATE orders SET eligible_ns = max(eligible_ns, ?2)
         WHERE instrument = ?1 AND status IN ('open', 'accepted') AND ts_ns < ?2",
        params![name, from_ns],
    )?;
    Ok(())
}

fn unclear(instrument: &InstrumentId, said: Option<SplitRatio>, near: Option<Booked>) -> String {
    let name = short_name(instrument);
    match (said, near) {
        (Some(said), Some(near)) => format!(
            "{name} was corrected for a split of {}, and the price feed now names one of {said} around the \
             same day, so nothing was changed. Check the position",
            near.ratio
        ),
        _ => format!(
            "the price feed names a split of {name} without a clear ratio, so nothing was changed. If it is a \
             split and no spin-off, the position shows a profit or loss that never happened"
        ),
    }
}

/// Restate the last known price, from which the next day's loss is counted.
fn correct_last_price(
    conn: &Connection,
    name: &str,
    ex_ns: i64,
    ratio: SplitRatio,
) -> Result<(), EngineError> {
    let old: Option<String> = conn
        .query_row(
            "SELECT price FROM last_prices WHERE instrument = ?1 AND ts_ns < ?2",
            params![name, ex_ns],
            |r| r.get(0),
        )
        .optional()?;
    let new = old.and_then(|raw| ratio.price(Decimal::from_str(&raw).ok()?));
    if let Some(new) = new {
        conn.execute(
            "UPDATE last_prices SET price = ?2 WHERE instrument = ?1",
            params![name, new.to_string()],
        )?;
    }
    Ok(())
}
