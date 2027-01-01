//! Cross-symbol rules in `signal check` (e.g. `close of ^NSEI > sma(200) of ^NSEI`).

use super::*;
use crate::cli::signals::log::keep;
use stockwise_venues::backup::NOT_KEPT;

const MARKET_FILTER: &str = "name = 'filtered'\nkind = 'rules'\nsize = '20%'\n\
    entry = ['close crosses above sma(3)']\n\
    filter = ['close of ^NSEI > sma(5) of ^NSEI']\n\
    exit = [{ any_of = ['close < sma(3)', 'close of ^NSEI < sma(5) of ^NSEI'] }]";

#[test]
fn market_filter_example_and_cross_symbol_rules_load_and_bad_ones_fail() {
    let example =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/strategies/market_filter.toml");
    // The Nix build has no examples.
    if example.exists() {
        let spec = super::super::rule(example.to_str().unwrap()).unwrap();
        assert_eq!(
            spec.reference_symbols().unwrap(),
            vec!["^NSEI".parse().unwrap()]
        );
    }

    let dir = std::env::temp_dir().join(format!("sw-signal-ref-bad-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let bad = dir.join("bad.toml");
    std::fs::write(
        &bad,
        "name='bad'\nkind='rules'\norder_qty='1'\nentry=['close of > 1']\nexit=['close < 1']\n",
    )
    .unwrap();
    assert!(super::super::rule(bad.to_str().unwrap()).is_err());

    let bad_size = dir.join("bad_size.toml");
    std::fs::write(
        &bad_size,
        "name='bad'\nkind='rules'\norder_qty='1'\nentry=['close on 1h of ^NSEI > 1']\nexit=['close < 1']\n",
    )
    .unwrap();
    assert!(super::super::rule(bad_size.to_str().unwrap()).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn market_filter_blocks_entry_allows_when_above_and_exits_on_regime_drop() {
    // Share crosses above sma(3) on the last bar (100 -> 100 -> 90 -> 110).
    let cross_up = [100, 100, 90, 110];
    // Regime below sma(5) blocks entry.
    let vault = TempVault::new("ref-block");
    let bars = [
        ending("RELIANCE.NS", "2026-03-05", &cross_up),
        ending("^NSEI", "2026-03-05", &[100, 100, 100, 100, 80]),
    ];
    let out = rows(
        &Feed::new(NOW, &bars),
        &vault,
        MARKET_FILTER,
        &["RELIANCE.NS"],
    )
    .await;
    let signal = out[0].signal.as_ref().unwrap();
    assert_eq!(signal.answer, Answer::Out);

    // Regime above sma(5) allows entry.
    let vault = TempVault::new("ref-enter");
    let bars = [
        ending("RELIANCE.NS", "2026-03-05", &cross_up),
        ending("^NSEI", "2026-03-05", &[100, 100, 100, 100, 120]),
    ];
    let out = rows(
        &Feed::new(NOW, &bars),
        &vault,
        MARKET_FILTER,
        &["RELIANCE.NS"],
    )
    .await;
    let signal = out[0].signal.as_ref().unwrap();
    assert_eq!(signal.answer, Answer::Enter);

    // Holding share exits when ^NSEI drops below sma(5) even while share stays above sma(3).
    // ^NSEI is above sma(5) when the share crosses up (at 110), then drops below sma(5) on the last bar.
    let vault = TempVault::new("ref-exit");
    let bars = [
        ending("RELIANCE.NS", "2026-03-05", &[100, 90, 110, 112, 115]),
        ending(
            "^NSEI",
            "2026-03-05",
            &[100, 100, 100, 100, 120, 120, 120, 80],
        ),
    ];
    let out = rows(
        &Feed::new(NOW, &bars),
        &vault,
        MARKET_FILTER,
        &["RELIANCE.NS"],
    )
    .await;
    let signal = out[0].signal.as_ref().unwrap();
    assert_eq!(signal.answer, Answer::Exit);
}

#[tokio::test]
async fn failed_reference_update_is_no_answer_even_with_cached_bars() {
    let vault = TempVault::new("ref-stale");
    let bars = [
        ending("RELIANCE.NS", "2026-03-05", &[100, 100, 90, 110]),
        ending("^NSEI", "2026-03-05", &[100, 100, 100, 100, 120]),
    ];
    let mut feed = Feed::new("2026-03-04T12:00:00Z", &bars);
    let before = rows(&feed, &vault, MARKET_FILTER, &["RELIANCE.NS"]).await;
    assert!(before[0].signal.is_ok());

    feed.now_ns = at(NOW);
    feed.down = vec!["^NSEI"];
    let after = rows(&feed, &vault, MARKET_FILTER, &["RELIANCE.NS"]).await;
    let why = after[0].signal.as_ref().unwrap_err();
    assert!(
        why.contains("^NSEI") && why.contains("could not be updated"),
        "{why}"
    );
}

#[tokio::test]
async fn reference_missing_latest_trading_day_gives_no_answer() {
    let vault = TempVault::new("ref-behind");
    let bars = [
        ending("RELIANCE.NS", "2026-03-05", &[100, 100, 90, 110]),
        ending("^NSEI", "2026-03-04", &[100, 100, 100, 100, 120]),
    ];
    let out = rows(
        &Feed::new(NOW, &bars),
        &vault,
        MARKET_FILTER,
        &["RELIANCE.NS"],
    )
    .await;
    let why = out[0].signal.as_ref().unwrap_err();
    assert!(
        why.contains("^NSEI") && why.contains("no price for 5 Mar 2026"),
        "{why}"
    );
}

#[tokio::test]
async fn unknown_or_empty_reference_symbol_gives_no_answer_with_hint() {
    let rule_hdfc = "name = 'hdfc'\nkind = 'rules'\norder_qty = '1'\n\
        entry = ['close of HDFC > 10']\nexit = ['close < 5']";
    let vault = TempVault::new("ref-unknown");
    let bars = [
        ending("INFY.NS", "2026-03-05", &[]),
        ending("^NSEI", "2026-03-05", &[]),
    ];
    let mut feed = Feed::new(NOW, &bars);
    feed.unknown = vec!["HDFC"];
    let out = rows(&feed, &vault, rule_hdfc, &["INFY.NS"]).await;
    let why = out[0].signal.as_ref().unwrap_err();
    assert!(
        why.contains("no prices for HDFC, which the rules look at"),
        "{why}"
    );
    assert!(why.contains("did you mean HDFCBANK.NS"), "{why}");

    let vault = TempVault::new("ref-empty");
    let bars = [ending("RELIANCE.NS", "2026-03-05", &[])];
    let out = rows(
        &Feed::new(NOW, &bars),
        &vault,
        MARKET_FILTER,
        &["RELIANCE.NS"],
    )
    .await;
    let why = out[0].signal.as_ref().unwrap_err();
    assert!(
        why.contains("no prices for ^NSEI, which the rules look at"),
        "{why}"
    );
}

#[tokio::test]
async fn reference_bar_counts_only_after_it_has_ended() {
    // At 12:00 UTC on 5 Mar, India finished 5 Mar but New York has not opened 5 Mar yet.
    let rule_us = "name = 'us_filter'\nkind = 'rules'\nsize = '20%'\n\
        entry = ['close crosses above sma(3)']\n\
        filter = ['close of ^GSPC > sma(5) of ^GSPC']\n\
        exit = ['close < sma(3)']";
    let vault = TempVault::new("ref-tz");
    let mut gspc = ending("^GSPC", "2026-03-05", &[100, 100, 100, 100, 120, 50]);
    // Ensure the 5 Mar ^GSPC bar exists in the feed but closes after RELIANCE.NS's 5 Mar bar.
    assert_eq!(last_day(&gspc), "2026-03-05");
    gspc.sort_by_key(|b| b.open_ts_ns);
    let bars = [
        ending("RELIANCE.NS", "2026-03-05", &[100, 100, 90, 110]),
        ending("^NSEI", "2026-03-05", &[]),
        gspc,
    ];
    // Even after NY's 5 Mar bar settles (22:00 UTC), RELIANCE.NS's 5 Mar bar closed at 10:00 UTC,
    // so it still sees ^GSPC's 4 Mar close (120 > sma(5)), not 5 Mar's crash (50).
    let out = rows(
        &Feed::new("2026-03-05T22:00:00Z", &bars),
        &vault,
        rule_us,
        &["RELIANCE.NS"],
    )
    .await;
    let signal = out[0].signal.as_ref().unwrap();
    assert_eq!(signal.answer, Answer::Enter);

    // And for an American share checked at 21:10 UTC (during the 20-minute settle period after
    // NY close), ^GSPC's unsettled 5 Mar bar is ignored too.
    let vault = TempVault::new("ref-unsettled");
    let bars = [
        ending("AAPL", "2026-03-05", &[100, 100, 90, 110]),
        ending("^GSPC", "2026-03-05", &[100, 100, 100, 100, 120, 50]),
    ];
    let out = rows(
        &Feed::new("2026-03-05T21:10:00Z", &bars),
        &vault,
        rule_us,
        &["AAPL"],
    )
    .await;
    let signal = out[0].signal.as_ref().unwrap();
    assert_eq!(day_of(signal.last_bar.open_ts_ns), "2026-03-04");
    assert_eq!(signal.answer, Answer::Out);
}

#[tokio::test]
async fn short_reference_warmup_adds_warning() {
    let long_filter = "name = 'long_filter'\nkind = 'rules'\nsize = '20%'\n\
        entry = ['close crosses above sma(3)']\n\
        filter = ['close of ^NSEI > sma(50) of ^NSEI']\n\
        exit = ['close < sma(3)']";
    let vault = TempVault::new("ref-warmup");
    let short_nsei = series(&"^NSEI".parse().unwrap(), "2025-12-01", "2026-03-05", &[]);
    let bars = [ending("RELIANCE.NS", "2026-03-05", &[]), short_nsei];
    let out = rows(
        &Feed::new(NOW, &bars),
        &vault,
        long_filter,
        &["RELIANCE.NS"],
    )
    .await;
    let signal = out[0].signal.as_ref().unwrap();
    assert!(
        signal
            .assessment
            .warnings
            .iter()
            .any(|w| w.contains("the rules need 51 bars of ^NSEI")),
        "{:?}",
        signal.assessment.warnings
    );
}

#[tokio::test]
async fn reference_symbol_without_known_currency_still_works() {
    let vix_rule = "name = 'vix'\nkind = 'rules'\nsize = '20%'\n\
        entry = ['close crosses above sma(3)']\n\
        filter = ['close of ^INDIAVIX > 1']\n\
        exit = ['close < sma(3)']";
    let vault = TempVault::new("ref-nocurr");
    let bars = [
        ending("RELIANCE.NS", "2026-03-05", &[100, 100, 90, 110]),
        ending("^NSEI", "2026-03-05", &[]),
        ending("^INDIAVIX", "2026-03-05", &[]),
    ];
    let out = rows(&Feed::new(NOW, &bars), &vault, vix_rule, &["RELIANCE.NS"]).await;
    let signal = out[0].signal.as_ref().unwrap();
    assert_eq!(signal.answer, Answer::Enter);
}

#[tokio::test]
async fn reference_from_massive_is_not_saved_and_preserves_share_source() {
    let vault = TempVault::new("ref-massive-log");
    let bars = [
        ending("RELIANCE.NS", "2026-03-05", &[100, 100, 90, 110]),
        ending("^NSEI", "2026-03-05", &[100, 100, 100, 100, 120]),
    ];
    let mut out = rows(
        &Feed::new(NOW, &bars),
        &vault,
        MARKET_FILTER,
        &["RELIANCE.NS"],
    )
    .await;
    let instead = stockwise_venues::Instead {
        source: "massive".into(),
        symbol: "AUTO:KO".into(),
        instead_of: "yahoo".into(),
        reason: "Yahoo Finance could not be reached".into(),
        last_day: "2026-03-05".into(),
        starts: None,
    };
    out[0].ref_instead.push(instead.clone());
    out[0]
        .signal
        .as_mut()
        .unwrap()
        .assessment
        .warnings
        .push(instead.text());

    let log_file = vault.0.join("signals.db");
    let warning = keep(&mut out, &rule(MARKET_FILTER), &log_file, at(NOW));
    assert!(warning.is_none());
    assert!(!log_file.exists());
    assert_eq!(out[0].saved, Some(Err(NOT_KEPT)));

    let json = output::json(&out, &rule(MARKET_FILTER), midnight(FROM));
    assert_eq!(json["shares"][0]["source"], "yahoo");
    assert_eq!(json["shares"][0]["not_saved"], NOT_KEPT);
    let warnings = json["shares"][0]["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| w == &instead.text()),
        "{warnings:?}"
    );
}

#[tokio::test]
async fn max_positions_rank_by_reference_symbol_is_not_loaded() {
    let ranked = "name = 'ranked'\nkind = 'rules'\nsize = '20%'\n\
        max_positions = 2\nrank_by = 'close / close of ^GSPC'\n\
        entry = ['close crosses above sma(3)']\n\
        exit = ['close < sma(3)']";
    let vault = TempVault::new("ref-rank-ignored");
    let bars = [
        ending("RELIANCE.NS", "2026-03-05", &[100, 100, 90, 110]),
        ending("^NSEI", "2026-03-05", &[]),
    ];
    let mut feed = Feed::new(NOW, &bars);
    feed.down = vec!["^GSPC"];
    let out = rows(&feed, &vault, ranked, &["RELIANCE.NS"]).await;
    let signal = out[0].signal.as_ref().unwrap();
    assert_eq!(signal.answer, Answer::Enter);
}
