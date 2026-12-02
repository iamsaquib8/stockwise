//! `screen` queries: conditions over the quote and fundamentals fields
//! StockWise already fetches, such as `roce > 20 and pe < 25 and mcap > 5000`.
//!
//! A hand-written tokenizer and recursive-descent parser (no dependency).
//! The grammar, loosest binding first:
//!
//! ```text
//! query   = or
//! or      = and { "or" and }
//! and     = unary { "and" unary }
//! unary   = "not" unary | primary
//! primary = "(" or ")" | number-field op number | flag-field [ ("=" | "!=") bool ]
//! op      = "<" | "<=" | ">" | ">=" | "=" | "==" | "!=" | "<>"
//! number  = [ "-" ] digits [ "." digits ] [ "%" ]
//! bool    = "true" | "false"
//! ```
//!
//! Keywords and field names ignore case. Errors name the column of the bad
//! token and draw a caret under it; an unknown field suggests the closest one.
//!
//! A row is judged with three-valued logic: a field the row lacks is unknown,
//! `false and unknown` is false and `true or unknown` is true. A row matches
//! only when every field the query uses is present and the query holds. A
//! row that lacks one is left out and counted as missing data, unless the
//! fields it has already rule it out. Nothing is guessed.
//!
//! Presets are named queries ([`QUERY_PRESETS`]: technical setups, quant
//! frameworks, investor screens), next to the five classic ones. A
//! [`Framework`] (`--rank magic-formula`) ranks the matches of a query by
//! several fields at once. [`frameworks`] computes the technical and annual
//! fields. A screen is a filter over reported data, never a recommendation.

pub mod frameworks;

use crate::api::{DatedBar, Quote};
use crate::market::Market;
use crate::output::CsvRow;
use chrono::NaiveDate;
use serde::Serialize;
use serde::ser::{SerializeMap, Serializer};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;

// ───────────────────────────────────────────────────────────────
// Fields
// ───────────────────────────────────────────────────────────────

/// Where a field's value comes from, cheapest first. A screen fetches the
/// per-stock sources only for the stocks the cheaper fields leave in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Source {
    /// The bulk quote every scan already has.
    Quote,
    /// Yahoo `quoteSummary`: one request per stock.
    Fundamentals,
    /// A year of daily closes: one request per stock.
    History,
    /// Annual statements, as `results --annual` reads them (kept in cache.db).
    Annual,
}

impl Source {
    /// The per-stock sources, in the order a screen fetches them.
    pub const PER_STOCK: [Source; 3] = [Source::Fundamentals, Source::History, Source::Annual];

    pub fn as_str(self) -> &'static str {
        match self {
            Source::Quote => "quote",
            Source::Fundamentals => "fundamentals",
            Source::History => "history",
            Source::Annual => "annual",
        }
    }

    /// What fetching this source costs, for `screen --fields`.
    pub fn about(self) -> &'static str {
        match self {
            Source::Quote => "every stock of the scan, no extra request",
            Source::Fundamentals => "Yahoo quoteSummary, one request per stock still in the screen",
            Source::History => "a year of daily prices, one request per stock still in the screen",
            Source::Annual => {
                "annual statements (as `results --annual`), per stock still in the screen; \
                 kept in cache.db for 6 hours"
            }
        }
    }

    /// What a progress line says is being fetched.
    pub fn fetching(self) -> &'static str {
        match self {
            Source::Quote => "quotes",
            Source::Fundamentals => "fundamentals",
            Source::History => "a year of prices",
            Source::Annual => "annual statements",
        }
    }
}

/// A number compared with `< <= > >= = !=`, or a flag that is true or false.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Number,
    Flag,
}

/// How a value reads in the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    /// Two decimals (prices, EPS).
    Plain,
    /// One decimal and a `%` sign; a query may write `15%`.
    Percent,
    /// Two decimals (P/E, debt to equity).
    Ratio,
    /// No decimals (market cap, volume, RSI).
    Whole,
    /// `yes` or `no`.
    Flag,
}

/// A field a query can use. The order is [`FIELDS`]'s.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Field {
    Price,
    DayChange,
    Pe,
    ForwardPe,
    Pb,
    Mcap,
    DividendYield,
    Eps,
    ForwardEpsGrowth,
    From52wHigh,
    From52wLow,
    Above50dma,
    Above200dma,
    Volume,
    AvgVolume,
    Roe,
    DebtToEquity,
    ProfitMargin,
    RevenueGrowth,
    EarningsGrowth,
    CurrentRatio,
    Beta,
    Rsi,
    Change52w,
    Roce,
    RelVolume,
    Gap,
    Dma50ToDma200,
    PayoutRatio,
    Peg,
    PePb,
    TargetUpside,
    AnalystRating,
    Analysts,
    GoldenCross,
    DeathCross,
    Nr7,
    InsideBar,
    Dma200Change1m,
    MaxDrawdown1y,
    RoceMin3y,
    RevenueCagr3y,
    ProfitCagr3y,
    RevenueUpYears,
    ProfitUpYears,
    CfoToProfit3y,
    Piotroski,
    AltmanZ,
    EarningsYield,
}

/// One field: its name in a query, unit, source and meaning.
#[derive(Debug)]
pub struct FieldInfo {
    pub field: Field,
    pub name: &'static str,
    pub kind: Kind,
    pub unit: &'static str,
    pub source: Source,
    pub style: Style,
    pub about: &'static str,
}

const fn number(
    field: Field,
    name: &'static str,
    unit: &'static str,
    source: Source,
    style: Style,
    about: &'static str,
) -> FieldInfo {
    FieldInfo {
        field,
        name,
        kind: Kind::Number,
        unit,
        source,
        style,
        about,
    }
}

const fn flag(field: Field, name: &'static str, source: Source, about: &'static str) -> FieldInfo {
    FieldInfo {
        field,
        name,
        kind: Kind::Flag,
        unit: "true/false",
        source,
        style: Style::Flag,
        about,
    }
}

/// Unit text of the market cap; [`unit_in`] names it for a market.
const MCAP_UNIT: &str = "crore (India), million elsewhere";

