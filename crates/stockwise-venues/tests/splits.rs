//! From a venue's answer about a split to the corrected paper account.

use async_trait::async_trait;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::BTreeMap;
use std::sync::Mutex;
use stockwise_engine::{CostModel, PaperBackplane, QuoteDate};
use stockwise_types::{
    Bar, Currency, ExecutionEvent, InstrumentId, MarketEvent, Money, OrderIntent, OrderType, Price,
    Qty, RiskLimits, SessionState, Side, Split, SplitRatio, Tick, TimeInForce,
};
use stockwise_venues::waiting::catch_up;
use stockwise_venues::{History, MarketFeed, OddBar, VenueError};

const HOUR_NS: i64 = 3_600 * 1_000_000_000;
const DAY_NS: i64 = 24 * HOUR_NS;
/// Friday 18 December 2026, 14:30 UTC: the open of the day on which everything is bought.
const FRIDAY: i64 = 20_805 * DAY_NS + 29 * HOUR_NS / 2;
const MONDAY: i64 = FRIDAY + 3 * DAY_NS;

const LIMITS: RiskLimits = RiskLimits {
    max_order_notional: dec!(1000000),
    max_position_weight_pct: dec!(100),
    max_daily_loss: dec!(1000000),
    kill_switch_armed: false,
};

/// One share that closed Friday at 1000 and trades at 100 since Monday.
struct Venue {
    id: InstrumentId,
    splits: Vec<Split>,
    /// Friday's price as the venue gives it now.
    friday: Decimal,
    quoted: (Decimal, i64),
    down: bool,
    /// Only the history does not answer.
    no_history: bool,
    asked: Mutex<usize>,
}

impl Venue {
    fn new(symbol: &str, ratio: Option<(i64, i64)>) -> Self {
        let id: InstrumentId = symbol.parse().unwrap();
        let split = ratio.map(|(new, old)| Split {
            instrument: id.clone(),
            ex_ns: MONDAY,
            ratio: SplitRatio::try_new(new.into(), old.into()),
        });
        Self {
            id,
            splits: split.into_iter().collect(),
            friday: dec!(100),
            quoted: (dec!(100), MONDAY + 1),
            down: false,
            no_history: false,
            asked: Mutex::new(0),
        }
    }
}

#[async_trait]
impl MarketFeed for Venue {
    fn id(&self) -> &str {
        "test"
    }

    async fn fetch_quote(&self, _: &InstrumentId) -> Result<Tick, VenueError> {
        if self.down {
            return Err(VenueError::Disconnected("test".into()));
        }
        Ok(tick(&self.id, self.quoted.0, self.quoted.1))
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
    ) -> Result<History, VenueError> {
        if resolution != "1d" {
            // The prices that an order missed. The look for splits asks for days.
            let bars = self
                .fetch_bars_between(id, resolution, from_ns, to_ns)
                .await?;
            return Ok(History {
                bars,
                ..History::default()
            });
        }
        *self.asked.lock().unwrap() += 1;
        if self.no_history {
            return Err(VenueError::Http("test".into()));
        }
        let bars = self.fetch_bars_between(id, "1d", from_ns, to_ns).await?;
        let mut splits = self.splits.clone();
        splits.retain(|s| (from_ns..=to_ns).contains(&s.ex_ns));
        Ok(History {
            bars,
            splits,
            ..History::default()
        })
    }

