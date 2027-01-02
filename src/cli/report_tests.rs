use super::*;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use stockwise_engine::benchmark::assess;
use stockwise_engine::{
    CostModel, CutOrder, DividendSet, FillModel, FillTiming, breakdown, resolve_strategy_spec,
    run_cpcv, run_replay, run_replay_after, split_warmup,
};
use stockwise_types::{Dividend, Money, Price, Qty, RiskLimits, Side, Tick};
use stockwise_vault::SegmentKind;
use stockwise_venues::frames::Known;
use stockwise_venues::{BinanceFeed, CoinbaseFeed, KeylessRouter, VenueError, YahooFeed};

const DAY: i64 = 86_400_000_000_000;

fn bars(symbol: &str, count: i64, price: impl Fn(i64) -> i64) -> Vec<Bar> {
    (0..count)
        .map(|i| {
            let px = Price::try_new(price(i).into()).unwrap();
            // 2024-01-01 14:30 UTC, stored with a close a full day later.
            let open_ts_ns = 1_704_119_400_000_000_000 + i * DAY;
            Bar {
                instrument: symbol.parse().unwrap(),
                open_ts_ns,
                close_ts_ns: open_ts_ns + DAY - 1,
                open: px,
                high: px,
                low: px,
                close: px,
                volume: dec!(1),
            }
        })
        .collect()
}

fn wave(i: i64) -> i64 {
    100 + (i % 40 - 20).abs() + i / 10
}

/// Run a breakout strategy as the command does, without the vault.
fn backtest(symbol: &str, bars: Vec<Bar>, max_order: Decimal) -> (BacktestOutput, Run) {
    let index = self::bars("^GSPC", 400, |i| 4_000 + i);
    let bars_of = bars[0].instrument.clone();
    let events: Vec<MarketEvent> = bars.into_iter().map(MarketEvent::Bar).collect();
    let config = ReplayConfig {
        initial_cash: Money::new(dec!(100_000), Currency::USD),
        cost_model: CostModel::us_zero(),
        risk_limits: RiskLimits {
            max_order_notional: max_order,
            max_position_weight_pct: dec!(25),
            max_daily_loss: dec!(5000),
            kill_switch_armed: false,
        },
        allow_short: false,
        fill_timing: FillTiming::SameClose,
        fill_model: FillModel::Fixed,
        // One a month, on a day the price does not know about.
        dividends: DividendSet {
            counted: true,
            dividends: (1..10)
                .map(|i| Dividend {
                    instrument: bars_of.clone(),
                    ex_ns: 1_704_119_400_000_000_000 + i * 30 * DAY,
                    amount: dec!(2),
                })
                .collect(),
            missing: Vec::new(),
        },
    };
    let spec = resolve_strategy_spec("breakout", Qty::new(dec!(1))).unwrap();
    let result = run_replay(spec.clone().build().unwrap().as_mut(), &events, &config).unwrap();
    let assessment = assess(&result, &events, &config, Ok(index), 20, 0, Vec::new()).unwrap();
    let id: InstrumentId = symbol.parse().unwrap();
    let breakdown = breakdown(&result, &[id], &events).unwrap();
    let output = BacktestOutput {
        symbol: symbol.into(),
        symbols_file: None,
        source: "yahoo".into(),
        last_bar: last_bar(TimeFrame::D1, &events),
        missing_days: Vec::new(),
        bars: events.len(),
        unofficial_closes: Vec::new(),
        instead: Vec::new(),
        cpcv: run_cpcv(&spec, &[], &events, &config).ok(),
        tested_before: None,
        loss_limit: None,
        result,
        walk_forward: None,
        monte_carlo: None,
        breakdown,
        assessment,
    };
    let args = BacktestArgs {
        strategy: "breakout".into(),
        others: Vec::new(),
        walkforward: false,
        cpcv: true,
        grid: None,
        max_pbo: None,
        monte_carlo: None,
        fill_timing: FillTiming::SameClose,
        fill_model: FillModel::Fixed,
        dividends: true,
        size: None,
        cash: None,
        query: BarQuery {
            symbols: Vec::new(),
            file: None,
            from: None,
            to: None,
            resolution: "1d".into(),
            source: None,
            own: false,
        },
        report: None,
        force: false,
    };
    let ids = vec![symbol.parse().unwrap()];
    let run = Run::new(&args, ids, spec, config, TimeFrame::D1, &events);
    (output, run)
}

#[test]
fn human_output_is_rounded_compared_and_fits_the_terminal() {
    let (output, run) = backtest("AUTO:AAPL", bars("AAPL", 300, wave), dec!(100_000));
    let text = human(&output, &run);
    assert!(
        text.contains("Backtest: breakout on AAPL (300 bars)"),
        "{text}"
    );
    assert!(
        text.contains("Period       : 2024-01-01 to 2024-10-26"),
        "{text}"
    );
    assert!(text.contains("Initial Cash : 100,000.00 USD"), "{text}");
    assert!(
        text.contains("Buy and hold") && text.contains("S&P 500"),
        "{text}"
    );
    assert!(text.contains("Behind buy and hold by"), "{text}");
    assert!(text.contains("of the account on average"), "{text}");
    let before_cpcv = text.split("  CPCV").next().unwrap();
    for line in before_cpcv.lines() {
        assert!(line.chars().count() <= WIDTH, "{line}");
    }
}

#[test]
fn dividends_are_shown_in_every_format() {
    let (output, mut run) = backtest("AUTO:AAPL", bars("AAPL", 300, wave), dec!(100_000));
    let r = &output.result;
    // One share at a time, 2 for each ex-date it was held over.
    assert!(!r.dividend_payments.is_empty());
    let paid = Decimal::from(2 * r.dividend_payments.len());
    assert_eq!(r.total_dividends, paid);

    let text = human(&output, &run);
    assert!(
        text.contains(&format!("Dividends    : {paid}.00 received before tax")),
        "{text}"
    );
    assert!(text.contains("S&P 500 without dividends"), "{text}");

    let json = serde_json::to_value(&output).unwrap();
    assert_eq!(json["dividends"]["received"], paid.to_string());
    assert_eq!(json["dividends"]["counted"], true);
    assert_eq!(json["index"]["includes_dividends"], false);
    assert_eq!(json["buy_and_hold"]["includes_dividends"], true);

    let table = csv(&output);
    let mut rows = table.lines();
    let header: Vec<&str> = rows.next().unwrap().split(',').collect();
    let cells: Vec<&str> = rows.next().unwrap().split(',').collect();
    let at = header
        .iter()
        .position(|h| *h == "dividends_received")
        .unwrap();
    assert_eq!(cells[at], paid.to_string());

    let html = report_html::render(&output, &run).unwrap();
    assert!(html.contains("dividends of the shares sold") && html.contains("not reinvested"));
    run.args.dividends = false;
    assert!(run.command().contains(" --dividends off"));
}

