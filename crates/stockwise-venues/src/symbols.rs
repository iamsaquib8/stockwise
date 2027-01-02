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

/// BSE equity and SME groups recognized from exchange files and metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BseGroup {
    /// Large-cap, liquid main-board equity.
    A,
    /// Other main-board equity.
    B,
    /// Equity group `E`.
    E,
    /// Trade-to-Trade (delivery-only; no intraday/margin).
    T,
    /// BSE-only smaller equity group.
    X,
    /// BSE-only Trade-to-Trade (delivery-only; no intraday/margin).
    XT,
    /// Surveillance / non-compliance Trade-to-Trade group.
    Z,
    /// Partly paid / surveillance Trade-to-Trade group.
    ZP,
    /// Group `P`.
    P,
    /// BSE SME main board.
    M,
    /// BSE SME Trade-to-Trade (delivery-only; no intraday/margin).
    MT,
    /// BSE SME equity segment.
    MS,
}

impl BseGroup {
    /// Parse a BSE group code, ignoring case and surrounding whitespace.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "A" => Some(Self::A),
            "B" => Some(Self::B),
            "E" => Some(Self::E),
            "T" => Some(Self::T),
            "X" => Some(Self::X),
            "XT" => Some(Self::XT),
            "Z" => Some(Self::Z),
            "ZP" => Some(Self::ZP),
            "P" => Some(Self::P),
            "M" => Some(Self::M),
            "MT" => Some(Self::MT),
            "MS" => Some(Self::MS),
            _ => None,
        }
    }

    /// The canonical uppercase BSE group code.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::A => "A",
            Self::B => "B",
            Self::E => "E",
            Self::T => "T",
            Self::X => "X",
            Self::XT => "XT",
            Self::Z => "Z",
            Self::ZP => "ZP",
            Self::P => "P",
            Self::M => "M",
            Self::MT => "MT",
            Self::MS => "MS",
        }
    }

    /// Whether settlement is Trade-to-Trade (delivery-only; intraday and margin disallowed).
    #[must_use]
    pub const fn is_trade_to_trade(self) -> bool {
        matches!(self, Self::T | Self::XT | Self::MT | Self::Z | Self::ZP)
    }

    /// Whether the group belongs to the BSE SME board.
    #[must_use]
    pub const fn is_sme(self) -> bool {
        matches!(self, Self::M | Self::MT | Self::MS)
    }

    /// Factual trading warning for delivery-only, SME, or BSE-only small-cap groups.
    #[must_use]
    pub const fn warning(self) -> Option<&'static str> {
        match self {
            Self::T | Self::XT => Some(
                "Trade-to-Trade group (delivery-only; intraday and margin orders are disallowed)",
            ),
            Self::MT => {
                Some("BSE SME Trade-to-Trade group (delivery-only, thin liquidity, lot-size rules)")
            }
            Self::Z | Self::ZP => {
                Some("surveillance Trade-to-Trade group (delivery-only; high liquidity risk)")
            }
            Self::M | Self::MS => {
                Some("BSE SME board (thin liquidity, wider spreads, lot-size rules)")
            }
            Self::X => Some("BSE-only small/micro-cap group (check turnover and circuit bands)"),
            Self::A | Self::B | Self::E | Self::P => None,
        }
    }
}

/// Whether `raw` is a 6-digit BSE numeric scrip code (starting with `5`, e.g. `500325`).
#[must_use]
pub fn is_bse_scrip_code(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.len() == 6 && trimmed.starts_with('5') && trimmed.bytes().all(|b| b.is_ascii_digit())
}

/// Normalize a BSE numeric scrip code (`500325`, `500325.BO`, `BSE:500325`, or `BSE:500325.BO`) to `500325.BO`.
#[must_use]
pub fn normalize_bse_scrip(raw: &str) -> Option<String> {
    let upper = raw.trim().to_ascii_uppercase();
    let without_prefix = upper
        .strip_prefix("BSE:")
        .or_else(|| upper.strip_prefix("BSE_EQ:"))
        .unwrap_or(&upper);
    let stem = without_prefix.strip_suffix(".BO").unwrap_or(without_prefix);
    is_bse_scrip_code(stem).then(|| format!("{stem}.BO"))
}

/// Whether `id` names a BSE listing (`.BO` suffix or `BSE` / `BSE_EQ` venue).
#[must_use]
pub fn is_bse_listing(id: &InstrumentId) -> bool {
    id.symbol().ends_with(".BO") || id.venue().starts_with("BSE")
}