    /// Friday's day or, as minutes, its last one.
    async fn fetch_bars_between(
        &self,
        _: &InstrumentId,
        resolution: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<Vec<Bar>, VenueError> {
        if self.down {
            return Err(VenueError::Disconnected("test".into()));
        }
        let price = Price::try_new(self.friday).unwrap();
        let end = FRIDAY + 13 * HOUR_NS / 2;
        let open_ts_ns = if resolution == "1d" {
            FRIDAY
        } else {
            end - 60 * 1_000_000_000
        };
        let bar = Bar {
            instrument: self.id.clone(),
            open_ts_ns,
            close_ts_ns: end - 1,
            open: price,
            high: price,
            low: price,
            close: price,
            volume: dec!(1),
        };
        let wanted = (from_ns..=to_ns).contains(&open_ts_ns);
        Ok(wanted.then_some(bar).into_iter().collect())
    }
}

fn tick(id: &InstrumentId, price: Decimal, ts_ns: i64) -> Tick {
    Tick {
        instrument: id.clone(),
        ts_ns,
        last: Price::try_new(price).unwrap(),
        size: Qty::new(dec!(1)),
        bid: None,
        ask: None,
        session: SessionState::Regular,
    }
}

/// An account that bought 10 on Friday at 1000, with a buy of 2 waiting at `limit`.
fn account(id: &InstrumentId, limit: Option<Decimal>) -> PaperBackplane {
    let currency = id.infer_currency(Currency::USD);
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    paper.deposit(Money::new(dec!(100000), currency)).unwrap();
    let price = Price::try_new(dec!(1000)).unwrap();
    let marks = BTreeMap::from([(id.clone(), price)]);
    let market = [("held", dec!(10), OrderType::Market)];
    let waits = limit.map(|p| {
        let price = Price::try_new(p).unwrap();
        ("waits", dec!(2), OrderType::Limit { price })
    });
    for (n, (name, qty, order_type)) in market.into_iter().chain(waits).enumerate() {
        let at_ns = FRIDAY + HOUR_NS + n as i64;
        let order = OrderIntent::Submit {
            client_order_id: name.into(),
            instrument: id.clone(),
            side: Side::Buy,
            qty: Qty::new(qty),
            order_type,
            tif: TimeInForce::Gtc,
        };
        let free = CostModel::none();
        paper
            .submit_for_next_price(&order, price, currency, &free, &LIMITS, &marks, at_ns)
            .unwrap();
        let seen = tick(id, dec!(1000), at_ns);
        let date = QuoteDate::of(&seen, None, at_ns);
        paper.set_quote_dates(&BTreeMap::from([(id.clone(), date)]));
        let event = MarketEvent::Tick(seen);
        paper.on_market(&event, &LIMITS, &marks, at_ns).unwrap();
    }
    assert_eq!(
        paper.open_orders().unwrap().len(),
        usize::from(limit.is_some())
    );
    paper
}

async fn look(
    venue: &Venue,
    paper: &mut PaperBackplane,
    now_ns: i64,
) -> (Vec<ExecutionEvent>, String) {
    let mut notes = Vec::new();
    let limits = |_: &mut Vec<String>| (&LIMITS).into();
    let events = catch_up(venue, paper, limits, now_ns, &mut notes).await;
    (events.unwrap(), notes.join("\n"))
}

fn held(paper: &PaperBackplane) -> (Decimal, Decimal) {
    let position = &paper.positions().unwrap()[0];
    (position.net_qty(), position.avg_unit_cost().unwrap())
}

#[tokio::test]
async fn a_look_at_the_account_corrects_a_split_a_bonus_and_a_reverse_split_once() {
    for symbol in ["AAPL", "RELIANCE.NS"] {
        for (new, old, want) in [
            (10, 1, (dec!(100), dec!(100))),
            (2, 1, (dec!(20), dec!(500))),
            (1, 5, (dec!(2), dec!(5000))),
        ] {
            let mut venue = Venue::new(symbol, Some((new, old)));
            venue.friday = dec!(1000) * Decimal::from(old) / Decimal::from(new);
            let mut paper = account(&venue.id, None);
            let (_, said) = look(&venue, &mut paper, MONDAY + 2).await;
            assert_eq!(held(&paper), want, "{symbol} {said}");
            let ratio = format!("{new} for {old}");
            assert!(
                said.contains(&ratio) && said.contains("same total cost"),
                "{said}"
            );
            // Within the quarter of an hour nobody is asked, and later nothing is booked again.
            for (later, asked) in [(HOUR_NS / 60, 1), (HOUR_NS, 2)] {
                let (_, said) = look(&venue, &mut paper, MONDAY + later).await;
                assert_eq!((held(&paper), said.as_str()), (want, ""));
                assert_eq!(*venue.asked.lock().unwrap(), asked);
            }
        }
    }
}

#[tokio::test]
async fn a_split_waits_for_the_first_price_of_a_new_share() {
    let mut venue = Venue::new("AAPL", Some((10, 1)));
    // The limit of 900 is for an old share. Friday's 100 is restated, and Monday has no trade yet.
    let mut paper = account(&venue.id, Some(dec!(900)));
    venue.quoted = (dec!(1000), FRIDAY + 2 * HOUR_NS);
    let (events, said) = look(&venue, &mut paper, MONDAY + 1).await;
    assert!(events.is_empty() && said.is_empty(), "{events:?} {said}");
    assert_eq!(held(&paper), (dec!(10), dec!(1000)));

    venue.quoted = (dec!(95), MONDAY + 1);
    let (events, said) = look(&venue, &mut paper, MONDAY + 2).await;
    assert_eq!(events, [], "95 is above the new limit of 90");
    assert!(
        said.contains("Waiting order waits (buy 2 at 900) is now to buy 20 at 90"),
        "{said}"
    );
    venue.quoted = (dec!(89), MONDAY + 3);
    let (events, _) = look(&venue, &mut paper, MONDAY + 4).await;
    let [ExecutionEvent::Filled(fill)] = &events[..] else {
        panic!("{events:?}");
    };
    assert_eq!(fill.fill_qty.as_decimal(), dec!(20));
}

#[tokio::test]
async fn without_a_ratio_the_user_is_told_and_nothing_changes() {
    // Prices restated without a word of a split, a spin-off, and no connection.
    let mut silent = Venue::new("AAPL", None);
    silent.quoted = (dec!(1000), MONDAY + 1);
    let mut spin_off = Venue::new("AAPL", Some((1281, 1000)));
    spin_off.quoted = (dec!(950), MONDAY + 1);
    let mut half = Venue::new("AAPL", Some((10, 1)));
    half.no_history = true;
    let mut down = Venue::new("AAPL", Some((10, 1)));
    down.down = true;
    for (venue, hint) in [
        (&silent, "divided by about 10"),
        (&spin_off, "without a clear ratio"),
        (&half, "could not look for splits"),
        (&down, "could not look for splits"),
    ] {
        let mut paper = account(&venue.id, Some(dec!(900)));
        // Also not when somebody looks again right away.
        for look_no in 0..2 {
            let (events, said) = look(venue, &mut paper, MONDAY + 2 + look_no).await;
            assert!(look_no > 0 || said.contains(hint), "{said}");
            // The restated 100 of Friday did not reach the buy at 900.
            assert!(events.is_empty(), "{hint}: {events:?}");
        }
        assert_eq!(held(&paper), (dec!(10), dec!(1000)));
    }
    // A price that only fell says nothing.
    let mut crash = Venue::new("AAPL", None);
    crash.friday = dec!(1000);
    let mut paper = account(&crash.id, None);
    let (_, said) = look(&crash, &mut paper, MONDAY + 2).await;
    assert_eq!(said, "");
}

/// Takes a second to answer about each share, all of which were split 2 for 1 on Monday. It never answers
/// about those named.
struct Slow(&'static [&'static str]);

