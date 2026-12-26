//! Offline company-name hints for symbols typed on the command line.
//!
//! `InstrumentId` parsing is left alone: it also reads stored keys and config.

use anyhow::Context;
use stockwise_types::InstrumentId;
use stockwise_venues::{VenueError, YahooFeed, route_venue};

use super::error::bail_invalid;

/// Names that are no US ticker and have one obvious instrument: Indian large caps
/// (the Nifty 50), index names and a few company names.
const ALIASES: &[(&str, &str)] = &[
    ("ADANIENTERPRISES", "ADANIENT.NS"),
    ("ADANIENT", "ADANIENT.NS"),
    ("ADANIPORTS", "ADANIPORTS.NS"),
    ("AIRTEL", "BHARTIARTL.NS"),
    ("AMAZON", "AMZN"),
    ("APOLLOHOSPITALS", "APOLLOHOSP.NS"),
    ("APOLLOHOSP", "APOLLOHOSP.NS"),
    ("APPLE", "AAPL"),
    ("ASIANPAINTS", "ASIANPAINT.NS"),
    ("ASIANPAINT", "ASIANPAINT.NS"),
    ("AXISBANK", "AXISBANK.NS"),
    ("BAJAJ-AUTO", "BAJAJ-AUTO.NS"),
    ("BAJAJAUTO", "BAJAJ-AUTO.NS"),
    ("BAJAJFINANCE", "BAJFINANCE.NS"),
    ("BAJAJFINSERV", "BAJAJFINSV.NS"),
    ("BAJAJFINSV", "BAJAJFINSV.NS"),
    ("BAJFINANCE", "BAJFINANCE.NS"),
    ("BANKNIFTY", "^NSEBANK"),
    ("BEL", "BEL.NS"),
    ("BHARATELECTRONICS", "BEL.NS"),
    ("BHARTIAIRTEL", "BHARTIARTL.NS"),
    ("BHARTIARTL", "BHARTIARTL.NS"),
    ("BITCOIN", "BTC-USD"),
    ("CIPLA", "CIPLA.NS"),
    ("COALINDIA", "COALINDIA.NS"),
    ("DOGECOIN", "DOGE-USD"),
    ("DOWJONES", "^DJI"),
    ("DRREDDY", "DRREDDY.NS"),
    ("EICHERMOT", "EICHERMOT.NS"),
    ("EICHERMOTORS", "EICHERMOT.NS"),
    ("ETERNAL", "ETERNAL.NS"),
    ("ETHEREUM", "ETH-USD"),
    ("FACEBOOK", "META"),
    ("GRASIM", "GRASIM.NS"),
    ("HCLTECH", "HCLTECH.NS"),
    ("HCLTECHNOLOGIES", "HCLTECH.NS"),
    ("HDFCBANK", "HDFCBANK.NS"),
    ("HDFCLIFE", "HDFCLIFE.NS"),
    ("HINDALCO", "HINDALCO.NS"),
    ("HINDUNILVR", "HINDUNILVR.NS"),
    ("HINDUSTANUNILEVER", "HINDUNILVR.NS"),
    ("ICICIBANK", "ICICIBANK.NS"),
    ("INDIGO", "INDIGO.NS"),
    ("INTERGLOBEAVIATION", "INDIGO.NS"),
    ("INFOSYS", "INFY.NS"),
    ("ITC", "ITC.NS"),
    ("JIOFIN", "JIOFIN.NS"),
    ("JIOFINANCIAL", "JIOFIN.NS"),
    ("JSWSTEEL", "JSWSTEEL.NS"),
    ("KOTAKBANK", "KOTAKBANK.NS"),
    ("KOTAKMAHINDRABANK", "KOTAKBANK.NS"),
    ("L&T", "LT.NS"),
    ("LARSEN&TOUBRO", "LT.NS"),
    ("LARSENANDTOUBRO", "LT.NS"),
    ("LT", "LT.NS"),
    ("M&M", "M&M.NS"),
    ("MAHINDRA&MAHINDRA", "M&M.NS"),
    ("MAHINDRAANDMAHINDRA", "M&M.NS"),
    ("MARUTI", "MARUTI.NS"),
    ("MARUTISUZUKI", "MARUTI.NS"),
    ("MAXHEALTH", "MAXHEALTH.NS"),
    ("MICROSOFT", "MSFT"),
    ("NASDAQ", "^IXIC"),
    ("NESTLEIND", "NESTLEIND.NS"),
    ("NESTLEINDIA", "NESTLEIND.NS"),
    ("NETFLIX", "NFLX"),
    ("NIFTY", "^NSEI"),
    ("NIFTY50", "^NSEI"),
    ("NTPC", "NTPC.NS"),
    ("NVIDIA", "NVDA"),
    ("ONGC", "ONGC.NS"),
    ("POWERGRID", "POWERGRID.NS"),
    ("SBILIFE", "SBILIFE.NS"),
    ("SBIN", "SBIN.NS"),
    ("RELIANCEINDUSTRIES", "RELIANCE.NS"),
    ("S&P500", "^GSPC"),
    ("SENSEX", "^BSESN"),
    ("SHRIRAMFIN", "SHRIRAMFIN.NS"),
    ("SHRIRAMFINANCE", "SHRIRAMFIN.NS"),
    ("SOLANA", "SOL-USD"),
    ("SP500", "^GSPC"),
    ("SPX", "^GSPC"),
    ("SUNPHARMA", "SUNPHARMA.NS"),
    ("STATEBANKOFINDIA", "SBIN.NS"),
    ("TATACONSULTANCYSERVICES", "TCS.NS"),
    ("TATACONSUM", "TATACONSUM.NS"),
    ("TATACONSUMERPRODUCTS", "TATACONSUM.NS"),
    ("TATASTEEL", "TATASTEEL.NS"),
    ("TCS", "TCS.NS"),
    ("TECHM", "TECHM.NS"),
    ("TECHMAHINDRA", "TECHM.NS"),
    ("TESLA", "TSLA"),
    ("TITAN", "TITAN.NS"),
    ("TITANCOMPANY", "TITAN.NS"),
    ("TMPV", "TMPV.NS"),
    ("TRENT", "TRENT.NS"),
    ("ULTRACEMCO", "ULTRACEMCO.NS"),
    ("ULTRATECHCEMENT", "ULTRACEMCO.NS"),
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

/// Every ticker the tables can produce, for shell completion.
pub(super) fn known_tickers() -> impl Iterator<Item = &'static str> {
    ALIASES.iter().map(|&(_, ticker)| ticker)
}

