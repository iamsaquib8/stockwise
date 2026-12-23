use super::*;
use async_trait::async_trait;
use stockwise_types::{Bar, MarketEvent, Tick};
use stockwise_venues::VenueError;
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
}

#[async_trait]
impl MarketFeed for Feed {
    fn id(&self) -> &str {
        "test"
    }

    async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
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
        .deposit(Money::new(DEFAULT_PAPER_CASH, Currency::USD))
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
    let events = waiting::catch_up(&feed, &mut paper, &limits(), now, &mut Vec::new())
        .await
        .unwrap();
    let [ExecutionEvent::Filled(fill)] = &events[..] else {
        panic!("{events:?}");
    };
    assert_eq!(fill.client_order_id, "cli-1");
    assert_eq!(fill.fill_price, px(dec!(98)));
    assert_eq!(fill.ts_ns, DAY0 + 3 * MINUTE_NS);
    // Looking again changes nothing.
    let again = waiting::catch_up(&feed, &mut paper, &limits(), now, &mut Vec::new())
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
    let events = waiting::catch_up(&feed, &mut paper, &limits(), now, &mut Vec::new())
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
    let events = waiting::catch_up(&feed, &mut paper, &limits(), now, &mut Vec::new())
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
fn the_preview_and_the_order_agree_on_what_reduces() {
    let mut paper = account();
    let send = |paper: &mut PaperBackplane, id: &str, side, qty, order_type, price| {
        let intent = OrderIntent::Submit {
            client_order_id: id.into(),
            instrument: aapl(),
            side,
            qty: Qty::new(qty),
            order_type,
            tif: TimeInForce::Day,
        };
        let (costs, risk) = (CostModel::none(), limits());
        paper
            .execute_order(&intent, px(price), Currency::USD, &costs, &risk)
            .unwrap()
    };
    send(
        &mut paper,
        "in",
        Side::Buy,
        dec!(10),
        OrderType::Market,
        dec!(100),
    );
    // The price rose, so that a sale of all ten shares is above the order limit.
    let price = limits().max_order_notional;
    let cfg = WorkspaceConfig::default();
    let mut armed = cfg.clone();
    armed.risk.kill_switch_armed = true;
    let previewed = |cfg, side, qty: Decimal, paper: &PaperBackplane| {
        let reduces = only_reduces(paper, &aapl(), side, Qty::new(qty)).unwrap();
        let (name, qty) = (
            if side == Side::Buy { "buy" } else { "sell" },
            qty.to_string(),
        );
        let price = price.to_string();
        crate::cli::validate_order_preview(cfg, name, "AAPL", &qty, Some(&price), reduces).is_ok()
    };
    assert!(previewed(&cfg, Side::Sell, dec!(10), &paper));
    assert!(previewed(&armed, Side::Sell, dec!(10), &paper));
    assert!(!previewed(&cfg, Side::Sell, dec!(11), &paper));
    assert!(!previewed(&cfg, Side::Buy, dec!(2), &paper));
    assert!(!previewed(&armed, Side::Buy, dec!(1), &paper));

    let far = OrderType::Limit {
        price: px(price * dec!(2)),
    };
    let waits = send(&mut paper, "rest", Side::Sell, dec!(6), far, price);
    assert!(
        matches!(waits, ExecutionEvent::Accepted { .. }),
        "{waits:?}"
    );
    for (n, qty) in [dec!(5), dec!(4)].into_iter().enumerate() {
        let shown = previewed(&cfg, Side::Sell, qty, &paper);
        let id = format!("out-{n}");
        let sent = send(&mut paper, &id, Side::Sell, qty, OrderType::Market, price);
        assert_eq!(shown, matches!(sent, ExecutionEvent::Filled(_)), "{sent:?}");
        assert_eq!(shown, qty == dec!(4));
    }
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
    let csv = status_csv(&fills, &waiting);
    let rows: Vec<Vec<&str>> = csv.lines().map(|l| l.split(',').collect()).collect();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|r| r.len() == rows[0].len()), "{csv}");
    let status = rows[0].iter().position(|c| *c == "status").unwrap();
    assert_eq!((rows[1][0], rows[1][status]), ("cli-1", "filled"));
    assert_eq!((rows[2][0], rows[2][status]), ("cli-2", "waiting"));
    assert_eq!(rows[2][status + 3], "97");

    let json = status_json(&fills, &waiting).unwrap();
    assert_eq!(json[0]["status"], "filled");
    assert_eq!(json[0]["fill_price"], "97.5");
    assert_eq!(json[1]["status"], "waiting");
    assert_eq!(json[1]["limit_price"], "97");
}

#[test]
fn only_orders_of_run_belong_to_a_strategy() {
    assert_eq!(strategy_order_id("run-12-sma-cross-1"), Some("sma-cross-1"));
    assert_eq!(strategy_order_id("cli-12"), None);
    assert_eq!(strategy_order_id("run-x-1"), None);
}
