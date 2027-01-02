//! `stockwise holdings sync`: read-only broker holdings sync into `holdings/<broker>.json`.
//!
//! Works against any [`BrokerPortfolio`] implementation so Groww can plug into the exact same
//! preview, diff, and atomic save path as Zerodha.

use super::super::OutputFormat;
use super::super::error::bail_invalid;
use super::{
    Broker, FORMAT, Holding, LeftOut, Snapshot, agreed, alone, day, folder, load, outcome,
    snapshot_path, trades, write_json,
};
use anyhow::{Context, Result};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;
use stockwise_venues::{
    BrokerHolding, BrokerPortfolio, OsKeyring, ZerodhaCredentials, ZerodhaVenue, load_credentials,
};

/// Map a broker holding row into a Yahoo-style saved symbol (`INFY.NS` / `INFY.BO`).
fn qualified_symbol(exchange: &str, symbol: &str) -> Option<String> {
    let suffix = match exchange.trim().to_ascii_uppercase().as_str() {
        "NSE" => "NS",
        "BSE" => "BO",
        _ => return None,
    };
    let clean = symbol.trim().to_ascii_uppercase();
    (!clean.is_empty()).then(|| format!("{clean}.{suffix}"))
}

/// Convert [`BrokerHolding`] rows from any [`BrokerPortfolio`] into a saved [`Snapshot`].
///
/// No Yahoo ISIN round-trip is performed when the broker supplies `symbol`, `exchange`, and `isin`.
pub(super) fn holdings_to_snapshot(
    broker: Broker,
    rows: &[BrokerHolding],
    as_of: NaiveDate,
) -> Snapshot {
    let mut holdings = Vec::new();
    let mut left_out = Vec::new();
    for row in rows {
        let total_qty = row.total_qty();
        if total_qty.is_zero() {
            continue;
        }
        let isin = row.isin.clone().unwrap_or_default();
        let Some(symbol) = qualified_symbol(&row.exchange, &row.symbol) else {
            left_out.push(LeftOut {
                isin,
                name: row.symbol.clone(),
                quantity: total_qty,
                reason: format!("exchange `{}` is not NSE or BSE", row.exchange),
            });
            continue;
        };
        let Some(average_price) = row.avg_price.filter(|p| *p > Decimal::ZERO) else {
            left_out.push(LeftOut {
                isin,
                name: row.symbol.clone(),
                quantity: total_qty,
                reason: "the broker did not report an average buy price".into(),
            });
            continue;
        };
        holdings.push(Holding {
            isin,
            symbol,
            name: row.symbol.clone(),
            quantity: total_qty,
            average_price,
        });
    }
    holdings.sort_by(|a, b| a.symbol.cmp(&b.symbol));
    left_out.sort_by(|a, b| a.name.cmp(&b.name));
    Snapshot {
        format: FORMAT,
        broker,
        as_of: Some(as_of),
        holdings,
        left_out,
    }
}

/// A quantity or average-price change between a saved snapshot and a freshly fetched one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct HoldingChange {
    pub symbol: String,
    pub old_qty: Decimal,
    pub new_qty: Decimal,
    pub old_avg_price: Decimal,
    pub new_avg_price: Decimal,
}

/// Diff between an existing `holdings/<broker>.json` snapshot and a newly fetched one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(super) struct SnapshotDiff {
    pub added: Vec<Holding>,
    pub removed: Vec<Holding>,
    pub changed: Vec<HoldingChange>,
}

impl SnapshotDiff {
    #[must_use]
    pub(super) fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }
}

/// Compute an exact-`Decimal` diff between `old` and `new` snapshots keyed by symbol.
#[must_use]
pub(super) fn diff_snapshots(old: Option<&Snapshot>, new: &Snapshot) -> SnapshotDiff {
    let old_map: BTreeMap<&str, &Holding> = old
        .into_iter()
        .flat_map(|s| s.holdings.iter())
        .map(|h| (h.symbol.as_str(), h))
        .collect();
    let new_map: BTreeMap<&str, &Holding> = new
        .holdings
        .iter()
        .map(|h| (h.symbol.as_str(), h))
        .collect();

    let mut diff = SnapshotDiff::default();
    for (sym, new_h) in &new_map {
        match old_map.get(sym) {
            None => diff.added.push((*new_h).clone()),
            Some(old_h)
                if old_h.quantity != new_h.quantity
                    || old_h.average_price != new_h.average_price =>
            {
                diff.changed.push(HoldingChange {
                    symbol: (*sym).to_string(),
                    old_qty: old_h.quantity,
                    new_qty: new_h.quantity,
                    old_avg_price: old_h.average_price,
                    new_avg_price: new_h.average_price,
                });
            }
            Some(_) => {}
        }
    }
    for (sym, old_h) in &old_map {
        if !new_map.contains_key(sym) {
            diff.removed.push((*old_h).clone());
        }
    }
    diff
}

