//! Paper orders, splits and backtests in shares whose currency only the price feed knows, against
//! answers recorded from Yahoo.

mod common;

use common::{TempDir, call, online};
use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use stockwise_mcp::StockWiseMcpServer;

const SYMBOLS: [&str; 11] = [
    "VOD.L",
    "VWRL.L",
    "CSPX.L",
    "MC.PA",
    "ASML.AS",
    "KBC.BR",
    "VOLV-B.ST",
    "NESN.SW",
    "D05.SI",
    "NPN.JO",
    "TEVA.TA",
];

fn recorded(symbol: &str) -> Value {
    let all: Value = serde_json::from_str(include_str!(
        "../../stockwise-venues/tests/fixtures/yahoo_listings.json"
    ))
    .unwrap();
    all[symbol]["chart"]["result"][0].clone()
}

/// The recorded answer, given as if the market traded now.
fn trading(mut answer: Value) -> Value {
    let since = std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap();
    answer["meta"]["regularMarketTime"] = json!(since.as_secs());
    answer
}

fn dec_of(value: &Value) -> Decimal {
    value.as_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn each_exchange_is_traded_on_paper_in_its_own_currency() {
    let dir = TempDir::new();
    let ctx = online(&dir, |path| {
        let symbol = SYMBOLS.iter().find(|s| path.contains(**s))?;
        Some(trading(recorded(symbol)))
    })
    .await;
    let server = StockWiseMcpServer::new(ctx);
    for (symbol, currency, last, cost) in [
        ("LON:VOD", "GBP", dec!(1.267), dec!(12.78)),
        ("VWRL.L", "GBP", dec!(137.35), dec!(1385.18)),
        ("CSPX.L", "USD", dec!(792.88), dec!(7996.26)),
        ("EPA:MC", "EUR", dec!(372.3), dec!(3736.04)),
        ("ASML.AS", "EUR", dec!(1262.2), dec!(12666.21)),
        ("KBC.BR", "EUR", dec!(106.4), dec!(1067.72)),
        ("STO:VOLV-B", "SEK", dec!(353.2), dec!(3544.37)),
        ("SWX:NESN", "CHF", dec!(86.81), dec!(871.14)),
        ("SGX:D05", "SGD", dec!(60.84), dec!(610.53)),
        ("NPN.JO", "ZAR", dec!(734.28), dec!(7368.52)),
        ("TEVA.TA", "ILS", dec!(136.5), dec!(1369.78)),
    ] {
        let order = json!({ "side": "buy", "symbol": symbol, "qty": "10" });
        let preview = call(&server, "preview_order", order.clone()).await.unwrap();
        assert_eq!(preview["allowed"], true, "{preview}");
        let placed = call(&server, "place_paper_order", order).await.unwrap();
        assert_eq!(placed["currency"], currency, "{placed}");
        assert_eq!(dec_of(&placed["reference_price"]), last, "{symbol}");
        let fill = &placed["event"]["Filled"];
        assert_eq!(fill["fee"]["currency"], currency, "{placed}");
        // 10 shares with 0.1% slippage, and 0.25% charges. London adds 0.5% stamp duty.
        let london = matches!(symbol, "LON:VOD" | "VWRL.L" | "CSPX.L");
        let rate = if london { dec!(0.0075) } else { dec!(0.0025) };
        let cents = |amount: Decimal| {
            amount.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero)
        };
        let usual = last * dec!(10.01);
        assert_eq!((usual + cents(usual * rate)).round_dp(2), cost, "{symbol}");
        // The size adds what the preview has named, and the charges are on all of it.
        let turnover = usual + dec_of(&preview["costs"]["size_cost"]);
        assert_eq!(dec_of(&fill["fill_price"]) * dec!(10), turnover, "{symbol}");
        let fee = dec_of(&fill["fee"]["amount"]);
        assert_eq!(fee, cents(turnover * rate), "{symbol}");
        // It could be a fund, which pays none, and nothing here tells.
        assert_eq!(preview["costs"]["note"].is_string(), london, "{preview}");
        let told = placed["notes"].to_string().contains("ETFs");
        assert_eq!(told, london, "{placed}");
        let sale = json!({ "side": "sell", "symbol": symbol, "qty": "1" });
        let sale = call(&server, "preview_order", sale).await.unwrap();
        assert_eq!(sale["costs"]["charges"]["stamp"], "0", "{sale}");
        assert!(sale["costs"]["note"].is_null(), "{sale}");
    }
    let state = call(&server, "get_paper_positions", json!({})).await;
    let state = state.unwrap().to_string();
    for code in ["GBp", "GBX", "ZAc", "ILA"] {
        assert!(!state.contains(code), "{code} in {state}");
    }
}