#[test]
fn timing_is_shown_in_every_format_and_psr_only_in_json() {
    let (mut output, run) = backtest("AUTO:AAPL", bars("AAPL", 300, wave), dec!(100_000));
    for (confidence, words) in [
        (
            0.612,
            "no proof that it beats holding the same average amount (score 61, needs 95)",
        ),
        (0.949_9, "(score 94, needs 95)"),
        (
            0.97,
            "about 3 in 100 strategies without skill score this well (one try)",
        ),
        (0.999, "fewer than 1 in 100"),
    ] {
        output.assessment.timing_confidence = Some(confidence);
        let text = human(&output, &run);
        let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(one_line.contains(words), "{text}");
        assert!(!text.contains("PSR"), "{text}");
        assert!(report_html::render(&output, &run).unwrap().contains(words));
    }
    let json = serde_json::to_value(&output).unwrap();
    assert_eq!(json["timing_confidence"], 0.999);
    assert!(json["result"]["psr"].is_number());
    assert!(
        csv(&output)
            .lines()
            .next()
            .unwrap()
            .contains(",timing_confidence,")
    );

    output.assessment.timing_confidence = None;
    assert!(!human(&output, &run).contains("Timing"));
}

#[test]
fn a_last_close_that_is_not_official_is_named() {
    let (mut output, run) = backtest("AAPL", bars("AAPL", 400, wave), dec!(20_000));
    let json = |o: &BacktestOutput| serde_json::to_value(o).unwrap();
    assert!(json(&output).get("unofficial_closes").is_none());
    output.unofficial_closes = bars("AAPL", 400, wave).split_off(399);
    assert_eq!(json(&output)["unofficial_closes"][0]["close"], "158");
    let text = human(&output, &run);
    assert!(
        text.contains("Last close   : the official close of AUTO:AAPL"),
        "{text}"
    );
    let html = report_html::render(&output, &run).unwrap();
    assert!(html.contains("<li>The official close of AUTO:AAPL"));
    // The bar can also be one of several, or only the index's.
    assert!(html.contains(
        "saved in the local vault except any that has no official close yet (named under Limits of this test)"
    ));
}

#[test]
fn refused_orders_are_shown_in_every_format() {
    let (output, run) = backtest("AUTO:AAPL", bars("AAPL", 300, wave), dec!(50));
    let refused = output.result.rejected_orders;
    assert!(refused > 0 && output.result.fills.is_empty());
    let why = "worth more than the 50 limit for one order";

    let text = human(&output, &run);
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        joined.contains("Trades : none: no order was filled"),
        "{text}"
    );
    assert!(joined.contains(why), "{text}");
    assert!(
        joined.contains("raise `max_order_notional` under `[risk]`"),
        "{text}"
    );
    assert!(text.lines().all(|l| l.chars().count() <= WIDTH), "{text}");

    let json = serde_json::to_value(&output).unwrap();
    assert_eq!(json["result"]["rejected_orders"], refused);
    assert_eq!(json["refused"][0]["count"], refused);
    assert_eq!(json["refused"][0]["setting"], "max_order_notional");
    assert!(json["no_trades_reason"].as_str().unwrap().contains(why));
    assert_eq!(json["result"]["final_equity"], "100000");
    assert!(json["buy_and_hold"]["total_return_pct"].is_f64());
    assert!(json["buy_and_hold"].get("equity_curve").is_none());

    let table = csv(&output);
    let mut rows = table.lines();
    let header: Vec<&str> = rows.next().unwrap().split(',').collect();
    let cells: Vec<&str> = rows.next().unwrap().split(',').collect();
    assert_eq!(cells.len(), header.len());
    let cell = |name: &str| cells[header.iter().position(|h| *h == name).unwrap()];
    assert_eq!(cell("rejected_orders"), refused.to_string());
    assert!(cell("top_reject_reason").contains(why));
    assert_eq!(cell("index_symbol"), "AUTO:^GSPC");

    let html = report_html::render(&output, &run).unwrap();
    assert!(html.contains(why) && html.contains("There were no trades"));
}

