//! Attacks on `order confirm`, with a fake practice account, a fake price feed and a fake person.

use super::*;
use rust_decimal_macros::dec;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Duration;
use stockwise_mcp::staged::LIFETIME_NS;
use stockwise_types::{Bar, Lot, SessionState};
use stockwise_venues::Holding;

/// What the fake broker does with an order.
#[derive(Clone, Copy, PartialEq)]
enum Broker {
    Takes,
    Refuses,
    IsUnclear,
    /// It has the order, and the program stops before the answer.
    NeverAnswers,
}

struct Bench {
    dir: PathBuf,
    store: Store,
    state: Mutex<Option<AccountState>>,
    price: Mutex<Decimal>,
    limits: Mutex<Result<RiskLimits, String>>,
    broker: Broker,
    sent: Mutex<Vec<OrderIntent>>,
}

fn id(symbol: &str) -> InstrumentId {
    symbol.parse().unwrap()
}

fn px(price: Decimal) -> Price {
    Price::try_new(price).unwrap()
}

fn limits() -> RiskLimits {
    RiskLimits {
        max_order_notional: dec!(5000),
        max_position_weight_pct: dec!(50),
        max_daily_loss: dec!(500),
        kill_switch_armed: false,
    }
}

fn holding(symbol: &str, qty: Decimal, cost: Decimal, price: Decimal) -> Holding {
    let mut position = Position::new(
        InstrumentId::try_new("ALPACA", symbol).unwrap(),
        Currency::USD,
        Decimal::ONE,
    );
    position.lots.push(Lot {
        qty: Qty::new(qty),
        unit_cost: px(cost),
        fee: Decimal::ZERO,
        opened_ts_ns: 0,
    });
    Holding {
        position,
        price: px(price),
        available: Some(qty),
    }
}

fn open(symbol: &str, side: Side, remaining: Decimal, price: Option<Decimal>) -> AccountOrder {
    AccountOrder {
        id: format!("open-{symbol}-{side:?}"),
        instrument: InstrumentId::try_new("ALPACA", symbol).unwrap(),
        side,
        remaining,
        price: price.map(px),
    }
}

/// 10,000 dollars, of which 1,000 are in 10 AAPL.
fn state() -> AccountState {
    AccountState {
        cash: dec!(9000),
        equity: dec!(10000),
        last_equity: dec!(10000),
        moved: Some(Decimal::ZERO),
        holdings: vec![holding("AAPL", dec!(10), dec!(95), dec!(100))],
        open_orders: Vec::new(),
    }
}

#[async_trait]
impl PracticeAccount for Bench {
    async fn account(&self) -> Result<AccountState, VenueError> {
        let state = self.state.lock().unwrap().clone();
        state.ok_or_else(|| VenueError::Timeout("alpaca".into()))
    }

    async fn submit(&self, intent: &OrderIntent) -> Result<ExecutionEvent, VenueError> {
        self.sent.lock().unwrap().push(intent.clone());
        match self.broker {
            Broker::Takes => Ok(ExecutionEvent::Accepted {
                client_order_id: intent.client_order_id().into(),
                venue_order_id: "b1".into(),
            }),
            Broker::Refuses => Err(VenueError::Rejected {
                venue: "alpaca".into(),
                reason: "account PA123 may not".into(),
            }),
            Broker::IsUnclear => Err(VenueError::Timeout("alpaca".into())),
            Broker::NeverAnswers => std::future::pending().await,
        }
    }
}

#[async_trait]
impl MarketFeed for Bench {
    fn id(&self) -> &str {
        "test"
    }

    async fn fetch_quote(&self, instrument: &InstrumentId) -> Result<Tick, VenueError> {
        Ok(Tick {
            instrument: instrument.clone(),
            ts_ns: now_ns(),
            last: px(*self.price.lock().unwrap()),
            size: Qty::ZERO,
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
        Ok(Vec::new())
    }
}

/// Types the code it is shown, after doing something else first.
struct Typist<'a> {
    screen: String,
    code: String,
    first: Box<dyn FnMut() + Send + 'a>,
    types: Option<&'static str>,
}

impl<'a> Typist<'a> {
    fn new(first: impl FnMut() + Send + 'a) -> Self {
        Self {
            screen: String::new(),
            code: String::new(),
            first: Box::new(first),
            types: None,
        }
    }

