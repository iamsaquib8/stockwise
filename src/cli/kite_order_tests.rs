use super::*;
use async_trait::async_trait;
use rust_decimal_macros::dec;
use stockwise_types::{Bar, SessionState, Tick};
use stockwise_venues::VenueError;

/// One last price for every share, or no answer at all.
struct Feed(Option<Decimal>);

#[async_trait]
impl MarketFeed for Feed {
    fn id(&self) -> &str {
        "test"
    }

    async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
        let last = self
            .0
            .ok_or_else(|| VenueError::Disconnected("test".into()))?;
        Ok(Tick {
            instrument: id.clone(),
            // 23 December 2026, 09:59 UTC
            ts_ns: NOW,
            last: Price::try_new(last).unwrap(),
            size: Qty::new(Decimal::ZERO),
            bid: None,
            ask: None,
            session: SessionState::Regular,
        })
    }

    async fn fetch_bars(
        &self,
        _: &InstrumentId,
        _: &str,
        _: usize,
    ) -> Result<Vec<Bar>, VenueError> {
        unreachable!()
    }
}

/// An invented preview in the shape Kite CLI prints, with some fields replaced.
fn preview(changes: &[(&str, &str)]) -> String {
    let mut form = serde_json::json!({
        "exchange": "NSE",
        "order_type": "LIMIT",
        "price": "1106",
        "product": "CNC",
        "quantity": "10",
        "tradingsymbol": "INFY",
        "transaction_type": "BUY",
        "validity": "DAY"
    });
    for (field, value) in changes {
        form[*field] = (*value).into();
    }
    serde_json::json!({
        "body": {"form": form},
        "dry_run": true,
        "method": "POST",
        "next": "add --confirm to place the order",
        "path": "/orders/regular",
        "query": []
    })
    .to_string()
}

const NOW: i64 = 1_798_019_940 * 1_000_000_000;

fn limits() -> RiskLimits {
    WorkspaceConfig::default().risk
}

async fn checked_with(limits: &RiskLimits, input: &str) -> Report {
    check(limits, input, &Feed(Some(dec!(1106))), NOW)
        .await
        .unwrap()
}

async fn checked(input: &str, last: Option<Decimal>) -> Result<Report> {
    check(&limits(), input, &Feed(last), NOW).await
}

async fn refusal(input: &str) -> String {
    let err = checked(input, Some(dec!(1106))).await.unwrap_err();
    format!("{err:#}")
}

#[tokio::test]
async fn a_delivery_buy_shows_zerodhas_charges_and_breakeven() {
    let report = checked(&preview(&[]), Some(dec!(1106))).await.unwrap();
    assert_eq!(report.order_value, dec!(11060));
    assert_eq!(report.charges.brokerage, Decimal::ZERO);
    assert_eq!(report.fees, dec!(13.13));
    assert_eq!(report.cost_to_sell, Some(dec!(26.81)));
    let breakeven = report.breakeven_price.unwrap();
    assert!(
        breakeven > dec!(1109.99) && breakeven < dec!(1110.01),
        "{breakeven}"
    );
    assert!(report.warnings.is_empty() && report.broken_limits.is_empty());

    let text = human(&report);
    for part in [
        "BUY 10 NSE:INFY, limit 1,106.00, delivery",
        "11,060.00",
        "13.13",
        "same as the last price",
        "23 Dec 2026 15:29 IST",
        "order size and kill switch: OK",
        "nothing was sent",
    ] {
        assert!(text.contains(part), "no `{part}` in\n{text}");
    }
    assert!(!text.to_lowercase().contains("safe"), "{text}");
}

#[tokio::test]
async fn a_delivery_sell_is_an_exit_that_no_limit_fails() {
    let mut limits = limits();
    limits.kill_switch_armed = true;
    limits.max_order_notional = dec!(100);
    let input = preview(&[("transaction_type", "SELL")]);
    let report = checked_with(&limits, &input).await;
    assert!(report.broken_limits.is_empty());
    assert_eq!(report.fees, dec!(26.81));
    assert_eq!((report.cost_to_sell, report.breakeven_price), (None, None));
    assert!(verdict(&report).is_ok() && !human(&report).contains("OK"));
    assert!(human(&report).contains("taken as an exit"));
}

