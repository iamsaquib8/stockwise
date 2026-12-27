//! Offline company-name hints for symbols typed on the command line.
//!
//! `InstrumentId` parsing is left alone: it also reads stored keys and config.

use anyhow::Context;
use stockwise_types::InstrumentId;
use stockwise_venues::{MarketFeed, VenueError, YahooFeed, route_venue};

use super::OutputFormat;
use super::error::{CliError, bail_invalid};
use crate::terminal::{strip_controls, write_stderr};
use std::fmt;
use std::io::{BufRead, IsTerminal, Write};
use std::time::Duration;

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

/// What the tables know under the name of `id`, without `id` itself.
fn table_matches(id: &InstrumentId) -> Vec<Match> {
    let mut matches = [ALIASES, AMBIGUOUS, LISTED]
        .into_iter()
        .find_map(|table| find(table, name_of(id)))
        .map(choices)
        .unwrap_or_default();
    matches.retain(|found| found.symbol.parse().ok().as_ref() != Some(id));
    matches
}

/// The symbol without the ending of an Indian exchange.
fn name_of(id: &InstrumentId) -> &str {
    let symbol = id.symbol();
    symbol
        .strip_suffix(".NS")
        .or_else(|| symbol.strip_suffix(".BO"))
        .unwrap_or(symbol)
}

/// ` (did you mean ...?)` for a symbol the venue does not have, else empty.
pub fn not_found_hint(id: &InstrumentId, err: &VenueError) -> String {
    let matches = table_matches(id);
    if matches.is_empty() || !matches!(err, VenueError::NotFound(_)) {
        return String::new();
    }
    format!(" {}", did_you_mean(&matches))
}

/// Why `id` has no quote, in one plain sentence. The venue's raw reply stays in the
/// `--json` error object.
pub fn plain_error(id: &InstrumentId, err: &VenueError) -> String {
    let hint = not_found_hint(id, err);
    if !matches!(err, VenueError::NotFound(_)) {
        return format!("{id}: {err}");
    }
    let advice = if hint.is_empty() { ADVICE } else { "" };
    format!("{}{hint}{advice}", not_found(id))
}

fn not_found(id: &InstrumentId) -> String {
    format!("no instrument called `{}` was found", id.symbol())
}

const ADVICE: &str = ". Check the ticker; Indian shares end in .NS or .BO, such as INFY.NS";
const SEARCH_FAILED: &str = "The search for similar names got no usable answer; try again";
/// The first error waits for a search no longer than this.
const SEARCH_LIMIT: Duration = Duration::from_secs(4);
const MOST_MATCHES: usize = 3;

/// One listing that a typed name may mean.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    symbol: String,
    /// Empty when only the symbol is known.
    name: String,
}

impl fmt::Display for Match {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.name.as_str() {
            "" => f.write_str(&self.symbol),
            name => write!(f, "{} ({name})", self.symbol),
        }
    }
}

fn did_you_mean(matches: &[Match]) -> String {
    let matches: Vec<String> = matches.iter().map(ToString::to_string).collect();
    format!("(did you mean {}?)", matches.join(", "))
}

/// The entries of a table value such as `TMPV.NS (passenger) or TMCV.NS (commercial)`.
fn choices(tickers: &str) -> Vec<Match> {
    tickers
        .split(", ")
        .flat_map(|part| part.split(" or "))
        .map(|one| {
            let (symbol, name) = one.split_once(" (").unwrap_or((one, ""));
            Match {
                symbol: symbol.to_string(),
                name: name.trim_end_matches(')').to_string(),
            }
        })
        .collect()
}

/// Listings that match `query`, best first, without `typed` under any of its names.
async fn search(
    feed: &YahooFeed,
    query: &str,
    typed: Option<&InstrumentId>,
) -> Result<Vec<Match>, VenueError> {
    let found = tokio::time::timeout(SEARCH_LIMIT, feed.search(query))
        .await
        .map_err(|_| VenueError::Timeout("search".into()))??;
    Ok(found
        .into_iter()
        .filter(|(symbol, _)| {
            let found = symbol.parse::<InstrumentId>();
            found.is_ok_and(|found| Some(&found) != typed)
        })
        .map(|(symbol, name)| {
            // Typed alone, `TCS` means the Indian share and not this listing.
            let symbol = match find(ALIASES, &symbol) {
                Some(_) => format!("AUTO:{symbol}"),
                None => symbol,
            };
            Match { symbol, name }
        })
        .collect())
}

/// The outermost context of an error about a symbol that nobody knows.
#[derive(Debug)]
struct Unknown {
    id: InstrumentId,
    /// What is wrong, without the matches.
    headline: String,
    matches: Vec<Match>,
}

impl fmt::Display for Unknown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.headline, did_you_mean(&self.matches))
    }
}