/// Every field, in [`Field`] order.
pub const FIELDS: &[FieldInfo] = &[
    number(
        Field::Price,
        "price",
        "listing currency",
        Source::Quote,
        Style::Plain,
        "Last price",
    ),
    number(
        Field::DayChange,
        "day_change",
        "%",
        Source::Quote,
        Style::Percent,
        "Change today",
    ),
    number(
        Field::Pe,
        "pe",
        "x",
        Source::Quote,
        Style::Ratio,
        "Price to trailing 12-month earnings",
    ),
    number(
        Field::ForwardPe,
        "forward_pe",
        "x",
        Source::Quote,
        Style::Ratio,
        "Price to expected earnings",
    ),
    number(
        Field::Pb,
        "pb",
        "x",
        Source::Quote,
        Style::Ratio,
        "Price to book value",
    ),
    number(
        Field::Mcap,
        "mcap",
        MCAP_UNIT,
        Source::Quote,
        Style::Whole,
        "Market capitalisation",
    ),
    number(
        Field::DividendYield,
        "dividend_yield",
        "%",
        Source::Quote,
        Style::Percent,
        "Trailing dividend yield",
    ),
    number(
        Field::Eps,
        "eps",
        "listing currency",
        Source::Quote,
        Style::Plain,
        "Trailing 12-month earnings per share",
    ),
    number(
        Field::ForwardEpsGrowth,
        "forward_eps_growth",
        "%",
        Source::Quote,
        Style::Percent,
        "Expected EPS against trailing EPS (trailing EPS above zero)",
    ),
    number(
        Field::From52wHigh,
        "from_52w_high",
        "%",
        Source::Quote,
        Style::Percent,
        "Price against the 52-week high (0 at the high, negative below it)",
    ),
    number(
        Field::From52wLow,
        "from_52w_low",
        "%",
        Source::Quote,
        Style::Percent,
        "Price above the 52-week low",
    ),
    flag(
        Field::Above50dma,
        "above_50dma",
        Source::Quote,
        "Price above its 50-day average",
    ),
    flag(
        Field::Above200dma,
        "above_200dma",
        Source::Quote,
        "Price above its 200-day average",
    ),
    number(
        Field::Volume,
        "volume",
        "shares",
        Source::Quote,
        Style::Whole,
        "Shares traded today",
    ),
    number(
        Field::AvgVolume,
        "avg_volume",
        "shares",
        Source::Quote,
        Style::Whole,
        "Average shares traded a day over 3 months",
    ),
    number(
        Field::Roe,
        "roe",
        "%",
        Source::Fundamentals,
        Style::Percent,
        "Return on equity, trailing 12 months",
    ),
    number(
        Field::DebtToEquity,
        "debt_to_equity",
        "x",
        Source::Fundamentals,
        Style::Ratio,
        "Total debt over shareholders' equity, a ratio: 0.5 is debt of half the equity",
    ),
    number(
        Field::ProfitMargin,
        "profit_margin",
        "%",
        Source::Fundamentals,
        Style::Percent,
        "Net profit over revenue, trailing 12 months",
    ),
    number(
        Field::RevenueGrowth,
        "revenue_growth",
        "%",
        Source::Fundamentals,
        Style::Percent,
        "Revenue of the latest quarter against a year before",
    ),
    number(
        Field::EarningsGrowth,
        "earnings_growth",
        "%",
        Source::Fundamentals,
        Style::Percent,
        "Earnings of the latest quarter against a year before",
    ),
    number(
        Field::CurrentRatio,
        "current_ratio",
        "x",
        Source::Fundamentals,
        Style::Ratio,
        "Current assets over current liabilities",
    ),
    number(
        Field::Beta,
        "beta",
        "x",
        Source::Fundamentals,
        Style::Ratio,
        "Price moves against the market's",
    ),
    number(
        Field::Rsi,
        "rsi",
        "0-100",
        Source::History,
        Style::Whole,
        "RSI (14) of daily closes",
    ),
    number(
        Field::Change52w,
        "change_52w",
        "%",
        Source::History,
        Style::Percent,
        "Price change over 52 weeks",
    ),
    number(
        Field::Roce,
        "roce",
        "%",
        Source::Annual,
        Style::Percent,
        "Return on capital employed, latest fiscal year (EBIT over total assets less current liabilities)",
    ),
    number(
        Field::RelVolume,
        "rel_volume",
        "x",
        Source::Quote,
        Style::Ratio,
        "Shares traded today over the 3-month daily average (a session in progress counts what has traded so far)",
    ),
    number(
        Field::Gap,
        "gap",
        "%",
        Source::Quote,
        Style::Percent,
        "Today's open against the previous close",
    ),
    number(
        Field::Dma50ToDma200,
        "dma50_to_dma200",
        "%",
        Source::Quote,
        Style::Percent,
        "50-day average against the 200-day average (above 0 when the 50-day is higher)",
    ),
    number(
        Field::PayoutRatio,
        "payout_ratio",
        "%",
        Source::Quote,
        Style::Percent,
        "Dividend yield times trailing P/E: the share of trailing earnings paid as dividends",
    ),
    number(
        Field::Peg,
        "peg",
        "x",
        Source::Quote,
        Style::Ratio,
        "Trailing P/E over forward_eps_growth (both above zero)",
    ),
    number(
        Field::PePb,
        "pe_pb",
        "x",
        Source::Quote,
        Style::Ratio,
        "P/E times P/B (Graham's ceiling is 22.5)",
    ),
    number(
        Field::TargetUpside,
        "target_upside",
        "%",
        Source::Fundamentals,
        Style::Percent,
        "Analysts' mean price target against the price (their view, not StockWise's)",
    ),
    number(
        Field::AnalystRating,
        "analyst_rating",
        "1-5, 1 = strong buy",
        Source::Fundamentals,
        Style::Ratio,
        "Analysts' mean recommendation on Yahoo's scale: 1 strong buy, 3 hold, 5 sell",
    ),
    number(
        Field::Analysts,
        "analysts",
        "analysts",
        Source::Fundamentals,
        Style::Whole,
        "Analysts behind the rating and the price target",
    ),
    flag(
        Field::GoldenCross,
        "golden_cross",
        Source::History,
        "The 50-day average crossed above the 200-day in the last 5 completed sessions and is still above",
    ),
    flag(
        Field::DeathCross,
        "death_cross",
        Source::History,
        "The 50-day average crossed below the 200-day in the last 5 completed sessions and is still below",
    ),
    flag(
        Field::Nr7,
        "nr7",
        Source::History,
        "The last completed session's high-low range is narrower than each of the 6 before it",
    ),
    flag(
        Field::InsideBar,
        "inside_bar",
        Source::History,
        "The last completed session's high and low lie within the session before's",
    ),
    number(
        Field::Dma200Change1m,
        "dma200_change_1m",
        "%",
        Source::History,
        Style::Percent,
        "200-day average of completed sessions against 21 sessions before (above 0 while it rises)",
    ),
    number(
        Field::MaxDrawdown1y,
        "max_drawdown_1y",
        "%",
        Source::History,
        Style::Percent,
        "Largest fall from a peak over 52 weeks of daily closes (25 = fell a quarter)",
    ),
    number(
        Field::RoceMin3y,
        "roce_min_3y",
        "%",
        Source::Annual,
        Style::Percent,
        "Lowest ROCE of the last 3 fiscal years (each as `roce`)",
    ),
    number(
        Field::RevenueCagr3y,
        "revenue_cagr_3y",
        "%",
        Source::Annual,
        Style::Percent,
        "Revenue growth a year over 3 fiscal years (CAGR, as `results --annual`)",
    ),
    number(
        Field::ProfitCagr3y,
        "profit_cagr_3y",
        "%",
        Source::Annual,
        Style::Percent,
        "Net-profit growth a year over 3 fiscal years (CAGR; both ends above zero)",
    ),
    number(
        Field::RevenueUpYears,
        "revenue_up_years",
        "years",
        Source::Annual,
        Style::Whole,
        "Fiscal years in a row, to the latest, with revenue above the year before (statements reach about 4 years)",
    ),
    number(
        Field::ProfitUpYears,
        "profit_up_years",
        "years",
        Source::Annual,
        Style::Whole,
        "Fiscal years in a row, to the latest, with net profit above the year before",
    ),
    number(
        Field::CfoToProfit3y,
        "cfo_to_profit_3y",
        "%",
        Source::Annual,
        Style::Percent,
        "Operating cash flow over net profit, each summed over the last 3 fiscal years",
    ),
    number(
        Field::Piotroski,
        "piotroski",
        "0-9",
        Source::Annual,
        Style::Whole,
        "Piotroski F-score of the last 2 fiscal years; only when all 9 signals have their data",
    ),
    number(
        Field::AltmanZ,
        "altman_z",
        "score",
        Source::Annual,
        Style::Ratio,
        "Altman Z (1968) of the latest fiscal year: above 2.99 safe, below 1.81 distress; none for banks and insurers",
    ),
    number(
        Field::EarningsYield,
        "earnings_yield",
        "%",
        Source::Annual,
        Style::Percent,
        "EBIT of the latest fiscal year over enterprise value (market cap plus debt less cash); none for banks and insurers",
    ),
];

const FIELD_COUNT: usize = FIELDS.len();

/// Other names a query may use for a field.
const ALIASES: &[(&str, Field)] = &[
    ("market_cap", Field::Mcap),
    ("de", Field::DebtToEquity),
    ("div_yield", Field::DividendYield),
    ("rvol", Field::RelVolume),
    ("f_score", Field::Piotroski),
];

/// Words with a meaning of their own; never a field or a saved screen's name.
const KEYWORDS: &[&str] = &["and", "or", "not", "true", "false"];

/// The five classic preset screens (`screen growth`), which keep their own
/// output; the query presets are [`QUERY_PRESETS`]. A saved screen can
/// shadow neither.
pub const PRESETS: &[&str] = crate::market::SCREENER_CATEGORIES;

impl Field {
    pub fn info(self) -> &'static FieldInfo {
        &FIELDS[self as usize]
    }

    pub fn name(self) -> &'static str {
        self.info().name
    }

    /// The field called `name` (any case), or an alias of one.
    pub fn lookup(name: &str) -> Option<Field> {
        FIELDS
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case(name))
            .map(|f| f.field)
            .or_else(|| {
                ALIASES
                    .iter()
                    .find(|(a, _)| a.eq_ignore_ascii_case(name))
                    .map(|(_, f)| *f)
            })
    }

    /// The unit as `screen --fields` shows it for `market`.
    pub fn unit_in(self, market: Market) -> &'static str {
        match self {
            Field::Mcap if market == Market::In => "₹ crore",
            Field::Mcap => "million, listing currency",
            _ => self.info().unit,
        }
    }

    /// A value as the table shows it.
    pub fn cell(self, value: Option<Value>) -> String {
        match value {
            None => "—".to_string(),
            Some(Value::Flag(b)) => if b { "yes" } else { "no" }.to_string(),
            Some(Value::Num(x)) => match self.info().style {
                Style::Percent => format!("{x:.1}%"),
                Style::Whole => format!("{x:.0}"),
                Style::Plain | Style::Ratio | Style::Flag => format!("{x:.2}"),
            },
        }
    }
}

/// Field names and aliases, for suggestions.
fn field_names() -> impl Iterator<Item = &'static str> {
    FIELDS
        .iter()
        .map(|f| f.name)
        .chain(ALIASES.iter().map(|(a, _)| *a))
}

/// One row of `screen --fields`.
#[derive(Debug, Serialize)]
pub struct FieldRow {
    pub name: &'static str,
    pub kind: &'static str,
    pub unit: &'static str,
    pub source: &'static str,
    pub description: &'static str,
    /// Other names, comma-separated (empty when none).
    pub aliases: String,
}

impl CsvRow for FieldRow {
    const COLUMNS: &'static [&'static str] =
        &["name", "kind", "unit", "source", "description", "aliases"];
}