#[test]
fn the_slippage_model_and_what_did_not_fill_are_shown_in_every_format() {
    let (mut output, mut run) = backtest("AUTO:AAPL", bars("AAPL", 300, wave), dec!(100_000));
    let joined = |o: &BacktestOutput, r: &Run| {
        let text = human(o, r);
        assert!(text.lines().take(20).all(|l| l.chars().count() <= WIDTH));
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let text = joined(&output, &run);
    assert!(
        text.contains("Slippage : fixed: 0.05% for any size; every order fills whole"),
        "{text}"
    );
    assert!(!text.contains("Volume :"), "{text}");

    let order = |id: &str, qty: i64, filled: i64| CutOrder {
        client_order_id: id.into(),
        venue_order_id: id.into(),
        instrument: "AAPL".parse().unwrap(),
        side: Side::Buy,
        qty: Qty::new(qty.into()),
        filled: Qty::new(filled.into()),
        price: Price::try_new(dec!(100)).unwrap(),
    };
    run.args.fill_timing = FillTiming::NextOpen;
    run.args.fill_model = FillModel::SquareRoot {
        max_volume_pct: dec!(2.5),
        price_limits: true,
    };
    output.result.fill_model = run.args.fill_model;
    let volume = &mut output.result.volume;
    volume.cut = vec![order("a", 300, 100), order("b", 100, 100)];
    volume.held_up = 1;
    volume.unknown = ["^NSEI".parse().unwrap()].into();
    volume.estimated = 3;
    let locked = |id: &str, symbol: &str, side, days| LockedOrder {
        client_order_id: id.into(),
        venue_order_id: id.into(),
        instrument: symbol.parse().unwrap(),
        side,
        since_ns: DateTime::parse_from_rfc3339("2026-03-11T03:45:00Z")
            .unwrap()
            .timestamp_nanos_opt()
            .unwrap(),
        days,
    };
    volume.locked = vec![
        locked("c", "TINY.NS", Side::Buy, 1),
        locked("d", "SMALL.NS", Side::Sell, 3),
    ];
    volume.unsure_limits = 2;
    let model =
        "square-root: 0.05% and more for larger orders, which get at most 2.5% of a bar's volume";
    let notes = [
        "2 order(s) wanted more than 2.5% of a bar's volume. 50% of their value was cancelled or is still open.",
        "1 order(s) had to wait because nothing traded on a bar.",
        "2 order(s) met a day on which the share was locked at its price limit, so nobody took the other side: \
         buy of TINY.NS on 2026-03-11 (upper limit), sale of SMALL.NS on 2026-03-11 (lower limit, 3 days).",
        "2 fill(s) were on a day on which the Indian share had one price only",
        "3 fill(s) were on bars without a volume, so the usual volume was taken.",
        "The volume of ^NSEI is not known, so orders filled whole at the fixed slippage.",
    ];
    let text = joined(&output, &run);
    let html = report_html::render(&output, &run).unwrap();
    let html = html.replace("&#39;", "'");
    let results = html.split("Settings to repeat this").next().unwrap();
    assert!(
        results.contains(&format!("Slippage: {model}.")),
        "beside the results"
    );
    for words in notes.iter().chain([&model]) {
        assert!(text.contains(words), "{text}");
        assert!(html.contains(words), "{words}");
    }
    assert!(run.command().contains(" --max-volume 2.5%"));
    assert!(!run.command().contains("price-limits"));
    run.args.fill_model = run.args.fill_model.with_price_limits(false);
    assert!(
        run.command()
            .contains(" --max-volume 2.5% --price-limits off")
    );

    let json = serde_json::to_value(&output).unwrap();
    assert_eq!(json["result"]["fill_model"]["name"], "square-root");
    assert_eq!(json["result"]["fill_model"]["max_volume_pct"], "2.5");
    assert_eq!(json["result"]["volume"]["cut"][0]["filled"], "100");
    let table = csv(&output);
    let row = table.lines().nth(1).unwrap();
    // One strategy, so there is no highest of several.
    assert!(row.contains(",square-root,2.5,2,50.0000,1,,"), "{row}");

    output.result.volume.cut[0].filled = Qty::new(dec!(300));
    assert!(joined(&output, &run).contains("All of it filled on later bars."));
    output.result.volume.cut[0].filled = Qty::new(dec!(0));
    run.spec.kind = StrategyKind::Rebalance;
    assert!(joined(&output, &run).contains("so shares can count more than once."));
    run.args.fill_model = FillModel::Fixed;
    assert!(run.command().contains(" --slippage fixed"));
    run.args.fill_model = FillModel::default();
    assert!(!run.command().contains("slippage") && !run.command().contains("volume"));
    assert!(!run.command().contains("--cash"));
    run.config.initial_cash.amount = dec!(500000);
    assert!(run.command().contains(" --cash 500000"));
}

#[test]
fn strategy_warnings_are_shown_in_every_format() {
    let (mut output, run) = backtest("AUTO:AAPL", bars("AAPL", 300, wave), dec!(100_000));
    let why = "AUTO:AAPL: a buy signal gave no order";
    output.assessment.warnings = vec![why.into()];

    let text = human(&output, &run);
    assert!(text.contains(why), "{text}");
    assert_eq!(serde_json::to_value(&output).unwrap()["warnings"][0], why);
    let table = csv(&output);
    let at = CSV_HEADER.split(',').position(|c| c == "warnings").unwrap();
    let row = table.lines().nth(1).unwrap();
    assert_eq!(row.split(',').nth(at), Some(why), "{table}");
    for line in table.lines() {
        assert_eq!(line.split(',').count(), CSV_HEADER.split(',').count());
    }
    assert!(report_html::render(&output, &run).unwrap().contains(why));
}

#[test]
fn csv_keeps_the_old_columns_first_and_every_row_as_wide() {
    let (output, _) = backtest("AUTO:AAPL", bars("AAPL", 300, wave), dec!(100_000));
    assert!(output.cpcv.is_some());
    let table = csv(&output);
    assert!(table.starts_with("symbol,strategy,bars,final_equity,total_return_pct,"));
    assert!(CSV_HEADER.contains("trial_fills,rejected_orders,"));
    let columns = CSV_HEADER.split(',').count();
    assert!(table.lines().count() > 2);
    for line in table.lines() {
        assert_eq!(line.split(',').count(), columns, "{line}");
    }
}

#[test]
fn html_is_one_file_and_escapes_outside_text() {
    let symbol = "NYSE:<IMG/SRC='X'>";
    let (mut output, mut run) = backtest(symbol, bars(symbol, 300, wave), dec!(100_000));
    let evil = "</title><script>alert(1)</script>&\"";
    output.result.strategy = evil.into();
    output.assessment.index_note = Some(evil.into());
    run.spec.name = evil.into();
    run.args.strategy = format!("/Users/someone/{evil}");
    let html = report_html::render(&output, &run).unwrap();

    assert!(html[..1024].contains(GENERATOR));
    assert!(
        !html.contains("<script") && !html.contains("<IMG"),
        "{html}"
    );
    assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;&amp;&quot;"));
    assert!(!html.contains("someone"), "the path is private");
    for outside in ["<link", "<img", "@import", "url(", "src="] {
        assert!(!html.contains(outside), "{outside}");
    }
    assert_eq!(html.matches("<svg").count(), 2);
    assert_eq!(html.matches("<polyline").count(), 6);
    // Fills carry the close time, a day after the bar they belong to.
    let first = output.result.fills[0].ts_ns;
    let day = DateTime::from_timestamp_nanos(first - DAY + 1).date_naive();
    assert!(html.contains(&format!("<td class=\"l\">{day}</td>")));
    for tag in ["section", "table", "tr", "ul", "div", "p", "pre"] {
        let open =
            html.matches(&format!("<{tag}>")).count() + html.matches(&format!("<{tag} ")).count();
        assert_eq!(open, html.matches(&format!("</{tag}>")).count(), "{tag}");
    }
}

#[test]
fn settings_describe_a_strategy_that_parses_back() {
    let trailing = "name = \"t \\\"x\\\"\"\nkind = \"sma_cross\"\norder_qty = \"1.5\"\nfast = 3\nslow = 9\ntrailing_stop_pct = \"5\"\natr_stop_mult = 2.5\natr_period = 7\nexit_after_bars = 20\n";
    let spec: TomlStrategySpec = toml::from_str(trailing).unwrap();
    assert_eq!(
        toml::from_str::<TomlStrategySpec>(&spec_toml(&spec)).unwrap(),
        spec
    );
    for name in ["sma-cross", "rsi-reversion", "breakout"] {
        let spec = resolve_strategy_spec(name, Qty::new(dec!(1))).unwrap();
        let back: TomlStrategySpec = toml::from_str(&spec_toml(&spec)).unwrap();
        assert_eq!(back.params_label(), spec.params_label());
    }

    let (_, mut run) = backtest("AUTO:AAPL", bars("AAPL", 30, wave), dec!(100));
    assert_eq!(
        run.command(),
        "stockwise backtest breakout --symbols AAPL --from 2024-01-01 --to 2024-01-30 --resolution 1d --fill close --cpcv"
    );
    run.args.strategy = "/tmp/it's mine.toml".into();
    assert!(run.command().contains(" 'it'\\''s mine.toml' "));

    run.args.size = Some("25%".into());
    assert!(run.command().ends_with("--fill close --size 25% --cpcv"));
}

#[test]
fn a_report_replaces_only_its_own_kind() {
    let dir = std::env::temp_dir().join(format!("stockwise-report-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("r.html");
    check_target(&file, false).unwrap();
    std::fs::write(&file, "my notes").unwrap();
    let err = check_target(&file, false).unwrap_err().to_string();
    assert!(err.contains("--force"), "{err}");
    check_target(&file, true).unwrap();
    std::fs::write(&file, format!("<!DOCTYPE html>{GENERATOR} 0.1\">")).unwrap();
    check_target(&file, false).unwrap();
    assert!(check_target(&dir, true).is_err());
    assert!(check_target(&dir.join("none/r.html"), true).is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_fallback_currency_is_not_named() {
    let ids = |raw: &str| vec![raw.parse::<InstrumentId>().unwrap()];
    assert_eq!(currency_label(&ids("AAPL"), Currency::USD), "USD");
    assert_eq!(
        currency_label(&ids("VWRL.L"), Currency::USD),
        "(quote currency)"
    );
}

#[tokio::test]
async fn no_index_is_loaded_for_crypto_or_foreign_shares() {
    let dir = std::env::temp_dir().join(format!("stockwise-no-index-{}", std::process::id()));
    let vault = Vault::open(&dir).unwrap();
    let feed = stockwise_venues::KeylessRouter::new().unwrap();
    for symbol in ["BTC-USD", "VWRL.L"] {
        let ids = [symbol.parse().unwrap()];
        let got = index_bars(
            &feed,
            &vault,
            &ids,
            SegmentKind::Bars1d,
            &[],
            true,
            &mut Vec::new(),
        )
        .await;
        assert!(got.unwrap_err().contains("no index"), "{symbol}");
    }
    drop(vault);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn exchange_files_are_named_and_repeated() {
    let (mut output, mut run) = backtest("AUTO:AAPL", bars("AAPL", 300, wave), dec!(100_000));
    let json = serde_json::to_value(&output).unwrap();
    assert_eq!(json["source"], "yahoo");
    assert!(json.get("missing_days").is_none());
    assert!(!run.command().contains("--source"));

    let source = crate::cli::bhavcopy::Source::Nse;
    output.source = source.name().into();
    output.missing_days = vec![MissingDays {
        symbol: "ACME.NS".into(),
        days: vec!["2026-12-14".into()],
    }];
    run.args.query.source = Some(source);
    run.config.dividends = DividendSet::new(false);
    let why = run.args.query.no_dividends().unwrap();
    explain_no_dividends(&mut output.assessment, &why);
    assert!(human(&output, &run).contains("Not counted: the NSE daily files have none"));
    let json = serde_json::to_value(&output).unwrap();
    assert_eq!(json["source"], "nse");
    assert_eq!(json["missing_days"][0]["days"][0], "2026-12-14");
    assert!(human(&output, &run).contains("Missing      : no ACME.NS prices for 2026-12-14"));
    assert!(human(&output, &run).contains("Prices       : NSE daily files, last bar 2024-10-26\n"));
    assert!(run.command().contains("--source nse"));
    let page = report_html::render(&output, &run).unwrap();
    assert!(page.contains("bars from NSE daily files"));
    assert!(page.contains("no ACME.NS prices for 2026-12-14"));
    assert!(!page.contains("free data from Yahoo Finance"));
}

#[test]
fn every_format_says_the_source_and_the_last_bar() {
    let (output, run) = backtest("AUTO:AAPL", bars("AAPL", 300, wave), dec!(100_000));
    let text = human(&output, &run);
    assert!(
        text.contains("Prices       : Yahoo Finance, last bar 2024-10-26\n"),
        "{text}"
    );
    let json = serde_json::to_value(&output).unwrap();
    assert_eq!(json["source"], "yahoo");
    assert_eq!(json["last_bar"], "2024-10-26");
    let csv = csv(&output);
    let mut rows = csv.lines();
    assert!(rows.next().unwrap().ends_with(
        ",settings_tested_before,all_tries_dsr,max_drawdown_limit_pct,limit_reached_on,return_without_limit_pct"
    ));
    assert!(
        rows.next().unwrap().ends_with(",yahoo,2024-10-26,,,,,"),
        "{csv}"
    );
}

#[test]
fn a_minute_bar_is_named_with_its_time() {
    // The last bar opened at 14:30 UTC, whichever symbol it is of.
    let mut events: Vec<MarketEvent> = bars("AAPL", 2, wave)
        .into_iter()
        .map(MarketEvent::Bar)
        .collect();
    events.reverse();
    assert_eq!(last_bar(TimeFrame::M1, &events), "2024-01-02T14:30:00Z");
    assert_eq!(last_bar(TimeFrame::D1, &events), "2024-01-02");
}

#[test]
fn each_source_of_a_basket_is_named_once() {
    let ids =
        |list: &[&str]| -> Vec<InstrumentId> { list.iter().map(|s| s.parse().unwrap()).collect() };
    let mut query = backtest("AUTO:AAPL", bars("AAPL", 60, wave), dec!(100_000))
        .1
        .args
        .query;
    assert_eq!(source_name(&query, &ids(&["AAPL", "NVDA"]), &[]), "yahoo");
    assert_eq!(
        source_name(
            &query,
            &ids(&["BTC-USD", "BINANCE:ETHUSDT", "ETH-USD"]),
            &[]
        ),
        "coinbase,binance"
    );
    query.source = Some(crate::cli::bhavcopy::Source::Nse);
    assert_eq!(source_name(&query, &ids(&["INFY.NS"]), &[]), "nse");
    query.source = None;
    let instead = [Instead {
        symbol: "AUTO:NVDA".into(),
        source: "massive".into(),
        instead_of: "yahoo".into(),
        reason: String::new(),
        last_day: String::new(),
        starts: None,
    }];
    let both = ids(&["AAPL", "NVDA"]);
    assert_eq!(source_name(&query, &both, &instead), "yahoo,massive");
    query.own = true;
    assert_eq!(source_name(&query, &ids(&["AAPL"]), &[]), "own");
}

#[test]
fn own_prices_are_named_and_repeated() {
    let (output, mut run) = backtest("AUTO:AAPL", bars("AAPL", 300, wave), dec!(100_000));
    assert!(!run.command().contains("--own-prices"));
    run.args.query.own = true;
    assert!(run.command().contains("--own-prices"));
    assert!(human(&output, &run).contains("Prices       : your own file, last bar 2024-10-26\n"));
    let page = report_html::render(&output, &run).unwrap();
    assert!(page.contains("bars from your own file"));
    assert!(page.contains("Prices are from your own file."));
    assert!(!page.contains("free data from"));
}

#[tokio::test]
async fn the_ai_server_gives_the_same_index_numbers_as_the_cli() {
    let dir = std::env::temp_dir().join(format!("sw-parity-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let vault = Vault::open(&dir.join("vault")).unwrap();
    let kind = SegmentKind::Bars1d;
    let stock = bars("AAPL", 120, wave);
    // The first 20 bars get the strategy ready. The index moves on the first day after them, so
    // leaving that day out changes its return.
    let mut index = bars("^GSPC", 120, |i| 4000 + i);
    index[20].close = Price::try_new(dec!(4400)).unwrap();
    index[20].high = index[20].close;
    for series in [&stock, &index] {
        vault
            .write_bars(&series[0].instrument, kind, series)
            .unwrap();
    }
    let limits = RiskLimits {
        max_order_notional: dec!(100_000),
        max_position_weight_pct: dec!(25),
        max_daily_loss: dec!(5000),
        kill_switch_armed: false,
    };
    let server = stockwise_mcp::StockWiseMcpServer::new(stockwise_mcp::McpContext {
        vault_dir: dir.join("vault"),
        paper_db_path: dir.join("paper.db"),
        default_currency: Currency::USD,
        starting_cash: Default::default(),
        charges: stockwise_engine::PriceList::default(),
        risk_limits: limits,
        risk_source: None,
        test_log: None,
        allow_short: false,
        max_drawdown_pct: None,
        router: None,
    });
    let args = serde_json::json!({ "strategy": "breakout", "symbol": "AAPL", "dividends": "off" });
    let served = server
        .dispatch_tool("run_backtest", args.as_object().unwrap())
        .await
        .unwrap();

    let events: Vec<MarketEvent> = stock.into_iter().map(MarketEvent::Bar).collect();
    let (earlier, events) = split_warmup(events, None, 20);
    let id: InstrumentId = "AAPL".parse().unwrap();
    // No network: both sides read the same saved bars.
    let offline = "http://127.0.0.1:1";
    let router = KeylessRouter::from_feeds(
        BinanceFeed::with_base_url(offline).unwrap(),
        CoinbaseFeed::with_base_url(offline).unwrap(),
        YahooFeed::with_base_url(offline).unwrap(),
    );
    let index = index_bars(
        &router,
        &vault,
        std::slice::from_ref(&id),
        kind,
        &events,
        false,
        &mut Vec::new(),
    )
    .await;
    let config = ReplayConfig {
        initial_cash: Money::new(dec!(100_000), Currency::USD),
        cost_model: CostModel::for_instrument(&id),
        risk_limits: limits,
        allow_short: false,
        fill_timing: FillTiming::default(),
        fill_model: FillModel::default(),
        dividends: DividendSet::new(false),
    };
    let spec = resolve_strategy_spec("breakout", Qty::new(dec!(1))).unwrap();
    let mut strategy = spec.build_warm(&earlier, config.initial_cash).unwrap();
    let result = run_replay_after(strategy.as_mut(), &earlier, &events, &config).unwrap();
    let cli = assess(&result, &events, &config, index, 20, 20, Vec::new()).unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    assert!(cli.index.is_some(), "{:?}", cli.index_note);
    assert_eq!(served["index"], serde_json::to_value(&cli.index).unwrap());
    assert_eq!(served["verdict"], cli.verdict);
}

#[test]
fn a_finished_backtest_is_kept_for_the_dashboard() {
    use crate::cli::last_test::{read, save};
    let (output, run) = backtest("AUTO:AAPL", bars("AAPL", 300, wave), dec!(100_000));
    let folder = std::env::temp_dir().join(format!("sw-kept-{}", std::process::id()));
    let path = folder.join("last-backtest.json");
    save(&path, &output, true, &run, 5);
    let kept = read(&path).unwrap();
    assert_eq!(kept.symbols, ["AAPL"]);
    assert_eq!(kept.tested_at, 5);
    assert_eq!(kept.return_pct, output.result.total_return_pct);
    assert_eq!(
        kept.hold_pct,
        Some(output.assessment.buy_and_hold.total_return_pct)
    );
    assert_eq!(kept.command, run.command());
    assert_eq!(kept.pbo.is_some(), output.cpcv.is_some());
    let names: Vec<&str> = kept.curves.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names[..2], ["This strategy", "Buy and hold"]);
    let end = kept.curves[0].points.last().unwrap().1;
    assert!((end - kept.return_pct).abs() < 0.01, "{end}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "{mode:o}");
    }
    assert_eq!(kept.note, None);

    // One with prices of Massive neither replaces it nor makes a file.
    save(&path, &output, false, &run, 6);
    assert_eq!(read(&path).unwrap().tested_at, 5);
    let fresh = folder.join("fresh.json");
    save(&fresh, &output, false, &run, 6);
    assert!(!fresh.exists());

    let missing = |symbol: &str| MissingDays {
        symbol: symbol.into(),
        days: vec!["2026-12-14".into()],
    };
    let mut warned = output.clone();
    warned.missing_days = vec![missing("TCS"), missing("INFY")];
    warned.assessment.warnings = vec![
        "AUTO:TCS.NS: nothing bought".into(),
        "AUTO:INFY.NS: too small for one share".into(),
    ];
    warned.assessment.no_trades_reason = Some("AUTO:TCS.NS: nothing bought".into());
    save(&path, &warned, true, &run, 5);
    let kept = read(&path).unwrap();
    assert_eq!(kept.no_trades.as_deref(), Some("TCS.NS: nothing bought"));
    let note = kept.note.unwrap();
    assert!(
        note.starts_with("This test has no TCS prices for 2026-12-14"),
        "{note}"
    );
    assert!(!note.contains("no INFY prices"), "{note}");
    assert!(
        note.ends_with("lists 1 more like this. Warning: INFY.NS: too small for one share."),
        "{note}"
    );
    // A folder in the way: the backtest goes on, and nothing half-written is left.
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    save(&path, &output, true, &run, 6);
    assert_eq!(read(&path), None);
    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
fn a_test_with_prices_of_massive_is_listed_without_results() {
    let (output, run) = backtest("AUTO:AAPL", bars("AAPL", 60, wave), dec!(100_000));
    let folder = std::env::temp_dir().join(format!("sw-listed-{}", std::process::id()));
    let log = stockwise_engine::TestLog::beside(&folder.join("paper.db"));
    let (specs, outputs) = ([run.spec.clone()], [output]);
    let events = bars("AAPL", 60, wave);
    let events: Vec<MarketEvent> = events.into_iter().map(MarketEvent::Bar).collect();
    for (now, kept) in [(1, true), (2, false)] {
        let ground = crate::cli::tested::Ground {
            events: &events,
            cold: 0,
            yearly: 16.0,
            now,
        };
        let before = crate::cli::tested::note(&log, &specs, &outputs, &[kept], &run, &ground);
        assert!(before.is_some());
    }
    let saved = log.read().unwrap().entries;
    let has: Vec<_> = saved.iter().map(|e| e.results.is_some()).collect();
    assert_eq!(has, [true, false]);
    // The curves are those of the report, and there are none of such prices.
    let curves = log.curves(&saved[0]).unwrap();
    assert_eq!(log.curves(&saved[1]), None);
    let (result, held) = (&outputs[0].result, &outputs[0].assessment.buy_and_hold);
    assert_eq!(curves.days.len(), 60);
    for (line, pct, fall) in [
        (
            &curves.strategy,
            result.total_return_pct,
            result.max_drawdown_pct,
        ),
        (
            curves.holding.as_ref().unwrap(),
            held.total_return_pct,
            held.max_drawdown_pct,
        ),
    ] {
        assert_eq!((line.return_pct, line.fall_pct), (pct, fall));
        let end = line.pct.last().unwrap().unwrap();
        assert!((end - pct).abs() < 0.0001, "{end} {pct}");
    }
    assert_eq!(curves.years, outputs[0].breakdown.years);
    let drawdown = saved[0].results.as_ref().unwrap().drawdown_pct;
    assert_eq!(drawdown, Some(result.max_drawdown_pct));
    assert_eq!(saved[0].settings_hash, saved[1].settings_hash);
    let _ = std::fs::remove_dir_all(&folder);
}

/// The page says what was tested, also when the settings had a stricter limit than the file.
#[test]
fn the_text_of_the_strategy_has_the_limit_that_was_used() {
    let (_, mut run) = backtest("AUTO:AAPL", bars("AAPL", 60, wave), dec!(100_000));
    let path = std::env::temp_dir().join(format!("sw-limit-{}.toml", std::process::id()));
    run.args.strategy = path.display().to_string();
    let rules = "# mine\nname = 'x'\nkind = 'rules'\norder_qty = '1'\nentry = ['close > 1']\nexit = ['close < 1']\n";
    for (own, settings, same) in [
        ("", None, true),
        ("", Some("5"), false),
        ("15", Some("5"), false),
        ("15", None, true),
    ] {
        let line = if own.is_empty() {
            String::new()
        } else {
            format!("max_drawdown_pct = '{own}'\n")
        };
        let text = format!("{rules}{line}");
        std::fs::write(&path, &text).unwrap();
        let file: TomlStrategySpec = toml::from_str(&text).unwrap();
        let limit = settings.map(|pct| pct.parse().unwrap());
        run.spec = file
            .with_max_drawdown(limit)
            .unwrap()
            .with_symbols(&run.ids);
        let said = run.strategy_text();
        assert_eq!(said == text, same, "{said}");
        assert!(said.contains("# mine"), "{said}");
        let back: TomlStrategySpec = toml::from_str(&said).unwrap();
        assert_eq!(back.max_drawdown_pct, run.spec.max_drawdown_pct, "{said}");
    }
    std::fs::remove_file(&path).unwrap();
}

/// Weeks around the new year, the last one before a Friday without trading.
#[test]
fn a_weekly_report_can_be_repeated_and_counts_a_week_in_the_year_it_closed() {
    let (output, mut run) = backtest("AUTO:AAPL", bars("AAPL", 60, wave), dec!(100_000));
    let at = |time: &str| {
        let time = DateTime::parse_from_rfc3339(time).unwrap();
        time.timestamp_nanos_opt().unwrap()
    };
    let weeks = [
        ("2025-12-22T14:30:00Z", "2025-12-26T21:00:00Z"),
        ("2025-12-29T14:30:00Z", "2026-01-02T21:00:00Z"),
        ("2026-03-30T13:30:00Z", "2026-04-02T20:00:00Z"),
    ];
    let weeks = weeks.map(|(open, close)| (at(close) - 1, at(open)));
    let years = |run: &Run| weeks.map(|(close, _)| run.year(close));
    run.opens = weeks.into();
    run.frame = TimeFrame::D1;
    assert_eq!(years(&run), [2025, 2025, 2026]);
    assert!(run.command().contains("--from 2025-12-22 --to 2026-03-30 "));
    run.frame = TimeFrame::W1;
    assert_eq!(years(&run), [2025, 2026, 2026]);
    // Good Friday is asked for too, or the last week would not be over. The report names the last trading day.
    let command = run.command();
    assert!(
        command.contains("--from 2025-12-22 --to 2026-04-03 "),
        "{command}"
    );
    assert_eq!(run.period().1, "2026-04-02");
    drop(output);
}

/// Without `--from`, the first bars get the averages ready, and the test can begin at any hour.
#[test]
fn the_command_names_a_first_day_only_when_the_test_began_with_it() {
    let (_, mut run) = backtest("AUTO:AAPL", bars("AAPL", 60, wave), dec!(100_000));
    let mut command = |frame, first: &str, from: Option<&str>| {
        let open = DateTime::parse_from_rfc3339(first).unwrap();
        let open = open.timestamp_nanos_opt().unwrap();
        run.opens = [(open + 59 * 60_000_000_000, open)].into();
        (run.frame, run.args.query.from) = (frame, from.map(Into::into));
        run.command()
    };
    let (noon, open) = ("2026-06-02T16:30:00Z", "2026-06-02T13:30:00Z");
    for frame in [TimeFrame::M1, TimeFrame::H1] {
        let said = command(frame, noon, None);
        assert!(said.contains("--symbols AAPL --to 2026-06-02 "), "{said}");
        for (first, from) in [(open, None), (noon, Some("2026-06-02"))] {
            let said = command(frame, first, from);
            assert!(
                said.contains("--from 2026-06-02 --to 2026-06-02 "),
                "{said}"
            );
        }
    }
    let said = command(TimeFrame::D1, noon, None);
    assert!(said.contains("--from 2026-06-02 "), "{said}");
}

/// Has the days of every symbol that are given to it.
struct Days(Vec<i64>);

#[async_trait::async_trait]
impl MarketFeed for Days {
    fn id(&self) -> &str {
        "made-up"
    }

    async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
        Err(VenueError::Disconnected(format!("no quote of {id}")))
    }

    async fn fetch_bars(
        &self,
        _: &InstrumentId,
        _: &str,
        _: usize,
    ) -> Result<Vec<Bar>, VenueError> {
        unreachable!("the index is asked for by its days")
    }

    async fn fetch_bars_between(
        &self,
        id: &InstrumentId,
        _: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<Vec<Bar>, VenueError> {
        let days = self
            .0
            .iter()
            .filter(|open| (from_ns..=to_ns).contains(*open));
        Ok(days.map(|open| daily(id, *open)).collect())
    }
}

fn daily(id: &InstrumentId, open_ts_ns: i64) -> Bar {
    let price = Price::try_new(dec!(100)).unwrap();
    Bar {
        instrument: id.clone(),
        open_ts_ns,
        close_ts_ns: open_ts_ns + 13 * DAY / 48 - 1,
        open: price,
        high: price,
        low: price,
        close: price,
        volume: dec!(1),
    }
}

/// The last week of the test ends on a Thursday, because Friday was a holiday.
#[tokio::test]
async fn the_index_has_the_last_week_also_before_a_holiday() {
    let first = DateTime::parse_from_rfc3339("2026-03-16T13:30:00Z").unwrap();
    let first = first.timestamp_nanos_opt().unwrap();
    let days = (0..18).filter(|n| n % 7 < 5).map(|n| first + n * DAY);
    let feed = Days(days.collect());
    let id: InstrumentId = "AAPL".parse().unwrap();
    let own: Vec<Bar> = feed.0.iter().map(|open| daily(&id, *open)).collect();
    let known = Known::of(TimeFrame::W1, None, None);
    let weeks = TimeFrame::W1.build(own, known).unwrap();
    assert_eq!(weeks.len(), 3);
    let events: Vec<MarketEvent> = weeks.into_iter().map(MarketEvent::Bar).collect();
    let dir = std::env::temp_dir().join(format!("sw-index-weeks-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let vault = Vault::open(&dir).unwrap();
    let ids = std::slice::from_ref(&id);
    let index = index_bars(
        &feed,
        &vault,
        ids,
        TimeFrame::W1,
        &events,
        false,
        &mut Vec::new(),
    )
    .await;
    let _ = std::fs::remove_dir_all(&dir);
    let index = index.unwrap();
    let ends = |bars: Vec<&Bar>| bars.iter().map(|b| b.close_ts_ns).collect::<Vec<_>>();
    let own = events.iter().filter_map(|e| match e {
        MarketEvent::Bar(bar) => Some(bar),
        _ => None,
    });
    assert_eq!(ends(index.iter().collect()), ends(own.collect()));
}

/// Two shares in one test: one sold again with a loss and a dividend, one still held.
fn two_shares() -> (BacktestOutput, Run) {
    let (mut output, mut run) = backtest("AUTO:AAPL", bars("AAPL", 300, wave), dec!(100_000));
    let ids: Vec<InstrumentId> = ["MSFT", "AAPL"].map(|s| s.parse().unwrap()).into();
    // The second one never falls below 170, so it is still held at the end.
    let mut all = bars("AAPL", 60, |i| 300 + i % 7);
    all.extend(bars("MSFT", 60, |i| 200 - i));
    all.sort_by_key(|bar| bar.close_ts_ns);
    let events: Vec<MarketEvent> = all.into_iter().map(MarketEvent::Bar).collect();
    let rules = "name = 'both'\nkind = 'rules'\norder_qty = '10'\nentry = ['close > 0']\nexit = ['close < 170']\n";
    let spec: TomlStrategySpec = toml::from_str(rules).unwrap();
    let mut config = run.config.clone();
    config.dividends.dividends = vec![Dividend {
        instrument: ids[0].clone(),
        ex_ns: 1_704_119_400_000_000_000 + 10 * DAY,
        amount: dec!(2),
    }];
    config.cost_model = CostModel::generic_bps();
    let mut strategy = spec.build().unwrap();
    output.result = run_replay(strategy.as_mut(), &events, &config).unwrap();
    output.breakdown = breakdown(&output.result, &ids, &events).unwrap();
    run.ids = ids;
    run.config = config;
    (output, run)
}

#[test]
fn the_results_of_the_shares_add_up_to_the_final_value() {
    let (output, run) = two_shares();
    let (r, shares) = (&output.result, &output.breakdown.shares);
    assert!(r.trades > 0 && r.total_dividends > Decimal::ZERO, "{r:?}");
    let sum: Decimal = shares.iter().map(|s| s.closed + s.open).sum();
    assert_eq!(sum, r.final_equity - r.initial_cash.amount);
    assert_eq!(shares.iter().map(|s| s.trades).sum::<usize>(), r.trades);
    let parts: f64 = shares.iter().map(|s| s.return_pct).sum();
    assert!((parts - r.total_return_pct).abs() < 1e-9);
    // As asked for, not the best first.
    let names: Vec<&str> = shares.iter().map(|s| s.instrument.symbol()).collect();
    assert_eq!(names, ["MSFT", "AAPL"]);
    assert_eq!(
        (shares[0].open_qty, shares[1].open_qty),
        (dec!(0), dec!(10))
    );
    assert!(shares[0].closed < Decimal::ZERO && shares[1].closed.is_zero());
    let html = report_html::render(&output, &run).unwrap();
    assert!(html.contains("<h2>Result by share</h2>"));
    let table = html.split("<h2>Result by share</h2>").nth(1).unwrap();
    assert!(table.find(">MSFT<") < table.find(">AAPL<"));

    // With one share the page has said it all already.
    let (one, run) = backtest("AUTO:AAPL", bars("AAPL", 300, wave), dec!(100_000));
    assert!(
        !report_html::render(&one, &run)
            .unwrap()
            .contains("Result by share")
    );
}

#[test]
fn the_page_and_the_json_have_the_months_and_the_deepest_falls() {
    let (output, run) = backtest("AUTO:AAPL", bars("AAPL", 300, wave), dec!(100_000));
    let b = &output.breakdown;
    let months: usize = b.years.iter().map(|y| y.months.len()).sum();
    // 1 January to 26 October 2024.
    assert_eq!((b.years.len(), months), (1, 10));
    assert!(b.years[0].months[..9].iter().all(|m| m.whole) && !b.years[0].months[9].whole);
    assert!((b.years[0].return_pct - output.result.total_return_pct).abs() < 1e-9);
    assert!((b.falls[0].depth_pct - output.result.max_drawdown_pct).abs() < 1e-9);

    let html = report_html::render(&output, &run).unwrap();
    for part in [
        "<h2>Return by month</h2>",
        "does not cover every weekday of this month",
        "<h2>The deepest falls</h2>",
    ] {
        assert!(html.contains(part), "{part}");
    }
    // A gain has a sign too, so that no colour is needed.
    let table = html.split("<h2>Return by month</h2>").nth(1).unwrap();
    let table = table.split("</table>").next().unwrap();
    assert!(
        table.contains("<td>+") && table.contains("%*</td>"),
        "{table}"
    );
    let json = serde_json::to_value(&output).unwrap();
    assert_eq!(
        json["breakdown"]["years"][0]["months"]
            .as_array()
            .unwrap()
            .len(),
        10
    );
    assert!(json["breakdown"]["falls"][0]["from"].is_string());
    // The text in the terminal stays short.
    let text = human(&output, &run);
    assert!(
        !text.contains("month") && !text.contains("deepest"),
        "{text}"
    );
}

#[test]
fn the_page_and_the_json_say_why_positions_were_closed() {
    let (output, run) = backtest("AUTO:AAPL", bars("AAPL", 300, wave), dec!(100_000));
    let html = report_html::render(&output, &run).unwrap();
    let table = html
        .split("<h2>Why positions were closed</h2>")
        .nth(1)
        .unwrap();
    let table = table.split("</section>").next().unwrap();
    assert!(table.contains("<td class=\"l\">exit rule</td>"), "{table}");
    // The condition stands beside each trade, escaped.
    assert!(html.contains("close &lt; lowest(20)") && html.contains("close &gt; highest(20)"));
    let json = serde_json::to_value(&output).unwrap();
    let sale = &json["breakdown"]["sales"][0];
    assert_eq!(sale["reason"]["kind"], "exit_rule");
    assert!(sale["best_pct"].is_string() && sale["worst_pct"].is_string());
    assert_eq!(
        json["breakdown"]["reasons"][0]["sales"],
        output.result.trades
    );
    let text = human(&output, &run);
    assert!(!text.contains("lowest(20)"), "{text}");
}

/// The run as with `--report`, which keeps the prices for the charts.
fn with_prices(mut run: Run, shares: &[(&str, Vec<Bar>)]) -> Run {
    run.prices = shares
        .iter()
        .map(|(symbol, bars)| {
            let closes = bars.iter().map(|b| (b.open_ts_ns, b.close.as_decimal()));
            (symbol.parse().unwrap(), closes.collect())
        })
        .collect();
    run
}

#[test]
fn buys_and_sells_are_drawn_on_the_price() {
    let prices = bars("AAPL", 300, wave);
    let (output, run) = backtest("AUTO:AAPL", prices.clone(), dec!(100_000));
    assert!(
        !report_html::render(&output, &run)
            .unwrap()
            .contains("on the price")
    );
    let run = with_prices(run, &[("AAPL", prices)]);
    let html = report_html::render(&output, &run).unwrap();
    let chart = html
        .split("<h2>Buys and sells on the price</h2>")
        .nth(1)
        .unwrap();
    let chart = chart.split("</section>").next().unwrap();
    let marks = |class: &str| {
        let path = chart.split(&format!("<path class=\"{class}\" d=\"")).nth(1);
        path.map_or(0, |p| p.split('"').next().unwrap().matches('M').count())
    };
    let bought = output
        .result
        .fills
        .iter()
        .filter(|f| f.side == Side::Buy)
        .count();
    // Every one is there: a buy points up and a sale down, whatever their colours are.
    assert!(bought > 0);
    assert_eq!(
        (marks("mb"), marks("ms")),
        (bought, output.result.fills.len() - bought)
    );
    assert!(chart.contains("l5 9h-10z") && chart.contains("l5 -9h-10z"));
    // One share is not folded.
    assert!(!chart.contains("<details>"));
    assert!(!html.contains("<script") && !html.contains("NaN"));
}

#[test]
fn each_traded_share_has_a_folded_chart_and_marks_left_out_are_counted() {
    let (mut output, run) = two_shares();
    let share = |symbol: &str| bars(symbol, 60, |i| 200 - i);
    let shares = [
        ("MSFT", share("MSFT")),
        ("AAPL", share("AAPL")),
        ("IDLE", share("IDLE")),
    ];
    let run = with_prices(run, &shares);
    let html = report_html::render(&output, &run).unwrap();
    assert_eq!(html.matches("<details><summary>").count(), 2);
    assert!(!html.contains("<summary>IDLE</summary>"));

    let one = output.result.fills[0].clone();
    output.result.fills = vec![one; 1_200];
    let html = report_html::render(&output, &run).unwrap();
    assert!(html.contains("The first 200 buys and sells are not drawn, only the newest 1000."));
}

#[test]
fn prices_that_may_not_be_passed_on_are_not_drawn() {
    let (mut output, run) = two_shares();
    let share = |symbol: &str| bars(symbol, 60, |i| 200 - i);
    let run = with_prices(run, &[("MSFT", share("MSFT")), ("AAPL", share("AAPL"))]);
    let charts = |html: &str| html.matches("aria-label=\"Closing price of").count();
    assert_eq!(charts(&report_html::render(&output, &run).unwrap()), 2);
    let second = |id: &InstrumentId| stockwise_venues::Instead {
        symbol: id.to_string(),
        source: "massive".into(),
        instead_of: "yahoo".into(),
        reason: "it did not answer".into(),
        last_day: "2024-02-29".into(),
        starts: None,
    };
    output.instead = vec![second(&run.ids[0])];
    let html = report_html::render(&output, &run).unwrap();
    assert_eq!(charts(&html), 1);
    assert!(html.contains("No chart for MSFT: the prices are from the second source"));
    output.instead.push(second(&run.ids[1]));
    let html = report_html::render(&output, &run).unwrap();
    assert_eq!(charts(&html), 0);
    assert!(html.contains("No chart for MSFT, AAPL:"));
}

#[test]
fn the_years_and_months_of_the_page_are_those_at_the_exchange() {
    // The last of these bars opens on 31 December 2024 at 14:30 UTC, when it is the next day in Sydney.
    let (output, run) = backtest("BHP.AX", bars("BHP.AX", 366, wave), dec!(100_000));
    let years: Vec<i32> = output.breakdown.years.iter().map(|y| y.year).collect();
    assert_eq!(years, [2024, 2025]);
    let html = report_html::render(&output, &run).unwrap();
    for title in ["Return by year", "Return by month"] {
        let table = html.split(&format!("<h2>{title}</h2>")).nth(1).unwrap();
        let table = table.split("</table>").next().unwrap();
        assert!(
            table.contains("<td class=\"l\">2025</td>"),
            "{title}: {table}"
        );
    }
}

/// Weeks have no table by month, because a week can lie in two of them. Years and falls go by the close.
#[test]
fn a_weekly_test_has_no_months_and_its_falls_are_on_the_day_of_the_close() {
    let id: InstrumentId = "AAPL".parse().unwrap();
    let first = DateTime::parse_from_rfc3339("2025-12-01T14:30:00Z").unwrap();
    let first = first.timestamp_nanos_opt().unwrap();
    let days = (0..70).filter(|n| n % 7 < 5);
    let own: Vec<Bar> = days
        .map(|n| {
            let mut bar = daily(&id, first + n * DAY);
            // It falls in the week that begins in one year and ends in the next.
            bar.close = Price::try_new(if n < 28 { dec!(100) } else { dec!(80) }).unwrap();
            bar.low = bar.close;
            bar
        })
        .collect();
    let weeks = TimeFrame::W1.build(own, Known::of(TimeFrame::W1, None, None));
    let events: Vec<MarketEvent> = weeks.unwrap().into_iter().map(MarketEvent::Bar).collect();
    let rules = "name = 'all'\nkind = 'rules'\norder_qty = '10'\nentry = ['close > 1']\nexit = ['close < 1']\n";
    let spec: TomlStrategySpec = toml::from_str(rules).unwrap();
    let (_, run) = backtest("AUTO:AAPL", bars("AAPL", 60, wave), dec!(100_000));
    let result = run_replay(spec.build().unwrap().as_mut(), &events, &run.config).unwrap();
    let parts = breakdown(&result, &[id], &events).unwrap();
    assert!(parts.years.is_empty());
    // Fridays: the end of the first week, and that of the week from 29 December 2025.
    let fall = &parts.falls[0];
    let days = [fall.from, fall.lowest].map(|day| day.to_string());
    assert_eq!(days, ["2025-12-05", "2026-01-02"]);
}
