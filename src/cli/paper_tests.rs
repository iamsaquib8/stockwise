use super::*;
use async_trait::async_trait;
use stockwise_types::{Bar, MarketEvent, StartingCash};
use stockwise_venues::waiting::{Quotes, fetch_marks, strategy_order_id};

const MINUTE_NS: i64 = 60 * 1_000_000_000;
const DAY_NS: i64 = 86_400 * 1_000_000_000;

const DAY0: i64 = 20_500 * DAY_NS;

/// Bars per resolution and one quote per instrument; nothing at all when `down`.
#[derive(Default)]
struct Feed {
    minutes: Vec<Bar>,
    daily: Vec<Bar>,
    quotes: Vec<Tick>,
    down: bool,
    /// How long a quote takes.
    slow: std::time::Duration,
    /// What the venue says it does not know.
    gone: Vec<InstrumentId>,
    splits: Vec<stockwise_types::Split>,
}

#[async_trait]
impl MarketFeed for Feed {
    fn id(&self) -> &str {
        "test"
    }

    async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
        tokio::time::sleep(self.slow).await;
        if self.gone.contains(id) {
            return Err(VenueError::NotFound("test".into()));
        }
        let quote = self.quotes.iter().find(|q| q.instrument == *id);
        quote
            .filter(|_| !self.down)
            .cloned()
            .ok_or_else(|| VenueError::Disconnected("test".into()))
    }

    async fn fetch_bars(
        &self,
        _: &InstrumentId,
        _: &str,
        _: usize,
    ) -> Result<Vec<Bar>, VenueError> {
        unreachable!()
    }

    async fn fetch_history(
        &self,
        id: &InstrumentId,
        resolution: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<stockwise_venues::History, VenueError> {
        if self.gone.contains(id) {
            return Err(VenueError::NotFound("test".into()));
        }
        let bars = self
            .fetch_bars_between(id, resolution, from_ns, to_ns)
            .await?;
        let own = self.splits.iter().filter(|s| s.instrument == *id);
        Ok(stockwise_venues::History {
            bars,
            splits: own.cloned().collect(),
            ..Default::default()
        })
    }

    async fn fetch_bars_between(
        &self,
        id: &InstrumentId,
        resolution: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<Vec<Bar>, VenueError> {
        if self.down {
            return Err(VenueError::Disconnected("test".into()));
        }
        let bars = if resolution == "1m" {
            &self.minutes
        } else {
            &self.daily
        };
        let wanted = |b: &&Bar| b.instrument == *id && (from_ns..=to_ns).contains(&b.open_ts_ns);
        Ok(bars.iter().filter(wanted).cloned().collect())
    }
}

/// Opening an account can upgrade its file, which older versions then refuse.
#[test]
fn no_test_can_open_the_account_of_the_person_who_runs_it() {
    let own = stockwise_types::folders::data_dir();
    assert!(!db_path().starts_with(own), "{}", db_path().display());
}

fn px(v: Decimal) -> Price {
    Price::try_new(v).unwrap()
}

fn aapl() -> InstrumentId {
    "AAPL".parse().unwrap()
}

fn bar(open_ts_ns: i64, len_ns: i64, high: Decimal, low: Decimal) -> Bar {
    Bar {
        instrument: aapl(),
        open_ts_ns,
        close_ts_ns: open_ts_ns + len_ns - 1,
        open: px(high),
        high: px(high),
        low: px(low),
        close: px(high),
        volume: dec!(1),
    }
}

fn quote(id: &InstrumentId, price: Decimal, ts_ns: i64) -> Tick {
    Tick {
        instrument: id.clone(),
        ts_ns,
        last: px(price),
        size: Qty::new(dec!(1)),
        bid: None,
        ask: None,
        session: stockwise_types::SessionState::Regular,
    }
}

fn limits() -> RiskLimits {
    WorkspaceConfig::default().risk
}

fn account() -> PaperBackplane {
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    paper
        .deposit(Money::new(StartingCash::DEFAULT, Currency::USD))
        .unwrap();
    paper
}

/// A limit buy of one share, placed at `placed_ns` while the price was 100.
fn wait_for(paper: &mut PaperBackplane, id: &str, limit: Decimal, placed_ns: i64) {
    let intent = OrderIntent::Submit {
        client_order_id: id.into(),
        instrument: aapl(),
        side: Side::Buy,
        qty: Qty::new(dec!(1)),
        order_type: OrderType::Limit { price: px(limit) },
        tif: TimeInForce::Gtc,
    };
    let event = paper
        .submit_for_next_price(
            &intent,
            px(dec!(100)),
            Currency::USD,
            &CostModel::for_instrument(&aapl()),
            &limits(),
            &BTreeMap::new(),
            placed_ns,
        )
        .unwrap();
    assert!(
        matches!(event, ExecutionEvent::Accepted { .. }),
        "{event:?}"
    );
}

#[tokio::test]
async fn a_waiting_order_fills_on_a_minute_nobody_watched() {
    let mut paper = account();
    let placed = DAY0 + 90 * 1_000_000_000;
    wait_for(&mut paper, "cli-1", dec!(98), placed);
    wait_for(&mut paper, "cli-2", dec!(90), placed);
    let now = DAY0 + 10 * MINUTE_NS;
    let feed = Feed {
        minutes: vec![
            // Opened before the order was placed.
            bar(DAY0 + MINUTE_NS, MINUTE_NS, dec!(99), dec!(80)),
            bar(DAY0 + 2 * MINUTE_NS, MINUTE_NS, dec!(100), dec!(99)),
            bar(DAY0 + 3 * MINUTE_NS, MINUTE_NS, dec!(100), dec!(97)),
        ],
        quotes: vec![quote(&aapl(), dec!(105), now)],
        ..Feed::default()
    };
    let events = waiting::catch_up(
        &feed,
        &mut paper,
        |_| (&limits()).into(),
        now,
        &mut Vec::new(),
    )
    .await
    .unwrap();
    let [ExecutionEvent::Filled(fill)] = &events[..] else {
        panic!("{events:?}");
    };
    assert_eq!(fill.client_order_id, "cli-1");
    assert_eq!(fill.fill_price, px(dec!(98)));
    assert_eq!(fill.ts_ns, DAY0 + 3 * MINUTE_NS);
    // Looking again changes nothing.
    let again = waiting::catch_up(
        &feed,
        &mut paper,
        |_| (&limits()).into(),
        now,
        &mut Vec::new(),
    )
    .await
    .unwrap();
    assert!(again.is_empty(), "{again:?}");
    assert_eq!(paper.open_orders().unwrap().len(), 1);
}

#[tokio::test]
async fn an_order_older_than_the_minute_bars_is_checked_on_daily_ones_first() {
    let mut paper = account();
    wait_for(&mut paper, "cli-1", dec!(98), DAY0);
    let now = DAY0 + 40 * DAY_NS;
    let feed = Feed {
        daily: vec![bar(
            DAY0 + 5 * DAY_NS,
            6 * 60 * MINUTE_NS,
            dec!(100),
            dec!(95),
        )],
        minutes: vec![bar(now - DAY_NS, MINUTE_NS, dec!(97), dec!(96))],
        quotes: vec![quote(&aapl(), dec!(105), now)],
        ..Feed::default()
    };
    let events = waiting::catch_up(
        &feed,
        &mut paper,
        |_| (&limits()).into(),
        now,
        &mut Vec::new(),
    )
    .await
    .unwrap();
    let [ExecutionEvent::Filled(fill)] = &events[..] else {
        panic!("{events:?}");
    };
    assert_eq!(fill.ts_ns, DAY0 + 5 * DAY_NS);
}

#[tokio::test]
async fn offline_the_waiting_orders_stay_as_they_are() {
    let mut paper = account();
    wait_for(&mut paper, "cli-1", dec!(98), DAY0);
    let feed = Feed {
        down: true,
        ..Feed::default()
    };
    let now = DAY0 + DAY_NS;
    let events = waiting::catch_up(
        &feed,
        &mut paper,
        |_| (&limits()).into(),
        now,
        &mut Vec::new(),
    )
    .await
    .unwrap();
    assert!(events.is_empty());
    assert_eq!(paper.open_orders().unwrap().len(), 1);
}

#[tokio::test]
async fn a_holding_the_feeds_cannot_price_is_marked_at_cost() {
    let mut paper = account();
    let id: InstrumentId = "KRAKEN:BTC-USD".parse().unwrap();
    let intent = OrderIntent::Submit {
        client_order_id: "old-holding".into(),
        instrument: id.clone(),
        side: Side::Buy,
        qty: Qty::new(dec!(1)),
        order_type: OrderType::Market,
        tif: TimeInForce::Day,
    };
    paper
        .execute_order(
            &intent,
            px(dec!(100)),
            Currency::USD,
            &CostModel::none(),
            &limits(),
        )
        .unwrap();
    let held = paper.positions().unwrap();
    let mut quotes = Quotes::default();
    fetch_marks(
        &Feed::default(),
        &held,
        Currency::USD,
        DAY0,
        &mut quotes,
        &mut Vec::new(),
    )
    .await
    .unwrap();
    assert_eq!(quotes.prices[&id], held[0].lots[0].unit_cost);
    assert!(quotes.dates.is_empty());
}

#[test]
fn status_lists_waiting_orders_after_the_fills() {
    let mut paper = account();
    wait_for(&mut paper, "cli-1", dec!(98), DAY0);
    wait_for(&mut paper, "cli-2", dec!(97), DAY0);
    paper
        .on_market(
            &MarketEvent::Tick(quote(&aapl(), dec!(97.5), DAY0 + 1)),
            &limits(),
            &BTreeMap::new(),
            DAY0 + 1,
        )
        .unwrap();
    let fills = paper.recent_fills(9).unwrap();
    let waiting = paper.open_orders().unwrap();
    paper.set_note("cli-1", "breakout, \"stop\" at 95").unwrap();
    paper.set_reason("cli-2", "close > sma(20)").unwrap();
    let notes = paper.order_notes().unwrap();
    // The note has a comma and quotes, so it stands apart from the count of the cells.
    let csv = status_csv(&fills, &waiting, &notes);
    assert!(
        csv.contains(",\"breakout, \"\"stop\"\" at 95\",\n"),
        "{csv}"
    );
    assert!(csv.ends_with(",,close > sma(20)\n"), "{csv}");
    let csv = status_csv(&fills, &waiting, &Notes::new());
    let rows: Vec<Vec<&str>> = csv.lines().map(|l| l.split(',').collect()).collect();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|r| r.len() == rows[0].len()), "{csv}");
    let status = rows[0].iter().position(|c| *c == "status").unwrap();
    assert_eq!((rows[1][0], rows[1][status]), ("cli-1", "filled"));
    assert_eq!((rows[2][0], rows[2][status]), ("cli-2", "waiting"));
    assert_eq!(rows[2][status + 3], "97");

    let json = status_json(&fills, &waiting, &notes).unwrap();
    assert_eq!(json[0]["note"], "breakout, \"stop\" at 95");
    assert_eq!(json[1]["reason"], "close > sma(20)");
    assert!(json[1]["note"].is_null());
    let shown = note_lines(&notes, "cli-1");
    assert_eq!(shown, "\n    note: breakout, \"stop\" at 95");
    assert_eq!(json[0]["status"], "filled");
    assert_eq!(json[0]["fill_price"], "97.5");
    assert_eq!(json[1]["status"], "waiting");
    assert_eq!(json[1]["limit_price"], "97");
}

