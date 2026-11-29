use crate::clock::{HolidayTable, Session, TzRule};
use crate::i18n::{Msg, t};
use crate::tax;
use clap::ValueEnum;
use clap::builder::PossibleValue;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Market {
    /// US stock market (NYSE/NASDAQ)
    Us,
    /// Indian stock market (NSE/BSE)
    In,
    /// Crypto, trades 24/7: BTC → BTC-USD (BTC-INR with --quote-currency inr)
    Crypto,
    /// Currency pairs, 24x5: USDINR → USDINR=X
    Fx,
    /// Gold and silver: COMEX futures (GOLD → GC=F), Indian gold/silver
    /// ETFs and Sovereign Gold Bonds (bare tickers → NSE)
    Commodity,
    /// A stock exchange from the global market table (`-m uk`, `-m jp`, ...)
    Global(Exchange),
}

/// Every `-m` value, in `--help` order.
const ALL_MARKETS: [Market; 12] = [
    Market::Us,
    Market::In,
    Market::Crypto,
    Market::Fx,
    Market::Commodity,
    Market::Global(Exchange::Uk),
    Market::Global(Exchange::De),
    Market::Global(Exchange::Jp),
    Market::Global(Exchange::Hk),
    Market::Global(Exchange::Sg),
    Market::Global(Exchange::Ca),
    Market::Global(Exchange::Au),
];

// Written by hand (not derived) because the global exchanges come from the
// market table: `-m uk` is `Market::Global(Exchange::Uk)`.
impl ValueEnum for Market {
    fn value_variants<'a>() -> &'a [Self] {
        &ALL_MARKETS
    }

    fn to_possible_value(&self) -> Option<PossibleValue> {
        Some(match self {
            Market::Us => PossibleValue::new("us").help("US stock market (NYSE/NASDAQ)"),
            Market::In => PossibleValue::new("in")
                .alias("india")
                .help("Indian stock market (NSE/BSE)"),
            Market::Crypto => PossibleValue::new("crypto")
                .help("Crypto, trades 24/7: BTC → BTC-USD (BTC-INR with --quote-currency inr)"),
            Market::Fx => PossibleValue::new("fx")
                .alias("forex")
                .help("Currency pairs, 24x5: USDINR → USDINR=X"),
            Market::Commodity => PossibleValue::new("commodity")
                .aliases(["commodities", "gold"])
                .help("Gold and silver: GOLD → GC=F (COMEX); ETFs and SGBs → NSE"),
            Market::Global(x) => {
                let info = x.info();
                PossibleValue::new(info.code)
                    .aliases(info.aliases.iter().copied())
                    .help(info.help)
            }
        })
    }
}

/// A stock exchange outside India and the US. Everything StockWise knows
/// about it lives in its [`MarketInfo`] row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Exchange {
    Uk,
    De,
    Jp,
    Hk,
    Sg,
    Ca,
    Au,
}

impl Exchange {
    pub const ALL: [Exchange; 7] = [
        Exchange::Uk,
        Exchange::De,
        Exchange::Jp,
        Exchange::Hk,
        Exchange::Sg,
        Exchange::Ca,
        Exchange::Au,
    ];

    /// This exchange's row in [`GLOBAL_MARKETS`].
    pub fn info(self) -> &'static MarketInfo {
        &GLOBAL_MARKETS[self as usize]
    }
}

/// One row of the market table: symbols, currency, benchmark and sector
/// lists, session hours and the holiday calendar of a stock exchange.
pub struct MarketInfo {
    /// The `-m` value (`uk`) and, upper-cased, the id saved in data files.
    pub code: &'static str,
    /// Other `-m` spellings (`gb`, `lse`, `london`).
    pub aliases: &'static [&'static str],
    /// One line for `--help`.
    pub help: &'static str,
    /// English country name; the stable key in JSON (`United Kingdom`).
    pub country: &'static str,
    /// Short localized name for titles.
    pub title: Msg,
    /// `London Stock Exchange`.
    pub exchange_name: &'static str,
    /// `LSE`.
    pub short: &'static str,
    /// Yahoo Finance suffix bare tickers get (`VOD` → `VOD.L`).
    pub suffix: &'static str,
    /// Numeric tickers are zero-padded to this many digits (HKEX: `5` →
    /// `0005.HK`); 0 leaves them alone.
    pub pad_digits: usize,
    /// ISO code of the market's currency.
    pub currency: &'static str,
    /// The unit Yahoo quotes shares in, when it is a minor unit of
    /// `currency` (London: `GBp`, pence).
    pub quote_unit: Option<&'static str>,
    /// Benchmark indices; the first is the market's main index.
    pub indices: &'static [(&'static str, &'static str)],
    /// Sector indices or ETFs, where Yahoo carries a usable set.
    pub sectors: &'static [(&'static str, &'static str)],
    /// Large caps scanned by movers, screeners and the bots.
    pub universe: &'static [&'static str],
    /// Time zone and regular trading hours.
    pub session: Session,
    /// Trading holidays and half days (see `clock.rs`).
    pub holidays: HolidayTable,
    /// Capital-gains rules `stockwise tax` can apply, if any.
    pub tax: Option<tax::Country>,
}

impl MarketInfo {
    /// The Yahoo symbol for a bare ticker on this exchange.
    pub fn yahoo_symbol(&self, ticker: &str) -> String {
        let ticker = ticker.trim().to_ascii_uppercase();
        let numeric = !ticker.is_empty() && ticker.chars().all(|c| c.is_ascii_digit());
        let ticker = if self.pad_digits > 0 && numeric {
            // `00700` and `700` are both Tencent: 0700.HK.
            let bare = ticker.trim_start_matches('0');
            format!("{:0>width$}", bare, width = self.pad_digits)
        } else {
            ticker
        };
        format!("{}{}", ticker, self.suffix)
    }

    /// The market's main index (`^FTSE`, "FTSE 100").
    pub fn benchmark(&self) -> (&'static str, &'static str) {
        self.indices[0]
    }
}

/// The global market table, in [`Exchange`] order. Each universe is the
/// exchange's main index (`global_lists.rs`); holiday tables live in
/// `clock.rs`.
pub static GLOBAL_MARKETS: [MarketInfo; 7] = [
    MarketInfo {
        code: "uk",
        aliases: &["gb", "lse", "london"],
        help: "London Stock Exchange: VOD → VOD.L (prices in pence, GBp)",
        country: "United Kingdom",
        title: Msg::MarketUk,
        exchange_name: "London Stock Exchange",
        short: "LSE",
        suffix: ".L",
        pad_digits: 0,
        currency: "GBP",
        quote_unit: Some("GBp"),
        indices: &[
            ("^FTSE", "FTSE 100"),
            ("^FTMC", "FTSE 250"),
            ("^FTAS", "FTSE All-Share"),
        ],
        sectors: &[],
        universe: crate::global_lists::FTSE350,
        session: Session {
            tz: TzRule::Eu(0),
            tz_label: "London",
            open: (8, 0),
            close: (16, 30),
            lunch: None,
            half_day_close: Some((12, 30)),
        },
        holidays: crate::clock::LSE,
        tax: Some(tax::Country::Uk),
    },
    MarketInfo {
        code: "de",
        aliases: &["germany", "xetra", "frankfurt"],
        help: "Deutsche Börse Xetra: SAP → SAP.DE (EUR)",
        country: "Germany",
        title: Msg::MarketDe,
        exchange_name: "Deutsche Börse Xetra",
        short: "Xetra",
        suffix: ".DE",
        pad_digits: 0,
        currency: "EUR",
        quote_unit: None,
        indices: &[
            ("^GDAXI", "DAX"),
            ("^MDAXI", "MDAX"),
            ("^SDAXI", "SDAX"),
            ("^TECDAX", "TecDAX"),
        ],
        sectors: &[],
        universe: crate::global_lists::DAX_MDAX,
        session: Session {
            tz: TzRule::Eu(1),
            tz_label: "Frankfurt",
            open: (9, 0),
            close: (17, 30),
            lunch: None,
            half_day_close: None,
        },
        holidays: crate::clock::XETRA,
        tax: None,
    },
    MarketInfo {
        code: "jp",
        aliases: &["japan", "tse", "tokyo"],
        help: "Tokyo Stock Exchange: 7203 → 7203.T (JPY)",
        country: "Japan",
        title: Msg::MarketJp,
        exchange_name: "Tokyo Stock Exchange",
        short: "TSE",
        suffix: ".T",
        pad_digits: 0,
        currency: "JPY",
        quote_unit: None,
        indices: &[("^N225", "Nikkei 225"), ("1306.T", "TOPIX (1306 ETF)")],
        // NEXT FUNDS TOPIX-17 sector ETFs.
        sectors: &[
            ("1617.T", "Foods"),
            ("1618.T", "Energy"),
            ("1619.T", "Construction"),
            ("1620.T", "Materials & Chem."),
            ("1621.T", "Pharma"),
            ("1622.T", "Autos"),
            ("1623.T", "Steel & Metals"),
            ("1624.T", "Machinery"),
            ("1625.T", "Electronics"),
            ("1626.T", "IT & Services"),
            ("1627.T", "Power & Gas"),
            ("1628.T", "Transport"),
            ("1629.T", "Trading Cos."),
            ("1630.T", "Retail"),
            ("1631.T", "Banks"),
            ("1632.T", "Financials"),
            ("1633.T", "Real Estate"),
        ],
        universe: crate::global_lists::NIKKEI225,
        session: Session {
            tz: TzRule::Fixed(9 * 60),
            tz_label: "JST",
            open: (9, 0),
            close: (15, 30),
            lunch: Some(((11, 30), (12, 30))),
            half_day_close: None,
        },
        holidays: crate::clock::JPX,
        tax: None,
    },
    MarketInfo {
        code: "hk",
        aliases: &["hongkong", "hkex"],
        help: "Hong Kong Exchange: 5 → 0005.HK, 700 → 0700.HK (HKD)",
        country: "Hong Kong",
        title: Msg::MarketHk,
        exchange_name: "Hong Kong Exchanges",
        short: "HKEX",
        suffix: ".HK",
        pad_digits: 4,
        currency: "HKD",
        quote_unit: None,
        indices: &[
            ("^HSI", "Hang Seng"),
            ("^HSCE", "HS China Enterprises"),
            ("HSTECH.HK", "Hang Seng TECH"),
        ],
        sectors: &[
            ("^HSNF", "Finance"),
            ("^HSNU", "Utilities"),
            ("^HSNP", "Properties"),
            ("^HSNC", "Commerce & Industry"),
        ],
        universe: crate::global_lists::HANG_SENG,
        session: Session {
            tz: TzRule::Fixed(8 * 60),
            tz_label: "HKT",
            open: (9, 30),
            close: (16, 0),
            lunch: Some(((12, 0), (13, 0))),
            half_day_close: Some((12, 0)),
        },
        holidays: crate::clock::HKEX,
        tax: None,
    },
    MarketInfo {
        code: "sg",
        aliases: &["singapore", "sgx"],
        help: "Singapore Exchange: D05 → D05.SI (SGD)",
        country: "Singapore",
        title: Msg::MarketSg,
        exchange_name: "Singapore Exchange",
        short: "SGX",
        suffix: ".SI",
        pad_digits: 0,
        currency: "SGD",
        quote_unit: None,
        indices: &[("^STI", "Straits Times")],
        sectors: &[],
        universe: crate::global_lists::STI,
        session: Session {
            tz: TzRule::Fixed(8 * 60),
            tz_label: "SGT",
            open: (9, 0),
            close: (17, 0),
            lunch: Some(((12, 0), (13, 0))),
            half_day_close: Some((12, 0)),
        },
        holidays: crate::clock::SGX,
        tax: None,
    },
    MarketInfo {
        code: "ca",
        aliases: &["canada", "tsx", "toronto"],
        help: "Toronto Stock Exchange: RY → RY.TO (CAD)",
        country: "Canada",
        title: Msg::MarketCa,
        exchange_name: "Toronto Stock Exchange",
        short: "TSX",
        suffix: ".TO",
        pad_digits: 0,
        currency: "CAD",
        quote_unit: None,
        indices: &[("^GSPTSE", "S&P/TSX Composite")],
        // iShares S&P/TSX capped sector ETFs.
        sectors: &[
            ("XFN.TO", "Financials"),
            ("XEG.TO", "Energy"),
            ("XMA.TO", "Materials"),
            ("XIT.TO", "Technology"),
            ("XUT.TO", "Utilities"),
            ("XST.TO", "Cons. Staples"),
            ("XRE.TO", "Real Estate"),
            ("XGD.TO", "Gold Miners"),
        ],
        universe: crate::global_lists::TSX_COMPOSITE,
        session: Session {
            tz: TzRule::UsEastern,
            tz_label: "ET",
            open: (9, 30),
            close: (16, 0),
            lunch: None,
            half_day_close: Some((13, 0)),
        },
        holidays: crate::clock::TSX,
        tax: None,
    },
    MarketInfo {
        code: "au",
        aliases: &["australia", "asx", "sydney"],
        help: "Australian Securities Exchange: BHP → BHP.AX (AUD)",
        country: "Australia",
        title: Msg::MarketAu,
        exchange_name: "Australian Securities Exchange",
        short: "ASX",
        suffix: ".AX",
        pad_digits: 0,
        currency: "AUD",
        quote_unit: None,
        indices: &[
            ("^AXJO", "S&P/ASX 200"),
            ("^AORD", "All Ordinaries"),
            ("^AXKO", "S&P/ASX 300"),
        ],
        // S&P/ASX 200 sector indices.
        sectors: &[
            ("^AXFJ", "Financials"),
            ("^AXMJ", "Materials"),
            ("^AXEJ", "Energy"),
            ("^AXHJ", "Health Care"),
            ("^AXIJ", "Info Tech"),
            ("^AXDJ", "Cons. Discret."),
            ("^AXSJ", "Cons. Staples"),
            ("^AXNJ", "Industrials"),
            ("^AXUJ", "Utilities"),
            ("^AXPJ", "A-REIT"),
            ("^AXTJ", "Communication"),
        ],
        universe: crate::global_lists::ASX200,
        session: Session {
            tz: TzRule::AuEastern,
            tz_label: "Sydney",
            open: (10, 0),
            close: (16, 0),
            lunch: None,
            half_day_close: Some((14, 10)),
        },
        holidays: crate::clock::ASX,
        tax: None,
    },
];