#[async_trait]
impl MarketFeed for Slow {
    fn id(&self) -> &str {
        "slow"
    }

    async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
        Ok(tick(id, dec!(480), MONDAY + 1))
    }

    async fn fetch_bars(
        &self,
        _: &InstrumentId,
        _: &str,
        _: usize,
    ) -> Result<Vec<Bar>, VenueError> {
        Ok(Vec::new())
    }

    async fn fetch_bars_between(
        &self,
        _: &InstrumentId,
        _: &str,
        _: i64,
        _: i64,
    ) -> Result<Vec<Bar>, VenueError> {
        Ok(Vec::new())
    }

    async fn fetch_history(
        &self,
        id: &InstrumentId,
        _: &str,
        _: i64,
        _: i64,
    ) -> Result<History, VenueError> {
        if self.0.contains(&id.symbol()) {
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let split = Split {
            instrument: id.clone(),
            ex_ns: MONDAY,
            ratio: SplitRatio::try_new(dec!(2), dec!(1)),
        };
        Ok(History {
            splits: vec![split],
            ..History::default()
        })
    }
}

/// Many holdings and a slow venue: each look goes on where the one before stopped, also when it comes hours
/// later. The buy waits until each holding is known whose price can be that of a new share.
#[tokio::test(start_paused = true)]
async fn many_holdings_are_looked_up_in_turns_and_then_the_order_fills() {
    // The order is for the last share by name.
    let ids: Vec<InstrumentId> = (0..25)
        .map(|n| format!("S{}", char::from(b'A' + n)).parse().unwrap())
        .collect();
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    let usd = Currency::USD;
    paper.deposit(Money::new(dec!(1000000), usd)).unwrap();
    let price = Price::try_new(dec!(1000)).unwrap();
    let marks: BTreeMap<_, _> = ids.iter().map(|id| (id.clone(), price)).collect();
    let limit = OrderType::Limit {
        price: Price::try_new(dec!(990)).unwrap(),
    };
    let held = ids.iter().map(|id| (id, "held", OrderType::Market));
    for (id, name, order_type) in held.chain([(&ids[24], "waits", limit)]) {
        let order = OrderIntent::Submit {
            client_order_id: format!("{name}-{id}"),
            instrument: id.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(2)),
            order_type,
            tif: TimeInForce::Gtc,
        };
        let free = CostModel::none();
        paper
            .submit_for_next_price(&order, price, usd, &free, &LIMITS, &marks, FRIDAY + 1)
            .unwrap();
        let event = MarketEvent::Tick(tick(id, dec!(1000), FRIDAY + 1));
        paper
            .on_market(&event, &LIMITS, &marks, FRIDAY + 1)
            .unwrap();
    }
    assert_eq!(paper.positions().unwrap().len(), 25);

    for look_no in 0..4 {
        let began = tokio::time::Instant::now();
        let mut notes = Vec::new();
        let limits = |_: &mut Vec<String>| (&LIMITS).into();
        let now_ns = MONDAY + HOUR_NS * (look_no + 1);
        let events = catch_up(&Slow(&[]), &mut paper, limits, now_ns, &mut notes)
            .await
            .unwrap();
        assert!(began.elapsed().as_secs() <= 15, "{:?}", began.elapsed());
        if look_no < 2 {
            assert!(events.is_empty(), "{events:?}");
            assert_eq!(paper.open_orders().unwrap().len(), 1);
            assert!(notes.iter().any(|n| n.contains("no time")), "{notes:?}");
        } else if look_no == 2 {
            // 2 at 990 became 4 at 495, and 480 reaches that.
            let [ExecutionEvent::Filled(fill)] = &events[..] else {
                panic!("{events:?} {notes:?}");
            };
            assert_eq!(fill.fill_qty.as_decimal(), dec!(4));
        }
    }
    for position in paper.positions().unwrap() {
        let want = if position.instrument == ids[24] {
            dec!(8)
        } else {
            dec!(4)
        };
        assert_eq!(position.net_qty(), want, "{}", position.instrument);
    }
}