#[test]
fn only_orders_of_run_belong_to_a_strategy() {
    assert_eq!(strategy_order_id("run-12-sma-cross-1"), Some("sma-cross-1"));
    // Approved at the second try.
    let retried = strategy_order_id("run-12-sma-cross-1000000001");
    assert_eq!(retried, Some("sma-cross-1"));
    assert_eq!(strategy_order_id("cli-12"), None);
    assert_eq!(strategy_order_id("run-x-1"), None);
}

/// `order` for an account holding 10 TATAMOTORS.NS, whose symbol is gone, and 10 INFY.NS at 1000.
/// Returns what became of it and the warnings.
async fn try_order(
    paper: &mut PaperBackplane,
    down: bool,
    (symbol, side, qty, limit): (&str, Side, i64, Option<i64>),
) -> (Result<ExecutionEvent>, Vec<String>) {
    let now_ns = WallClock::new().now_ns();
    let [infy, gone] = ["INFY.NS", "TATAMOTORS.NS"].map(|s| s.parse::<InstrumentId>().unwrap());
    let feed = Feed {
        quotes: vec![quote(&infy, dec!(1000), now_ns)],
        gone: if down { Vec::new() } else { vec![gone] },
        down,
        ..Feed::default()
    };
    let (id, qty) = (
        symbol.parse::<InstrumentId>().unwrap(),
        Qty::new(qty.into()),
    );
    let order_type = limit.map_or(OrderType::Market, |price| OrderType::Limit {
        price: px(price.into()),
    });
    let mut notes = Vec::new();
    let reduces = only_reduces(paper, &id, side, qty).unwrap();
    let quote = market_price(&feed, &id, order_type, reduces, now_ns, &mut notes).await;
    let quote = match quote {
        Ok(quote) => quote,
        Err(e) => return (Err(e), notes),
    };
    let intent = OrderIntent::Submit {
        client_order_id: format!("test-{now_ns}"),
        instrument: id,
        side,
        qty,
        order_type,
        tif: TimeInForce::Day,
    };
    let (cfg, free) = (WorkspaceConfig::default(), CostModel::none());
    let event = submit(&feed, paper, &cfg, &intent, &free, quote, &mut notes).await;
    (event, notes)
}