fn format_preview(
    broker_name: &str,
    new: &Snapshot,
    old: Option<&Snapshot>,
    diff: &SnapshotDiff,
) -> String {
    let mut out = format!(
        "{broker_name} holdings sync {}\n{:<14} {:>12} {:>14} {:>16}  ISIN",
        day(new.as_of),
        "SYMBOL",
        "QTY",
        "AVG PRICE",
        "COST"
    );
    let mut total = Some(Decimal::ZERO);
    for h in &new.holdings {
        let cost = h.quantity.checked_mul(h.average_price);
        total = total.zip(cost).and_then(|(s, c)| s.checked_add(c));
        out += &format!(
            "\n{:<14} {:>12} {:>14} {:>16}  {}",
            h.symbol,
            h.quantity.normalize(),
            h.average_price.normalize(),
            cost.map_or_else(|| "n/a".into(), |c| format!("{:.2}", c.round_dp(2))),
            h.isin,
        );
    }
    if let Some(total) = total {
        out += &format!(
            "\n{} shares, bought for {:.2} INR before charges",
            new.holdings.len(),
            total.round_dp(2)
        );
    }
    for l in &new.left_out {
        out += &format!(
            "\nLeft out: {} of {} ({}): {}",
            l.quantity.normalize(),
            l.name,
            l.isin,
            l.reason
        );
    }
    if let Some(old) = old {
        out += &format!("\n\nDiff against saved snapshot {}:", day(old.as_of));
        if diff.is_empty() {
            out += "\n  No quantity or price changes.";
        } else {
            for h in &diff.added {
                out += &format!(
                    "\n  + {}  qty {} @ {}",
                    h.symbol,
                    h.quantity.normalize(),
                    h.average_price.normalize()
                );
            }
            for h in &diff.removed {
                out += &format!("\n  - {}  (was qty {})", h.symbol, h.quantity.normalize());
            }
            for c in &diff.changed {
                out += &format!(
                    "\n  ~ {}  qty {} -> {}, avg {} -> {}",
                    c.symbol,
                    c.old_qty.normalize(),
                    c.new_qty.normalize(),
                    c.old_avg_price.normalize(),
                    c.new_avg_price.normalize(),
                );
            }
        }
    }
    out
}

/// Sync holdings from any [`BrokerPortfolio`] into `folder/<broker>.json`.
pub(super) async fn sync_with_portfolio(
    portfolio: &dyn BrokerPortfolio,
    broker: Broker,
    folder: &Path,
    as_of: NaiveDate,
    yes: bool,
    format: OutputFormat,
) -> Result<(Snapshot, SnapshotDiff, bool)> {
    let rows = portfolio
        .fetch_holdings()
        .await
        .with_context(|| format!("failed fetching holdings from {}", portfolio.name()))?;
    let new = holdings_to_snapshot(broker, &rows, as_of);
    let old = load(folder, broker)?;
    let diff = diff_snapshots(old.as_ref(), &new);
    let changed = old.as_ref() != Some(&new);
    let path = snapshot_path(folder, broker);

    if format == OutputFormat::Human {
        println!(
            "{}",
            format_preview(portfolio.name(), &new, old.as_ref(), &diff)
        );
    }
    let save_now = changed
        && agreed(
            format,
            yes,
            &format!("Save {} holdings in {}?", portfolio.name(), path.display()),
        )?;
    if save_now {
        alone(folder, || write_json(&path, &new))?;
    }
    if format == OutputFormat::Human {
        println!("{}", outcome(changed, save_now, &path));
    } else if format == OutputFormat::Json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "broker": broker,
                "source": portfolio.id(),
                "as_of": new.as_of,
                "saved": save_now,
                "changed": changed,
                "path": path,
                "holdings": new.holdings,
                "left_out": new.left_out,
                "diff": diff,
            }))?
        );
    }
    Ok((new, diff, save_now))
}

