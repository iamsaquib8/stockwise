//! When the price source does not answer, commands that only read show the last good price with its
//! age. Orders, `run` and the risk checks never see it. The real program, offline.
#![cfg(unix)]

use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;
use stockwise_engine::{CostModel, PaperBackplane};
use stockwise_types::{
    Bar, Currency, ExecutionEvent, InstrumentId, Money, OrderIntent, OrderType, Price, Qty,
    RiskLimits, Side, TimeInForce,
};
use stockwise_vault::{SegmentKind, Vault};

const HOUR: i64 = 3_600;
const DAY_NS: i64 = 86_400 * 1_000_000_000;

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Home {
    fn new(name: &str) -> Self {
        let name = format!("stockwise-last-good-{name}-{}", std::process::id());
        let home = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        Self(home)
    }

    fn data(&self) -> PathBuf {
        let data = if cfg!(target_os = "macos") {
            "Library/Application Support"
        } else {
            ".local/share"
        };
        self.0.join(data).join("stockwise")
    }

    /// Keep a price as `watch` and `statusbar` do after a good answer, made `hours` ago.
    fn save_price(&self, id: &str, price: &str, unit: Option<&str>, hours: i64) {
        let cache = if cfg!(target_os = "macos") {
            "Library/Caches"
        } else {
            ".cache"
        };
        let folder = self.0.join(cache).join("stockwise");
        std::fs::create_dir_all(&folder).unwrap();
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for b in id.bytes() {
            hash = (hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
        let made = chrono::Utc::now().timestamp() - hours * HOUR;
        let mut row = json!({
            "id": id, "symbol": id.trim_start_matches("AUTO:"), "venue": "yahoo",
            "last": price, "bid": null, "ask": null, "size": "1", "prev": null,
            "ts_ns": made * 1_000_000_000, "fetched_at": made, "stale": false,
        });
        if let Some(unit) = unit {
            let unit = stockwise_types::QuoteUnit::from_feed(unit).unwrap();
            row["unit"] = serde_json::to_value(unit).unwrap();
        }
        let cache = json!({ "attempted_at": made, "rows": [row] });
        let file = folder.join(format!("statusbar-{hash:016x}.json"));
        std::fs::write(file, cache.to_string()).unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
        command
            .args(args)
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env_remove("STOCKWISE_DATA_DIR")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_CACHE_HOME")
            // No request reaches a price source, and no socket.
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .env("STOCKWISE_TEST_NO_STREAM", "1");
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn paper(&self) -> PaperBackplane {
        PaperBackplane::open(&self.data().join("paper.db")).unwrap()
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into()
}

fn id(symbol: &str) -> InstrumentId {
    symbol.parse().unwrap()
}

fn price(value: i64) -> Price {
    Price::try_new(Decimal::from(value)).unwrap()
}

fn buy(symbol: &str, qty: i64, order_type: OrderType) -> OrderIntent {
    OrderIntent::Submit {
        client_order_id: format!("test-{symbol}"),
        instrument: id(symbol),
        side: Side::Buy,
        qty: Qty::new(Decimal::from(qty)),
        order_type,
        tif: TimeInForce::Gtc,
    }
}

/// Place an order while the market is at `market`, above its limit, so that it waits.
fn place(paper: &mut PaperBackplane, intent: &OrderIntent, market: i64) {
    paper
        .deposit(Money::new(Decimal::from(100_000), Currency::USD))
        .unwrap();
    let limits = RiskLimits {
        max_order_notional: Decimal::from(100_000),
        max_position_weight_pct: Decimal::from(100),
        max_daily_loss: Decimal::from(100_000),
        kill_switch_armed: false,
    };
    let event = paper
        .execute_order_with_marks(
            intent,
            price(market),
            Currency::USD,
            &CostModel::us_zero(),
            &limits,
            &BTreeMap::new(),
        )
        .unwrap();
    assert!(
        matches!(event, ExecutionEvent::Accepted { .. }),
        "{event:?}"
    );
}

#[test]
fn watch_shows_the_last_good_price_and_never_as_a_current_one() {
    let home = Home::new("watch");
    home.save_price("AUTO:AAPL", "101.5", None, 3);
    let out = home.run(&["watch", "AAPL"]);
    let table = text(&out.stdout);
    assert!(table.contains("101.5"), "{table}");
    assert!(table.contains("last good price, 3h old"), "{table}");
    assert!(table.lines().all(|l| l.chars().count() <= 80), "{table}");

    let out = home.run(&["--json", "watch", "AAPL", "MSFT"]);
    // A script that reads `last` or the exit code never takes the old price for a current one.
    assert_eq!(out.status.code(), Some(1));
    let rows: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1, "{rows}");
    let row = &rows[0];
    assert!(row["last"].is_null() && row["error"].is_string(), "{row}");
    assert_eq!(row["last_good"]["price"], "101.5");
    assert_eq!(row["last_good"]["currency"], "USD");
    let age = row["last_good"]["age_seconds"].as_i64().unwrap();
    assert!((3 * HOUR..3 * HOUR + 60).contains(&age), "{age}");
    assert!(
        text(&out.stderr).contains("\"code\":\"network\""),
        "{out:?}"
    );
}

#[test]
fn a_london_price_stays_in_pounds() {
    let home = Home::new("london");
    home.save_price("AUTO:VOD.L", "1.267", Some("GBp"), 2);
    // Saved without its unit it could be pence, so it is not shown.
    home.save_price("AUTO:BP.L", "564.1", None, 2);
    let out = home.run(&["--json", "watch", "VOD.L", "BP.L"]);
    let rows: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1, "{rows}");
    assert_eq!(rows[0]["last_good"]["price"], "1.267");
    assert_eq!(rows[0]["last_good"]["currency"], "GBP");
}

#[test]
fn the_status_bar_shows_what_watch_saved_with_its_age() {
    let home = Home::new("bar");
    home.save_price("AUTO:AAPL", "101.5", None, 3);
    let out = home.run(&["statusbar", "-w", "AAPL,MSFT"]);
    let line = text(&out.stdout);
    assert!(line.starts_with("AAPL 101.5 | MSFT n/a"), "{out:?}");
    assert!(line.trim_end().ends_with("(stale, 3h old)"), "{line}");
}

#[test]
fn an_order_is_refused_and_not_filled_at_the_last_good_price() {
    let home = Home::new("order");
    home.save_price("AUTO:AAPL", "101.5", None, 0);
    let shown = text(&home.run(&["watch", "AAPL"]).stdout);
    assert!(shown.contains("101.5"), "the price is there: {shown}");
    for args in [
        &["order", "buy", "AAPL", "1"][..],
        &["order", "buy", "AAPL", "1", "--limit", "200"],
        &["order", "buy", "AAPL", "1", "--dry-run"],
        &["order", "buy", "AAPL", "1", "--limit", "200", "--dry-run"],
    ] {
        let out = home.run(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
        let said = text(&out.stdout) + &text(&out.stderr);
        assert!(!said.contains("101.5"), "{args:?}: {said}");
        assert!(said.contains("connection failed"), "{args:?}: {said}");
    }
    let paper = home.paper();
    assert!(paper.positions().unwrap().is_empty());
    assert!(paper.open_orders().unwrap().is_empty());
}

#[test]
fn a_waiting_order_does_not_fill_at_the_last_good_price() {
    let home = Home::new("waiting");
    let limit = OrderType::Limit { price: price(150) };
    // Waits, because the market is above its limit. The saved price would fill it.
    place(&mut home.paper(), &buy("AAPL", 1, limit), 200);
    assert_eq!(home.paper().open_orders().unwrap().len(), 1);
    home.save_price("AUTO:AAPL", "101.5", None, 0);
    let out = home.run(&["order", "status"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(home.paper().open_orders().unwrap().len(), 1);
    assert!(home.paper().positions().unwrap().is_empty());
}

#[test]
fn run_does_not_trade_at_the_last_good_price() {
    let home = Home::new("run");
    let limit = OrderType::Limit { price: price(150) };
    place(&mut home.paper(), &buy("AAPL", 1, limit), 200);
    home.save_price("AUTO:AAPL", "101.5", None, 0);
    let today = chrono::Utc::now().timestamp_nanos_opt().unwrap() / DAY_NS;
    let bars: Vec<Bar> = (1..200)
        .rev()
        .map(|ago| Bar {
            instrument: id("AAPL"),
            open_ts_ns: (today - ago) * DAY_NS,
            close_ts_ns: (today - ago + 1) * DAY_NS - 1,
            open: price(200),
            high: price(201),
            low: price(199),
            close: price(200),
            volume: Decimal::from(1_000),
        })
        .collect();
    let vault = Vault::open(&home.data().join("vault")).unwrap();
    vault
        .write_bars(&id("AAPL"), SegmentKind::Bars1d, &bars)
        .unwrap();
    drop(vault);

    let mut child = home
        .command(&["run", "sma-cross", "--symbols", "AAPL"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_secs(4));
    let _ = child.kill();
    let mut said = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut said)
        .unwrap();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut said)
        .unwrap();
    let _ = child.wait();
    assert!(
        said.contains("warmed up"),
        "it got as far as trading: {said}"
    );
    assert!(!said.contains("101.5"), "{said}");
    assert_eq!(home.paper().open_orders().unwrap().len(), 1, "{said}");
    assert!(home.paper().positions().unwrap().is_empty(), "{said}");
}

/// The proxy settings of these tests do not count for a socket.
#[cfg(debug_assertions)]
#[test]
fn no_socket_of_these_tests_leaves_this_computer() {
    let home = Home::new("socket");
    let mut child = home
        .command(&["watch", "AAPL", "--stream"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_secs(2));
    let _ = child.kill();
    let mut said = String::new();
    let mut stderr = child.stderr.take().unwrap();
    stderr.read_to_string(&mut said).unwrap();
    let _ = child.wait();
    let why = said.lines().find(|line| line.contains("no live stream"));
    assert!(why.is_some_and(|line| line.contains("refused")), "{said}");
}

/// The saved prices are read in one file of the program. The crates with the engine, the risk gate,
/// waiting orders and the AI server cannot call the program, and in the program only commands that
/// show prices may ask for them.
#[test]
fn only_commands_that_show_prices_can_read_the_last_good_one() {
    const MAY: [&str; 6] = [
        "statusbar.rs",
        "quotes.rs",
        "portfolio.rs",
        "record.rs",
        "runtime.rs",
        "dashboard/mod.rs",
    ];
    fn files(folder: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/cli");
    let mut all = Vec::new();
    files(&root, &mut all);
    let mut readers = Vec::new();
    for path in all {
        let code = std::fs::read_to_string(&path).unwrap();
        let code = code.split("#[cfg(test)]\nmod tests").next().unwrap();
        let name = path.strip_prefix(&root).unwrap().display().to_string();
        let reads = [
            "cache_path",
            "load_quietly",
            "statusbar::load",
            "statusbar::saved",
            "kept(",
            "last_good",
            "failed_row",
        ];
        if reads.iter().any(|r| code.contains(r)) {
            readers.push(name);
        }
    }
    readers.retain(|name| !name.ends_with("tests.rs"));
    assert!(readers.contains(&"quotes.rs".to_string()), "{readers:?}");
    for name in &readers {
        assert!(MAY.contains(&name.as_str()), "{name} reads saved prices");
    }
}

/// A share read from a broker's file is an ordinary holding here.
#[test]
fn an_imported_share_shows_its_last_price_as_stale_like_a_typed_one() {
    let home = Home::new("imported");
    let typed =
        "currency = \"INR\"\n[[lots]]\nsymbol = \"INFY.NS\"\nqty = \"100\"\nunit_cost = \"2000\"\n";
    std::fs::write(home.0.join("stockwise.toml"), typed).unwrap();
    let file =
        "Stock Name,ISIN,Quantity,Average buy price\nMADE UP LIMITED,INE000A00005,100,2000\n";
    std::fs::write(home.0.join("made-up.csv"), file).unwrap();
    let import = home.run(&[
        "holdings",
        "import",
        "made-up.csv",
        "--broker",
        "groww",
        "--yes",
        "--match",
        "INE000A00005=MADEUP.NS",
    ]);
    assert!(import.status.success(), "{}", text(&import.stderr));
    for id in ["AUTO:INFY.NS", "AUTO:MADEUP.NS"] {
        home.save_price(id, "2100", None, 3);
    }

    let shown = home.run(&["watch", "--portfolio"]);
    let shown = text(&shown.stdout);
    let rows: Vec<&str> = shown
        .lines()
        .filter(|l| l.ends_with("INR  (stale, 3h old)"))
        .collect();
    assert_eq!(rows.len(), 2, "{shown}");

    let json = home.run(&["watch", "--portfolio", "--json"]);
    let json: Value = serde_json::from_slice(&json.stdout).unwrap();
    let mut holdings = json["holdings"].as_array().unwrap().clone();
    assert_eq!(holdings.len(), 2, "{json}");
    for held in &mut holdings {
        assert!(held["age_seconds"].as_i64().unwrap() >= 3 * HOUR);
        // They may be read, and were made, in different seconds.
        for key in ["symbol", "age_seconds", "time", "fetched_at"] {
            held.as_object_mut().unwrap().remove(key);
        }
    }
    assert_eq!(holdings[0], holdings[1]);
    assert_eq!(holdings[0]["stale"], true);

    let bar = home.run(&["statusbar", "--portfolio", "--json"]);
    let bar: Value = serde_json::from_slice(&bar.stdout).unwrap();
    let reason = |i: usize| bar["left_out"][i]["reason"].as_str().unwrap();
    assert_eq!([reason(0), reason(1)], ["price is stale"; 2], "{bar}");
}