/// Commands that waited for each other go on in the same moment, and a clock that counts microseconds gives some of
/// them the same time.
#[test]
fn commands_that_read_the_same_time_all_place_their_order() {
    const COMMANDS: usize = 24;
    let dir = std::env::temp_dir().join(format!("stockwise-same-time-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("paper.db");
    drop(open_account_at(&path, &WorkspaceConfig::default()).unwrap());
    let now_ns = WallClock::new().now_ns();
    let coin: InstrumentId = "BTC-USD".parse().unwrap();
    let at_once = std::sync::Barrier::new(COMMANDS);
    let command = || {
        let mut paper = open_account_at(&path, &WorkspaceConfig::default()).unwrap();
        let feed = Feed {
            quotes: vec![quote(&coin, dec!(100), now_ns)],
            ..Feed::default()
        };
        let intent = OrderIntent::Submit {
            client_order_id: format!("cli-{now_ns}"),
            instrument: coin.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(1)),
            order_type: OrderType::Market,
            tif: TimeInForce::Day,
        };
        let (cfg, free, mut notes) = (WorkspaceConfig::default(), CostModel::none(), Vec::new());
        let mut runtime = tokio::runtime::Builder::new_current_thread();
        let runtime = runtime.enable_all().build().unwrap();
        runtime.block_on(async {
            let market = OrderType::Market;
            let price = market_price(&feed, &coin, market, false, now_ns, &mut notes).await;
            at_once.wait();
            submit(
                &feed,
                &mut paper,
                &cfg,
                &intent,
                &free,
                price.unwrap(),
                &mut notes,
            )
            .await
        })
    };
    let said: Vec<_> = std::thread::scope(|scope| {
        let all: Vec<_> = (0..COMMANDS).map(|_| scope.spawn(command)).collect();
        all.into_iter().map(|one| one.join().unwrap()).collect()
    });
    // Each command names the order that is in the account.
    let mut named: Vec<_> = (said.iter())
        .map(|event| match event {
            Ok(ExecutionEvent::Filled(fill)) => fill.client_order_id.clone(),
            other => panic!("{other:?}"),
        })
        .collect();
    named.sort();
    let paper = open_account_at(&path, &WorkspaceConfig::default()).unwrap();
    let fills = paper.recent_fills(100).unwrap();
    let mut booked: Vec<_> = fills.iter().map(|f| f.client_order_id.clone()).collect();
    booked.sort();
    assert_eq!(named, booked);
    booked.dedup();
    assert_eq!(booked.len(), COMMANDS);
    drop(paper);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_holding_without_a_current_price_stops_a_buy_that_adds_risk() {
    let mut paper = with_a_gone_holding();
    let now_ns = WallClock::new().now_ns();
    let [infy, tcs] = ["INFY.NS", "TCS.NS"].map(|s| s.parse::<InstrumentId>().unwrap());
    // The source has a price for what is bought, and fails for one of the holdings. The daily loss
    // limit needs that one now: a price from before would hide what happened since.
    let feed = Feed {
        quotes: vec![
            quote(&infy, dec!(1000), now_ns),
            quote(&tcs, dec!(1000), now_ns),
        ],
        ..Feed::default()
    };
    let mut notes = Vec::new();
    let quote = market_price(&feed, &tcs, OrderType::Market, false, now_ns, &mut notes)
        .await
        .unwrap();
    let intent = OrderIntent::Submit {
        client_order_id: "adds-risk".into(),
        instrument: tcs.clone(),
        side: Side::Buy,
        qty: Qty::new(dec!(1)),
        order_type: OrderType::Market,
        tif: TimeInForce::Day,
    };
    let (cfg, free) = (WorkspaceConfig::default(), CostModel::none());
    let err = submit(&feed, &mut paper, &cfg, &intent, &free, quote, &mut notes)
        .await
        .unwrap_err();
    let said = format!("{err:#}");
    assert!(
        said.contains("failed to fetch live mark price for open position AUTO:TATAMOTORS.NS"),
        "{said}"
    );
    assert_eq!(paper.positions().unwrap().len(), 2);
}

fn with_a_gone_holding() -> PaperBackplane {
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    let inr = Currency::INR;
    paper
        .deposit(Money::new(StartingCash::DEFAULT, inr))
        .unwrap();
    let ids = ["INFY.NS", "TATAMOTORS.NS"].map(|s| s.parse::<InstrumentId>().unwrap());
    let marks = ids.iter().map(|id| (id.clone(), px(dec!(1000)))).collect();
    for id in &ids {
        let buy = OrderIntent::Submit {
            client_order_id: id.to_string(),
            instrument: id.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Market,
            tif: TimeInForce::Day,
        };
        let (price, free) = (px(dec!(1000)), CostModel::none());
        paper
            .execute_order_with_marks(&buy, price, inr, &free, &limits(), &marks)
            .unwrap();
    }
    paper
}

#[tokio::test]
async fn a_gone_symbol_blocks_buying_until_it_is_closed_at_the_users_price() {
    let mut paper = with_a_gone_holding();
    let clear = "`stockwise order sell TATAMOTORS.NS 10 --limit PRICE`";
    let (buy, _) = try_order(&mut paper, false, ("INFY.NS", Side::Buy, 1, None)).await;
    let why = format!("{:#}", buy.unwrap_err());
    assert!(why.contains(clear), "{why}");
    // Another holding can still be reduced.
    let (exit, _) = try_order(&mut paper, false, ("NSE:INFY", Side::Sell, 1, None)).await;
    assert!(matches!(exit, Ok(ExecutionEvent::Filled(_))), "{exit:?}");

    let gone = "TATAMOTORS.NS";
    let before = paper.positions().unwrap();
    for (down, order, hint) in [
        // More than is held, the other side, and without a price.
        (false, (gone, Side::Sell, 11, Some(650)), "not found"),
        (false, (gone, Side::Buy, 1, Some(650)), "not found"),
        (false, (gone, Side::Sell, 10, None), "add --limit"),
        // No connection does not mean that the symbol is gone.
        (true, (gone, Side::Sell, 10, Some(650)), "disconnected"),
    ] {
        let (result, notes) = try_order(&mut paper, down, order).await;
        let why = format!("{:#}", result.unwrap_err());
        assert!(why.contains(hint) && notes.is_empty(), "{why} {notes:?}");
    }
    assert_eq!(paper.positions().unwrap(), before);

    let sell = ("NSE:TATAMOTORS", Side::Sell, 10, Some(650));
    let (closed, notes) = try_order(&mut paper, false, sell).await;
    let Ok(ExecutionEvent::Filled(fill)) = closed else {
        panic!("{closed:?}");
    };
    assert_eq!(
        (fill.fill_price, fill.fill_qty.as_decimal()),
        (px(dec!(650)), dec!(10))
    );
    assert!(notes[0].contains("which no market confirms"), "{notes:?}");
    // 100,000 - 20,000 + 1,000 + 6,500.
    assert_eq!(paper.cash_balances().unwrap()[0].amount, dec!(87500));
    let (buy, notes) = try_order(&mut paper, false, ("INFY.NS", Side::Buy, 1, None)).await;
    assert!(matches!(buy, Ok(ExecutionEvent::Filled(_))), "{buy:?}");
    assert!(notes.is_empty(), "{notes:?}");
}

#[tokio::test]
async fn a_price_of_the_users_own_is_checked_and_never_counts_as_a_market_price() {
    let id: InstrumentId = "TATAMOTORS.NS".parse().unwrap();
    let gone = "TATAMOTORS.NS";
    let mut paper = with_a_gone_holding();
    let (far, _) = try_order(&mut paper, false, (gone, Side::Sell, 5, Some(1_000_000))).await;
    let why = format!("{:#}", far.unwrap_err());
    assert!(why.contains("more than twice 1000"), "{why}");
    let (sold, _) = try_order(&mut paper, false, (gone, Side::Sell, 5, Some(1900))).await;
    assert!(matches!(sold, Ok(ExecutionEvent::Filled(_))), "{sold:?}");
    assert_eq!(paper.last_seen_price(&id).unwrap(), Some(px(dec!(1000))));
    // The 1900 does not make room for more.
    let (far, _) = try_order(&mut paper, false, (gone, Side::Sell, 5, Some(2001))).await;
    assert!(far.is_err());

    let mut paper = PaperBackplane::open_in_memory().unwrap();
    let inr = Currency::INR;
    paper
        .deposit(Money::new(StartingCash::DEFAULT, inr))
        .unwrap();
    let short = OrderIntent::Submit {
        client_order_id: "short".into(),
        instrument: id.clone(),
        side: Side::Sell,
        qty: Qty::new(dec!(10)),
        order_type: OrderType::Market,
        tif: TimeInForce::Day,
    };
    let free = CostModel::none();
    paper
        .execute_order(&short, px(dec!(1000)), inr, &free, &limits())
        .unwrap();
    let (far, _) = try_order(&mut paper, false, (gone, Side::Buy, 10, Some(499))).await;
    let why = format!("{:#}", far.unwrap_err());
    assert!(why.contains("less than half of 1000"), "{why}");
    let (closed, _) = try_order(&mut paper, false, (gone, Side::Buy, 10, Some(500))).await;
    assert!(
        matches!(closed, Ok(ExecutionEvent::Filled(_))),
        "{closed:?}"
    );
}

#[tokio::test]
async fn a_symbol_with_a_market_price_never_fills_at_the_users_price() {
    let mut paper = with_a_gone_holding();
    let above = ("INFY.NS", Side::Sell, 5, Some(1500));
    let (waits, notes) = try_order(&mut paper, false, above).await;
    assert!(
        matches!(waits, Ok(ExecutionEvent::Accepted { .. })),
        "{waits:?}"
    );
    assert!(notes.is_empty(), "{notes:?}");
    let below = ("INFY.NS", Side::Sell, 5, Some(650));
    let (sold, notes) = try_order(&mut paper, false, below).await;
    let Ok(ExecutionEvent::Filled(fill)) = sold else {
        panic!("{sold:?}");
    };
    assert_eq!(fill.fill_price, px(dec!(1000)));
    assert!(notes.is_empty(), "{notes:?}");
}

/// A dry run gives the answer of the real order and leaves the account as it was.
#[tokio::test]
async fn a_dry_run_refuses_what_the_real_order_refuses() {
    use stockwise_venues::{BinanceFeed, CoinbaseFeed, YahooFeed};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut request = [0_u8; 4096];
            let n = socket.read(&mut request).await.unwrap_or(0);
            let gone = String::from_utf8_lossy(&request[..n]).contains("TATAMOTORS");
            let (status, body) = if gone {
                (
                    "404 Not Found",
                    r#"{"chart":{"result":null,"error":{"code":"Not Found"}}}"#,
                )
            } else {
                (
                    "200 OK",
                    r#"{"chart":{"error":null,"result":[{"meta":{"regularMarketPrice":1300,"chartPreviousClose":1300}}]}}"#,
                )
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(reply.as_bytes()).await;
        }
    });
    let dir = std::env::temp_dir().join(format!("stockwise-dry-run-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut ctx = McpContext {
        vault_dir: dir.join("vault"),
        paper_db_path: dir.join("paper.db"),
        default_currency: Currency::USD,
        starting_cash: Default::default(),
        charges: stockwise_engine::PriceList::default(),
        risk_limits: RiskLimits {
            max_order_notional: dec!(100000),
            max_position_weight_pct: dec!(25),
            max_daily_loss: dec!(5000),
            kill_switch_armed: false,
        },
        risk_source: None,
        test_log: None,
        allow_short: false,
        max_drawdown_pct: None,
        router: Some(KeylessRouter::from_feeds(
            BinanceFeed::with_base_url(&url).unwrap(),
            CoinbaseFeed::with_base_url(&url).unwrap(),
            YahooFeed::with_base_url(&url).unwrap(),
        )),
    };
    let id: InstrumentId = "RELIANCE.NS".parse().unwrap();
    let order = |side, qty, limit: Option<Decimal>| Order {
        client_order_id: "dry".into(),
        instrument: id.clone(),
        side,
        qty: Qty::new(qty),
        limit: limit.map(|p| Price::try_new(p).unwrap()),
        stop: None,
        cost_model: CostModel::for_instrument(&id),
    };
    // 40 at 1300 is 52% of the account.
    for limit in [None, Some(dec!(1300))] {
        let err = preview(&ctx, &order(Side::Buy, dec!(40), limit)).await;
        let err = err.unwrap_err();
        assert!(err.to_string().contains("weight"), "{err}");
        assert!(crate::cli::error::json_error(&err).contains("\"rejected\""));
    }
    // With more cash it is less of the account.
    let mut chosen = StartingCash::default();
    chosen
        .choose(Money::new(dec!(500000), Currency::INR))
        .unwrap();
    let larger = McpContext {
        starting_cash: chosen,
        ..ctx.clone()
    };
    let fine = preview(&larger, &order(Side::Buy, dec!(40), None)).await;
    assert_eq!(fine.unwrap().estimated_notional.as_deref(), Some("52000"));
    let fine = preview(&ctx, &order(Side::Buy, dec!(10), None))
        .await
        .unwrap();
    assert_eq!(fine.estimated_notional.as_deref(), Some("13000"));
    assert_eq!(fine.costs.unwrap().currency.code(), "INR");
    assert!(!ctx.paper_db_path.exists(), "a dry run made an account");

    let inr = Currency::INR;
    let mut paper = PaperBackplane::open(&ctx.paper_db_path).unwrap();
    paper.deposit(Money::new(dec!(100000), inr)).unwrap();
    let price = Price::try_new(dec!(1300)).unwrap();
    let buy = OrderIntent::Submit {
        client_order_id: "real".into(),
        instrument: id.clone(),
        side: Side::Buy,
        qty: Qty::new(dec!(10)),
        order_type: OrderType::Market,
        tif: TimeInForce::Day,
    };
    let (free, limits) = (CostModel::none(), ctx.risk_limits);
    paper
        .execute_order(&buy, price, inr, &free, &limits)
        .unwrap();
    // The account began with 100,000, so the amount does nothing now, and the order says so.
    let one = order(Side::Buy, dec!(1), None);
    let (_, notes) = stockwise_mcp::preview_order(&larger, &one).await.unwrap();
    assert!(
        notes.iter().any(|n| n.contains("[paper] cash")),
        "{notes:?}"
    );
    let (_, notes) = stockwise_mcp::preview_order(&ctx, &one).await.unwrap();
    assert!(
        !notes.iter().any(|n| n.contains("[paper] cash")),
        "{notes:?}"
    );
    ctx.risk_limits.kill_switch_armed = true;
    assert!(
        preview(&ctx, &order(Side::Buy, dec!(1), None))
            .await
            .is_err()
    );
    assert!(
        preview(&ctx, &order(Side::Sell, dec!(10), None))
            .await
            .is_ok()
    );
    // A sale that waits already takes six of the ten.
    let far = OrderIntent::Submit {
        client_order_id: "waits".into(),
        instrument: id.clone(),
        side: Side::Sell,
        qty: Qty::new(dec!(6)),
        order_type: OrderType::Limit {
            price: Price::try_new(dec!(2600)).unwrap(),
        },
        tif: TimeInForce::Gtc,
    };
    paper
        .execute_order(&far, price, inr, &free, &limits)
        .unwrap();
    for (qty, passes) in [(dec!(5), false), (dec!(4), true)] {
        let shown = preview(&ctx, &order(Side::Sell, qty, None)).await;
        assert_eq!(shown.is_ok(), passes, "{shown:?}");
    }
    assert_eq!(paper.open_orders().unwrap().len(), 1);
    assert_eq!(paper.recent_fills(9).unwrap().len(), 1);
    // A symbol that is gone closes at the user's own price, as the real order does.
    let gone: InstrumentId = "TATAMOTORS.NS".parse().unwrap();
    let buy = OrderIntent::Submit {
        client_order_id: "gone".into(),
        instrument: gone.clone(),
        side: Side::Buy,
        qty: Qty::new(dec!(10)),
        order_type: OrderType::Market,
        tif: TimeInForce::Day,
    };
    let marks = BTreeMap::from([(id.clone(), price)]);
    paper
        .execute_order_with_marks(&buy, px(dec!(1000)), inr, &free, &limits, &marks)
        .unwrap();
    let close = |qty, limit| Order {
        instrument: gone.clone(),
        ..order(Side::Sell, qty, limit)
    };
    let shown = preview(&ctx, &close(dec!(10), Some(dec!(650)))).await;
    assert_eq!(shown.unwrap().estimated_notional.as_deref(), Some("6500"));
    for (qty, limit, why) in [
        (dec!(10), None, "add --limit"),
        (dec!(11), Some(dec!(650)), "no current quote"),
        (dec!(10), Some(dec!(5000)), "more than twice"),
    ] {
        let err = preview(&ctx, &close(qty, limit)).await.unwrap_err();
        assert!(format!("{err:#}").contains(why), "{err:#}");
    }
    let tool = stockwise_mcp::preview_order(&ctx, &close(dec!(10), Some(dec!(650)))).await;
    assert!(
        tool.is_err(),
        "the AI tools do not take the user's own price"
    );
    assert_eq!(paper.recent_fills(9).unwrap().len(), 2);
    drop(paper);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_share_in_another_currency_now_is_closed_only_at_the_users_own_price() {
    let unit = |code| stockwise_types::QuoteUnit::from_feed(code).unwrap();
    let vod: InstrumentId = "VOD.L".parse().unwrap();
    let mut feed = Feed::default();
    let quote = |code, price| Tick {
        instrument: vod.clone().with_unit(unit(code)),
        ts_ns: WallClock::new().now_ns(),
        last: px(price),
        size: Qty::ZERO,
        bid: None,
        ask: None,
        session: stockwise_types::SessionState::Regular,
    };
    feed.quotes = vec![quote("GBp", dec!(1.267))];
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    let known = listed::identify(&feed, &vod, None, false).await.unwrap();
    assert_eq!(known.quote_currency(), Ok(Currency::GBP));
    let cfg = WorkspaceConfig::default();
    let order = |id: &InstrumentId, tag: &str, side, order_type| OrderIntent::Submit {
        client_order_id: tag.into(),
        instrument: id.clone(),
        side,
        qty: Qty::new(dec!(100)),
        order_type,
        tif: TimeInForce::Day,
    };
    let now_ns = WallClock::new().now_ns();
    let mut notes = Vec::new();
    let market = OrderType::Market;
    let found = market_price(&feed, &known, market, false, now_ns, &mut notes).await;
    let buy = order(&known, "buy", Side::Buy, market);
    let uk = CostModel::for_instrument(&known);
    let bought = submit(
        &feed,
        &mut paper,
        &cfg,
        &buy,
        &uk,
        found.unwrap(),
        &mut notes,
    )
    .await;
    assert!(
        matches!(bought, Ok(ExecutionEvent::Filled(_))),
        "{bought:?}"
    );
    let said = std::mem::take(&mut notes);
    assert!(said.iter().any(|n| n.contains("ETFs")), "{said:?}");

    feed.quotes = vec![quote("USD", dec!(1.7))];
    let now_known = listed::identify(&feed, &vod, Some(&paper), true)
        .await
        .unwrap();
    let limit = OrderType::Limit {
        price: px(dec!(1.25)),
    };
    for (order_type, reduces) in [(market, true), (limit, false)] {
        let found = market_price(&feed, &now_known, order_type, reduces, now_ns, &mut notes).await;
        let id = now_known.clone();
        let refused =
            listed::after_change(&paper, id, found.unwrap(), order_type, reduces, &mut notes);
        let why = refused.unwrap_err().to_string();
        assert!(why.contains("--limit PRICE"), "{why}");
    }
    // The feed knows the share when asked for its currency, and not a moment later.
    let gone = Feed {
        gone: vec![vod.clone()],
        ..Feed::default()
    };
    let found = market_price(&gone, &now_known, limit, true, now_ns, &mut Vec::new()).await;
    let (id, found) = listed::after_change(
        &paper,
        now_known.clone(),
        found.unwrap(),
        limit,
        true,
        &mut Vec::new(),
    )
    .unwrap();
    assert!(found.is_none());
    assert_eq!(id.unit(), Some(unit("GBp")));

    let found = market_price(&feed, &now_known, limit, true, now_ns, &mut notes).await;
    let (id, found) =
        listed::after_change(&paper, now_known, found.unwrap(), limit, true, &mut notes).unwrap();
    assert!(
        found.is_none() && notes[0].contains("no market confirms"),
        "{notes:?}"
    );
    assert_eq!(id.quote_currency(), Ok(Currency::GBP));
    let sell = order(&id, "sell", Side::Sell, limit);
    let sold = submit(&feed, &mut paper, &cfg, &sell, &uk, found, &mut notes).await;
    let Ok(ExecutionEvent::Filled(fill)) = sold else {
        panic!("{sold:?}");
    };
    assert_eq!(
        (fill.fill_price, fill.fee.currency),
        (px(dec!(1.25)), Currency::GBP)
    );
    assert!(!notes.iter().any(|n| n.contains("ETFs")), "{notes:?}");
    assert!(paper.positions().unwrap().is_empty());
    // It is gone from the feed: what it was booked in is still known.
    feed.gone = vec![vod.clone()];
    let gone = listed::identify(&feed, &vod, Some(&paper), true)
        .await
        .unwrap();
    assert_eq!(gone.unit(), Some(unit("GBp")));
    assert!(
        listed::identify(&feed, &vod, Some(&paper), false)
            .await
            .is_err()
    );
}

#[test]
fn no_test_can_open_the_saved_prices_of_the_person_who_runs_it() {
    assert_ne!(vault_dir(), stockwise_vault::Vault::default_dir());
    assert_eq!(vault_dir().parent(), db_path().parent());
}

#[tokio::test]
async fn the_feed_counts_also_where_the_symbol_names_a_currency() {
    let sap: InstrumentId = "SAP.DE".parse().unwrap();
    let unit = |code| stockwise_types::QuoteUnit::from_feed(code).unwrap();
    let paper = PaperBackplane::open_in_memory().unwrap();
    let (market, now_ns) = (OrderType::Market, WallClock::new().now_ns());
    for (code, booked) in [("EUR", true), ("USD", false)] {
        let feed = Feed {
            quotes: vec![Tick {
                instrument: sap.clone().with_unit(unit(code)),
                ts_ns: now_ns,
                last: px(dec!(200)),
                size: Qty::ZERO,
                bid: None,
                ask: None,
                session: stockwise_types::SessionState::Regular,
            }],
            ..Feed::default()
        };
        let mut notes = Vec::new();
        let id = listed::identify(&feed, &sap, None, false).await.unwrap();
        let quote = market_price(&feed, &id, market, false, now_ns, &mut notes).await;
        let (id, _) =
            listed::after_change(&paper, id, quote.unwrap(), market, false, &mut notes).unwrap();
        let checked = ensure_bookable(&id, Side::Buy, Qty::new(dec!(1)), &[]);
        assert_eq!(checked.is_ok(), booked, "{code}: {checked:?}");
    }
}

#[tokio::test]
async fn a_dry_run_of_an_unknown_share_keeps_its_first_error_and_code() {
    // The tables know this name, so nothing is searched.
    let id: InstrumentId = "NSE:HDFC".parse().unwrap();
    let feed = Feed {
        gone: vec![id.clone()],
        ..Feed::default()
    };
    let first = || anyhow::anyhow!("no current quote for NSE:HDFC, so no paper order");
    let err = explain_preview(&feed, &id, first()).await;
    let json = crate::cli::error::json_error(&err);
    assert!(json.contains("did you mean HDFCBANK.NS"), "{json}");
    assert!(json.contains("no current quote for NSE:HDFC"), "{json}");
    assert!(json.contains(r#""code":"error""#), "{json}");

    // The feed has it, so the first error is about something else.
    let err = explain_preview(&Feed::default(), &id, first()).await;
    assert_eq!(format!("{err:#}"), first().to_string());
}

#[tokio::test(start_paused = true)]
async fn a_dry_run_waits_four_seconds_at_most_for_its_suggestions() {
    let id: InstrumentId = "NSE:HDFC".parse().unwrap();
    let feed = Feed {
        gone: vec![id.clone()],
        slow: std::time::Duration::from_secs(15),
        ..Feed::default()
    };
    let began = tokio::time::Instant::now();
    let err = explain_preview(&feed, &id, anyhow::anyhow!("first")).await;
    let took = began.elapsed();
    assert!(took <= std::time::Duration::from_secs(4), "{took:?}");
    assert_eq!(format!("{err:#}"), "first");
}

#[tokio::test]
async fn an_order_for_a_closed_market_says_that_it_waits() {
    let mut paper = account();
    let now_ns = WallClock::new().now_ns();
    let old = quote(&aapl(), dec!(100), now_ns - 3 * DAY_NS);
    let feed = Feed {
        quotes: vec![old],
        ..Feed::default()
    };
    let mut notes = Vec::new();
    let market = OrderType::Market;
    let quote = market_price(&feed, &aapl(), market, false, now_ns, &mut notes).await;
    let intent = OrderIntent::Submit {
        client_order_id: "closed".into(),
        instrument: aapl(),
        side: Side::Buy,
        qty: Qty::new(dec!(1)),
        order_type: market,
        tif: TimeInForce::Day,
    };
    let (cfg, free) = (WorkspaceConfig::default(), CostModel::none());
    let quote = quote.unwrap();
    let event = submit(&feed, &mut paper, &cfg, &intent, &free, quote, &mut notes).await;
    assert!(
        matches!(event, Ok(ExecutionEvent::Accepted { .. })),
        "{event:?}"
    );
    assert!(
        notes[0].contains("AAPL") && notes[0].contains("next session"),
        "{notes:?}"
    );
    // The dollar account pays for it only when it fills.
    assert_eq!(
        paper.cash_balances().unwrap()[0].amount,
        StartingCash::DEFAULT
    );
}

/// 10 AAPL bought three days ago, and what the command `order` does before it sends an order in AAPL.
#[tokio::test]
async fn an_order_is_sent_only_when_splits_are_known_and_nothing_was_corrected() {
    let now = WallClock::new().now_ns();
    let split = stockwise_types::Split {
        instrument: aapl(),
        ex_ns: now - MINUTE_NS,
        ratio: stockwise_types::SplitRatio::try_new(dec!(1), dec!(5)),
    };
    let bought = || {
        let mut paper = account();
        let intent = OrderIntent::Submit {
            client_order_id: "old".into(),
            instrument: aapl(),
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Market,
            tif: TimeInForce::Gtc,
        };
        let (free, none, then) = (CostModel::none(), BTreeMap::new(), now - 3 * DAY_NS);
        let usd = Currency::USD;
        paper
            .submit_for_next_price(&intent, px(dec!(100)), usd, &free, &limits(), &none, then)
            .unwrap();
        let price = MarketEvent::Tick(quote(&aapl(), dec!(100), then));
        paper.on_market(&price, &limits(), &none, then).unwrap();
        paper
    };
    let quotes = || vec![quote(&aapl(), dec!(500), now)];
    let held = |paper: &PaperBackplane| paper.positions().unwrap()[0].net_qty();

    // No answer.
    let mut paper = bought();
    let down = Feed {
        down: true,
        quotes: quotes(),
        ..Feed::default()
    };
    let why = settle_first(&down, &mut paper, &limits(), &aapl(), None).await;
    assert!(
        why.unwrap_err()
            .to_string()
            .contains("not known whether AAPL was split")
    );
    assert_eq!(held(&paper), dec!(10));

    // Corrected by this very command, and in order the next time.
    let feed = Feed {
        quotes: quotes(),
        splits: vec![split],
        ..Feed::default()
    };
    let why = settle_first(&feed, &mut paper, &limits(), &aapl(), None).await;
    assert!(why.unwrap_err().to_string().contains("you hold 2"));
    assert_eq!(held(&paper), dec!(2));
    // Booked by another program since the command first read the account, before any look of its own.
    let why = settle_first(&feed, &mut paper, &limits(), &aapl(), None).await;
    assert!(why.unwrap_err().to_string().contains("you hold 2"));
    let known = paper.last_split(&aapl()).unwrap();
    settle_first(&feed, &mut paper, &limits(), &aapl(), known)
        .await
        .unwrap();

    // Another share is not held up, nor is an exit from one that is gone.
    let mut paper = bought();
    let msft = "MSFT".parse().unwrap();
    settle_first(&feed, &mut paper, &limits(), &msft, None)
        .await
        .unwrap();
    // Without an answer a price that fits still values the 10 AAPL, bought at 100, and one that a split can be
    // the reason of does not. Then only exits go on.
    for (price, side, sent) in [
        (dec!(90), Side::Buy, true),
        (dec!(500), Side::Buy, false),
        (dec!(20), Side::Buy, false),
        (dec!(20), Side::Sell, true),
    ] {
        let mut paper = bought();
        settle_first(&down, &mut paper, &limits(), &msft, None)
            .await
            .unwrap();
        // An exit is one from the share itself, whose sender knows of no split either.
        let id = if side == Side::Buy { &msft } else { &aapl() };
        let intent = OrderIntent::Submit {
            client_order_id: "new".into(),
            instrument: id.clone(),
            side,
            qty: Qty::new(dec!(1)),
            order_type: OrderType::Market,
            tif: TimeInForce::Day,
        };
        let feed = Feed {
            quotes: vec![quote(&aapl(), price, now), quote(&msft, dec!(50), now)],
            ..Feed::default()
        };
        let own = quote(id, if side == Side::Buy { dec!(50) } else { price }, now);
        let date = QuoteDate::of(&own, None, now);
        let cfg = WorkspaceConfig {
            risk: limits(),
            ..WorkspaceConfig::default()
        };
        let (free, mut notes) = (CostModel::none(), Vec::new());
        let found = Some((own, date));
        let event = submit(&feed, &mut paper, &cfg, &intent, &free, found, &mut notes).await;
        let said = format!("{event:?}");
        assert_eq!(said.contains("Filled"), sent, "{price} {side}: {said}");
        assert!(sent || said.contains("whether it was split"), "{said}");
    }
    let mut paper = bought();
    let gone = Feed {
        gone: vec![aapl()],
        ..Feed::default()
    };
    settle_first(&gone, &mut paper, &limits(), &aapl(), None)
        .await
        .unwrap();
    assert_eq!(held(&paper), dec!(10));
}

/// Two programs open a new account at the same moment: `run` and an AI app, or two scheduled starts.
#[test]
fn two_programs_that_create_an_account_give_it_its_cash_once() {
    let folder = std::env::temp_dir().join(format!("stockwise-cash-once-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    let path = folder.join("paper.db");
    let programs = 8;
    let at_once = std::sync::Barrier::new(programs);
    std::thread::scope(|scope| {
        for _ in 0..programs {
            scope.spawn(|| {
                let mut paper = PaperBackplane::open(&path).unwrap();
                assert!(paper.cash_balances().unwrap().is_empty());
                at_once.wait();
                // The others may have filled the account since it was opened here.
                start_with_cash(&mut paper, Currency::USD).unwrap();
            });
        }
    });
    let paper = open_account_at(&path, &WorkspaceConfig::default()).unwrap();
    let cash = [Money::new(StartingCash::DEFAULT, Currency::USD)];
    assert_eq!(paper.cash_balances().unwrap(), cash);
    drop(paper);
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn a_note_needs_an_account_and_an_order() {
    let dir = std::env::temp_dir().join(format!("sw-order-note-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("paper.db");
    let said = |id: &str, text: &str| {
        let err = note_on(&path, id, text, OutputFormat::Json).unwrap_err();
        assert!(crate::cli::error::json_error(&err).contains("invalid_input"));
        err.to_string()
    };
    assert!(said("cli-1", "x").contains("no paper account yet"));
    assert!(!dir.exists(), "no account is made for a note");
    std::fs::create_dir_all(&dir).unwrap();
    drop(PaperBackplane::open(&path).unwrap());
    assert!(said("cli-1", "x").contains("no paper order `cli-1`"));
    assert!(said("cli-1", &"x".repeat(501)).contains("500 are the most"));
    std::fs::remove_dir_all(&dir).unwrap();
}
