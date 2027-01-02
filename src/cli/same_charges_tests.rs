//! The same trade costs the same wherever it is made, whichever price list the settings name.

use super::*;
use crate::cli::{kite_order, runtime};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use stockwise_engine::{
    Charges, CostEstimate, resolve_strategy_spec, run_replay_after, split_warmup,
};
use stockwise_mcp::{McpContext, StockWiseMcpServer};
use stockwise_venues::{
    BinanceFeed, CoinbaseFeed, KeylessRouter, SymbolState, SymbolStatus, YahooFeed,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const INFY: &str = "INFY.NS";
/// Quoted in pence.
const VODAFONE: &str = "VOD.L";

/// What the round trip costs: 10 shares bought at the market, then sold, at a price of 1000.
#[derive(Debug, Clone, PartialEq)]
struct Paid {
    /// Of the buy and of the sale, each charge by itself, unrounded.
    charges: [Charges; 2],
    /// The same two as booked.
    fees: [Decimal; 2],
}

impl Paid {
    /// The two fills in `fees`, and each charge of the cost model that was used.
    fn with(model: &CostModel, fees: [Decimal; 2]) -> Self {
        // 5 basis points of slippage on 10 shares at 1000.
        let charges = [(Side::Buy, dec!(10005)), (Side::Sell, dec!(9995))];
        Self {
            charges: charges.map(|(side, value)| model.charges(side, value)),
            fees,
        }
    }

    /// The fills of the account at `db`, whose waiting order has stored its cost model.
    fn on_paper(db: &Path) -> Self {
        let mut fills = PaperBackplane::open(db).unwrap().recent_fills(9).unwrap();
        fills.reverse();
        Self::with(&waiting_model(db), fees(&fills))
    }
}

fn fees(fills: &[Fill]) -> [Decimal; 2] {
    let [buy, sell] = fills else {
        panic!("not one round trip: {fills:?}");
    };
    assert_eq!((buy.side, sell.side), (Side::Buy, Side::Sell));
    assert_eq!(buy.fill_price, px(dec!(1000.5)));
    assert_eq!(sell.fill_price, px(dec!(999.5)));
    [buy.fee.amount, sell.fee.amount]
}

/// The cost model saved with the one order that waits.
fn waiting_model(db: &Path) -> CostModel {
    let conn = rusqlite::Connection::open(db).unwrap();
    let sql = "SELECT cost_model FROM orders WHERE status IN ('open', 'accepted')";
    let text: String = conn.query_row(sql, [], |row| row.get(0)).unwrap();
    serde_json::from_str(&text).unwrap()
}

/// A settings file, and an empty folder for the accounts and the vault.
struct Desk {
    dir: Db,
    cfg: WorkspaceConfig,
    price: Arc<AtomicI64>,
    feed: KeylessRouter,
}

impl Desk {
    /// A Yahoo-shaped venue on localhost gives every share the same price, 1000 at first.
    async fn new(tag: &str, settings: &str) -> Self {
        let dir = Db::new(tag);
        std::fs::create_dir_all(&dir.0).unwrap();
        std::fs::write(dir.0.join("stockwise.toml"), settings).unwrap();
        let cfg = WorkspaceConfig::load_from_str(settings).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let price = Arc::new(AtomicI64::new(1000));
        let now = Arc::clone(&price);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0_u8; 4096];
                let n = socket.read(&mut request).await.unwrap_or(0);
                let last = now.load(Ordering::Relaxed);
                let mut meta = json!({ "regularMarketPrice": last, "chartPreviousClose": last });
                if String::from_utf8_lossy(&request[..n]).contains(VODAFONE) {
                    meta["currency"] = "GBp".into();
                }
                let body =
                    json!({ "chart": { "error": null, "result": [{ "meta": meta }] } }).to_string();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        let feed = KeylessRouter::from_feeds(
            BinanceFeed::with_base_url(&url).unwrap(),
            CoinbaseFeed::with_base_url(&url).unwrap(),
            YahooFeed::with_base_url(&url).unwrap(),
        );
        Self {
            dir,
            cfg,
            price,
            feed,
        }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.0.join(name)
    }

    /// The AI server as `mcp` starts it, on the account `db`.
    fn server(&self, db: &str) -> McpContext {
        McpContext {
            vault_dir: self.file("vault"),
            paper_db_path: self.file(db),
            router: Some(self.feed.clone()),
            ..runtime::mcp_context(&self.cfg, Some(&self.file("stockwise.toml")))
        }
    }

    /// `stockwise order`.
    async fn order(
        &self,
        db: &str,
        side: Side,
        limit: Option<&str>,
        dry_run: bool,
        intraday: bool,
    ) -> Option<crate::cli::OrderPreview> {
        paper::order_on(
            self.feed.clone(),
            self.file(db),
            &self.cfg,
            side,
            INFY,
            "10",
            limit,
            dry_run,
            intraday,
            OutputFormat::Json,
        )
        .await
        .unwrap()
    }

    /// `stockwise order --dry-run`: what it prints.
    async fn dry_run(&self, db: &str, side: Side, intraday: bool) -> CostEstimate {
        let shown = self.order(db, side, None, true, intraday).await;
        shown.unwrap().costs.unwrap()
    }

    /// `stockwise order check`, which always means Zerodha.
    async fn check(&self, side: &str, product: &str) -> Value {
        let form = json!({
            "exchange": "NSE", "order_type": "MARKET", "price": "0", "product": product,
            "quantity": "10", "tradingsymbol": "INFY", "transaction_type": side, "validity": "DAY"
        });
        let input = json!({
            "body": { "form": form }, "dry_run": true, "method": "POST",
            "next": "add --confirm to place the order", "path": "/orders/regular", "query": []
        });
        let now_ns = WallClock::new().now_ns();
        let input = input.to_string();
        let report = kite_order::check(&self.cfg.risk, &input, &self.feed, now_ns).await;
        serde_json::to_value(report.unwrap()).unwrap()
    }

    /// Orders of the command line: what a dry run shows, and what is booked.
    async fn by_order(&self) -> [Paid; 2] {
        let db = "order.db";
        let buy = self.dry_run(db, Side::Buy, false).await;
        self.order(db, Side::Buy, None, false, false).await;
        let sell = self.dry_run(db, Side::Sell, false).await;
        self.order(db, Side::Sell, None, false, false).await;
        self.order(db, Side::Buy, Some("900"), false, false).await;
        let shown = Paid {
            charges: [buy.charges, sell.charges],
            fees: [buy.fees, sell.fees],
        };
        [shown, Paid::on_paper(&self.file(db))]
    }

    /// The same two for the AI server.
    async fn by_ai_server(&self) -> [Paid; 2] {
        let server = StockWiseMcpServer::new(self.server("ai.db"));
        let (mut charges, mut fees) = (Vec::new(), Vec::new());
        for side in ["buy", "sell"] {
            let order = json!({ "side": side, "symbol": INFY, "qty": "10" });
            let shown = call(&server, "preview_order", &order).await;
            let costs: CostEstimate = serde_json::from_value(shown["costs"].clone()).unwrap();
            charges.push(costs.charges);
            fees.push(costs.fees);
            call(&server, "place_paper_order", &order).await;
        }
        let waits = json!({ "side": "buy", "symbol": INFY, "qty": "10", "limit": "900" });
        call(&server, "place_paper_order", &waits).await;
        let shown = Paid {
            charges: charges.try_into().unwrap(),
            fees: fees.try_into().unwrap(),
        };
        [shown, Paid::on_paper(&self.file("ai.db"))]
    }

    /// The order ticket of the desk.
    fn by_desk(&self) -> Paid {
        let db = self.file("desk.db");
        let mut state = runtime::desk_state(&self.cfg, &[INFY.into()]).unwrap();
        let tick = Tick {
            instrument: inst(INFY),
            ts_ns: WallClock::new().now_ns(),
            last: px(dec!(1000)),
            size: Qty::ZERO,
            bid: None,
            ask: None,
            session: SessionState::Regular,
        };
        state.apply_quote(&tick);
        state.sync_feed(|id| {
            Some(SymbolState {
                instrument: id.clone(),
                status: SymbolStatus::Polling,
                stale: false,
                error: None,
                latest: Some(tick.clone()),
                streamed: 0,
                polled: 1,
                dropped: 0,
                outages: 0,
                outage: Duration::ZERO,
                stream_error: None,
                stream_drops: 0,
                stream_down: Duration::ZERO,
            })
        });
        let mut paper = PaperBackplane::open(&db).unwrap();
        for (seq, side, limit) in [
            (1, Side::Buy, None),
            (2, Side::Sell, None),
            (3, Side::Buy, Some(dec!(900))),
        ] {
            stockwise_tui::handle_submit_order(
                &mut state,
                &mut paper,
                &self.cfg.risk,
                INFY.into(),
                side,
                dec!(10),
                limit,
                seq,
            );
        }
        Paid::on_paper(&db)
    }

    /// A strategy that makes the round trip on [`days`].
    fn strategy(&self) -> stockwise_engine::TomlStrategySpec {
        let path = self.file("trip.toml");
        let text =
            "name = \"trip\"\nkind = \"sma_cross\"\norder_qty = \"10\"\nfast = 2\nslow = 5\n";
        std::fs::write(&path, text).unwrap();
        resolve_strategy_spec(path.to_str().unwrap(), Qty::new(dec!(1)))
            .unwrap()
            .with_symbols(&[inst(INFY)])
    }

    /// `stockwise backtest`.
    fn by_backtest(&self) -> Paid {
        let (cost_model, currency) = runtime::one_market(&[inst(INFY)], &self.cfg)
            .unwrap()
            .unwrap();
        let cfg = ReplayConfig {
            initial_cash: Money::new(dec!(100000), currency),
            cost_model,
            risk_limits: self.cfg.risk,
            allow_short: false,
            fill_timing: FillTiming::NextOpen,
            fill_model: stockwise_engine::FillModel::Fixed,
            dividends: Default::default(),
        };
        let spec = self.strategy();
        let events = days().into_iter().map(MarketEvent::Bar).collect();
        let (earlier, events) = split_warmup(events, None, spec.warmup_bars());
        let mut strategy = spec.build_warm(&earlier, cfg.initial_cash).unwrap();
        let result = run_replay_after(strategy.as_mut(), &earlier, &events, &cfg).unwrap();
        Paid::with(&cfg.cost_model, fees(&result.fills))
    }

    /// The backtest of the AI server, which names the fees and not their parts.
    async fn by_ai_backtest(&self) -> [Decimal; 2] {
        let ctx = McpContext {
            router: None,
            ..self.server("none.db")
        };
        self.strategy();
        Vault::open(&ctx.vault_dir)
            .unwrap()
            .write_bars(&inst(INFY), SegmentKind::Bars1d, &days())
            .unwrap();
        let args = json!({
            "strategy": self.file("trip.toml"), "symbol": INFY, "slippage": "fixed",
            "dividends": "off"
        });
        let report = call(&StockWiseMcpServer::new(ctx), "run_backtest", &args).await;
        let fills: Vec<Fill> = serde_json::from_value(report["fills"].clone()).unwrap();
        fees(&fills)
    }

    /// `stockwise run`, stopped once while its first order waits for the next session.
    async fn by_run(&self) -> Paid {
        let db = Db::new(&format!("{:?}-same-charges", self.cfg.charges));
        let mut days = days();
        // Without a volume nothing is added for the size, as with the quotes of the local venue.
        for day in &mut days {
            day.volume = Decimal::ZERO;
        }
        let session = Session1 {
            charges: self.cfg.charges,
            ..Session1::daily(&days)
        };
        let strategy = || self.strategy().build().unwrap();
        // The first one stays on until the closing auction is over.
        let (start, decided) = (after(&days, 5), after(&days, 6) + 30 * MINUTE_NS);
        let sold = days[9].open_ts_ns + 10 * MINUTE_NS;
        session.run(&db, strategy(), start, decided).await;
        let model = waiting_model(&db.0.join("paper.db"));
        session.run(&db, strategy(), decided, sold).await;
        Paid::with(&model, fees(&db.fills()))
    }
}