#[tokio::test]
async fn an_intraday_sell_may_open_a_short_so_the_limits_count() {
    let mut limits = limits();
    limits.kill_switch_armed = true;
    let input = preview(&[("transaction_type", "SELL"), ("product", "MIS")]);
    let report = checked_with(&limits, &input).await;
    assert_eq!(report.broken_limits.len(), 1);
    assert_eq!(report.breakeven_price, None);
    assert!(human(&report).contains("can open a short"));
    assert!(!human(&report).contains("OK"));
    assert!(verdict(&report).is_err());

    limits.kill_switch_armed = false;
    let report = checked_with(&limits, &input).await;
    assert!(human(&report).contains("order size and kill switch: OK"));
    assert!(verdict(&report).is_ok());

    limits.max_order_notional = dec!(100);
    assert!(verdict(&checked_with(&limits, &input).await).is_err());
}

#[tokio::test]
async fn a_buy_that_breaks_both_limits_names_both() {
    let mut limits = limits();
    limits.kill_switch_armed = true;
    limits.max_order_notional = dec!(11059);
    let report = checked_with(&limits, &preview(&[])).await;
    assert_eq!(report.broken_limits.len(), 2, "{:?}", report.broken_limits);
    assert!(verdict(&report).is_err());

    limits.kill_switch_armed = false;
    limits.max_order_notional = dec!(11060);
    let report = checked_with(&limits, &preview(&[])).await;
    assert!(report.broken_limits.is_empty());
}

#[tokio::test]
async fn only_a_limit_on_the_costly_side_is_warned_about() {
    for (side, price, warned) in [
        ("BUY", "1162", true),
        ("BUY", "1161", false),
        ("BUY", "900", false),
        ("SELL", "1050", true),
        ("SELL", "1051", false),
        ("SELL", "1300", false),
    ] {
        let input = preview(&[("transaction_type", side), ("price", price)]);
        let report = checked(&input, Some(dec!(1106))).await.unwrap();
        assert_eq!(!report.warnings.is_empty(), warned, "{side} at {price}");
    }
}

#[tokio::test]
async fn without_a_price_a_limit_order_is_still_costed_but_a_market_order_is_not() {
    let report = checked(&preview(&[]), None).await.unwrap();
    assert_eq!((report.last_price, report.fees), (None, dec!(13.13)));
    assert!(human(&report).contains("no last price"));

    let market = preview(&[("order_type", "MARKET")]);
    let err = checked(&market, None).await.unwrap_err();
    assert!(format!("{err:#}").contains("size could not be checked"));

    let report = checked(&market, Some(dec!(1000))).await.unwrap();
    assert_eq!(report.fill_price, dec!(1000.5));
    assert_eq!(report.order_value, dec!(10005));
}

#[tokio::test]
async fn a_market_buy_is_held_to_its_expected_fill_not_the_last_price() {
    let input = preview(&[("order_type", "MARKET"), ("quantity", "100")]);
    let report = checked(&input, Some(dec!(1000))).await.unwrap();
    assert_eq!(report.broken_limits.len(), 1, "100,050 is over 100,000");
}

#[tokio::test]
async fn an_old_price_counts_as_no_price() {
    let day = 86_400 * 1_000_000_000;
    let feed = Feed(Some(dec!(1106)));
    let market = preview(&[("order_type", "MARKET")]);
    assert!(
        check(&limits(), &market, &feed, NOW + 5 * day)
            .await
            .is_ok()
    );
    let err = check(&limits(), &market, &feed, NOW + 6 * day)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("6 days ago"), "{err}");
}

#[tokio::test]
async fn a_bse_order_says_that_some_groups_cost_more() {
    let report = checked(&preview(&[("exchange", "BSE")]), Some(dec!(1106)))
        .await
        .unwrap();
    assert_eq!(report.symbol, "BSE:INFY");
    assert!(human(&report).contains("some share groups"));
    assert!(human(&report).contains("this uses 0.00375%"));
}

