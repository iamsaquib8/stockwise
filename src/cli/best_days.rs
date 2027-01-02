//! How far each paper strategy is below its best day, for `max_drawdown_pct`.
//!
//! The money of a strategy is what the account had before its first trade, with what its own trades have made
//! since, open positions at their price, and the dividends of its own shares. So another strategy or an order by
//! hand does not count. The
//! highest value at a close is in the file `best-days.json` beside the paper account, because it cannot be worked
//! out again later.

use crate::cli::error::bail_invalid;
use crate::cli::own_dividends::{own_part, paid_since};
use crate::cli::pause::Pause;
use crate::cli::run_compare::worth_before;
use crate::cli::run_days::{change_file, read_file};
use anyhow::Result;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::path::{Path, PathBuf};
use stockwise_engine::{BestDay, LossLimit, PaperDividendRecord, PortfolioLedger, StoppedBuying};
use stockwise_types::{Currency, InstrumentId, Price, StartingCash};
use stockwise_venues::history::DAY_NS;

const FORMAT: u32 = 1;
const WHAT: &str = "how much each strategy had on its best day";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Kept {
    best: BestDay,
    /// The first order of the strategy that filled. Another account has another one.
    first_order: String,
    /// The end of the last pause by the limit that `best` knows of. After a later one it begins anew.
    #[serde(default)]
    resumed_ns: i64,
    /// Dividends of others are not in `best`. An older version counted them.
    #[serde(default)]
    own_dividends: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct Saved {
    format: u32,
    /// By the name of the strategy and the code of the currency.
    strategies: BTreeMap<String, BTreeMap<String, Kept>>,
}

impl Default for Saved {
    fn default() -> Self {
        Self {
            format: FORMAT,
            strategies: BTreeMap::new(),
        }
    }
}

/// The money of a strategy in one currency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OwnMoney {
    /// Before its first trade, and when that was.
    pub(super) start: Decimal,
    first_ns: i64,
    first_order: String,
    pub(super) value: Decimal,
    /// When the dividends since then were booked, and how much of each others got.
    others: Vec<(i64, Decimal)>,
}

impl OwnMoney {
    /// The value of `best`, which an older version saw, without the dividends of others.
    fn without_others(&self, best: &BestDay) -> Decimal {
        // The start counts as a best day, and had everything in it that was booked until somebody looked.
        if best.at_ns == self.first_ns {
            return self.start;
        }
        let day = |ns: i64| ns.div_euclid(DAY_NS);
        let until = self.others.iter();
        let until = until.filter(|(booked_ns, _)| day(*booked_ns) <= day(best.at_ns));
        best.value - until.map(|(_, cash)| cash).sum::<Decimal>()
    }
}

/// The money of a strategy in each currency it has traded in; `own` says which orders are its own. A currency is left out
/// while a share in it has no price in `prices`; those shares are the second value.
pub(super) fn own_money(
    ledger: &PortfolioLedger,
    paid: &[PaperDividendRecord],
    own: impl Fn(&str) -> bool,
    prices: &BTreeMap<InstrumentId, Price>,
) -> Result<(BTreeMap<Currency, OwnMoney>, Vec<InstrumentId>)> {
    #[derive(Default)]
    struct Share {
        own: Decimal,
        all: Decimal,
        currency: Option<Currency>,
    }
    let mut shares: BTreeMap<InstrumentId, Share> = BTreeMap::new();
    let mut money: BTreeMap<Currency, OwnMoney> = BTreeMap::new();
    for fill in &ledger.fills {
        let currency = fill.fee.currency;
        let qty = fill.side.sign() * fill.fill_qty.as_decimal();
        let share = shares.entry(fill.instrument.canonical()).or_default();
        let price = fill.fill_price.as_decimal();
        share.all += qty;
        if own(&fill.client_order_id) {
            let now = match money.entry(currency) {
                Entry::Occupied(known) => known.into_mut(),
                Entry::Vacant(new) => {
                    let worth =
                        worth_before(ledger, &StartingCash::default(), currency, fill.ts_ns)?;
                    let start = worth - paid_since(paid, currency, fill.ts_ns)?;
                    new.insert(OwnMoney {
                        start,
                        first_ns: fill.ts_ns,
                        first_order: fill.client_order_id.clone(),
                        value: start,
                        others: Vec::new(),
                    })
                }
            };
            // A strategy sells all that the account holds. What it had not bought itself is not its money.
            let traded = qty.max(-share.own);
            now.value -= traded * price + fill.fee.amount;
            share.own += traded;
            share.currency = Some(currency);
        } else if share.all < share.own {
            // Somebody else sold shares of the strategy: it got that price for them.
            let sold = share.own - share.all.max(Decimal::ZERO);
            share.own -= sold;
            if let Some(money) = share.currency.and_then(|code| money.get_mut(&code)) {
                money.value += sold * price;
            }
        }
    }
    for one in paid {
        let Some(money) = money.get_mut(&one.currency) else {
            continue;
        };
        // What was there before its first trade is in its start.
        if one.ex_ns.max(one.booked_ns) >= money.first_ns {
            let part = own_part(one, &ledger.fills, &own)?;
            money.value += part;
            money.others.push((one.booked_ns, one.cash - part));
        }
    }
    let price = |id: &InstrumentId| {
        let found = prices.iter().find(|(known, _)| known.canonical() == *id);
        found.map(|(_, price)| price.as_decimal())
    };
    let mut unpriced = Vec::new();
    for (id, share) in shares.iter().filter(|(_, share)| !share.own.is_zero()) {
        let Some(currency) = share.currency else {
            continue;
        };
        match (price(id), money.get_mut(&currency)) {
            (Some(price), Some(money)) => money.value += share.own * price,
            // Another share has taken the currency out already.
            (Some(_), None) => {}
            (None, _) => unpriced.push((id.clone(), currency)),
        }
    }
    for (_, currency) in &unpriced {
        money.remove(currency);
    }
    Ok((money, unpriced.into_iter().map(|(id, _)| id).collect()))
}