async fn call(server: &StockWiseMcpServer, tool: &str, args: &Value) -> Value {
    let args = args.as_object().unwrap();
    server.dispatch_tool(tool, args).await.unwrap()
}

/// Ten sessions in Mumbai that all open at 1000. The close is higher on the 7th day and lower after
/// it, so that the averages of [`Desk::strategy`] cross once each way.
fn days() -> Vec<Bar> {
    let monday = at("2026-03-02T03:45:00Z");
    (0..)
        .map(|day| monday + day * DAY_NS)
        .filter(|open| (open / DAY_NS + 3) % 7 < 5)
        .take(10)
        .enumerate()
        .map(|(n, open_ts_ns)| {
            let close = match n {
                0..6 => dec!(1000),
                6 => dec!(1010),
                _ => dec!(990),
            };
            Bar {
                instrument: inst(INFY),
                open_ts_ns,
                close_ts_ns: open_ts_ns + 25 * HOUR_NS / 4 - 1,
                open: px(dec!(1000)),
                high: px(dec!(1010)),
                low: px(dec!(990)),
                close: px(close),
                volume: dec!(1000000),
            }
        })
        .collect()
}

/// The loop of `run` lives in simulated time, which would end every request to the local venue.
fn in_simulated_time<T>(work: impl Future<Output = T>) -> T {
    let mut builder = tokio::runtime::Builder::new_current_thread();
    let runtime = builder.enable_all().start_paused(true).build().unwrap();
    runtime.block_on(work)
}