#[tokio::test(start_paused = true)]
async fn a_share_without_an_answer_does_not_take_the_time_of_the_others() {
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    let usd = Currency::USD;
    paper.deposit(Money::new(dec!(100000), usd)).unwrap();
    let price = Price::try_new(dec!(1000)).unwrap();
    let ids: Vec<InstrumentId> = ["SA", "SB", "SC"].map(|s| s.parse().unwrap()).into();
    let marks: BTreeMap<_, _> = ids.iter().map(|id| (id.clone(), price)).collect();
    for id in &ids {
        let order = OrderIntent::Submit {
            client_order_id: id.to_string(),
            instrument: id.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(2)),
            order_type: OrderType::Market,
            tif: TimeInForce::Gtc,
        };
        let free = CostModel::none();
        paper
            .submit_for_next_price(&order, price, usd, &free, &LIMITS, &marks, FRIDAY + 1)
            .unwrap();
        let event = MarketEvent::Tick(tick(id, dec!(1000), FRIDAY + 1));
        paper
            .on_market(&event, &LIMITS, &marks, FRIDAY + 1)
            .unwrap();
    }
    let mut notes = Vec::new();
    let limits = |_: &mut Vec<String>| (&LIMITS).into();
    catch_up(&Slow(&["SA"]), &mut paper, limits, MONDAY + 2, &mut notes)
        .await
        .unwrap();
    let held: Vec<_> = paper
        .positions()
        .unwrap()
        .iter()
        .map(|p| p.net_qty())
        .collect();
    assert_eq!(held, [dec!(2), dec!(4), dec!(4)], "{notes:?}");
    assert!(
        notes.iter().any(|n| n.contains("whether SA was split")),
        "{notes:?}"
    );
    // It is the only one still due.
    let due = paper.split_checks(MONDAY + 3).unwrap();
    assert_eq!(
        due.iter()
            .map(|c| c.instrument.symbol())
            .collect::<Vec<_>>(),
        ["SA"]
    );
}