    fn honest() -> Self {
        Self::new(|| {})
    }
}

impl Person for Typist<'_> {
    fn tell(&mut self, text: &str) {
        self.screen += text;
    }

    fn answer(&mut self, prompt: &str) -> Result<String> {
        self.screen += prompt;
        let code = prompt.split("type ").nth(1).unwrap();
        self.code = code.split('.').next().unwrap().to_string();
        (self.first)();
        Ok(format!("{}\n", self.types.unwrap_or(&self.code)))
    }
}

impl Bench {
    fn new(broker: Broker) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, SeqCst);
        let dir =
            std::env::temp_dir().join(format!("stockwise-confirm-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("staged")).unwrap();
        Self {
            store: Store::beside(&dir.join("paper.db")),
            dir,
            state: Mutex::new(Some(state())),
            price: Mutex::new(dec!(100)),
            limits: Mutex::new(Ok(limits())),
            broker,
            sent: Mutex::default(),
        }
    }

    fn file(&self, id: &str) -> PathBuf {
        self.dir.join("staged").join(format!("{id}.waiting.json"))
    }

    /// Put an order where the AI server would.
    fn stage(&self, name: &str, side: Side, qty: Decimal, limit: Decimal) -> StagedOrder {
        let order = StagedOrder {
            id: name.into(),
            side,
            instrument: id("AAPL"),
            qty,
            limit,
            staged_ns: now_ns(),
            limits: limits(),
        };
        self.write(&order);
        order
    }

    fn write(&self, order: &StagedOrder) {
        std::fs::write(self.file(&order.id), serde_json::to_vec(order).unwrap()).unwrap();
    }

    fn buy(&self) -> StagedOrder {
        self.stage("order1", Side::Buy, dec!(10), dec!(101))
    }

    async fn confirm(&self, name: &str, person: &mut Typist<'_>) -> Result<String> {
        let desk = Desk {
            store: &self.store,
            account: self,
            feed: self,
            limits: &|| self.limits.lock().unwrap().clone(),
            settings: "/home/me/stockwise.toml".into(),
        };
        desk.place_practice_order(name, person).await
    }

    fn sent(&self) -> usize {
        self.sent.lock().unwrap().len()
    }

    fn change(&self, change: impl Fn(&mut AccountState)) {
        change(self.state.lock().unwrap().as_mut().unwrap());
    }

    fn fate(&self) -> Fate {
        self.store.used()[0].1.clone()
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn a_person_sees_the_whole_order_and_sends_it_once() {
    let bench = Bench::new(Broker::Takes);
    bench.change(|s| {
        s.open_orders = vec![open("MSFT", Side::Buy, dec!(2), Some(dec!(400)))];
        s.last_equity = dec!(10050);
    });
    bench.buy();
    let mut person = Typist::honest();
    let done = bench.confirm("order1", &mut person).await.unwrap();
    assert!(done.contains("Alpaca practice account"), "{done}");
    for text in [
        "ORDER FOR YOUR ALPACA PRACTICE ACCOUNT  (no real money)",
        "BUY 10 AAPL, limit 101 USD\n  Good for one trading day: today, or the next one if the market has closed",
        "Costs at most    1,010.00 USD",
        "the limit is 1% above it",
        "You hold         10 AAPL, and 20 afterwards",
        "9,000.00 USD in cash, 10,000.00 USD in all, -50.00 USD since 16:00 in New York on",
        "Buy 2 MSFT at 400",
        "one order 5,000.00 USD",
        "/home/me/stockwise.toml",
    ] {
        assert!(
            person.screen.contains(text),
            "{text} is not in\n{}",
            person.screen
        );
    }
    assert!(
        !format!("{}{done}", person.screen)
            .to_lowercase()
            .contains("live")
    );

    let sent = bench.sent.lock().unwrap().clone();
    let OrderIntent::Submit {
        client_order_id,
        instrument,
        side,
        qty,
        order_type,
        tif,
    } = &sent[0]
    else {
        panic!("{sent:?}");
    };
    assert_eq!(client_order_id, "stockwise-order1");
    assert_eq!((instrument, side), (&id("AAPL"), &Side::Buy));
    assert_eq!((qty.as_decimal(), tif), (dec!(10), &TimeInForce::Day));
    assert_eq!(
        *order_type,
        OrderType::Limit {
            price: px(dec!(101))
        }
    );
    assert!(matches!(bench.fate(), Fate::Sent { .. }));
    assert!(!person.screen.contains("Not known") && !person.screen.contains("Moved today"));

    // The same order again, also when its file is put back.
    assert!(
        bench
            .confirm("order1", &mut Typist::honest())
            .await
            .is_err()
    );
    bench.buy();
    assert!(
        bench
            .confirm("order1", &mut Typist::honest())
            .await
            .is_err()
    );
    assert_eq!(bench.sent(), 1);
}

#[tokio::test]
async fn the_code_is_new_each_time_and_is_written_nowhere() {
    let bench = Bench::new(Broker::Takes);
    bench.buy();
    let mut codes = std::collections::BTreeSet::new();
    for typed in ["", "yes", "AAAAAA"] {
        let mut person = Typist::honest();
        person.types = Some(typed);
        let refused = bench.confirm("order1", &mut person).await.unwrap_err();
        assert!(refused.to_string().contains("does not match"), "{refused}");
        codes.insert(person.code);
    }
    let mut person = Typist::honest();
    bench.confirm("order1", &mut person).await.unwrap();
    codes.insert(person.code);
    assert_eq!(codes.len(), 4, "{codes:?}");
    assert_eq!(bench.sent(), 1);
    for entry in std::fs::read_dir(bench.dir.join("staged"))
        .unwrap()
        .flatten()
    {
        let text = std::fs::read_to_string(entry.path()).unwrap();
        for code in &codes {
            assert!(
                !text.contains(code.as_str()),
                "{code} is in {:?}",
                entry.path()
            );
        }
    }
}

#[tokio::test]
async fn what_changes_while_the_person_types_stops_the_order() {
    type Change = fn(&Bench);
    let cases: [(&str, Change); 13] = [
        ("was changed while", |b| {
            let mut other = b.store.load("order1").unwrap().order;
            other.qty = dec!(40);
            b.write(&other);
        }),
        ("no order `order1` waits", |b| {
            b.store.cancel("order1").unwrap()
        }),
        ("kill switch", |b| {
            b.limits.lock().unwrap().as_mut().unwrap().kill_switch_armed = true;
        }),
        ("max_order_notional", |b| {
            b.limits
                .lock()
                .unwrap()
                .as_mut()
                .unwrap()
                .max_order_notional = dec!(1000);
        }),
        ("looser", |b| {
            b.limits.lock().unwrap().as_mut().unwrap().max_daily_loss = dec!(501);
        }),
        // Stricter than before and still kept by this order, but not what the person was shown.
        ("limits changed", |b| {
            b.limits.lock().unwrap().as_mut().unwrap().max_daily_loss = dec!(499);
        }),
        ("account changed", |b| b.change(|s| s.cash = dec!(8000))),
        ("limits are not known", |b| {
            *b.limits.lock().unwrap() = Err("gone".into());
        }),
        ("could not be read", |b| *b.state.lock().unwrap() = None),
        ("account changed", |b| {
            b.change(|s| s.holdings[0] = holding("AAPL", dec!(11), dec!(95), dec!(100)));
        }),
        ("account changed", |b| {
            b.change(|s| s.open_orders = vec![open("MSFT", Side::Buy, dec!(1), Some(dec!(9)))]);
        }),
        ("daily loss limit", |b| {
            b.change(|s| s.last_equity = dec!(10500))
        }),
        ("5% is accepted", |b| *b.price.lock().unwrap() = dec!(90)),
    ];
    for (why, change) in cases {
        let bench = Bench::new(Broker::Takes);
        bench.buy();
        let mut person = Typist::new(|| change(&bench));
        let refused = bench.confirm("order1", &mut person).await.unwrap_err();
        let refused = format!("{refused:#}");
        assert!(refused.contains(why), "{why}: {refused}");
        assert_eq!(bench.sent(), 0, "{why}");
        assert!(bench.store.used().is_empty(), "{why}");
    }
}

/// The limits were stricter than at staging when the person looked, and went back after that.
#[tokio::test]
async fn limits_loosened_after_they_were_shown_stop_the_order() {
    let bench = Bench::new(Broker::Takes);
    bench.buy();
    let daily = |loss| {
        bench
            .limits
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .max_daily_loss = loss;
    };
    daily(dec!(400));
    let mut person = Typist::new(|| daily(dec!(500)));
    let refused = bench.confirm("order1", &mut person).await.unwrap_err();
    assert!(refused.to_string().contains("limits changed"), "{refused}");
    assert_eq!(bench.sent(), 0);
}

#[tokio::test]
async fn an_order_ends_while_the_person_thinks() {
    let bench = Bench::new(Broker::Takes);
    let mut order = bench.buy();
    order.staged_ns = now_ns() - LIFETIME_NS + 1_500_000_000;
    bench.write(&order);
    let mut person = Typist::new(|| std::thread::sleep(Duration::from_millis(1600)));
    let refused = bench.confirm("order1", &mut person).await.unwrap_err();
    assert!(refused.to_string().contains("expired"), "{refused}");
    assert_eq!(bench.sent(), 0);
}

#[tokio::test]
async fn only_one_confirmation_is_open_at_a_time() {
    let bench = Bench::new(Broker::Takes);
    bench.buy();
    bench.stage("order2", Side::Buy, dec!(10), dec!(101));
    let other = Store::beside(&bench.dir.join("paper.db"));
    let held = other.lock().unwrap();
    for name in ["order1", "order2"] {
        let refused = bench
            .confirm(name, &mut Typist::honest())
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("another confirmation"),
            "{refused}"
        );
    }
    assert_eq!(bench.sent(), 0);
    drop(held);
    bench
        .confirm("order2", &mut Typist::honest())
        .await
        .unwrap();
    assert_eq!(bench.sent(), 1);
}

#[tokio::test]
async fn an_order_whose_end_is_not_known_is_never_sent_again() {
    // The program stops after the broker got the order and before it answered.
    let bench = Bench::new(Broker::NeverAnswers);
    bench.buy();
    let mut person = Typist::honest();
    tokio::select! {
        ended = bench.confirm("order1", &mut person) => panic!("{ended:?}"),
        () = async {
            while bench.sent() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        } => {}
    }
    assert_eq!((bench.sent(), bench.fate()), (1, Fate::Sending));
    bench.buy();
    assert!(
        bench
            .confirm("order1", &mut Typist::honest())
            .await
            .is_err()
    );
    assert_eq!(bench.sent(), 1);

    let bench = Bench::new(Broker::IsUnclear);
    bench.buy();
    let unclear = bench
        .confirm("order1", &mut Typist::honest())
        .await
        .unwrap_err();
    let unclear = unclear.to_string();
    assert!(unclear.contains("IT IS NOT CLEAR") && unclear.contains("stockwise-order1"));
    assert!(matches!(bench.fate(), Fate::Unknown { .. }));
    assert!(
        bench
            .confirm("order1", &mut Typist::honest())
            .await
            .is_err()
    );
    assert_eq!(bench.sent(), 1);
}

#[tokio::test]
async fn a_refusal_is_told_to_the_person_and_not_to_the_ai() {
    let bench = Bench::new(Broker::Refuses);
    bench.buy();
    let refused = bench
        .confirm("order1", &mut Typist::honest())
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("PA123"), "{refused}");
    let fate = bench.fate();
    assert!(
        matches!(&fate, Fate::NotSent { reason } if !reason.contains("PA123")),
        "{fate:?}"
    );
}

