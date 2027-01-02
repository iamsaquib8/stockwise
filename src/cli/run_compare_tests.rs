use super::*;
use crate::cli::run_log::{Asked, Line, Seen, Settings};
use async_trait::async_trait;
use rust_decimal_macros::dec;
use stockwise_types::{Price, Tick};
use stockwise_vault::SegmentKind;
use stockwise_venues::VenueError;

const DAY: i64 = 86_400 * 1_000_000_000;
/// Monday 2 March 2026.
const MONDAY: i64 = 20_514 * DAY;

fn settings(name: &str, started_ns: i64, size: Option<&str>) -> Settings {
    let ids = runtime::parse_ids(&["AAPL".into()]).unwrap();
    let mut spec = resolve_strategy_spec(name, Qty::new(DEFAULT_ORDER_QTY)).unwrap();
    if let Some(size) = size {
        spec = spec.with_size(size).unwrap();
    }
    let risk = WorkspaceConfig::default().risk;
    let spec = spec.with_symbols(&ids);
    Settings::of(started_ns, name, None, size, &spec, "1d", risk)
}

fn past(settings: Settings, more: Vec<Line>) -> Past {
    Past::of([Line::Start(Box::new(settings))].into_iter().chain(more)).unwrap()
}

fn fill(id: &str, side: Side, qty: i64, price: Decimal, ts_ns: i64) -> Fill {
    Fill {
        client_order_id: id.into(),
        venue_order_id: format!("paper-{id}"),
        instrument: "AAPL".parse().unwrap(),
        side,
        fill_price: Price::try_new(price).unwrap(),
        fill_qty: Qty::new(qty.into()),
        fee: Money::new(dec!(1), Currency::USD),
        ts_ns,
    }
}

fn account(fills: &[Fill]) -> Account {
    let mut ledger = PortfolioLedger::new();
    let cash = Money::new(dec!(100000), Currency::USD);
    ledger.deposit(cash).unwrap();
    for fill in fills {
        ledger
            .apply_fill(fill, Currency::USD, Decimal::ONE)
            .unwrap();
    }
    Account {
        ledger,
        made: fills.to_vec(),
        waiting: BTreeSet::new(),
        starting_cash: Default::default(),
        paper_dividends: Vec::new(),
    }
}

fn args(strategy: &str) -> Args {
    Args {
        strategy: strategy.into(),
        ..Args::default()
    }
}

/// Daily bars from `MONDAY` on, weekends included.
fn bars(closes: impl IntoIterator<Item = i64>) -> Vec<Bar> {
    let bar = |(n, close): (i64, i64)| {
        let price = Price::try_new(close.into()).unwrap();
        Bar {
            instrument: "AAPL".parse().unwrap(),
            open_ts_ns: MONDAY + n * DAY,
            close_ts_ns: MONDAY + (n + 1) * DAY - 1,
            open: price,
            high: price,
            low: price,
            close: price,
            volume: dec!(1000000),
        }
    };
    (0..).zip(closes).map(bar).collect()
}

fn prices(bars: Vec<Bar>) -> Loaded {
    let aapl = Prices {
        id: "AAPL".parse().unwrap(),
        bars,
        dividends: Vec::new(),
        complete: true,
    };
    Loaded {
        prices: vec![aapl],
        ..Loaded::default()
    }
}

fn saving<'a>(feed: &'a dyn MarketFeed, vault: &'a Vault) -> PriceSource<'a> {
    PriceSource {
        feed,
        vault,
        saves: true,
    }
}

fn seen(bar: &Bar, orders: Vec<Asked>) -> Line {
    Line::Bar(Seen {
        symbol: bar.instrument.to_string(),
        open_ns: bar.open_ts_ns,
        close_ns: bar.close_ts_ns,
        traded: true,
        orders,
    })
}

#[test]
fn a_run_without_saved_settings_cannot_be_compared() {
    let error =
        |all, args: &Args, account: &Account| choose(all, args, account).unwrap_err().to_string();
    let none = error(Vec::new(), &args("sma-cross"), &Account::default());
    assert!(none.contains("has not traded `sma-cross` yet"), "{none}");

    let old = account(&[
        fill("run-7-sma-cross-1", Side::Buy, 1, dec!(100), 8),
        fill("run-7-sma-cross-stop-2", Side::Sell, 1, dec!(100), 9),
        fill("run-7-sma-cross-wide-1", Side::Buy, 1, dec!(100), 9),
        fill("cli-9", Side::Buy, 1, dec!(100), 9),
    ]);
    let why = error(Vec::new(), &args("sma-cross"), &old);
    assert!(why.contains("made 2 trade(s)"), "{why}");
    assert!(why.contains("settings were not saved"), "{why}");
    // Beside newer ones they are only left out.
    let new = past(settings("sma-cross", 50, None), Vec::new());
    let chosen = choose(vec![new.clone()], &args("sma_cross"), &old).unwrap();
    assert!(
        chosen.notes[0].starts_with("2 trade(s)"),
        "{:?}",
        chosen.notes
    );

    let other = error(vec![new], &args("breakout"), &old);
    assert!(other.ends_with("It has traded `sma-cross`"), "{other}");
}