/// The global exchange a Yahoo symbol trades on: from its suffix (`VOD.L`
/// → UK) or, for an index, from the market table (`^N225` → Japan).
pub fn exchange_of(symbol: &str) -> Option<Exchange> {
    let upper = symbol.trim().to_ascii_uppercase();
    Exchange::ALL.into_iter().find(|x| {
        let info = x.info();
        upper.ends_with(info.suffix)
            || info
                .indices
                .iter()
                .chain(info.sectors)
                .any(|(s, _)| s.eq_ignore_ascii_case(&upper))
    })
}

/// The market a symbol itself trades in, for session logic (hours, closes,
/// bars per year). Crypto and FX pairs have no exchange session, futures
/// (`GC=F`) are commodities, and everything else follows its suffix or index
/// name. `fallback` (the command's market) is used only when the symbol says
/// nothing, so `levels BTC-USD` is never judged by Indian market hours.
pub fn market_of_symbol(symbol: &str, fallback: Market) -> Market {
    let upper = symbol.trim().to_ascii_uppercase();
    match AssetClass::of(&upper) {
        AssetClass::Crypto => Market::Crypto,
        AssetClass::Fx => Market::Fx,
        _ if upper.ends_with("=F") => Market::Commodity,
        _ => crate::alerts::alert_market(&upper).unwrap_or(fallback),
    }
}

/// What kind of instrument a Yahoo symbol is. Decides how prices are
/// formatted (crypto and FX need more decimals) and whether exchange hours
/// apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssetClass {
    Stock,
    Index,
    Crypto,
    Fx,
}

/// Currencies a crypto pair can be quoted in on Yahoo (`BTC-USD`, `ETH-INR`).
const CRYPTO_QUOTES: &[&str] = &["USD", "INR", "EUR", "GBP", "JPY", "USDT", "BTC", "ETH"];

impl AssetClass {
    pub fn of(symbol: &str) -> Self {
        let upper = symbol.trim().to_ascii_uppercase();
        if upper.starts_with('^') || upper == DOLLAR_INDEX {
            return AssetClass::Index;
        }
        if upper.ends_with("=X") {
            return AssetClass::Fx;
        }
        // `BTC-USD` is crypto, `BRK-B` and `BAJAJ-AUTO.NS` are stocks.
        if !upper.contains('.')
            && let Some((base, quote)) = upper.rsplit_once('-')
            && !base.is_empty()
            && CRYPTO_QUOTES.contains(&quote)
        {
            return AssetClass::Crypto;
        }
        AssetClass::Stock
    }

    /// Whether the instrument trades around the clock (no exchange session).
    pub fn trades_24x7(self) -> bool {
        self == AssetClass::Crypto
    }
}

static QUOTE_CURRENCY: OnceLock<String> = OnceLock::new();

/// Set the currency bare crypto tickers are quoted in (`--quote-currency`).
/// Only the first call wins; it is made once at startup.
pub fn set_quote_currency(code: &str) {
    let code = code.trim().to_ascii_uppercase();
    if !code.is_empty() {
        let _ = QUOTE_CURRENCY.set(code);
    }
}

/// Currency for bare crypto tickers: `USD` unless `--quote-currency` or
/// `STOCKWISE_QUOTE_CURRENCY` says otherwise.
pub fn quote_currency() -> &'static str {
    QUOTE_CURRENCY.get().map(String::as_str).unwrap_or("USD")
}

/// Normalise a user-typed symbol for Yahoo Finance.
///
/// In the Indian market a bare ticker gets the NSE suffix (`TCS` → `TCS.NS`)
/// and a bare BSE scrip code the BSE one (`500325` → `500325.BO`; NSE
/// symbols are never all digits). Symbols that already say where they trade
/// are passed through untouched:
/// an exchange suffix (`RELIANCE.BO`, `VOD.L`), an index (`^NSEI`), or a
/// currency/futures pair (`USDINR=X`, `BTC-USD`).
///
/// In the crypto market a bare coin gets the quote currency (`BTC` →
/// `BTC-USD`); in the FX market a pair gets Yahoo's `=X` suffix (`USDINR`,
/// `usd/inr` → `USDINR=X`). A global exchange adds its suffix from the
/// market table (`-m uk VOD` → `VOD.L`, `-m hk 5` → `0005.HK`). The
/// commodity market knows `GOLD` and `SILVER` (COMEX futures `GC=F`,
/// `SI=F`); other bare tickers are NSE-listed ETFs and bonds (`GOLDBEES` →
/// `GOLDBEES.NS`).
///
/// In every market a symbol in a StockWise namespace (`MF:120503`,
/// `MF:INF179K01UT0`) is kept as typed, upper-cased: it is not a Yahoo
/// ticker, so no exchange suffix belongs on it.
pub fn resolve_symbol(symbol: &str, market: Market) -> String {
    resolve_symbol_in(symbol, market, quote_currency())
}

/// `MF:120503` (a mutual fund by AMFI code), `MF:INF179K01UT0` (by ISIN): a
/// `PREFIX:ID` symbol StockWise prices itself. Yahoo tickers never contain
/// a colon.
pub fn is_namespaced(symbol: &str) -> bool {
    symbol.contains(':')
}

/// `PREFIX:ID` upper-cased, with stray spaces around the colon removed.
fn namespaced(upper: &str) -> Option<String> {
    let (prefix, id) = upper.split_once(':')?;
    Some(format!("{}:{}", prefix.trim(), id.trim()))
}

/// A namespaced symbol that an older StockWise stored with a market suffix
/// (`MF:120503.NS`, `MF:120503-USD`, `MF:INF179K01UT0.L`), repaired; None
/// when `symbol` needs no repair. Idempotent: a repaired symbol has no
/// suffix left to strip.
pub fn repair_namespaced(symbol: &str) -> Option<String> {
    let upper = symbol.trim().to_uppercase();
    if !is_namespaced(&upper) {
        return None;
    }
    let crypto: Vec<String> = CRYPTO_QUOTES.iter().map(|q| format!("-{q}")).collect();
    let suffixes = [".NS", ".BO"]
        .into_iter()
        .chain(GLOBAL_MARKETS.iter().map(|m| m.suffix))
        .chain(crypto.iter().map(String::as_str));
    for suffix in suffixes {
        if let Some(base) = upper.strip_suffix(suffix)
            && base.split_once(':').is_some_and(|(_, id)| !id.is_empty())
        {
            return namespaced(base);
        }
    }
    namespaced(&upper).filter(|fixed| *fixed != symbol)
}

/// Common Indian market ticker aliases, colloquial names, and post-merger/demerger
/// renames mapped to their canonical NSE symbol.
pub fn normalize_india_ticker(upper: &str) -> &str {
    match upper {
        "SBI" | "STATEBANK" => "SBIN",
        "TATAMOTORS" | "TATA MOTORS" | "TATAMOTOR" => "TMPV",
        "ZOMATO" => "ETERNAL",
        "L&T" | "LARSEN" => "LT",
        "HDFC" => "HDFCBANK",
        "ICICI" => "ICICIBANK",
        "KOTAK" => "KOTAKBANK",
        "AXIS" => "AXISBANK",
        "AIRTEL" | "BHARTI" => "BHARTIARTL",
        "BAJAJ" => "BAJFINANCE",
        "LIC" => "LICI",
        "MCDOWELL" | "MCDOWELL-N" => "UNITDSPR",
        "MINDTREE" | "LTIMINDTREE" => "LTIM",
        "ADANIPORT" => "ADANIPORTS",
        other => other,
    }
}

/// Resolve well-known index names (`NIFTY`, `BANKNIFTY`, `SENSEX`, `SP500`,
/// `NASDAQ`, `DOW`, `INDIAVIX`, etc.) directly to their Yahoo Finance index symbols.
pub fn resolve_index_alias(upper: &str, market: Market) -> Option<&'static str> {
    let key: String = upper
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '_' | '-'))
        .collect();
    match key.as_str() {
        "NIFTY" | "NIFTY50" if market == Market::In => Some("^NSEI"),
        "BANKNIFTY" | "NIFTYBANK" if market == Market::In => Some("^NSEBANK"),
        "SENSEX" | "BSESENSEX" if market == Market::In => Some("^BSESN"),
        "FINNIFTY" | "NIFTYFIN" | "NIFTYFINSERVICE" if market == Market::In => {
            Some("NIFTY_FIN_SERVICE.NS")
        }
        "INDIAVIX" if market == Market::In => Some("^INDIAVIX"),
        "NIFTY500" if market == Market::In => Some("^CRSLDX"),
        "NIFTYIT" | "CNXIT" if market == Market::In => Some("^CNXIT"),
        "MIDCPNIFTY" | "NIFTYMIDSELECT" if market == Market::In => Some("NIFTY_MID_SELECT.NS"),
        "SP500" | "S&P500" | "SPX" => Some("^GSPC"),
        "NASDAQ" | "IXIC" => Some("^IXIC"),
        "NASDAQ100" | "NDX" => Some("^NDX"),
        "DJIA" | "DOWJONES" => Some("^DJI"),
        // In the US market DOW is Dow Inc. and DAX the Global X DAX ETF: the
        // bare names mean the indices only elsewhere (DJIA, ^DJI and ^GDAXI
        // always work).
        "DOW" if market != Market::Us => Some("^DJI"),
        "RUSSELL2000" | "RUT" => Some("^RUT"),
        "FTSE" | "FTSE100" => Some("^FTSE"),
        "NIKKEI" | "NIKKEI225" | "N225" => Some("^N225"),
        "DAX" if market != Market::Us => Some("^GDAXI"),
        "HANGSENG" | "HSI" => Some("^HSI"),
        "VIX" if market == Market::In => Some("^INDIAVIX"),
        "VIX" if market == Market::Us => Some("^VIX"),
        _ => None,
    }
}