#[tokio::test]
async fn the_account_and_its_open_orders_count_for_the_limits() {
    type Change = fn(&mut AccountState);
    let buy = |qty| (Side::Buy, qty, dec!(100));
    let sell = |qty| (Side::Sell, qty, dec!(99));
    let cases: [(&str, (Side, Decimal, Decimal), Change); 17] = [
        ("", buy(dec!(40)), |_| {}),
        // Split into two orders it is still too large.
        ("max_order_notional", buy(dec!(40)), |s| {
            s.open_orders = vec![open("AAPL", Side::Buy, dec!(11), Some(dec!(100)))];
        }),
        ("position weight", buy(dec!(41)), |_| {}),
        // Both buys may fill before the sale does, which makes 60 shares and not 50.
        ("position weight", buy(dec!(30)), |s| {
            s.open_orders = vec![
                open("AAPL", Side::Buy, dec!(20), Some(dec!(100))),
                open("AAPL", Side::Sell, dec!(10), Some(dec!(120))),
            ];
        }),
        ("in cash", buy(dec!(30)), |s| s.cash = dec!(2999)),
        ("in cash", buy(dec!(30)), |s| {
            s.open_orders = vec![open("MSFT", Side::Buy, dec!(61), None)];
        }),
        ("daily loss limit", buy(dec!(1)), |s| {
            s.last_equity = dec!(10500)
        }),
        // A holding that lost 600 since it was bought: when is not known, so it counts.
        ("daily loss limit", buy(dec!(1)), |s| {
            s.holdings
                .push(holding("MSFT", dec!(1), dec!(1000), dec!(400)));
        }),
        ("", sell(dec!(10)), |_| {}),
        ("", sell(dec!(10)), |s| s.last_equity = dec!(99999)),
        ("daily loss limit", buy(dec!(1)), |s| {
            // A deposit of 600 does not hide a loss of 550, nor does taking out 600 look like none.
            s.last_equity = dec!(9950);
            s.moved = Some(dec!(600));
        }),
        ("daily loss limit", buy(dec!(1)), |s| {
            s.last_equity = dec!(10600);
            s.moved = Some(dec!(-600));
        }),
        // Shares locked by an order that is not in the list.
        ("free to sell", sell(dec!(10)), |s| {
            s.holdings[0].available = Some(dec!(9));
        }),
        ("free to sell", sell(dec!(1)), |s| {
            s.holdings[0].available = None
        }),
        ("Selling more than you hold", sell(dec!(11)), |_| {}),
        ("Selling more than you hold", sell(dec!(10)), |s| {
            s.open_orders = vec![open("AAPL", Side::Sell, dec!(1), Some(dec!(120)))];
        }),
        ("Selling more than you hold", sell(dec!(1)), |s| {
            s.holdings.clear()
        }),
    ];
    for (n, (why, (side, qty, limit), change)) in cases.into_iter().enumerate() {
        let bench = Bench::new(Broker::Takes);
        bench.change(change);
        bench.stage("order1", side, qty, limit);
        let mut person = Typist::honest();
        let answer = bench.confirm("order1", &mut person).await;
        if why.is_empty() {
            assert!(answer.is_ok(), "{n}: {answer:?}");
            continue;
        }
        let refused = format!("{:#}", answer.unwrap_err());
        assert!(refused.contains(why), "{n} {why}: {refused}");
        assert!(person.code.is_empty(), "{n}: it was not even shown");
        assert_eq!(bench.sent(), 0, "{n}");
    }
}