fn in_real_time<T>(work: impl Future<Output = T>) -> T {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    let runtime = builder.worker_threads(2).enable_all().build().unwrap();
    runtime.block_on(work)
}

#[test]
fn one_order_costs_the_same_everywhere() {
    // By hand. A buy of 10,005 at Zerodha: STT 0.1%, exchange 0.00307%, SEBI 0.0001%, GST 18% of
    // those two, stamp duty 0.015%. A sale of 9,995 pays no stamp duty and 15.34 to the depository.
    let zerodha = [
        [
            dec!(0),
            dec!(10.005),
            dec!(0.3071535),
            dec!(0.010005),
            dec!(0.05708853),
            dec!(1.50075),
            dec!(0),
        ],
        [
            dec!(0),
            dec!(9.995),
            dec!(0.3068465),
            dec!(0.009995),
            dec!(0.05703147),
            dec!(0),
            dec!(15.34),
        ],
    ];
    // The usual charges: brokerage 0.1%, exchange 0.00297%, depository 15.93.
    let usual = [
        [
            dec!(10.005),
            dec!(10.005),
            dec!(0.2971485),
            dec!(0.010005),
            dec!(1.85618763),
            dec!(1.50075),
            dec!(0),
        ],
        [
            dec!(9.995),
            dec!(9.995),
            dec!(0.2968515),
            dec!(0.009995),
            dec!(1.85433237),
            dec!(0),
            dec!(15.93),
        ],
    ];
    // Groww: brokerage 0.1%, exchange 0.00307%, depository 20 and GST on it.
    let groww = [
        [
            dec!(10.005),
            dec!(10.005),
            dec!(0.3071535),
            dec!(0.010005),
            dec!(1.85798853),
            dec!(1.50075),
            dec!(0),
        ],
        [
            dec!(9.995),
            dec!(9.995),
            dec!(0.3068465),
            dec!(0.009995),
            dec!(1.85613147),
            dec!(0),
            dec!(23.60),
        ],
    ];
    let charges = |[brokerage, stt, exchange, sebi, gst, stamp, dp]: [Decimal; 7]| Charges {
        brokerage,
        stt,
        exchange,
        sebi,
        gst,
        stamp,
        dp,
    };
    for (settings, by_hand, fees) in [
        (
            "charges = \"zerodha\"\n",
            zerodha,
            [dec!(11.88), dec!(25.71)],
        ),
        ("charges = \"groww\"\n", groww, [dec!(23.69), dec!(45.76)]),
        ("", usual, [dec!(23.67), dec!(38.08)]),
    ] {
        let want = Paid {
            charges: by_hand.map(charges),
            fees,
        };
        let (desk, mut got) = in_real_time(async {
            let desk = Desk::new(&format!("same-{}", settings.len()), settings).await;
            let [dry_run, order] = desk.by_order().await;
            let [ai_preview, ai_order] = desk.by_ai_server().await;
            assert_eq!(
                desk.by_ai_backtest().await,
                want.fees,
                "AI backtest, {settings:?}"
            );
            let mut got = vec![
                ("order --dry-run", dry_run),
                ("order", order),
                ("preview_order", ai_preview),
                ("place_paper_order", ai_order),
                ("desk", desk.by_desk()),
                ("backtest", desk.by_backtest()),
            ];
            if desk.cfg.charges == PriceList::Zerodha {
                let (buy, sell) = (
                    desk.check("BUY", "CNC").await,
                    desk.check("SELL", "CNC").await,
                );
                let read = |report: &Value, key: &str| report[key].clone();
                let part = |report| serde_json::from_value(read(report, "charges")).unwrap();
                let fee = |report| serde_json::from_value(read(report, "fees")).unwrap();
                let paid = Paid {
                    charges: [part(&buy), part(&sell)],
                    fees: [fee(&buy), fee(&sell)],
                };
                got.push(("order check", paid));
            }
            (desk, got)
        });
        got.push(("run", in_simulated_time(desk.by_run())));
        for (place, paid) in got {
            assert_eq!(paid, want, "{place}, {settings:?}");
        }
    }
}

