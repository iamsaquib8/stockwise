//! Offline company-name hints for symbols typed on the command line.
//!
//! `InstrumentId` parsing is left alone: it also reads stored keys and config.

use stockwise_types::InstrumentId;
use stockwise_venues::VenueError;

use super::error::bail_invalid;

/// Names that are no US ticker and have one obvious instrument: Indian large caps
/// (the Nifty 50), index names and a few company names.
const ALIASES: &[(&str, &str)] = &[
    ("ADANIENT", "ADANIENT.NS"),
    ("ADANIPORTS", "ADANIPORTS.NS"),
    ("AIRTEL", "BHARTIARTL.NS"),
    ("AMAZON", "AMZN"),
    ("APOLLOHOSP", "APOLLOHOSP.NS"),
    ("APPLE", "AAPL"),
    ("ASIANPAINT", "ASIANPAINT.NS"),
    ("AXISBANK", "AXISBANK.NS"),
    ("BAJAJ-AUTO", "BAJAJ-AUTO.NS"),
    ("BAJAJFINSV", "BAJAJFINSV.NS"),
    ("BAJFINANCE", "BAJFINANCE.NS"),
    ("BANKNIFTY", "^NSEBANK"),
    ("BEL", "BEL.NS"),
    ("BHARTIARTL", "BHARTIARTL.NS"),
    ("BITCOIN", "BTC-USD"),
    ("CIPLA", "CIPLA.NS"),
    ("COALINDIA", "COALINDIA.NS"),
    ("DOGECOIN", "DOGE-USD"),
    ("DOWJONES", "^DJI"),
    ("DRREDDY", "DRREDDY.NS"),
    ("EICHERMOT", "EICHERMOT.NS"),
    ("ETERNAL", "ETERNAL.NS"),
    ("ETHEREUM", "ETH-USD"),
    ("FACEBOOK", "META"),
    ("GRASIM", "GRASIM.NS"),
    ("HCLTECH", "HCLTECH.NS"),
    ("HDFCBANK", "HDFCBANK.NS"),
    ("HDFCLIFE", "HDFCLIFE.NS"),
    ("HINDALCO", "HINDALCO.NS"),
    ("HINDUNILVR", "HINDUNILVR.NS"),
    ("ICICIBANK", "ICICIBANK.NS"),
    ("INDIGO", "INDIGO.NS"),
    ("INFOSYS", "INFY.NS"),
    ("ITC", "ITC.NS"),
    ("JIOFIN", "JIOFIN.NS"),
    ("JSWSTEEL", "JSWSTEEL.NS"),
    ("KOTAKBANK", "KOTAKBANK.NS"),
    ("LT", "LT.NS"),
    ("M&M", "M&M.NS"),
    ("MARUTI", "MARUTI.NS"),
    ("MAXHEALTH", "MAXHEALTH.NS"),
    ("MICROSOFT", "MSFT"),
    ("NASDAQ", "^IXIC"),
    ("NESTLEIND", "NESTLEIND.NS"),
    ("NETFLIX", "NFLX"),
    ("NIFTY", "^NSEI"),
    ("NIFTY50", "^NSEI"),
    ("NTPC", "NTPC.NS"),
    ("NVIDIA", "NVDA"),
    ("ONGC", "ONGC.NS"),
    ("POWERGRID", "POWERGRID.NS"),
    ("SBILIFE", "SBILIFE.NS"),
    ("SBIN", "SBIN.NS"),
    ("SENSEX", "^BSESN"),
    ("SHRIRAMFIN", "SHRIRAMFIN.NS"),
    ("SOLANA", "SOL-USD"),
    ("SP500", "^GSPC"),
    ("SPX", "^GSPC"),
    ("SUNPHARMA", "SUNPHARMA.NS"),
    ("TATACONSUM", "TATACONSUM.NS"),
    ("TATASTEEL", "TATASTEEL.NS"),
    ("TCS", "TCS.NS"),
    ("TECHM", "TECHM.NS"),
    ("TESLA", "TSLA"),
    ("TITAN", "TITAN.NS"),
    ("TMPV", "TMPV.NS"),
    ("TRENT", "TRENT.NS"),
    ("ULTRACEMCO", "ULTRACEMCO.NS"),
    ("WIPRO", "WIPRO.NS"),
    ("ZOMATO", "ETERNAL.NS"),
];

