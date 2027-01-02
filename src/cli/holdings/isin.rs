//! From the ISIN in a broker's file to the symbol prices are found under.
//!
//! Yahoo's search is asked for each ISIN once; nothing else of the file is sent. A match is
//! remembered. One that is not certain is left out with the reason, never guessed.

use super::{alone, read_json, write_json};
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::path::Path;
use stockwise_types::InstrumentId;
use stockwise_venues::{IndianListing, VenueError, YahooFeed};

/// The symbol of each ISIN, or why there is none.
pub(super) type Symbols = BTreeMap<String, Result<String, String>>;

/// `INE021A01026=ASIANPAINT.NS` as typed by the user.
pub(in crate::cli) fn parse_match(typed: &str) -> Result<(String, String), String> {
    let (isin, symbol) = typed
        .split_once('=')
        .ok_or("write it as ISIN=SYMBOL, such as INE021A01026=ASIANPAINT.NS")?;
    let isin = isin.trim().to_ascii_uppercase();
    if !super::groww::is_isin(&isin) {
        return Err(format!("`{isin}` is not an ISIN"));
    }
    let id: InstrumentId = symbol.parse().map_err(|e| format!("{e}"))?;
    #[cfg(feature = "personal")]
    if id.is_amfi_fund() {
        let code = id.symbol();
        if stockwise_venues::feeds::amfi::is_valid_scheme_code(code) {
            return Ok((isin, format!("AMFI:{code}")));
        }
        return Err(format!(
            "`{symbol}` is not a valid AMFI scheme code; use AMFI:<digits>, such as AMFI:120503"
        ));
    }
    let symbol = id.canonical().symbol().to_string();
    if !(symbol.ends_with(".NS") || symbol.ends_with(".BO")) {
        return Err(format!(
            "`{symbol}` is no NSE or BSE share; those end in .NS or .BO"
        ));
    }
    Ok((isin, symbol))
}

/// Words that say little about which company it is.
const FILLER: [&str; 12] = [
    "LTD",
    "LIMITED",
    "THE",
    "INDIA",
    "AND",
    "OF",
    "CO",
    "COMPANY",
    "CORP",
    "CORPORATION",
    "ETF",
    "FUND",
];

fn words(name: &str) -> Vec<String> {
    let all = name.to_uppercase();
    let all = all
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty());
    let telling: Vec<String> = all
        .clone()
        .filter(|w| !FILLER.contains(w))
        .map(Into::into)
        .collect();
    if telling.is_empty() {
        all.map(Into::into).collect()
    } else {
        telling
    }
}

/// Whether more than half of the words of the shorter name are in the other. Yahoo cuts words off
/// (`SERV` for `SERVICES`).
fn same_name(one: &str, other: &str) -> bool {
    let (mut few, mut many) = (words(one), words(other));
    if few.len() > many.len() {
        std::mem::swap(&mut few, &mut many);
    }
    let alike = |a: &str, b: &str| {
        a == b || (a.len().min(b.len()) > 1 && (a.starts_with(b) || b.starts_with(a)))
    };
    let found = few.iter().filter(|a| many.iter().any(|b| alike(a, b)));
    2 * found.count() > few.len()
}

/// A share in a broker's file.
pub(super) struct Share<'a> {
    pub isin: &'a str,
    pub name: &'a str,
    /// Its symbol without an exchange, if the file has one. It then counts instead of the name.
    pub symbol: Option<&'a str>,
}

/// The one listing that is certain: on NSE, or else on BSE.
fn pick(share: &Share<'_>, listings: &[IndianListing]) -> Result<String, String> {
    let on = |suffix| -> Vec<(&str, &IndianListing)> {
        listings
            .iter()
            .filter_map(|l| Some((l.ticker.strip_suffix(suffix)?, l)))
            .collect()
    };
    let found = match (on(".NS").as_slice(), on(".BO").as_slice()) {
        ([], []) => {
            return Err(
                "Yahoo gave no Indian listing for this ISIN; it sometimes does on a second try"
                    .into(),
            );
        }
        ([(stem, nse)], bse) if bse.iter().all(|(other, _)| other == stem) => *nse,
        ([], [(_, bse)]) => *bse,
        _ => {
            let all: Vec<&str> = listings.iter().map(|l| l.ticker.as_str()).collect();
            return Err(format!("Yahoo has several listings: {}", all.join(", ")));
        }
    };
    let fits = match share.symbol {
        Some(symbol) => found.ticker.rsplit_once('.').map(|(stem, _)| stem) == Some(symbol),
        None => found.names.iter().any(|name| same_name(share.name, name)),
    };
    if fits {
        return Ok(found.ticker.clone());
    }
    let theirs = found.names.first().map_or("nothing", String::as_str);
    Err(format!(
        "Yahoo has {} for it and calls that {theirs}",
        found.ticker
    ))
}