#[tokio::test(start_paused = true)]
async fn shares_with_orders_that_never_answer_leave_time_for_a_holding() {
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    let usd = Currency::USD;
    paper.deposit(Money::new(dec!(100000), usd)).unwrap();
    let price = Price::try_new(dec!(1000)).unwrap();
    let held: InstrumentId = "ZZ".parse().unwrap();
    let marks = BTreeMap::from([(held.clone(), price)]);
    let limit = OrderType::Limit {
        price: Price::try_new(dec!(900)).unwrap(),
    };
    for (symbol, order_type) in [
        ("ZZ", OrderType::Market),
        ("SA", limit),
        ("SB", limit),
        ("SC", limit),
    ] {
        let id: InstrumentId = symbol.parse().unwrap();
        let order = OrderIntent::Submit {
            client_order_id: symbol.into(),
            instrument: id.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(2)),
            order_type,
            tif: TimeInForce::Gtc,
        };
        let free = CostModel::none();
        paper
            .submit_for_next_price(&order, price, usd, &free, &LIMITS, &marks, FRIDAY + 1)
            .unwrap();
        let event = MarketEvent::Tick(tick(&id, dec!(1000), FRIDAY + 1));
        paper
            .on_market(&event, &LIMITS, &marks, FRIDAY + 1)
            .unwrap();
    }
    let limits = |_: &mut Vec<String>| (&LIMITS).into();
    let venue = Slow(&["SA", "SB", "SC"]);
    catch_up(&venue, &mut paper, limits, MONDAY + 2, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(held_of(&paper, &held), dec!(4));
}

fn held_of(paper: &PaperBackplane, id: &InstrumentId) -> Decimal {
    paper.ledger().position(id).unwrap().net_qty()
}

/// The look for splits comes before the open and the quote after it. The venue names the split at the open.
#[tokio::test]
async fn a_quote_from_a_session_that_opened_during_the_look_fills_nothing() {
    let mut venue = Venue::new("AAPL", Some((10, 1)));
    venue.quoted = (dec!(95), MONDAY + 1);
    let mut paper = account(&venue.id, Some(dec!(900)));
    let (events, _) = look(&venue, &mut paper, MONDAY - 1).await;
    assert_eq!(events, [], "95 is a price of a new share");
    // A quote that is newer than the look, in the same session, is used.
    let (_, said) = look(&venue, &mut paper, MONDAY + 2).await;
    assert!(said.contains("10 for 1"), "{said}");
    venue.quoted = (dec!(89), MONDAY + 60_000_000_000);
    let (events, _) = look(&venue, &mut paper, MONDAY + 3).await;
    assert!(
        matches!(events[..], [ExecutionEvent::Filled(_)]),
        "{events:?}"
    );
}

