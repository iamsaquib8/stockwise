//! A basket with `screen = true` in `run --once`.

use super::*;
use crate::cli::screens::once::{ensure_once, left_the_list};
use stockwise_engine::{ListKind, SavedScreen, ScreenLog, Status, TomlStrategySpec};

const LIST: [&str; 4] = [AAPL, "KO", "MSFT", "NVDA"];

/// Every week the two of `LIST` that rose most in three days.
fn rule(screen: bool) -> String {
    format!(
        "name='pick'\nkind='rebalance'\nevery='week'\ntop=2\nrank_by='return(3)'\nhold_if=['close > 1']\nscreen={screen}"
    )
}

fn spec(screen: bool, listed: &[&str], leaving: &[&str]) -> TomlStrategySpec {
    let ids = |names: &[&str]| -> Vec<InstrumentId> { names.iter().map(|s| inst(s)).collect() };
    let spec: TomlStrategySpec = toml::from_str(&rule(screen)).unwrap();
    spec.with_symbols(&ids(&[listed, leaving].concat()))
        .with_leaving(&ids(leaving))
}

fn prices(count: i64) -> Vec<Bar> {
    let days = us_days(count);
    let opens = || days.iter().map(|b| b.open_ts_ns);
    let others = [("KO", 5), ("MSFT", 21), ("NVDA", 8)];
    let others = others
        .iter()
        .flat_map(|(s, seed)| walk(s, *seed, opens(), 13 * HOUR_NS / 2));
    days.iter().cloned().chain(others).collect()
}

fn session(bars: &[Bar], spec: &TomlStrategySpec) -> Session1 {
    let mut session = Session1::daily(bars);
    session.basket = true;
    session.once = true;
    session.wait = Some(Duration::from_secs(600));
    // Half of the account is one order here.
    let risk = RiskLimits {
        max_order_notional: dec!(1000000),
        max_position_weight_pct: dec!(100),
        max_daily_loss: dec!(1000000),
        ..limits()
    };
    session.risk = Some(Arc::new(move || Ok(risk)));
    if spec.is_screen() {
        let listed = spec.symbols.iter().filter(|id| !spec.leaving.contains(id));
        session.screen = Some((spec.clone(), listed.cloned().collect()));
    }
    session
}

/// One start on the evening of day `n`.
async fn evening(
    db: &Db,
    session: &Session1,
    spec: &TomlStrategySpec,
    n: usize,
) -> (Result<Ended>, String) {
    let days = us_days(40);
    let at = after(&days, n) + HOUR_NS;
    let (ended, said) = session
        .try_run(db, spec.clone().build().unwrap(), at, at + 2 * HOUR_NS)
        .await;
    (ended, said.join("\n"))
}

fn saved(db: &Db) -> Vec<SavedScreen> {
    let log = ScreenLog::open_existing(&db.0.join("screens.db")).unwrap();
    log.map_or_else(Vec::new, |log| log.screens().unwrap())
}

fn holdings(db: &Db) -> BTreeSet<String> {
    let account = db.open();
    let held = account
        .ledger()
        .positions
        .values()
        .filter(|p| !p.net_qty().is_zero());
    held.map(|p| p.instrument.symbol().to_string()).collect()
}