/// What Yahoo has for `isin`. For some shares that is the BSE listing alone, although they are on NSE
/// too, so the same ticker is then looked for there — unless the BSE ticker is a numeric scrip code
/// (e.g. `543210.BO`), which never shares digits with an NSE ticker.
async fn ask(feed: &YahooFeed, isin: &str) -> Result<Vec<IndianListing>, VenueError> {
    let mut listings = feed.indian_listings(isin).await?;
    if let [bse] = listings.as_slice()
        && let Some(stem) = bse.ticker.strip_suffix(".BO")
        && !stockwise_venues::symbols::is_bse_scrip_code(stem)
    {
        let nse = format!("{stem}.NS");
        let same = |l: &IndianListing| {
            let mut pairs = l
                .names
                .iter()
                .flat_map(|a| bse.names.iter().map(move |b| (a, b)));
            l.ticker == nse && pairs.any(|(a, b)| same_name(a, b))
        };
        let found = feed.indian_listings(&nse).await?.into_iter().find(same);
        listings.extend(found);
    }
    Ok(listings)
}

#[cfg(feature = "personal")]
enum AmfiState {
    Unloaded,
    Loaded(stockwise_venues::AmfiCatalog),
    Failed(String),
}

/// Whether an `INF...` row clearly looks like an unlisted AMFI mutual fund rather than an
/// exchange-traded ETF (so we avoid leaking MF ISINs to Yahoo when AMFI is unreachable, while
/// still letting ambiguous or ETF-like holdings such as `NIFTYBEES` fall back to Yahoo).
#[cfg(feature = "personal")]
fn is_unlisted_mutual_fund(share: &Share<'_>) -> bool {
    if share.symbol.is_some_and(|s| !s.trim().is_empty()) {
        return false;
    }
    let upper = share.name.to_ascii_uppercase();
    if upper.contains("ETF") || upper.contains("BEES") || upper.contains("EXCHANGE TRADED") {
        return false;
    }
    [
        "DIRECT",
        "REGULAR",
        "IDCW",
        "DIVIDEND",
        "ELSS",
        "MUTUAL FUND",
    ]
    .iter()
    .any(|marker| upper.contains(marker))
}