/// Every field as `screen --fields` lists it for `market`.
pub fn field_rows(market: Market) -> Vec<FieldRow> {
    FIELDS
        .iter()
        .map(|f| FieldRow {
            name: f.name,
            kind: match f.kind {
                Kind::Number => "number",
                Kind::Flag => "flag",
            },
            unit: f.field.unit_in(market),
            source: f.source.as_str(),
            description: f.about,
            aliases: ALIASES
                .iter()
                .filter(|(_, a)| *a == f.field)
                .map(|(n, _)| *n)
                .collect::<Vec<_>>()
                .join(", "),
        })
        .collect()
}

// ───────────────────────────────────────────────────────────────
// Rows
// ───────────────────────────────────────────────────────────────

/// A field's value.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Value {
    Num(f64),
    Flag(bool),
}

impl Value {
    /// Order for `--sort`: numbers as they are, true above false.
    fn sort_key(self) -> f64 {
        match self {
            Value::Num(x) => x,
            Value::Flag(b) => f64::from(u8::from(b)),
        }
    }
}

/// The fields of one stock in their query units; `None` where the data is
/// missing or not fetched.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    values: [Option<Value>; FIELD_COUNT],
}

impl Default for Row {
    fn default() -> Row {
        Row {
            values: [None; FIELD_COUNT],
        }
    }
}

/// Days of slack at the start of a "1y" history: the first session of the
/// range can fall a few days after the date a year back.
const YEAR_SLACK_DAYS: i64 = 7;

/// RSI look-back, in sessions.
const RSI_PERIOD: usize = 14;

impl Row {
    /// The quote fields of `q` (and the fundamentals it already carries).
    /// `mcap_unit` is what one unit of `mcap` is worth: 1e7 (a crore) in
    /// India, 1e6 elsewhere.
    pub fn from_quote(q: &Quote, mcap_unit: f64) -> Row {
        let mut row = Row::default();
        row.fill_from_quote(q, mcap_unit);
        row
    }

    /// Set every quote and fundamentals field from `q`; history and annual
    /// fields are kept.
    pub fn fill_from_quote(&mut self, q: &Quote, mcap_unit: f64) {
        use Field::*;
        let price = q.regular_market_price.filter(|p| *p > 0.0);
        let pos = |v: Option<f64>| v.filter(|x| *x > 0.0);
        let pct = |v: Option<f64>| v.map(|x| x * 100.0);
        let from = |base: Option<f64>| match (price, pos(base)) {
            (Some(p), Some(b)) => Some((p / b - 1.0) * 100.0),
            _ => None,
        };
        let above = |avg: Option<f64>| match (price, pos(avg)) {
            (Some(p), Some(a)) => Some(Value::Flag(p > a)),
            _ => None,
        };
        self.set_num(Price, price);
        self.set_num(DayChange, q.regular_market_change_percent);
        self.set_num(Pe, q.trailing_pe);
        self.set_num(ForwardPe, q.forward_pe);
        self.set_num(Pb, q.price_to_book);
        self.set_num(Mcap, pos(q.market_cap).map(|m| m / mcap_unit));
        self.set_num(DividendYield, pct(q.dividend_yield_fraction()));
        self.set_num(Eps, q.eps_trailing_twelve_months);
        self.set_num(
            ForwardEpsGrowth,
            match (q.eps_forward, pos(q.eps_trailing_twelve_months)) {
                (Some(f), Some(t)) => Some((f / t - 1.0) * 100.0),
                _ => None,
            },
        );
        self.set_num(From52wHigh, from(q.fifty_two_week_high));
        self.set_num(From52wLow, from(q.fifty_two_week_low));
        self.values[Above50dma as usize] = above(q.fifty_day_average);
        self.values[Above200dma as usize] = above(q.two_hundred_day_average);
        self.set_num(Volume, q.regular_market_volume.map(|v| v as f64));
        self.set_num(AvgVolume, q.average_daily_volume_3_month.map(|v| v as f64));
        self.set_num(Roe, pct(q.return_on_equity));
        // Yahoo reports debt to equity in percent (150 = 1.5x).
        self.set_num(DebtToEquity, q.debt_to_equity.map(|d| d / 100.0));
        self.set_num(ProfitMargin, pct(q.profit_margins));
        self.set_num(RevenueGrowth, pct(q.revenue_growth));
        self.set_num(EarningsGrowth, pct(q.earnings_quarterly_growth));
        self.set_num(CurrentRatio, q.current_ratio);
        self.set_num(Beta, q.beta);
        let ratio = |a: Option<f64>, b: Option<f64>| match (a, pos(b)) {
            (Some(a), Some(b)) => Some(a / b),
            _ => None,
        };
        let change = |a: Option<f64>, b: Option<f64>| ratio(pos(a), b).map(|r| (r - 1.0) * 100.0);
        let pe = pos(q.trailing_pe);
        self.set_num(
            RelVolume,
            ratio(
                q.regular_market_volume.map(|v| v as f64),
                q.average_daily_volume_3_month.map(|v| v as f64),
            ),
        );
        self.set_num(
            Gap,
            change(q.regular_market_open, q.regular_market_previous_close),
        );
        self.set_num(
            Dma50ToDma200,
            change(q.fifty_day_average, q.two_hundred_day_average),
        );
        self.set_num(
            PayoutRatio,
            match (q.dividend_yield_fraction(), pe) {
                (Some(y), Some(pe)) if y >= 0.0 => Some(y * pe * 100.0),
                _ => None,
            },
        );
        let growth = match self.get(ForwardEpsGrowth) {
            Some(Value::Num(g)) => Some(g),
            _ => None,
        };
        self.set_num(Peg, ratio(pe, growth));
        self.set_num(PePb, pe.zip(pos(q.price_to_book)).map(|(a, b)| a * b));
        self.set_num(TargetUpside, change(q.target_mean_price, price));
        self.set_num(
            AnalystRating,
            q.recommendation_mean.filter(|r| (1.0..=5.0).contains(r)),
        );
        self.set_num(
            Analysts,
            q.number_of_analyst_opinions
                .filter(|n| *n > 0)
                .map(f64::from),
        );
    }

    /// RSI and the 52-week change from about a year of dated daily closes,
    /// oldest first.
    pub fn fill_from_closes(&mut self, dated: &[(NaiveDate, f64)]) {
        let closes: Vec<f64> = dated.iter().map(|(_, c)| *c).collect();
        self.set_num(Field::Rsi, crate::technical::rsi(&closes, RSI_PERIOD));
        self.set_num(Field::Change52w, change_over_year(dated));
    }

    /// Every history field from about a year of daily bars (oldest first),
    /// of which the first `completed` are sessions that are over. RSI, the
    /// 52-week change and the drawdown read every close, as the price does;
    /// the crosses, NR7, the inside bar and the 200-day slope read completed
    /// sessions only, so a session in progress never makes a pattern.
    pub fn fill_from_bars(&mut self, bars: &[DatedBar], completed: usize) {
        use frameworks as fw;
        let dated: Vec<(NaiveDate, f64)> = bars.iter().map(|b| (b.date, b.close)).collect();
        self.fill_from_closes(&dated);
        self.set_num(Field::MaxDrawdown1y, fw::max_drawdown_year(&dated));
        let done = &bars[..completed.min(bars.len())];
        let closes: Vec<f64> = done.iter().map(|b| b.close).collect();
        self.set_flag(Field::GoldenCross, fw::dma_cross(&closes, true));
        self.set_flag(Field::DeathCross, fw::dma_cross(&closes, false));
        self.set_flag(Field::Nr7, fw::nr7(done));
        self.set_flag(Field::InsideBar, fw::inside_bar(done));
        self.set_num(Field::Dma200Change1m, fw::dma200_change(&closes));
    }

    /// Every annual field from the fiscal years of `annual` (oldest first,
    /// as `results --annual` reads them): ROCE as before, then the
    /// multi-year fields and the frameworks of [`frameworks`].
    pub fn fill_from_annual(
        &mut self,
        annual: &[crate::results::ResultPeriod],
        cx: &frameworks::AnnualCtx<'_>,
    ) {
        use frameworks as fw;
        let today = cx.today;
        self.set_num(
            Field::Roce,
            crate::results::latest_annual_roce(annual, today),
        );
        self.set_num(Field::RoceMin3y, fw::roce_min(annual, 3, today));
        let (revenue, profit) = fw::cagr_3y(annual, today);
        self.set_num(Field::RevenueCagr3y, revenue);
        self.set_num(Field::ProfitCagr3y, profit);
        self.set_num(
            Field::RevenueUpYears,
            fw::up_years(annual, today, |p| p.revenue),
        );
        self.set_num(Field::ProfitUpYears, fw::up_years(annual, today, |p| p.pat));
        self.set_num(Field::CfoToProfit3y, fw::cfo_to_profit(annual, 3, today));
        self.set_num(
            Field::Piotroski,
            fw::piotroski(annual, today)
                .and_then(|p| p.score())
                .map(f64::from),
        );
        self.set_num(Field::AltmanZ, fw::altman_z(annual, cx));
        self.set_num(Field::EarningsYield, fw::earnings_yield(annual, cx));
    }