/// Names that could mean more than one instrument: suggested, never substituted.
const AMBIGUOUS: &[(&str, &str)] = &[
    ("ALPHABET", "GOOGL or GOOG"),
    ("GOOGLE", "GOOGL or GOOG"),
    ("HDFC", "HDFCBANK.NS, HDFCLIFE.NS or HDFCAMC.NS"),
    ("ICICI", "ICICIBANK.NS, ICICIPRULI.NS or ICICIGI.NS"),
    ("RELIANCE", "RELIANCE.NS, RPOWER.NS or RS"),
    ("TATAMOTORS", "TMPV.NS (passenger) or TMCV.NS (commercial)"),
];

/// Real US tickers that are often typed meaning something else: hinted, and still usable.
const LISTED: &[(&str, &str)] = &[
    ("BTC", "BTC-USD"),
    ("DOW", "^DJI (the Dow Jones index)"),
    ("ETH", "ETH-USD"),
    ("HAL", "HAL.NS"),
    ("INFY", "INFY.NS"),
    ("SBI", "SBIN.NS"),
];

fn find(table: &[(&str, &'static str)], name: &str) -> Option<&'static str> {
    table
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name.trim()))
        .map(|&(_, value)| value)
}

/// Replace a bare company name with its ticker, saying so on stderr. A `VENUE:` prefix
/// or anything not in the tables comes back unchanged.
pub fn resolve(raw: &str) -> String {
    if let Some(ticker) = find(ALIASES, raw) {
        eprintln!("note: using {ticker} for `{}`", raw.trim());
        return ticker.to_string();
    }
    note_listed(raw);
    raw.to_string()
}

/// Say what else a real US ticker is often typed to mean. It stays as typed.
pub fn note_listed(raw: &str) {
    if let Some(other) = find(LISTED, raw) {
        eprintln!(
            "note: using the US listing `{}`; did you mean {other}?",
            raw.trim().to_ascii_uppercase()
        );
    }
}

/// Orders never guess: a company name is refused with the ticker to type instead.
pub fn refuse_for_order(raw: &str) -> anyhow::Result<()> {
    if let Some(tickers) = find(ALIASES, raw).or_else(|| find(AMBIGUOUS, raw)) {
        bail_invalid!(
            "`{}` is not a ticker; did you mean {tickers}? Orders need the exact symbol",
            raw.trim()
        );
    }
    Ok(())
}

/// ` (did you mean ...?)` for a symbol the venue does not have, else empty.
pub fn not_found_hint(id: &InstrumentId, err: &VenueError) -> String {
    if !matches!(err, VenueError::NotFound(_)) {
        return String::new();
    }
    let symbol = id.symbol();
    let name = symbol
        .strip_suffix(".NS")
        .or_else(|| symbol.strip_suffix(".BO"))
        .unwrap_or(symbol);
    [ALIASES, AMBIGUOUS, LISTED]
        .into_iter()
        .find_map(|table| find(table, name))
        .filter(|tickers| *tickers != symbol)
        .map(|tickers| format!(" (did you mean {tickers}?)"))
        .unwrap_or_default()
}

/// Why `id` has no quote, in one plain sentence. The venue's raw reply stays in the
/// `--json` error object.
pub fn plain_error(id: &InstrumentId, err: &VenueError) -> String {
    let hint = not_found_hint(id, err);
    if !matches!(err, VenueError::NotFound(_)) {
        return format!("{id}: {err}");
    }
    let symbol = id.symbol();
    let advice = if hint.is_empty() {
        ". Check the ticker; Indian shares end in .NS or .BO, such as INFY.NS"
    } else {
        ""
    };
    format!("no instrument called `{symbol}` was found{hint}{advice}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_bare_unambiguous_names_are_replaced() {
        assert_eq!(resolve(" infosys "), "INFY.NS");
        assert_eq!(resolve("Apple"), "AAPL");
        assert_eq!(resolve("BITCOIN"), "BTC-USD");
        for kept in [
            "AAPL",
            "SBI",
            "HDFC",
            "TATAMOTORS",
            "RELIANCE",
            "NSE:INFOSYS",
            "BTC-USD",
            "^NSEI",
        ] {
            assert_eq!(resolve(kept), kept);
        }
    }

    #[test]
    fn index_and_indian_names_never_reach_another_instrument() {
        for (typed, want) in [
            ("tcs", "TCS.NS"),
            ("Nifty", "^NSEI"),
            ("BANKNIFTY", "^NSEBANK"),
            ("sensex", "^BSESN"),
            ("SPX", "^GSPC"),
            ("NASDAQ", "^IXIC"),
            ("m&m", "M&M.NS"),
        ] {
            assert_eq!(resolve(typed), want);
            assert!(refuse_for_order(typed).is_err(), "{typed}");
        }
        for listed in ["BTC", "ETH", "DOW", "INFY", "HAL"] {
            assert_eq!(resolve(listed), listed);
            assert!(find(LISTED, listed).is_some() && refuse_for_order(listed).is_ok());
        }
        for (name, ticker) in ALIASES {
            assert!(find(LISTED, name).is_none() && find(AMBIGUOUS, name).is_none());
            assert!(ticker.parse::<InstrumentId>().is_ok(), "{ticker}");
        }
        let missing = VenueError::NotFound("404".into());
        assert_eq!(not_found_hint(&"ITC.NS".parse().unwrap(), &missing), "");
    }

    #[test]
    fn orders_refuse_names_and_accept_tickers() {
        for (name, want) in [("apple", "AAPL"), ("HDFC", "HDFCBANK.NS")] {
            let err = refuse_for_order(name).unwrap_err().to_string();
            assert!(err.contains(want), "{err}");
        }
        for ticker in ["SBI", "AAPL", "SBIN.NS", "NSE:RELIANCE"] {
            assert!(refuse_for_order(ticker).is_ok(), "{ticker}");
        }
        let cfg = crate::cli::config::WorkspaceConfig::default();
        assert!(
            crate::cli::validate_order_preview(&cfg, "buy", "APPLE", "1", Some("150")).is_err()
        );
    }

    #[tokio::test]
    async fn priced_dry_run_order_refuses_an_unknown_prefix() {
        let cfg = crate::cli::config::WorkspaceConfig::default();
        let err = crate::cli::runtime::run_paper_order(
            &cfg,
            stockwise_types::Side::Buy,
            "KRAKEN:BTC-USD",
            "1",
            Some("100"),
            true,
            false,
            crate::cli::OutputFormat::Json,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("unknown exchange prefix"), "{err}");
    }

    #[tokio::test]
    async fn orders_and_run_refuse_an_unknown_quote_currency() {
        let cfg = crate::cli::config::WorkspaceConfig::default();
        for dry_run in [true, false] {
            let err = crate::cli::runtime::run_paper_order(
                &cfg,
                stockwise_types::Side::Buy,
                "0700.HK",
                "1",
                Some("100"),
                dry_run,
                false,
                crate::cli::OutputFormat::Json,
            )
            .await
            .unwrap_err();
            assert!(err.to_string().contains("quote currency"), "{err}");
        }
        let err = crate::cli::runtime::run_live_or_paper(
            &cfg,
            "sma_cross",
            &["LON:VWRL".to_string()],
            false,
            false,
            crate::cli::OutputFormat::Json,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("quote currency"), "{err}");
    }

    #[test]
    fn a_missing_symbol_is_one_plain_sentence() {
        let id: InstrumentId = "ZZZZ".parse().unwrap();
        let raw = VenueError::NotFound("yahoo: HTTP 404 {\"chart\":null}".into());
        let text = plain_error(&id, &raw);
        assert!(text.contains("`ZZZZ`") && text.contains(".NS"), "{text}");
        assert!(!text.contains('{') && !text.contains("HTTP"), "{text}");
        let down = VenueError::Timeout("yahoo".into());
        assert!(plain_error(&id, &down).contains("yahoo"));
    }

    #[test]
    fn hint_is_only_for_missing_symbols() {
        let id = |s: &str| s.parse::<InstrumentId>().unwrap();
        let missing = VenueError::NotFound("404".into());
        assert_eq!(
            not_found_hint(&id("NSE:HDFC"), &missing),
            " (did you mean HDFCBANK.NS, HDFCLIFE.NS or HDFCAMC.NS?)"
        );
        assert!(not_found_hint(&id("SBI.NS"), &missing).contains("SBIN.NS"));
        assert_eq!(not_found_hint(&id("ZZZZ"), &missing), "");
        assert_eq!(
            not_found_hint(&id("HDFC"), &VenueError::Timeout("yahoo".into())),
            ""
        );
    }
}