fn resolve_symbol_in(symbol: &str, market: Market, crypto_quote: &str) -> String {
    let upper = symbol.trim().to_uppercase();
    if let Some(ns) = namespaced(&upper) {
        return ns;
    }
    if matches!(market, Market::In | Market::Us | Market::Global(_))
        && let Some(idx) = resolve_index_alias(&upper, market)
    {
        return idx.to_string();
    }
    let explicit = upper.contains('.')
        || upper.starts_with('^')
        || upper.contains('=')
        || upper.ends_with("-USD")
        || upper.ends_with("-INR");
    match market {
        Market::Us => {
            if let Some(base) = upper.strip_suffix(".A") {
                format!("{base}-A")
            } else if let Some(base) = upper.strip_suffix(".B") {
                format!("{base}-B")
            } else {
                upper
            }
        }
        Market::In if explicit => {
            if let Some(base) = upper.strip_suffix(".NS") {
                format!("{}.NS", normalize_india_ticker(base))
            } else {
                upper
            }
        }
        Market::In if !upper.is_empty() && upper.chars().all(|c| c.is_ascii_digit()) => {
            format!("{}.BO", upper)
        }
        Market::In => format!("{}.NS", normalize_india_ticker(&upper)),
        Market::Crypto if upper.contains('-') || explicit => upper,
        Market::Crypto if upper.contains(['/', '_', ' ']) => {
            // Exchange-style pairs: BTC/USD and eth_inr name BTC-USD / ETH-INR.
            upper
                .split(['/', '_', ' '])
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("-")
        }
        Market::Crypto => format!("{}-{}", upper, crypto_quote),
        // Yahoo lists the US dollar index as `DX-Y.NYB`, not `DXY=X`.
        Market::Fx if matches!(upper.as_str(), "DXY" | "USDX") => DOLLAR_INDEX.to_string(),
        // `^…`, `…=X` and dotted symbols (`DX-Y.NYB`) are already Yahoo symbols.
        Market::Fx if upper.contains(['=', '.']) || upper.starts_with('^') => upper,
        Market::Fx => {
            let pair: String = upper
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .collect();
            format!("{}=X", pair)
        }
        Market::Commodity if explicit => upper,
        Market::Commodity => match commodity_future(&upper) {
            Some(future) => future.to_string(),
            None => format!("{}.NS", upper),
        },
        Market::Global(_) if explicit => upper,
        Market::Global(x) => x.info().yahoo_symbol(&upper),
    }
}

/// COMEX futures for the metal names `-m commodity` understands.
pub fn commodity_future(name: &str) -> Option<&'static str> {
    match name.trim().to_ascii_uppercase().as_str() {
        "GOLD" | "XAU" | "XAUUSD" => Some("GC=F"),
        "SILVER" | "XAG" | "XAGUSD" => Some("SI=F"),
        _ => None,
    }
}

/// Built-in symbol directory for instant offline "Did you mean?" suggestions.
pub const SYMBOL_DIRECTORY: &[(&str, &str)] = &[
    // India (NSE)
    ("RELIANCE.NS", "Reliance Industries"),
    ("TCS.NS", "Tata Consultancy Services"),
    ("HDFCBANK.NS", "HDFC Bank"),
    ("INFY.NS", "Infosys"),
    ("ICICIBANK.NS", "ICICI Bank"),
    ("HINDUNILVR.NS", "Hindustan Unilever"),
    ("SBIN.NS", "State Bank of India"),
    ("BHARTIARTL.NS", "Bharti Airtel"),
    ("ITC.NS", "ITC Limited"),
    ("KOTAKBANK.NS", "Kotak Mahindra Bank"),
    ("LT.NS", "Larsen & Toubro"),
    ("AXISBANK.NS", "Axis Bank"),
    ("ASIANPAINT.NS", "Asian Paints"),
    ("MARUTI.NS", "Maruti Suzuki"),
    ("TITAN.NS", "Titan Company"),
    ("SUNPHARMA.NS", "Sun Pharma"),
    ("TMPV.NS", "Tata Motors Passenger Vehicles"),
    ("BAJFINANCE.NS", "Bajaj Finance"),
    ("BAJAJ-AUTO.NS", "Bajaj Auto"),
    ("WIPRO.NS", "Wipro"),
    ("HCLTECH.NS", "HCL Technologies"),
    ("ONGC.NS", "ONGC"),
    ("NTPC.NS", "NTPC"),
    ("POWERGRID.NS", "Power Grid Corp"),
    ("TATASTEEL.NS", "Tata Steel"),
    ("ADANIENT.NS", "Adani Enterprises"),
    ("ADANIPORTS.NS", "Adani Ports"),
    ("ULTRACEMCO.NS", "UltraTech Cement"),
    ("JSWSTEEL.NS", "JSW Steel"),
    ("TECHM.NS", "Tech Mahindra"),
    ("INDUSINDBK.NS", "IndusInd Bank"),
    ("DRREDDY.NS", "Dr. Reddy's Laboratories"),
    ("ETERNAL.NS", "Eternal (Zomato)"),
    ("LICI.NS", "Life Insurance Corp (LIC)"),
    ("LTIM.NS", "LTIMindtree"),
    ("M&M.NS", "Mahindra & Mahindra"),
    ("^NSEI", "NIFTY 50 Index"),
    ("^NSEBANK", "NIFTY Bank Index"),
    ("^BSESN", "BSE SENSEX Index"),
    // US
    ("AAPL", "Apple Inc. (-m us)"),
    ("MSFT", "Microsoft Corp. (-m us)"),
    ("GOOG", "Alphabet Inc. (-m us)"),
    ("AMZN", "Amazon.com Inc. (-m us)"),
    ("NVDA", "NVIDIA Corp. (-m us)"),
    ("META", "Meta Platforms (-m us)"),
    ("TSLA", "Tesla Inc. (-m us)"),
    ("BRK-B", "Berkshire Hathaway B (-m us)"),
    ("JPM", "JPMorgan Chase (-m us)"),
    ("NFLX", "Netflix Inc. (-m us)"),
    ("AMD", "Advanced Micro Devices (-m us)"),
    ("^GSPC", "S&P 500 Index"),
    ("^IXIC", "NASDAQ Composite"),
    ("^DJI", "Dow Jones Industrial Average"),
];

/// Suggest up to `limit` symbols from the built-in directory whose ticker or
/// company name matches `query` by substring, prefix, or small edit distance.
pub fn suggest_symbols(query: &str, limit: usize) -> Vec<(&'static str, &'static str)> {
    let q = query
        .trim()
        .to_uppercase()
        .trim_end_matches(".NS")
        .trim_end_matches(".BO")
        .to_string();
    if q.is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(usize, &'static str, &'static str)> = Vec::new();
    for &(sym, name) in SYMBOL_DIRECTORY {
        let bare = sym.split('.').next().unwrap_or(sym).trim_start_matches('^');
        let name_upper = name.to_uppercase();
        let score = if bare == q {
            0
        } else if bare.starts_with(&q) || q.starts_with(bare) {
            1
        } else if bare.contains(&q) || name_upper.contains(&q) {
            2
        } else {
            let d = levenshtein(bare, &q);
            if d <= 2 && bare.len() >= 3 {
                2 + d
            } else {
                continue;
            }
        };
        scored.push((score, sym, name));
    }
    scored.sort_by_key(|(s, sym, _)| (*s, *sym));
    scored
        .into_iter()
        .take(limit)
        .map(|(_, sym, name)| (sym, name))
        .collect()
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

/// A resolved symbol that is a BSE scrip code such as `500325.BO`.
pub fn is_bse_scrip_code(symbol: &str) -> bool {
    symbol
        .strip_suffix(".BO")
        .is_some_and(|c| !c.is_empty() && c.chars().all(|c| c.is_ascii_digit()))
}

/// Extra line for a not-found BSE scrip code: Yahoo has no such ticker.
pub const BSE_CODE_HINT: &str = "BSE scrip codes are not looked up; use the ticker, e.g. RELIANCE or RELIANCE.BO (or set STOCKWISE_DATA_PROVIDER=bse)";

/// Hint shown when a symbol is not found, pointing at the most common cause:
/// a US ticker looked up in the default Indian market.
pub fn not_found_hint(market: Market) -> &'static str {
    t(match market {
        Market::In => Msg::HintNotFoundIn,
        Market::Us => Msg::HintNotFoundUs,
        Market::Crypto => Msg::HintNotFoundCrypto,
        Market::Fx => Msg::HintNotFoundFx,
        Market::Commodity => Msg::HintNotFoundCommodity,
        Market::Global(_) => Msg::HintNotFoundGlobal,
    })
}

impl Market {
    /// Short name for titles: "India", "US", "Crypto", "FX", "Japan".
    pub fn label(self) -> &'static str {
        match self {
            Market::In => "India",
            Market::Us => "US",
            Market::Crypto => "Crypto",
            Market::Fx => "FX",
            Market::Commodity => "Commodities",
            Market::Global(x) => x.info().country,
        }
    }

    /// The `-m` spelling (`in`, `us`, `uk`, `commodity`).
    pub fn code(self) -> &'static str {
        match self {
            Market::In => "in",
            Market::Us => "us",
            Market::Crypto => "crypto",
            Market::Fx => "fx",
            Market::Commodity => "commodity",
            Market::Global(x) => x.info().code,
        }
    }

    /// The upper-case id saved in data files (`IN`, `US`, `UK`). Parse it
    /// back with `Market::from_str(id, true)`.
    pub fn id(self) -> &'static str {
        match self {
            Market::In => "IN",
            Market::Us => "US",
            Market::Crypto => "CRYPTO",
            Market::Fx => "FX",
            Market::Commodity => "COMMODITY",
            Market::Global(x) => match x {
                Exchange::Uk => "UK",
                Exchange::De => "DE",
                Exchange::Jp => "JP",
                Exchange::Hk => "HK",
                Exchange::Sg => "SG",
                Exchange::Ca => "CA",
                Exchange::Au => "AU",
            },
        }
    }

    /// The market table row of a global exchange; None for India, the US,
    /// crypto, FX and commodities.
    pub fn info(self) -> Option<&'static MarketInfo> {
        match self {
            Market::Global(x) => Some(x.info()),
            _ => None,
        }
    }

    /// Whether this is a stock exchange (with sessions, sectors, fundamentals).
    pub fn is_stock(self) -> bool {
        matches!(self, Market::In | Market::Us | Market::Global(_))
    }

    /// Fail clearly for commands built on stock-exchange concepts — trading
    /// sessions, sectors, fundamentals — instead of running them on coins or
    /// currency pairs.
    pub fn require_stocks(self, command: &str) -> anyhow::Result<()> {
        if self.is_stock() {
            return Ok(());
        }
        anyhow::bail!(
            "`{}` works on stock markets only (-m in, -m us or a global exchange such as -m uk); {} {}",
            command,
            self.label(),
            match self {
                Market::Crypto => "trade 24/7 without sessions, sectors or fundamentals",
                Market::Commodity =>
                    "are futures, ETFs and bonds without sectors or fundamentals — try `stockwise commodity`",
                _ => "trades 24x5 without exchange sessions, sectors or fundamentals",
            }
        )
    }

    /// Like [`Market::require_stocks`], for the bots and the simulator: they
    /// size positions from the capital you type, so they also need prices
    /// in the currency's major unit (London quotes in pence).
    pub fn require_bot_support(self, command: &str) -> anyhow::Result<()> {
        self.require_stocks(command)?;
        if let Some(info) = self.info()
            && let Some(unit) = info.quote_unit
        {
            anyhow::bail!(
                "`{}` sizes positions from the capital you give, and {} prices are quoted in {} \
                 ({} / 100) — not supported for -m {} yet. Quotes, charts, technicals, \
                 backtests and alerts work",
                command,
                info.short,
                unit,
                info.currency,
                info.code
            );
        }
        Ok(())
    }

    /// Like [`Market::require_stocks`], for commands built on sector
    /// indices: some exchanges have no usable set on Yahoo.
    pub fn require_sectors(self, command: &str) -> anyhow::Result<()> {
        self.require_stocks(command)?;
        if self.sectors().is_empty() {
            let with: Vec<&str> = Exchange::ALL
                .iter()
                .filter(|x| !x.info().sectors.is_empty())
                .map(|x| x.info().code)
                .collect();
            anyhow::bail!(
                "`{}` needs sector indices or ETFs, and Yahoo Finance has no usable set for {} — \
                 it works with -m in, -m us and -m {}",
                command,
                self.label(),
                with.join(", -m ")
            );
        }
        Ok(())
    }

    /// Currency symbol for amounts the user types (capital, SIP budget).
    pub fn currency_symbol(self) -> &'static str {
        match self {
            Market::In | Market::Commodity => "\u{20B9}",
            Market::Us | Market::Fx => "$",
            Market::Crypto => currency_symbol(Some(quote_currency())),
            Market::Global(x) => currency_symbol(Some(x.info().currency)),
        }
    }

    /// Symbols scanned by movers, screeners and the bots. For India this is
    /// the NIFTY 500 list saved by the last NSE scan (no request), or the
    /// built-in NIFTY 500 until one has run; for the US the built-in
    /// S&P 1500, and for the other exchanges their main index's members.
    pub fn universe(self) -> Vec<String> {
        let owned = |list: &[&str]| list.iter().map(|s| s.to_string()).collect();
        match self {
            Market::In => saved_nifty500().unwrap_or_else(|| owned(crate::nifty500::NIFTY500)),
            // The S&P Composite 1500: large, mid and small caps.
            Market::Us => [
                crate::sp500::SP500,
                crate::global_lists::SP400,
                crate::global_lists::SP600,
            ]
            .concat()
            .iter()
            .map(|s| s.to_string())
            .collect(),
            Market::Crypto => crypto_majors().into_iter().map(|(s, _)| s).collect(),
            Market::Fx => FX_MAJORS.iter().map(|(s, _)| s.to_string()).collect(),
            Market::Commodity => COMMODITY_UNIVERSE
                .iter()
                .map(|(s, _)| s.to_string())
                .collect(),
            Market::Global(x) => owned(x.info().universe),
        }
    }

    /// Sector indices or ETFs; empty for crypto, FX, commodities and
    /// exchanges without a set on Yahoo.
    pub fn sectors(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Market::In => INDIA_SECTOR_INDICES,
            Market::Us => US_SECTOR_ETFS,
            Market::Crypto | Market::Fx | Market::Commodity => &[],
            Market::Global(x) => x.info().sectors,
        }
    }
}