/// `result`, its error with up to three matches when `id` is a symbol that is not known. Not for
/// an order that closes a holding: its symbol was right once.
pub async fn suggest<T, E: Into<anyhow::Error>>(
    id: &InstrumentId,
    result: Result<T, E>,
) -> anyhow::Result<T> {
    match result {
        Ok(value) => Ok(value),
        Err(err) => Err(explained(id, err.into()).await),
    }
}

/// [`suggest`] for an error in hand.
pub async fn explained(id: &InstrumentId, err: anyhow::Error) -> anyhow::Error {
    match YahooFeed::new() {
        Ok(feed) => explain(&feed, id, err).await,
        Err(_) => err,
    }
}

/// Whether `err` says that Yahoo, which can be searched, does not have `id`.
pub fn is_unknown(id: &InstrumentId, err: &VenueError) -> bool {
    matches!(err, VenueError::NotFound(_)) && route_venue(id) == "yahoo"
}

/// `id`, or what a person picks when `feed` does not have it. For a command that would otherwise
/// go on without its price.
pub async fn ask_if_unknown(
    feed: &dyn MarketFeed,
    id: &InstrumentId,
    choose: Choose<'_>,
) -> InstrumentId {
    let mut id = id.clone();
    while let Err(err) = feed.fetch_quote(&id).await {
        if !is_unknown(&id, &err) {
            break;
        }
        let err = explained(&id, err.into()).await;
        let Some(picked) = choose_instead(&err, choose) else {
            break;
        };
        id = picked;
    }
    id
}

/// [`suggest`] for exchange files, whose error names the share.
pub async fn suggest_from_files<T>(result: anyhow::Result<T>) -> anyhow::Result<T> {
    let missing = match &result {
        Err(err) => match err.downcast_ref() {
            Some(CliError::NotInFiles { id, .. }) => id.clone(),
            _ => return result,
        },
        Ok(_) => return result,
    };
    suggest(&missing, result).await
}

/// `err`, under a sentence with matches if it says that `id` is not known. One short search at most.
async fn explain(feed: &YahooFeed, id: &InstrumentId, err: anyhow::Error) -> anyhow::Error {
    let explanation = match problem(id, &err) {
        Some(problem) => explanation(feed, id, problem).await,
        None => None,
    };
    under(explanation, err)
}

/// [`explained`] for an error that is only text: `feed` is asked whether it has `id`. That and the
/// search have one limit together; when it runs out, `err` comes back as it was.
pub async fn explained_by_asking(
    feed: &dyn MarketFeed,
    id: &InstrumentId,
    err: anyhow::Error,
) -> anyhow::Error {
    match YahooFeed::new() {
        Ok(search) => explain_by_asking(&search, feed, id, err).await,
        Err(_) => err,
    }
}

async fn explain_by_asking(
    search: &YahooFeed,
    feed: &dyn MarketFeed,
    id: &InstrumentId,
    err: anyhow::Error,
) -> anyhow::Error {
    let asking = async {
        let missing = anyhow::Error::new(feed.fetch_quote(id).await.err()?);
        if !matches!(missing.downcast_ref(), Some(VenueError::NotFound(_))) {
            return None;
        }
        explanation(search, id, problem(id, &missing)?).await
    };
    // The answer only decides about the matches: `err` stays the cause, and with it the `--json` code.
    let explanation = tokio::time::timeout(SEARCH_LIMIT, asking).await;
    under(explanation.ok().flatten(), err)
}

/// Why a symbol is not known.
struct Problem {
    headline: String,
    /// What to say when nothing similar is found.
    advice: Option<&'static str>,
    /// What the symbols that fit end in.
    suffix: &'static str,
}

/// What `err` says about `id`, or `None` if it is about something else.
fn problem(id: &InstrumentId, err: &anyhow::Error) -> Option<Problem> {
    if route_venue(id) != "yahoo" {
        return None;
    }
    let symbol = id.symbol();
    if let Some(CliError::NotInFiles { suffix, .. }) = err.downcast_ref() {
        return Some(Problem {
            headline: format!("`{symbol}` is not in the files of that exchange"),
            advice: None,
            suffix,
        });
    }
    if let Some(VenueError::NotFound(_)) = err.downcast_ref() {
        return Some(Problem {
            headline: not_found(id),
            advice: Some(ADVICE),
            suffix: "",
        });
    }
    // Commands refuse a name such as SUZLON for its currency before anything is fetched.
    let refused = matches!(err.downcast_ref(), Some(VenueError::Unsupported(_)))
        || matches!(err.downcast_ref(), Some(CliError::InvalidInput(_)));
    (refused && names_no_market(id)).then(|| Problem {
        headline: format!("StockWise does not know which market `{symbol}` is on"),
        advice: None,
        suffix: "",
    })
}

/// What to say above an error about a symbol that is not known.
enum Explanation {
    Matches(Unknown),
    Text(String),
}