/// 80 weekdays of a share that swings around 126.7, in `unit`, with a dividend.
fn swinging(unit: &str) -> Value {
    let small = matches!(unit, "GBp" | "ZAc");
    let scale = if small { 1.0 } else { 0.01 };
    let day = 86_400;
    let start = 1_767_600_000; // Monday, 5 January 2026, 08:00 UTC.
    let stamps: Vec<i64> = (0..112)
        .filter(|d| d % 7 < 5)
        .map(|d| start + d * day)
        .collect();
    let price = |i: usize, shift: f64| -> Value {
        let wave = (i as f64 / 4.0).sin().mul_add(9.0, 126.7);
        json!((((wave + shift) * 100.0).round() / 100.0 * scale * 1e6).round() / 1e6)
    };
    let column =
        |shift: f64| -> Vec<Value> { (0..stamps.len()).map(|i| price(i, shift)).collect() };
    let paid = stamps[40];
    json!({
        "meta": {
            "currency": unit, "symbol": "VOD.L", "instrumentType": "EQUITY",
            "regularMarketPrice": price(stamps.len() - 1, 0.0), "chartPreviousClose": price(0, 0.0),
        },
        "timestamp": stamps,
        "events": { "dividends": { paid.to_string(): {
            "date": paid, "amount": (2.11 * scale * 1e6).round() / 1e6 } } },
        "indicators": { "quote": [{
            "open": column(0.5), "high": column(1.0), "low": column(-1.0), "close": column(0.0),
            "volume": vec![1000; stamps.len()],
        }] },
    })
}

#[tokio::test]
async fn a_backtest_in_pence_gives_the_same_money_as_one_in_pounds() {
    let mut reports = Vec::new();
    for unit in ["GBp", "GBP"] {
        let dir = TempDir::new();
        let ctx = online(&dir, move |path| {
            path.contains("VOD.L").then(|| swinging(unit))
        })
        .await;
        let server = StockWiseMcpServer::new(ctx);
        let args = json!({
            "strategy": "sma_cross", "symbol": "LON:VOD", "qty": "1000",
            "from": "2026-01-01", "to": "2026-05-30",
        });
        let report = call(&server, "run_backtest", args.clone()).await.unwrap();
        assert_eq!(report["currency"], "GBP", "{report}");
        assert!(report["fill_count"].as_u64().unwrap() > 1, "{report}");
        let first = dec_of(&report["fills"][0]["fill_price"]);
        assert!(first > dec!(1) && first < dec!(2), "{first}");
        // From the saved prices alone.
        let again = call(&server, "run_backtest", args).await.unwrap();
        assert_eq!(again["final_equity"], report["final_equity"]);
        reports.push(report);
    }
    let (pence, pounds) = (&reports[0], &reports[1]);
    for key in [
        "final_equity",
        "total_fees",
        "total_dividends",
        "fills",
        "total_return_pct",
    ] {
        assert_eq!(pence[key], pounds[key], "{key}");
    }
    assert_ne!(dec_of(&pence["total_dividends"]), dec!(0));
}