/// The largest coins, quoted in the active quote currency.
pub fn crypto_majors() -> Vec<(String, &'static str)> {
    let quote = quote_currency();
    CRYPTO_MAJORS
        .iter()
        .map(|(coin, name)| (format!("{}-{}", coin, quote), *name))
        .collect()
}

/// A one-line note on trading hours for 24/7 and 24x5 instruments, or
/// `None` for exchange-listed ones (whose sessions Yahoo already reflects).
pub fn session_note(class: AssetClass, now: chrono::DateTime<chrono::Utc>) -> Option<Msg> {
    use chrono::{Datelike, Timelike, Weekday};
    match class {
        AssetClass::Crypto => Some(Msg::SessionCrypto),
        AssetClass::Fx => {
            // The FX week runs from Sunday ~21:00 UTC to Friday ~21:00 UTC.
            let closed = match now.weekday() {
                Weekday::Sat => true,
                Weekday::Fri => now.hour() >= 21,
                Weekday::Sun => now.hour() < 21,
                _ => false,
            };
            Some(if closed {
                Msg::SessionFxWeekend
            } else {
                Msg::SessionFxOpen
            })
        }
        AssetClass::Stock | AssetClass::Index => None,
    }
}

/// Get the currency symbol for display. London prices come in pence
/// (`GBp`), shown as `GBp 118.20` here; `display::format_price` writes
/// `118.20p`.
pub fn currency_symbol(currency: Option<&str>) -> &'static str {
    match currency {
        Some("INR") => "\u{20B9}",
        Some("EUR") => "\u{20AC}",
        Some("GBP") => "\u{00A3}",
        Some("GBp") | Some("GBX") => "GBp ",
        Some("JPY") => "\u{00A5}",
        Some("HKD") => "HK$",
        Some("SGD") => "S$",
        Some("CAD") => "C$",
        Some("AUD") => "A$",
        Some("CHF") => "CHF ",
        Some("KRW") => "\u{20A9}",
        Some("TWD") => "NT$",
        Some("CNY") => "CN\u{00A5}",
        Some("BRL") => "R$",
        _ => "$",
    }
}

/// Rough US dollars in one unit of `currency` (pence for `GBp`). Used only to
/// compare an amount with a size threshold written in dollars (market cap,
/// cash, insider trades), never for money shown to a user, so an
/// order-of-magnitude rate is enough and is not fetched live. `None` for a
/// currency not in the table: the caller should skip the comparison.
pub fn approx_usd_per_unit(currency: &str) -> Option<f64> {
    Some(match currency {
        "USD" => 1.0,
        "EUR" => 1.08,
        "GBP" => 1.27,
        "GBp" | "GBX" => 0.0127,
        "CHF" => 1.1,
        "CAD" => 0.73,
        "AUD" => 0.65,
        "SGD" => 0.74,
        "HKD" => 0.128,
        "CNY" => 0.14,
        "INR" => 0.0114,
        "JPY" => 0.0067,
        "KRW" => 0.00072,
        "TWD" => 0.031,
        "BRL" => 0.18,
        _ => return None,
    })
}

/// `amount` of `currency` in US dollars, roughly (see
/// [`approx_usd_per_unit`]). `currency` None is taken as dollars, like a bare
/// US ticker.
pub fn approx_usd(amount: f64, currency: Option<&str>) -> Option<f64> {
    Some(amount * approx_usd_per_unit(currency.unwrap_or("USD"))?)
}

/// A minor currency unit Yahoo quotes in, as (major currency, minor units
/// per major unit): London's pence `GBp` (also written `GBX`) → (`GBP`, 100).
pub fn minor_unit(currency: &str) -> Option<(&'static str, f64)> {
    match currency {
        "GBp" | "GBX" => Some(("GBP", 100.0)),
        _ => None,
    }
}

/// `amount` in `currency` expressed in the major unit: 118.2 GBp → 1.182 GBP.
/// Other currencies are returned unchanged.
pub fn to_major(amount: f64, currency: &str) -> (f64, String) {
    match minor_unit(currency) {
        Some((major, per)) => (amount / per, major.to_string()),
        None => (amount, currency.to_string()),
    }
}

/// Check if currency is INR (for lakhs/crores formatting)
pub fn is_inr(currency: Option<&str>) -> bool {
    currency == Some("INR")
}

pub const US_INDICES: &[(&str, &str)] = &[
    ("^GSPC", "S&P 500"),
    ("^DJI", "Dow Jones"),
    ("^IXIC", "NASDAQ"),
    ("^RUT", "Russell 2000"),
    ("^VIX", "VIX"),
    // A yield in percent, not a price (see `views::is_yield`).
    ("^TNX", "US 10Y Treasury"),
];

pub const INDIA_INDICES: &[(&str, &str)] = &[
    ("^NSEI", "NIFTY 50"),
    ("^BSESN", "SENSEX"),
    ("^NSEBANK", "BANK NIFTY"),
    ("^CNXIT", "NIFTY IT"),
];

pub const US_SECTOR_ETFS: &[(&str, &str)] = &[
    ("XLK", "Technology"),
    ("XLF", "Financials"),
    ("XLV", "Healthcare"),
    ("XLY", "Cons. Discret."),
    ("XLP", "Cons. Staples"),
    ("XLE", "Energy"),
    ("XLI", "Industrials"),
    ("XLB", "Materials"),
    ("XLU", "Utilities"),
    ("XLRE", "Real Estate"),
    ("XLC", "Communication"),
];

pub const INDIA_SECTOR_INDICES: &[(&str, &str)] = &[
    ("^CNXIT", "IT"),
    ("^NSEBANK", "Bank"),
    ("^CNXPHARMA", "Pharma"),
    ("^CNXAUTO", "Auto"),
    ("^CNXFMCG", "FMCG"),
    ("^CNXMETAL", "Metal"),
    ("^CNXREALTY", "Realty"),
    ("^CNXENERGY", "Energy"),
];

/// Popular large-cap symbols for the movers feature
pub const US_POPULAR: &[&str] = &[
    "AAPL", "MSFT", "GOOG", "AMZN", "NVDA", "META", "TSLA", "BRK-B", "JPM", "V", "UNH", "XOM",
    "JNJ", "WMT", "MA", "PG", "HD", "COST", "MRK", "ABBV", "CRM", "AVGO", "PEP", "KO", "TMO",
    "ADBE", "NFLX", "CSCO", "ACN", "AMD",
];

pub const INDIA_POPULAR: &[&str] = &[
    "RELIANCE.NS",
    "TCS.NS",
    "HDFCBANK.NS",
    "INFY.NS",
    "ICICIBANK.NS",
    "HINDUNILVR.NS",
    "SBIN.NS",
    "BHARTIARTL.NS",
    "ITC.NS",
    "KOTAKBANK.NS",
    "LT.NS",
    "AXISBANK.NS",
    "ASIANPAINT.NS",
    "MARUTI.NS",
    "TITAN.NS",
    "SUNPHARMA.NS",
    "TMPV.NS", // Tata Motors Passenger Vehicles; TATAMOTORS.NS no longer quotes after the demerger
    "BAJFINANCE.NS",
    "WIPRO.NS",
    "HCLTECH.NS",
    "ONGC.NS",
    "NTPC.NS",
    "POWERGRID.NS",
    "TATASTEEL.NS",
    "ADANIENT.NS",
    "ULTRACEMCO.NS",
    "JSWSTEEL.NS",
    "TECHM.NS",
    "INDUSINDBK.NS",
    "DRREDDY.NS",
];

/// An NSE index whose members a scan covers (`movers`, `heatmap`, `screen`
/// with `--universe`). The member list comes from NSE; the built-in lists
/// below are the offline fallback.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Universe {
    /// NIFTY 50
    #[value(name = "nifty50")]
    Nifty50,
    /// NIFTY NEXT 50
    #[value(name = "niftynext50", alias = "next50")]
    NiftyNext50,
    /// NIFTY 100
    #[value(name = "nifty100")]
    Nifty100,
    /// NIFTY BANK
    #[value(name = "banknifty", alias = "niftybank")]
    BankNifty,
    /// NIFTY IT
    #[value(name = "niftyit")]
    NiftyIt,
    /// NIFTY 500: one bulk NSE request prices every member
    #[value(name = "nifty500")]
    Nifty500,
    /// NIFTY MIDCAP 150
    #[value(name = "midcap150")]
    Midcap150,
    /// NIFTY SMALLCAP 250
    #[value(name = "smallcap250")]
    Smallcap250,
    /// BSE groups A and B (the main board, about 2,500 stocks), from BSE's
    /// end-of-day file
    #[value(name = "bse")]
    Bse,
    /// Every stock listed on BSE (about 4,500, SME and illiquid ones
    /// included), from BSE's end-of-day file
    #[value(name = "all", alias = "bseall")]
    BseAll,
}

impl Universe {
    /// NSE's name for the index (a label for the BSE universes).
    pub fn nse_index(self) -> &'static str {
        match self {
            Universe::Nifty50 => "NIFTY 50",
            Universe::NiftyNext50 => "NIFTY NEXT 50",
            Universe::Nifty100 => "NIFTY 100",
            Universe::BankNifty => "NIFTY BANK",
            Universe::NiftyIt => "NIFTY IT",
            Universe::Nifty500 => "NIFTY 500",
            Universe::Midcap150 => "NIFTY MIDCAP 150",
            Universe::Smallcap250 => "NIFTY SMALLCAP 250",
            Universe::Bse => "BSE A+B",
            Universe::BseAll => "BSE (all)",
        }
    }

    /// BSE listing groups of a whole-exchange universe (`None` for an NSE
    /// index): its stocks come from BSE's end-of-day file, not from NSE.
    pub fn bse_groups(self) -> Option<&'static [&'static str]> {
        match self {
            Universe::Bse => Some(&["A", "B"]),
            Universe::BseAll => Some(crate::providers::bse_bhav::EQUITY_GROUPS),
            _ => None,
        }
    }

    /// What to scan when NSE can't list the members: the built-in large
    /// caps (all NIFTY 50 members, so also inside NIFTY 100), a built-in
    /// list of the sector's members, or for NIFTY 500 the members saved by
    /// an earlier scan, else the built-in list. `None` for indices with no
    /// built-in list.
    pub fn fallback(self) -> Option<Vec<String>> {
        let list: &[&str] = match self {
            Universe::Nifty50 | Universe::Nifty100 => INDIA_POPULAR,
            Universe::BankNifty => BANK_NIFTY,
            Universe::NiftyIt => NIFTY_IT,
            Universe::Nifty500 => return Some(Market::In.universe()),
            Universe::NiftyNext50
            | Universe::Midcap150
            | Universe::Smallcap250
            | Universe::Bse
            | Universe::BseAll => return None,
        };
        Some(list.iter().map(|s| s.to_string()).collect())
    }
}

/// NIFTY BANK members (2025), the offline fallback for `--universe banknifty`.
pub const BANK_NIFTY: &[&str] = &[
    "HDFCBANK.NS",
    "ICICIBANK.NS",
    "SBIN.NS",
    "KOTAKBANK.NS",
    "AXISBANK.NS",
    "INDUSINDBK.NS",
    "BANKBARODA.NS",
    "PNB.NS",
    "CANBK.NS",
    "FEDERALBNK.NS",
    "IDFCFIRSTB.NS",
    "AUBANK.NS",
];

/// NIFTY IT members (2025), the offline fallback for `--universe niftyit`.
pub const NIFTY_IT: &[&str] = &[
    "TCS.NS",
    "INFY.NS",
    "HCLTECH.NS",
    "WIPRO.NS",
    "TECHM.NS",
    "LTIM.NS",
    "PERSISTENT.NS",
    "COFORGE.NS",
    "MPHASIS.NS",
    "OFSS.NS",
];

/// Coins for `markets --crypto` and the crypto universe, without the quote
/// currency (added by `crypto_majors`).
pub const CRYPTO_MAJORS: &[(&str, &str)] = &[
    ("BTC", "Bitcoin"),
    ("ETH", "Ethereum"),
    ("SOL", "Solana"),
    ("XRP", "XRP"),
    ("BNB", "BNB"),
    ("DOGE", "Dogecoin"),
    ("ADA", "Cardano"),
    ("TRX", "TRON"),
];

