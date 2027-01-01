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
    spec_of(&rule(screen), listed, leaving)
}

fn spec_of(text: &str, listed: &[&str], leaving: &[&str]) -> TomlStrategySpec {
    let ids = |names: &[&str]| -> Vec<InstrumentId> { names.iter().map(|s| inst(s)).collect() };
    let spec: TomlStrategySpec = toml::from_str(text).unwrap();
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
    let found = left_the_list(db.open().ledger(), &[], &days, "pick", &ids);
    assert_eq!(found, [inst(&gone)]);
    // Shares of another strategy are none of its business.
    assert!(left_the_list(db.open().ledger(), &[], &days, "other", &ids).is_empty());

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
    assert!(left_the_list(db.open().ledger(), &[], &days, "pick", &ids).is_empty());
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

/// Who trades on a day after the start of the evening before, as `symbol side`.
fn waiting(db: &Db) -> Vec<String> {
    let orders = db.open().open_orders().unwrap();
    let text = |o: stockwise_engine::OpenOrder| format!("{} {:?}", o.instrument.symbol(), o.side);
    let mut all: Vec<String> = orders.into_iter().map(text).collect();
    all.sort();
    all
}

/// Starts on the evenings `days` with the list `listed`, and with what left it as `run` finds it. Returns what was said.
async fn evenings(
    db: &Db,
    bars: &[Bar],
    (listed, body): (&[&str], &str),
    days: std::ops::Range<usize>,
) -> String {
    let mut all = String::new();
    for n in days {
        let ids: Vec<InstrumentId> = listed.iter().map(|s| inst(s)).collect();
        let account = db.open();
        let left = left_the_list(
            account.ledger(),
            &account.open_orders().unwrap(),
            &db.0.join("run-days"),
            "pick",
            &ids,
        );
        drop(account);
        let left: Vec<&str> = left.iter().map(InstrumentId::symbol).collect();
        let left: Vec<&str> = LIST
            .into_iter()
            .filter(|s| left.contains(&inst(s).symbol()))
            .collect();
        let spec = spec_of(body, listed, &left);
        let known: Vec<Bar> = (bars.iter())
            .filter(|b| spec.symbols.contains(&b.instrument))
            .cloned()
            .collect();
        let (ended, said) = evening(db, &session(&known, &spec), &spec, n).await;
        ended.unwrap_or_else(|e| panic!("day {n}: {e:#}\n{said}"));
        all.push_str(&said);
        all.push('\n');
    }
    all
}

/// The two that the first choice bought and the two that it did not, after the evenings of Tuesday and Wednesday.
async fn two_bought(tag: &str, bars: &[Bar]) -> (Db, Vec<&'static str>, Vec<&'static str>) {
    let db = Db::new(tag);
    evenings(&db, bars, (&LIST, &rule(true)), 6..8).await;
    let own = holdings(&db);
    assert_eq!((own.len(), saved(&db).len()), (2, 1));
    assert_eq!(waiting(&db), [""; 0]);
    let (bought, other) = LIST
        .into_iter()
        .partition(|s| own.contains(inst(s).symbol()));
    (db, bought, other)
}

#[tokio::test(start_paused = true)]
async fn a_changed_list_trades_nothing_but_what_left_it_until_the_next_choice() {
    let bars = prices(30);
    let text = rule(true);
    let name = |s: &str| inst(s).symbol().to_string();

    // One that is held leaves.
    let (db, bought, other) = two_bought("screen-leaves", &bars).await;
    let left = [other[0], other[1], bought[1]];
    let said = evenings(&db, &bars, (&left, &text), 8..9).await;
    assert!(
        said.contains(&format!(
            "out: {}: it is no longer in the list",
            name(bought[0])
        )),
        "{said}"
    );
    assert_eq!(waiting(&db), [format!("{} Sell", name(bought[0]))]);
    let said = evenings(&db, &bars, (&left, &text), 9..10).await;
    assert_eq!(waiting(&db), [""; 0], "{said}");
    assert_eq!(holdings(&db), BTreeSet::from([name(bought[1])]));
    assert_eq!((db.fills().len(), saved(&db).len()), (3, 1));
    // On Monday it chooses again, among the three.
    let said = evenings(&db, &bars, (&left, &text), 10..11).await;
    assert!(said.contains("pick chose 2 of 3 symbols"), "{said}");
    assert_eq!(saved(&db).len(), 2);

    // One is added.
    let db = Db::new("screen-added");
    evenings(&db, &bars, (&LIST[..3], &text), 6..8).await;
    let fills = db.fills().len();
    let said = evenings(&db, &bars, (&LIST, &text), 8..9).await;
    assert!(
        said.contains("new in the list: NVDA. It takes part in the next choice"),
        "{said}"
    );
    let said = evenings(&db, &bars, (&LIST, &text), 9..10).await;
    assert!(!said.contains("new in the list"), "{said}");
    assert_eq!((db.fills().len(), saved(&db).len()), (fills, 1));
    assert_eq!(waiting(&db), [""; 0]);
    let said = evenings(&db, &bars, (&LIST, &text), 10..11).await;
    assert!(said.contains("pick chose 2 of 4 symbols"), "{said}");

    // Both at once.
    let db = Db::new("screen-both");
    evenings(&db, &bars, (&LIST[..3], &text), 6..8).await;
    let own = holdings(&db);
    let gone = LIST.iter().find(|s| own.contains(&name(s))).unwrap();
    let list: Vec<&str> = LIST.into_iter().filter(|s| s != gone).collect();
    let said = evenings(&db, &bars, (&list, &text), 8..10).await;
    assert_eq!(db.fills().len(), 3, "{said}");
    assert_eq!((holdings(&db).len(), saved(&db).len()), (1, 1), "{said}");
    assert!(!said.contains("target weights again"), "{said}");
}

#[tokio::test(start_paused = true)]
async fn other_settings_start_anew_and_say_so_also_with_another_list() {
    let bars = prices(30);
    let (db, bought, other) = two_bought("screen-settings", &bars).await;
    let list = [bought[0], other[0], other[1]];
    let changed = rule(true).replace("return(3)", "return(4)");
    let said = evenings(&db, &bars, (&list, &changed), 8..9).await;
    assert!(
        said.contains(
            "the basket is brought to its target weights again, because its settings changed"
        ),
        "{said}"
    );
    assert_eq!(saved(&db).len(), 2);

    // So does a basket that ran without `screen = true` before.
    let db = Db::new("screen-becomes");
    evenings(&db, &bars, (&LIST, &rule(false)), 6..8).await;
    let said = evenings(&db, &bars, (&LIST, &rule(true)), 8..9).await;
    assert!(said.contains("because its settings changed"), "{said}");
}

#[tokio::test(start_paused = true)]
async fn a_list_can_change_between_two_starts_of_an_evening() {
    let bars = prices(30);
    let text = rule(true);
    // The first choice places two orders, and then a symbol is added and the program started again.
    let db = Db::new("screen-twice");
    evenings(&db, &bars, (&LIST[..3], &text), 6..7).await;
    let orders = waiting(&db);
    assert_eq!(orders.len(), 2);
    let said = evenings(&db, &bars, (&LIST, &text), 6..7).await;
    assert!(said.contains("nothing to decide"), "{said}");
    assert!(!said.contains("interrupted"), "{said}");
    assert_eq!(waiting(&db), orders);
    let said = evenings(&db, &bars, (&LIST, &text), 7..10).await;
    assert!(!said.contains("target weights again"), "{said}");
    assert_eq!((db.fills().len(), saved(&db).len()), (2, 1), "{said}");

    // One leaves while its purchase still waits. It is bought at the open and sold at the next one.
    let db = Db::new("screen-waits");
    evenings(&db, &bars, (&LIST, &text), 6..7).await;
    let first = waiting(&db)[0].clone();
    let gone = first.split(' ').next().unwrap();
    let list: Vec<&str> = LIST
        .into_iter()
        .filter(|s| inst(s).symbol() != gone)
        .collect();
    let said = evenings(&db, &bars, (&list, &text), 7..8).await;
    assert_eq!(waiting(&db), [format!("{gone} Sell")], "{said}");
    evenings(&db, &bars, (&list, &text), 8..10).await;
    assert_eq!((db.fills().len(), holdings(&db).len()), (3, 1));
    assert_eq!(saved(&db).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn the_day_after_a_late_price_is_a_day_like_any_other() {
    let bars = prices(30);
    // Day 6 is the first choice, 8 is in the middle of a week, and 10 is a Monday.
    for late_day in [6, 8, 10] {
        let db = Db::new(&format!("screen-after-late-{late_day}"));
        let spec = spec(true, &LIST, &[]);
        let good = session(&bars, &spec);
        for n in 6..late_day {
            evening(&db, &good, &spec, n).await.0.unwrap();
        }
        let own = holdings(&db);
        let late = LIST
            .into_iter()
            .rfind(|s| !own.contains(inst(s).symbol()))
            .unwrap();
        let mut session = session(&bars, &spec);
        session.late_share = Some((inst(late), 20 * HOUR_NS));
        let (ended, said) = evening(&db, &session, &spec, late_day).await;
        ended.unwrap();
        assert!(said.contains("decided without "), "{late_day}: {said}");
        let screens = saved(&db).len();

        let (ended, said) = evening(&db, &good, &spec, late_day + 1).await;
        ended.unwrap();
        for wrong in [
            "missed",
            "target weights again",
            "was to be rebalanced",
            "interrupted",
        ] {
            assert!(!said.contains(wrong), "{late_day}: {said}");
        }
        assert_eq!(saved(&db).len(), screens, "{late_day}: {said}");
        // A change sells first, and buys with that money on the day after.
        let orders = waiting(&db);
        assert!(
            orders
                .iter()
                .all(|order| late_day == 10 && order.ends_with("Buy")),
            "{late_day}: {said}"
        );
        let days = db.0.join("run-days");
        let file = std::fs::read_dir(days).unwrap().flatten();
        let file = file.map(|f| f.path()).find(|p| p.ends_with("pick.json"));
        let noted = std::fs::read_to_string(file.unwrap()).unwrap();
        assert!(
            !noted.contains(r#""missed": ["#) || !noted.contains("2026-"),
            "{noted}"
        );
        // The one after that is decided on too.
        let (ended, said) = evening(&db, &good, &spec, late_day + 2).await;
        ended.unwrap();
        assert!(!said.contains("nothing to decide"), "{late_day}: {said}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_share_that_is_sold_for_unknown_dividends_is_said_to_be_not_known() {
    use stockwise_engine::{Figures, ShareFigures};
    let bars = prices(30);
    let db = Db::new("screen-dividends");
    let text = rule(true).replace("close > 1", "dividend_yield >= 0");
    let with = |unknown: Option<&str>| {
        let mut figures = Figures::default();
        for symbol in LIST {
            let known = if unknown == Some(symbol) {
                ShareFigures::without_dividends()
            } else {
                ShareFigures::with_dividends(0, &[])
            };
            figures.insert(inst(symbol).canonical(), known);
        }
        spec_of(&text, &LIST, &[]).with_figures(figures)
    };
    for n in 6..10 {
        let spec = with(None);
        let (ended, said) = evening(&db, &session(&bars, &spec), &spec, n).await;
        ended.unwrap();
        assert!(!said.contains("target weights again"), "{said}");
    }
    let own = holdings(&db);
    let gone = LIST.into_iter().find(|s| own.contains(inst(s).symbol()));
    let gone = gone.unwrap();
    // Monday, with a choice.
    let spec = with(Some(gone));
    let (ended, said) = evening(&db, &session(&bars, &spec), &spec, 10).await;
    ended.unwrap();
    let name = inst(gone).symbol().to_string();
    let line = format!("  out: {name}: not known: `dividend_yield`");
    assert!(said.contains(&line), "{said}");
    assert!(!said.contains("does not hold"), "{said}");
    let screens = saved(&db);
    let row = screens[0].rows.iter().find(|row| row.symbol == inst(gone));
    let row = row.unwrap();
    assert_eq!(row.status, Status::NoAnswer);
    assert!(
        row.why.starts_with("not known: `dividend_yield`"),
        "{}",
        row.why
    );
}