#[tokio::test]
async fn an_order_at_the_price_of_an_earlier_session_waits_and_says_so() {
    let dir = TempDir::new();
    let ctx = online(&dir, |_| Some(recorded("VOD.L"))).await;
    let server = StockWiseMcpServer::new(ctx);
    let order = json!({ "side": "buy", "symbol": "VOD.L", "qty": "10" });
    let preview = call(&server, "preview_order", order.clone()).await.unwrap();
    assert_eq!(
        (&preview["allowed"], &preview["would_wait"]),
        (&json!(true), &json!(true))
    );
    let placed = call(&server, "place_paper_order", order).await.unwrap();
    assert!(placed["event"]["Accepted"].is_object(), "{placed}");
    for answer in [preview, placed] {
        assert!(
            answer["notes"].to_string().contains("next session"),
            "{answer}"
        );
    }
}

#[tokio::test]
async fn the_positions_are_corrected_for_a_split_and_a_note_says_so() {
    let dir = TempDir::new();
    let answer = Arc::new(Mutex::new(recorded("VOD.L")));
    let shared = Arc::clone(&answer);
    let ctx = online(&dir, move |_| Some(trading(shared.lock().unwrap().clone()))).await;
    let server = StockWiseMcpServer::new(ctx);
    let order = json!({ "side": "buy", "symbol": "VOD.L", "qty": "10" });
    call(&server, "place_paper_order", order).await.unwrap();
    // Yahoo dates a split to the second, and this one has to come after the purchase.
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    let since = std::time::SystemTime::UNIX_EPOCH
        .elapsed()
        .unwrap()
        .as_secs();
    answer.lock().unwrap()["events"] = json!({ "splits": { since.to_string(): {
        "date": since, "numerator": 1.0, "denominator": 5.0, "splitRatio": "1:5"
    } } });
    for note in [true, false] {
        let state = call(&server, "get_paper_positions", json!({}))
            .await
            .unwrap();
        let lot = &state["positions"][0]["lots"][0];
        assert_eq!(dec_of(&lot["qty"]), dec!(2), "{state}");
        assert_eq!(
            state["notes"].to_string().contains("1 for 5"),
            note,
            "{state}"
        );
    }
}

/// Yahoo quotes the share and does not answer about its history, so nobody knows whether it was split.
#[tokio::test]
async fn an_order_in_a_held_share_is_refused_while_a_split_is_not_ruled_out() {
    let dir = TempDir::new();
    let silent = Arc::new(Mutex::new(false));
    let shared = Arc::clone(&silent);
    let ctx = online(&dir, move |path| {
        let history = path.contains("period1");
        Some(if history && *shared.lock().unwrap() {
            // It does not even name the currency.
            json!({})
        } else {
            trading(recorded("VOD.L"))
        })
    })
    .await;
    let server = StockWiseMcpServer::new(ctx.clone());
    let order = |side: &str, qty: &str| json!({ "side": side, "symbol": "VOD.L", "qty": qty });
    let place =
        async |side: &str, qty: &str| call(&server, "place_paper_order", order(side, qty)).await;
    *silent.lock().unwrap() = true;
    // Nothing is held yet, so no split matters.
    let bought = place("buy", "10").await.unwrap();
    assert!(bought["event"]["Filled"].is_object(), "{bought}");
    for qty in ["10", "5"] {
        let refused = place("sell", qty).await.unwrap_err();
        assert!(refused.contains("was split"), "{refused}");
        let preview = call(&server, "preview_order", order("sell", qty)).await;
        let preview = preview.unwrap();
        assert_eq!(preview["allowed"], false, "{preview}");
    }
    *silent.lock().unwrap() = false;
    let sold = place("sell", "10").await.unwrap();
    assert!(sold["event"]["Filled"].is_object(), "{sold}");
}