/// Currency pairs for `markets --fx` and the FX universe.
pub const FX_MAJORS: &[(&str, &str)] = &[
    ("USDINR=X", "USD/INR"),
    ("EURINR=X", "EUR/INR"),
    ("GBPINR=X", "GBP/INR"),
    ("EURUSD=X", "EUR/USD"),
    ("GBPUSD=X", "GBP/USD"),
    ("USDJPY=X", "USD/JPY"),
    // Remittance corridors for Indians abroad (Gulf, Singapore, Japan,
    // Australia, Canada, Switzerland).
    ("AEDINR=X", "AED/INR"),
    ("SGDINR=X", "SGD/INR"),
    ("JPYINR=X", "JPY/INR"),
    ("AUDINR=X", "AUD/INR"),
    ("CADINR=X", "CAD/INR"),
    ("CHFINR=X", "CHF/INR"),
];

/// Yahoo symbol of the ICE US dollar index (`DXY`).
pub const DOLLAR_INDEX: &str = "DX-Y.NYB";

/// Gold and silver for `-m commodity`: COMEX futures (USD per troy ounce)
/// and NSE-listed ETFs (₹ per unit).
pub const COMMODITY_UNIVERSE: &[(&str, &str)] = &[
    ("GC=F", "Gold (COMEX)"),
    ("SI=F", "Silver (COMEX)"),
    ("GOLDBEES.NS", "Nippon India Gold BeES"),
    ("SETFGOLD.NS", "SBI Gold ETF"),
    ("HDFCGOLD.NS", "HDFC Gold ETF"),
    ("SILVERBEES.NS", "Nippon India Silver ETF"),
];

/// Predefined screener categories
pub const SCREENER_CATEGORIES: &[&str] =
    &["undervalued", "growth", "dividend", "momentum", "bluechip"];

// ── Market-cap tiers ──

/// Market-cap bucket shown as a badge and used by `--cap`. India follows the
/// SEBI/AMFI rank convention when index membership is known (cached from
/// NSE index scans) and falls back to rupee cut-offs offline; every other
/// market uses USD-equivalent bands. A display and filtering aid, not a
/// regulatory classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CapTier {
    Mega,
    Large,
    Mid,
    Small,
    Micro,
    /// No market cap, or a currency with no rate in the table.
    Unknown,
}

/// India fallback cut-offs in rupees, from AMFI's half-yearly list that
/// SEBI's categories follow (top 100 companies are large cap, ranks 101-250
/// mid cap, the rest small cap). Rounded from the list dated December 2024:
/// large cap from about ₹1,00,000 Cr, mid cap from about ₹33,200 Cr. AMFI
/// publishes new cut-offs every January and July, so update these values
/// (and the date here) when they move.
pub const INDIA_MEGA_MIN_INR: f64 = 5.0e12; // ₹5,00,000 Cr
pub const INDIA_LARGE_MIN_INR: f64 = 1.0e12; // ₹1,00,000 Cr
pub const INDIA_MID_MIN_INR: f64 = 3.3e11; // ₹33,000 Cr
pub const INDIA_SMALL_MIN_INR: f64 = 1.0e11; // ₹10,000 Cr

/// USD-equivalent bands for every other market.
pub const USD_MEGA_MIN: f64 = 200.0e9;
pub const USD_LARGE_MIN: f64 = 10.0e9;
pub const USD_MID_MIN: f64 = 2.0e9;
pub const USD_SMALL_MIN: f64 = 300.0e6;

impl CapTier {
    /// The USD market-cap range of this tier as `(at least, below)`; `None`
    /// bounds are open. For screeners that filter by market cap.
    pub fn usd_range(self) -> (Option<f64>, Option<f64>) {
        match self {
            CapTier::Mega => (Some(USD_MEGA_MIN), None),
            CapTier::Large => (Some(USD_LARGE_MIN), Some(USD_MEGA_MIN)),
            CapTier::Mid => (Some(USD_MID_MIN), Some(USD_LARGE_MIN)),
            CapTier::Small => (Some(USD_SMALL_MIN), Some(USD_MID_MIN)),
            CapTier::Micro => (None, Some(USD_SMALL_MIN)),
            CapTier::Unknown => (None, None),
        }
    }

    /// Lower-case name stored in `market_snapshots.cap_tier` and `--json`.
    pub fn as_str(self) -> &'static str {
        match self {
            CapTier::Mega => "mega",
            CapTier::Large => "large",
            CapTier::Mid => "mid",
            CapTier::Small => "small",
            CapTier::Micro => "micro",
            CapTier::Unknown => "unknown",
        }
    }

    /// Badge text: `Large`, `Mid`, ... (empty for `Unknown`).
    pub fn badge(self) -> &'static str {
        match self {
            CapTier::Mega => "Mega",
            CapTier::Large => "Large",
            CapTier::Mid => "Mid",
            CapTier::Small => "Small",
            CapTier::Micro => "Micro",
            CapTier::Unknown => "",
        }
    }

    /// Parse a tier name, case-insensitively.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "mega" => CapTier::Mega,
            "large" => CapTier::Large,
            "mid" => CapTier::Mid,
            "small" => CapTier::Small,
            "micro" => CapTier::Micro,
            "unknown" => CapTier::Unknown,
            _ => return None,
        })
    }

    /// Tier of a market cap given in `currency` (`JPY` yen included; for a
    /// `GBp` quote the cap is in pounds, as Yahoo gives it), by symbol for
    /// Indian stocks. `members` is the cached NSE
    /// index membership, if any.
    pub fn classify(
        symbol: &str,
        mcap: Option<f64>,
        currency: Option<&str>,
        members: Option<&IndiaMembership>,
    ) -> Self {
        let upper = symbol.to_ascii_uppercase();
        let india = currency == Some("INR") || upper.ends_with(".NS") || upper.ends_with(".BO");
        if india {
            // Index members are NSE symbols: a `.BO` listing or an INR
            // instrument that is not a stock falls through to the cut-offs.
            if upper.ends_with(".NS")
                && let Some(t) = members.and_then(|m| m.tier(&upper, mcap))
            {
                return t;
            }
            return match mcap.filter(|v| *v > 0.0) {
                Some(m) => Self::from_bands(
                    m,
                    [
                        INDIA_MEGA_MIN_INR,
                        INDIA_LARGE_MIN_INR,
                        INDIA_MID_MIN_INR,
                        INDIA_SMALL_MIN_INR,
                    ],
                ),
                None => CapTier::Unknown,
            };
        }
        // Yahoo quotes London prices in pence (`GBp`) but its market caps
        // in pounds (VOD.L: 27.1bn at 117p a share), so a cap is valued in
        // the major unit.
        let cap_currency = currency.map(|c| minor_unit(c).map_or(c, |(major, _)| major));
        let Some(usd) = mcap
            .filter(|v| *v > 0.0)
            .and_then(|m| approx_usd(m, cap_currency))
        else {
            return CapTier::Unknown;
        };
        Self::from_bands(
            usd,
            [USD_MEGA_MIN, USD_LARGE_MIN, USD_MID_MIN, USD_SMALL_MIN],
        )
    }

    fn from_bands(v: f64, [mega, large, mid, small]: [f64; 4]) -> Self {
        if v >= mega {
            CapTier::Mega
        } else if v >= large {
            CapTier::Large
        } else if v >= mid {
            CapTier::Mid
        } else if v >= small {
            CapTier::Small
        } else {
            CapTier::Micro
        }
    }
}

/// Tier of a quote, using the NSE membership cached by earlier index scans.
pub fn cap_tier_of(q: &crate::api::Quote) -> CapTier {
    let symbol = q.symbol.as_deref().unwrap_or("");
    // A fund or bond priced in rupees has no market cap to tier.
    if crate::offmarket::is_off_market(symbol) {
        return CapTier::Unknown;
    }
    CapTier::classify(
        symbol,
        q.market_cap,
        q.currency.as_deref(),
        IndiaMembership::shared().as_deref(),
    )
}

/// ` [Large]`-style badge for a quote's cap tier; `None` when unknown.
pub fn cap_badge(q: &crate::api::Quote) -> Option<String> {
    match cap_tier_of(q) {
        CapTier::Unknown => None,
        t => Some(format!("[{}]", t.badge())),
    }
}

/// A quote as JSON with its `cap_tier` added (`--json` of `quote`, `deep`).
pub fn quote_json(q: &crate::api::Quote) -> serde_json::Value {
    let mut v = serde_json::to_value(q).unwrap_or(serde_json::Value::Null);
    if let Some(o) = v.as_object_mut() {
        o.insert("cap_tier".into(), cap_tier_of(q).as_str().into());
    }
    v
}

/// `--cap` value of the scans.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum CapFilter {
    All,
    Mega,
    Large,
    Mid,
    Small,
    Micro,
}

impl CapFilter {
    pub fn tier(self) -> Option<CapTier> {
        match self {
            CapFilter::All => None,
            CapFilter::Mega => Some(CapTier::Mega),
            CapFilter::Large => Some(CapTier::Large),
            CapFilter::Mid => Some(CapTier::Mid),
            CapFilter::Small => Some(CapTier::Small),
            CapFilter::Micro => Some(CapTier::Micro),
        }
    }

    /// Does `tier` pass? `all` keeps everything, unknown tiers included.
    pub fn matches(self, tier: CapTier) -> bool {
        self.tier().is_none_or(|t| t == tier)
    }
}

/// Keep the quotes whose tier passes `cap` (all of them without `--cap`).
pub fn filter_by_cap(
    quotes: Vec<crate::api::Quote>,
    cap: Option<CapFilter>,
) -> Vec<crate::api::Quote> {
    match cap {
        None => quotes,
        Some(c) => quotes
            .into_iter()
            .filter(|q| c.matches(cap_tier_of(q)))
            .collect(),
    }
}

/// When the saved membership last changed (Unix milliseconds): the
/// `cache.db` lists, or with `cache.db` off the JSON file's mtime.
fn membership_version() -> Option<i64> {
    match crate::db::l2() {
        Some(_) => crate::db::with_db(|d| d.index_lists_version()).flatten(),
        None => crate::store::path(MEMBERSHIP_FILE)
            .ok()
            .and_then(|p| std::fs::metadata(p).ok())
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64),
    }
}

/// NIFTY 500 members saved by an NSE scan, `None` when none is saved.
fn saved_nifty500() -> Option<Vec<String>> {
    IndiaMembership::shared()
        .map(|m| m.nifty500.clone())
        .filter(|l| !l.is_empty())
}

/// File where versions before `cache.db` kept the NSE index membership;
/// read once and moved into `cache.db`, and still used when it is off.
const MEMBERSHIP_FILE: &str = "cap_membership.json";

/// Index members saved by NSE index scans: lets the India cap tier follow
/// the SEBI/AMFI ranks (NIFTY 100 = large, MIDCAP 150 = mid, SMALLCAP 250 =
/// small, outside NIFTY 500 = micro) without a request.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct IndiaMembership {
    /// NIFTY 100 in NSE's order (largest first): the first 10 are Mega.
    pub nifty100: Vec<String>,
    pub midcap150: Vec<String>,
    pub smallcap250: Vec<String>,
    pub nifty500: Vec<String>,
    /// Bands (`NIFTY 100`, `NIFTY MIDCAP 150`, `NIFTY SMALLCAP 250`) saved
    /// from a scan of that index itself; the others are cut from the NIFTY
    /// 500 order (ranks 1-100, 101-250, 251-500).
    #[serde(default)]
    pub scanned: Vec<String>,
}

impl IndiaMembership {
    /// Saved membership, reloaded when another process saves a list (a
    /// long-running worker sees a later index scan); `None` when nothing is
    /// saved or `cache.db` is unusable.
    pub fn shared() -> Option<std::sync::Arc<IndiaMembership>> {
        // Unit tests never read the real data directory.
        if cfg!(test) {
            return None;
        }
        type Cached = Option<(Option<i64>, Option<std::sync::Arc<IndiaMembership>>)>;
        static CELL: std::sync::Mutex<Cached> = std::sync::Mutex::new(None);
        let version = membership_version();
        let mut cell = CELL.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((seen, value)) = cell.as_ref()
            && *seen == version
        {
            return value.clone();
        }
        // Keyed by the version read before loading: a save in between
        // only makes the next call load again.
        let value = Some(Self::load())
            .filter(|m| !m.is_empty())
            .map(std::sync::Arc::new);
        *cell = Some((version, value.clone()));
        value
    }

