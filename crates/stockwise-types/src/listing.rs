//! Which currency a listing is quoted in, decided from the exact symbol alone.
//!
//! An exchange is named only when its symbols settle the question. Several list funds in
//! more than one currency under look-alike tickers, and some quote shares in hundredths of
//! the currency, so for those the answer is a reason instead of a guess, until the price feed has
//! said what it quotes the listing in (see [`crate::QuoteUnit`]).

use crate::instrument::InstrumentId;
use crate::money::{Currency, Qty, Side};
use crate::position::Position;
use rust_decimal::Decimal;

const PENCE: &str =
    "London lists shares in pence and funds in pounds, dollars or euros under similar tickers";
const MIXED: &str = "this exchange lists funds in several currencies under similar tickers";
const HUNDREDTHS: &str = "this exchange quotes prices in hundredths of its currency";
const CLASS: &str = "this kind of listing can be in more than one currency on its exchange";
const DISAGREE: &str = "its exchange and the price feed name different currencies";
/// Reasons that the price feed's own answer settles.
const FEED_KNOWS: &[&str] = &[PENCE, MIXED, HUNDREDTHS, CLASS];
const UNKNOWN: &str = "the symbol does not say which market it is quoted on";

const US_INDICES: &[&str] = &["^GSPC", "^DJI", "^IXIC", "^NDX", "^RUT", "^VIX"];

/// An exchange: the prefixes accepted for it, its Yahoo suffix, and its currency or the
/// reason the symbol cannot tell.
type Exchange = (
    &'static [&'static str],
    &'static str,
    Result<&'static str, &'static str>,
);

const EXCHANGES: &[Exchange] = &[
    (&["NSE", "NSE_EQ"], "NS", Ok("INR")),
    (&["BSE", "BSE_EQ"], "BO", Ok("INR")),
    (&["LON", "LSE"], "L", Err(PENCE)),
    (&["XETRA", "XETR", "ETR"], "DE", Ok("EUR")),
    (&["FRA"], "F", Ok("EUR")),
    (&["EPA"], "PA", Err(MIXED)),
    (&["AMS"], "AS", Err(MIXED)),
    (&["EBR"], "BR", Err(MIXED)),
    (&["BIT"], "MI", Ok("EUR")),
    (&["BME"], "MC", Ok("EUR")),
    (&["SWX"], "SW", Err(MIXED)),
    (&["STO"], "ST", Err(MIXED)),
    (&["CPH"], "CO", Ok("DKK")),
    (&["HEL"], "HE", Ok("EUR")),
    (&["OSL"], "OL", Ok("NOK")),
    (&["TSX"], "TO", Ok("CAD")),
    (&["TSXV", "CVE"], "V", Ok("CAD")),
    (&["ASX"], "AX", Ok("AUD")),
    (&["NZE"], "NZ", Ok("NZD")),
    (&["HKEX", "HKG", "SEHK"], "HK", Ok("HKD")),
    (&["TYO"], "T", Ok("JPY")),
    (&["SGX"], "SI", Err(MIXED)),
    (&["SHA"], "SS", Ok("CNY")),
    (&["SHE"], "SZ", Ok("CNY")),
    (&["BVMF"], "SA", Ok("BRL")),
    (&["BMV"], "MX", Ok("MXN")),
    // No prefix is accepted for these, only the Yahoo ticker.
    (&[], "VI", Ok("EUR")),
    (&[], "KS", Ok("KRW")),
    (&[], "KQ", Ok("KRW")),
    (&[], "TW", Ok("TWD")),
    (&[], "TWO", Ok("TWD")),
    (&[], "JO", Err(HUNDREDTHS)),
    (&[], "TA", Err(HUNDREDTHS)),
];

/// Yahoo ticker suffix for an exchange prefix (`LON` -> `L`), when the prefix is known.
#[must_use]
pub fn exchange_suffix(venue: &str) -> Option<&'static str> {
    EXCHANGES
        .iter()
        .find(|(prefixes, ..)| prefixes.contains(&venue))
        .map(|&(_, suffix, _)| suffix)
}

