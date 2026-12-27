//! A new exchange charge while `run` is on.

use super::*;

/// BSE takes less from 1 January 2027 on. `run`, `run --once` and the backtest go by the day of the decision, so
/// `compare` shows no difference.
#[tokio::test(start_paused = true)]
async fn a_new_exchange_charge_counts_from_the_same_day_in_run_and_backtest() {
    const EACH: &str = "name = \"each\"\nkind = \"rules\"\norder_qty = \"10\"\nentry = [\"close > 0\"]\n\
                        exit = [\"close < 1\"]\nexit_after_bars = 1\n";
    // Weekdays from 14 December 2026, from 09:15 to 15:30 in India.
    let opens = (0..)
        .map(|d| at("2026-12-14T03:45:00Z") + d * DAY_NS)
        .filter(|open| (open / DAY_NS + 3) % 7 < 5)
        .take(25);
    let mut bars = walk("RELIANCE.BO", 21, opens, 25 * HOUR_NS / 4);
    for bar in &mut bars {
        // So much that the size of an order does not move the price.
        bar.volume = dec!(100000000);
    }
    let new_year = at("2026-12-31T18:30:00Z");
    for once in [false, true] {
        let db = Db::new(&format!("new-year-{once}"));
        let inr = Money::new(dec!(100000), Currency::INR);
        db.open().ensure_currency_cash(inr).unwrap();
        let mut session = Session1::daily(&bars);
        session.charges = PriceList::Zerodha;
        let starts = if once {
            let nights: Vec<_> = (6..24).map(|n| after(&bars, n)).collect();
            evenings(&db, &mut session, EACH, &nights).await
        } else {
            vec![start(&db, &session, EACH, after(&bars, 5), after(&bars, 24)).await]
        };
        let fills = db.fills();
        let mut seen = [0, 0];
        for fill in &fills {
            // Decided on the last bar before the one that filled it.
            let decided = bars.iter().rfind(|b| b.close_ts_ns < fill.ts_ns).unwrap();
            let new = decided.close_ts_ns >= new_year;
            seen[usize::from(new)] += 1;
            let costs = CostModel {
                exchange_pct: if new { dec!(0.003) } else { dec!(0.00375) },
                exchange_change: None,
                ..PriceList::Zerodha.for_instrument(&fill.instrument)
            };
            let value = fill.notional(Decimal::ONE).unwrap();
            let fee = costs.charges(fill.side, value).total();
            assert_eq!(fill.fee.amount, fee.round_dp(2), "{once} {fill:?}");
        }
        assert!(seen[0] > 2 && seen[1] > 2, "{once} {seen:?}");
        let out = compared(&db, starts, &bars);
        let market = &out["markets"][0];
        assert_eq!(market["in_both"], fills.len(), "{once} {out:#}");
        assert_eq!(
            market["run"]["charges"], market["backtest"]["charges"],
            "{once} {out:#}"
        );
    }
}