    pub fn get(&self, field: Field) -> Option<Value> {
        self.values[field as usize]
    }

    /// Set a number field; a value that is not finite is missing. Values are
    /// rounded to 4 decimals so float noise (`2.4000000000000004`) never
    /// decides a comparison.
    pub fn set_num(&mut self, field: Field, value: Option<f64>) {
        self.values[field as usize] = value
            .filter(|x| x.is_finite())
            .map(|x| Value::Num(crate::output::round(x, 4)));
    }

    /// Set a flag field.
    pub fn set_flag(&mut self, field: Field, value: Option<bool>) {
        self.values[field as usize] = value.map(Value::Flag);
    }
}

/// Percent change from the close a year before the last one to the last.
/// `None` when the history starts later than that (a recent listing): a
/// shorter change is not a 52-week change.
pub fn change_over_year(dated: &[(NaiveDate, f64)]) -> Option<f64> {
    let &(first_day, _) = dated.first()?;
    let &(last_day, last) = dated.last()?;
    let year_ago = last_day - chrono::Duration::days(365);
    if first_day > year_ago + chrono::Duration::days(YEAR_SLACK_DAYS) {
        return None;
    }
    let base = dated
        .iter()
        .take_while(|(d, _)| *d <= year_ago)
        .last()
        .unwrap_or(&dated[0])
        .1;
    (base > 0.0).then(|| (last / base - 1.0) * 100.0)
}

// ───────────────────────────────────────────────────────────────
// Errors
// ───────────────────────────────────────────────────────────────

/// A query that does not parse, with the column (1-based, in characters)
/// and width of the bad token.
#[derive(Clone, Debug, PartialEq)]
pub struct QueryError {
    pub message: String,
    pub hint: Option<String>,
    pub column: usize,
    pub width: usize,
    query: String,
}

impl fmt::Display for QueryError {
    /// `unknown field `roc` at column 1; did you mean `roce`?`, then the
    /// query with a caret line under the bad token.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at column {}", self.message, self.column)?;
        if let Some(h) = &self.hint {
            write!(f, "; {h}")?;
        }
        let line: String = self
            .query
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        write!(
            f,
            "\n  {}\n  {}{}",
            line,
            " ".repeat(self.column.saturating_sub(1)),
            "^".repeat(self.width.max(1))
        )
    }
}

impl std::error::Error for QueryError {}

/// The closest of `names` to `word` (case ignored), when it is close enough
/// to be a typo or `word` is part of it.
pub fn suggest<'a>(word: &str, names: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let w = word.to_ascii_lowercase();
    let n = w.chars().count();
    let limit = (n / 3).clamp(1, 3);
    // Fewest edits first; among equals, a name that starts with the word
    // (`roc` is `roce` before `roe`), then one that contains it.
    let mut best: Option<((usize, u8), &str)> = None;
    for name in names {
        let lower = name.to_ascii_lowercase();
        let part = n >= 3 && lower.contains(&w);
        // `debt` for `debt_to_equity`: a part of the name is one edit away.
        let d = if part { 1 } else { edit_distance(&w, &lower) };
        let rank = match (lower.starts_with(&w), part) {
            (true, _) => 0,
            (false, true) => 1,
            _ => 2,
        };
        if d <= limit && best.is_none_or(|(b, _)| (d, rank) < b) {
            best = Some(((d, rank), name));
        }
    }
    best.map(|(_, name)| name)
}

/// Optimal string alignment distance: insertions, deletions, substitutions
/// and swaps of neighbours each cost one.
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut d = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut v = (d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1)
                .min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                v = v.min(d[i - 2][j - 2] + 1);
            }
            d[i][j] = v;
        }
    }
    d[a.len()][b.len()]
}

// ───────────────────────────────────────────────────────────────
// Tokens
// ───────────────────────────────────────────────────────────────

/// A comparison operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
}

impl Op {
    #[cfg(test)]
    fn symbol(self) -> &'static str {
        match self {
            Op::Lt => "<",
            Op::Le => "<=",
            Op::Gt => ">",
            Op::Ge => ">=",
            Op::Eq => "=",
            Op::Ne => "!=",
        }
    }

    fn holds(self, a: f64, b: f64) -> bool {
        // Equal within float noise: both sides are rounded to 4 decimals.
        let equal = (a - b).abs() <= 1e-9 * a.abs().max(b.abs()).max(1.0);
        match self {
            Op::Lt => a < b && !equal,
            Op::Le => a < b || equal,
            Op::Gt => a > b && !equal,
            Op::Ge => a > b || equal,
            Op::Eq => equal,
            Op::Ne => !equal,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Word(String),
    Num(f64),
    Op(Op),
    Percent,
    Minus,
    LParen,
    RParen,
    End,
}

#[derive(Clone, Debug)]
struct Token {
    tok: Tok,
    /// Start, in characters from 0.
    col: usize,
    /// Length in characters.
    len: usize,
    text: String,
}

fn error_at(
    query: &str,
    col: usize,
    len: usize,
    message: impl Into<String>,
    hint: Option<String>,
) -> QueryError {
    QueryError {
        message: message.into(),
        hint,
        column: col + 1,
        width: len.max(1),
        query: query.to_string(),
    }
}

/// The hint for a word that is not a field: the closest field, else where
/// the list is.
fn field_hint(word: &str) -> String {
    match suggest(word, field_names()) {
        Some(s) => format!("did you mean `{s}`?"),
        None => "`stockwise screen --fields` lists the fields".to_string(),
    }
}

fn tokenize(query: &str) -> Result<Vec<Token>, QueryError> {
    let chars: Vec<char> = query.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        let next = chars.get(i + 1).copied();
        let run = |from: usize| {
            let mut j = from;
            while j < chars.len()
                && (chars[j].is_ascii_alphanumeric() || matches!(chars[j], '_' | '.'))
            {
                j += 1;
            }
            j
        };
        let (tok, len) = match c {
            '(' => (Tok::LParen, 1),
            ')' => (Tok::RParen, 1),
            '%' => (Tok::Percent, 1),
            '-' => (Tok::Minus, 1),
            '<' => match next {
                Some('=') => (Tok::Op(Op::Le), 2),
                Some('>') => (Tok::Op(Op::Ne), 2),
                _ => (Tok::Op(Op::Lt), 1),
            },
            '>' => match next {
                Some('=') => (Tok::Op(Op::Ge), 2),
                _ => (Tok::Op(Op::Gt), 1),
            },
            '=' => match next {
                Some('=') => (Tok::Op(Op::Eq), 2),
                _ => (Tok::Op(Op::Eq), 1),
            },
            '!' => match next {
                Some('=') => (Tok::Op(Op::Ne), 2),
                _ => {
                    return Err(error_at(
                        query,
                        i,
                        1,
                        "`!` is not an operator",
                        Some("write `not`".into()),
                    ));
                }
            },
            '&' | '|' => {
                let len = if next == Some(c) { 2 } else { 1 };
                let text: String = chars[i..i + len].iter().collect();
                let word = if c == '&' { "and" } else { "or" };
                return Err(error_at(
                    query,
                    i,
                    len,
                    format!("`{text}` is not an operator"),
                    Some(format!("write `{word}`")),
                ));
            }
            c if c.is_ascii_digit() || (c == '.' && next.is_some_and(|n| n.is_ascii_digit())) => {
                let end = run(i);
                let text: String = chars[i..end].iter().collect();
                let numeric = text.chars().all(|ch| ch.is_ascii_digit() || ch == '.');
                match text.parse::<f64>() {
                    Ok(v) if numeric && v.is_finite() => (Tok::Num(v), end - i),
                    _ if numeric => {
                        return Err(error_at(
                            query,
                            i,
                            end - i,
                            format!("`{text}` is not a number"),
                            None,
                        ));
                    }
                    _ => {
                        return Err(error_at(
                            query,
                            i,
                            end - i,
                            format!("`{text}` is not a number or a field"),
                            Some(format!(
                                "field names start with a letter; {}",
                                field_hint(&text)
                            )),
                        ));
                    }
                }
            }
            c if c.is_ascii_alphabetic() || c == '_' => {
                let mut j = i;
                while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                    j += 1;
                }
                (Tok::Word(chars[i..j].iter().collect()), j - i)
            }
            other => {
                return Err(error_at(
                    query,
                    i,
                    1,
                    format!("unexpected character `{other}`"),
                    None,
                ));
            }
        };
        out.push(Token {
            tok,
            col: i,
            len,
            text: chars[i..i + len].iter().collect(),
        });
        i += len;
    }
    out.push(Token {
        tok: Tok::End,
        col: chars.len(),
        len: 1,
        text: String::new(),
    });
    Ok(out)
}

/// A token as an error message names it.
fn describe(t: &Token) -> String {
    match t.tok {
        Tok::End => "the end of the query".to_string(),
        _ => format!("`{}`", t.text),
    }
}