/// Currency of `local` (the ticker without its exchange) on the exchange with `suffix`.
/// Exchanges whose codes carry the currency are read by their numbering rules.
fn listing_currency(suffix: &str, local: &str) -> Option<Result<&'static str, &'static str>> {
    let (.., default) = *EXCHANGES.iter().find(|(_, s, _)| *s == suffix)?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    Some(match suffix {
        // `.U` units trade in US dollars. Some preferred shares do too, with nothing in the
        // ticker to say so (`ENB.PR.V`), so only the plain classes are read as Canadian.
        "TO" | "V" => match local.split_once('-') {
            None | Some((_, "A" | "B" | "UN")) => default,
            Some((_, "U")) => Ok("USD"),
            Some(_) => Err(CLASS),
        },
        // Funds have extra counters in US dollars (9000s, 9800s) and yuan (80000s), and
        // 4000 to 6029 holds debt in several currencies.
        "HK" => match local.parse::<u32>() {
            Ok(1..=3999 | 6030..=8999 | 9600..=9799 | 9850..=9999) if digits(local) => default,
            _ => Err(CLASS),
        },
        // B shares: US dollars in Shanghai, Hong Kong dollars in Shenzhen.
        "SS" | "SZ" if local.len() != 6 || !digits(local) => Err(CLASS),
        "SS" if local.starts_with("900") => Ok("USD"),
        "SZ" if local.starts_with("20") => Ok("HKD"),
        // A letter marks other fund classes, such as `00636K` in US dollars.
        "TW" | "TWO" if !digits(local) => Err(CLASS),
        _ => default,
    })
}

/// Quote currency of a Binance symbol, as the feed requests it (`BTC-USD` means `BTCUSDT`).
fn binance_quote(symbol: &str) -> Option<&'static str> {
    const QUOTES: &[&str] = &[
        "USDT", "USDC", "FDUSD", "BTC", "ETH", "BNB", "EUR", "GBP", "TRY", "BRL", "JPY",
    ];
    if let Some((base, quote)) = symbol.rsplit_once(['-', '/', '_']) {
        if base.is_empty() {
            return None;
        }
        if quote == "USD" {
            return Some("USDT");
        }
        return QUOTES.iter().find(|q| **q == quote).copied();
    }
    if let Some(&quote) = QUOTES.iter().find(|q| symbol.ends_with(**q)) {
        // `WBTC` and `STETH` are coins, not pairs.
        let base = symbol.len() - quote.len();
        return (quote == "USDT" || base >= 3).then_some(quote);
    }
    (symbol.ends_with("USD") && symbol.len() > 3 && !symbol.ends_with("BUSD")).then_some("USDT")
}

/// Quote currency of a Coinbase product, as the feed requests it (`BTCUSD` means `BTC-USD`).
fn coinbase_quote(symbol: &str) -> Option<&'static str> {
    const JOINED: &[&str] = &["USDT", "USDC", "USD", "EUR", "GBP", "BTC"];
    if let Some((base, quote)) = symbol.rsplit_once(['-', '/']) {
        return JOINED
            .iter()
            .chain(&["ETH", "INR"])
            .find(|q| **q == quote && !base.is_empty())
            .copied();
    }
    JOINED
        .iter()
        .find(|q| symbol.len() > q.len() && symbol.ends_with(**q))
        .copied()
}

/// Quote currency of a dashed crypto pair on Yahoo (`BTC-EUR`). `-USD` goes to Coinbase.
fn yahoo_pair_quote(symbol: &str) -> Option<&'static str> {
    let (_, quote) = symbol
        .split_once('-')
        .filter(|(base, _)| !base.is_empty())?;
    ["EUR", "GBP", "JPY", "INR", "BTC"]
        .into_iter()
        .find(|q| *q == quote)
}