/// The file with the best days.
#[derive(Debug, Clone)]
pub(super) struct BestDays(PathBuf);

impl BestDays {
    /// Those of the paper account `account`.
    pub(super) fn beside(account: &Path) -> Self {
        Self(account.with_file_name("best-days.json"))
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }

    /// Why the best days are not known. A missing file is none: each strategy begins with what it had at its start.
    pub(super) fn problem(&self) -> Option<String> {
        let saved = read_file::<Saved>(&self.0, WHAT).and_then(|saved| known(&saved));
        saved.err().map(|why| format!("{why:#}"))
    }

    /// Take in the `money` of `strategy` at a close. Returns when its limit is reached. `pauses` are all of
    /// this strategy: when the user let it go on after the limit, the best day begins anew.
    pub(super) fn see(
        &self,
        strategy: &str,
        limit: LossLimit,
        money: &BTreeMap<Currency, OwnMoney>,
        pauses: &[Pause],
        at_ns: i64,
    ) -> Result<Option<StoppedBuying>> {
        let by_limit = pauses.iter().filter(|pause| pause.limit.is_some());
        let resumed_ns = by_limit.filter_map(|pause| pause.to_ns).max().unwrap_or(0);
        change_file(&self.0, WHAT, |saved: &mut Saved| {
            known(saved)?;
            let mut stopped = None;
            let kept = saved.strategies.entry(strategy.trim().into()).or_default();
            for (currency, now) in money {
                let begin = |value, at_ns| Kept {
                    best: BestDay { value, at_ns },
                    first_order: now.first_order.clone(),
                    resumed_ns,
                    own_dividends: true,
                };
                let kept = kept
                    .entry(currency.code().to_string())
                    .or_insert_with(|| begin(now.start, now.first_ns));
                if kept.first_order != now.first_order {
                    *kept = begin(now.start, now.first_ns);
                } else if resumed_ns > kept.resumed_ns {
                    *kept = begin(now.value, at_ns);
                }
                if !kept.own_dividends {
                    kept.best.value = now.without_others(&kept.best);
                    kept.own_dividends = true;
                }
                let lost = kept.best.see(now.value, at_ns);
                if lost >= limit.pct {
                    stopped.get_or_insert(StoppedBuying {
                        at_ns,
                        best_at_ns: kept.best.at_ns,
                        lost_pct: lost.round_dp(2).normalize(),
                        limit_pct: limit.pct.normalize(),
                    });
                }
            }
            Ok(stopped)
        })
    }
}

fn known(saved: &Saved) -> Result<()> {
    if saved.format > FORMAT {
        bail_invalid!(
            "the list of best days has format {}, but this version reads up to {FORMAT}; update stockwise",
            saved.format
        );
    }
    Ok(())
}

#[cfg(test)]
#[path = "best_days_tests.rs"]
mod tests;