/// Execute `stockwise holdings sync --broker <BROKER>`.
pub(super) async fn run(broker: Broker, yes: bool, format: OutputFormat) -> Result<()> {
    let portfolio: Box<dyn BrokerPortfolio> = match broker {
        Broker::Zerodha => {
            let creds: ZerodhaCredentials = load_credentials("zerodha", &OsKeyring).context(
                "no Zerodha login in OS keyring; run `stockwise venue login zerodha --exchange`",
            )?;
            Box::new(ZerodhaVenue::new(creds)?)
        }
        other => bail_invalid!(
            "`stockwise holdings sync` is not yet supported for `{}`; use `stockwise holdings import`",
            other.id()
        ),
    };
    let today = trades::india(chrono::Utc::now().timestamp_nanos_opt().unwrap_or(i64::MAX));
    let dir = folder()?;
    sync_with_portfolio(portfolio.as_ref(), broker, &dir, today, yes, format).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use rust_decimal_macros::dec;
    use stockwise_venues::VenueError;

    struct FakePortfolio(Vec<BrokerHolding>);

    #[async_trait]
    impl BrokerPortfolio for FakePortfolio {
        fn id(&self) -> &str {
            "zerodha"
        }
        fn name(&self) -> &str {
            "Zerodha"
        }
        async fn fetch_holdings(&self) -> Result<Vec<BrokerHolding>, VenueError> {
            Ok(self.0.clone())
        }
    }

    #[tokio::test]
    async fn sync_saves_snapshot_computes_diff_and_skips_yahoo() {
        let dir = std::env::temp_dir().join(format!("stockwise-sync-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let day1 = NaiveDate::from_ymd_opt(2027, 1, 2).unwrap();
        let day2 = NaiveDate::from_ymd_opt(2027, 1, 3).unwrap();

        let p1 = FakePortfolio(vec![
            BrokerHolding {
                symbol: "INFY".into(),
                exchange: "NSE".into(),
                isin: Some("INE009A01021".into()),
                qty: dec!(10),
                t1_qty: dec!(2),
                collateral_qty: dec!(0),
                avg_price: Some(dec!(1450.50)),
                last_price: Some(dec!(1500.00)),
            },
            BrokerHolding {
                symbol: "500325".into(),
                exchange: "BSE".into(),
                isin: Some("INE002A01018".into()),
                qty: dec!(1),
                t1_qty: dec!(0),
                collateral_qty: dec!(0),
                avg_price: None,
                last_price: Some(dec!(1300)),
            },
        ]);

        let (snap1, _, saved1) =
            sync_with_portfolio(&p1, Broker::Zerodha, &dir, day1, true, OutputFormat::Csv)
                .await
                .unwrap();
        assert!(saved1);
        assert_eq!(snap1.holdings.len(), 1);
        assert_eq!(snap1.holdings[0].symbol, "INFY.NS");
        assert_eq!(snap1.holdings[0].quantity, dec!(12));
        assert_eq!(snap1.holdings[0].isin, "INE009A01021");
        assert_eq!(snap1.left_out.len(), 1);

        let p2 = FakePortfolio(vec![
            BrokerHolding {
                symbol: "INFY".into(),
                exchange: "NSE".into(),
                isin: Some("INE009A01021".into()),
                qty: dec!(15),
                t1_qty: dec!(0),
                collateral_qty: dec!(0),
                avg_price: Some(dec!(1460.00)),
                last_price: Some(dec!(1510.00)),
            },
            BrokerHolding {
                symbol: "TCS".into(),
                exchange: "NSE".into(),
                isin: Some("INE467B01029".into()),
                qty: dec!(3),
                t1_qty: dec!(0),
                collateral_qty: dec!(0),
                avg_price: Some(dec!(3900.25)),
                last_price: Some(dec!(4000.00)),
            },
        ]);

        let (_snap2, diff, saved2) =
            sync_with_portfolio(&p2, Broker::Zerodha, &dir, day2, true, OutputFormat::Csv)
                .await
                .unwrap();
        assert!(saved2);
        assert_eq!(diff.added.len(), 1);
        assert_eq!(diff.added[0].symbol, "TCS.NS");
        assert_eq!(diff.changed.len(), 1);
        assert_eq!(diff.changed[0].old_qty, dec!(12));
        assert_eq!(diff.changed[0].new_qty, dec!(15));
        assert!(diff.removed.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