/// Whether `symbol` is shaped like a US ticker: up to five letters, then an optional share
/// class (`BRK.B`, `BRK-B`) or a preferred, unit or warrant mark (`JPM-PC`, `XYZ-WT`).
fn is_us_ticker(symbol: &str) -> bool {
    let letters = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_uppercase());
    let (base, class_ok) = match symbol.split_once(['.', '-']) {
        None => (symbol, true),
        Some((base, class)) => {
            let longest = if symbol.contains('.') { 1 } else { 2 };
            let short = class.len() <= longest || (longest == 2 && class.starts_with("WT"));
            (base, letters(class) && short)
        }
    };
    class_ok && letters(base) && base.len() <= 5
}

/// Prefixes that do not change which listing a US ticker means.
const US_VENUES: &[&str] = &[
    "NASDAQ", "NYSE", "AMEX", "ARCA", "NYSEARCA", "BATS", "ALPACA",
];

/// Brokers that trade on several exchanges, so that only a full ticker (`INFY.NS`) settles which
/// listing is meant.
const BROKERS: &[&str] = &["IBKR", "ZERODHA", "ANGEL", "UPSTOX", "DHAN", "FYERS"];

impl InstrumentId {
    /// Yahoo ticker of this listing (`NSE:RELIANCE` -> `RELIANCE.NS`, `LON:VWRL` -> `VWRL.L`,
    /// `HKEX:5` -> `0005.HK`, `NASDAQ:AAPL` -> `AAPL`).
    #[must_use]
    pub fn yahoo_ticker(&self) -> String {
        let symbol = self.symbol();
        let Some(suffix) = exchange_suffix(self.venue()).filter(|_| !symbol.starts_with('^'))
        else {
            return symbol.to_string();
        };
        // Indian tickers are passed through when already dotted.
        if matches!(suffix, "NS" | "BO") {
            return if symbol.contains('.') {
                symbol.to_string()
            } else {
                format!("{symbol}.{suffix}")
            };
        }
        // Elsewhere a dot is a share class that Yahoo writes as a dash (`RCI.B` -> `RCI-B.TO`).
        let base = symbol
            .strip_suffix(suffix)
            .and_then(|s| s.strip_suffix('.'))
            .unwrap_or(symbol)
            .trim_end_matches('.')
            .replace('.', "-");
        match base.parse::<u32>() {
            Ok(code) if suffix == "HK" => format!("{code:04}.HK"),
            _ => format!("{base}.{suffix}"),
        }
    }

    /// Whether this name has a broker's prefix and a ticker that does not say which exchange is
    /// meant (`ZERODHA:INFY`), so that it cannot be told from another name of the same share.
    #[must_use]
    pub fn exchange_unstated(&self) -> bool {
        BROKERS.contains(&self.venue()) && self.is_canonical()
    }

    /// [`Self::yahoo_ticker`] when this name has a prefix that surely means that listing. `None`
    /// for a name without one, for crypto venues, and for a prefix that leaves a doubt.
    pub(crate) fn listing_ticker(&self) -> Option<String> {
        let (venue, symbol) = (self.venue(), self.symbol());
        let dotted = || {
            let suffix = symbol.rsplit_once('.').map(|(_, suffix)| suffix);
            EXCHANGES.iter().any(|(_, s, _)| suffix == Some(*s))
        };
        let sure = venue == "YAHOO"
            || (exchange_suffix(venue).is_some() && {
                let indian = self.is_indian_market() && !symbol.starts_with('^');
                !indian || !symbol.contains('.') || dotted()
            })
            || (US_VENUES.contains(&venue) && (is_us_ticker(symbol) || dotted()))
            || (BROKERS.contains(&venue) && dotted())
            || ((US_VENUES.contains(&venue) || BROKERS.contains(&venue))
                && symbol.starts_with('^'));
        sure.then(|| self.yahoo_ticker())
    }