/// Extract the 6-digit BSE scrip code from `id` when it is a numeric BSE listing (e.g. `500325.BO`).
#[must_use]
pub fn bse_scrip_code(id: &InstrumentId) -> Option<&str> {
    if !is_bse_listing(id) {
        return None;
    }
    let stem = id.symbol().strip_suffix(".BO").unwrap_or(id.symbol());
    is_bse_scrip_code(stem).then_some(stem)
}

/// Concise warning about BSE-specific settlement, SME, or liquidity/circuit risk.
///
/// Returns `None` for non-BSE instruments. When `group` is `None`, still flags BSE listings
/// (especially numeric `5xxxxx.BO` scrip codes) because StockWise does not bundle the live
/// BSE surveillance/group master.
#[must_use]
pub fn bse_listing_warning(
    id: &InstrumentId,
    group: Option<BseGroup>,
    intraday: bool,
) -> Option<String> {
    if !is_bse_listing(id) {
        return None;
    }
    if let Some(group) = group {
        if let Some(warn) = group.warning() {
            let extra = if intraday && group.is_trade_to_trade() {
                "; intraday order not permitted on delivery-only segment"
            } else {
                ""
            };
            return Some(format!(
                "{id} is in BSE group {}: {warn}{extra}",
                group.as_str()
            ));
        }
        return None;
    }
    let kind = if bse_scrip_code(id).is_some() {
        "BSE numeric scrip code"
    } else {
        "BSE listing"
    };
    let intraday_note = if intraday {
        "; confirm it is not in a delivery-only (T/XT/MT/Z) group before placing an intraday order"
    } else {
        ""
    };
    Some(format!(
        "{id} ({kind}): verify BSE group (T/XT/Z are delivery-only), price band (5%/10% circuits), and daily turnover{intraday_note}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bse_scrip_and_group_helpers_behave_as_documented() {
        assert!(is_bse_scrip_code("500325"));
        assert!(is_bse_scrip_code("543210"));
        assert!(!is_bse_scrip_code("400325"));
        assert!(!is_bse_scrip_code("50032"));
        assert!(!is_bse_scrip_code("5003250"));
        assert!(!is_bse_scrip_code("INFY"));

        assert_eq!(normalize_bse_scrip("500325").as_deref(), Some("500325.BO"));
        assert_eq!(
            normalize_bse_scrip(" 500325.bo ").as_deref(),
            Some("500325.BO")
        );
        assert_eq!(
            normalize_bse_scrip("BSE:500325").as_deref(),
            Some("500325.BO")
        );
        assert_eq!(
            normalize_bse_scrip("BSE:500325.BO").as_deref(),
            Some("500325.BO")
        );
        assert_eq!(
            normalize_bse_scrip("bse_eq:500325.bo").as_deref(),
            Some("500325.BO")
        );
        assert_eq!(normalize_bse_scrip("INFY.NS"), None);

        let scrip: InstrumentId = "500325.BO".parse().unwrap();
        let named: InstrumentId = "INFY.BO".parse().unwrap();
        let nse: InstrumentId = "INFY.NS".parse().unwrap();
        assert!(is_bse_listing(&scrip));
        assert!(is_bse_listing(&named));
        assert!(!is_bse_listing(&nse));
        assert_eq!(bse_scrip_code(&scrip), Some("500325"));
        assert_eq!(bse_scrip_code(&named), None);
        assert_eq!(bse_scrip_code(&nse), None);

        for t2t in ["T", "XT", "MT", "Z", "ZP"] {
            let g = BseGroup::parse(t2t).unwrap();
            assert!(g.is_trade_to_trade(), "{t2t}");
            assert!(g.warning().is_some(), "{t2t}");
        }
        for sme in ["M", "MT", "MS"] {
            let g = BseGroup::parse(sme).unwrap();
            assert!(g.is_sme(), "{sme}");
        }
        assert_eq!(BseGroup::parse("a"), Some(BseGroup::A));
        assert_eq!(BseGroup::parse("A").unwrap().warning(), None);
        assert_eq!(bse_listing_warning(&nse, None, false), None);
        assert!(
            bse_listing_warning(&scrip, None, true)
                .unwrap()
                .contains("intraday")
        );
        assert!(
            bse_listing_warning(&named, Some(BseGroup::XT), true)
                .unwrap()
                .contains("delivery-only")
        );
        assert_eq!(bse_listing_warning(&named, Some(BseGroup::A), false), None);
    }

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