#[test]
fn the_last_settings_count_and_options_pick_others() {
    let all = vec![
        past(settings("sma-cross", MONDAY, None), Vec::new()),
        past(settings("sma-cross", MONDAY + DAY, Some("25%")), Vec::new()),
        past(settings("sma-cross", MONDAY + 2 * DAY, None), Vec::new()),
    ];
    let pick = |args: &Args| choose(all.clone(), args, &Account::default());
    let started = |chosen: &Chosen| -> Vec<i64> {
        let starts = chosen.starts.iter();
        starts
            .map(|p| (p.settings.started_ns - MONDAY) / DAY)
            .collect()
    };
    let last = pick(&args("sma-cross")).unwrap();
    assert_eq!(started(&last), [0, 2]);
    let note = &last.notes[0];
    assert!(note.contains("--symbols AAPL --size 25%"), "{note}");
    let sized = Args {
        size: Some("25%".into()),
        ..args("sma-cross")
    };
    assert_eq!(started(&pick(&sized).unwrap()), [1]);
    let later = Args {
        from: Some("2026-03-04".into()),
        ..args("sma-cross")
    };
    assert_eq!(started(&pick(&later).unwrap()), [2]);
    let elsewhere = Args {
        symbols: Some(vec!["MSFT".into()]),
        ..args("sma-cross")
    };
    let why = pick(&elsewhere).unwrap_err().to_string();
    assert!(why.contains("not traded `sma-cross` like that"), "{why}");
}

#[test]
fn a_new_paper_account_leaves_out_the_runs_of_the_old_one() {
    let filled = Line::Filled {
        id: "run-1-sma-cross-1".into(),
    };
    let old = past(settings("sma-cross", 1, None), vec![filled]);
    let why = choose(vec![old.clone()], &args("sma-cross"), &Account::default());
    let why = why.unwrap_err().to_string();
    assert!(why.contains("removed or replaced"), "{why}");
    let new = past(settings("sma-cross", 5, None), Vec::new());
    let chosen = choose(vec![old, new], &args("sma-cross"), &Account::default()).unwrap();
    assert_eq!(chosen.starts.len(), 1);
    assert!(chosen.notes[0].starts_with("1 earlier start(s)"));
}

#[test]
fn a_start_without_trades_is_known_by_the_last_fill_of_its_account() {
    let by_hand = |id: &str| account(&[fill(id, Side::Buy, 1, dec!(100), 1)]);
    let start = |at_ns, account: &Account| {
        let settings = settings("sma-cross", at_ns, None).in_account(&account.ledger);
        past(settings, Vec::new())
    };
    let (removed, now) = (by_hand("cli-1"), by_hand("cli-9"));
    let all = vec![start(5, &removed), start(7, &account(&[])), start(9, &now)];
    let chosen = choose(all.clone(), &args("sma-cross"), &now).unwrap();
    let started: Vec<_> = chosen
        .starts
        .iter()
        .map(|p| p.settings.started_ns)
        .collect();
    assert_eq!(started, [7, 9]);
    assert!(chosen.notes[0].starts_with("1 earlier start(s)"));
    let why = choose(all[..1].to_vec(), &args("sma-cross"), &now).unwrap_err();
    assert!(why.to_string().contains("removed or replaced"), "{why}");

    // A file from before that note is still read.
    let mut old = serde_json::to_value(&all[0].settings).unwrap();
    old.as_object_mut().unwrap().remove("last_fill");
    let old: Settings = serde_json::from_value(old).unwrap();
    assert_eq!(old.last_fill, None);
}

/// Falls, then rises from day 40 on, so that `sma-cross` buys once.
fn turn() -> Vec<Bar> {
    bars((0..60).map(|n| if n < 40 { 200 - n } else { 160 + 4 * (n - 40) }))
}

#[test]
fn an_order_by_hand_is_named_and_a_foreign_holding_is_not_the_runs_result() {
    let days = turn();
    let start = days[35].close_ts_ns + 1;
    let sold = Asked {
        id: "run-1-sma-cross-1".into(),
        symbol: "AUTO:AAPL".into(),
        side: Side::Sell,
        reason: None,
    };
    let mut lines: Vec<Line> = days[36..].iter().map(|b| seen(b, Vec::new())).collect();
    lines[2] = seen(&days[38], vec![sold]);
    lines.push(Line::Stop {
        at_ns: days[59].close_ts_ns + 1,
    });
    let chosen = Chosen {
        pauses: Vec::new(),
        starts: vec![past(settings("sma-cross", start, None), lines)],
        notes: Vec::new(),
    };
    let account = account(&[
        fill("cli-1", Side::Buy, 5, dec!(170), days[30].open_ts_ns),
        fill(
            "run-1-sma-cross-1",
            Side::Sell,
            5,
            dec!(161),
            days[39].open_ts_ns,
        ),
        fill("cli-2", Side::Buy, 2, dec!(200), days[50].open_ts_ns),
    ]);
    let out = compare(&chosen, &account, prices(days), Currency::USD).unwrap();
    let m = &out.markets[0];
    // Cash of 100000 - 851 and shares that cost 850.
    assert_eq!(m.initial_cash.trunc(), dec!(99999));
    assert_eq!((m.run.trades, m.run.return_pct), (1, 0.0));
    let why = m.only_run[0].reason.as_deref();
    assert_eq!(why, Some("the backtest held none to sell"));
    // It was on, and nothing says why it gave no order.
    assert_eq!(m.only_backtest.len(), 1);
    assert_eq!(m.only_backtest[0].reason, None);
    let notes = out.notes.join("\n");
    assert!(notes.contains("already held 5 AAPL"), "{notes}");
    assert!(
        notes.contains("sold 5 AAPL that it had not bought"),
        "{notes}"
    );
    assert!(notes.contains("1 other trade(s)"), "{notes}");
    let text = human(&out);
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(flat.contains("the reason is not known"), "{text}");
    // The backtest knows why it bought, and an old file does not say why `run` sold.
    assert!(flat.contains("(sma(10) crosses above sma(30))"), "{text}");
    assert_eq!(m.only_run[0].signal_reason, None);
}