    /// Currency that prices of this instrument are in, following the ticker the keyless feeds
    /// request, or the reason it is not known, in which case it must not be booked. It is a main
    /// currency: a London share quoted in pence is in pounds.
    pub fn quote_currency(&self) -> Result<Currency, &'static str> {
        let by_symbol = self.quote_code();
        match (self.unit(), by_symbol) {
            (Some(unit), Err(reason)) if FEED_KNOWS.contains(&reason) => Ok(unit.currency()),
            (Some(unit), Ok(code)) if unit.currency().code() != code => Err(DISAGREE),
            _ => by_symbol?.parse().map_err(|_| UNKNOWN),
        }
    }

    /// Whether only the price feed can say which currency this listing is in (`VOD.L`, `MC.PA`).
    #[must_use]
    pub fn currency_from_feed(&self) -> bool {
        self.quote_code()
            .is_err_and(|reason| FEED_KNOWS.contains(&reason))
    }

    /// Currencies this instrument may turn out to be in, to ask for exchange rates beside its first
    /// price.
    #[must_use]
    pub fn possible_currencies(&self) -> Vec<Currency> {
        if self.unit().is_some() || !self.currency_from_feed() {
            return self.quote_currency().into_iter().collect();
        }
        let after_dot = || Some(self.symbol().rsplit_once('.')?.1);
        let home = match exchange_suffix(self.venue()).or_else(after_dot) {
            Some("L") => "GBP",
            Some("SW") => "CHF",
            Some("ST") => "SEK",
            Some("SI") => "SGD",
            Some("JO") => "ZAR",
            Some("TA") => "ILS",
            Some("TO" | "V") => "CAD",
            Some("HK") => "HKD",
            Some("TW" | "TWO") => "TWD",
            Some("SS" | "SZ") => "CNY",
            _ => "EUR",
        };
        let mut all: Vec<Currency> = home.parse().into_iter().collect();
        if home == "HKD" {
            // Its counters in the 80000s.
            all.extend("CNY".parse::<Currency>());
        }
        all.extend([Currency::EUR, Currency::USD]);
        all.dedup();
        all
    }

    fn quote_code(&self) -> Result<&'static str, &'static str> {
        let symbol = self.symbol();
        if symbol.contains('=') {
            return Err("futures and exchange rates are priced per contract, some in cents");
        }
        if symbol.starts_with('^') {
            return match symbol {
                _ if self.is_indian_index() => Ok("INR"),
                _ if US_INDICES.contains(&symbol) => Ok("USD"),
                _ => Err("this index is not one whose currency is known"),
            };
        }
        match self.venue() {
            "BINANCE" => return binance_quote(symbol).ok_or(UNKNOWN),
            "COINBASE" => return coinbase_quote(symbol).ok_or(UNKNOWN),
            #[cfg(feature = "personal")]
            "AMFI" => return Ok("INR"),
            _ => {}
        }
        if let Some(suffix) = exchange_suffix(self.venue()) {
            if matches!(suffix, "NS" | "BO") {
                // The feed takes a dotted ticker here as it is, whatever its exchange.
                return match symbol.rsplit_once('.') {
                    None | Some((_, "NS" | "BO")) => Ok("INR"),
                    Some(_) => Err("the prefix and the ticker name different exchanges"),
                };
            }
            let local = symbol
                .strip_suffix(suffix)
                .and_then(|s| s.strip_suffix('.'))
                .unwrap_or(symbol)
                .trim_end_matches('.')
                .replace('.', "-");
            return listing_currency(suffix, &local).unwrap_or(Err(UNKNOWN));
        }
        if symbol.ends_with("USDT") {
            return Ok("USDT");
        }
        if symbol.ends_with("-USD") {
            return Ok("USD");
        }
        if let Some((local, suffix)) = symbol.rsplit_once('.')
            && let Some(currency) = listing_currency(suffix, local)
        {
            return currency;
        }
        if let Some(quote) = yahoo_pair_quote(symbol) {
            return Ok(quote);
        }
        if is_us_ticker(symbol) {
            return Ok("USD");
        }
        Err(UNKNOWN)
    }

    /// Whether this is a US share, fund or index (`AAPL`, `NYSE:BRK.B`, `^GSPC`), as opposed
    /// to something else quoted in US dollars.
    #[must_use]
    pub fn is_us_listing(&self) -> bool {
        US_INDICES.contains(&self.symbol())
            || (is_us_ticker(self.symbol())
                && exchange_suffix(self.venue()).is_none()
                && !self.is_crypto_pair()
                && self.quote_code() == Ok("USD"))
    }

    /// Whether this is a crypto pair (`BINANCE:BTCUSDT`, `BTC-USD`, `BTC-EUR`).
    #[must_use]
    pub fn is_crypto_pair(&self) -> bool {
        let symbol = self.symbol();
        matches!(self.venue(), "BINANCE" | "COINBASE")
            || (exchange_suffix(self.venue()).is_none()
                && (symbol.ends_with("USDT")
                    || symbol.ends_with("-USD")
                    || yahoo_pair_quote(symbol).is_some()))
    }

    /// Currency to book an order in. A holding opened in another currency, before this
    /// listing's own was known, is closed in the currency it was opened in; every other
    /// order uses [`Self::infer_currency`].
    #[must_use]
    pub fn booking_currency(
        &self,
        side: Side,
        qty: Qty,
        positions: &[Position],
        fallback: Currency,
    ) -> Currency {
        positions
            .iter()
            .find(|p| p.instrument == *self && qty.as_decimal() <= p.closable_qty(side))
            .map_or_else(|| self.infer_currency(fallback), |p| p.currency)
    }
}