#[tokio::test(start_paused = true)]
async fn a_screen_trades_like_the_same_basket_and_saves_each_choice() {
    let bars = prices(30);
    let fills = async |screen: bool| {
        let db = Db::new(&format!("screen-same-{screen}"));
        let spec = spec(screen, &LIST, &[]);
        let session = session(&bars, &spec);
        let mut all = String::new();
        for n in 6..24 {
            let (ended, said) = evening(&db, &session, &spec, n).await;
            ended.unwrap();
            all.push_str(&said);
        }
        let fills: Vec<_> = (db.fills().iter())
            .map(|f| (f.instrument.clone(), f.side, f.fill_qty, f.fill_price))
            .collect();
        (fills, saved(&db), all)
    };
    let (plain, none, _) = fills(false).await;
    let (screened, screens, said) = fills(true).await;
    assert!(plain.len() > 6, "{plain:#?}");
    assert_eq!(screened, plain);
    assert!(none.is_empty());
    // One for each week, and not one for each day.
    assert!((4..=5).contains(&screens.len()), "{}", screens.len());
    let first = screens.last().unwrap();
    assert_eq!(
        (first.list.as_str(), first.list_kind),
        ("list.txt", ListKind::File)
    );
    assert_eq!(first.rows.len(), 4);
    assert_eq!(
        first.rows.iter().filter(|row| row.status.is_held()).count(),
        2
    );
    assert!(
        said.contains("pick chose 2 of 4 symbols from list.txt, after "),
        "{said}"
    );
    assert!(
        said.contains("  in: ") && said.contains(", place 1: passed the condition"),
        "{said}"
    );
    assert!(
        said.contains("  out: ") && said.contains("there is room for 2 only"),
        "{said}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_late_price_of_a_share_that_is_not_held_stops_nothing() {
    let bars = prices(30);
    // The close of NVDA comes a day late.
    let run = async |screen: bool, late: &str, first: usize| {
        let db = Db::new(&format!("screen-late-{screen}-{late}-{first}"));
        let spec = spec(screen, &LIST, &[]);
        let mut session = session(&bars, &spec);
        if first > 6 {
            evening(&db, &session, &spec, 6).await.0.unwrap();
            evening(&db, &session, &spec, 7).await.0.unwrap();
        }
        session.late_share = Some((inst(late), 20 * HOUR_NS));
        let (ended, said) = evening(&db, &session, &spec, first).await;
        (db, ended.map(|_| ()), said)
    };
    let (db, ended, said) = run(true, "NVDA", 6).await;
    ended.unwrap();
    assert!(
        said.contains("decided without ") && said.contains("NVDA"),
        "{said}"
    );
    let screens = saved(&db);
    assert_eq!(screens.len(), 1, "{said}");
    let row = screens[0]
        .rows
        .iter()
        .find(|row| row.symbol == inst("NVDA"))
        .unwrap();
    assert_eq!((row.status, row.close), (Status::NoAnswer, None));
    assert_eq!(row.why, "there was no price of that day yet");
    assert_eq!(db.open().open_orders().unwrap().len(), 2, "{said}");

    // Without `screen = true` nothing changes: a basket needs all of its shares.
    let (db, ended, said) = run(false, "NVDA", 6).await;
    assert!(ended.is_err(), "{said}");
    assert!(db.open().open_orders().unwrap().is_empty());

    // One that is held is needed too, or nobody knows what the account is worth.
    let (db, ..) = run(true, "NVDA", 6).await;
    drop(db);
    let probe = run(true, AAPL, 8).await.0;
    let held = holdings(&probe).into_iter().next().unwrap();
    let (_, ended, said) = run(true, &held, 8).await;
    assert!(ended.is_err(), "{held}: {said}");
}

#[tokio::test(start_paused = true)]
async fn a_share_that_left_the_list_is_sold_once_and_the_week_goes_on() {
    let bars = prices(30);
    let db = Db::new("screen-left");
    let all = spec(true, &LIST, &[]);
    for n in 6..8 {
        evening(&db, &session(&bars, &all), &all, n)
            .await
            .0
            .unwrap();
    }
    let gone = holdings(&db).into_iter().next().unwrap();
    let left: Vec<&str> = LIST
        .into_iter()
        .filter(|s| inst(s).symbol() != gone)
        .collect();
    let ids: Vec<InstrumentId> = left.iter().map(|s| inst(s)).collect();
    let days = db.0.join("run-days");
    let found = left_the_list(db.open().ledger(), &days, "pick", &ids);
    assert_eq!(found, [inst(&gone)]);
    // Shares of another strategy are none of its business.
    assert!(left_the_list(db.open().ledger(), &days, "other", &ids).is_empty());

    let before_leaving = holdings(&db);
    let kept: String = before_leaving.iter().find(|s| *s != &gone).unwrap().clone();
    let fills_before_leaving = db.fills().len();
    let screens_before_leaving = saved(&db).len();

    let leaving = spec(true, &left, &[&gone]);
    let (ended, said) = evening(&db, &session(&bars, &leaving), &leaving, 8).await;
    ended.unwrap();
    assert!(!said.contains("target weights again"), "{said}");
    assert!(
        said.contains(&format!("  out: {gone}: it is no longer in the list")),
        "{said}"
    );
    assert_eq!(saved(&db).len(), screens_before_leaving, "{said}");
    let (ended, said) = evening(&db, &session(&bars, &leaving), &leaving, 9).await;
    ended.unwrap();
    assert!(!said.contains("target weights again"), "{said}");
    assert!(!holdings(&db).contains(&gone), "{said}");
    assert!(holdings(&db).contains(&kept), "{said}");
    assert!(left_the_list(db.open().ledger(), &days, "pick", &ids).is_empty());
    // Only the removed share was traded mid-week; the other holding stayed untouched.
    let new_fills: Vec<_> = db.fills().into_iter().skip(fills_before_leaving).collect();
    assert!(!new_fills.is_empty());
    assert!(
        new_fills.iter().all(|f| f.instrument.symbol() == gone),
        "{new_fills:#?}"
    );
    let screens = saved(&db).len();

    // From now on it is not followed any more, and that is no new basket that would choose again.
    let without = spec(true, &left, &[]);
    let of_list: Vec<Bar> = bars
        .iter()
        .filter(|b| b.instrument != inst(&gone))
        .cloned()
        .collect();
    let (ended, said) = evening(&db, &session(&of_list, &without), &without, 10).await;
    ended.unwrap();
    assert!(!said.contains("target weights again"), "{said}");
    assert!(saved(&db).len() <= screens + 1);
}

#[test]
fn a_run_that_stays_on_is_refused() {
    ensure_once(&spec(false, &LIST, &[]), false).unwrap();
    ensure_once(&spec(true, &LIST, &[]), true).unwrap();
    let said = ensure_once(&spec(true, &LIST, &[]), false)
        .unwrap_err()
        .to_string();
    assert!(
        said.contains("`screen = true` needs `run --once`"),
        "{said}"
    );
    let figures = rule(false).replace("close > 1", "dividend_yield > 0");
    let figures: TomlStrategySpec = toml::from_str(&figures).unwrap();
    let said = ensure_once(&figures, false).unwrap_err().to_string();
    assert!(said.contains("the rules look at dividend_yield"), "{said}");
}