/// The symbols of `shares`. What the user `chose` counts before anything else, then
/// what is remembered in `path`.
pub(super) async fn resolve(
    feed: &YahooFeed,
    path: &Path,
    shares: &[Share<'_>],
    chosen: &[(String, String)],
) -> Result<Symbols> {
    #[cfg(all(feature = "personal", not(test)))]
    let amfi = stockwise_venues::AmfiFeed::new().ok();
    #[cfg(all(feature = "personal", test))]
    let amfi: Option<stockwise_venues::AmfiFeed> = None;
    resolve_inner(
        feed,
        #[cfg(feature = "personal")]
        amfi.as_ref(),
        path,
        shares,
        chosen,
    )
    .await
}

async fn resolve_inner(
    feed: &YahooFeed,
    #[cfg(feature = "personal")] amfi: Option<&stockwise_venues::AmfiFeed>,
    path: &Path,
    shares: &[Share<'_>],
    chosen: &[(String, String)],
) -> Result<Symbols> {
    let mut known: BTreeMap<String, String> = read_json(path)?.unwrap_or_default();
    known.extend(chosen.iter().cloned());
    let mut answered = Vec::new();
    let mut symbols = Symbols::new();
    let mut failed = None;
    #[cfg(feature = "personal")]
    let mut amfi_state = AmfiState::Unloaded;
    for share in shares {
        let isin = share.isin;
        let symbol = match known.get(isin) {
            Some(symbol) => Ok(symbol.clone()),
            None => {
                #[cfg(feature = "personal")]
                if isin.starts_with("INF")
                    && let Some(amfi) = amfi
                {
                    if matches!(amfi_state, AmfiState::Unloaded) {
                        let now = chrono::Utc::now().timestamp();
                        amfi_state = match amfi.catalog(now).await {
                            Ok(catalog) => AmfiState::Loaded(catalog),
                            Err(err) => AmfiState::Failed(err.to_string()),
                        };
                    }
                    match &amfi_state {
                        AmfiState::Loaded(catalog) => {
                            if let Some(scheme) = catalog.by_isin(isin)
                                && !scheme.is_etf_category()
                            {
                                let sym = scheme.symbol();
                                answered.push((isin, sym.clone()));
                                symbols.insert(isin.to_string(), Ok(sym));
                                continue;
                            }
                        }
                        AmfiState::Failed(err) => {
                            if is_unlisted_mutual_fund(share) {
                                symbols.insert(
                                    isin.to_string(),
                                    Err(format!(
                                        "could not check AMFI for this mutual fund ISIN: {err}"
                                    )),
                                );
                                continue;
                            }
                        }
                        AmfiState::Unloaded => {}
                    }
                }
                match ask(feed, isin).await {
                    Ok(listings) => {
                        let symbol = pick(share, &listings);
                        answered.extend(symbol.clone().ok().map(|symbol| (isin, symbol)));
                        symbol
                    }
                    Err(err) => {
                        failed = Some(anyhow::Error::from(err).context(format!(
                            "could not ask Yahoo for the symbol of {isin}, so nothing was imported; try again"
                        )));
                        break;
                    }
                }
            }
        };
        symbols.insert(isin.to_string(), symbol);
    }
    // Also after a failure, so that the next try asks only for the rest.
    remember(path, chosen, answered)?;
    failed.map_or(Ok(symbols), Err)
}

/// Add to the symbols in `path`, while no other import does.
fn remember(path: &Path, chosen: &[(String, String)], answered: Vec<(&str, String)>) -> Result<()> {
    if answered.is_empty() && chosen.is_empty() {
        return Ok(());
    }
    let folder = path.parent().unwrap_or(path);
    alone(folder, || add(path, chosen, answered))
}

/// Add to the symbols in `path`, read again because another import may have saved some meanwhile. What
/// Yahoo `answered` never replaces one of them; what the user `chose` does. The caller works [`alone`].
pub(super) fn add(
    path: &Path,
    chosen: &[(String, String)],
    answered: Vec<(&str, String)>,
) -> Result<()> {
    let before: BTreeMap<String, String> = read_json(path)?.unwrap_or_default();
    let mut known = before.clone();
    for (isin, symbol) in answered {
        known.entry(isin.to_string()).or_insert(symbol);
    }
    known.extend(chosen.iter().cloned());
    if known != before {
        write_json(path, &known).context("cannot remember the symbols")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listing(ticker: &str, names: &[&str]) -> IndianListing {
        IndianListing {
            ticker: ticker.into(),
            names: names.iter().map(ToString::to_string).collect(),
        }
    }

    #[test]
    fn only_a_certain_match_is_taken() {
        let nse = listing("ABC.NS", &["ABC PAINTS LTD"]);
        let bse = listing("ABC.BO", &["ABC PAINTS LTD"]);
        let name = "ABC PAINTS LIMITED";
        let share = |name, symbol| Share {
            isin: "INE000A00005",
            name,
            symbol,
        };
        let ok = |found: &[IndianListing]| pick(&share(name, None), found).unwrap();
        assert_eq!(ok(std::slice::from_ref(&nse)), "ABC.NS");
        assert_eq!(ok(&[bse.clone(), nse.clone()]), "ABC.NS");
        assert_eq!(ok(std::slice::from_ref(&bse)), "ABC.BO");
        for (found, why) in [
            (vec![], "no Indian listing"),
            (
                vec![nse.clone(), listing("ABD.NS", &["ABC PAINTS LTD"])],
                "several",
            ),
            (vec![nse, listing("XYZ.BO", &["ABC PAINTS LTD"])], "several"),
            (vec![listing("XYZ.NS", &["XYZ STEEL LTD"])], "XYZ STEEL LTD"),
            (vec![listing("XYZ.NS", &[])], "XYZ.NS"),
        ] {
            let err = pick(&share(name, None), &found).unwrap_err();
            assert!(err.contains(why), "{err}");
        }
        // A symbol from the file has to be the same one. A name that only looks like it does not count.
        let state_bank = [listing("SBIN.NS", &["STATE BANK OF INDIA"])];
        let by_symbol = |symbol| pick(&share(symbol, Some(symbol)), &state_bank);
        assert_eq!(by_symbol("SBIN").unwrap(), "SBIN.NS");
        assert!(by_symbol("STATE").unwrap_err().contains("SBIN.NS"));

        // A BSE-only numeric scrip code is accepted without requiring an NSE listing.
        let bse_only = [listing("543210.BO", &["MICRO CAP LTD"])];
        assert_eq!(
            pick(&share("MICRO CAP LIMITED", None), &bse_only).unwrap(),
            "543210.BO"
        );
        assert_eq!(
            pick(&share("MICRO CAP LIMITED", Some("543210")), &bse_only).unwrap(),
            "543210.BO"
        );
    }

    #[test]
    fn names_are_compared_the_way_yahoo_shortens_them() {
        for (ours, theirs) in [
            ("ASIAN PAINTS LIMITED", "ASIAN PAINTS LIMITED"),
            (
                "TATA CONSULTANCY SERVICES LIMITED",
                "TATA CONSULTANCY SERV LT",
            ),
            (
                "NIPPON INDIA ETF NIFTY BEES",
                "Nippon India ETF Nifty 50 BeES",
            ),
            ("ITC LIMITED", "ITC LTD"),
            ("MAHINDRA & MAHINDRA LTD", "Mahindra & Mahindra Limited"),
        ] {
            assert!(same_name(ours, theirs), "{ours} / {theirs}");
        }
        for (ours, theirs) in [
            ("TATA MOTORS LIMITED", "TATA STEEL LIMITED"),
            ("OLD NAME LIMITED", "BRAND LIMITED"),
            ("", "ITC LTD"),
        ] {
            assert!(!same_name(ours, theirs), "{ours} / {theirs}");
        }
    }

    #[test]
    fn a_typed_match_must_be_an_isin_and_an_indian_share() {
        let ok = |typed: &str| parse_match(typed).unwrap().1;
        assert_eq!(ok("INE021A01026=asianpaint.ns"), "ASIANPAINT.NS");
        assert_eq!(ok("ine021a01026=NSE:ASIANPAINT"), "ASIANPAINT.NS");
        assert_eq!(ok("INE021A01026=ASIANPAINT.BO"), "ASIANPAINT.BO");
        for typed in [
            "ASIANPAINT.NS",
            "INE021=ASIANPAINT.NS",
            "INE021A01026=AAPL",
            "INE021A01026=",
        ] {
            assert!(parse_match(typed).is_err(), "{typed}");
        }
    }

    #[cfg(feature = "personal")]
    #[test]
    fn a_typed_match_accepts_amfi_scheme_codes_when_personal() {
        let ok = |typed: &str| parse_match(typed).unwrap();
        assert_eq!(
            ok("INF846K01EW2=amfi:120503"),
            ("INF846K01EW2".to_string(), "AMFI:120503".to_string())
        );
        assert!(parse_match("INF846K01EW2=AMFI:abc").is_err());
        assert!(parse_match("INF846K01EW2=AMFI:").is_err());
    }

    #[cfg(feature = "personal")]
    #[tokio::test]
    async fn amfi_failure_fetches_once_and_does_not_leak_mf_isins_to_yahoo() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        async fn counting_server(
            status: &'static str,
            body: &'static str,
        ) -> (String, Arc<AtomicUsize>) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let hits = Arc::new(AtomicUsize::new(0));
            let hits_task = Arc::clone(&hits);
            tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        break;
                    };
                    let mut buf = [0_u8; 1024];
                    let _ = socket.read(&mut buf).await;
                    hits_task.fetch_add(1, Ordering::SeqCst);
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                }
            });
            (format!("http://{addr}"), hits)
        }

        let (amfi_url, amfi_hits) = counting_server("500 Internal Server Error", "").await;
        let (yahoo_url, yahoo_hits) = counting_server("200 OK", r#"{"quotes":[{"symbol":"NIFTYBEES.NS","quoteType":"EQUITY","longname":"Nippon India ETF Nifty 50 BeES"}]}"#).await;

        let dir = std::env::temp_dir().join(format!("stockwise-isin-amfi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let symbols_path = dir.join("symbols.json");

        let yahoo = YahooFeed::with_base_url(yahoo_url).unwrap();
        let amfi = stockwise_venues::AmfiFeed::with_url(format!("{amfi_url}/NAVAll.txt")).unwrap();
        let shares = [
            Share {
                isin: "INF846K01EW2",
                name: "Axis ELSS Tax Saver Direct Growth",
                symbol: None,
            },
            Share {
                isin: "INF789F01XA0",
                name: "UTI Nifty 50 Index Direct Growth",
                symbol: None,
            },
            Share {
                isin: "INF204KB14I2",
                name: "NIFTYBEES",
                symbol: None,
            },
        ];

        let resolved = resolve_inner(&yahoo, Some(&amfi), &symbols_path, &shares, &[])
            .await
            .unwrap();
        assert_eq!(
            amfi_hits.load(Ordering::SeqCst),
            1,
            "AMFI must be fetched only once per resolve session"
        );
        assert_eq!(
            yahoo_hits.load(Ordering::SeqCst),
            1,
            "only the ETF INF... ISIN should hit Yahoo, not mutual fund ISINs"
        );
        assert!(
            resolved["INF846K01EW2"]
                .as_ref()
                .unwrap_err()
                .contains("AMFI")
        );
        assert!(
            resolved["INF789F01XA0"]
                .as_ref()
                .unwrap_err()
                .contains("AMFI")
        );
        assert_eq!(resolved["INF204KB14I2"].as_deref(), Ok("NIFTYBEES.NS"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "personal")]
    #[tokio::test]
    async fn loaded_amfi_catalog_skips_etf_category_and_routes_to_yahoo() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        async fn serve(body: &'static str) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        break;
                    };
                    let mut buf = [0_u8; 1024];
                    let _ = socket.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                }
            });
            format!("http://{addr}")
        }

        const AMFI_WITH_ETF: &str = "\
Scheme Code;ISIN Div Payout/ ISIN Growth;ISIN Div Reinvestment;Scheme Name;Plan;Option;Net Asset Value;Date\r\n\
Open Ended Schemes(Other Scheme - ETFs)\r\n\
140084;INF204KB14I2;-;Nippon India ETF Nifty 50 BeES;-;-;265.1200;01-Jan-2027\r\n\
Open Ended Schemes(Equity Scheme - ELSS)\r\n\
120503;INF846K01EW2;-;Axis ELSS Tax Saver Fund;Direct Plan;Growth Option;105.4321;01-Jan-2027\r\n";

        let amfi_url = serve(AMFI_WITH_ETF).await;
        let yahoo_url = serve(
            r#"{"quotes":[{"symbol":"NIFTYBEES.NS","quoteType":"EQUITY","longname":"Nippon India ETF Nifty 50 BeES"}]}"#,
        )
        .await;

        let dir = std::env::temp_dir().join(format!("stockwise-isin-etf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let symbols_path = dir.join("symbols.json");

        let yahoo = YahooFeed::with_base_url(yahoo_url).unwrap();
        let amfi = stockwise_venues::AmfiFeed::with_url(format!("{amfi_url}/NAVAll.txt")).unwrap();
        let shares = [
            Share {
                isin: "INF204KB14I2",
                name: "NIPPON INDIA ETF NIFTY BEES",
                symbol: None,
            },
            Share {
                isin: "INF846K01EW2",
                name: "Axis ELSS Tax Saver Direct Growth",
                symbol: None,
            },
        ];

        let resolved = resolve_inner(&yahoo, Some(&amfi), &symbols_path, &shares, &[])
            .await
            .unwrap();
        assert_eq!(resolved["INF204KB14I2"].as_deref(), Ok("NIFTYBEES.NS"));
        assert_eq!(resolved["INF846K01EW2"].as_deref(), Ok("AMFI:120503"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