#[test]
fn few_trades_prove_nothing_and_every_format_says_so() {
    let days = turn();
    let start = days[35].close_ts_ns + 1;
    let stop = Line::Stop {
        at_ns: days[38].close_ts_ns + 1,
    };
    let lines = vec![
        seen(&days[36], Vec::new()),
        seen(&days[37], Vec::new()),
        seen(&days[38], Vec::new()),
        stop,
    ];
    let first = past(settings("sma-cross", start, None), lines);
    let late = days[58].close_ts_ns + 1;
    let lines = vec![
        seen(&days[59], Vec::new()),
        Line::Stop {
            at_ns: days[59].close_ts_ns + 1,
        },
    ];
    let second = past(settings("sma-cross", late, None), lines);
    let chosen = Chosen {
        pauses: Vec::new(),
        starts: vec![first, second],
        notes: Vec::new(),
    };
    let out = compare(&chosen, &account(&[]), prices(days), Currency::USD).unwrap();
    let few = "Too few trades to conclude anything: `run` made 0 and the backtest 1.";
    let text = human(&out);
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(flat.contains(few), "{text}");
    assert!(flat.contains("on for 4 of 24 bars"), "{text}");
    assert!(flat.contains("`run` was not on at the close"), "{text}");
    assert!(flat.contains("AAPL bought at -"), "{text}");
    assert!(flat.contains("Return 0.00%"), "{text}");
    assert!(text.lines().all(|l| l.chars().count() <= 80), "{text}");
    let json = serde_json::to_value(&out).unwrap();
    assert!(
        json["markets"][0]["too_few_trades"]
            .as_str()
            .unwrap()
            .starts_with(few)
    );
    let reason = &json["markets"][0]["only_backtest"][0]["reason"];
    assert_eq!(reason, "`run` was not on at the close");
    let table = csv(&out);
    assert!(table.starts_with(CSV_HEADER));
    assert!(table.contains("backtest,AUTO:AAPL,Buy,2026-"), "{table}");
}

#[test]
fn only_a_run_that_noted_its_end_is_said_to_have_been_off() {
    let days = turn();
    let later = |n: usize, more| {
        let start = settings("sma-cross", days[n].close_ts_ns + 1, None);
        past(start, more)
    };
    let last = || later(58, vec![seen(&days[59], Vec::new())]);
    let why = |starts: Vec<Past>| {
        let chosen = Chosen {
            pauses: Vec::new(),
            starts,
            notes: Vec::new(),
        };
        let out = compare(&chosen, &account(&[]), prices(days.clone()), Currency::USD);
        let trade = out.unwrap().markets[0].only_backtest[0].clone();
        (trade.reason.unwrap(), trade.decision.close_ns)
    };
    let stop = Line::Stop {
        at_ns: days[36].close_ts_ns,
    };
    let (off, close_ns) = why(vec![later(35, vec![stop]), last()]);
    assert_eq!(off, "`run` was not on at the close");
    // Without that line it may have gone on, with a full disk.
    let unsure = "`run` was not on at the close, or could not save that it was";
    assert_eq!(why(vec![later(35, Vec::new()), last()]).0, unsure);
    let on = |at_ns| vec![Line::On { at_ns }];
    let just_before = later(35, on(close_ns - 1));
    assert_eq!(why(vec![just_before, last()]).0, unsure);
    // What another start is known to have done counts more.
    let no_price = why(vec![
        later(35, Vec::new()),
        later(36, on(close_ns + 1)),
        last(),
    ])
    .0;
    assert!(no_price.contains("got no price of that bar"), "{no_price}");
}

/// A venue that cannot be reached.
struct Down;

#[async_trait]
impl MarketFeed for Down {
    fn id(&self) -> &str {
        "down"
    }

    async fn fetch_quote(&self, _: &InstrumentId) -> Result<Tick, VenueError> {
        Err(VenueError::Disconnected("test".into()))
    }

    async fn fetch_bars(
        &self,
        _: &InstrumentId,
        _: &str,
        _: usize,
    ) -> Result<Vec<Bar>, VenueError> {
        Err(VenueError::Disconnected("test".into()))
    }

    async fn fetch_bars_between(
        &self,
        _: &InstrumentId,
        _: &str,
        _: i64,
        _: i64,
    ) -> Result<Vec<Bar>, VenueError> {
        Err(VenueError::Disconnected("test".into()))
    }
}