/// VOD.L was split 5 for 1, and nobody answers whether it was. Its price would value the old number of shares.
#[tokio::test]
async fn a_buy_waits_until_it_is_known_whether_another_holding_was_split() {
    let dir = TempDir::new();
    let (silent, split) = (Arc::new(Mutex::new(true)), Arc::new(Mutex::new(false)));
    let (shared, fallen) = (Arc::clone(&silent), Arc::clone(&split));
    let ctx = online(&dir, move |path| {
        let symbol = if path.contains("VWRL") {
            "VWRL.L"
        } else {
            "VOD.L"
        };
        let silent = symbol == "VOD.L" && path.contains("period1") && *shared.lock().unwrap();
        let mut answer = trading(recorded(symbol));
        if symbol == "VOD.L" && *fallen.lock().unwrap() {
            let price = answer["meta"]["regularMarketPrice"].as_f64().unwrap();
            answer["meta"]["regularMarketPrice"] = json!(price / 5.0);
        }
        Some(if silent { json!({}) } else { answer })
    })
    .await;
    let server = StockWiseMcpServer::new(ctx);
    let order =
        |side: &str, symbol: &str, qty: &str| json!({ "side": side, "symbol": symbol, "qty": qty });
    let place = async |side: &str, symbol: &str, qty: &str| {
        call(&server, "place_paper_order", order(side, symbol, qty)).await
    };
    place("buy", "VWRL.L", "10").await.unwrap();
    place("buy", "VOD.L", "10").await.unwrap();
    // As long as its price fits, nothing waits.
    let bought = place("buy", "VWRL.L", "1").await.unwrap();
    assert!(bought["event"]["Filled"].is_object(), "{bought}");
    *split.lock().unwrap() = true;
    let refused = place("buy", "VWRL.L", "1").await.unwrap_err();
    assert!(
        refused.contains("VOD.L") && refused.contains("whether it was split"),
        "{refused}"
    );
    let preview = call(&server, "preview_order", order("buy", "VWRL.L", "1")).await;
    assert_eq!(preview.unwrap()["allowed"], false);
    let sold = place("sell", "VWRL.L", "5").await.unwrap();
    assert!(sold["event"]["Filled"].is_object(), "{sold}");
    // An answer that names no split: then it is a loss like any other.
    *silent.lock().unwrap() = false;
    let bought = place("buy", "VWRL.L", "1").await.unwrap();
    assert!(bought["event"]["Filled"].is_object(), "{bought}");
}

/// The command that corrects the account was typed by somebody who knew of the old shares only.
#[tokio::test]
async fn an_order_is_not_sent_by_the_command_that_finds_the_split() {
    for qty in ["10", "5"] {
        let dir = TempDir::new();
        let answer = Arc::new(Mutex::new(recorded("VOD.L")));
        let shared = Arc::clone(&answer);
        let ctx = online(&dir, move |_| Some(trading(shared.lock().unwrap().clone()))).await;
        let server = StockWiseMcpServer::new(ctx);
        let order = |side: &str, qty: &str| json!({ "side": side, "symbol": "VOD.L", "qty": qty });
        let place = async |side: &str, qty: &str| {
            call(&server, "place_paper_order", order(side, qty)).await
        };
        place("buy", "10").await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
        let since = std::time::SystemTime::UNIX_EPOCH
            .elapsed()
            .unwrap()
            .as_secs();
        answer.lock().unwrap()["events"] = json!({ "splits": { since.to_string(): {
            "date": since, "numerator": 1.0, "denominator": 5.0
        } } });
        // A preview leaves the account as it is, however often, and says what the order will meet.
        for _ in 0..2 {
            let preview = call(&server, "preview_order", order("sell", "2")).await;
            let preview = preview.unwrap();
            assert_eq!(preview["allowed"], true, "{preview}");
            let notes = preview["notes"].to_string();
            assert!(
                notes.contains("you hold 2") && notes.contains("send it again"),
                "{notes}"
            );
        }
        let refused = place("sell", qty).await.unwrap_err();
        assert!(
            refused.contains("you hold 2") && refused.contains("not sent"),
            "{refused}"
        );
        let state = call(&server, "get_paper_positions", json!({}))
            .await
            .unwrap();
        assert_eq!(
            dec_of(&state["positions"][0]["lots"][0]["qty"]),
            dec!(2),
            "{state}"
        );
        let sold = place("sell", "2").await.unwrap();
        assert!(sold["event"]["Filled"].is_object(), "{sold}");
    }
}

