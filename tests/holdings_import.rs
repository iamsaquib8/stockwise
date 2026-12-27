//! Real holdings from a broker's file: shown, saved after a yes, and counted. Offline, made-up data.
#![cfg(unix)]

use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Output};

const FILE: &str = "\
Name,A PERSON,,
Unique Client Code,0000000000,,
Holdings statement for stocks as on 20-10-2026,,,
Stock Name,ISIN,Quantity,Average buy price
ASIAN PAINTS LIMITED,INE021A01026,100,\"2,410.04\"
MADE UP LIMITED,INE000A00005,5,10
";

/// Symbols given by hand, so that Yahoo is not asked.
const MATCHES: [&str; 4] = [
    "--match",
    "INE021A01026=ASIANPAINT.NS",
    "--match",
    "INE000A00005=MADEUP.BO",
];

struct Home(PathBuf);

impl Home {
    fn new(tag: &str) -> Self {
        let name = format!("stockwise-import-{tag}-{}", std::process::id());
        let home = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("work")).unwrap();
        std::fs::write(home.join("work/holdings.csv"), FILE).unwrap();
        Self(home)
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stockwise"));
        for name in ["HTTP_PROXY", "ALL_PROXY", "NO_PROXY"] {
            command
                .env_remove(name)
                .env_remove(name.to_ascii_lowercase());
        }
        command
            .args(args)
            .current_dir(self.0.join("work"))
            .env("HOME", &self.0)
            .env_remove("STOCKWISE_DATA_DIR")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_CACHE_HOME")
            // Nothing may reach the internet.
            .env_remove("https_proxy")
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    }

    fn import(&self, more: &[&str]) -> Output {
        let start = ["holdings", "import", "holdings.csv", "--broker", "groww"];
        self.run(&[&start, &MATCHES[..], more].concat())
    }

    fn saved(&self) -> PathBuf {
        let settings = if cfg!(target_os = "macos") {
            "Library/Application Support"
        } else {
            ".config"
        };
        self.0.join(settings).join("stockwise/holdings/groww.json")
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn text(out: &Output) -> String {
    let both = [out.stdout.as_slice(), &out.stderr].concat();
    String::from_utf8(both).unwrap()
}

#[test]
fn an_import_is_saved_only_after_a_yes_and_never_in_the_current_folder() {
    let home = Home::new("yes");
    let shown = home.import(&[]);
    assert!(shown.status.success(), "{}", text(&shown));
    assert!(
        text(&shown).contains("Nothing was saved"),
        "{}",
        text(&shown)
    );
    assert!(!home.saved().exists());

    let saved = home.import(&["--yes"]);
    assert!(text(&saved).contains("Saved in "), "{}", text(&saved));
    let body = std::fs::read_to_string(home.saved()).unwrap();
    for out in [text(&shown), text(&saved), body] {
        assert!(!out.contains("PERSON") && !out.contains("0000000000"));
    }
    let again = home.import(&["--yes"]);
    assert!(text(&again).contains("Nothing changed"), "{}", text(&again));
    let left = std::fs::read_dir(home.0.join("work")).unwrap().count();
    assert_eq!(left, 1, "only the broker's file");
}

#[test]
fn json_says_whether_it_was_saved() {
    let home = Home::new("json");
    for (more, saved) in [(&["--json"][..], false), (&["--json", "--yes"], true)] {
        let out = home.import(more);
        let out: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(out["saved"], saved);
        assert_eq!(out["as_of"], "2026-10-20");
        assert_eq!(out["holdings"][0]["symbol"], "ASIANPAINT.NS");
        assert_eq!(out["holdings"][0]["average_price"], "2410.04");
    }
}

#[test]
fn every_view_of_the_holdings_has_the_imported_ones() {
    let home = Home::new("views");
    assert!(home.import(&["--yes"]).status.success());
    let page = home.run(&["dashboard", "--json"]);
    assert!(text(&page).contains("ASIANPAINT.NS"), "{}", text(&page));
    // Offline there are no prices, and the error names what was asked for.
    for args in [&["watch", "--portfolio"][..], &["statusbar", "--portfolio"]] {
        let out = text(&home.run(args));
        assert!(out.contains("MADEUP.BO"), "{args:?}: {out}");
    }
}

#[test]
fn a_bad_row_and_an_unanswered_search_save_nothing() {
    let home = Home::new("bad");
    let path = home.0.join("work/holdings.csv");
    std::fs::write(&path, FILE.replace(",5,10", ",five,10")).unwrap();
    let bad = home.import(&["--yes"]);
    assert!(
        !bad.status.success() && text(&bad).contains("row 6: "),
        "{}",
        text(&bad)
    );

    std::fs::write(&path, FILE).unwrap();
    let args = [
        "holdings",
        "import",
        "holdings.csv",
        "--broker",
        "groww",
        "--yes",
    ];
    let offline = home.run(&args);
    assert!(!offline.status.success());
    assert!(
        text(&offline).contains("nothing was imported"),
        "{}",
        text(&offline)
    );
    assert!(!home.saved().exists());
}

const ORDERS: &str = "\
Name,A PERSON,,,,,,,,
Order history for stocks from 01-01-2026 to 31-03-2026,,,,,,,,,
Stock name,Symbol,ISIN,Type,Quantity,Value,Exchange,Exchange Order Id,Execution date and time,Order status
ASIAN PAINTS LIMITED,ASIANPAINT,INE021A01026,BUY,10,24100.5,NSE,1100000000000001,16-03-2026 10:15 AM,Executed
";

#[test]
fn dated_trades_are_saved_once_next_to_the_holdings() {
    let home = Home::new("trades");
    std::fs::write(home.0.join("work/orders.csv"), ORDERS).unwrap();
    let args = ["holdings", "trades", "orders.csv", "--broker", "groww"];
    let path = home.saved().with_file_name("groww-trades.json");
    let shown = text(&home.run(&args));
    assert!(
        shown.contains("Nothing was saved") && !path.exists(),
        "{shown}"
    );

    let yes = [&args[..], &["--yes", "--json"]].concat();
    for added in [1, 0] {
        let out: Value = serde_json::from_slice(&home.run(&yes).stdout).unwrap();
        assert_eq!(
            (&out["added"], &out["saved"]),
            (&added.into(), &true.into())
        );
        assert_eq!(out["trades"][0]["charges"], Value::Null);
    }
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(!saved.contains("PERSON"));
    let saved: Value = serde_json::from_str(&saved).unwrap();
    assert_eq!(saved["trades"].as_array().unwrap().len(), 1);

    // Offline, a comparison says what it could not find out.
    assert!(home.import(&["--yes"]).status.success());
    let compared = text(&home.run(&args));
    assert!(compared.contains("splits are not known"), "{compared}");
    assert!(
        compared.contains("MADEUP.BO: 0 from trades, 5 in holdings"),
        "{compared}"
    );
}
