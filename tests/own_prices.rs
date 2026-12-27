//! Prices from the user's own CSV file: loaded, kept apart and tested on. Offline.
#![cfg(unix)]

use rust_decimal::Decimal;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use stockwise_engine::PriceList;
use stockwise_types::{Bar, Currency, Fill, InstrumentId, Price};
use stockwise_vault::{SegmentKind, Vault};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
/// 2023-01-01.
const FIRST_DAY: i64 = 19_358;

struct Home(PathBuf);

impl Home {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-own-{tag}-{}", std::process::id());
        let home = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        Self(home)
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.0.join(name), text).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        // Nothing may be downloaded.
        self.run_through("http://127.0.0.1:1", args)
    }

    fn run_through(&self, proxy: &str, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
        // Settings of the person who runs this could let it reach the internet.
        for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"] {
            command
                .env_remove(name)
                .env_remove(name.to_ascii_lowercase());
        }
        command
            .args(args)
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env_remove("STOCKWISE_DATA_DIR")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env("HTTPS_PROXY", proxy)
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {err}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn fails(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(!out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stderr).unwrap()
    }

    fn vault(&self) -> PathBuf {
        let data = if cfg!(target_os = "macos") {
            "Library/Application Support"
        } else {
            ".local/share"
        };
        self.0.join(data).join("stockwise/vault")
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Up and down over 60 days, so that averages cross. The first 30 bars get them ready.
fn close(day: i64) -> i64 {
    100 + (day % 60 - 30).abs()
}

fn date(day: i64) -> String {
    let secs = (FIRST_DAY + day) * 86_400;
    let date = chrono::DateTime::from_timestamp(secs, 0).unwrap();
    date.format("%Y-%m-%d").to_string()
}

fn csv(days: std::ops::Range<i64>) -> String {
    let mut text = String::from("Date,Open,High,Low,Close,Volume\n");
    for day in days {
        let c = close(day);
        text.push_str(&format!("{},{c},{},{},{c},5000\n", date(day), c + 1, c - 1));
    }
    text
}

/// Save `days` as if they had been downloaded, at ten times the price.
fn save_downloaded(vault: &Path, symbol: &str, days: i64) {
    let vault = Vault::open(vault).unwrap();
    let id: InstrumentId = symbol.parse().unwrap();
    let price = |v: i64| Price::try_new(Decimal::from(v)).unwrap();
    let bars: Vec<Bar> = (0..days)
        .map(|day| Bar {
            instrument: id.clone(),
            open_ts_ns: (FIRST_DAY + day) * DAY_NS + DAY_NS / 2,
            close_ts_ns: (FIRST_DAY + day) * DAY_NS + DAY_NS / 4 * 3 - 1,
            open: price(10 * close(day)),
            high: price(10 * close(day) + 5),
            low: price(10 * close(day) - 5),
            close: price(10 * close(day)),
            volume: Decimal::ONE_THOUSAND,
        })
        .collect();
    vault.write_bars(&id, SegmentKind::Bars1d, &bars).unwrap();
}

const TEST: &[&str] = &["backtest", "sma-cross", "--own-prices", "--symbols"];

#[test]
fn own_prices_are_loaded_apart_and_the_backtest_names_them() {
    let home = Home::new("apart");
    save_downloaded(&home.vault(), "AAPL", 300);
    let downloaded = home.ok(&["vault", "export", "AAPL"]);
    home.write("mine.csv", &csv(0..200));

    // Nothing is loaded yet, and downloaded prices do not stand in.
    let test = [TEST, &["AAPL"]].concat();
    let err = home.fails(&test);
    assert!(err.contains("vault import"), "{err}");
    // The answer about splits is not guessed.
    let err = home.fails(&["vault", "import", "AAPL", "mine.csv"]);
    assert!(err.contains("--split-adjusted"), "{err}");

    let import = ["vault", "import", "AAPL", "mine.csv", "--split-adjusted"];
    let said = home.ok(&[&import[..], &["yes"]].concat());
    assert!(said.contains("200 daily bars"), "{said}");
    assert!(
        said.contains("USD") && said.contains("--own-prices"),
        "{said}"
    );
    assert_eq!(home.ok(&["vault", "export", "AAPL"]), downloaded);
    assert!(!home.ok(&["vault", "ls"]).contains("/own/"));

    let text = home.ok(&test);
    assert!(text.contains("(170 bars)"), "{text}");
    assert!(text.contains("Prices       : your own file"), "{text}");
    let json: Value = serde_json::from_str(&home.ok(&[&["--json"], &test[..]].concat())).unwrap();
    // The index could not be downloaded, so this test does not reach the internet.
    assert!(json["index"].is_null(), "{}", json["index"]);
    assert_eq!(
        (&json["source"], &json["bars"]),
        (&"own".into(), &170.into())
    );
    let fills = json["result"]["fills"].as_array().unwrap();
    assert!(!fills.is_empty());
    let price: f64 = fills[0]["fill_price"].as_str().unwrap().parse().unwrap();
    assert!(
        price < 140.0,
        "the file's prices, not the downloaded ones: {price}"
    );
    assert!(!json.to_string().contains("not adjusted for splits"));

    // Loading again asks first, and then replaces instead of mixing.
    home.write("mine.csv", &csv(100..200));
    let err = home.fails(&[&import[..], &["no"]].concat());
    assert!(err.contains("--replace"), "{err}");
    assert_eq!(home.ok(&test), text);
    home.ok(&[&import[..], &["no", "--replace"]].concat());
    let text = home.ok(&test);
    assert!(text.contains("(70 bars)"), "{text}");
    let json = home.ok(&[&["--json"], &test[..]].concat());
    assert!(json.contains("not adjusted for splits"), "{json}");
    assert_eq!(home.ok(&["vault", "export", "AAPL"]), downloaded);
}

#[test]
fn damaged_own_prices_are_never_replaced_by_downloaded_ones() {
    let home = Home::new("damaged");
    save_downloaded(&home.vault(), "AAPL", 300);
    let downloaded = home.ok(&["vault", "export", "AAPL"]);
    home.write("mine.csv", &csv(0..200));
    let import = ["vault", "import", "AAPL", "mine.csv", "--split-adjusted"];
    home.ok(&[&import[..], &["yes"]].concat());
    let test = [TEST, &["AAPL"]].concat();
    let whole = home.ok(&test);

    // Every download would go through here.
    let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    proxy.set_nonblocking(true).unwrap();
    let address = format!("http://{}", proxy.local_addr().unwrap());
    let own = Vault::open(&home.vault().join("own")).unwrap();
    let file = own
        .root()
        .join(&own.list_segments(None).unwrap()[2].rel_path);
    for damaged in [true, false] {
        if damaged {
            std::fs::write(&file, "junk").unwrap();
        } else {
            std::fs::remove_file(&file).unwrap();
        }
        let out = home.run_through(&address, &test);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{out:?}");
        assert!(err.contains("--replace"), "{err}");
        assert!(proxy.accept().is_err(), "it tried to download");
        let now = std::fs::read_to_string(&file).ok();
        assert_eq!(now.as_deref(), damaged.then_some("junk"));
        assert!(!own.root().join("set-aside").exists());
    }

    // The user's file brings them back.
    home.ok(&[&import[..], &["yes", "--replace"]].concat());
    assert_eq!(home.ok(&test), whole);
    assert_eq!(home.ok(&["vault", "export", "AAPL"]), downloaded);
}

/// Such a file is not damaged, so no advice may make the user overwrite it.
#[test]
fn prices_from_a_newer_version_are_kept_and_not_called_damaged() {
    let home = Home::new("newer");
    save_downloaded(&home.vault(), "AAPL", 300);
    home.write("mine.csv", &csv(0..200));
    let import = ["vault", "import", "AAPL", "mine.csv", "--split-adjusted"];
    home.ok(&[&import[..], &["yes"]].concat());
    let files = |root: PathBuf| -> Vec<PathBuf> {
        let vault = Vault::open(&root).unwrap();
        let listed = vault.list_segments(None).unwrap();
        listed.iter().map(|s| root.join(&s.rel_path)).collect()
    };
    let (own, saved) = (files(home.vault().join("own")), files(home.vault()));
    for file in [&own[2], &saved[2]] {
        let mut bytes = std::fs::read(file).unwrap();
        bytes[..4].copy_from_slice(b"SWV2");
        std::fs::write(file, bytes).unwrap();
    }
    let test = [&["--json"], TEST, &["AAPL"]].concat();
    for args in [
        &["--json", "vault", "verify", "--own"][..],
        &["--json", "vault", "verify"],
        &test,
    ] {
        let err = home.fails(args);
        assert!(err.contains("update stockwise"), "{args:?}: {err}");
        assert!(err.contains("\"invalid_input\""), "{args:?}: {err}");
        for wrong in ["--replace", "vault pull", "damaged", "again"] {
            assert!(!err.contains(wrong), "{args:?}: {err}");
        }
    }
    // The whole series would be replaced, and the newer file with it.
    let again = [&["--json"], &import[..], &["yes", "--replace"]].concat();
    let err = home.fails(&again);
    assert!(err.contains("update stockwise"), "{err}");
    assert!(err.contains("\"invalid_input\""), "{err}");
    std::fs::write(&own[0], "junk").unwrap();
    std::fs::write(&saved[0], "junk").unwrap();
    for args in [&["vault", "verify", "--own"][..], &["vault", "verify"]] {
        let err = home.fails(args);
        assert!(err.contains("After that you can repair 1 damaged"), "{err}");
        for wrong in ["--replace", "vault pull"] {
            assert!(!err.contains(wrong), "{args:?}: {err}");
        }
    }
    // Another share is not held back by it.
    save_downloaded(&home.vault(), "MSFT", 40);
    home.ok(&[
        "vault",
        "import",
        "MSFT",
        "mine.csv",
        "--split-adjusted",
        "yes",
    ]);
    for (root, args, advice) in [
        (
            home.vault().join("own"),
            &["vault", "verify", "--own"][..],
            "1 file(s) with your own",
        ),
        (
            home.vault(),
            &["vault", "verify"],
            "1 vault segment(s) failed",
        ),
    ] {
        let vault = Vault::open(&root).unwrap();
        let id: InstrumentId = "MSFT".parse().unwrap();
        let other = &vault.list_segments(Some(&id)).unwrap()[0];
        std::fs::write(root.join(&other.rel_path), "junk").unwrap();
        let err = home.fails(args);
        assert!(err.contains(advice), "{args:?}: {err}");
        assert!(
            err.contains("note: 1 price file(s) are from a newer"),
            "{err}"
        );
    }
    for file in [&own[2], &saved[2]] {
        assert_eq!(std::fs::read(file).unwrap()[..4], *b"SWV2");
    }
}

#[test]
fn an_exported_file_loads_without_changes() {
    let home = Home::new("export");
    save_downloaded(&home.vault(), "INFY.NS", 100);
    home.ok(&["vault", "export", "INFY.NS", "--out", "infy.csv"]);
    let import = [
        "vault",
        "import",
        "INFY.NS",
        "infy.csv",
        "--split-adjusted",
        "yes",
    ];
    home.ok(&import);
    let own = Vault::open(&home.vault().join("own")).unwrap();
    let id: InstrumentId = "INFY.NS".parse().unwrap();
    let exported = own.export_bars_csv(&id, SegmentKind::Bars1d, 0, i64::MAX);
    let file = std::fs::read_to_string(home.0.join("infy.csv")).unwrap();
    assert_eq!(exported.unwrap(), file);
    // A damaged file is found, and the way to repair it is named.
    home.ok(&["vault", "verify", "--own"]);
    let saved = &own.list_segments(None).unwrap()[0].rel_path;
    std::fs::write(own.root().join(saved), "junk").unwrap();
    home.ok(&["vault", "verify"]);
    let err = home.fails(&["vault", "verify", "--own"]);
    assert!(err.contains("--replace"), "{err}");
    // It is the file of one share only.
    let err = home.fails(&[
        "vault",
        "import",
        "TCS.NS",
        "infy.csv",
        "--split-adjusted",
        "yes",
    ]);
    assert!(err.contains("line 2") && err.contains("INFY.NS"), "{err}");
}

#[test]
fn a_file_with_bad_rows_is_refused_whole_with_their_line_numbers() {
    let home = Home::new("bad");
    let good = csv(0..10);
    let mut lines: Vec<String> = good.lines().map(String::from).collect();
    lines[3] = format!("{},130,131,129,,5000", date(2));
    lines[5] = format!("{},130,120,129,130,5000", date(4));
    lines[7] = lines[6].clone();
    home.write("bad.csv", &(lines.join("\n") + "\n"));
    let import = [
        "vault",
        "import",
        "AAPL",
        "bad.csv",
        "--split-adjusted",
        "yes",
    ];
    let err = home.fails(&import);
    for (line, why) in [
        ("line 4", "close"),
        ("line 6", "below"),
        ("line 8", "twice"),
    ] {
        let said = err.lines().find(|l| l.contains(line));
        assert!(said.is_some_and(|l| l.contains(why)), "{line}: {err}");
    }
    let json = home.fails(&[&["--json"], &import[..]].concat());
    assert!(json.contains("invalid_input"), "{json}");
    assert!(
        home.fails(&[TEST, &["AAPL"]].concat())
            .contains("vault import")
    );
}

#[test]
fn a_share_quoted_in_pence_needs_its_unit() {
    let home = Home::new("pence");
    home.write("vod.csv", &csv(0..200));
    let import = [
        "vault",
        "import",
        "VOD.L",
        "vod.csv",
        "--split-adjusted",
        "yes",
    ];
    let err = home.fails(&import);
    assert!(err.contains("--currency"), "{err}");
    home.ok(&[&import[..], &["--currency", "GBp"]].concat());
    let json: Value =
        serde_json::from_str(&home.ok(&[&["--json"], TEST, &["VOD.L"]].concat())).unwrap();
    let fill = &json["result"]["fills"][0];
    let price: f64 = fill["fill_price"].as_str().unwrap().parse().unwrap();
    assert!((1.0..1.5).contains(&price), "pounds: {price}");
    // The symbol settles the currency of this one.
    let err = home.fails(&[
        "vault",
        "import",
        "AAPL",
        "vod.csv",
        "--split-adjusted",
        "yes",
        "--currency",
        "EUR",
    ]);
    assert!(err.contains("USD"), "{err}");
}

#[test]
fn minute_bars_need_a_time_zone() {
    let home = Home::new("minutes");
    let row = |zone: &str, minute: i64| {
        let c = close(minute);
        format!("2026-01-05 09:{minute:02}:00{zone},{c},{c},{c},{c},10\n")
    };
    let file = |zone: &str| {
        let rows: String = (0..60).map(|m| row(zone, m)).collect();
        format!("time,open,high,low,close,volume\n{rows}")
    };
    home.write("naive.csv", &file(""));
    home.write("zoned.csv", &file("-05:00"));
    let import = |name| {
        let head = ["vault", "import", "AAPL", name, "--resolution", "1m"];
        [&head[..], &["--split-adjusted", "yes"]].concat()
    };
    let err = home.fails(&import("naive.csv"));
    assert!(err.contains("line 2") && err.contains("time zone"), "{err}");
    let said = home.ok(&import("zoned.csv"));
    assert!(said.contains("60 minute bars"), "{said}");
    let test = [TEST, &["AAPL", "--resolution", "1m"]].concat();
    assert!(home.ok(&test).contains("(30 bars)"));
    // Daily bars of the same share are another matter.
    assert!(
        home.fails(&[TEST, &["AAPL"]].concat())
            .contains("vault import")
    );
}

/// On own prices and on downloaded ones, and for a strategy tested alone or beside another.
#[test]
fn every_backtest_pays_the_charges_of_the_chosen_broker() {
    let home = Home::new("charges");
    let id: InstrumentId = "INFY.NS".parse().unwrap();
    save_downloaded(&home.vault(), "INFY.NS", 300);
    home.write("mine.csv", &csv(0..300));
    let import = [
        "vault",
        "import",
        "INFY.NS",
        "mine.csv",
        "--split-adjusted",
        "yes",
    ];
    home.ok(&import);
    // Both need 30 bars to get ready, so the test starts on the same day alone and together.
    let quick = "name = \"quick\"\nkind = \"sma_cross\"\norder_qty = \"2\"\nfast = 5\nslow = 30\n";
    home.write("quick.toml", quick);
    let strategies = ["sma-cross", "quick.toml"];
    let test = |strategies: &[&str], source: &[&str]| -> Value {
        let args = [&["--json", "backtest"], strategies, source].concat();
        let args = [&args[..], &["--symbols", "INFY.NS", "--slippage", "fixed"]].concat();
        serde_json::from_str(&home.ok(&args)).unwrap()
    };
    for source in [&["--own-prices"][..], &[]] {
        let mut totals = Vec::new();
        for (settings, list) in [
            ("", PriceList::Usual),
            ("charges = \"zerodha\"\n", PriceList::Zerodha),
        ] {
            home.write("stockwise.toml", settings);
            let costs = list.for_instrument(&id);
            let together = test(&strategies, source);
            for (n, strategy) in strategies.iter().enumerate() {
                let alone = test(&[strategy], source);
                let result = &alone["result"];
                assert_eq!(together["strategies"][n]["result"], *result, "{strategy}");
                let fills: Vec<Fill> = serde_json::from_value(result["fills"].clone()).unwrap();
                assert!(fills.len() > 1, "{strategy}: {result}");
                for f in &fills {
                    let (price, qty) = (f.fill_price, f.fill_qty);
                    let fee = costs.compute_fees(f.side, price, qty, Decimal::ONE, Currency::INR);
                    assert_eq!(f.fee, fee, "{strategy} {source:?} {settings}");
                }
                totals.push(result["total_fees"].clone());
            }
        }
        assert_ne!(totals[..2], totals[2..]);
    }
}

#[test]
fn a_damaged_header_stops_the_backtest() {
    let home = Home::new("header");
    home.write("mine.csv", &csv(0..300));
    let import = ["vault", "import", "KO", "mine.csv", "--split-adjusted"];
    home.ok(&[&import[..], &["yes"]].concat());
    let own = Vault::open(&home.vault().join("own")).unwrap();
    let june = own.list_segments(None).unwrap();
    let june = june.iter().find(|s| s.period == "2023-06").unwrap();
    let file = own.root().join(&june.rel_path);
    let mut bytes = std::fs::read(&file).unwrap();
    // The number of decimals, which the checksum does not cover.
    bytes[5] ^= 1;
    std::fs::write(&file, bytes).unwrap();
    let test = [TEST, &["KO"]].concat();
    let err = home.fails(&test);
    assert!(
        err.contains("2023-06") && err.contains("--replace"),
        "{err}"
    );
    // A test of earlier months does not need that file.
    home.ok(&[&test[..], &["--to", "2023-05-01"]].concat());
}

#[test]
fn the_command_after_an_import_works() {
    let home = Home::new("listing");
    home.write("mine.csv", &csv(0..300));
    for symbol in ["NSE:SUZLON", "KO"] {
        let import = ["vault", "import", symbol, "mine.csv", "--split-adjusted"];
        let said = home.ok(&[&import[..], &["yes"]].concat());
        let command = said
            .lines()
            .find_map(|line| line.strip_prefix("test on them: stockwise "))
            .unwrap();
        assert!(
            command.contains(&format!("--symbols {symbol} ")),
            "{command}"
        );
        home.ok(&command.split(' ').collect::<Vec<_>>());
    }
}

/// The closes that a backtest would read.
fn saved_closes(home: &Home, symbol: &str) -> Vec<Decimal> {
    let own = Vault::open(&home.vault().join("own")).unwrap();
    let id: InstrumentId = symbol.parse().unwrap();
    let bars = own.read_bars(&id, SegmentKind::Bars1d, i64::MIN, i64::MAX);
    bars.unwrap().iter().map(|b| b.close.as_decimal()).collect()
}

#[test]
fn an_interrupted_import_keeps_the_old_prices() {
    let home = Home::new("interrupted");
    home.write("old.csv", &csv(0..90));
    home.write("new.csv", &csv(-5_000..1_000));
    let import = |file, more: &'static str| {
        let args = ["vault", "import", "KO", file, "--split-adjusted", "yes"];
        [&args[..], &[more]].concat()
    };
    home.ok(&import("old.csv", "--json"));
    let old = saved_closes(&home, "KO");
    let mut child = Command::new(env!("CARGO_BIN_EXE_stockwise"))
        .args(import("new.csv", "--replace"))
        .current_dir(&home.0)
        .env("HOME", &home.0)
        .env_remove("STOCKWISE_DATA_DIR")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // It has written some of its 197 months.
    let written = || {
        let folder = home.vault().join("own/segments/AUTO/KO");
        let folders = std::fs::read_dir(folder).into_iter().flatten().flatten();
        let files = folders.flat_map(|f| std::fs::read_dir(f.path()).into_iter().flatten());
        files.count()
    };
    while written() < 20 && child.try_wait().unwrap().is_none() {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    child.kill().unwrap();
    assert!(
        !child.wait().unwrap().success(),
        "it ended before it was stopped"
    );
    assert_eq!(saved_closes(&home, "KO"), old);
    home.ok(&["vault", "verify", "--own"]);

    // The next one works, and nothing of the interrupted one is left.
    home.ok(&import("new.csv", "--replace"));
    assert_eq!(saved_closes(&home, "KO").len(), 6_000);
    home.ok(&import("old.csv", "--replace"));
    assert_eq!(saved_closes(&home, "KO"), old);
    assert_eq!(written(), 3);
}

#[test]
fn two_imports_at_once_are_not_joined() {
    let home = Home::new("two");
    let days = |first: i64, price: i64| {
        let mut text = String::from("date,open,high,low,close,volume\n");
        for day in (first..1_000).step_by(2) {
            text.push_str(&format!(
                "{},{price},{price},{price},{price},1\n",
                date(day)
            ));
        }
        text
    };
    home.write("a.csv", &days(0, 100));
    home.write("b.csv", &days(1, 500));
    let import = |file: &str| {
        let args = ["vault", "import", "KO", file, "--split-adjusted", "yes"];
        home.ok(&[&args[..], &["--replace"]].concat());
    };
    for _ in 0..3 {
        std::thread::scope(|scope| {
            scope.spawn(|| import("a.csv"));
            scope.spawn(|| import("b.csv"));
        });
        let closes = saved_closes(&home, "KO");
        assert_eq!(closes.len(), 500);
        assert!(
            closes.iter().all(|c| *c == closes[0]),
            "two files are mixed"
        );
    }
}

#[test]
fn the_first_buys_of_a_basket_cost_what_its_usual_volume_says() {
    let home = Home::new("basket");
    let symbols = ["AAPL", "MSFT", "JNJ", "KO"];
    // One percent up and down, and few shares a day, so that an order moves the price.
    let mut text = String::from("date,open,high,low,close,volume\n");
    for day in 0..200 {
        let price = 100 + day % 2;
        let row = format!("{price},{price},{price},{price},20000");
        text.push_str(&format!("{},{row}\n", date(day)));
    }
    home.write("mine.csv", &text);
    for symbol in symbols {
        let import = ["vault", "import", symbol, "mine.csv", "--split-adjusted"];
        home.ok(&[&import[..], &["yes"]].concat());
    }
    let limits = "max_order_notional = '10000000'\nmax_position_weight_pct = '100'\n\
                  max_daily_loss = '10000000'\nkill_switch_armed = false\n";
    home.write("stockwise.toml", &format!("[risk]\n{limits}"));
    let first_buy = |name: &str, rule: &str| {
        let file = format!("name = '{name}'\nkind = 'rebalance'\nevery = 'year'\n{rule}");
        home.write("basket.toml", &file);
        let symbols = symbols.join(",");
        let args = ["--json", "backtest", "basket.toml", "--own-prices"];
        let args = [&args[..], &["--symbols", &symbols, "--from", "2023-05-01"]].concat();
        let result: Value = serde_json::from_str(&home.ok(&args)).unwrap();
        let fill = &result["result"]["fills"][0];
        (fill["fill_price"].clone(), fill["fill_qty"].clone())
    };
    let plain = first_buy("plain", "");
    // This one needs earlier days for its average, and its rule always holds.
    let ruled = first_buy("ruled", "hold_if = ['close > sma(5) - 1000']\n");
    assert_eq!(plain, ruled);
}

#[test]
fn a_test_in_sydney_begins_and_ends_on_the_days_asked_for() {
    let home = Home::new("sydney");
    // 2 January 2023 was a Monday. In summer Sydney opens at 23:00 UTC of the day before.
    let mut text = String::from("open_ts_ns,close_ts_ns,open,high,low,close,volume\n");
    for day in (1..85).filter(|day| (day - 1) % 7 < 5) {
        let open = (FIRST_DAY + day) * DAY_NS - DAY_NS / 24;
        let (end, c) = (open + DAY_NS / 4 - 1, close(day));
        text.push_str(&format!("{open},{end},{c},{c},{c},{c},5000\n"));
    }
    home.write("bhp.csv", &text);
    let import = ["vault", "import", "BHP.AX", "bhp.csv", "--split-adjusted"];
    let said = home.ok(&[&import[..], &["yes"]].concat());
    assert!(said.contains("from 2023-01-02 to 2023-03-24"), "{said}");
    // Monday to Friday, four weeks.
    let asked = ["--from", "2023-02-06", "--to", "2023-03-03"];
    let test = [TEST, &["BHP.AX"], &asked].concat();
    let json: Value = serde_json::from_str(&home.ok(&[&["--json"], &test[..]].concat())).unwrap();
    assert_eq!(json["bars"], 20);
    assert_eq!(json["last_bar"], "2023-03-03");
    let text = home.ok(&test);
    assert!(!text.contains("2023-02-05"), "{text}");
}