/// The desk finds the split while this order still waits for its quote.
#[tokio::test]
async fn an_order_is_not_sent_when_another_program_books_a_split_meanwhile() {
    let dir = TempDir::new();
    let (now, later) = (Arc::new(Mutex::new(None)), Arc::new(Mutex::new(false)));
    let (account, flag) = (Arc::clone(&now), Arc::clone(&later));
    let ctx = online(&dir, move |_| {
        if std::mem::take(&mut *flag.lock().unwrap()) {
            let path: std::path::PathBuf = account.lock().unwrap().clone().unwrap();
            let mut desk = stockwise_engine::PaperBackplane::open(&path).unwrap();
            let bought = desk.recent_fills(1).unwrap()[0].ts_ns;
            let split = stockwise_types::Split {
                instrument: "VOD.L".parse().unwrap(),
                ex_ns: bought + 1,
                ratio: stockwise_types::SplitRatio::try_new(dec!(1), dec!(5)),
            };
            desk.book_split(&split, bought + 2).unwrap();
        }
        Some(trading(recorded("VOD.L")))
    })
    .await;
    *now.lock().unwrap() = Some(ctx.paper_db_path.clone());
    let server = StockWiseMcpServer::new(ctx);
    let place = async |side: &str, qty: &str| {
        let order = json!({ "side": side, "symbol": "VOD.L", "qty": qty });
        call(&server, "place_paper_order", order).await
    };
    place("buy", "10").await.unwrap();
    *later.lock().unwrap() = true;
    let refused = place("sell", "10").await.unwrap_err();
    assert!(
        refused.contains("you hold 2") && refused.contains("not sent"),
        "{refused}"
    );
    // A quote has whole seconds, and the next one has to be from after the split.
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    let sold = place("sell", "2").await.unwrap();
    assert!(sold["event"]["Filled"].is_object(), "{sold}");
}

#[tokio::test]
async fn an_order_is_refused_when_the_feed_names_no_currency_or_another_one() {
    let dir = TempDir::new();
    let answer = Arc::new(Mutex::new(recorded("VOD.L")));
    let shared = Arc::clone(&answer);
    let ctx = online(&dir, move |_| Some(trading(shared.lock().unwrap().clone()))).await;
    let server = StockWiseMcpServer::new(ctx);
    let place = async |side: &str| {
        let order = json!({ "side": side, "symbol": "VOD.L", "qty": "10" });
        call(&server, "place_paper_order", order).await
    };
    let currency = |code: Value| answer.lock().unwrap()["meta"]["currency"] = code;

    currency(Value::Null);
    let refused = place("buy").await.unwrap_err();
    assert!(refused.contains("currency"), "{refused}");
    currency(json!("GBp"));
    place("buy").await.unwrap();
    for now in ["USD", "GBP"] {
        currency(json!(now));
        for side in ["buy", "sell"] {
            let refused = place(side).await.unwrap_err();
            assert!(
                refused.contains("GBp") || refused.contains("held in GBP"),
                "{refused}"
            );
        }
    }
    currency(json!("GBp"));
    let sold = place("sell").await.unwrap();
    assert!(sold["event"]["Filled"].is_object(), "{sold}");

    // No longer held. A refused order does not open an account in the new currency.
    currency(json!("USD"));
    let refused = place("buy").await.unwrap_err();
    assert!(refused.contains("now quotes it in USD"), "{refused}");
    let state = call(&server, "get_paper_positions", json!({})).await;
    let state = state.unwrap().to_string();
    assert!(state.contains("GBP") && !state.contains("USD"), "{state}");
}

#[tokio::test]
async fn the_feed_counts_also_where_the_symbol_names_a_currency() {
    for (code, booked) in [("EUR", true), ("USD", false)] {
        let dir = TempDir::new();
        let mut sap = recorded("MC.PA");
        sap["meta"]["currency"] = json!(code);
        sap["meta"]["symbol"] = json!("SAP.DE");
        let server = StockWiseMcpServer::new(online(&dir, move |_| Some(sap.clone())).await);
        let order = json!({ "side": "buy", "symbol": "XETRA:SAP", "qty": "1" });
        let placed = call(&server, "place_paper_order", order).await;
        assert_eq!(placed.is_ok(), booked, "{code}: {placed:?}");
        if let Err(why) = placed {
            assert!(why.contains("different currencies"), "{why}");
        }
    }
}