/// Answers with an error about each share but one, and only after almost four seconds.
struct Failing(&'static str);

#[async_trait]
impl MarketFeed for Failing {
    fn id(&self) -> &str {
        "failing"
    }

    async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
        Slow(&[]).fetch_quote(id).await
    }

    async fn fetch_bars(
        &self,
        _: &InstrumentId,
        _: &str,
        _: usize,
    ) -> Result<Vec<Bar>, VenueError> {
        Ok(Vec::new())
    }

    async fn fetch_history(
        &self,
        id: &InstrumentId,
        resolution: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<History, VenueError> {
        if id.symbol() == self.0 {
            return Slow(&[])
                .fetch_history(id, resolution, from_ns, to_ns)
                .await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(3_900)).await;
        Err(VenueError::Http("test".into()))
    }
}

/// An error is no answer either. The next look goes on with the others.
#[tokio::test(start_paused = true)]
async fn shares_whose_look_fails_go_behind_the_others() {
    let mut paper = PaperBackplane::open_in_memory().unwrap();
    let usd = Currency::USD;
    paper.deposit(Money::new(dec!(100000), usd)).unwrap();
    let price = Price::try_new(dec!(1000)).unwrap();
    let ids: Vec<InstrumentId> = ["SA", "SB", "SC", "SD", "ZZ"]
        .map(|s| s.parse().unwrap())
        .into();
    let marks: BTreeMap<_, _> = ids.iter().map(|id| (id.clone(), price)).collect();
    for id in &ids {
        let order = OrderIntent::Submit {
            client_order_id: id.to_string(),
            instrument: id.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(2)),
            order_type: OrderType::Market,
            tif: TimeInForce::Gtc,
        };
        let free = CostModel::none();
        paper
            .submit_for_next_price(&order, price, usd, &free, &LIMITS, &marks, FRIDAY + 1)
            .unwrap();
        let event = MarketEvent::Tick(tick(id, dec!(1000), FRIDAY + 1));
        paper
            .on_market(&event, &LIMITS, &marks, FRIDAY + 1)
            .unwrap();
    }
    // All of them were looked up before the open.
    for id in &ids {
        paper.note_split_check(id, MONDAY - 60_000_000_000).unwrap();
    }
    for look_no in 0..3 {
        let limits = |_: &mut Vec<String>| (&LIMITS).into();
        let now_ns = MONDAY + 2 + look_no * 60_000_000_000;
        catch_up(&Failing("ZZ"), &mut paper, limits, now_ns, &mut Vec::new())
            .await
            .unwrap();
    }
    assert_eq!(held_of(&paper, &ids[4]), dec!(4));
    // The others are still due.
    let due = paper.split_checks(MONDAY + 4 * 60_000_000_000).unwrap();
    assert_eq!(due.len(), 4);
}

/// Sydney opens in the evening before in UTC, so the last price of Friday is of a bar that opened on
/// Thursday, and no bar opens on Friday.
#[tokio::test]
async fn a_restatement_is_noticed_where_the_session_begins_on_the_day_before_in_utc() {
    const THURSDAY_OPEN: i64 = 20_804 * DAY_NS + 23 * HOUR_NS;
    /// Its bar, or word that it was left out.
    struct Sydney(bool);

    #[async_trait]
    impl MarketFeed for Sydney {
        fn id(&self) -> &str {
            "sydney"
        }

        async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
            Ok(tick(id, dec!(1000), MONDAY + 1))
        }

        async fn fetch_bars(
            &self,
            _: &InstrumentId,
            _: &str,
            _: usize,
        ) -> Result<Vec<Bar>, VenueError> {
            Ok(Vec::new())
        }

        async fn fetch_history(
            &self,
            id: &InstrumentId,
            _: &str,
            _: i64,
            _: i64,
        ) -> Result<History, VenueError> {
            let price = Price::try_new(dec!(100)).unwrap();
            let bar = Bar {
                instrument: id.clone(),
                open_ts_ns: THURSDAY_OPEN,
                close_ts_ns: THURSDAY_OPEN + 6 * HOUR_NS - 1,
                open: price,
                high: price,
                low: price,
                close: price,
                volume: dec!(1),
            };
            let odd = OddBar::new(bar.open_ts_ns, bar.close_ts_ns, 11 * 3600, true);
            Ok(match self.0 {
                true => History {
                    bars: vec![bar],
                    ..History::default()
                },
                false => History {
                    odd: vec![odd],
                    ..History::default()
                },
            })
        }
    }

    let check = |seen_ns| stockwise_engine::SplitCheck {
        instrument: "BHP.AX".parse().unwrap(),
        since_ns: THURSDAY_OPEN,
        seen: Some((Price::try_new(dec!(1000)).unwrap(), seen_ns)),
        looked: None,
    };
    // During the session, and in the closing auction ten minutes after it.
    for seen_ns in [
        THURSDAY_OPEN + 5 * HOUR_NS,
        THURSDAY_OPEN + 6 * HOUR_NS + HOUR_NS / 6,
    ] {
        let mut notes = Vec::new();
        let checks = [check(seen_ns)];
        let found = stockwise_venues::splits::find(
            &Sydney(true),
            &checks,
            |_| None,
            MONDAY + 2,
            &mut notes,
        )
        .await;
        assert_eq!(found.restated.len(), 1, "{notes:?}");
        assert!(notes[0].contains("divided by about 10"), "{notes:?}");

        // Friday's bar was left out, so there is nothing to compare with.
        notes.clear();
        let left_out = Sydney(false);
        let found =
            stockwise_venues::splits::find(&left_out, &checks, |_| None, MONDAY + 2, &mut notes)
                .await;
        assert!(found.restated.is_empty(), "{notes:?}");
        assert!(notes[0].contains("could not be compared"), "{notes:?}");
    }
}