#[tokio::test]
async fn an_intraday_order_pays_the_brokers_intraday_charges() {
    let desk = Desk::new("same-intraday", "charges = \"zerodha\"\n").await;
    let shown = desk.dry_run("order.db", Side::Buy, true).await;
    assert_eq!(shown.model, "zerodha-intraday");
    // Of 10,005: brokerage 0.03%, exchange 0.00307%, SEBI 0.0001%, GST 18%, stamp duty 0.003%.
    assert_eq!(shown.fees, dec!(4.22));
    let checked = desk.check("BUY", "MIS").await;
    assert_eq!(
        serde_json::to_value(shown.charges).unwrap(),
        checked["charges"]
    );

    let server = StockWiseMcpServer::new(desk.server("ai.db"));
    let order = json!({ "side": "buy", "symbol": INFY, "qty": "10", "intraday": true });
    let costs = call(&server, "preview_order", &order).await["costs"].clone();
    assert_eq!(costs, serde_json::to_value(&shown).unwrap());
    call(&server, "place_paper_order", &order).await;
    desk.order("order.db", Side::Buy, None, false, true).await;
    for db in ["order.db", "ai.db"] {
        let fills = PaperBackplane::open(&desk.file(db))
            .unwrap()
            .recent_fills(9);
        assert_eq!(fills.unwrap()[0].fee.amount, shown.fees, "{db}");
    }
}