fn is_keyword(word: &str) -> bool {
    KEYWORDS.iter().any(|k| k.eq_ignore_ascii_case(word))
}

// ───────────────────────────────────────────────────────────────
// Parser
// ───────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
enum Expr {
    Cmp(Field, Op, f64),
    /// A flag field that must be the given value.
    Flag(Field, bool),
    Not(Box<Expr>),
    And(Vec<Expr>),
    Or(Vec<Expr>),
}

/// Deepest nesting of parentheses and `not`: deeper queries are refused,
/// not parsed into a stack overflow.
const MAX_DEPTH: usize = 50;

struct Parser<'a> {
    query: &'a str,
    toks: Vec<Token>,
    pos: usize,
    depth: usize,
}

impl Parser<'_> {
    fn peek(&self) -> &Token {
        &self.toks[self.pos]
    }

    fn bump(&mut self) -> Token {
        let t = self.toks[self.pos].clone();
        if self.pos + 1 < self.toks.len() {
            self.pos += 1;
        }
        t
    }

    fn at_keyword(&self, kw: &str) -> bool {
        matches!(&self.peek().tok, Tok::Word(w) if w.eq_ignore_ascii_case(kw))
    }

    fn error(&self, t: &Token, message: impl Into<String>, hint: Option<String>) -> QueryError {
        error_at(self.query, t.col, t.len, message, hint)
    }

    fn enter(&mut self, t: &Token) -> Result<(), QueryError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(self.error(
                t,
                format!("the query nests deeper than {MAX_DEPTH} levels"),
                None,
            ));
        }
        Ok(())
    }

    fn query(&mut self) -> Result<Expr, QueryError> {
        let e = self.or()?;
        let t = self.peek().clone();
        match t.tok {
            Tok::End => Ok(e),
            Tok::RParen => Err(self.error(&t, "unexpected `)` with no `(` to close", None)),
            _ => Err(self.error(
                &t,
                format!(
                    "expected `and`, `or` or the end of the query, found {}",
                    describe(&t)
                ),
                None,
            )),
        }
    }

    fn or(&mut self) -> Result<Expr, QueryError> {
        let mut parts = vec![self.and()?];
        while self.at_keyword("or") {
            self.bump();
            parts.push(self.and()?);
        }
        Ok(if parts.len() == 1 {
            parts.remove(0)
        } else {
            Expr::Or(parts)
        })
    }

    fn and(&mut self) -> Result<Expr, QueryError> {
        let mut parts = vec![self.unary()?];
        while self.at_keyword("and") {
            self.bump();
            parts.push(self.unary()?);
        }
        Ok(if parts.len() == 1 {
            parts.remove(0)
        } else {
            Expr::And(parts)
        })
    }

    fn unary(&mut self) -> Result<Expr, QueryError> {
        if self.at_keyword("not") {
            let t = self.bump();
            self.enter(&t)?;
            let e = self.unary()?;
            self.depth -= 1;
            return Ok(Expr::Not(Box::new(e)));
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<Expr, QueryError> {
        let t = self.bump();
        let operand = |p: &Self, t: &Token, hint: Option<String>| {
            p.error(
                t,
                format!("expected a field, `not` or `(`, found {}", describe(t)),
                hint,
            )
        };
        match &t.tok {
            Tok::LParen => {
                self.enter(&t)?;
                let e = self.or()?;
                self.depth -= 1;
                let close = self.bump();
                if close.tok != Tok::RParen {
                    return Err(self.error(
                        &close,
                        format!(
                            "expected `)` to close the `(` at column {}, found {}",
                            t.col + 1,
                            describe(&close)
                        ),
                        None,
                    ));
                }
                Ok(e)
            }
            Tok::End if self.toks.len() == 1 => Err(self.error(
                &t,
                "the query is empty",
                Some("e.g. `roce > 20 and pe < 25`".into()),
            )),
            Tok::Word(w) if is_keyword(w) => Err(operand(self, &t, None)),
            Tok::Word(w) => match Field::lookup(w) {
                Some(field) => self.comparison(field),
                None => Err(self.error(&t, format!("unknown field `{w}`"), Some(field_hint(w)))),
            },
            Tok::Num(_) | Tok::Minus => Err(operand(
                self,
                &t,
                Some("the field comes first, e.g. `pe > 10`".into()),
            )),
            _ => Err(operand(self, &t, None)),
        }
    }

    /// What follows a field: an operator and a value, or nothing for a flag.
    fn comparison(&mut self, field: Field) -> Result<Expr, QueryError> {
        let info = field.info();
        let name = info.name;
        if info.kind == Kind::Flag {
            let op = self.peek().clone();
            return match op.tok {
                Tok::Op(o @ (Op::Eq | Op::Ne)) => {
                    self.bump();
                    let v = self.bump();
                    let value = match &v.tok {
                        Tok::Word(w) if w.eq_ignore_ascii_case("true") => true,
                        Tok::Word(w) if w.eq_ignore_ascii_case("false") => false,
                        _ => {
                            return Err(self.error(
                                &v,
                                format!(
                                    "expected true or false after `{}`, found {}",
                                    op.text,
                                    describe(&v)
                                ),
                                Some(format!("`{name}` is true or false")),
                            ));
                        }
                    };
                    Ok(Expr::Flag(field, (o == Op::Eq) == value))
                }
                Tok::Op(_) => Err(self.error(
                    &op,
                    format!(
                        "`{name}` is true or false and can't be compared with `{}`",
                        op.text
                    ),
                    Some(format!("write `{name}`, `not {name}` or `{name} = false`")),
                )),
                _ => Ok(Expr::Flag(field, true)),
            };
        }
        let op_tok = self.bump();
        let Tok::Op(op) = op_tok.tok else {
            return Err(self.error(
                &op_tok,
                format!(
                    "expected a comparison after `{name}`, found {}",
                    describe(&op_tok)
                ),
                Some(format!("e.g. `{name} > 10`; operators: < <= > >= = !=")),
            ));
        };
        let mut v = self.bump();
        let negative = v.tok == Tok::Minus;
        if negative {
            v = self.bump();
        }
        let Tok::Num(x) = v.tok else {
            let hint = match &v.tok {
                Tok::Word(w)
                    if w.eq_ignore_ascii_case("true") || w.eq_ignore_ascii_case("false") =>
                {
                    Some(format!("`{name}` is a number"))
                }
                _ => None,
            };
            return Err(self.error(
                &v,
                format!(
                    "expected a number after `{}`, found {}",
                    op_tok.text,
                    describe(&v)
                ),
                hint,
            ));
        };
        if self.peek().tok == Tok::Percent {
            let p = self.bump();
            if info.style != Style::Percent {
                return Err(self.error(
                    &p,
                    format!("`{name}` is not a percentage"),
                    Some(format!("its unit is {}; drop the `%`", info.unit)),
                ));
            }
        }
        Ok(Expr::Cmp(field, op, if negative { -x } else { x }))
    }
}

// ───────────────────────────────────────────────────────────────
// Queries
// ───────────────────────────────────────────────────────────────

/// Three-valued truth: a comparison on a missing field is unknown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Truth {
    Yes,
    No,
    Unknown,
}

/// What a query makes of one row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Every field the query uses is present and the query holds.
    Match,
    /// The fields the row has rule it out.
    NoMatch,
    /// A field the query uses is missing and the rest don't rule it out.
    Missing,
}

impl Expr {
    fn truth(&self, row: &Row) -> Truth {
        match self {
            Expr::Cmp(f, op, x) => match row.get(*f) {
                Some(Value::Num(v)) if op.holds(v, *x) => Truth::Yes,
                Some(Value::Num(_)) => Truth::No,
                _ => Truth::Unknown,
            },
            Expr::Flag(f, want) => match row.get(*f) {
                Some(Value::Flag(b)) if b == *want => Truth::Yes,
                Some(Value::Flag(_)) => Truth::No,
                _ => Truth::Unknown,
            },
            Expr::Not(e) => match e.truth(row) {
                Truth::Yes => Truth::No,
                Truth::No => Truth::Yes,
                Truth::Unknown => Truth::Unknown,
            },
            Expr::And(parts) => {
                let mut out = Truth::Yes;
                for p in parts {
                    match p.truth(row) {
                        Truth::No => return Truth::No,
                        Truth::Unknown => out = Truth::Unknown,
                        Truth::Yes => {}
                    }
                }
                out
            }
            Expr::Or(parts) => {
                let mut out = Truth::No;
                for p in parts {
                    match p.truth(row) {
                        Truth::Yes => return Truth::Yes,
                        Truth::Unknown => out = Truth::Unknown,
                        Truth::No => {}
                    }
                }
                out
            }
        }
    }

    fn collect_fields(&self, out: &mut Vec<Field>) {
        match self {
            Expr::Cmp(f, ..) | Expr::Flag(f, _) => {
                if !out.contains(f) {
                    out.push(*f);
                }
            }
            Expr::Not(e) => e.collect_fields(out),
            Expr::And(parts) | Expr::Or(parts) => {
                for p in parts {
                    p.collect_fields(out);
                }
            }
        }
    }