#[tokio::test]
async fn saved_prices_are_enough_without_internet_and_the_account_is_not_changed() {
    let dir = std::env::temp_dir().join(format!("sw-compare-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = dir.join("paper.db");
    let mut paper = PaperBackplane::open(&db).unwrap();
    paper
        .ensure_currency_cash(Money::new(dec!(100000), Currency::USD))
        .unwrap();
    drop(paper);
    let before = std::fs::read(&db).unwrap();
    let days = turn();
    let vault = Vault::open(&dir.join("vault")).unwrap();
    vault
        .write_bars(&days[0].instrument, SegmentKind::Bars1d, &days)
        .unwrap();
    let start = days[35].close_ts_ns + 1;
    let lines = vec![Line::Stop {
        at_ns: days[55].close_ts_ns + 1,
    }];
    let chosen = Chosen {
        pauses: Vec::new(),
        starts: vec![past(settings("sma-cross", start, None), lines)],
        notes: Vec::new(),
    };
    let loaded = load(saving(&Down, &vault), &chosen, &history::Terminal)
        .await
        .unwrap();
    let out = compare(&chosen, &Account::read(&db).unwrap(), loaded, Currency::USD).unwrap();
    let notes = out.notes.join("\n");
    assert!(
        notes.contains("not known whether AAPL was split"),
        "{notes}"
    );
    // Nothing after the end of `run` counts.
    assert_eq!((out.bars, out.bars_traded), (20, 0));
    assert_eq!(out.markets[0].backtest.trades, 1);
    assert_eq!(std::fs::read(&db).unwrap(), before);
    drop(vault);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A symbol in the history was right when `run` traded it, so no other names are looked for.
#[tokio::test]
async fn a_symbol_that_is_gone_is_no_wrong_name() {
    let dir = std::env::temp_dir().join(format!("sw-compare-gone-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let vault = Vault::open(&dir).unwrap();
    let rules = |symbol: &str| {
        format!(
            "name = \"follow\"\nkind = \"rules\"\norder_qty = \"1\"\n\
             entry = [\"close of {symbol} > 10\"]\nexit = [\"close of {symbol} < 5\"]\n"
        )
    };
    // The built-in names know HDFC, so `run` would name others at once.
    for (traded, file) in [("HDFC", None), ("AAPL", Some(rules("HDFC")))] {
        let mut kept = settings("sma-cross", MONDAY, None);
        if let Some(text) = &file {
            let spec: TomlStrategySpec = toml::from_str(text).unwrap();
            kept = Settings {
                name: spec.name.clone(),
                params: spec.params_label(),
                file,
                ..kept
            };
        }
        kept.symbols = vec![traded.into()];
        let chosen = Chosen {
            pauses: Vec::new(),
            starts: vec![past(kept, Vec::new())],
            notes: Vec::new(),
        };
        let feed = crate::cli::references::tests::Nothing;
        let text = format!(
            "{:#}",
            load(saving(&feed, &vault), &chosen, &history::Terminal)
                .await
                .unwrap_err()
        );
        assert!(text.contains("HDFC") && text.contains("404"), "{text}");
        assert!(!text.contains("did you mean"), "{text}");
    }
    drop(vault);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_run_with_other_charges_than_the_settings_have_now_says_so() {
    use stockwise_engine::PriceList::{Usual, Zerodha};
    let chosen = |charges| {
        let settings = settings("sma-cross", MONDAY, None).paying(charges);
        choose(
            vec![past(settings, Vec::new())],
            &args("sma-cross"),
            &Account::default(),
        )
        .unwrap()
    };
    for (then, now, told) in [
        (Usual, Usual, false),
        (Zerodha, Zerodha, false),
        (Zerodha, Usual, true),
        (Usual, Zerodha, true),
    ] {
        let note = charges_note(&chosen(then), now);
        assert_eq!(note.is_some(), told, "{then:?} {now:?}");
        assert!(note.is_none_or(|n| n.contains("`charges`")));
    }
}

/// Whether the volume limited an order is asked of the start that sent it, also after a split gave it a later time.
#[test]
fn an_order_belongs_to_the_start_before_it() {
    let mut old = settings("sma-cross", MONDAY, None);
    old.by_volume = false;
    let new = settings("sma-cross", MONDAY + 5 * DAY, None);
    let starts = [past(old, Vec::new()), past(new, Vec::new())];
    let limited = |time: i64| {
        let start = started_by(&starts, &format!("run-{time}-sma-cross-3"));
        start.map(|p| p.settings.by_volume)
    };
    assert_eq!(limited(MONDAY), Some(false));
    assert_eq!(limited(MONDAY + 2 * DAY), Some(false));
    assert_eq!(limited(MONDAY + 5 * DAY), Some(true));
    assert_eq!(limited(MONDAY + 7 * DAY), Some(true));
    assert_eq!(limited(MONDAY - 1), None);
    assert!(started_by(&starts, "tui-5-1").is_none());
}

/// The paper account can give two orders of one evening the same number, and a basket fills both at one open.
#[test]
fn orders_with_the_same_paper_number_keep_their_own_quantity() {
    let mut fills = [
        fill("a", Side::Buy, 12, dec!(1900), 7),
        fill("b", Side::Buy, 145, dec!(17), 7),
    ];
    for fill in &mut fills {
        fill.venue_order_id = "paper-17".into();
    }
    let account = account(&fills).in_new_shares(&[]).unwrap();
    let kept = account.ledger.fills.iter();
    let kept: Vec<_> = kept
        .map(|f| (f.fill_qty.as_decimal(), f.fill_price))
        .collect();
    assert_eq!(kept[0], (dec!(12), fills[0].fill_price));
    assert_eq!(kept[1], (dec!(145), fills[1].fill_price));
}

/// Results of several accounts are never joined, and the user is not left with a guess.
#[tokio::test]
async fn a_strategy_in_several_accounts_needs_the_name_of_one() {
    use crate::cli::account::Account;
    let folder = std::env::temp_dir().join(format!("stockwise-compare-in-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    let account = |name: Option<&str>| Account {
        name: name.map(str::to_string),
        path: folder.join(name.unwrap_or("usual")).join("paper.db"),
    };
    let (usual, trend, value) = (
        account(None),
        account(Some("trend")),
        account(Some("value")),
    );
    let ran = |account: &Account, name: &str| {
        let spec = resolve_strategy_spec(name, Qty::new(dec!(1))).unwrap();
        let risk = WorkspaceConfig::default().risk;
        let settings = run_log::Settings::of(1, name, None, None, &spec, "1d", risk);
        run_log::RunLog::start(&run_log::dir_beside(&account.path), settings).unwrap();
    };
    let accounts = [usual.clone(), trend.clone(), value.clone()];
    let ask = |name: &str| ensure_one_account(&args(name), &accounts).map_err(|e| e.to_string());
    assert_eq!(ask("sma-cross"), Ok(()), "it says itself that nothing ran");
    ran(&usual, "sma-cross");
    ran(&trend, "rsi-reversion");
    assert_eq!(ask("sma-cross"), Ok(()));
    let why = ask("rsi-reversion").unwrap_err();
    assert!(
        why.contains("not run in the usual account") && why.contains("--account trend"),
        "{why}"
    );
    ran(&value, "sma-cross");
    let why = ask("sma-cross").unwrap_err();
    assert!(
        why.contains("several paper accounts: usual, value"),
        "{why}"
    );
    std::fs::remove_dir_all(&folder).unwrap();
}

/// Gives its bars by their time, and says what was asked.
struct Shelf {
    bars: Vec<Bar>,
    dividends: Vec<Dividend>,
    asked: std::sync::Mutex<usize>,
}

#[async_trait]
impl MarketFeed for Shelf {
    fn id(&self) -> &str {
        "shelf"
    }
    fn has_dividends(&self, _: &InstrumentId) -> bool {
        true
    }
    async fn fetch_quote(&self, id: &InstrumentId) -> Result<Tick, VenueError> {
        Err(VenueError::NotFound(id.to_string()))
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
        _: &InstrumentId,
        _: &str,
        from: i64,
        to: i64,
    ) -> Result<stockwise_venues::History, VenueError> {
        *self.asked.lock().unwrap() += 1;
        let (bars, dividends) = (self.bars.iter(), self.dividends.iter());
        let asked = from..=to;
        Ok(stockwise_venues::History {
            bars: bars
                .filter(|b| asked.contains(&b.open_ts_ns))
                .cloned()
                .collect(),
            dividends: dividends
                .filter(|d| asked.contains(&d.ex_ns))
                .cloned()
                .collect(),
            ..Default::default()
        })
    }
}

/// Every file below `dir` with what is in it. SQLite keeps notes of its own beside a database.
pub(crate) fn contents(dir: &Path) -> BTreeMap<std::path::PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.to_string_lossy().to_string();
        if path.is_dir() {
            out.extend(contents(&path));
        } else if !name.ends_with("-wal") && !name.ends_with("-shm") {
            out.insert(path.clone(), std::fs::read(&path).unwrap());
        }
    }
    out
}

/// A page looks at the same comparison as `compare` prints, also when the newest prices are not saved, and saves
/// nothing.
#[tokio::test]
async fn a_look_has_the_numbers_of_compare_and_saves_nothing() {
    for saved in [0, 30, 50, 60] {
        let dir = std::env::temp_dir().join(format!("sw-look-{saved}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let days = turn();
        let (db, vault) = (dir.join("paper.db"), dir.join("vault"));
        let start = days[35].close_ts_ns + 1;
        let order = "run-9-sma-cross-1";
        let mut paper = PaperBackplane::open(&db).unwrap();
        paper
            .ensure_currency_cash(Money::new(dec!(100000), Currency::USD))
            .unwrap();
        drop(paper);
        let asked = vec![Asked {
            id: order.into(),
            symbol: "AAPL".into(),
            side: Side::Buy,
            reason: None,
        }];
        let lines = [
            Line::Start(Box::new(settings("sma-cross", start, None))),
            seen(&days[40], asked),
            Line::Stop {
                at_ns: days[55].close_ts_ns + 1,
            },
        ];
        let text: String = lines
            .iter()
            .map(|l| serde_json::to_string(l).unwrap() + "\n")
            .collect();
        let history = run_log::dir_beside(&db);
        std::fs::create_dir_all(&history).unwrap();
        std::fs::write(history.join("1.jsonl"), text).unwrap();
        let store = Vault::open(&vault).unwrap();
        let id = &days[0].instrument;
        if saved > 0 {
            let own = &days[..saved.min(days.len())];
            let last = own.last().unwrap().open_ts_ns;
            store.write_bars(id, SegmentKind::Bars1d, own).unwrap();
            store
                .add_coverage(id, SegmentKind::Bars1d, own[0].open_ts_ns, last)
                .unwrap();
        }
        let feed = Shelf {
            dividends: vec![Dividend {
                instrument: id.clone(),
                ex_ns: days[50].open_ts_ns,
                amount: dec!(0.5),
            }],
            bars: days,
            asked: std::sync::Mutex::new(0),
        };
        drop(store);
        let cfg = WorkspaceConfig::default();
        let before = contents(&dir);
        let (looked, notes) = look(&cfg, "sma-cross", &db, &vault, &feed).await.unwrap();
        assert_eq!(contents(&dir), before, "{saved}");
        assert!(notes.is_empty(), "{notes:?}");
        assert!(*feed.asked.lock().unwrap() > 1);

        let store = Vault::open(&vault).unwrap();
        let args = args("sma-cross");
        let typed = comparison_in(&cfg, &args, &db, saving(&feed, &store), &history::Terminal)
            .await
            .unwrap();
        let [looked, typed] = [looked, typed].map(|c| serde_json::to_value(c).unwrap());
        assert_eq!(looked, typed, "{saved}");
        assert_eq!(typed["bars"], 20);
        assert_eq!(typed["markets"][0]["backtest"]["trades"], 1);
        assert_eq!(
            contents(&dir) != before,
            saved < 60,
            "`compare` saves what it loads"
        );
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// After a split the saved prices are in old shares. `compare` loads them all again, and a page does not guess.
#[tokio::test]
async fn a_look_refuses_saved_prices_that_no_longer_fit() {
    let dir = std::env::temp_dir().join(format!("sw-look-split-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let days = turn();
    let store = Vault::open(&dir).unwrap();
    let id = &days[0].instrument;
    let daily = SegmentKind::Bars1d;
    store.write_bars(id, daily, &days[..50]).unwrap();
    store
        .add_coverage(id, daily, days[0].open_ts_ns, days[49].open_ts_ns)
        .unwrap();
    let half = |price: Price| Price::try_new(price.as_decimal() / dec!(2)).unwrap();
    let feed = Shelf {
        bars: days
            .iter()
            .map(|b| Bar {
                open: half(b.open),
                high: half(b.high),
                low: half(b.low),
                close: half(b.close),
                ..b.clone()
            })
            .collect(),
        dividends: Vec::new(),
        asked: std::sync::Mutex::new(0),
    };
    let to = days[59].close_ts_ns;
    let see = async |feed: &dyn MarketFeed| {
        look::look(feed, &store, id, TimeFrame::D1, to, &history::Terminal).await
    };
    let why = see(&feed).await.unwrap_err().to_string();
    assert!(why.contains("no longer those of the price source"), "{why}");
    // Without an answer the saved ones are what there is.
    let saved = see(&Down).await.unwrap();
    assert_eq!(saved.bars.len(), 50);
    drop(store);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The source has minutes for four weeks only. Without them the numbers would be others than those of `compare`.
#[tokio::test]
async fn a_look_does_not_go_on_without_old_minutes() {
    let dir = std::env::temp_dir().join(format!("sw-look-minutes-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = Vault::open(&dir).unwrap();
    let feed = Shelf {
        bars: Vec::new(),
        dividends: Vec::new(),
        asked: std::sync::Mutex::new(0),
    };
    let (id, to) = ("AAPL".parse().unwrap(), MONDAY + DAY);
    let hours = TimeFrame::parse("1h").unwrap();
    let seen = look::look(&feed, &store, &id, hours, to, &history::Terminal).await;
    let why = seen.unwrap_err().to_string();
    assert!(
        why.contains("more than four weeks ago are not saved"),
        "{why}"
    );
    assert_eq!(*feed.asked.lock().unwrap(), 0);
    drop(store);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn compare_applies_loaded_company_figures_to_strategy_rules() {
    use chrono::NaiveDate;
    use std::sync::Arc;
    use stockwise_engine::{Figures, Item, Origin, ShareFigures};

    let rule_text = r#"
name = "roce_check"
kind = "rules"
order_qty = "1"
entry = ["roce > 0.20"]
exit = ["roce < 0.10"]
"#;

    let day_bars = bars([100, 101, 102, 103, 104]);
    let spec: TomlStrategySpec = toml::from_str(rule_text).unwrap();
    let risk = WorkspaceConfig::default().risk;
    let id: InstrumentId = "AAPL".parse().unwrap();
    let spec = spec.with_symbols(std::slice::from_ref(&id));
    let start_settings = Settings::of(
        day_bars[0].open_ts_ns - 1,
        "roce_check",
        Some(rule_text.to_string()),
        None,
        &spec,
        "1d",
        risk,
    );
    let stopped = Line::Stop {
        at_ns: day_bars[4].close_ts_ns,
    };
    let chosen = Chosen {
        starts: vec![past(start_settings, vec![stopped])],
        notes: Vec::new(),
        pauses: Vec::new(),
    };
    let acct = account(&[]);

    // Without loaded figures, compare refuses the rule clearly.
    let err = compare(&chosen, &acct, prices(day_bars.clone()), Currency::USD)
        .unwrap_err()
        .to_string();
    assert!(err.contains("roce"), "{err}");

    // With empty figures, entry never triggers.
    let mut empty_loaded = prices(day_bars.clone());
    empty_loaded.figures = Some(Figures::default());
    let without = compare(&chosen, &acct, empty_loaded, Currency::USD).unwrap();
    assert_eq!(without.markets[0].only_backtest.len(), 0);

    // With roce > 0.20 published well before bar 0, entry triggers in backtest.
    let mut share = ShareFigures::without_dividends();
    let origin = Arc::new(Origin {
        source: "SEC EDGAR".into(),
        period_end: NaiveDate::from_ymd_opt(2025, 12, 31),
        published: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
    });
    share.add(Item::Roce, Some(dec!(0.25)), &origin);
    let mut figures = Figures::default();
    figures.insert(id, share);
    let mut loaded = prices(day_bars);
    loaded.figures = Some(figures);
    let with_figs = compare(&chosen, &acct, loaded, Currency::USD).unwrap();
    assert_eq!(with_figs.markets[0].only_backtest.len(), 1);
}

/// A dividend that the paper account booked for `qty` shares on day `day`.
fn booked(days: &[Bar], day: usize, qty: Decimal, amount: Decimal) -> PaperDividendRecord {
    PaperDividendRecord {
        instrument: "AAPL".parse().unwrap(),
        ex_ns: days[day].open_ts_ns,
        qty,
        amount,
        cash: qty * amount,
        currency: Currency::USD,
        booked_ns: days[day].close_ts_ns,
    }
}

/// What `run` made that bought 10 shares for 100 each on day 42, next to a backtest whose source knows `paid`. The
/// account also has `others`, and the cash of what it `booked`.
fn with_dividends(
    days: &[Bar],
    others: &[Fill],
    booked: Vec<PaperDividendRecord>,
    splits: Vec<Split>,
) -> Comparison {
    let id = "run-9-sma-cross-1";
    let mut fills = others.to_vec();
    fills.push(fill(id, Side::Buy, 10, dec!(100), days[42].open_ts_ns));
    fills.sort_by_key(|f| f.ts_ns);
    let mut account = account(&fills);
    let cash = account.ledger.cash.get_mut(&Currency::USD).unwrap();
    cash.amount += booked.iter().map(|d| d.cash).sum::<Decimal>();
    let order = Asked {
        id: id.into(),
        symbol: "AAPL".into(),
        side: Side::Buy,
        reason: None,
    };
    let lines = vec![
        seen(&days[41], vec![order]),
        Line::Stop {
            at_ns: days[59].close_ts_ns + 1,
        },
    ];
    let start = days[35].close_ts_ns + 1;
    let chosen = Chosen {
        pauses: Vec::new(),
        starts: vec![past(settings("sma-cross", start, None), lines)],
        notes: Vec::new(),
    };
    let mut loaded = prices(days.to_vec());
    loaded.splits = splits;
    loaded.prices[0].dividends = booked
        .iter()
        .map(|d| Dividend {
            instrument: d.instrument.clone(),
            ex_ns: d.ex_ns,
            amount: d.amount,
        })
        .collect();
    account.paper_dividends = booked;
    compare(&chosen, &account, loaded, Currency::USD).unwrap()
}

/// The account has the money of its dividends, and both begin with what it had before them.
#[test]
fn a_dividend_is_in_the_return_of_run_and_not_in_what_it_began_with() {
    let days = turn();
    let without = with_dividends(&days, &[], Vec::new(), Vec::new());
    let (begun, made) = (without.markets[0].initial_cash, &without.markets[0].run);
    assert_eq!(begun, dec!(100000));

    let paid = vec![booked(&days, 50, dec!(10), dec!(50))];
    let with = with_dividends(&days, &[], paid, Vec::new());
    let market = &with.markets[0];
    assert_eq!(market.initial_cash, begun);
    assert_eq!(market.run.final_value, made.final_value + dec!(500));
    assert!((market.run.return_pct - made.return_pct - 0.5).abs() < 1e-9);
    let note = with.notes.join("\n");
    assert!(
        note.contains(
            "The returns include dividends: 500.00 USD for `run` and 50.00 USD for the backtest."
        ),
        "{note}"
    );
}

/// One from before the first start was there already. One after the last bar compared is in neither number.
#[test]
fn only_dividends_of_the_days_compared_count() {
    let days = turn();
    let plain = with_dividends(&days, &[], Vec::new(), Vec::new());
    let before = booked(&days, 20, dec!(4), dec!(25));
    let with = with_dividends(&days, &[], vec![before], Vec::new());
    assert_eq!(with.markets[0].initial_cash, dec!(100100));
    let gain = |c: &Comparison| c.markets[0].run.final_value - c.markets[0].initial_cash;
    assert_eq!(gain(&with), gain(&plain));

    let mut after = booked(&days, 50, dec!(10), dec!(50));
    after.ex_ns = days[59].close_ts_ns + 2 * DAY;
    let with = with_dividends(&days, &[], vec![after], Vec::new());
    assert_eq!(with.markets[0].initial_cash, dec!(100000));
    assert_eq!(gain(&with), gain(&plain));
}

/// The account books one amount for a share, whoever bought it. Those of `run` get their part.
#[test]
fn shares_bought_by_hand_keep_their_own_dividend() {
    let days = turn();
    let by_hand = |day: usize, side| fill("cli-1", side, 30, dec!(100), days[day].open_ts_ns);
    let hand = [by_hand(44, Side::Buy)];
    let plain = with_dividends(&days, &hand, Vec::new(), Vec::new());
    let paid = vec![booked(&days, 50, dec!(40), dec!(2))];
    let with = with_dividends(&days, &hand, paid, Vec::new());
    assert_eq!(with.markets[0].initial_cash, dec!(100000));
    let run = |c: &Comparison| c.markets[0].run.final_value;
    assert_eq!(run(&with), run(&plain) + dec!(20));
    // Bought on the day itself, they get none: all of it is for the shares bought by hand.
    let hand = [by_hand(36, Side::Buy)];
    let plain = with_dividends(&days, &hand, Vec::new(), Vec::new());
    let paid = vec![booked(&days, 42, dec!(30), dec!(2))];
    let with = with_dividends(&days, &hand, paid, Vec::new());
    assert_eq!(run(&with), run(&plain));
    let note = with.notes.join("\n");
    assert!(!note.contains("returns include"), "{note}");
}

/// The booked quantity is that of the day, and the fills are counted in new shares after a split.
#[test]
fn a_later_split_does_not_change_a_booked_dividend() {
    let days = turn();
    let split = Split {
        instrument: "AAPL".parse().unwrap(),
        ex_ns: days[55].open_ts_ns,
        ratio: stockwise_types::SplitRatio::try_new(dec!(2), dec!(1)),
    };
    let plain = with_dividends(&days, &[], Vec::new(), vec![split.clone()]);
    let paid = vec![booked(&days, 50, dec!(10), dec!(50))];
    let with = with_dividends(&days, &[], paid, vec![split]);
    let run = |c: &Comparison| c.markets[0].run.final_value;
    assert_eq!(run(&with), run(&plain) + dec!(500));
}

/// Somebody sold shares of `run` by hand and then bought some for itself. Those are not of `run` again.
#[test]
fn shares_of_run_that_somebody_else_sold_get_no_dividend() {
    let days = turn();
    let by_hand = |id: &str, day: usize, side| fill(id, side, 10, dec!(100), days[day].open_ts_ns);
    let hand = [
        by_hand("cli-1", 44, Side::Sell),
        by_hand("cli-2", 46, Side::Buy),
    ];
    let plain = with_dividends(&days, &hand, Vec::new(), Vec::new());
    let paid = vec![booked(&days, 50, dec!(10), dec!(2))];
    let with = with_dividends(&days, &hand, paid, Vec::new());
    let run = |c: &Comparison| (c.markets[0].initial_cash, c.markets[0].run.final_value);
    assert_eq!(run(&with), run(&plain));
}

/// 9.474 and 9.265 are 0.209 apart. A reader sees 9.47 and 9.27, which are 0.20 apart.
#[test]
fn the_difference_is_that_of_the_two_numbers_shown() {
    let days = turn();
    let mut found = with_dividends(&days, &[], Vec::new(), Vec::new());
    for (run, tested, want) in [
        (9.474, 9.265, "+0.20"),
        (9.265, 9.474, "-0.20"),
        (1.004, 0.996, "0.00"),
        (-0.001, 0.0, "0.00"),
    ] {
        let market = &mut found.markets[0];
        (market.run.return_pct, market.backtest.return_pct) = (run, tested);
        let text = human(&found);
        let line = text.lines().find(|line| line.contains("Return  "));
        let last = line.and_then(|line| line.split_whitespace().last());
        assert_eq!(last, Some(want), "{text}");
    }
}

const PAYS: &str = r#"
name = "pays"
kind = "rules"
order_qty = "10"
entry = ["dividend_yield < 1"]
exit = ["close < 1"]
"#;

/// The start of a strategy whose rules look at dividends.
fn pays(started_ns: i64) -> Settings {
    let spec: TomlStrategySpec = toml::from_str(PAYS).unwrap();
    let id: InstrumentId = "AAPL".parse().unwrap();
    let spec = spec.with_symbols(std::slice::from_ref(&id));
    let risk = WorkspaceConfig::default().risk;
    Settings::of(
        started_ns,
        "pays",
        Some(PAYS.into()),
        None,
        &spec,
        "1d",
        risk,
    )
}

/// Rules can look at the same dividends that the account books and the backtest pays.
#[test]
fn a_dividend_that_the_rules_look_at_is_counted_once() {
    let days = bars([100; 10]);
    let id: InstrumentId = "AAPL".parse().unwrap();
    let see = |booked: Vec<PaperDividendRecord>| {
        let paid: Vec<Dividend> = (booked.iter())
            .map(|d| Dividend {
                instrument: d.instrument.clone(),
                ex_ns: d.ex_ns,
                amount: d.amount,
            })
            .collect();
        let order = "run-9-pays-1";
        let mut account = account(&[fill(order, Side::Buy, 10, dec!(100), days[1].open_ts_ns)]);
        let cash = account.ledger.cash.get_mut(&Currency::USD).unwrap();
        cash.amount += booked.iter().map(|d| d.cash).sum::<Decimal>();
        account.paper_dividends = booked;
        let asked = vec![Asked {
            id: order.into(),
            symbol: "AAPL".into(),
            side: Side::Buy,
            reason: None,
        }];
        let stop = Line::Stop {
            at_ns: days[9].close_ts_ns + 1,
        };
        let start = pays(days[0].open_ts_ns - 1);
        let chosen = Chosen {
            starts: vec![past(start, vec![seen(&days[0], asked), stop])],
            notes: Vec::new(),
            pauses: Vec::new(),
        };
        let mut figures = stockwise_engine::Figures::default();
        figures.insert(
            id.clone(),
            stockwise_engine::ShareFigures::with_dividends(0, &paid),
        );
        let mut loaded = prices(days.clone());
        loaded.prices[0].dividends = paid;
        loaded.figures = Some(figures);
        let mut found = compare(&chosen, &account, loaded, Currency::USD).unwrap();
        found.markets.remove(0)
    };
    let without = see(Vec::new());
    let with = see(vec![booked(&days, 5, dec!(10), dec!(0.5))]);
    assert_eq!((with.in_both, with.backtest.trades), (1, 1));
    assert_eq!(with.initial_cash, without.initial_cash);
    let more = |of: fn(&Market) -> &Outcome| of(&with).final_value - of(&without).final_value;
    assert_eq!(more(|m| &m.run), dec!(5));
    assert_eq!(more(|m| &m.backtest), dec!(5));
}

/// Figures of a company are kept in files once they are loaded, and a page changes none.
#[tokio::test]
async fn a_look_loads_no_figures_of_a_company() {
    let dir = std::env::temp_dir().join(format!("sw-look-figures-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let days = turn();
    let (db, vault) = (dir.join("paper.db"), dir.join("vault"));
    let history = run_log::dir_beside(&db);
    std::fs::create_dir_all(&history).unwrap();
    let lines = [
        Line::Start(Box::new(pays(days[35].close_ts_ns + 1))),
        Line::Stop {
            at_ns: days[55].close_ts_ns + 1,
        },
    ];
    let text: String = lines
        .iter()
        .map(|l| serde_json::to_string(l).unwrap() + "\n")
        .collect();
    std::fs::write(history.join("1.jsonl"), text).unwrap();
    drop(Vault::open(&vault).unwrap());
    let feed = Shelf {
        bars: days,
        dividends: Vec::new(),
        asked: std::sync::Mutex::new(0),
    };
    let before = contents(&dir);
    let cfg = WorkspaceConfig::default();
    let why = look(&cfg, "pays", &db, &vault, &feed).await.unwrap_err();
    let why = why.to_string();
    assert!(why.contains("which this page does not load"), "{why}");
    assert_eq!(*feed.asked.lock().unwrap(), 0);
    assert_eq!(contents(&dir), before);
    std::fs::remove_dir_all(&dir).unwrap();
}