#[tokio::test]
async fn a_waiting_order_keeps_the_charges_it_was_placed_with() {
    let mut desk = Desk::new("kept-charges", "").await;
    let db = "kept.db";
    desk.order(db, Side::Buy, Some("900"), false, false).await;
    let placed = waiting_model(&desk.file(db));
    assert_eq!(placed.name, "in-delivery");

    // The settings change, and other programs with the new ones open the account.
    let settings = "charges = \"zerodha\"\n";
    std::fs::write(desk.file("stockwise.toml"), settings).unwrap();
    desk.cfg = WorkspaceConfig::load_from_str(settings).unwrap();
    desk.order(db, Side::Buy, None, false, false).await;
    assert_eq!(waiting_model(&desk.file(db)), placed);
    desk.price.store(900, Ordering::Relaxed);
    let server = StockWiseMcpServer::new(desk.server(db));
    let fills = || {
        let paper = PaperBackplane::open(&desk.file(db)).unwrap();
        paper.recent_fills(9).unwrap()
    };
    call(&server, "get_paper_positions", &json!({})).await;
    if fills().len() < 2 {
        // A quarter of an hour can begin between the look for splits and the quote. Such a quote does not count,
        // because it can be of new shares, and the order waits for the next look.
        call(&server, "get_paper_positions", &json!({})).await;
    }
    let fills = fills();
    let [late, new] = &fills[..] else {
        panic!("{fills:?}");
    };
    // 9,000 at the old charges: brokerage 9, STT 9, exchange 0.2673, SEBI 0.009, GST, stamp 1.35.
    assert_eq!(
        (late.fill_price, late.fee.amount),
        (px(dec!(900)), dec!(21.30))
    );
    assert_eq!(
        (new.fill_price, new.fee.amount),
        (px(dec!(1000.5)), dec!(11.88))
    );
}