    /// Fully parenthesised prefix form, for tests: `(and (> roce 20) above_200dma)`.
    #[cfg(test)]
    fn sexpr(&self) -> String {
        let list = |op: &str, parts: &[Expr]| {
            let inner: Vec<String> = parts.iter().map(Expr::sexpr).collect();
            format!("({op} {})", inner.join(" "))
        };
        match self {
            Expr::Cmp(f, op, x) => format!("({} {} {})", op.symbol(), f.name(), x),
            Expr::Flag(f, true) => f.name().to_string(),
            Expr::Flag(f, false) => format!("(= {} false)", f.name()),
            Expr::Not(e) => format!("(not {})", e.sexpr()),
            Expr::And(parts) => list("and", parts),
            Expr::Or(parts) => list("or", parts),
        }
    }
}

/// A parsed query.
#[derive(Clone, Debug)]
pub struct Query {
    text: String,
    expr: Expr,
    fields: Vec<Field>,
}

impl Query {
    pub fn parse(text: &str) -> Result<Query, QueryError> {
        let toks = tokenize(text)?;
        let mut p = Parser {
            query: text,
            toks,
            pos: 0,
            depth: 0,
        };
        let expr = p.query()?;
        let mut fields = Vec::new();
        expr.collect_fields(&mut fields);
        Ok(Query {
            text: text.trim().to_string(),
            expr,
            fields,
        })
    }

    /// The query as typed (trimmed).
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The fields the query uses, in the order they first appear.
    pub fn fields(&self) -> &[Field] {
        &self.fields
    }

    /// Three-valued truth of the query for `row`.
    pub fn truth(&self, row: &Row) -> Truth {
        self.expr.truth(row)
    }

    pub fn judge(&self, row: &Row) -> Verdict {
        match self.truth(row) {
            Truth::No => Verdict::NoMatch,
            _ if self.fields.iter().any(|f| row.get(*f).is_none()) => Verdict::Missing,
            Truth::Yes => Verdict::Match,
            // Unknown needs a missing field, handled above.
            Truth::Unknown => Verdict::Missing,
        }
    }
}

// ───────────────────────────────────────────────────────────────
// Sorting and running
// ───────────────────────────────────────────────────────────────

/// `--sort field[:asc|desc]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sort {
    pub field: Field,
    pub descending: bool,
}

impl Sort {
    /// A query's order without `--sort`: largest market cap first, as the
    /// presets list.
    pub const BY_MCAP: Sort = Sort {
        field: Field::Mcap,
        descending: true,
    };

    /// `roce`, `roce:desc` or `pe:asc`; without a direction, largest first.
    pub fn parse(s: &str) -> Result<Sort, String> {
        let (name, dir) = match s.trim().split_once(':') {
            Some((n, d)) => (n.trim(), Some(d.trim())),
            None => (s.trim(), None),
        };
        if name.is_empty() {
            return Err("name a field to sort by, e.g. `roce:desc` or `pe:asc`".into());
        }
        let field = Field::lookup(name)
            .ok_or_else(|| format!("unknown field `{name}`; {}", field_hint(name)))?;
        let descending = match dir.map(str::to_ascii_lowercase).as_deref() {
            None | Some("desc") => true,
            Some("asc") => false,
            Some(d) => return Err(format!("`{d}` is not a direction; use asc or desc")),
        };
        Ok(Sort { field, descending })
    }
}

/// Order `idx` (rows of `rows`) by `sort`; rows without the field go last,
/// ties keep their order.
pub fn order(idx: &mut [usize], rows: &[Row], sort: Sort) {
    let key = |i: usize| rows[i].get(sort.field).map(Value::sort_key);
    idx.sort_by(|&a, &b| match (key(a), key(b)) {
        (Some(x), Some(y)) if sort.descending => y.total_cmp(&x),
        (Some(x), Some(y)) => x.total_cmp(&y),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    });
}

/// What a query made of a scan.
#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    /// Rows that match, sorted and cut to the limit.
    pub matches: Vec<usize>,
    /// Matches before the limit.
    pub total: usize,
    /// Rows left out because a field the query uses is missing.
    pub missing: usize,
    /// How often each field was the one missing, most often first.
    pub missing_by_field: Vec<(Field, usize)>,
}

/// Judge every row, then sort the matches and keep the first `limit`.
pub fn run(query: &Query, rows: &[Row], sort: Sort, limit: Option<usize>) -> Outcome {
    let mut matches = Vec::new();
    let mut missing = 0;
    let mut by_field: BTreeMap<Field, usize> = BTreeMap::new();
    for (i, row) in rows.iter().enumerate() {
        match query.judge(row) {
            Verdict::Match => matches.push(i),
            Verdict::NoMatch => {}
            Verdict::Missing => {
                missing += 1;
                for f in query.fields() {
                    if row.get(*f).is_none() {
                        *by_field.entry(*f).or_default() += 1;
                    }
                }
            }
        }
    }
    order(&mut matches, rows, sort);
    let total = matches.len();
    if let Some(n) = limit {
        matches.truncate(n);
    }
    let mut missing_by_field: Vec<(Field, usize)> = by_field.into_iter().collect();
    missing_by_field.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    Outcome {
        matches,
        total,
        missing,
        missing_by_field,
    }
}

// ───────────────────────────────────────────────────────────────
// Ranking frameworks
// ───────────────────────────────────────────────────────────────

/// A published ranking rule (`screen --rank`): each factor ranks the
/// matches, the ranks add up, and the lowest total ranks first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Framework {
    /// Greenblatt's Magic Formula: rank of earnings_yield plus rank of roce
    MagicFormula,
    /// Quality and value: ranks of roce, roe and earnings_yield (highest first) and pb (lowest first)
    QualityValue,
}

/// One ranking factor: a number field, and which end is best.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Factor {
    pub field: Field,
    pub higher_is_better: bool,
}

const fn best_high(field: Field) -> Factor {
    Factor {
        field,
        higher_is_better: true,
    }
}

impl Framework {
    pub fn name(self) -> &'static str {
        match self {
            Framework::MagicFormula => "magic-formula",
            Framework::QualityValue => "quality-value",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Framework::MagicFormula => "Magic Formula (Greenblatt)",
            Framework::QualityValue => "Quality and value composite",
        }
    }

    pub fn factors(self) -> &'static [Factor] {
        const MAGIC_FORMULA: &[Factor] = &[best_high(Field::EarningsYield), best_high(Field::Roce)];
        const QUALITY_VALUE: &[Factor] = &[
            best_high(Field::Roce),
            best_high(Field::Roe),
            best_high(Field::EarningsYield),
            Factor {
                field: Field::Pb,
                higher_is_better: false,
            },
        ];
        match self {
            Framework::MagicFormula => MAGIC_FORMULA,
            Framework::QualityValue => QUALITY_VALUE,
        }
    }

    /// The rule in words: `rank of earnings_yield (highest first) + rank of
    /// roce (highest first)`.
    pub fn rule(self) -> String {
        let parts: Vec<String> = self
            .factors()
            .iter()
            .map(|f| {
                format!(
                    "rank of {} ({} first)",
                    f.field.name(),
                    if f.higher_is_better {
                        "highest"
                    } else {
                        "lowest"
                    }
                )
            })
            .collect();
        parts.join(" + ")
    }
}

/// A match's place in a ranking: `position` 1 is the best, tied totals
/// share a position; `score` is the sum of the factor ranks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rank {
    pub position: usize,
    pub score: usize,
}

/// Rank the rows of `idx` by `fw`. Each factor ranks the rows that have
/// every factor (1 for the best value; equal values share the better rank),
/// the ranks add up and the lowest total comes first; equal totals keep the
/// order of `idx`. Returns the ranked rows, and the rows left out for
/// lacking a factor.
pub fn rank(rows: &[Row], idx: &[usize], fw: Framework) -> (Vec<(usize, Rank)>, Vec<usize>) {
    let factors = fw.factors();
    let mut have: Vec<(usize, Vec<f64>)> = Vec::new();
    let mut lack = Vec::new();
    for &i in idx {
        let values: Option<Vec<f64>> = factors
            .iter()
            .map(|f| match rows[i].get(f.field) {
                Some(Value::Num(x)) => Some(x),
                _ => None,
            })
            .collect();
        match values {
            Some(v) => have.push((i, v)),
            None => lack.push(i),
        }
    }
    let mut score = vec![0usize; have.len()];
    for (j, f) in factors.iter().enumerate() {
        let better = |a: f64, b: f64| {
            if f.higher_is_better { a > b } else { a < b }
        };
        let mut sorted: Vec<f64> = have.iter().map(|(_, v)| v[j]).collect();
        sorted.sort_by(|a, b| {
            if f.higher_is_better {
                b.total_cmp(a)
            } else {
                a.total_cmp(b)
            }
        });
        for (k, (_, v)) in have.iter().enumerate() {
            score[k] += 1 + sorted.partition_point(|w| better(*w, v[j]));
        }
    }
    let mut order: Vec<usize> = (0..have.len()).collect();
    order.sort_by_key(|&k| score[k]);
    let mut totals = score.clone();
    totals.sort_unstable();
    let ranked = order
        .into_iter()
        .map(|k| {
            let position = 1 + totals.partition_point(|t| *t < score[k]);
            (
                have[k].0,
                Rank {
                    position,
                    score: score[k],
                },
            )
        })
        .collect();
    (ranked, lack)
}