#[tokio::test]
async fn the_kill_switch_stops_a_buy_and_lets_a_holding_be_closed() {
    let bench = Bench::new(Broker::Takes);
    let mut armed = limits();
    armed.kill_switch_armed = true;
    *bench.limits.lock().unwrap() = Ok(armed);
    bench.buy();
    let refused = bench
        .confirm("order1", &mut Typist::honest())
        .await
        .unwrap_err();
    assert!(
        format!("{refused:#}").contains("kill switch"),
        "{refused:#}"
    );
    bench.stage("order2", Side::Sell, dec!(10), dec!(99));
    bench
        .confirm("order2", &mut Typist::honest())
        .await
        .unwrap();
    assert_eq!(bench.sent(), 1);
}

#[test]
fn a_pipe_or_an_ai_tool_is_not_a_person() {
    let nobody = |_: &str| None;
    assert!(need_a_person(true, nobody).is_ok());
    assert!(need_a_person(false, nobody).is_err());
    for tool in AI_TOOLS {
        let refused = need_a_person(true, |name| (name == *tool).then(|| "1".into()));
        assert!(refused.unwrap_err().to_string().contains(tool));
    }
}

/// Fails if anything but [`Desk::place_practice_order`] can make a broker's account trade.
#[test]
fn nothing_else_in_the_program_sends_an_order_to_a_broker() {
    fn sources(dir: &Path, found: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                sources(&path, found);
            } else if path.extension().is_some_and(|e| e == "rs") && !path.ends_with(file!()) {
                found.push(path);
            }
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for part in [
        "src",
        "crates/stockwise-mcp/src",
        "crates/stockwise-tui/src",
    ] {
        sources(&root.join(part), &mut files);
    }
    let own = files
        .iter()
        .position(|f| f.ends_with("cli/practice_order.rs"));
    let own = std::fs::read_to_string(files.swap_remove(own.unwrap())).unwrap();
    assert_eq!(own.matches(".submit_order(").count(), 1);
    assert_eq!(own.matches("ExecutionVenue::submit(").count(), 1);
    assert!(files.len() > 50);
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        for word in [
            ".submit_order(",
            "ExecutionVenue::submit",
            "LiveBackplane",
            "AlpacaVenue",
        ] {
            assert!(!text.contains(word), "{} has {word}", file.display());
        }
        // Opened for `venue test` and `venue login`, which only read.
        if text.contains("open_execution_venue") || text.contains("ExecutionVenue") {
            assert!(!text.contains(".submit("), "{} submits", file.display());
        }
    }
}