/// Worked out by hand for 100,000 rupees. BSE's rate is another one from 1 January 2027 in India.
#[tokio::test]
async fn a_bse_order_pays_the_rate_of_its_day_to_the_paisa() {
    const NEW_YEAR: i64 = 1_798_741_800 * 1_000_000_000;
    // STT 100 and SEBI 0.10 on both sides, stamp duty 15 on the buy, 15.34 for the depository on the sale, and
    // 18% GST on SEBI's and the exchange's 3.75 or 3 rupees.
    for (now_ns, pct, exchange, buy_fees, sell_fees) in [
        (
            NEW_YEAR - 1,
            "0.00375%",
            dec!(3.75),
            dec!(119.54),
            dec!(119.88),
        ),
        (NEW_YEAR, "0.003%", dec!(3), dec!(118.66), dec!(119.00)),
    ] {
        let order = async |side| {
            let input = preview(&[
                ("exchange", "BSE"),
                ("quantity", "100"),
                ("price", "1000"),
                ("transaction_type", side),
            ]);
            let feed = Feed(Some(dec!(1000)));
            check(&limits(), &input, &feed, now_ns).await.unwrap()
        };
        let (buy, sell) = (order("BUY").await, order("SELL").await);
        assert_eq!(buy.order_value, dec!(100000));
        assert_eq!(buy.charges.exchange, exchange);
        assert_eq!((buy.fees, sell.fees), (buy_fees, sell_fees));
        assert_eq!(buy.cost_to_sell, Some(sell_fees));
        assert!(human(&buy).contains(&format!("this uses {pct}")));
    }
}

#[tokio::test]
async fn an_order_that_was_already_sent_is_said_loudly() {
    let err = refusal(r#"{"order_id": "151220000000000"}"#).await;
    assert!(err.contains("ALREADY SENT"), "{err}");
}

#[tokio::test]
async fn kites_own_error_is_passed_on() {
    let err = refusal(r#"{"ok": false, "error": {"type": "Error", "message": "bad price"}}"#).await;
    assert!(err.contains("bad price"), "{err}");
}

#[tokio::test]
async fn everything_but_one_plain_share_order_is_refused() {
    for (field, value, reason) in [
        ("exchange", "NFO", "NSE and BSE"),
        ("product", "MTF", "CNC"),
        ("product", "NRML", "CNC"),
        ("order_type", "SL", "LIMIT"),
        ("order_type", "SL-M", "LIMIT"),
        ("transaction_type", "HOLD", "BUY or SELL"),
        ("quantity", "0", "quantity"),
        ("quantity", "-5", "quantity"),
        ("quantity", "1.5", "quantity"),
        ("quantity", "ten", "quantity"),
        ("price", "0", "price"),
        ("price", "abc", "price"),
        ("price", "1106.004", "price"),
        ("price", "70000000000000000000000000000", "price"),
        ("tradingsymbol", "", "tradingsymbol"),
        ("autoslice", "true", "autoslice"),
    ] {
        let err = refusal(&preview(&[(field, value)])).await;
        assert!(err.contains(reason), "{field}={value}: {err}");
    }

    let whole = preview(&[]);
    for (input, reason) in [
        (String::new(), "nothing on standard input"),
        ("DRY RUN  nothing was sent to Kite".into(), "--json"),
        (format!("{whole}\n{whole}"), "one order"),
        (whole.replace("true", "false"), "preview"),
        (whole.replace("\"dry_run\":true,", ""), "preview"),
        (whole.replace("POST", "PUT"), "new regular order"),
        (whole.replace("regular", "amo"), "new regular order"),
        (whole.replace("regular", "regular/12"), "new regular order"),
        ("[]".into(), "preview"),
    ] {
        let err = refusal(&input).await;
        assert!(err.contains(reason), "{input}: {err}");
    }
}

#[test]
fn a_huge_input_is_refused_before_it_is_read_whole() {
    let endless = std::io::repeat(b' ');
    let err = read_input(endless).unwrap_err().to_string();
    assert!(err.contains("too large"), "{err}");
}

#[tokio::test]
async fn csv_has_as_many_values_as_columns() {
    let report = checked(&preview(&[]), Some(dec!(1106))).await.unwrap();
    let text = csv(&report);
    let mut lines = text.lines();
    let columns = lines.next().unwrap().split(',').count();
    assert_eq!(lines.next().unwrap().split(',').count(), columns);
}