/// Keys carry no spaces, so `State Bank of India` finds `STATEBANKOFINDIA`.
fn find(table: &[(&str, &'static str)], name: &str) -> Option<&'static str> {
    let name: String = name.split_whitespace().collect();
    table
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(&name))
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

/// [`resolve`], then parse. A name with spaces that is no single instrument is refused
/// with the choice, or with what to type instead.
pub fn parse(raw: &str) -> anyhow::Result<InstrumentId> {
    let resolved = resolve(raw);
    if resolved.trim().contains(char::is_whitespace) {
        match find(AMBIGUOUS, &resolved) {
            Some(tickers) => {
                bail_invalid!("`{}` could be {tickers}; type the one you mean", raw.trim())
            }
            None => bail_invalid!(
                "`{}` is not a name StockWise knows; type the ticker, such as AAPL or INFY.NS",
                raw.trim()
            ),
        }
    }
    resolved
        .parse()
        .with_context(|| format!("invalid symbol `{raw}`"))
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
        .filter(|tickers| tickers.parse::<InstrumentId>().ok().as_ref() != Some(id))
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

/// [`plain_error`], but for a symbol that the venue does not have and the tables do
/// not know, one short search offers up to three matches or says that it failed.
pub async fn searched_error(feed: &YahooFeed, id: &InstrumentId, err: &VenueError) -> String {
    let plain = plain_error(id, err);
    if !worth_a_search(id, err) {
        return plain;
    }
    let symbol = id.symbol();
    let query = symbol
        .strip_suffix(".NS")
        .or_else(|| symbol.strip_suffix(".BO"))
        .unwrap_or(symbol);
    match search_matches(feed, query, Some(id)).await {
        Ok(Some(matches)) => {
            format!("no instrument called `{symbol}` was found (did you mean {matches}?)")
        }
        Ok(None) => plain,
        Err(_) => format!("{plain}. {SEARCH_FAILED}"),
    }
}

/// Whether Yahoo lacks `id` and the tables have no hint for it.
pub fn worth_a_search(id: &InstrumentId, err: &VenueError) -> bool {
    matches!(err, VenueError::NotFound(_))
        && not_found_hint(id, err).is_empty()
        && route_venue(id) == "yahoo"
}

const SEARCH_FAILED: &str = "The search for similar names got no usable answer; try again";

/// Up to three `SYMBOL (name)` matches for `query`, leaving out `typed` under any of its names;
/// `None` when there are no others.
async fn search_matches(
    feed: &YahooFeed,
    query: &str,
    typed: Option<&InstrumentId>,
) -> Result<Option<String>, VenueError> {
    let matches: Vec<String> = feed
        .search(query)
        .await?
        .into_iter()
        .filter(|(found, _)| {
            let found = found.parse::<InstrumentId>();
            found.is_ok_and(|found| Some(&found) != typed)
        })
        .take(3)
        .map(|(found, name)| format!("{found} ({name})"))
        .collect();
    Ok((!matches.is_empty()).then(|| matches.join(", ")))
}

/// The first name with spaces that the tables do not know. It can never be quoted.
pub fn unknown_name(typed: &[String]) -> Option<&str> {
    typed.iter().map(|name| name.trim()).find(|name| {
        name.contains(char::is_whitespace)
            && !name.contains(':')
            && find(ALIASES, name)
                .or_else(|| find(AMBIGUOUS, name))
                .is_none()
    })
}

/// For `watch` only: refuse an [`unknown_name`] with matches from one search. If there are none,
/// [`parse`] refuses it.
pub async fn offer_matches(feed: &YahooFeed, name: &str) -> anyhow::Result<()> {
    match search_matches(feed, name, None).await {
        Ok(Some(matches)) => bail_invalid!("`{name}` is not a ticker (did you mean {matches}?)"),
        Ok(None) => Ok(()),
        Err(_) => bail_invalid!("`{name}` is not a ticker. {SEARCH_FAILED}, or type the ticker"),
    }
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
        assert!(refuse_for_order("APPLE").is_err());
    }

    #[tokio::test]
    async fn priced_dry_run_order_refuses_an_unknown_prefix() {
        let cfg = crate::cli::config::WorkspaceConfig::default();
        let err = crate::cli::paper::order(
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
    async fn orders_and_run_refuse_what_no_feed_can_name_a_currency_for() {
        let cfg = crate::cli::config::WorkspaceConfig::default();
        for dry_run in [true, false] {
            let err = crate::cli::paper::order(
                &cfg,
                stockwise_types::Side::Buy,
                "^FTSE",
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
        let err = crate::cli::run::paper(
            &cfg,
            None,
            "sma_cross",
            &["GC=F".to_string()],
            None,
            "1d",
            false,
            crate::cli::OutputFormat::Json,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("quote currency"), "{err}");
        let err = crate::cli::run::paper(
            &cfg,
            None,
            "sma_cross",
            &["TEVA.TA".to_string()],
            None,
            "1d",
            false,
            crate::cli::OutputFormat::Json,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("days and hours"), "{err}");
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
    fn names_with_spaces_reach_one_share_or_offer_a_choice() {
        for (typed, want) in [
            ("State Bank of India", "SBIN.NS"),
            ("Larsen & Toubro", "LT.NS"),
            ("L&T", "LT.NS"),
            ("hdfc  bank", "HDFCBANK.NS"),
            ("Tata Consultancy Services", "TCS.NS"),
        ] {
            assert_eq!(parse(typed).unwrap().symbol(), want);
            let refused = refuse_for_order(typed).unwrap_err().to_string();
            assert!(refused.contains(want), "{refused}");
        }
        for unclear in [
            parse("Tata Motors").unwrap_err(),
            refuse_for_order("Tata Motors").unwrap_err(),
        ] {
            let text = unclear.to_string();
            assert!(
                text.contains("TMPV.NS") && text.contains("TMCV.NS"),
                "{text}"
            );
        }
        assert!(parse("Zee Entertainment").is_err());
        assert_eq!(resolve("MM"), "MM");
    }

    /// Answers one request with `body`; the listener shows whether anything called.
    fn server(body: &'static str) -> (YahooFeed, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let feed =
            YahooFeed::with_base_url(format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 4096]).unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        (feed, thread)
    }

    #[tokio::test]
    async fn an_unknown_symbol_offers_three_search_matches() {
        let (feed, thread) = server(
            r#"{"quotes":[
                {"symbol":"SUZLON.NS","shortname":"Suzlon Energy","quoteType":"EQUITY"},
                {"symbol":"SUZLON","shortname":"typed","quoteType":"EQUITY"},
                {"symbol":"SUZLON.BO","shortname":"Suzlon Energy","quoteType":"EQUITY"},
                {"symbol":"A.NS","shortname":"A","quoteType":"EQUITY"},
                {"symbol":"B.NS","shortname":"B","quoteType":"EQUITY"}]}"#,
        );
        let missing = VenueError::NotFound("404".into());
        let text = searched_error(&feed, &"SUZLON".parse().unwrap(), &missing).await;
        thread.join().unwrap();
        assert!(
            text.ends_with(
                "(did you mean SUZLON.NS (Suzlon Energy), SUZLON.BO (Suzlon Energy), A.NS (A)?)"
            ),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_search_does_not_offer_another_name_of_what_was_typed() {
        let (feed, thread) = server(
            r#"{"quotes":[
                {"symbol":"SUZLON.NS","shortname":"typed","quoteType":"EQUITY"},
                {"symbol":"SUZLON.BO","shortname":"Suzlon Energy","quoteType":"EQUITY"}]}"#,
        );
        let missing = VenueError::NotFound("404".into());
        let text = searched_error(&feed, &"NSE:SUZLON".parse().unwrap(), &missing).await;
        thread.join().unwrap();
        assert!(
            text.ends_with("(did you mean SUZLON.BO (Suzlon Energy)?)"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn search_runs_only_for_unknown_symbols_and_may_fail() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let feed =
            YahooFeed::with_base_url(format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let id = |s: &str| s.parse::<InstrumentId>().unwrap();
        let missing = VenueError::NotFound("404".into());
        assert!(worth_a_search(&id("ZZZZ"), &missing));
        assert!(!worth_a_search(&id("APPLE.NS"), &missing));
        for (typed, err) in [
            ("ZZZZ", VenueError::Timeout("yahoo".into())),
            ("NSE:HDFC", VenueError::NotFound("404".into())),
        ] {
            assert_eq!(
                searched_error(&feed, &id(typed), &err).await,
                plain_error(&id(typed), &err)
            );
        }
        assert!(listener.accept().is_err(), "nothing was searched");

        let (broken, thread) = server("not json");
        assert_eq!(
            searched_error(&broken, &id("ZZZZ"), &missing).await,
            format!("{}. {SEARCH_FAILED}", plain_error(&id("ZZZZ"), &missing))
        );
        thread.join().unwrap();

        let (empty, thread) = server(r#"{"quotes":[]}"#);
        assert_eq!(
            searched_error(&empty, &id("ZZZZ"), &missing).await,
            plain_error(&id("ZZZZ"), &missing)
        );
        thread.join().unwrap();
    }

    #[tokio::test]
    async fn an_unknown_name_with_spaces_is_refused_with_matches() {
        let names = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let typed = names(&["AAPL", "Zee Entertainment"]);
        let name = unknown_name(&typed).unwrap();
        assert_eq!(name, "Zee Entertainment");
        let known = names(&["State Bank of India", "Tata Motors", "SUZLON"]);
        assert_eq!(unknown_name(&known), None);

        let (feed, thread) = server(
            r#"{"quotes":[{"symbol":"ZEEL.NS","shortname":"Zee Entertainment","quoteType":"EQUITY"}]}"#,
        );
        let err = offer_matches(&feed, name).await.unwrap_err();
        thread.join().unwrap();
        assert!(
            err.to_string()
                .contains("(did you mean ZEEL.NS (Zee Entertainment)?)"),
            "{err}"
        );
        assert!(
            crate::cli::error::json_error(&err)
                .to_string()
                .contains("invalid_input")
        );

        let (broken, thread) = server("not json");
        let err = offer_matches(&broken, name).await.unwrap_err().to_string();
        assert!(err.contains(SEARCH_FAILED), "{err}");
        thread.join().unwrap();

        let (empty, thread) = server(r#"{"quotes":[]}"#);
        assert!(offer_matches(&empty, name).await.is_ok());
        thread.join().unwrap();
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