/// What a ranked query made of a scan: the matches in rank order, cut to
/// the limit, with their ranks. Matches without every factor are left out
/// and counted with the missing data.
#[derive(Clone, Debug, PartialEq)]
pub struct RankedOutcome {
    pub outcome: Outcome,
    /// The rank of each of `outcome.matches`.
    pub ranks: Vec<Rank>,
}

/// Judge every row, rank the matches by `fw` (ties in market-cap order) and
/// keep the first `limit`.
pub fn run_ranked(
    query: &Query,
    rows: &[Row],
    fw: Framework,
    limit: Option<usize>,
) -> RankedOutcome {
    let base = run(query, rows, Sort::BY_MCAP, None);
    let (mut ranked, lack) = rank(rows, &base.matches, fw);
    let mut by_field: BTreeMap<Field, usize> = base.missing_by_field.into_iter().collect();
    for &i in &lack {
        for f in fw.factors() {
            if rows[i].get(f.field).is_none() {
                *by_field.entry(f.field).or_default() += 1;
            }
        }
    }
    let total = ranked.len();
    if let Some(n) = limit {
        ranked.truncate(n);
    }
    let mut missing_by_field: Vec<(Field, usize)> = by_field.into_iter().collect();
    missing_by_field.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    RankedOutcome {
        outcome: Outcome {
            matches: ranked.iter().map(|(i, _)| *i).collect(),
            total,
            missing: base.missing + lack.len(),
            missing_by_field,
        },
        ranks: ranked.iter().map(|(_, r)| *r).collect(),
    }
}

// ───────────────────────────────────────────────────────────────
// Presets, saved screens and the command-line argument
// ───────────────────────────────────────────────────────────────

/// What every screen preset, framework and ranking is: a filter over
/// reported data, never a call to buy or sell.
pub const DISCLAIMER: &str = "A screen filters and ranks reported data; a match is not a \
     recommendation to buy or sell. StockWise is not a SEBI-registered investment adviser or \
     research analyst; losses are possible (DISCLAIMER.md).";

/// A built-in screen that is a query: its rule is the query, printed with
/// the results, over the same fields a typed query uses.
#[derive(Debug)]
pub struct Preset {
    pub name: &'static str,
    /// `technical`, `framework` or `investor`.
    pub group: &'static str,
    pub query: &'static str,
    /// The ranking the preset applies unless `--sort` or `--rank` is given.
    pub rank: Option<Framework>,
    /// What the rule means and what it leaves out for lack of data.
    pub about: &'static str,
}

const fn preset(
    name: &'static str,
    group: &'static str,
    query: &'static str,
    about: &'static str,
) -> Preset {
    Preset {
        name,
        group,
        query,
        rank: None,
        about,
    }
}

/// The query presets, after the five classic ones of [`PRESETS`].
pub const QUERY_PRESETS: &[Preset] = &[
    preset(
        "volume-shocker",
        "technical",
        "rel_volume >= 2.5 and (day_change >= 2 or day_change <= -2)",
        "Volume of 2.5x the 3-month average with a move of 2% either way; while the market \
         is open the volume so far counts",
    ),
    preset(
        "52w-breakout",
        "technical",
        "from_52w_high >= -2 and rel_volume >= 1.5",
        "Within 2% of the 52-week high on 1.5x the average volume",
    ),
    preset(
        "near-52w-low",
        "technical",
        "from_52w_low <= 5",
        "Within 5% of the 52-week low",
    ),
    preset(
        "golden-cross",
        "technical",
        "golden_cross",
        "The 50-day average crossed above the 200-day in the last 5 completed sessions",
    ),
    preset(
        "death-cross",
        "technical",
        "death_cross",
        "The 50-day average crossed below the 200-day in the last 5 completed sessions",
    ),
    preset(
        "stage2-trend",
        "technical",
        "above_50dma and dma50_to_dma200 > 0 and dma200_change_1m > 0 and from_52w_low >= 30 \
         and from_52w_high >= -25",
        "A stage-2 trend template after Minervini: price over the 50-day average, the 50-day \
         over a rising 200-day, 30% above the 52-week low and within 25% of the high (no \
         150-day average or relative-strength rank)",
    ),
    preset(
        "rsi-oversold",
        "technical",
        "rsi < 30",
        "RSI (14) of daily closes under 30",
    ),
    preset(
        "rsi-overbought",
        "technical",
        "rsi > 70",
        "RSI (14) of daily closes over 70",
    ),
    preset(
        "nr7-inside-bar",
        "technical",
        "nr7 and inside_bar",
        "Volatility contraction: the narrowest range of 7 completed sessions, inside the \
         session before",
    ),
    preset(
        "gap-up",
        "technical",
        "gap >= 2",
        "Opened 2% or more above the previous close",
    ),
    preset(
        "gap-down",
        "technical",
        "gap <= -2",
        "Opened 2% or more below the previous close",
    ),
    Preset {
        rank: Some(Framework::MagicFormula),
        ..preset(
            "magic-formula",
            "framework",
            "pe > 0 and earnings_yield > 0 and roce > 0",
            "Greenblatt's Magic Formula: profitable stocks ranked by earnings yield (EBIT over \
             enterprise value) plus return on capital (ROCE); banks and insurers have no \
             earnings yield",
        )
    },
    Preset {
        rank: Some(Framework::QualityValue),
        ..preset(
            "quality-value",
            "framework",
            "pb > 0 and roe > 0 and roce > 0 and earnings_yield > 0",
            "Quality (ROCE, ROE) and value (earnings yield, low P/B) ranked together",
        )
    },
    preset(
        "piotroski-strong",
        "framework",
        "piotroski >= 8 and altman_z > 2.99",
        "Piotroski F-score of 8 or 9 (of 9) and an Altman Z in the safe zone",
    ),
    preset(
        "quality-moat",
        "framework",
        "roe >= 15 and roce_min_3y >= 15 and debt_to_equity < 0.5",
        "Buffett-inspired quality: ROE of 15%+, ROCE of 15%+ in each of the last 3 fiscal \
         years, debt under half of equity (no free-cash-flow or margin-stability test)",
    ),
    preset(
        "garp",
        "framework",
        "peg > 0 and peg <= 1.2 and forward_eps_growth >= 15 and forward_eps_growth <= 40 \
         and debt_to_equity < 0.8",
        "Lynch-inspired growth at a reasonable price: PEG of 1.2 or less on 15-40% expected \
         EPS growth, debt under 0.8x equity",
    ),
    preset(
        "graham-value",
        "framework",
        "pe > 0 and pe_pb < 22.5 and current_ratio >= 1.5",
        "Graham's defensive test: P/E times P/B under 22.5 and a current ratio of 1.5+ (no \
         10-year earnings record: the statements reach about 4 years)",
    ),
    preset(
        "coffee-can",
        "framework",
        "revenue_cagr_3y >= 10 and roce_min_3y >= 15",
        "Revenue growth of 10%+ a year with ROCE of 15%+ in each year, over the 3 fiscal \
         years the statements reach (the original asks for 10)",
    ),
    preset(
        "compounders",
        "investor",
        "roce > 20 and revenue_cagr_3y > 20 and profit_cagr_3y > 20 and debt_to_equity < 0.5 \
         and cfo_to_profit_3y > 80",
        "Historical compounder traits, not a forecast: ROCE over 20%, revenue and profit up \
         20%+ a year for 3 years, debt under half of equity, cash flow behind the profit",
    ),
    preset(
        "analyst-consensus",
        "investor",
        "analysts >= 8 and analyst_rating <= 1.8",
        "Broad coverage (8+ analysts) with a mean rating of 1.8 or better on Yahoo's 1-5 \
         scale: the analysts' view, not StockWise's",
    ),
    preset(
        "sip-consistent",
        "investor",
        "beta < 1 and max_drawdown_1y < 25 and roce_min_3y >= 10 and cfo_to_profit_3y >= 80",
        "Steadiness facts for long-horizon buyers: beta under 1, a fall under 25% from any \
         peak in a year, ROCE of 10%+ each of 3 years, cash flow behind the profit (no \
         multi-year rolling returns: one year of prices is read)",
    ),
    preset(
        "dividend-leaders",
        "investor",
        "dividend_yield > 2 and payout_ratio >= 15 and payout_ratio <= 70",
        "A yield over 2% paid from 15-70% of trailing earnings (no dividend history or \
         cash-cover test: not in the data)",
    ),
];

/// Every preset's name: the classic five, then the query presets.
pub fn preset_names() -> impl Iterator<Item = &'static str> {
    PRESETS
        .iter()
        .copied()
        .chain(QUERY_PRESETS.iter().map(|p| p.name))
}

