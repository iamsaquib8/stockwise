//! `run --propose`, with a person who approves while it goes on.

use super::*;
use crate::cli::queue::approve_at;
use stockwise_engine::{Proposal, ProposalQueue, ProposalStatus, TomlStrategySpec, proposal_queue};

fn rules(text: &str) -> Box<dyn Strategy> {
    let text = format!(
        "name = \"three\"\nkind = \"rules\"\nentry = [\"close > 1\"]\nexit = [\"close < 1\"]\n{text}"
    );
    let spec: TomlStrategySpec = toml::from_str(&text).unwrap();
    spec.build().unwrap()
}

fn proposals(db: &Db) -> Vec<Proposal> {
    let path = proposal_queue::path_beside(&db.0.join("paper.db"));
    let queue = ProposalQueue::open_read_only(&path).unwrap().unwrap();
    let mut all = queue.list_read_only(None, 0).unwrap();
    all.reverse();
    all
}

/// Approves each proposal as soon as it is there.
fn approving(db: &Db) -> Meanwhile {
    let paper = db.0.join("paper.db");
    let path = proposal_queue::path_beside(&paper);
    Arc::new(move || {
        let Ok(Some(queue)) = ProposalQueue::open_read_only(&path) else {
            return;
        };
        let pending = queue.list_read_only(Some(ProposalStatus::Pending), 0);
        for one in pending.unwrap() {
            let (cfg, prices) = (WorkspaceConfig::default(), BTreeMap::new());
            let now_ns = one.created_ns + 1;
            let format = OutputFormat::Json;
            approve_at(&cfg, &path, &paper, &one.id, &prices, now_ns, format).unwrap();
        }
    })
}

#[tokio::test(start_paused = true)]
async fn approved_orders_trade_as_those_of_a_plain_run() {
    let days = us_days(25);
    let strategy = || rules("order_qty = \"9\"\nexit_after_bars = 3\n");
    let (from, to) = (after(&days, 4), after(&days, 24));
    let plain = Db::new("propose-plain");
    Session1::daily(&days)
        .run(&plain, strategy(), from, to)
        .await;
    // Not the price: the size of an approved order is not held against the traded volume.
    let made = |db: &Db| -> Vec<_> {
        let all = trades(&db.fills(), &days).into_iter();
        all.map(|(bar, side, qty, _, fee)| (bar, side, qty, fee))
            .collect()
    };
    let want = made(&plain);
    assert!(want.len() > 5, "{want:?}");
    // Also in an account that has no cash until the first approval.
    for new in [false, true] {
        let db = Db::new(&format!("propose-approved-{new}"));
        let mut session = Session1::daily(&days);
        session.propose = Some(new);
        session.meanwhile = Some(approving(&db));
        let said = session.run(&db, strategy(), from, to).await;
        assert_eq!(made(&db), want, "{new} {said:#?}");
        // The limits, `compare` and the reports know a strategy's orders by their ids.
        let known = ["three".to_string()].into();
        for fill in db.fills() {
            let id = &fill.client_order_id;
            assert_eq!(waiting::strategy_of(id, &known), Some("three"), "{id}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_signal_that_goes_on_has_one_proposal_to_approve() {
    let days = us_days(6);
    let opens = (0..30).map(|n| days[5].open_ts_ns + n * MINUTE_NS);
    let bars = walk(AAPL, 3, opens, MINUTE_NS);
    let db = Db::new("propose-again");
    let mut session = Session1::daily(&bars);
    session.kind = SegmentKind::Bars1m;
    session.daily = days;
    session.propose = Some(false);
    let (from, to) = (bars[4].close_ts_ns, bars[29].close_ts_ns);
    let said = session
        .run(
            &db,
            rules("size = \"15%\"\n"),
            from + 2 * SECOND_NS,
            to + MINUTE_NS,
        )
        .await;
    let all = proposals(&db);
    assert!(all.len() > 1, "{said:#?}");
    let (last, earlier) = all.split_last().unwrap();
    assert_eq!(last.status, ProposalStatus::Pending);
    for (one, next) in earlier.iter().zip(&all[1..]) {
        assert_eq!(one.status, ProposalStatus::Expired);
        let why = format!("replaced by {}", next.id);
        assert_eq!(one.decision_reason.as_ref(), Some(&why));
    }
}

#[tokio::test(start_paused = true)]
async fn nothing_more_is_proposed_while_an_approved_order_waits() {
    let db = Db::new("propose-waits");
    let paper = db.0.join("paper.db");
    let path = proposal_queue::path_beside(&paper);
    let mut account = db.open();
    account.begin_currency(Currency::USD).unwrap();
    let names = ("three", db.pauses());
    let mut broker = RunBroker::new(
        account,
        fixed(limits()),
        Currency::USD,
        "run-1".into(),
        names,
        false,
    );
    broker.propose_queue = Some(path.clone());
    broker.trading = true;
    broker.prices.insert(inst(AAPL), px(dec!(180)));
    let order = |n: u32, qty| OrderIntent::Submit {
        client_order_id: format!("three-{n}"),
        instrument: inst(AAPL),
        side: Side::Buy,
        qty: Qty::new(qty),
        order_type: OrderType::Market,
        tif: TimeInForce::Day,
    };
    let now_ns = at("2026-12-18T21:00:00Z");
    broker.submit(&order(1, dec!(2)), now_ns).unwrap();
    approving(&db)();
    broker.submit(&order(2, dec!(3)), now_ns + 1).unwrap();
    let all = proposals(&db);
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].execution_order_id.as_deref(), Some("run-1-three-1"));
}