/// A broker's list for India says nothing about London, so the tax there counts with every list.
#[tokio::test]
async fn london_shares_pay_stamp_duty_whatever_the_broker() {
    for (tag, settings) in [
        ("london-usual", ""),
        ("london-zerodha", "charges = \"zerodha\"\n"),
    ] {
        let desk = Desk::new(tag, settings).await;
        let server = StockWiseMcpServer::new(desk.server("ai.db"));
        let order = json!({ "side": "buy", "symbol": VODAFONE, "qty": "100" });
        let shown = call(&server, "preview_order", &order).await;
        let costs: CostEstimate = serde_json::from_value(shown["costs"].clone()).unwrap();
        assert_eq!(costs.model, "uk-shares", "{settings:?}");
        // 100 shares at 10 pounds with 0.1% slippage: 0.5% of 1,001.
        assert_eq!(costs.charges.stamp, dec!(5.005), "{settings:?}");
        call(&server, "place_paper_order", &order).await;
        paper::order_on(
            desk.feed.clone(),
            desk.file("order.db"),
            &desk.cfg,
            Side::Buy,
            VODAFONE,
            "100",
            None,
            false,
            false,
            OutputFormat::Json,
        )
        .await
        .unwrap();
        for db in ["ai.db", "order.db"] {
            let fills = PaperBackplane::open(&desk.file(db))
                .unwrap()
                .recent_fills(9);
            // And 0.25% for the broker.
            let fee = fills.unwrap()[0].fee;
            assert_eq!(
                fee,
                Money::new(dec!(7.51), Currency::GBP),
                "{db}, {settings:?}"
            );
        }
        let pence = stockwise_types::QuoteUnit::from_feed("GBp").unwrap();
        let id = inst(VODAFONE).with_unit(pence);
        let (tested, currency) = runtime::one_market(std::slice::from_ref(&id), &desk.cfg)
            .unwrap()
            .unwrap();
        assert_eq!((tested, currency), (CostModel::uk_shares(), Currency::GBP));
        // What `run` and the desk ask.
        assert_eq!(desk.cfg.charges.for_instrument(&id), CostModel::uk_shares());
    }
}