impl Position {
    /// Largest quantity an order on `side` can take off this position; negative or zero
    /// when that side would add to it.
    #[must_use]
    pub fn closable_qty(&self, side: Side) -> Decimal {
        -side.sign() * self.net_qty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::QuoteUnit;
    use crate::money::Price;
    use crate::position::Lot;
    use rust_decimal_macros::dec;

    fn id(raw: &str) -> InstrumentId {
        raw.parse().unwrap()
    }

    #[test]
    fn every_exchange_has_a_currency_or_a_reason() {
        // One ticker per exchange, in suffix form; `None` stays unbookable.
        let cases: &[(&str, &str, Option<&str>)] = &[
            ("INFY", "NS", Some("INR")),
            ("TCS", "BO", Some("INR")),
            ("VOD", "L", None),
            ("SAP", "DE", Some("EUR")),
            ("SAP", "F", Some("EUR")),
            ("MC", "PA", None),
            ("ASML", "AS", None),
            ("KBC", "BR", None),
            ("ENI", "MI", Some("EUR")),
            ("SAN", "MC", Some("EUR")),
            ("NESN", "SW", None),
            ("VOLV-B", "ST", None),
            ("NOVO-B", "CO", Some("DKK")),
            ("NOKIA", "HE", Some("EUR")),
            ("EQNR", "OL", Some("NOK")),
            ("SHOP", "TO", Some("CAD")),
            ("ABC", "V", Some("CAD")),
            ("BHP", "AX", Some("AUD")),
            ("AIR", "NZ", Some("NZD")),
            ("0700", "HK", Some("HKD")),
            ("7203", "T", Some("JPY")),
            ("D05", "SI", None),
            ("600519", "SS", Some("CNY")),
            ("000001", "SZ", Some("CNY")),
            ("PETR4", "SA", Some("BRL")),
            ("WALMEX", "MX", Some("MXN")),
            ("OMV", "VI", Some("EUR")),
            ("005930", "KS", Some("KRW")),
            ("035720", "KQ", Some("KRW")),
            ("2330", "TW", Some("TWD")),
            ("6488", "TWO", Some("TWD")),
            ("NPN", "JO", None),
            ("TEVA", "TA", None),
        ];
        assert_eq!(cases.len(), EXCHANGES.len());
        for (local, suffix, want) in cases {
            let (prefixes, ..) = EXCHANGES.iter().find(|(_, s, _)| s == suffix).unwrap();
            let raws = prefixes
                .iter()
                .map(|p| format!("{p}:{local}"))
                .chain([format!("{local}.{suffix}")]);
            for raw in raws {
                let got = id(&raw).quote_currency();
                let want = want.map(|c| c.parse::<Currency>().unwrap());
                assert_eq!(got.ok(), want, "{raw}");
            }
        }
        // Scales come from the currency table, so amounts round correctly.
        let yen = id("TYO:7203").quote_currency().unwrap();
        assert_eq!(yen.minor_scale(), 0);
    }

    #[test]
    fn the_feed_settles_what_the_symbol_does_not() {
        let unit = |code| QuoteUnit::from_feed(code).unwrap();
        for (raw, code, want) in [
            ("VOD.L", "GBp", Some("GBP")),
            ("LON:VWRL", "GBP", Some("GBP")),
            ("CSPX.L", "USD", Some("USD")),
            ("MC.PA", "EUR", Some("EUR")),
            ("NESN.SW", "CHF", Some("CHF")),
            ("D05.SI", "SGD", Some("SGD")),
            ("NPN.JO", "ZAc", Some("ZAR")),
            ("TEVA.TA", "ILA", Some("ILS")),
            ("9834.HK", "USD", Some("USD")),
            ("SAP.DE", "EUR", Some("EUR")),
            // Never guess which of two answers is right.
            ("SAP.DE", "USD", None),
            ("AAPL", "GBp", None),
            // Points and contracts stay what they are.
            ("^FTSE", "GBP", None),
            ("GC=F", "USD", None),
            ("FOO.XX", "USD", None),
        ] {
            let known = id(raw).with_unit(unit(code));
            let got = known.quote_currency().ok();
            assert_eq!(got.as_ref().map(Currency::code), want, "{raw} in {code}");
            assert_eq!(known, id(raw));
            assert_eq!(known.canonical().unit(), known.unit());
        }
        for (raw, from_feed) in [("VOD.L", true), ("NESN.SW", true), ("SAP.DE", false)] {
            assert_eq!(id(raw).currency_from_feed(), from_feed, "{raw}");
        }
        assert!(!id("^FTSE").currency_from_feed() && !id("FOO.XX").currency_from_feed());
        let codes = |id: InstrumentId| -> Vec<String> {
            let all = id.possible_currencies();
            all.iter().map(|c| c.code().to_string()).collect()
        };
        assert_eq!(codes(id("VOD.L")), ["GBP", "EUR", "USD"]);
        assert_eq!(codes(id("MC.PA")), ["EUR", "USD"]);
        assert_eq!(codes(id("VOD.L").with_unit(unit("GBp"))), ["GBP"]);
        assert_eq!(codes(id("AAPL")), ["USD"]);
        // Tencent's counter in yuan.
        assert_eq!(codes(id("80700.HK")), ["HKD", "CNY", "EUR", "USD"]);
        assert_eq!(codes(id("0700.HK")), ["HKD"]);
    }

    #[test]
    fn classes_and_codes_that_change_the_currency() {
        for (raw, want) in [
            ("TSX:RCI.B", Some("CAD")),
            ("RCI-B.TO", Some("CAD")),
            ("TSX:SRU.UN", Some("CAD")),
            ("TSX:DLR.U", Some("USD")),
            ("DLR-U.TO", Some("USD")),
            ("TSX:ENB.PR.V", None),
            ("ENB-PV.TO", None),
            ("HKEX:5", Some("HKD")),
            ("9988.HK", Some("HKD")),
            ("9834.HK", None),
            ("9010.HK", None),
            ("80700.HK", None),
            ("5000.HK", None),
            ("HKEX:ABC", None),
            ("900901.SS", Some("USD")),
            ("SHE:200012", Some("HKD")),
            ("SHA:ABC", None),
            ("00636K.TW", None),
            ("NASDAQ:SAP.DE", Some("EUR")),
            ("NSE:VWRL.L", None),
            ("NSE:FOO.B", None),
        ] {
            let got = id(raw).quote_currency().ok();
            assert_eq!(got.as_ref().map(Currency::code), want, "{raw}");
        }
    }

    #[test]
    fn us_listings_are_in_dollars_and_other_shapes_are_unknown() {
        for raw in [
            "AAPL",
            "F",
            "GOOGL",
            "BRK.B",
            "BRK-B",
            "NYSE:BF.B",
            "RCI.B",
            "JPM-PC",
            "OXY-WT",
            "ALPACA:AAPL",
            "^GSPC",
            "^VIX",
        ] {
            assert_eq!(id(raw).quote_currency(), Ok(Currency::USD), "{raw}");
            assert_eq!(id(raw).infer_currency(Currency::INR), Currency::USD);
            assert!(id(raw).is_us_listing(), "{raw}");
        }
        // Quoted in dollars, or shaped like a US ticker, but not US listings.
        for raw in [
            "BTC-USD",
            "TSX:DLR.U",
            "900901.SS",
            "SAP.DE",
            "NSE:INFY",
            "LON:VOD",
        ] {
            assert!(!id(raw).is_us_listing(), "{raw}");
        }
        for raw in [
            "GC=F",
            "ZC=F",
            "EURUSD=X",
            "JPY=X",
            "^FTSE",
            "^N225",
            "LON:^FTSE",
            "FOO.XX",
            "FOO-BAR",
            "ETHBTC",
            "500325",
            "AAPL260116C00200000",
        ] {
            assert!(id(raw).quote_currency().is_err(), "{raw}");
            assert_eq!(id(raw).infer_currency(Currency::INR), Currency::INR);
        }
    }

    #[test]
    fn crypto_pairs_name_their_quote_only_when_certain() {
        for (raw, want) in [
            ("BINANCE:BTCUSDT", Some("USDT")),
            ("BTCUSDT", Some("USDT")),
            ("BINANCE:BTC-USD", Some("USDT")),
            ("BINANCE:BTCUSD", Some("USDT")),
            ("BINANCE:ETHBTC", Some("BTC")),
            ("BINANCE:ETH/BTC", Some("BTC")),
            ("BINANCE:BTCEUR", Some("EUR")),
            ("BINANCE:BTCFDUSD", Some("FDUSD")),
            ("BINANCE:BTCUSDC", Some("USDC")),
            ("BINANCE:BNBBUSD", None),
            ("BINANCE:WBTC", None),
            ("BINANCE:SOLXYZ", None),
            ("BTC-USD", Some("USD")),
            ("COINBASE:ETH-USD", Some("USD")),
            ("COINBASE:BTCUSD", Some("USD")),
            ("COINBASE:BTC-EUR", Some("EUR")),
            ("COINBASE:BTC-USDC", Some("USDC")),
            ("COINBASE:ETH-BTC", Some("BTC")),
            ("COINBASE:BTC-XYZ", None),
            ("BTC-EUR", Some("EUR")),
            ("BTC-GBP", Some("GBP")),
            ("ETH-BTC", Some("BTC")),
            ("BTC-XYZ", None),
        ] {
            let got = id(raw).quote_currency().ok();
            assert_eq!(got.as_ref().map(Currency::code), want, "{raw}");
        }
        for raw in ["BTC-EUR", "BINANCE:ETHBTC", "BTC-USD"] {
            assert!(id(raw).is_crypto_pair(), "{raw}");
        }
        for raw in ["BRK-B", "SAP.DE", "AAPL"] {
            assert!(!id(raw).is_crypto_pair(), "{raw}");
        }
    }

    #[test]
    fn a_holding_is_closed_in_the_currency_it_was_opened_in() {
        let inst = id("SAP.DE");
        let held = |n| {
            [Position {
                instrument: inst.clone(),
                currency: Currency::USD,
                multiplier: dec!(1),
                lots: vec![Lot {
                    qty: Qty::new(n),
                    unit_cost: Price::try_new(dec!(100)).unwrap(),
                    fee: dec!(0),
                    opened_ts_ns: 0,
                }],
                realized_pnl: dec!(0),
            }]
        };
        let book = |side, n, positions: &[Position]| {
            inst.booking_currency(side, Qty::new(n), positions, Currency::INR)
        };
        assert_eq!(book(Side::Sell, dec!(2), &held(dec!(2))), Currency::USD);
        assert_eq!(book(Side::Buy, dec!(2), &held(dec!(-2))), Currency::USD);
        assert_eq!(book(Side::Sell, dec!(3), &held(dec!(2))), Currency::EUR);
        assert_eq!(book(Side::Buy, dec!(1), &held(dec!(2))), Currency::EUR);
        assert_eq!(book(Side::Sell, dec!(1), &[]), Currency::EUR);
    }
}