fn under(explanation: Option<Explanation>, err: anyhow::Error) -> anyhow::Error {
    match explanation {
        Some(Explanation::Matches(unknown)) => err.context(unknown),
        Some(Explanation::Text(text)) => err.context(text),
        None => err,
    }
}

async fn explanation(feed: &YahooFeed, id: &InstrumentId, problem: Problem) -> Option<Explanation> {
    let Problem {
        headline,
        advice,
        suffix,
    } = problem;
    let fits = |found: &Match| found.symbol.ends_with(suffix);
    let mut matches = table_matches(id);
    matches.retain(fits);
    if matches.is_empty() {
        matches = match search(feed, name_of(id), Some(id)).await {
            Ok(found) => found,
            Err(_) => {
                let advice = advice.unwrap_or_default();
                let text = format!("{headline}{advice}. {SEARCH_FAILED}");
                return Some(Explanation::Text(text));
            }
        };
        matches.retain(fits);
        matches.truncate(MOST_MATCHES);
    }
    if matches.is_empty() {
        return advice.map(|advice| Explanation::Text(format!("{headline}{advice}")));
    }
    Some(Explanation::Matches(Unknown {
        id: id.clone(),
        headline,
        matches,
    }))
}

/// Whether `id` is a word such as `SUZLON` that fits no US ticker. Not `^FTSE`, `GC=F`, `VOD.L` or
/// `NSE:INFY`.
pub fn names_no_market(id: &InstrumentId) -> bool {
    let plain = |c: char| c.is_alphanumeric() || matches!(c, '&' | '-');
    let word = id.venue() == "AUTO" && id.symbol().chars().all(plain);
    word && id.quote_currency().is_err()
}

/// Asks a person which of the matches was meant, under a title. `None` where nobody can answer.
pub type Choose<'a> = Option<&'a (dyn Fn(&str, &[Match]) -> Option<String> + Sync)>;

/// For commands that only read prices. Orders and `run` never offer a choice.
pub fn chooser(format: OutputFormat) -> Choose<'static> {
    let terminals = [
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
        std::io::stderr().is_terminal(),
    ];
    may_ask(format, terminals).then_some(&|title, matches| {
        crate::cli::history::clear_progress();
        let (mut input, mut output) = (std::io::stdin().lock(), std::io::stderr());
        pick(title, matches, &mut input, &mut output)
    })
}

/// `terminals`: whether stdin, stdout and stderr are one. Scripts and pipes must never wait.
fn may_ask(format: OutputFormat, terminals: [bool; 3]) -> bool {
    format == OutputFormat::Human && terminals == [true; 3]
}