/// `order --stop` from the command to the fill: shown first, refused on the wrong side, and filled at the price that
/// was there when the next program looked.
#[tokio::test]
async fn a_stop_order_waits_and_fills_at_the_real_price() {
    let desk = Desk::new("stop", "charges = \"zerodha\"\n").await;
    let db = "stop.db";
    let send = async |side, stop, limit, dry_run| {
        let terms = paper::Terms {
            limit,
            stop: Some(stop),
            note: Some("below  the support"),
        };
        paper::order_at(
            desk.feed.clone(),
            desk.file(db),
            &desk.cfg,
            side,
            INFY,
            "10",
            terms,
            dry_run,
            false,
            OutputFormat::Json,
        )
        .await
    };
    desk.order(db, Side::Buy, None, false, false).await;

    for dry_run in [true, false] {
        for (side, stop, limit, why) in [
            (Side::Sell, "1000", None, "waits for a lower price"),
            (Side::Buy, "900", None, "waits for a higher price"),
            (Side::Sell, "950", Some("960"), "above the stop"),
        ] {
            let err = send(side, stop, limit, dry_run).await.unwrap_err();
            assert!(err.to_string().contains(why), "{err:#}");
        }
    }
    // It would wait, and intraday charges are for one day.
    for dry_run in [true, false] {
        let (format, prices) = (
            OutputFormat::Json,
            paper::Terms {
                stop: Some("950"),
                ..Default::default()
            },
        );
        let (feed, file) = (desk.feed.clone(), desk.file(db));
        let sent = paper::order_at(
            feed,
            file,
            &desk.cfg,
            Side::Sell,
            INFY,
            "10",
            prices,
            dry_run,
            true,
            format,
        );
        let err = sent.await.unwrap_err();
        assert!(format!("{err:#}").contains("intraday"), "{err:#}");
    }
    let shown = send(Side::Sell, "950", None, true).await.unwrap().unwrap();
    let shown = shown.preview;
    assert_eq!((shown.stop.as_deref(), shown.limit), (Some("950"), None));
    // At the stop, with 5 basis points of slippage.
    assert_eq!(shown.costs.unwrap().fill_price, dec!(949.525));
    let open = || {
        let paper = PaperBackplane::open(&desk.file(db)).unwrap();
        paper.open_orders().unwrap()
    };
    assert!(open().is_empty(), "a dry run places nothing");

    send(Side::Sell, "950", None, false).await.unwrap();
    let waiting = open();
    let trigger = px(dec!(950));
    assert_eq!(waiting[0].order_type, OrderType::Stop { trigger });
    assert_eq!(waiting[0].tif, TimeInForce::Gtc);
    let notes = PaperBackplane::open(&desk.file(db)).unwrap().order_notes();
    let notes = notes.unwrap();
    assert_eq!(notes.len(), 1, "only the order that was placed has one");
    let rows = paper::status_json(&[], &waiting, &notes).unwrap();
    assert_eq!(rows[0]["note"], "below the support");
    assert_eq!(rows[0]["order_type"], "stop");
    assert_eq!(rows[0]["trigger_price"], "950");

    // The price falls through the stop while nobody looks.
    desk.price.store(900, Ordering::Relaxed);
    let server = StockWiseMcpServer::new(desk.server(db));
    call(&server, "get_paper_positions", &json!({})).await;
    let fills = PaperBackplane::open(&desk.file(db))
        .unwrap()
        .recent_fills(9)
        .unwrap();
    assert_eq!(
        (fills[0].side, fills[0].fill_price),
        (Side::Sell, px(dec!(899.55)))
    );
    assert!(open().is_empty());
}

/// What `order ... --limit 100 --dry-run` shows for one share of a new account.
#[tokio::test]
async fn a_dry_run_says_what_it_would_do() {
    let desk = Desk::new("dry-run-text", "").await;
    let dry_run = async |side, symbol| {
        let terms = paper::Terms {
            limit: Some("100"),
            ..Default::default()
        };
        paper::order_at(
            desk.feed.clone(),
            desk.file("none.db"),
            &desk.cfg,
            side,
            symbol,
            "1",
            terms,
            true,
            false,
            OutputFormat::Human,
        )
        .await
        .unwrap()
        .unwrap()
    };
    let bought = dry_run(Side::Buy, "AAPL").await;
    let text = crate::cli::order_preview_text(&bought.preview);
    assert!(
        text.starts_with("[validated] BUY 1 AUTO:AAPL @ 100\n"),
        "{text}"
    );
    // No internal label.
    assert!(!text.to_lowercase().contains("phase"), "{text}");
    assert!(bought.notes.is_empty(), "{:?}", bought.notes);

    // Nothing is held.
    let sold = dry_run(Side::Sell, "TSLA").await;
    let [note] = &sold.notes[..] else {
        panic!("{:?}", sold.notes);
    };
    assert!(note.contains("would open a short position"), "{note}");
    assert!(!desk.file("none.db").exists());
}

/// A note that is too long is refused before anything is asked for or bought.
#[tokio::test]
async fn an_order_with_too_long_a_note_is_not_placed() {
    let desk = Desk::new("long-note", "charges = \"zerodha\"\n").await;
    let note = "x".repeat(501);
    for dry_run in [true, false] {
        let terms = paper::Terms {
            note: Some(&note),
            ..Default::default()
        };
        let sent = paper::order_at(
            desk.feed.clone(),
            desk.file("note.db"),
            &desk.cfg,
            Side::Buy,
            INFY,
            "10",
            terms,
            dry_run,
            false,
            OutputFormat::Json,
        );
        let err = sent.await.unwrap_err();
        assert!(err.to_string().contains("500 are the most"), "{err:#}");
        assert!(!desk.file("note.db").exists());
    }
}