/// AAPL was split 10 for 1 and costs 100 now, but nobody answers whether it was. 10 of them bought at 1,000
/// are no loss of 9,000, for which a buy of MSFT that waits would be ended.
#[tokio::test]
async fn an_unknown_split_of_one_share_does_not_end_the_order_of_another() {
    struct Two(Venue);

    #[async_trait]
    impl MarketFeed for Two {
        fn id(&self) -> &str {
            "two"
        }

        async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
            if *id == self.0.id {
                return self.0.fetch_quote(id).await;
            }
            Ok(tick(id, dec!(49), MONDAY + 1))
        }

        async fn fetch_bars(
            &self,
            _: &InstrumentId,
            _: &str,
            _: usize,
        ) -> Result<Vec<Bar>, VenueError> {
            Ok(Vec::new())
        }

        async fn fetch_history(
            &self,
            id: &InstrumentId,
            resolution: &str,
            from_ns: i64,
            to_ns: i64,
        ) -> Result<History, VenueError> {
            if *id == self.0.id {
                return self.0.fetch_history(id, resolution, from_ns, to_ns).await;
            }
            Ok(History::default())
        }
    }

    let tight = RiskLimits {
        max_daily_loss: dec!(5000),
        ..LIMITS
    };
    let (aapl, msft): (InstrumentId, InstrumentId) =
        ("AAPL".parse().unwrap(), "MSFT".parse().unwrap());
    let buy = |order_type| OrderIntent::Submit {
        client_order_id: "waits".into(),
        instrument: msft.clone(),
        side: Side::Buy,
        qty: Qty::new(dec!(10)),
        order_type,
        tif: TimeInForce::Gtc,
    };
    let limit = OrderType::Limit {
        price: Price::try_new(dec!(50)).unwrap(),
    };
    let (usd, free) = (Currency::USD, CostModel::none());
    let price = |p| Price::try_new(p).unwrap();
    let marks = BTreeMap::from([(aapl.clone(), price(dec!(1000)))]);
    let at_ns = FRIDAY + HOUR_NS;
    let send = |paper: &mut PaperBackplane, order_type, at_ns| {
        let order = buy(order_type);
        paper
            .submit_for_next_price(&order, price(dec!(60)), usd, &free, &tight, &marks, at_ns)
            .unwrap();
    };
    let mut venue = Two(Venue::new("AAPL", Some((10, 1))));
    for (no_history, now, filled, order_type) in [
        (true, dec!(100), 0, limit),
        // One for the next price has not had it yet.
        (true, dec!(100), 0, OrderType::Market),
        // One that is suspended keeps its old price, and values the holding as before.
        (true, dec!(1000), 1, limit),
        (false, dec!(100), 1, limit),
        (false, dec!(100), 1, OrderType::Market),
    ] {
        let mut paper = account(&aapl, None);
        send(&mut paper, order_type, at_ns);
        venue.0.no_history = no_history;
        venue.0.quoted.0 = now;
        let mut notes = Vec::new();
        let events = catch_up(
            &venue,
            &mut paper,
            |_| (&tight).into(),
            MONDAY + 2,
            &mut notes,
        );
        let events = events.await.unwrap();
        // Until there is an answer it goes on waiting, and then it fills.
        assert_eq!(events.len(), filled, "{events:?} {notes:?}");
        assert_eq!(paper.open_orders().unwrap().len(), 1 - filled);
        let of =
            |e: &ExecutionEvent| matches!(e, ExecutionEvent::Filled(f) if f.instrument == msft);
        assert!(events.iter().all(of), "{events:?}");
    }

    // Bought at 1,000, and 1,150 at the close. That was seen when the last look had an answer, so without one
    // today 1,310 is no split, and 131 can be one.
    for (now, filled) in [(dec!(1310), 1), (dec!(131), 0)] {
        let mut paper = account(&aapl, None);
        let mut venue = Two(Venue::new("AAPL", None));
        venue.0.friday = dec!(1150);
        let limits = |_: &mut Vec<String>| (&tight).into();
        let saturday = FRIDAY + DAY_NS;
        let mut notes = Vec::new();
        catch_up(&venue, &mut paper, limits, saturday, &mut notes)
            .await
            .unwrap();
        send(&mut paper, OrderType::Market, saturday);
        venue.0.no_history = true;
        venue.0.quoted.0 = now;
        let events = catch_up(&venue, &mut paper, limits, MONDAY + 2, &mut notes);
        let events = events.await.unwrap();
        assert_eq!(events.len(), filled, "{now}: {events:?} {notes:?}");
        assert_eq!(paper.open_orders().unwrap().len(), 1 - filled, "{now}");
    }
}