/// The symbol whose number is typed. An empty line or the end of the input picks nothing.
fn pick(
    title: &str,
    matches: &[Match],
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Option<String> {
    let mut show = |text: &str| write_stderr(output, &strip_controls(text));
    let width = matches.iter().map(|m| m.symbol.chars().count()).max()?;
    show(&format!("{title}. Did you mean one of these?\n"));
    for (number, found) in (1..).zip(matches) {
        let line = format!("  {number}  {:<width$}  {}", found.symbol, found.name);
        show(&format!("{}\n", line.trim_end()));
    }
    let numbers = match matches.len() {
        1 => "1".to_string(),
        most => format!("a number from 1 to {most}"),
    };
    loop {
        show(&format!("Type {numbers}, or press Enter for none: "));
        let mut line = String::new();
        if input.read_line(&mut line).ok()? == 0 {
            show("\n");
            return None;
        }
        let line = line.trim();
        if line.is_empty() {
            return None;
        }
        let number = line.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
        if let Some(found) = number.and_then(|n| matches.get(n)) {
            show(&format!("note: using {}\n", found.symbol));
            return Some(found.symbol.clone());
        }
    }
}

/// What a person picks instead of the symbol that `err` is about.
pub fn choose_instead(err: &anyhow::Error, choose: Choose<'_>) -> Option<InstrumentId> {
    let unknown = err.downcast_ref::<Unknown>()?;
    choose?(&unknown.headline, &unknown.matches)?.parse().ok()
}

/// Put what a person picks into `symbols`, wherever the one that `err` is about stands. `false` when
/// nothing was picked.
pub fn replace_unknown(symbols: &mut [String], err: &anyhow::Error, choose: Choose<'_>) -> bool {
    let Some(unknown) = err.downcast_ref::<Unknown>() else {
        return false;
    };
    let same = |s: &String| s.parse::<InstrumentId>().is_ok_and(|id| id == unknown.id);
    if !symbols.iter().any(same) {
        return false;
    }
    let Some(picked) = choose_instead(err, choose) else {
        return false;
    };
    for symbol in symbols.iter_mut().filter(|s| same(s)) {
        *symbol = picked.to_string();
    }
    true
}

/// Whether `name` has spaces and the tables do not know it. It can never be quoted.
fn is_unknown_name(name: &str) -> bool {
    name.contains(char::is_whitespace)
        && !name.contains(':')
        && find(ALIASES, name)
            .or_else(|| find(AMBIGUOUS, name))
            .is_none()
}

/// The instrument that `typed` names, and whether a person picked it. Only the built-in names are
/// offered, and nothing is searched: for commands that read what is saved on this computer.
pub fn settle_offline(typed: &str, choose: Choose<'_>) -> anyhow::Result<(InstrumentId, bool)> {
    Ok(match pick_known(typed.trim(), choose)? {
        Some(picked) => (picked, true),
        None => (parse(typed)?, false),
    })
}

/// What a person picks for a built-in name with several listings. `None` when `name` is none of
/// those or nobody can be asked.
fn pick_known(name: &str, choose: Choose<'_>) -> anyhow::Result<Option<InstrumentId>> {
    let (Some(ask), Some(tickers)) = (choose, find(AMBIGUOUS, name)) else {
        return Ok(None);
    };
    let title = format!("`{name}` could be more than one listing");
    let Some(picked) = ask(&title, &choices(tickers)) else {
        bail_invalid!("`{name}` could be {tickers}; type the one you mean");
    };
    Ok(Some(picked.parse()?))
}

/// The names as typed, with what a person picks in place of the unclear ones. A name with spaces
/// that nobody knows is refused with matches from one search; [`parse`] refuses it if there are none.
pub async fn settle(typed: &[String], choose: Choose<'_>) -> anyhow::Result<Vec<String>> {
    settle_with(&YahooFeed::new()?, typed, choose).await
}

/// [`settle`] for a backtest on the user's own prices: nothing is searched, and only listings that they
/// loaded (`has`) are offered.
pub fn settle_own(
    typed: &[String],
    has: &dyn Fn(&InstrumentId) -> bool,
    choose: Choose<'_>,
) -> anyhow::Result<Vec<String>> {
    let mut settled = Vec::with_capacity(typed.len());
    for raw in typed {
        let name = raw.trim();
        if find(ALIASES, name).is_some() {
            settled.push(raw.clone());
            continue;
        }
        let id = name.parse::<InstrumentId>();
        let mut matches = Vec::new();
        if !id.as_ref().is_ok_and(has) {
            let tickers = find(AMBIGUOUS, name).or_else(|| find(LISTED, name));
            matches = tickers.map(choices).unwrap_or_default();
            matches.retain(|found| found.symbol.parse().is_ok_and(|id| has(&id)));
        }
        if !matches.is_empty() {
            let title = format!("you have no prices of your own called `{name}`");
            let Some(picked) = choose.and_then(|ask| ask(&title, &matches)) else {
                bail_invalid!("{title} {}", did_you_mean(&matches));
            };
            settled.push(picked.parse::<InstrumentId>()?.to_string());
        } else if let Ok(id) = id {
            // With its prefix, so that no hint names a listing that is not loaded.
            settled.push(id.to_string());
        } else {
            bail_invalid!(
                "`{name}` is no symbol of your own prices; `stockwise vault ls --own` lists them"
            );
        }
    }
    Ok(settled)
}

async fn settle_with(
    feed: &YahooFeed,
    typed: &[String],
    choose: Choose<'_>,
) -> anyhow::Result<Vec<String>> {
    let mut settled = Vec::with_capacity(typed.len());
    for raw in typed {
        let name = raw.trim();
        let picked = if is_unknown_name(name) {
            let title = format!("`{name}` is not a ticker");
            match search(feed, name, None).await {
                Ok(found) if found.is_empty() => None,
                Ok(mut found) => {
                    found.truncate(MOST_MATCHES);
                    let Some(picked) = choose.and_then(|ask| ask(&title, &found)) else {
                        bail_invalid!("{title} {}", did_you_mean(&found));
                    };
                    Some(picked.parse::<InstrumentId>()?)
                }
                Err(_) => bail_invalid!("{title}. {SEARCH_FAILED}, or type the ticker"),
            }
        } else {
            pick_known(name, choose)?
        };
        // With its prefix, so that [`parse`] does not read a picked ticker as a company name.
        settled.push(picked.map_or_else(|| raw.clone(), |id| id.to_string()));
    }
    Ok(settled)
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
            crate::cli::paper::Terms {
                limit: Some("100"),
                ..Default::default()
            },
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
                crate::cli::paper::Terms {
                    limit: Some("100"),
                    ..Default::default()
                },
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
        listener.set_nonblocking(true).unwrap();
        let thread = std::thread::spawn(move || {
            // Without a deadline, a test in which nothing searches would hang.
            let (mut stream, _) = (0..500)
                .find_map(|_| {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    listener.accept().ok()
                })
                .expect("a search within five seconds");
            stream.set_nonblocking(false).unwrap();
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
    async fn a_search_does_not_offer_another_name_of_what_was_typed() {
        let (feed, thread) = server(
            r#"{"quotes":[
                {"symbol":"SUZLON.NS","shortname":"typed","quoteType":"EQUITY"},
                {"symbol":"SUZLON.BO","shortname":"Suzlon Energy","quoteType":"EQUITY"}]}"#,
        );
        let text = explain(&feed, &id("NSE:SUZLON"), gone()).await.to_string();
        thread.join().unwrap();
        assert!(
            text.ends_with("(did you mean SUZLON.BO (Suzlon Energy)?)"),
            "{text}"
        );
    }

    #[test]
    fn hint_is_only_for_missing_symbols() {
        let id = |s: &str| s.parse::<InstrumentId>().unwrap();
        let missing = VenueError::NotFound("404".into());
        assert_eq!(
            not_found_hint(&id("NSE:HDFC"), &missing),
            " (did you mean HDFCBANK.NS, HDFCLIFE.NS, HDFCAMC.NS?)"
        );
        for typed in ["RELIANCE.NS", "NSE:RELIANCE"] {
            assert_eq!(
                not_found_hint(&id(typed), &missing),
                " (did you mean RPOWER.NS, RS?)"
            );
        }
        assert!(not_found_hint(&id("SBI.NS"), &missing).contains("SBIN.NS"));
        assert_eq!(not_found_hint(&id("ZZZZ"), &missing), "");
        assert_eq!(
            not_found_hint(&id("HDFC"), &VenueError::Timeout("yahoo".into())),
            ""
        );
    }

    fn id(symbol: &str) -> InstrumentId {
        symbol.parse().unwrap()
    }

    fn gone() -> anyhow::Error {
        anyhow::Error::new(VenueError::NotFound("404".into())).context("failed to fetch 1d bars")
    }

    fn typed(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    const SUZLON: &str = r#"{"quotes":[
        {"symbol":"SUZLON.NS","shortname":"Suzlon Energy\u001b[2J","quoteType":"EQUITY"},
        {"symbol":"SUZLON","shortname":"typed","quoteType":"EQUITY"},
        {"symbol":"SUZLON.BO","shortname":"Suzlon Energy","quoteType":"EQUITY"},
        {"symbol":"A.NS","shortname":"A","quoteType":"EQUITY"},
        {"symbol":"B.NS","shortname":"B","quoteType":"EQUITY"}]}"#;

    /// A feed on a port where nobody may call.
    fn silent() -> (YahooFeed, std::net::TcpListener) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        (YahooFeed::with_base_url(url).unwrap(), listener)
    }

    #[tokio::test]
    async fn a_symbol_the_feed_lacks_gets_three_matches_and_keeps_the_first_error() {
        let (feed, thread) = server(SUZLON);
        let err = explain(&feed, &id("SUZLON"), gone()).await;
        thread.join().unwrap();
        assert_eq!(
            err.to_string(),
            "no instrument called `SUZLON` was found (did you mean SUZLON.NS (Suzlon Energy[2J), SUZLON.BO (Suzlon Energy), A.NS (A)?)"
        );
        let json = crate::cli::error::json_error(&err);
        assert!(json.contains("\"not_found\""), "{json}");
        assert!(json.contains("failed to fetch 1d bars"), "{json}");
    }

    #[tokio::test]
    async fn a_name_without_a_known_market_gets_matches_for_orders_and_runs() {
        let refused = || {
            let one = stockwise_types::Qty::new(rust_decimal::Decimal::ONE);
            let side = stockwise_types::Side::Buy;
            anyhow::Error::new(
                stockwise_venues::ensure_bookable(&id("SUZLON"), side, one, &[]).unwrap_err(),
            )
        };
        let (feed, thread) = server(SUZLON);
        let err = explain(&feed, &id("SUZLON"), refused()).await;
        thread.join().unwrap();
        let text = format!("{err:#}");
        assert!(text.contains("did you mean SUZLON.NS (Suzlon"), "{text}");
        assert!(text.contains("quote currency"), "{text}");

        // Nothing similar: the reason stays as it was.
        let (feed, thread) = server(r#"{"quotes":[]}"#);
        let err = explain(&feed, &id("SUZLON"), refused()).await;
        thread.join().unwrap();
        assert_eq!(err.to_string(), refused().to_string());
    }

    #[tokio::test]
    async fn a_name_missing_from_exchange_files_gets_matches_of_that_exchange() {
        let missing = CliError::NotInFiles {
            id: id("SUZLON"),
            suffix: ".BO",
            message: "`AUTO:SUZLON` is not in the BSE files".into(),
        };
        let (feed, thread) = server(SUZLON);
        let err = explain(&feed, &id("SUZLON"), missing.into()).await;
        thread.join().unwrap();
        let text = err.to_string();
        assert!(
            text.ends_with("(did you mean SUZLON.BO (Suzlon Energy)?)"),
            "{text}"
        );
        assert!(crate::cli::error::json_error(&err).contains("invalid_input"));
    }

    #[tokio::test]
    async fn known_names_are_explained_without_a_search() {
        let (feed, listener) = silent();
        let err = explain(&feed, &id("NSE:HDFC"), gone()).await.to_string();
        assert!(
            err.ends_with("(did you mean HDFCBANK.NS, HDFCLIFE.NS, HDFCAMC.NS?)"),
            "{err}"
        );
        for (symbol, other) in [
            (
                "ZZZZ",
                anyhow::Error::new(VenueError::Timeout("yahoo".into())),
            ),
            (
                "SUZLON",
                anyhow::Error::new(VenueError::Timeout("yahoo".into())),
            ),
            (
                "^FTSE",
                anyhow::Error::new(VenueError::Unsupported("quote currency".into())),
            ),
            (
                "FOO-USD",
                anyhow::Error::new(VenueError::NotFound("coinbase".into())),
            ),
            ("ZZZZ", anyhow::anyhow!("insufficient bars")),
        ] {
            let before = format!("{other:#}");
            let after = explain(&feed, &id(symbol), other).await;
            assert_eq!(format!("{after:#}"), before, "{symbol}");
        }
        assert!(listener.accept().is_err(), "nothing was searched");
    }

    #[tokio::test]
    async fn the_symbol_that_was_not_found_is_not_offered_again() {
        let (feed, listener) = silent();
        let err = explain(&feed, &id("RELIANCE.NS"), gone()).await;
        let offered = |_: &str, matches: &[Match]| {
            let symbols: Vec<&str> = matches.iter().map(|m| m.symbol.as_str()).collect();
            assert_eq!(symbols, ["RPOWER.NS", "RS"]);
            None
        };
        assert_eq!(choose_instead(&err, Some(&offered)), None);
        assert!(listener.accept().is_err(), "nothing was searched");
    }

    #[tokio::test]
    async fn a_search_that_fails_or_finds_nothing_keeps_the_first_error() {
        let (broken, thread) = server("not json");
        let err = explain(&broken, &id("ZZZZ"), gone()).await;
        thread.join().unwrap();
        let text = format!("{err:#}");
        assert!(
            text.contains(SEARCH_FAILED) && text.contains("404"),
            "{text}"
        );
        assert!(
            text.contains("no instrument called `ZZZZ` was found"),
            "{text}"
        );

        let (empty, thread) = server(r#"{"quotes":[]}"#);
        let err = explain(&empty, &id("ZZZZ"), gone()).await;
        thread.join().unwrap();
        assert!(err.to_string().ends_with("such as INFY.NS"), "{err}");
    }

    #[tokio::test]
    async fn a_search_that_hangs_delays_the_first_error_by_four_seconds_at_most() {
        // Accepts connections and never answers.
        let (feed, _listener) = silent();
        let began = std::time::Instant::now();
        let err = explain(&feed, &id("ZZZZ"), gone()).await;
        let took = began.elapsed();
        assert!(format!("{err:#}").contains(SEARCH_FAILED), "{err:#}");
        assert!(took < std::time::Duration::from_millis(4_900), "{took:?}");
    }

    /// Says after three seconds that it does not have a symbol.
    struct Slow;

    #[async_trait::async_trait]
    impl MarketFeed for Slow {
        fn id(&self) -> &str {
            "slow"
        }

        async fn fetch_quote(&self, _: &InstrumentId) -> Result<stockwise_types::Tick, VenueError> {
            tokio::time::sleep(Duration::from_secs(3)).await;
            Err(VenueError::NotFound("404".into()))
        }

        async fn fetch_bars(
            &self,
            _: &InstrumentId,
            _: &str,
            _: usize,
        ) -> Result<Vec<stockwise_types::Bar>, VenueError> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn asking_again_and_the_search_have_one_limit_together() {
        let (search, _listener) = silent();
        let began = std::time::Instant::now();
        let first = anyhow::anyhow!("no current quote");
        let err = explain_by_asking(&search, &Slow, &id("ZZZZ"), first).await;
        let took = began.elapsed();
        assert!(took < Duration::from_millis(4_900), "{took:?}");
        assert_eq!(format!("{err:#}"), "no current quote");
    }

    #[tokio::test]
    async fn a_person_picks_instead_of_the_unknown_symbol() {
        let (feed, thread) = server(SUZLON);
        let err = explain(&feed, &id("SUZLON"), gone()).await.context("outer");
        thread.join().unwrap();
        let second = |title: &str, matches: &[Match]| {
            assert_eq!(title, "no instrument called `SUZLON` was found");
            Some(matches[1].symbol.clone())
        };
        assert_eq!(choose_instead(&err, Some(&second)), Some(id("SUZLON.BO")));
        assert_eq!(choose_instead(&err, Some(&|_, _| None)), None);
        assert_eq!(choose_instead(&err, None), None);
        assert_eq!(choose_instead(&gone(), Some(&second)), None);

        let mut symbols = typed(&["AAPL", "AUTO:SUZLON", "MSFT", "SUZLON"]);
        assert!(!replace_unknown(&mut symbols, &err, None));
        assert!(!replace_unknown(&mut symbols, &gone(), Some(&second)));
        assert_eq!(symbols, ["AAPL", "AUTO:SUZLON", "MSFT", "SUZLON"]);
        assert!(replace_unknown(&mut symbols, &err, Some(&second)));
        let both = "AUTO:SUZLON.BO";
        assert_eq!(symbols, ["AAPL", both, "MSFT", both]);
    }

    #[tokio::test]
    async fn unclear_names_are_asked_about_only_when_a_person_is_there() {
        let (feed, listener) = silent();
        let first = |_: &str, matches: &[Match]| Some(matches[0].symbol.clone());
        let names = typed(&["AAPL", "hdfc", "Tata Motors", "State Bank of India"]);
        assert_eq!(
            settle_with(&feed, &names, Some(&first)).await.unwrap(),
            [
                "AAPL",
                "AUTO:HDFCBANK.NS",
                "AUTO:TMPV.NS",
                "State Bank of India"
            ]
        );
        assert_eq!(settle_with(&feed, &names, None).await.unwrap(), names);
        let err = settle_with(&feed, &names, Some(&|_, _| None))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("HDFCLIFE.NS"), "{err}");
        assert!(listener.accept().is_err(), "nothing was searched");

        const ZEE: &str = r#"{"quotes":[{"symbol":"ZEEL.NS","shortname":"Zee Entertainment","quoteType":"EQUITY"}]}"#;
        let names = typed(&["Zee Entertainment"]);
        let (feed, thread) = server(ZEE);
        let picked = settle_with(&feed, &names, Some(&first)).await.unwrap();
        thread.join().unwrap();
        assert_eq!(picked, ["AUTO:ZEEL.NS"]);
        let (feed, thread) = server(ZEE);
        let err = settle_with(&feed, &names, None).await.unwrap_err();
        thread.join().unwrap();
        assert_eq!(
            err.to_string(),
            "`Zee Entertainment` is not a ticker (did you mean ZEEL.NS (Zee Entertainment)?)"
        );
        assert!(crate::cli::error::json_error(&err).contains("invalid_input"));

        let (broken, thread) = server("not json");
        let err = settle_with(&broken, &names, None).await.unwrap_err();
        thread.join().unwrap();
        assert!(err.to_string().contains(SEARCH_FAILED), "{err}");
        // [`parse`] refuses a name that the search does not know either.
        let (empty, thread) = server(r#"{"quotes":[]}"#);
        assert_eq!(settle_with(&empty, &names, None).await.unwrap(), names);
        thread.join().unwrap();
    }

    #[tokio::test]
    async fn a_picked_ticker_is_not_read_as_a_company_name() {
        // Typed, `TCS` means the Indian share. Picked from the list, it is the listing shown there.
        const STORE: &str =
            r#"{"quotes":[{"symbol":"TCS","shortname":"Container Store","quoteType":"EQUITY"}]}"#;
        let (feed, thread) = server(STORE);
        let first = |_: &str, matches: &[Match]| Some(matches[0].symbol.clone());
        let names = typed(&["Container Store"]);
        let picked = settle_with(&feed, &names, Some(&first)).await.unwrap();
        thread.join().unwrap();
        assert_eq!(parse(&picked[0]).unwrap(), id("TCS"));

        // The error names what can be typed to get that listing, also for an order.
        let (feed, thread) = server(STORE);
        let err = settle_with(&feed, &names, None).await.unwrap_err();
        thread.join().unwrap();
        assert!(
            err.to_string().contains("AUTO:TCS (Container Store)"),
            "{err}"
        );
        assert_eq!(parse("AUTO:TCS").unwrap(), id("TCS"));
        assert!(refuse_for_order("AUTO:TCS").is_ok());
    }

    #[test]
    fn saved_data_is_named_from_the_built_in_names_alone() {
        let last = |_: &str, matches: &[Match]| matches.last().map(|m| m.symbol.clone());
        let settled = |typed: &str, choose: Choose<'_>| settle_offline(typed, choose);
        let picked = settled("Tata Motors", Some(&last)).unwrap();
        assert_eq!(picked, (id("TMCV.NS"), true));
        let known = settled("State Bank of India", Some(&last)).unwrap();
        assert_eq!(known, (id("SBIN.NS"), false));
        assert_eq!(settled("hdfc", None).unwrap(), (id("HDFC"), false));
        for choose in [
            Some(&last as &(dyn Fn(&str, &[Match]) -> Option<String> + Sync)),
            None,
        ] {
            let err = settled("Zee Entertainment", choose)
                .unwrap_err()
                .to_string();
            assert!(err.contains("not a name StockWise knows"), "{err}");
        }
        let err = settled("Tata Motors", Some(&|_, _| None)).unwrap_err();
        assert!(err.to_string().contains("type the one you mean"), "{err}");
    }

    #[test]
    fn own_prices_offer_only_what_is_loaded() {
        let loaded = [id("HDFCLIFE.NS"), id("INFY.NS"), id("AAPL")];
        let has = |id: &InstrumentId| loaded.contains(id);
        let shown = std::sync::Mutex::new(Vec::new());
        let first = |_: &str, matches: &[Match]| {
            shown.lock().unwrap().push(did_you_mean(matches));
            Some(matches[0].symbol.clone())
        };
        let names = typed(&["HDFC", "INFY", "AAPL", "infosys", "RELIANCE"]);
        assert_eq!(
            settle_own(&names, &has, Some(&first)).unwrap(),
            [
                "AUTO:HDFCLIFE.NS",
                "AUTO:INFY.NS",
                "AUTO:AAPL",
                "infosys",
                "AUTO:RELIANCE"
            ]
        );
        let offered = ["(did you mean HDFCLIFE.NS?)", "(did you mean INFY.NS?)"];
        assert_eq!(*shown.lock().unwrap(), offered);
        for choose in [
            None,
            Some(&(|_: &str, _: &[Match]| None) as &(dyn Fn(&str, &[Match]) -> _ + Sync)),
        ] {
            let err = settle_own(&typed(&["HDFC"]), &has, choose).unwrap_err();
            assert!(err.to_string().ends_with(offered[0]), "{err}");
        }
        // Both listings of a name are loaded, but not the one it is typed as.
        let both = |id: &InstrumentId| id.symbol().ends_with("CV.NS") || *id == self::id("INFY");
        let names = typed(&["Tata Motors", "INFY"]);
        let settled = settle_own(&names, &both, Some(&first)).unwrap();
        assert_eq!(settled, ["AUTO:TMCV.NS", "AUTO:INFY"]);
    }

    #[test]
    fn every_unclear_name_in_the_table_is_a_list_of_symbols() {
        for (name, tickers) in AMBIGUOUS.iter().chain(LISTED) {
            let found = choices(tickers);
            assert!(!found.is_empty(), "{name}");
            for one in found {
                assert!(!one.symbol.contains([' ', '(', ',']), "{one:?}");
                assert!(one.symbol.parse::<InstrumentId>().is_ok(), "{one:?}");
            }
        }
        assert_eq!(
            choices("TMPV.NS (passenger) or TMCV.NS (commercial)")[1],
            Match {
                symbol: "TMCV.NS".into(),
                name: "commercial".into()
            }
        );
    }

    #[test]
    fn a_number_picks_and_anything_else_never_does() {
        let matches = choices("HDFCBANK.NS, HDFCLIFE.NS or HDFCAMC.NS");
        let answer = |input: &str| {
            let mut shown = Vec::new();
            let picked = pick(
                "`HDFC` is unclear",
                &matches,
                &mut input.as_bytes(),
                &mut shown,
            );
            (picked, String::from_utf8(shown).unwrap())
        };
        let (picked, shown) = answer(" 2 \n");
        assert_eq!(picked.as_deref(), Some("HDFCLIFE.NS"));
        assert!(shown.contains("`HDFC` is unclear"), "{shown}");
        assert!(shown.contains("  2  HDFCLIFE.NS"), "{shown}");
        for none in ["\n", "", "0\n4\n", "-1\n", "HDFC\n"] {
            assert_eq!(answer(none).0, None, "{none:?}");
        }
        assert_eq!(answer("9\nx\n3\n").0.as_deref(), Some("HDFCAMC.NS"));

        let hostile = [Match {
            symbol: "A".into(),
            name: "\u{1b}[2J\u{7}A".into(),
        }];
        let mut shown = Vec::new();
        pick("\u{1b}]0;x", &hostile, &mut "1\n".as_bytes(), &mut shown);
        let shown = String::from_utf8(shown).unwrap();
        assert!(
            shown.chars().all(|c| !c.is_control() || c == '\n'),
            "{shown:?}"
        );
    }

    #[test]
    fn only_a_person_at_a_terminal_is_asked() {
        let all = [true; 3];
        assert!(may_ask(OutputFormat::Human, all));
        for format in [OutputFormat::Json, OutputFormat::Csv] {
            assert!(!may_ask(format, all));
        }
        for piped in 0..3 {
            let mut terminals = all;
            terminals[piped] = false;
            assert!(!may_ask(OutputFormat::Human, terminals), "{piped}");
        }
    }
}