/// What `stockwise screen ARG` runs.
#[derive(Clone, Debug)]
pub enum Spec {
    /// A classic preset, by its lower-case name.
    Preset(&'static str),
    /// A query preset of [`QUERY_PRESETS`].
    Builtin {
        preset: &'static Preset,
        query: Query,
    },
    /// A screen saved in config.toml `[screens]`.
    Saved { name: String, query: Query },
    /// A query typed on the command line.
    Query(Query),
}

/// Whether `s` is one word that could name a preset or a saved screen.
fn is_name(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// A preset name (any case) first, then a saved screen of `saved`, then a
/// query.
pub fn resolve(arg: &str, saved: &BTreeMap<String, String>) -> Result<Spec, String> {
    let word = arg.trim();
    if let Some(p) = PRESETS.iter().find(|p| p.eq_ignore_ascii_case(word)) {
        return Ok(Spec::Preset(p));
    }
    if let Some(p) = QUERY_PRESETS
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(word))
    {
        return Query::parse(p.query)
            .map(|query| Spec::Builtin { preset: p, query })
            .map_err(|e| format!("preset `{}`: {e}", p.name));
    }
    if let Some((name, text)) = saved.iter().find(|(n, _)| n.eq_ignore_ascii_case(word)) {
        return Query::parse(text)
            .map(|query| Spec::Saved {
                name: name.clone(),
                query,
            })
            .map_err(|e| format!("saved screen `{name}` in config.toml: {e}"));
    }
    match Query::parse(arg) {
        Ok(q) => Ok(Spec::Query(q)),
        // One unknown word: as likely a mistyped preset or saved screen.
        Err(_) if is_name(word) && Field::lookup(word).is_none() && !is_keyword(word) => {
            let mut names: Vec<&str> = preset_names().collect();
            names.extend(saved.keys().map(String::as_str));
            for n in field_names() {
                names.push(n);
            }
            let hint = suggest(word, names)
                .map(|s| format!(" (did you mean `{s}`?)"))
                .unwrap_or_default();
            let saved_list = if saved.is_empty() {
                String::new()
            } else {
                format!(
                    "; saved: {}",
                    saved.keys().cloned().collect::<Vec<_>>().join(", ")
                )
            };
            Err(format!(
                "`{word}` is not a preset, a saved screen or a query{hint}. Presets: {}{saved_list}; \
                 a query compares fields, e.g. \"roce > 20 and pe < 25\" (`stockwise screen --fields`)",
                preset_names().collect::<Vec<_>>().join(", ")
            ))
        }
        Err(e) => Err(e.to_string()),
    }
}

/// clap's parser for the `screen` argument: presets, the saved screens of
/// the loaded config.toml, or a query.
pub fn parse_arg(arg: &str) -> Result<Spec, String> {
    resolve(arg, &crate::config::get().screens).map_err(|e| {
        let invalid = crate::config::state()
            .is_some_and(|s| matches!(s.status, crate::config::Status::Invalid(_)));
        if invalid {
            format!("{e}\n(config.toml is invalid, so its saved screens are not loaded: `stockwise config show` says why)")
        } else {
            e
        }
    })
}

/// Check a `[screens]` entry of config.toml: a name that can't be mistaken
/// for a preset, a field or a query, and a query that parses.
pub fn check_saved(name: &str, query: &str) -> Result<(), String> {
    if !is_name(name) {
        return Err("a screen's name uses letters, digits, `_` and `-` only".into());
    }
    if preset_names().any(|p| p.eq_ignore_ascii_case(name)) {
        return Err(format!(
            "`{name}` is a preset's name (`stockwise screen --fields` lists them); pick another"
        ));
    }
    if Field::lookup(name).is_some() || is_keyword(name) {
        return Err(format!(
            "`{name}` is a field or a keyword of queries; pick another name"
        ));
    }
    Query::parse(query).map(|_| ()).map_err(|e| e.to_string())
}

// ───────────────────────────────────────────────────────────────
// Output rows
// ───────────────────────────────────────────────────────────────

/// One match of a query in `screen --json/--csv`: the stock, its market cap
/// as the presets report it, then every field in its `--fields` unit (null
/// when the stock lacks it or the screen did not need it).
#[derive(Debug)]
pub struct Match {
    pub symbol: String,
    pub name: Option<String>,
    pub currency: Option<String>,
    pub cap_tier: &'static str,
    pub market_cap: Option<f64>,
    pub row: Row,
}

impl Match {
    pub fn new(q: &Quote, row: &Row) -> Match {
        Match {
            symbol: q.symbol.clone().unwrap_or_default(),
            name: q.short_name.clone().or_else(|| q.long_name.clone()),
            currency: q.currency.clone(),
            cap_tier: crate::market::cap_tier_of(q).as_str(),
            market_cap: q.market_cap,
            row: row.clone(),
        }
    }

    /// The identity, then every field, onto a map being serialized.
    fn entries<M: SerializeMap>(&self, m: &mut M) -> Result<(), M::Error> {
        m.serialize_entry("symbol", &self.symbol)?;
        m.serialize_entry("name", &self.name)?;
        m.serialize_entry("currency", &self.currency)?;
        m.serialize_entry("cap_tier", self.cap_tier)?;
        m.serialize_entry("market_cap", &self.market_cap)?;
        for f in FIELDS {
            match self.row.get(f.field) {
                Some(Value::Num(x)) => m.serialize_entry(f.name, &x)?,
                Some(Value::Flag(b)) => m.serialize_entry(f.name, &b)?,
                None => m.serialize_entry(f.name, &Option::<f64>::None)?,
            }
        }
        Ok(())
    }
}

impl Serialize for Match {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut m = s.serialize_map(Some(5 + FIELD_COUNT))?;
        self.entries(&mut m)?;
        m.end()
    }
}

impl CsvRow for Match {
    const COLUMNS: &'static [&'static str] = &[
        "symbol",
        "name",
        "currency",
        "cap_tier",
        "market_cap",
        "price",
        "day_change",
        "pe",
        "forward_pe",
        "pb",
        "mcap",
        "dividend_yield",
        "eps",
        "forward_eps_growth",
        "from_52w_high",
        "from_52w_low",
        "above_50dma",
        "above_200dma",
        "volume",
        "avg_volume",
        "roe",
        "debt_to_equity",
        "profit_margin",
        "revenue_growth",
        "earnings_growth",
        "current_ratio",
        "beta",
        "rsi",
        "change_52w",
        "roce",
        "rel_volume",
        "gap",
        "dma50_to_dma200",
        "payout_ratio",
        "peg",
        "pe_pb",
        "target_upside",
        "analyst_rating",
        "analysts",
        "golden_cross",
        "death_cross",
        "nr7",
        "inside_bar",
        "dma200_change_1m",
        "max_drawdown_1y",
        "roce_min_3y",
        "revenue_cagr_3y",
        "profit_cagr_3y",
        "revenue_up_years",
        "profit_up_years",
        "cfo_to_profit_3y",
        "piotroski",
        "altman_z",
        "earnings_yield",
    ];
}

/// A match of a ranked screen (`--rank`): its place and rank total, then
/// the [`Match`] columns.
#[derive(Debug)]
pub struct RankedMatch {
    pub rank: Rank,
    pub framework: Framework,
    pub row: Match,
}

impl Serialize for RankedMatch {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut m = s.serialize_map(Some(8 + FIELD_COUNT))?;
        m.serialize_entry("rank", &self.rank.position)?;
        m.serialize_entry("rank_score", &self.rank.score)?;
        m.serialize_entry("framework", self.framework.name())?;
        self.row.entries(&mut m)?;
        m.end()
    }
}

impl CsvRow for RankedMatch {
    const COLUMNS: &'static [&'static str] = &[
        "rank",
        "rank_score",
        "framework",
        "symbol",
        "name",
        "currency",
        "cap_tier",
        "market_cap",
        "price",
        "day_change",
        "pe",
        "forward_pe",
        "pb",
        "mcap",
        "dividend_yield",
        "eps",
        "forward_eps_growth",
        "from_52w_high",
        "from_52w_low",
        "above_50dma",
        "above_200dma",
        "volume",
        "avg_volume",
        "roe",
        "debt_to_equity",
        "profit_margin",
        "revenue_growth",
        "earnings_growth",
        "current_ratio",
        "beta",
        "rsi",
        "change_52w",
        "roce",
        "rel_volume",
        "gap",
        "dma50_to_dma200",
        "payout_ratio",
        "peg",
        "pe_pb",
        "target_upside",
        "analyst_rating",
        "analysts",
        "golden_cross",
        "death_cross",
        "nr7",
        "inside_bar",
        "dma200_change_1m",
        "max_drawdown_1y",
        "roce_min_3y",
        "revenue_cagr_3y",
        "profit_cagr_3y",
        "revenue_up_years",
        "profit_up_years",
        "cfo_to_profit_3y",
        "piotroski",
        "altman_z",
        "earnings_yield",
    ];
}

#[cfg(test)]
mod tests;