/// The price of a look is no yardstick when it can be one of new shares while the holding is still in old ones.
#[tokio::test]
async fn a_look_that_may_have_seen_new_shares_leaves_the_last_price_known() {
    let aapl: InstrumentId = "AAPL".parse().unwrap();
    let limits = |_: &mut Vec<String>| (&LIMITS).into();
    let doubted = |paper: &mut PaperBackplane, price: Decimal| {
        paper.set_split_unknown(aapl.clone());
        paper.set_quote_time(aapl.clone(), MONDAY + 2);
        let marks = BTreeMap::from([(aapl.clone(), Price::try_new(price).unwrap())]);
        !paper.doubts(&marks, MONDAY + 2).unwrap().is_empty()
    };
    let saturday = FRIDAY + DAY_NS;
    let old = async || {
        let mut paper = account(&aapl, None);
        let mut venue = Venue::new("AAPL", None);
        venue.friday = dec!(1150);
        catch_up(&venue, &mut paper, limits, saturday, &mut Vec::new())
            .await
            .unwrap();
        paper
    };
    // Friday's price is divided by 10 now, and no split is named, or one without a ratio.
    for nameless in [false, true] {
        let mut paper = old().await;
        let mut venue = Venue::new("AAPL", None);
        venue.friday = dec!(115);
        if nameless {
            venue.splits.push(Split {
                instrument: aapl.clone(),
                ex_ns: MONDAY,
                ratio: None,
            });
        }
        let mut notes = Vec::new();
        catch_up(&venue, &mut paper, limits, MONDAY + 1, &mut notes)
            .await
            .unwrap();
        assert!(doubted(&mut paper, dec!(130)), "{nameless}: {notes:?}");
        assert!(!doubted(&mut paper, dec!(1300)), "{nameless}: {notes:?}");
    }

    // One program asked before the open, and another one booked the split meanwhile.
    let mut paper = old().await;
    let checks = paper.split_checks(MONDAY - 1).unwrap();
    let mut before = Venue::new("AAPL", None);
    before.friday = dec!(1150);
    let mut notes = Vec::new();
    let found =
        stockwise_venues::splits::find(&before, &checks, |_| None, MONDAY - 1, &mut notes).await;
    let mut after = Venue::new("AAPL", Some((10, 1)));
    after.friday = dec!(115);
    after.quoted.0 = dec!(131);
    let booked = catch_up(&after, &mut paper, limits, MONDAY + 2, &mut notes).await;
    booked.unwrap();
    assert_eq!(held(&paper).0, dec!(100), "{notes:?}");
    found.book(&mut paper, MONDAY + 3).unwrap();
    assert!(!doubted(&mut paper, dec!(131)) && doubted(&mut paper, dec!(1310)));
}