    /// Saved membership read now from `cache.db` (not the once-per-run
    /// copy). A `cap_membership.json` from an older version is moved in
    /// the first time; with `cache.db` off, that file stays the store.
    pub fn load() -> Self {
        if crate::db::l2().is_none() {
            return crate::store::load(MEMBERSHIP_FILE).unwrap_or_default();
        }
        let lists = crate::db::with_db(|d| d.index_lists()).unwrap_or_default();
        // "Nothing saved" looks at the cap-tier lists only: a `csv:` member
        // list saved first must not hide an old JSON file from the import.
        if Self::from_lists(lists.clone()).is_empty() {
            if let Ok(old) = crate::store::load::<IndiaMembership>(MEMBERSHIP_FILE)
                && !old.is_empty()
            {
                // Delete the old file only once its lists are in cache.db.
                if old.save()
                    && let Ok(p) = crate::store::path(MEMBERSHIP_FILE)
                {
                    let _ = std::fs::remove_file(p);
                }
                return old;
            }
            return Self::default();
        }
        Self::from_lists(lists)
    }

    /// Membership from saved lists (unknown index names are skipped).
    fn from_lists(lists: Vec<crate::db::IndexList>) -> Self {
        let mut m = Self::default();
        for (name, scanned, members) in lists {
            match name.as_str() {
                "NIFTY 100" => m.nifty100 = members,
                "NIFTY MIDCAP 150" => m.midcap150 = members,
                "NIFTY SMALLCAP 250" => m.smallcap250 = members,
                "NIFTY 500" => m.nifty500 = members,
                _ => continue,
            }
            if scanned {
                m.scanned.push(name);
            }
        }
        m
    }

    /// Every list as saved rows.
    fn to_lists(&self) -> Vec<crate::db::IndexList> {
        let flag = |n: &str| n != "NIFTY 500" && self.scanned.iter().any(|s| s == n);
        [
            ("NIFTY 100", &self.nifty100),
            ("NIFTY MIDCAP 150", &self.midcap150),
            ("NIFTY SMALLCAP 250", &self.smallcap250),
            ("NIFTY 500", &self.nifty500),
        ]
        .into_iter()
        .map(|(n, l)| (n.to_string(), flag(n), l.clone()))
        .collect()
    }

    /// Write every list to `cache.db` (best effort); whether it worked.
    fn save(&self) -> bool {
        let lists = self.to_lists();
        crate::db::with_db(|d| d.put_index_lists(&lists)).is_some()
    }

    pub fn is_empty(&self) -> bool {
        self.nifty100.is_empty()
            && self.midcap150.is_empty()
            && self.smallcap250.is_empty()
            && self.nifty500.is_empty()
    }

    /// Tier by membership, `None` when the saved lists can't tell. `upper`
    /// is an upper-case Yahoo symbol (`RELIANCE.NS`).
    pub fn tier(&self, upper: &str, mcap: Option<f64>) -> Option<CapTier> {
        let has = |l: &[String]| l.iter().any(|s| s == upper);
        if let Some(pos) = self.nifty100.iter().position(|s| s == upper) {
            let huge = mcap.is_some_and(|m| m >= INDIA_MEGA_MIN_INR);
            return Some(if pos < 10 || huge {
                CapTier::Mega
            } else {
                CapTier::Large
            });
        }
        if has(&self.midcap150) {
            return Some(CapTier::Mid);
        }
        if has(&self.smallcap250) {
            return Some(CapTier::Small);
        }
        // Outside NIFTY 500 is micro; inside it but in no saved list, the
        // cut-offs decide.
        if !self.nifty500.is_empty() && !has(&self.nifty500) {
            return Some(CapTier::Micro);
        }
        None
    }

    /// Replace one index's members. Unknown index names are ignored.
    pub fn set(&mut self, index: &str, symbols: &[String]) {
        let list = match index {
            "NIFTY 100" => &mut self.nifty100,
            "NIFTY MIDCAP 150" => &mut self.midcap150,
            "NIFTY SMALLCAP 250" => &mut self.smallcap250,
            "NIFTY 500" => &mut self.nifty500,
            _ => return,
        };
        *list = symbols.iter().map(|s| s.to_ascii_uppercase()).collect();
        if index == "NIFTY 500" {
            // NSE lists NIFTY 500 by market cap, which is the SEBI rank
            // order: cut it into the bands no real index scan has filled.
            let all = self.nifty500.clone();
            let cut = |a: usize, b: usize| all.iter().skip(a).take(b - a).cloned().collect();
            for (name, a, b) in [
                ("NIFTY 100", 0, 100),
                ("NIFTY MIDCAP 150", 100, 250),
                ("NIFTY SMALLCAP 250", 250, 500),
            ] {
                if self.scanned.iter().any(|s| s == name) {
                    continue;
                }
                match name {
                    "NIFTY 100" => self.nifty100 = cut(a, b),
                    "NIFTY MIDCAP 150" => self.midcap150 = cut(a, b),
                    _ => self.smallcap250 = cut(a, b),
                }
            }
        } else if !self.scanned.iter().any(|s| s == index) {
            self.scanned.push(index.to_string());
        }
    }

