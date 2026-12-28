//! Offline company-name hints and tables shared by the CLI and the MCP server.

use std::fmt;
use std::time::Duration;
use stockwise_types::InstrumentId;

/// Maximum number of suggestions shown in an unknown-symbol error.
pub const MOST_MATCHES: usize = 3;

/// Maximum time an error waits for a Yahoo symbol search.
pub const SEARCH_LIMIT: Duration = Duration::from_secs(4);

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

/// One listing that a typed name may mean.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    /// Instrument symbol to suggest.
    pub symbol: String,
    /// Short label or company name; empty when only the symbol is known.
    pub name: String,
}

impl fmt::Display for Match {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.name.as_str() {
            "" => f.write_str(&self.symbol),
            name => write!(f, "{} ({name})", self.symbol),
        }
    }
}

/// Format matches as `(did you mean A, B?)`.
#[must_use]
pub fn did_you_mean(matches: &[Match]) -> String {
    let matches: Vec<String> = matches.iter().map(ToString::to_string).collect();
    format!("(did you mean {}?)", matches.join(", "))
}

/// Every ticker the alias table can produce, for shell completion.
pub fn known_tickers() -> impl Iterator<Item = &'static str> {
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

/// Look up an unambiguous alias for `name`.
#[must_use]
pub fn find_alias(name: &str) -> Option<&'static str> {
    find(ALIASES, name)
}

/// Look up an ambiguous company name whose listings must be chosen explicitly.
#[must_use]
pub fn find_ambiguous(name: &str) -> Option<&'static str> {
    find(AMBIGUOUS, name)
}

/// Look up a real US ticker that is often typed meaning another listing.
#[must_use]
pub fn find_listed(name: &str) -> Option<&'static str> {
    find(LISTED, name)
}

/// Parse a table value such as `TMPV.NS (passenger) or TMCV.NS (commercial)` into matches.
#[must_use]
pub fn choices(tickers: &str) -> Vec<Match> {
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

/// The symbol without the ending of an Indian exchange.
#[must_use]
pub fn name_of(id: &InstrumentId) -> &str {
    let symbol = id.symbol();
    symbol
        .strip_suffix(".NS")
        .or_else(|| symbol.strip_suffix(".BO"))
        .unwrap_or(symbol)
}

/// What the tables know under the name of `id`, without `id` itself.
#[must_use]
pub fn table_matches(id: &InstrumentId) -> Vec<Match> {
    let mut matches = table_matches_for_name(name_of(id));
    matches.retain(|found| found.symbol.parse().ok().as_ref() != Some(id));
    matches
}

/// What the tables know under `name` (spaces ignored).
#[must_use]
pub fn table_matches_for_name(name: &str) -> Vec<Match> {
    [ALIASES, AMBIGUOUS, LISTED]
        .into_iter()
        .find_map(|table| find(table, name))
        .map(choices)
        .unwrap_or_default()
}

/// Whether `id` is a word such as `SUZLON` that fits no US ticker. Not `^FTSE`, `GC=F`, `VOD.L` or
/// `NSE:INFY`.
#[must_use]
pub fn names_no_market(id: &InstrumentId) -> bool {
    let plain = |c: char| c.is_alphanumeric() || matches!(c, '&' | '-');
    let word = id.venue() == "AUTO" && id.symbol().chars().all(plain);
    word && id.quote_currency().is_err()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_do_not_overlap_other_tables_and_parse() {
        for (name, ticker) in ALIASES {
            assert!(find_listed(name).is_none() && find_ambiguous(name).is_none());
            assert!(ticker.parse::<InstrumentId>().is_ok(), "{ticker}");
        }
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
}