#[tokio::test]
async fn the_screen_says_what_is_known_about_money_moved_today() {
    for (moved, text) in [
        (None, "Not known        whether you moved money"),
        (Some(dec!(250)), "Moved today      250.00 USD in or out"),
    ] {
        let bench = Bench::new(Broker::Takes);
        bench.change(|s| s.moved = moved);
        bench.buy();
        let mut person = Typist::honest();
        bench.confirm("order1", &mut person).await.unwrap();
        assert!(person.screen.contains(text), "{}", person.screen);
    }
}

#[test]
fn the_prompt_is_flushed_before_waiting_for_the_code() {
    use std::cell::RefCell;
    use std::io::{self, BufRead, LineWriter, Read, Write};
    use std::rc::Rc;

    struct Shared(Rc<RefCell<Vec<u8>>>);
    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct CheckingInput<'a> {
        seen: Rc<RefCell<Vec<u8>>>,
        expected: &'a str,
        reply: &'a [u8],
        pos: usize,
    }
    impl Read for CheckingInput<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let rem = self.fill_buf()?;
            let n = rem.len().min(buf.len());
            buf[..n].copy_from_slice(&rem[..n]);
            self.consume(n);
            Ok(n)
        }
    }
    impl BufRead for CheckingInput<'_> {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            let shown = String::from_utf8_lossy(&self.seen.borrow()).into_owned();
            assert_eq!(shown, self.expected, "prompt was still buffered on stdout");
            Ok(&self.reply[self.pos..])
        }
        fn consume(&mut self, amt: usize) {
            self.pos += amt;
        }
    }

    let prompt =
        "\nTo send it to your Alpaca practice account, type 23ABCD. Anything else sends nothing: ";
    let shown = Rc::new(RefCell::new(Vec::new()));
    let mut out = LineWriter::new(Shared(Rc::clone(&shown)));
    let mut input = CheckingInput {
        seen: shown,
        expected: prompt,
        reply: b"23ABCD\n",
        pos: 0,
    };
    let answer = read_answer(prompt, &mut out, &mut input).unwrap();
    assert_eq!(answer, "23ABCD\n");
}