    /// Save one index's members next to the others (best effort).
    pub fn record(index: &str, symbols: &[String]) {
        if !matches!(
            index,
            "NIFTY 100" | "NIFTY MIDCAP 150" | "NIFTY SMALLCAP 250" | "NIFTY 500"
        ) || symbols.is_empty()
        {
            return;
        }
        // With cache.db off or unusable, the JSON file is the store.
        if crate::db::l2().is_none() {
            let _ = crate::store::update(MEMBERSHIP_FILE, |m: &mut IndiaMembership| {
                m.set(index, symbols);
                Ok(())
            });
            return;
        }
        // Move an old JSON file in first, then read, change and write in one
        // transaction. A busy cache.db skips this save; the next scan saves.
        Self::load();
        crate::db::with_db(|d| {
            d.update_index_lists(|lists| {
                let mut m = Self::from_lists(lists);
                m.set(index, symbols);
                m.to_lists()
            })
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{CapFilter, CapTier, IndiaMembership};

    #[test]
    fn membership_round_trips_through_saved_lists() {
        let v = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let m = IndiaMembership {
            nifty100: v(&["A.NS", "B.NS"]),
            midcap150: v(&["C.NS"]),
            smallcap250: Vec::new(),
            nifty500: v(&["A.NS", "B.NS", "C.NS"]),
            scanned: v(&["NIFTY MIDCAP 150"]),
        };
        let mut lists = m.to_lists();
        // A list this version does not know is skipped, not an error.
        lists.push(("csv:NIFTY IT".to_string(), false, v(&["X.NS"])));
        let back = IndiaMembership::from_lists(lists);
        assert_eq!(back.nifty100, m.nifty100);
        assert_eq!(back.midcap150, m.midcap150);
        assert_eq!(back.nifty500, m.nifty500);
        assert_eq!(back.scanned, m.scanned);
        assert!(back.smallcap250.is_empty());
    }

    fn tier(sym: &str, mcap: f64, cur: &str) -> CapTier {
        CapTier::classify(sym, Some(mcap), Some(cur), None)
    }

    #[test]
    fn us_bands_in_dollars() {
        assert_eq!(tier("AAPL", 3.0e12, "USD"), CapTier::Mega);
        assert_eq!(tier("X", 50.0e9, "USD"), CapTier::Large);
        assert_eq!(tier("X", 5.0e9, "USD"), CapTier::Mid);
        assert_eq!(tier("X", 1.0e9, "USD"), CapTier::Small);
        assert_eq!(tier("X", 1.0e8, "USD"), CapTier::Micro);
        assert_eq!(
            CapTier::classify("X", None, Some("USD"), None),
            CapTier::Unknown
        );
        assert_eq!(tier("X", 0.0, "USD"), CapTier::Unknown);
    }

    #[test]
    fn pence_and_yen_are_converted() {
        // A pence quote's cap is in pounds, as Yahoo gives it: VOD.L's
        // 27.1bn is £27.1B ≈ $34B → large, not small.
        assert_eq!(tier("VOD.L", 27.1e9, "GBp"), CapTier::Large);
        // £100B ≈ $127B → large, whichever unit the price is quoted in.
        assert_eq!(tier("SHEL.L", 100.0e9, "GBp"), CapTier::Large);
        assert_eq!(tier("SHEL.L", 100.0e9, "GBP"), CapTier::Large);
        // £1B ≈ $1.27B → small.
        assert_eq!(tier("X.L", 1.0e9, "GBp"), CapTier::Small);
        // ¥40 trillion ≈ $268B → mega; ¥1 trillion ≈ $6.7B → mid.
        assert_eq!(tier("7203.T", 4.0e13, "JPY"), CapTier::Mega);
        assert_eq!(tier("6758.T", 1.0e12, "JPY"), CapTier::Mid);
        // ¥30 billion ≈ $200M → micro.
        assert_eq!(tier("1234.T", 3.0e10, "JPY"), CapTier::Micro);
        // No rate for the currency: unknown, never a guess.
        assert_eq!(tier("X", 1.0e12, "XYZ"), CapTier::Unknown);
    }

    #[test]
    fn india_falls_back_to_rupee_cutoffs() {
        assert_eq!(tier("RELIANCE.NS", 1.9e13, "INR"), CapTier::Mega);
        assert_eq!(tier("X.NS", 2.0e12, "INR"), CapTier::Large);
        assert_eq!(tier("X.NS", 5.0e11, "INR"), CapTier::Mid);
        assert_eq!(tier("X.NS", 2.0e11, "INR"), CapTier::Small);
        assert_eq!(tier("X.BO", 2.0e10, "INR"), CapTier::Micro);
    }

    #[test]
    fn india_uses_index_membership_when_known() {
        let mut m = IndiaMembership::default();
        let n100: Vec<String> = (0..100).map(|i| format!("L{i}.NS")).collect();
        m.set("NIFTY 100", &n100);
        m.set("NIFTY MIDCAP 150", &["MIDX.NS".to_string()]);
        m.set("NIFTY SMALLCAP 250", &["SMLX.NS".to_string()]);
        let all: Vec<String> = n100
            .iter()
            .cloned()
            .chain(["MIDX.NS".into(), "SMLX.NS".into()])
            .collect();
        m.set("NIFTY 500", &all);
        let c = |s: &str, mc| CapTier::classify(s, mc, Some("INR"), Some(&m));
        assert_eq!(c("L0.NS", None), CapTier::Mega);
        assert_eq!(c("l50.ns", None), CapTier::Large);
        // A big cap outside the top 10 is Mega too.
        assert_eq!(c("L50.NS", Some(6.0e12)), CapTier::Mega);
        assert_eq!(c("MIDX.NS", None), CapTier::Mid);
        assert_eq!(c("SMLX.NS", Some(1.0e13)), CapTier::Small);
        // Outside NIFTY 500: micro whatever the cap says.
        assert_eq!(c("TINY.NS", Some(1.0e13)), CapTier::Micro);
        // Unknown list: cut-offs decide.
        let mut part = IndiaMembership::default();
        part.set("NIFTY 100", &n100);
        assert_eq!(
            CapTier::classify("ZZ.NS", Some(2.0e11), Some("INR"), Some(&part)),
            CapTier::Small
        );
    }

    #[test]
    fn filter_by_cap_keeps_the_tier() {
        let q = |sym: &str, mc: f64| crate::api::Quote {
            symbol: Some(sym.into()),
            market_cap: Some(mc),
            currency: Some("USD".into()),
            ..Default::default()
        };
        let quotes = vec![q("A", 3.0e11), q("B", 5.0e10), q("C", 5.0e9), q("D", 1.0e8)];
        let syms = |v: Vec<crate::api::Quote>| -> Vec<String> {
            v.into_iter().filter_map(|q| q.symbol).collect()
        };
        assert_eq!(syms(super::filter_by_cap(quotes.clone(), None)).len(), 4);
        assert_eq!(
            syms(super::filter_by_cap(quotes.clone(), Some(CapFilter::All))).len(),
            4
        );
        assert_eq!(
            syms(super::filter_by_cap(quotes.clone(), Some(CapFilter::Mid))),
            ["C"]
        );
        assert_eq!(
            syms(super::filter_by_cap(quotes, Some(CapFilter::Micro))),
            ["D"]
        );
    }

    #[test]
    fn nifty_500_scan_derives_rank_bands_and_only_for_nse_symbols() {
        let mut m = IndiaMembership::default();
        let all: Vec<String> = (0..500).map(|i| format!("R{i}.NS")).collect();
        m.set("NIFTY 500", &all);
        let c = |s: &str| CapTier::classify(s, None, Some("INR"), Some(&m));
        assert_eq!(c("R50.NS"), CapTier::Large);
        assert_eq!(c("R100.NS"), CapTier::Mid);
        assert_eq!(c("R249.NS"), CapTier::Mid);
        assert_eq!(c("R250.NS"), CapTier::Small);
        assert_eq!(c("OUT.NS"), CapTier::Micro);
        // A BSE listing or an INR crypto pair is not an NSE index member.
        assert_eq!(c("RELIANCE.BO"), CapTier::Unknown);
        assert_eq!(c("BTC-INR"), CapTier::Unknown);
        // A real MIDCAP 150 scan replaces the derived band.
        m.set("NIFTY MIDCAP 150", &["R300.NS".to_string()]);
        assert_eq!(m.scanned, ["NIFTY MIDCAP 150"]);
        // A later NIFTY 500 scan keeps that band and re-derives the rest.
        m.set("NIFTY 500", &all);
        assert_eq!(m.midcap150, ["R300.NS"]);
        assert_eq!(m.nifty100.len(), 100);
        assert_eq!(m.smallcap250.len(), 250);
        assert_eq!(
            CapTier::classify("R300.NS", None, Some("INR"), Some(&m)),
            CapTier::Mid
        );
    }

    #[test]
    fn funds_have_no_cap_tier() {
        let q = crate::api::Quote {
            symbol: Some("MF:INF179K01XQ0".into()),
            currency: Some("INR".into()),
            ..Default::default()
        };
        assert_eq!(super::cap_tier_of(&q), CapTier::Unknown);
    }

    #[test]
    fn cap_names_and_filter() {
        assert_eq!(CapTier::parse("Small"), Some(CapTier::Small));
        assert_eq!(CapTier::parse("huge"), None);
        assert_eq!(CapTier::Mid.badge(), "Mid");
        assert_eq!(CapTier::Unknown.badge(), "");
        assert!(CapFilter::All.matches(CapTier::Unknown));
        assert!(CapFilter::Large.matches(CapTier::Large));
        assert!(!CapFilter::Large.matches(CapTier::Mega));
        assert!(!CapFilter::Mid.matches(CapTier::Unknown));
    }

    #[test]
    fn symbols_pick_their_own_market() {
        use super::{Exchange, Market, market_of_symbol as m};
        assert_eq!(m("BTC-USD", Market::In), Market::Crypto);
        assert_eq!(m("USDINR=X", Market::In), Market::Fx);
        assert_eq!(m("GC=F", Market::In), Market::Commodity);
        assert_eq!(m("^GSPC", Market::In), Market::Us);
        assert_eq!(m("AAPL", Market::In), Market::Us);
        assert_eq!(m("TCS.NS", Market::Us), Market::In);
        assert_eq!(m("VOD.L", Market::In), Market::Global(Exchange::Uk));
        // Unknown dotted symbols fall back to the caller's market.
        assert_eq!(m("FOO.ZZ", Market::In), Market::In);
    }

    use super::*;

    #[test]
    fn test_resolve_symbol_us() {
        assert_eq!(resolve_symbol("aapl", Market::Us), "AAPL");
        assert_eq!(resolve_symbol("MSFT", Market::Us), "MSFT");
    }

    #[test]
    fn test_resolve_symbol_india() {
        assert_eq!(resolve_symbol("reliance", Market::In), "RELIANCE.NS");
        assert_eq!(resolve_symbol("TCS", Market::In), "TCS.NS");
        // Already suffixed
        assert_eq!(resolve_symbol("RELIANCE.NS", Market::In), "RELIANCE.NS");
        assert_eq!(resolve_symbol("RELIANCE.BO", Market::In), "RELIANCE.BO");
    }

    #[test]
    fn test_currency_symbol() {
        assert_eq!(currency_symbol(Some("INR")), "\u{20B9}");
        assert_eq!(currency_symbol(Some("USD")), "$");
        assert_eq!(currency_symbol(None), "$");
    }

    #[test]
    fn test_is_inr() {
        assert!(is_inr(Some("INR")));
        assert!(!is_inr(Some("USD")));
        assert!(!is_inr(None));
    }

    #[test]
    fn test_resolve_symbol_india_passes_through_explicit_symbols() {
        assert_eq!(resolve_symbol("^nsei", Market::In), "^NSEI");
        assert_eq!(resolve_symbol("^GSPC", Market::In), "^GSPC");
        assert_eq!(resolve_symbol("usdinr=x", Market::In), "USDINR=X");
        assert_eq!(resolve_symbol("btc-usd", Market::In), "BTC-USD");
        assert_eq!(resolve_symbol("vod.l", Market::In), "VOD.L");
        assert_eq!(resolve_symbol(" m&m ", Market::In), "M&M.NS");
        assert_eq!(resolve_symbol("BAJAJ-AUTO", Market::In), "BAJAJ-AUTO.NS");
    }

    #[test]
    fn bare_scrip_codes_resolve_to_bse() {
        assert_eq!(resolve_symbol("500325", Market::In), "500325.BO");
        assert_eq!(resolve_symbol(" 532540 ", Market::In), "532540.BO");
        // Tickers that merely start with digits stay on NSE.
        assert_eq!(resolve_symbol("3MINDIA", Market::In), "3MINDIA.NS");
        assert_eq!(resolve_symbol("500325.NS", Market::In), "500325.NS");
        assert_eq!(resolve_symbol("500325", Market::Us), "500325");
    }

    #[test]
    fn universes_name_nse_indices_with_offline_fallbacks() {
        assert_eq!(Universe::Nifty50.nse_index(), "NIFTY 50");
        assert_eq!(Universe::BankNifty.nse_index(), "NIFTY BANK");
        assert_eq!(
            Universe::from_str("next50", true),
            Ok(Universe::NiftyNext50)
        );
        assert_eq!(Universe::from_str("NIFTY100", true), Ok(Universe::Nifty100));
        assert_eq!(
            Universe::Nifty50.fallback().unwrap().len(),
            INDIA_POPULAR.len()
        );
        assert!(
            Universe::BankNifty
                .fallback()
                .unwrap()
                .iter()
                .all(|s| s.ends_with(".NS"))
        );
        assert!(Universe::NiftyNext50.fallback().is_none());
    }

    #[test]
    fn test_resolve_symbol_us_lowercase() {
        assert_eq!(resolve_symbol("tsla", Market::Us), "TSLA");
    }

    #[test]
    fn test_resolve_symbol_india_bo_suffix() {
        // .BO suffix preserved
        assert_eq!(resolve_symbol("RELIANCE.BO", Market::In), "RELIANCE.BO");
    }

    #[test]
    fn test_resolve_symbol_india_lowercase_with_ns() {
        // If already has .NS, don't double-append
        assert_eq!(resolve_symbol("tcs.ns", Market::In), "TCS.NS");
    }

    #[test]
    fn test_resolve_symbol_us_already_upper() {
        assert_eq!(resolve_symbol("AAPL", Market::Us), "AAPL");
    }

    #[test]
    fn test_currency_symbol_other_currencies() {
        assert_eq!(currency_symbol(Some("GBP")), "\u{00A3}");
        assert_eq!(currency_symbol(Some("EUR")), "\u{20AC}");
        assert_eq!(currency_symbol(Some("JPY")), "\u{00A5}");
        // Unknown currencies fall back to $
        assert_eq!(currency_symbol(Some("XXX")), "$");
    }

    #[test]
    fn test_popular_lists_non_empty() {
        assert!(!US_POPULAR.is_empty());
        assert!(!INDIA_POPULAR.is_empty());
    }

    #[test]
    fn test_india_popular_has_ns_suffix() {
        // All India popular symbols should have .NS suffix
        for sym in INDIA_POPULAR {
            assert!(sym.ends_with(".NS"), "{} missing .NS suffix", sym);
        }
    }

    #[test]
    fn test_screener_categories_non_empty() {
        assert!(!SCREENER_CATEGORIES.is_empty());
        assert!(SCREENER_CATEGORIES.contains(&"undervalued"));
        assert!(SCREENER_CATEGORIES.contains(&"dividend"));
    }

    #[test]
    fn crypto_resolves_bare_coins_to_the_quote_currency() {
        assert_eq!(resolve_symbol_in("btc", Market::Crypto, "USD"), "BTC-USD");
        assert_eq!(resolve_symbol_in("ETH", Market::Crypto, "INR"), "ETH-INR");
        // Full pairs and other explicit symbols pass through.
        assert_eq!(
            resolve_symbol_in("btc-inr", Market::Crypto, "USD"),
            "BTC-INR"
        );
        assert_eq!(
            resolve_symbol_in("ETH-EUR", Market::Crypto, "USD"),
            "ETH-EUR"
        );
        assert_eq!(resolve_symbol_in("^GSPC", Market::Crypto, "USD"), "^GSPC");
        // Exchange-style separators name the same pair as BTC-USD.
        assert_eq!(
            resolve_symbol_in("BTC/USD", Market::Crypto, "USD"),
            "BTC-USD"
        );
        assert_eq!(
            resolve_symbol_in("eth_inr", Market::Crypto, "USD"),
            "ETH-INR"
        );
        assert_eq!(
            resolve_symbol_in("BTC USD", Market::Crypto, "USD"),
            "BTC-USD"
        );
    }

    #[test]
    fn namespaced_symbols_pass_through_in_every_market() {
        for &market in Market::value_variants() {
            for (typed, stored) in [
                ("MF:120503", "MF:120503"),
                ("mf:inf179k01ut0", "MF:INF179K01UT0"),
                (" MF: 120503 ", "MF:120503"),
            ] {
                assert_eq!(
                    resolve_symbol_in(typed, market, "USD"),
                    stored,
                    "{typed} in {}",
                    market.code()
                );
            }
        }
        assert!(is_namespaced("MF:120503") && !is_namespaced("TCS.NS"));
    }

    #[test]
    fn repairs_market_suffixes_on_namespaced_symbols() {
        for (stored, fixed) in [
            ("MF:120503.NS", "MF:120503"),
            ("MF:120503.BO", "MF:120503"),
            ("MF:INF179K01UT0.NS", "MF:INF179K01UT0"),
            ("MF:120503-USD", "MF:120503"),
            ("MF:120503-INR", "MF:120503"),
            ("MF:120503.L", "MF:120503"),
            ("MF:120503.HK", "MF:120503"),
            ("mf:120503", "MF:120503"),
        ] {
            assert_eq!(
                repair_namespaced(stored).as_deref(),
                Some(fixed),
                "{stored}"
            );
            // Idempotent: the repaired symbol needs nothing more.
            assert_eq!(repair_namespaced(fixed), None, "{fixed}");
        }
        for untouched in ["MF:120503", "TCS.NS", "BTC-USD", "VOD.L", "MF:.NS"] {
            assert_eq!(repair_namespaced(untouched), None, "{untouched}");
        }
    }

    #[test]
    fn fx_resolves_pairs_to_yahoo_symbols() {
        assert_eq!(resolve_symbol_in("USDINR", Market::Fx, "USD"), "USDINR=X");
        assert_eq!(resolve_symbol_in("usd/inr", Market::Fx, "USD"), "USDINR=X");
        assert_eq!(resolve_symbol_in("eur-usd", Market::Fx, "USD"), "EURUSD=X");
        assert_eq!(resolve_symbol_in("USDINR=X", Market::Fx, "USD"), "USDINR=X");
        assert_eq!(resolve_symbol_in("INR", Market::Fx, "USD"), "INR=X");
        assert_eq!(resolve_symbol_in("EUR/USD", Market::Fx, "USD"), "EURUSD=X");
    }

    #[test]
    fn fx_maps_the_dollar_index() {
        assert_eq!(resolve_symbol_in("DXY", Market::Fx, "USD"), "DX-Y.NYB");
        assert_eq!(resolve_symbol_in("usdx", Market::Fx, "USD"), "DX-Y.NYB");
        assert_eq!(resolve_symbol_in("dx-y.nyb", Market::Fx, "USD"), "DX-Y.NYB");
        assert_eq!(AssetClass::of("DX-Y.NYB"), AssetClass::Index);
    }

    #[test]
    fn fx_majors_include_nri_corridors() {
        for pair in [
            "AEDINR=X", "SGDINR=X", "JPYINR=X", "AUDINR=X", "CADINR=X", "CHFINR=X",
        ] {
            assert!(FX_MAJORS.iter().any(|(s, _)| *s == pair), "{pair}");
        }
    }

    #[test]
    fn asset_class_from_symbol() {
        assert_eq!(AssetClass::of("BTC-USD"), AssetClass::Crypto);
        assert_eq!(AssetClass::of("eth-inr"), AssetClass::Crypto);
        assert_eq!(AssetClass::of("USDINR=X"), AssetClass::Fx);
        assert_eq!(AssetClass::of("^NSEI"), AssetClass::Index);
        assert_eq!(AssetClass::of("BRK-B"), AssetClass::Stock);
        assert_eq!(AssetClass::of("BAJAJ-AUTO.NS"), AssetClass::Stock);
        assert_eq!(AssetClass::of("TCS.NS"), AssetClass::Stock);
        assert!(AssetClass::of("BTC-USD").trades_24x7());
        assert!(!AssetClass::of("USDINR=X").trades_24x7());
    }

    #[test]
    fn stock_only_commands_reject_crypto_and_fx() {
        assert!(Market::In.require_stocks("sectors").is_ok());
        assert!(Market::Us.require_stocks("sectors").is_ok());
        let err = Market::Crypto
            .require_stocks("sectors")
            .unwrap_err()
            .to_string();
        assert!(err.contains("24/7"), "{err}");
        assert!(Market::Fx.require_stocks("intraday").is_err());
        assert!(Market::Crypto.sectors().is_empty());
    }

    #[test]
    fn universes_match_the_market() {
        assert!(Market::In.universe().iter().all(|s| s.ends_with(".NS")));
        assert!(Market::Fx.universe().iter().all(|s| s.ends_with("=X")));
        assert!(
            Market::Crypto
                .universe()
                .iter()
                .all(|s| AssetClass::of(s) == AssetClass::Crypto)
        );
    }

    #[test]
    fn global_exchanges_resolve_bare_tickers_with_their_suffix() {
        let m = |x| Market::Global(x);
        assert_eq!(resolve_symbol("VOD", m(Exchange::Uk)), "VOD.L");
        assert_eq!(resolve_symbol("sap", m(Exchange::De)), "SAP.DE");
        assert_eq!(resolve_symbol("7203", m(Exchange::Jp)), "7203.T");
        // HKEX codes are zero-padded to four digits on Yahoo.
        assert_eq!(resolve_symbol("5", m(Exchange::Hk)), "0005.HK");
        assert_eq!(resolve_symbol("700", m(Exchange::Hk)), "0700.HK");
        assert_eq!(resolve_symbol("9988", m(Exchange::Hk)), "9988.HK");
        assert_eq!(resolve_symbol("00700", m(Exchange::Hk)), "0700.HK");
        assert_eq!(resolve_symbol("80737", m(Exchange::Hk)), "80737.HK");
        assert_eq!(resolve_symbol("d05", m(Exchange::Sg)), "D05.SI");
        assert_eq!(resolve_symbol("RY", m(Exchange::Ca)), "RY.TO");
        assert_eq!(resolve_symbol(" bhp ", m(Exchange::Au)), "BHP.AX");
        // Explicit symbols pass through, as in the other markets.
        assert_eq!(resolve_symbol("^ftse", m(Exchange::Uk)), "^FTSE");
        assert_eq!(resolve_symbol("TCS.NS", m(Exchange::Uk)), "TCS.NS");
        assert_eq!(resolve_symbol("USDJPY=X", m(Exchange::Jp)), "USDJPY=X");
    }

    #[test]
    fn commodity_market_knows_metals_and_sends_the_rest_to_nse() {
        assert_eq!(resolve_symbol("gold", Market::Commodity), "GC=F");
        assert_eq!(resolve_symbol("XAU", Market::Commodity), "GC=F");
        assert_eq!(resolve_symbol("silver", Market::Commodity), "SI=F");
        assert_eq!(resolve_symbol("goldbees", Market::Commodity), "GOLDBEES.NS");
        assert_eq!(
            resolve_symbol("SGBAUG28V", Market::Commodity),
            "SGBAUG28V.NS"
        );
        assert_eq!(resolve_symbol("GC=F", Market::Commodity), "GC=F");
        assert_eq!(resolve_symbol("MGC=F", Market::Commodity), "MGC=F");
        assert!(Market::Commodity.require_stocks("sectors").is_err());
        assert!(Market::Commodity.sectors().is_empty());
        let err = Market::Global(Exchange::Uk)
            .require_sectors("sectors")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("United Kingdom") && err.contains("-m jp"),
            "{err}"
        );
        assert!(
            Market::Global(Exchange::Au)
                .require_sectors("sectors")
                .is_ok()
        );
        assert!(Market::In.require_sectors("rotation").is_ok());
        // Bots size positions in pounds; London quotes in pence.
        let err = Market::Global(Exchange::Uk)
            .require_bot_support("intraday")
            .unwrap_err()
            .to_string();
        assert!(err.contains("GBp") && err.contains("-m uk"), "{err}");
        assert!(
            Market::Global(Exchange::Jp)
                .require_bot_support("intraday")
                .is_ok()
        );
        assert!(Market::Crypto.require_bot_support("daemon").is_err());
    }

    #[test]
    fn every_market_parses_from_its_code_aliases_and_id() {
        for m in ALL_MARKETS {
            assert_eq!(Market::from_str(m.code(), true), Ok(m), "{m:?}");
            assert_eq!(Market::from_str(m.id(), true), Ok(m), "{m:?}");
            assert_eq!(m.id(), m.code().to_uppercase());
        }
        assert_eq!(
            Market::from_str("UK", true),
            Ok(Market::Global(Exchange::Uk))
        );
        assert_eq!(
            Market::from_str("lse", true),
            Ok(Market::Global(Exchange::Uk))
        );
        assert_eq!(
            Market::from_str("japan", true),
            Ok(Market::Global(Exchange::Jp))
        );
        assert_eq!(Market::from_str("india", true), Ok(Market::In));
        assert_eq!(Market::from_str("forex", true), Ok(Market::Fx));
        assert_eq!(Market::from_str("gold", true), Ok(Market::Commodity));
        assert!(Market::from_str("mars", true).is_err());
        // No two markets share a spelling.
        let mut names: Vec<String> = Vec::new();
        for m in ALL_MARKETS {
            let pv = m.to_possible_value().unwrap();
            for name in pv.get_name_and_aliases() {
                assert!(!names.contains(&name.to_string()), "{name} twice");
                names.push(name.to_string());
            }
        }
    }

    #[test]
    fn market_table_rows_are_consistent() {
        for (i, x) in Exchange::ALL.into_iter().enumerate() {
            let info = x.info();
            assert_eq!(x as usize, i);
            assert_eq!(Market::Global(x).code(), info.code);
            assert!(info.suffix.starts_with('.'), "{}", info.code);
            assert!(!info.indices.is_empty(), "{} has no index", info.code);
            assert!(
                info.universe.iter().all(|s| s.ends_with(info.suffix)),
                "{} universe",
                info.code
            );
            assert!(info.universe.len() >= 10, "{} universe", info.code);
            assert_eq!(exchange_of(info.universe[0]), Some(x));
            assert_eq!(Market::Global(x).universe().len(), info.universe.len());
            assert!(Market::Global(x).is_stock());
            let (oh, om) = info.session.open;
            let (ch, cm) = info.session.close;
            assert!((oh, om) < (ch, cm), "{} hours", info.code);
            // Tax rules exist only for India, the US and the UK.
            assert_eq!(
                info.tax.is_some(),
                x == Exchange::Uk,
                "{} tax treatment",
                info.code
            );
        }
        assert_eq!(exchange_of("^HSI"), Some(Exchange::Hk));
        assert_eq!(exchange_of("^AXFJ"), Some(Exchange::Au));
        assert_eq!(exchange_of("RELIANCE.NS"), None);
        assert_eq!(exchange_of("AAPL"), None);
    }

    #[test]
    fn currency_symbols_and_minor_units() {
        assert_eq!(currency_symbol(Some("HKD")), "HK$");
        assert_eq!(currency_symbol(Some("SGD")), "S$");
        assert_eq!(currency_symbol(Some("CAD")), "C$");
        assert_eq!(currency_symbol(Some("AUD")), "A$");
        assert_eq!(currency_symbol(Some("GBp")), "GBp ");
        assert_eq!(currency_symbol(Some("CHF")), "CHF ");
        assert_eq!(currency_symbol(Some("KRW")), "\u{20A9}");
        assert_eq!(currency_symbol(Some("TWD")), "NT$");
        assert_eq!(currency_symbol(Some("CNY")), "CN\u{00A5}");
        assert_eq!(currency_symbol(Some("BRL")), "R$");
        assert_eq!(minor_unit("GBp"), Some(("GBP", 100.0)));
        assert_eq!(minor_unit("GBX"), Some(("GBP", 100.0)));
        assert_eq!(minor_unit("GBP"), None);
        let (pounds, cur) = to_major(118.2, "GBp");
        assert!((pounds - 1.182).abs() < 1e-12);
        assert_eq!(cur, "GBP");
        assert_eq!(to_major(214.4, "EUR"), (214.4, "EUR".to_string()));
        assert_eq!(Market::Global(Exchange::Jp).currency_symbol(), "\u{00A5}");
        assert_eq!(Market::Commodity.currency_symbol(), "\u{20B9}");
    }

    #[test]
    fn session_notes_know_crypto_and_fx_hours() {
        use chrono::TimeZone;
        let saturday = chrono::Utc
            .with_ymd_and_hms(2026, 10, 24, 12, 0, 0)
            .unwrap();
        let tuesday = chrono::Utc
            .with_ymd_and_hms(2026, 10, 20, 12, 0, 0)
            .unwrap();
        let sunday_evening = chrono::Utc
            .with_ymd_and_hms(2026, 10, 25, 22, 0, 0)
            .unwrap();
        assert_eq!(
            session_note(AssetClass::Fx, saturday),
            Some(Msg::SessionFxWeekend)
        );
        assert_eq!(
            session_note(AssetClass::Fx, tuesday),
            Some(Msg::SessionFxOpen)
        );
        assert_eq!(
            session_note(AssetClass::Fx, sunday_evening),
            Some(Msg::SessionFxOpen)
        );
        assert_eq!(
            session_note(AssetClass::Crypto, saturday),
            Some(Msg::SessionCrypto)
        );
        assert_eq!(session_note(AssetClass::Stock, tuesday), None);
    }

    #[test]
    fn resolves_index_and_colloquial_aliases() {
        assert_eq!(resolve_symbol("NIFTY", Market::In), "^NSEI");
        assert_eq!(resolve_symbol("nifty 50", Market::In), "^NSEI");
        assert_eq!(resolve_symbol("BANKNIFTY", Market::In), "^NSEBANK");
        assert_eq!(resolve_symbol("SENSEX", Market::In), "^BSESN");
        assert_eq!(resolve_symbol("INDIAVIX", Market::In), "^INDIAVIX");
        assert_eq!(resolve_symbol("SP500", Market::Us), "^GSPC");
        assert_eq!(resolve_symbol("NASDAQ", Market::Us), "^IXIC");
        assert_eq!(resolve_symbol("DJIA", Market::Us), "^DJI");
        // Dow Inc. and the DAX ETF trade under these tickers in the US.
        assert_eq!(resolve_symbol("DOW", Market::Us), "DOW");
        assert_eq!(resolve_symbol("DAX", Market::Us), "DAX");
        assert_eq!(resolve_symbol("DOW", Market::In), "^DJI");
        assert_eq!(resolve_symbol("DAX", Market::In), "^GDAXI");
        assert_eq!(resolve_symbol("VIX", Market::Us), "^VIX");

        // Colloquial Indian tickers and renames/demergers
        assert_eq!(resolve_symbol("SBI", Market::In), "SBIN.NS");
        assert_eq!(resolve_symbol("TATAMOTORS", Market::In), "TMPV.NS");
        assert_eq!(resolve_symbol("TATAMOTORS.NS", Market::In), "TMPV.NS");
        assert_eq!(resolve_symbol("ZOMATO", Market::In), "ETERNAL.NS");
        assert_eq!(resolve_symbol("L&T", Market::In), "LT.NS");
        assert_eq!(resolve_symbol("ICICI", Market::In), "ICICIBANK.NS");
        assert_eq!(resolve_symbol("AIRTEL", Market::In), "BHARTIARTL.NS");

        // US share-class dot notation
        assert_eq!(resolve_symbol("BRK.B", Market::Us), "BRK-B");
        assert_eq!(resolve_symbol("brk.a", Market::Us), "BRK-A");
    }

    #[test]
    fn suggest_symbols_finds_typos_and_company_names() {
        let rel = suggest_symbols("RELIANC", 3);
        assert!(rel.iter().any(|(s, _)| *s == "RELIANCE.NS"));

        let sbi = suggest_symbols("State Bank", 3);
        assert!(sbi.iter().any(|(s, _)| *s == "SBIN.NS"));

        let aapl = suggest_symbols("AAPL.NS", 3);
        assert!(aapl.iter().any(|(s, _)| *s == "AAPL"));
    }
}
