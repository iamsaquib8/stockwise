use super::*;
use crate::cli::Cli;
use clap::Parser;

struct Folder(PathBuf);

impl Folder {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-accounts-{tag}-{}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }

    fn ids(&self) -> Vec<String> {
        let all = all_in(&self.0).unwrap();
        all.iter().map(|a| a.id().to_string()).collect()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_name_is_safe_as_a_folder_everywhere() {
    for good in ["trend", "a", "sma-2", "x_1", "com0", "com10", "console"] {
        assert_eq!(check_name(good), Ok(()), "{good}");
    }
    let long = "a".repeat(33);
    for bad in [
        "",
        "Trend",
        "my account",
        "../x",
        "a/b",
        "a.b",
        "é",
        "con",
        "nul",
        "com1",
        "lpt9",
        "-x",
        &long,
    ] {
        assert!(check_name(bad).is_err(), "{bad}");
    }
}

#[test]
fn accounts_are_made_once_and_listed_by_name() {
    let folder = Folder::new("made");
    assert_eq!(folder.ids(), ["usual"]);
    let value = create(&folder.0, "value").unwrap();
    assert_eq!(value.path, folder.0.join("accounts/value/paper.db"));
    create(&folder.0, "trend").unwrap();
    assert_eq!(folder.ids(), ["usual", "trend", "value"]);
    for taken in ["trend", "usual", "Trend"] {
        assert!(create(&folder.0, taken).is_err(), "{taken}");
    }
    // What is no account is not one: a folder without a database, a wrong name, a file.
    std::fs::create_dir_all(folder.0.join("accounts/empty")).unwrap();
    std::fs::create_dir_all(folder.0.join("accounts/Big")).unwrap();
    std::fs::write(folder.0.join("accounts/Big/paper.db"), "").unwrap();
    std::fs::write(folder.0.join("accounts/note"), "").unwrap();
    assert_eq!(folder.ids(), ["usual", "trend", "value"]);
    // Making one touches nothing else.
    assert!(!folder.0.join("paper.db").exists());
}

#[test]
fn a_name_that_is_not_there_is_refused_with_those_that_are() {
    let folder = Folder::new("find");
    create(&folder.0, "trend").unwrap();
    let name = |typed: &str| find(&folder.0, typed).map(|chosen| chosen.name);
    assert_eq!(name("trend").unwrap().as_deref(), Some("trend"));
    assert_eq!(name("usual").unwrap(), None);
    for wrong in ["trand", "Trend", "", "../trend"] {
        let why = name(wrong).unwrap_err().to_string();
        assert!(why.contains("usual, trend"), "{wrong}: {why}");
        assert!(why.contains("order account new"), "{wrong}: {why}");
    }
    assert_eq!(folder.ids(), ["usual", "trend"], "nothing was made");
}

#[test]
fn only_commands_of_a_paper_account_take_one() {
    let takes = |args: &str| {
        let cli = Cli::try_parse_from(args.split(' ')).unwrap_or_else(|e| panic!("{args}: {e}"));
        uses_account(cli.command.as_ref())
    };
    for yes in [
        "stockwise",
        "stockwise tui",
        "stockwise run sma-cross",
        "stockwise run --status",
        "stockwise pause sma-cross",
        "stockwise resume sma-cross",
        "stockwise compare sma-cross",
        "stockwise report",
        "stockwise dashboard",
        "stockwise mcp",
        "stockwise watch --portfolio --paper",
        "stockwise statusbar --portfolio --paper",
        "stockwise order buy AAPL 1",
        "stockwise order status",
        "stockwise order trades",
        "stockwise order currency VOD.L GBp",
    ] {
        assert!(takes(yes), "{yes}");
    }
    for no in [
        "stockwise backtest sma-cross",
        "stockwise watch AAPL",
        "stockwise watch --portfolio",
        "stockwise folder",
        "stockwise folder copy x",
        "stockwise vault ls",
        "stockwise order rename A.NS B.NS",
        "stockwise order check",
        "stockwise order account new x",
    ] {
        assert!(!takes(no), "{no}");
    }
}

/// `--data-dir` is for all of them. Only [`path`] and [`shared`] know where an account is.
#[test]
fn a_test_never_sees_a_real_account() {
    assert!(path().starts_with(std::env::temp_dir()));
    assert_eq!(current().name, None);
    assert!(!is_named());
    assert_eq!(told_at_start(), None);
}

/// `run` in one account does not touch what the same strategy left in another, so it says so.
#[tokio::test]
async fn what_a_strategy_left_in_another_account_is_named() {
    use crate::cli::run_log::{RunLog, Settings};
    use rust_decimal_macros::dec;
    use stockwise_engine::{CostModel, resolve_strategy_spec};
    use stockwise_types::{Currency, Money, OrderIntent, OrderType, Price, Qty, Side, TimeInForce};

    let folder = Folder::new("left");
    let limits = crate::cli::config::WorkspaceConfig::default().risk;
    let order = |id: &str, symbol: &str| OrderIntent::Submit {
        client_order_id: id.into(),
        instrument: symbol.parse().unwrap(),
        side: Side::Buy,
        qty: Qty::new(dec!(1)),
        order_type: OrderType::Market,
        tif: TimeInForce::Day,
    };
    let price = Price::try_new(dec!(100)).unwrap();
    let usd = Currency::USD;
    let trade = |account: &Account, id: &str, symbol: &str| {
        let mut paper = PaperBackplane::open(&account.path).unwrap();
        paper
            .ensure_currency_cash(Money::new(dec!(100000), usd))
            .unwrap();
        paper
            .execute_order(&order(id, symbol), price, usd, &CostModel::none(), &limits)
            .unwrap();
    };
    let begin = |account: &Account, name: &str, symbols: &[&str]| {
        let spec = resolve_strategy_spec(name, Qty::new(dec!(1))).unwrap();
        let ids: Vec<InstrumentId> = symbols.iter().map(|s| s.parse().unwrap()).collect();
        let kept = Settings::of(1, name, None, None, &spec.with_symbols(&ids), "1d", limits);
        let mut kept = kept;
        kept.symbols = ids.iter().map(ToString::to_string).collect();
        RunLog::start(&run_log::dir_beside(&account.path), kept).unwrap();
    };
    let usual = Account::at(&folder.0, None);
    let trend = create(&folder.0, "trend").unwrap();
    let value = create(&folder.0, "value").unwrap();
    // It holds a share of this strategy in the usual account, ran without a trade in `trend`, and somebody else
    // holds that share in `value`.
    begin(&usual, "sma-cross", &["AAPL", "MSFT"]);
    trade(&usual, "run-1-sma-cross-1", "AAPL");
    begin(&trend, "sma-cross", &["AAPL"]);
    begin(&value, "rsi-reversion", &["AAPL"]);
    trade(&value, "run-1-rsi-reversion-1", "AAPL");

    let left = |strategy: &str| left_in(&[usual.clone(), trend.clone(), value.clone()], strategy);
    let notes = left("sma-cross").unwrap();
    assert_eq!(notes.len(), 1, "{notes:#?}");
    assert!(
        notes[0].contains("the usual account, which still has a position or orders in AAPL"),
        "{notes:#?}"
    );
    let notes = left("rsi-reversion").unwrap();
    assert!(notes[0].contains("the account value"), "{notes:#?}");
    assert_eq!(left("breakout").unwrap(), Vec::<String>::new());
}
