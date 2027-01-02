//! Plain sentences about someone's holdings, each with its number.
//!
//! Facts in, sentences out: no files, no network and no clock, so that every screen says the same.
//! "Why" is which holding moved the total. Nothing here guesses at causes or gives advice.

use rust_decimal::{Decimal, RoundingStrategy};
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use stockwise_types::{Currency, fmt_age};

const NS_PER_SEC: i64 = 1_000_000_000;
/// Far above any holding, and far below where sums of converted amounts could overflow.
const LARGEST: Decimal = dec!(1_000_000_000_000_000);

/// The day a price was made, by the date at its own exchange.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum Day {
    Today,
    /// As it reads in a sentence, such as `on Friday`.
    Earlier(String),
}

/// Why a holding cannot be counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Unpriced {
    NotFound,
    NoPrice,
    /// The price source has not answered for this long.
    Silent {
        secs: i64,
    },
    UnknownCurrency,
}

impl Unpriced {
    fn text(self) -> String {
        match self {
            Self::NotFound => "not found".into(),
            Self::NoPrice => "no price yet".into(),
            Self::Silent { secs } => format!("no answer for {}", age(secs)),
            Self::UnknownCurrency => "currency not known".into(),
        }
    }
}

/// How the market index of a holding moved, in percent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IndexMove {
    pub name: String,
    pub pct: Decimal,
    pub day: Day,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PriceFact {
    pub last: Decimal,
    /// Previous close, or the price 24 hours ago when `over_24h`.
    pub prev: Option<Decimal>,
    /// Since the market made the price.
    pub age_secs: i64,
    pub day: Day,
    pub over_24h: bool,
}

/// One holding, in its own currency.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HoldingFact {
    pub symbol: String,
    pub currency: Option<Currency>,
    pub qty: Decimal,
    /// Average price paid; `None` when bought and sold lots are mixed, which has no such price.
    pub cost: Option<Decimal>,
    /// Counted in units, and not a share of anything.
    pub coin: bool,
    pub price: Result<PriceFact, Unpriced>,
    pub index: Option<IndexMove>,
}

/// A current exchange rate: one `from` is worth `rate` in the base currency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Rate {
    pub from: Currency,
    pub rate: Decimal,
    pub age_secs: i64,
}

/// What changed, and which holdings did it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Changes {
    pub headline: String,
    pub detail: String,
    /// One group in the base currency, or one for each currency when a rate is missing.
    pub groups: Vec<Group>,
    /// What [`Bar::pct_of_total`] is of. Empty when no holding has one.
    pub percents: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Group {
    pub title: String,
    pub currency: Currency,
    pub bars: Vec<Bar>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Bar {
    pub symbol: String,
    /// Signed and exact, in the group's currency; `None` when it is not in the total.
    pub amount: Option<Decimal>,
    /// How much of all holdings it is, see [`parts_of_whole`].
    #[serde(serialize_with = "two_places")]
    pub pct_of_total: Option<Decimal>,
    pub why: String,
}

fn two_places<S: serde::Serializer>(pct: &Option<Decimal>, to: S) -> Result<S::Ok, S::Error> {
    pct.map(|pct| round(pct, 2)).serialize(to)
}

/// How much of the whole each of `values` is, in percent. They are in one currency.
///
/// One that is not known has no part, and the others are parts of the rest. Nor has a short position, because
/// what is owed is no part of what is owned: the whole is what the others are worth.
#[must_use]
pub fn parts_of_whole(values: &[Option<Decimal>]) -> Vec<Option<Decimal>> {
    let owned = |value: &Option<Decimal>| value.filter(|v| *v > Decimal::ZERO);
    let whole = values
        .iter()
        .filter_map(owned)
        .try_fold(Decimal::ZERO, |sum, value| sum.checked_add(value));
    values
        .iter()
        .map(|value| percent(owned(value)?, whole?))
        .collect()
}

/// A holding with a price, in its own currency.
struct Counted<'a> {
    fact: &'a HoldingFact,
    price: &'a PriceFact,
    currency: Currency,
    value: Decimal,
    change: Option<Decimal>,
    pct_of_total: Option<Decimal>,
}

/// What changed in `holdings`. Currencies are added only when `rates` has every rate needed.
/// `as_of` is said when the prices are not current, such as `18:42`.
#[must_use]
pub fn changes(
    holdings: &[HoldingFact],
    base: Currency,
    rates: &[Rate],
    as_of: Option<&str>,
) -> Changes {
    let mut counted = Vec::new();
    let mut left_out = Vec::new();
    for fact in holdings {
        match count(fact) {
            Ok(c) => counted.push(c),
            Err(why) => left_out.push((fact, why)),
        }
    }
    let mut currencies: Vec<Currency> = counted.iter().map(|c| c.currency).collect();
    currencies.sort_unstable();
    currencies.dedup();
    let rate = |from: Currency| {
        if from == base {
            return Some(Decimal::ONE);
        }
        rates.iter().find(|r| r.from == from).map(|r| r.rate)
    };
    let together = currencies.iter().all(|c| rate(*c).is_some());
    let in_base = |c: &Counted<'_>| c.value.checked_mul(rate(c.currency)?);
    let values: Vec<Option<Decimal>> = counted.iter().map(in_base).collect();
    for (c, pct) in counted.iter_mut().zip(parts_of_whole(&values)) {
        c.pct_of_total = pct;
    }
    let percents = percents(&counted, &left_out);

    let mut groups = Vec::new();
    if together {
        groups.push(group(&counted, base, rate));
    } else {
        // The base currency last: what is foreign is what the missing rate is about.
        currencies.sort_by_key(|c| *c == base);
        for currency in currencies {
            let own = counted.iter().filter(|c| c.currency == currency);
            groups.push(group(own, currency, |_| Some(Decimal::ONE)));
        }
    }
    let days: Vec<String> = groups.iter().map(|g| g.day.clone()).collect();
    let same_day = days.windows(2).all(|d| d[0] == d[1]);

    let headline = if counted.is_empty() {
        "No prices yet.".into()
    } else if together {
        groups[0].headline()
    } else {
        let sentences = groups.iter().enumerate().map(|(i, g)| {
            let day = if i == 0 || !same_day {
                g.day.as_str()
            } else {
                ""
            };
            g.sentence(day)
        });
        sentences.collect::<Vec<_>>().join(" ")
    };
    let headline = match as_of {
        Some(time) if !counted.is_empty() => format!("{headline} As of {time}."),
        _ => headline,
    };
    let detail = detail(&groups, together, base, rates, &counted, &left_out);

    let shown_day = |g: &Sum| {
        if together {
            format!("What moved the total {}", g.day)
        } else {
            format!("{}, in {}", g.name(), g.currency.code())
        }
    };
    let mut groups: Vec<Group> = groups
        .iter()
        .map(|g| Group {
            title: shown_day(g),
            currency: g.currency,
            bars: g.bars.clone(),
        })
        .collect();
    let missing = left_out.iter().map(|(fact, why)| Bar {
        symbol: fact.symbol.clone(),
        amount: None,
        pct_of_total: None,
        why: format!("{} left out of every total: {why}.", are(fact)),
    });
    match groups.last_mut() {
        Some(last) => last.bars.extend(missing),
        None => groups.push(Group {
            title: "Your holdings".into(),
            currency: base,
            bars: missing.collect(),
        }),
    }
    Changes {
        headline,
        detail,
        groups,
        percents,
    }
}

/// What the percents are of, and which holdings have none.
fn percents(counted: &[Counted<'_>], left_out: &[(&HoldingFact, String)]) -> String {
    if counted.iter().all(|c| c.pct_of_total.is_none()) {
        return String::new();
    }
    let none = || counted.iter().filter(|c| c.pct_of_total.is_none());
    let short = |c: &&Counted<'_>| c.value <= Decimal::ZERO;
    let mut without: Vec<&str> = left_out.iter().map(|(f, _)| f.symbol.as_str()).collect();
    without.extend(none().filter(|c| !short(c)).map(|c| c.fact.symbol.as_str()));
    let mut out = String::from("The percents are parts of all your holdings");
    if !without.is_empty() {
        out += &format!(" without {}", without.join(" and "));
    }
    if none().any(|c| short(&c)) {
        out += ". A short position is no part of them";
    }
    out + "."
}

fn count(fact: &HoldingFact) -> Result<Counted<'_>, String> {
    let price = fact.price.as_ref().map_err(|why| why.text())?;
    let currency = fact
        .currency
        .ok_or_else(|| Unpriced::UnknownCurrency.text())?;
    let worth = |price: Decimal| {
        let value = price.checked_mul(fact.qty);
        value
            .filter(|v| v.abs() <= LARGEST)
            .ok_or_else(|| "number too large".to_string())
    };
    let value = worth(price.last)?;
    let change = match price.prev {
        Some(prev) => Some(value - worth(prev)?),
        None => None,
    };
    Ok(Counted {
        fact,
        price,
        currency,
        value,
        change,
        pct_of_total: None,
    })
}

/// Holdings added up in one currency.
struct Sum {
    currency: Currency,
    day: String,
    value: Decimal,
    /// `None` when no holding has a previous close.
    change: Option<Decimal>,
    /// Value at the previous close of the holdings in `change`.
    before: Decimal,
    coins: bool,
    bars: Vec<Bar>,
}

fn group<'a>(
    counted: impl IntoIterator<Item = &'a Counted<'a>>,
    currency: Currency,
    rate: impl Fn(Currency) -> Option<Decimal>,
) -> Sum {
    let mut sum = Sum {
        currency,
        day: String::new(),
        value: Decimal::ZERO,
        change: None,
        before: Decimal::ZERO,
        coins: false,
        bars: Vec::new(),
    };
    let mut days: Vec<&Day> = Vec::new();
    for c in counted {
        let rate = rate(c.currency).unwrap_or(Decimal::ONE);
        let value = c.value * rate;
        sum.value += value;
        sum.coins |= c.fact.coin;
        let amount = c.change.map(|change| change * rate);
        if let Some(amount) = amount {
            sum.change = Some(sum.change.unwrap_or_default() + amount);
            sum.before += value - amount;
            days.push(&c.price.day);
        }
        sum.bars.push(Bar {
            symbol: c.fact.symbol.clone(),
            amount,
            pct_of_total: c.pct_of_total,
            why: why(c, amount.filter(|_| c.currency != currency), currency, rate),
        });
    }
    sum.day = match days.first() {
        Some(first) if days.iter().any(|d| d != first) => "in the latest sessions".into(),
        Some(Day::Earlier(day)) => day.clone(),
        _ => "today".into(),
    };
    sum.bars.sort_by_key(|b| {
        (
            b.amount.is_none(),
            Reverse(b.amount.unwrap_or_default().abs()),
        )
    });
    sum
}

impl Sum {
    /// The start of a sentence about these holdings, when there are others beside them.
    fn name(&self) -> String {
        match self.currency.code() {
            "USD" if !self.coins => "US shares".into(),
            "INR" if !self.coins => "Indian shares".into(),
            code => format!("Holdings in {code}"),
        }
    }

    fn headline(&self) -> String {
        let Some(change) = self.change else {
            return "The change is not known.".into();
        };
        let total = shown(change, self.currency);
        if total.is_zero() {
            return format!("No change {}.", self.day);
        }
        let mut same_way = self.bars.iter().filter_map(|b| Some((b, b.amount?)));
        let lead = same_way.find(|(_, a)| a.is_sign_negative() == total.is_sign_negative());
        let word = if total.is_sign_negative() {
            "Down"
        } else {
            "Up"
        };
        let start = format!("{word} {} {}", money(total, self.currency), self.day);
        let Some((bar, amount)) = lead else {
            return start + ".";
        };
        // From the rounded figures, so that the sentence adds up as it is read.
        let amount = shown(amount, self.currency);
        let rest = total - amount;
        if rest.is_zero() {
            return format!("{start}, all from {}.", bar.symbol);
        }
        let did = |a: Decimal| {
            let verb = if a.is_sign_negative() {
                "took off"
            } else {
                "added"
            };
            format!("{verb} {}", money(a, self.currency))
        };
        format!(
            "{start}. {} {}; everything else {}.",
            bar.symbol,
            did(amount),
            did(rest)
        )
    }

    /// `US shares are down $58.55 today.`, when currencies cannot be added.
    fn sentence(&self, day: &str) -> String {
        let Some(change) = self.change else {
            return format!("{}: the change is not known.", self.name());
        };
        let total = shown(change, self.currency);
        let now = self.day == "today";
        let verb = match (total.is_zero(), total.is_sign_negative(), now) {
            (true, _, true) => "have not changed".to_string(),
            (true, _, false) => "did not change".to_string(),
            (_, down, _) => {
                let word = match (down, now) {
                    (true, true) => "are down",
                    (false, true) => "are up",
                    (true, false) => "fell",
                    (false, false) => "rose",
                };
                format!("{word} {}", money(total, self.currency))
            }
        };
        let day = if day.is_empty() {
            String::new()
        } else {
            format!(" {day}")
        };
        format!("{} {verb}{day}.", self.name())
    }
}

fn detail(
    groups: &[Sum],
    together: bool,
    base: Currency,
    rates: &[Rate],
    counted: &[Counted<'_>],
    left_out: &[(&HoldingFact, String)],
) -> String {
    let mut out = Vec::new();
    let names: Vec<&str> = left_out.iter().map(|(f, _)| f.symbol.as_str()).collect();
    let without = if names.is_empty() {
        String::new()
    } else {
        format!(" without {}", names.join(" and "))
    };
    if counted.is_empty() {
        return without
            .strip_prefix(" without ")
            .map_or_else(String::new, |names| format!("Left out: {names}."));
    }
    if together {
        let sum = &groups[0];
        let pct = sum.change.and_then(|change| percent(change, sum.before));
        let pct = pct.map(|p| format!("{}, to ", signed_pct(p)));
        out.push(format!(
            "{}{}{without}.",
            pct.unwrap_or_default(),
            total(sum.value, base)
        ));
        for rate in rates.iter().filter(|r| r.from != base) {
            let own = || counted.iter().filter(|c| c.currency == rate.from);
            let value: Decimal = own().map(|c| c.value).sum();
            if !value.is_zero() {
                let coins = own().any(|c| c.fact.coin);
                out.push(format!(
                    "{} of it is in {}, counted at {} (rate {} old).",
                    total(value, rate.from),
                    match rate.from.code() {
                        "USD" if !coins => "US shares",
                        "INR" if !coins => "Indian shares",
                        code => code,
                    },
                    rate_text(rate.from, base, rate.rate),
                    age(rate.age_secs)
                ));
            }
        }
    } else {
        let values: Vec<String> = groups.iter().map(|g| total(g.value, g.currency)).collect();
        out.push(format!(
            "{}{without}. Not added up, because there is no current exchange rate.",
            values.join(" and ")
        ));
    }
    let no_change: Vec<&str> = counted
        .iter()
        .filter(|c| c.change.is_none())
        .map(|c| c.fact.symbol.as_str())
        .collect();
    if !no_change.is_empty() {
        out.push(format!(
            "The change leaves out {}, which has no previous close.",
            no_change.join(" and ")
        ));
    }
    out.join(" ")
}

fn why(c: &Counted<'_>, converted: Option<Decimal>, base: Currency, rate: Decimal) -> String {
    let units = units(c.fact.qty, c.fact.coin);
    let last = c.price.last;
    let made = format!("The price is {}.", old(c.price.age_secs));
    let Some((prev, change)) = c.price.prev.zip(c.change) else {
        return format!(
            "{units} at {}. There is no previous close to compare with. {made}",
            price(last, c.currency)
        );
    };
    let each = last - prev;
    // A third of a penny would read as nothing.
    let decimals = match cents(last) {
        few if round(each, few).is_zero() => few.max(4),
        enough => enough,
    };
    let mut out = format!(
        "{units} × {} = {}",
        signed(each, &write(each, c.currency, decimals)),
        signed(change, &write(change, c.currency, 2))
    );
    if let Some(converted) = converted {
        out += &format!(
            ", or {} at {}",
            signed(converted, &money(converted, base)),
            rate_text(c.currency, base, rate)
        );
    }
    out.push('.');
    if let Some(pct) = percent(each, prev) {
        let since = if c.price.over_24h {
            "over 24 hours"
        } else {
            "since the previous close"
        };
        let day = match &c.price.day {
            Day::Earlier(day) => format!(", {day}"),
            Day::Today => String::new(),
        };
        out += &format!(" {} {since}{day}.", signed_pct(pct));
    }
    format!("{out} {made}")
}

/// Share of a limit from which it is worth a mention, in percent.
const NEAR_LIMIT_PCT: Decimal = dec!(80);
/// Share of all holdings from which one is worth a mention, in percent.
const CONCENTRATED_PCT: Decimal = dec!(40);
/// Move in a day, either way, in percent.
const MOVED_PCT: Decimal = dec!(3);
/// How far below its cost a holding is, in percent.
const BELOW_COST_PCT: Decimal = dec!(20);

/// How urgent an [`Insight`] is, most urgent first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum Kind {
    /// A number is missing or old until something is put right.
    Fix,
    /// The paper account is near one of its limits.
    Limit,
    /// Worth knowing.
    Look,
}

/// One thing that needs attention.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Insight {
    /// The rule and what it is about, the same while the numbers move.
    pub id: String,
    pub kind: Kind,
    pub fact: String,
    /// What to compare the fact with; can be empty.
    pub compare: String,
    /// How old the number is; empty when it has no age.
    pub age: String,
    pub detail: String,
}

/// Something wrong that no single holding explains.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum Trouble {
    Config { message: String },
    Offline { since_secs: i64 },
    NoRate { currency: Currency, why: RateGap },
}

/// Why an exchange rate cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum RateGap {
    Never,
    /// The market made it this long ago, which is too long.
    Old {
        secs: i64,
    },
    /// The price source stopped answering this long ago.
    Silent {
        secs: i64,
    },
}

/// The paper account in one currency. Every limit counts for each currency.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PaperFact {
    pub currency: Currency,
    /// Positive for a loss; `None` while a position has no price.
    pub lost_today: Option<Decimal>,
    pub loss_limit: Decimal,
    /// Symbol and share of the account, in percent.
    pub largest: Option<(String, Decimal)>,
    pub weight_limit: Decimal,
    pub stopped: bool,
    /// The account is worth nothing or less, so nothing can be added to it.
    pub worthless: bool,
}

/// What needs attention, most urgent first and then by the money involved.
#[must_use]
pub fn attention(
    holdings: &[HoldingFact],
    base: Currency,
    rates: &[Rate],
    troubles: &[Trouble],
    paper: &[PaperFact],
) -> Vec<Insight> {
    let offline = troubles
        .iter()
        .any(|t| matches!(t, Trouble::Offline { .. }));
    // Without a rate the size is unknown, which sorts last but still shows.
    let in_base = |amount: Decimal, currency: Option<Currency>| {
        let rate = match currency {
            Some(c) if c == base => Some(Decimal::ONE),
            Some(c) => rates.iter().find(|r| r.from == c).map(|r| r.rate),
            None => None,
        };
        rate.and_then(|r| amount.checked_mul(r)).map(|a| a.abs())
    };
    let mut found: Vec<(Option<Decimal>, Insight)> = Vec::new();
    // Ahead of any single holding.
    found.extend(troubles.iter().map(|t| (Some(Decimal::MAX), trouble(t))));
    for fact in holdings {
        let paid = fact.cost.and_then(|cost| cost.checked_mul(fact.qty));
        let paid = paid.and_then(|paid| in_base(paid, fact.currency));
        match &fact.price {
            Err(Unpriced::Silent { .. } | Unpriced::NoPrice) if offline => {}
            Err(why) => found.push((paid, unpriced(fact, *why))),
            Ok(price) => {
                let gain = |from: Decimal| price.last.checked_sub(from)?.checked_mul(fact.qty);
                if let Some(insight) = moved(fact, price) {
                    let change = price.prev.and_then(gain);
                    found.push((change.and_then(|c| in_base(c, fact.currency)), insight));
                }
                if let Some(insight) = below_cost(fact, price) {
                    let loss = fact.cost.and_then(gain);
                    found.push((loss.and_then(|l| in_base(l, fact.currency)), insight));
                }
            }
        }
    }
    found.extend(concentrated(holdings, &in_base));
    found.extend(limits(paper).into_iter().map(|i| (None, i)));
    found.sort_by_key(|(size, insight)| (insight.kind, Reverse(*size)));
    found.into_iter().map(|(_, insight)| insight).collect()
}

fn trouble(trouble: &Trouble) -> Insight {
    let (id, fact, compare, age, detail) = match trouble {
        Trouble::Config { message } => (
            "config".into(),
            "stockwise.toml cannot be read.".into(),
            "This shows the last version that could.".into(),
            String::new(),
            message.clone(),
        ),
        Trouble::Offline { since_secs } => (
            "offline".into(),
            "StockWise cannot reach its price source.".into(),
            format!("The last answer came {} ago.", age(*since_secs)),
            String::new(),
            "Your holdings, paper account and last test are files on this computer, so they still work."
                .into(),
        ),
        Trouble::NoRate { currency, why } => {
            let code = currency.code();
            let (compare, age, detail) = match *why {
                RateGap::Never => (String::new(), String::new(), "The price source gave none."),
                RateGap::Old { secs } => (
                    format!("The last one is {}.", old(secs)),
                    old(secs),
                    "A rate older than 3 days is not used.",
                ),
                RateGap::Silent { secs } => (
                    format!("The price source has not answered for {}.", age(secs)),
                    old(secs),
                    "A rate that is no longer answered is not used after 5 minutes.",
                ),
            };
            (
                format!("rate {code}"),
                format!("There is no current exchange rate for {code}."),
                compare,
                age,
                format!("{detail} Each currency keeps its own total."),
            )
        }
    };
    Insight {
        id,
        kind: Kind::Fix,
        fact,
        compare,
        age,
        detail,
    }
}

fn unpriced(fact: &HoldingFact, why: Unpriced) -> Insight {
    let symbol = &fact.symbol;
    let (text, detail) = match why {
        Unpriced::NotFound => (
            format!("{symbol} was not found."),
            "Check the ticker in stockwise.toml. Indian shares end in .NS or .BO.",
        ),
        Unpriced::NoPrice => (
            format!("{symbol} has no price yet."),
            "The price source knows this symbol but gave no price.",
        ),
        Unpriced::Silent { secs } => (
            format!("{symbol} has had no new price for {}.", age(secs)),
            "Other symbols still answer, so the problem is with this one at the price source.",
        ),
        Unpriced::UnknownCurrency => (
            format!("The currency of {symbol} is not known."),
            "Its price cannot be added to a total without one.",
        ),
    };
    Insight {
        id: format!("price {symbol}"),
        kind: Kind::Fix,
        fact: text,
        compare: format!("{} left out of the total.", are(fact)),
        age: match why {
            Unpriced::Silent { secs } => old(secs),
            _ => String::new(),
        },
        detail: detail.into(),
    }
}

/// `NVDA is down 4.33%.`, or `NVDA fell 4.33% on Friday.`
#[must_use]
pub fn movement(name: &str, pct: Decimal, day: &Day) -> String {
    let pct = round(pct, 2);
    let size = format!("{:.2}%", pct.abs());
    match (day, pct.is_zero(), pct.is_sign_negative()) {
        (Day::Today, true, _) => format!("{name} has not changed."),
        (Day::Earlier(day), true, _) => format!("{name} did not change {day}."),
        (Day::Today, _, true) => format!("{name} is down {size}."),
        (Day::Today, _, false) => format!("{name} is up {size}."),
        (Day::Earlier(day), _, true) => format!("{name} fell {size} {day}."),
        (Day::Earlier(day), _, false) => format!("{name} rose {size} {day}."),
    }
}

fn moved(fact: &HoldingFact, price_fact: &PriceFact) -> Option<Insight> {
    let prev = price_fact.prev?;
    let pct = percent(price_fact.last.checked_sub(prev)?, prev)?;
    if pct.abs() < MOVED_PCT {
        return None;
    }
    let say = |name: &str, pct: Decimal| movement(name, pct, &price_fact.day);
    let currency = fact.currency?;
    let since = if price_fact.over_24h {
        "24 hours ago"
    } else {
        "at the previous close"
    };
    // An index that moved on another day explains nothing.
    let index = fact.index.as_ref().filter(|i| i.day == price_fact.day);
    Some(Insight {
        id: format!("moved {}", fact.symbol),
        kind: Kind::Look,
        fact: say(&fact.symbol, pct),
        compare: index.map_or_else(String::new, |i| say(&format!("The {}", i.name), i.pct)),
        age: old(price_fact.age_secs),
        detail: format!(
            "{} against {} {since}. StockWise compares prices. It reads no news, so it cannot say what caused the move.",
            price(price_fact.last, currency),
            write(prev, currency, cents(price_fact.last))
        ),
    })
}

fn below_cost(fact: &HoldingFact, price_fact: &PriceFact) -> Option<Insight> {
    if fact.qty <= Decimal::ZERO {
        return None;
    }
    let currency = fact.currency?;
    let cost = fact.cost?;
    let fall = cost.checked_sub(price_fact.last)?;
    let pct = percent(fall, cost)?;
    if pct < BELOW_COST_PCT {
        return None;
    }
    Some(Insight {
        id: format!("cost {}", fact.symbol),
        kind: Kind::Look,
        fact: format!("{} is {}% below what you paid.", fact.symbol, round(pct, 0)),
        compare: format!(
            "{} against {}.",
            price(price_fact.last, currency),
            write(cost, currency, cents(price_fact.last))
        ),
        age: old(price_fact.age_secs),
        detail: format!(
            "A loss of {} on {} since you got them, before charges.",
            money(fall.checked_mul(fact.qty)?, currency),
            units(fact.qty, fact.coin)
        ),
    })
}

/// The largest holding, when it is a large part of everything that could be added up.
fn concentrated(
    holdings: &[HoldingFact],
    in_base: &impl Fn(Decimal, Option<Currency>) -> Option<Decimal>,
) -> Option<(Option<Decimal>, Insight)> {
    let mut values = Vec::new();
    for fact in holdings {
        // Without one of the prices, or with a short position, there is no share of the whole.
        let counted = count(fact).ok()?;
        if fact.qty <= Decimal::ZERO {
            return None;
        }
        let value = in_base(counted.value, fact.currency)?;
        values.push((value, fact, counted.price.age_secs));
    }
    values.sort_by_key(|(value, ..)| Reverse(*value));
    let shares: Vec<Option<Decimal>> = values.iter().map(|(value, ..)| Some(*value)).collect();
    let shares = parts_of_whole(&shares);
    let [(value, fact, age_secs), (_, runner_up, _), ..] = values.as_slice() else {
        return None;
    };
    let share = shares[0]?;
    if share < CONCENTRATED_PCT {
        return None;
    }
    let all: Vec<String> = values
        .iter()
        .zip(&shares)
        .filter_map(|((_, f, _), share)| Some(format!("{} {}", f.symbol, share_text((*share)?, 1))))
        .collect();
    let insight = Insight {
        id: format!("large {}", fact.symbol),
        kind: Kind::Look,
        fact: format!("{} is {}% of your holdings.", fact.symbol, round(share, 0)),
        compare: format!(
            "The next largest, {}, is {}%.",
            runner_up.symbol,
            round(shares[1]?, 0)
        ),
        age: old(*age_secs),
        detail: format!(
            "{}. The limits in [risk] are for paper orders, not for these holdings.",
            all.join(", ")
        ),
    };
    Some((Some(*value), insight))
}

fn limits(paper: &[PaperFact]) -> Vec<Insight> {
    let mut found: Vec<Insight> = Vec::new();
    for insight in paper.iter().flat_map(limits_of) {
        // The stop switch is one for all currencies.
        if found.iter().all(|f| f.id != insight.id) {
            found.push(insight);
        }
    }
    found
}

fn limits_of(paper: &PaperFact) -> Vec<Insight> {
    let code = paper.currency.code();
    let near = |amount: Decimal, limit: Decimal| {
        percent(amount, limit).is_some_and(|pct| pct >= NEAR_LIMIT_PCT)
    };
    let limit = |id: String, fact: String, compare: String, detail: &str| Insight {
        id: format!("limit {id}"),
        kind: Kind::Limit,
        fact,
        compare,
        age: String::new(),
        detail: detail.into(),
    };
    let mut out = Vec::new();
    if paper.stopped {
        out.push(limit(
            "stop".into(),
            "The stop switch for paper orders is on.".into(),
            "Orders that add risk are refused.".into(),
            "Orders that only reduce a position still work.",
        ));
    }
    if paper.worthless {
        out.push(limit(
            format!("empty {code}"),
            format!("The paper account has no money left in {code}."),
            "Orders that add risk are refused.".into(),
            "Its cash and positions together are worth zero or less.",
        ));
    }
    let lost = paper.lost_today.unwrap_or_default();
    if near(lost, paper.loss_limit) {
        let allowed = money(paper.loss_limit, paper.currency);
        out.push(limit(
            format!("loss {code}"),
            format!(
                "The paper account has lost {} today.",
                money(lost, paper.currency)
            ),
            if lost >= paper.loss_limit {
                format!("The limit is {allowed}, so orders that add risk are refused.")
            } else {
                format!("Orders that add risk stop at {allowed}.")
            },
            "Orders that only reduce a position still work. The count starts again at 00:00 UTC.",
        ));
    }
    if let Some((symbol, pct)) = &paper.largest
        && near(*pct, paper.weight_limit)
    {
        out.push(limit(
            format!("size {code}"),
            format!("{symbol} is {} of the paper account.", share_text(*pct, 1)),
            format!("The limit is {}%.", paper.weight_limit.normalize()),
            "An order that takes a position over the limit is refused.",
        ));
    }
    out
}

fn old(secs: i64) -> String {
    format!("{} old", age(secs))
}

/// `1 share`, `1,200 shares`, or `0.5 units` of a coin.
#[must_use]
pub fn units(qty: Decimal, coin: bool) -> String {
    let qty = group_digits(&qty.normalize().to_string(), false);
    match (coin, qty.as_str()) {
        (true, _) => format!("{qty} units"),
        (false, "1") => "1 share".into(),
        (false, _) => format!("{qty} shares"),
    }
}

/// `10 shares are`, `1 share is`, `0.5 units are`.
fn are(fact: &HoldingFact) -> String {
    let units = units(fact.qty, fact.coin);
    let verb = if units == "1 share" { "is" } else { "are" };
    format!("{units} {verb}")
}

/// `₹92.78 to the dollar`, whichever way round it is needed.
fn rate_text(from: Currency, base: Currency, rate: Decimal) -> String {
    let (one, other, rate) = match Decimal::ONE.checked_div(rate) {
        Some(inverse) if rate < Decimal::ONE => (base, from, inverse),
        _ => (from, base, rate),
    };
    let rate = price(rate, other);
    match one.code() {
        "USD" => format!("{rate} to the dollar"),
        "INR" => format!("{rate} to the rupee"),
        code => format!("{rate} per {code}"),
    }
}

fn percent(change: Decimal, before: Decimal) -> Option<Decimal> {
    if before <= Decimal::ZERO {
        return None;
    }
    change
        .checked_mul(Decimal::ONE_HUNDRED)?
        .checked_div(before)
}

fn signed_pct(pct: Decimal) -> String {
    let pct = round(pct, 2);
    signed(pct, &format!("{:.2}%", pct.abs()))
}

/// `text`, which has no sign, with the sign of `amount`. Zero gets none.
fn signed(amount: Decimal, text: &str) -> String {
    let zero = text.chars().all(|c| !c.is_ascii_digit() || c == '0');
    match (zero, amount.is_sign_negative()) {
        (true, _) => text.to_string(),
        (_, true) => format!("−{text}"),
        (_, false) => format!("+{text}"),
    }
}

fn age(secs: i64) -> String {
    fmt_age(secs.saturating_mul(NS_PER_SEC))
}

fn round(amount: Decimal, digits: u32) -> Decimal {
    amount.round_dp_with_strategy(digits, RoundingStrategy::MidpointAwayFromZero)
}

/// Decimals that [`money`] shows: none for rupees and for thousands of anything else.
fn digits(amount: Decimal, currency: Currency) -> u32 {
    let whole = if currency == Currency::INR {
        Decimal::ONE
    } else {
        Decimal::ONE_THOUSAND
    };
    if amount.abs() >= whole || amount.is_zero() {
        0
    } else {
        2
    }
}

fn shown(amount: Decimal, currency: Currency) -> Decimal {
    round(amount, digits(amount, currency))
}

/// A share rounded to be read, such as `20.5%`. A `Decimal` printed with fewer digits is cut off
/// instead, so the same share could read differently in two places.
#[must_use]
pub fn share_text(pct: Decimal, digits: u32) -> String {
    format!("{:.*}%", digits as usize, round(pct, digits))
}

/// An amount without its sign, rounded to be read: `₹7,75,931`, `$6,486`, `$61.25`.
#[must_use]
pub fn money(amount: Decimal, currency: Currency) -> String {
    write(amount, currency, digits(amount, currency))
}

/// An amount with a minus when it is negative: what a short position is worth.
fn total(amount: Decimal, currency: Currency) -> String {
    let text = money(amount, currency);
    if shown(amount, currency).is_sign_negative() {
        format!("−{text}")
    } else {
        text
    }
}

/// A price without its sign: `₹1,235.00`, `$0.1270`.
#[must_use]
pub fn price(amount: Decimal, currency: Currency) -> String {
    write(amount, currency, cents(amount))
}

/// Decimals for prices near `price`: two, or enough for four digits when it is under 1.
fn cents(price: Decimal) -> u32 {
    let mut left = price.abs();
    if left >= Decimal::ONE || left.is_zero() {
        return 2;
    }
    let mut digits = 4;
    while left < dec!(0.1) && digits < 12 {
        left *= Decimal::TEN;
        digits += 1;
    }
    digits
}

fn write(amount: Decimal, currency: Currency, digits: u32) -> String {
    let number = format!("{:.*}", digits as usize, round(amount, digits).abs());
    let number = group_digits(&number, currency == Currency::INR);
    match currency.code() {
        "INR" => format!("₹{number}"),
        "USD" => format!("${number}"),
        "EUR" => format!("€{number}"),
        "GBP" => format!("£{number}"),
        code => format!("{code} {number}"),
    }
}

/// Commas after each three digits, or the Indian way: three, then twos.
fn group_digits(number: &str, indian: bool) -> String {
    let (whole, fraction) = number
        .find('.')
        .map_or((number, ""), |dot| number.split_at(dot));
    let mut out = String::new();
    for (i, c) in whole.chars().enumerate() {
        let left = whole.len() - i;
        let comma = if indian && left > 3 {
            (left - 3).is_multiple_of(2)
        } else {
            left.is_multiple_of(3)
        };
        if comma && out.ends_with(|c: char| c.is_ascii_digit()) {
            out.push(',');
        }
        out.push(c);
    }
    out + fraction
}

/// Below this share of the account invested, a return says more about size than about the rules.
const TOO_SMALL_PCT: f64 = 10.0;
/// Probability of overfitting from which a good result is called luck.
const LUCK_PBO: f64 = 0.5;

/// A finished backtest, as much of it as it takes to judge it again later.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestFact {
    pub strategy: String,
    pub symbols: Vec<String>,
    /// First and last day of prices, as `YYYY-MM-DD`.
    pub from: String,
    pub to: String,
    /// Unix seconds.
    pub tested_at: i64,
    pub return_pct: f64,
    /// Buying the same symbols at the start and keeping them.
    pub hold_pct: Option<f64>,
    /// Name and return of the market index.
    pub index: Option<(String, f64)>,
    /// Average share of the account in positions.
    pub invested_pct: f64,
    /// Largest falls of the strategy and of holding; for one symbol only.
    pub falls_pct: Option<(f64, f64)>,
    /// Probability of overfitting, when it was checked.
    pub pbo: Option<f64>,
    /// Why nothing was traded, when nothing was.
    pub no_trades: Option<String>,
    /// Something about the comparison that its numbers do not show.
    pub note: Option<String>,
    /// The same test, checked for luck.
    pub command: String,
    /// The same test with a quarter of the account in each buy.
    pub larger: String,
    pub curves: Vec<Curve>,
}

/// Return since the start, in percent, over time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Curve {
    pub name: String,
    /// Unix seconds and percent.
    pub points: Vec<(i64, f64)>,
}

/// Whether a strategy did better than holding, and how far to trust that.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Verdict {
    pub answer: String,
    pub compare: String,
    pub luck: String,
    /// The test invested too little to say anything about the rules.
    pub too_small: bool,
}

#[must_use]
pub fn judge(test: &TestFact) -> Verdict {
    let name = format!("{} on {}", test.strategy, test.symbols.join(", "));
    let pct = |p: f64| signed_pct(Decimal::from_f64_retain(p).unwrap_or_default());
    let lucky = test.pbo.is_some_and(|pbo| pbo >= LUCK_PBO);
    if let Some(reason) = &test.no_trades {
        return Verdict {
            answer: format!("Nothing to compare: {name} made no trades."),
            compare: reason.clone(),
            luck: String::new(),
            too_small: false,
        };
    }
    let too_small = test.invested_pct < TOO_SMALL_PCT;
    let answer = match test.hold_pct.map(|hold| test.return_pct - hold) {
        _ if too_small => format!(
            "Too small to compare: {name} invested {:.1}% of the account.",
            test.invested_pct
        ),
        None => format!("There is nothing to compare {name} with."),
        Some(ahead) if ahead.abs() < 0.05 => {
            format!("No difference: {name} did as well as holding.")
        }
        Some(ahead) if ahead < 0.0 => {
            format!("No. {name} is {} points behind holding.", points(ahead))
        }
        Some(ahead) if lucky => format!(
            "{name} is {} points ahead of holding, but that is probably luck.",
            points(ahead)
        ),
        Some(ahead) => format!("Yes. {name} is {} points ahead of holding.", points(ahead)),
    };
    let mut against = Vec::new();
    against.extend(test.hold_pct.map(|p| format!("{} for holding", pct(p))));
    let index = test.index.as_ref();
    against.extend(index.map(|(name, p)| format!("{} for the {name}", pct(*p))));
    let mut compare = pct(test.return_pct);
    if !against.is_empty() {
        compare += &format!(" against {}", against.join(" and "));
    }
    compare += &format!(", from {} to {}.", test.from, test.to);
    if !too_small {
        compare += &format!(
            " It had {:.0}% of the account invested on average.",
            test.invested_pct
        );
    }
    if let Some((own, hold)) = test.falls_pct {
        compare += &format!(
            " Its largest fall was {:.0}%, against {:.0}% for holding.",
            own.abs(),
            hold.abs()
        );
    }
    if let Some(note) = &test.note {
        compare += &format!(" {note}");
    }
    let luck = match test.pbo {
        None => "Not checked for luck.".into(),
        Some(pbo) => format!(
            "{} {:.0}% of the checks, the settings that looked best did no better than average on prices they had not seen.",
            match (lucky, test.hold_pct) {
                (false, _) => "In",
                (true, Some(hold)) if test.return_pct < hold => {
                    "Even its best settings were probably luck: in"
                }
                (true, _) => "Probably luck: in",
            },
            pbo * 100.0
        ),
    };
    Verdict {
        answer,
        compare,
        luck,
        too_small,
    }
}

fn points(ahead: f64) -> String {
    let ahead = ahead.abs();
    if ahead < 10.0 {
        format!("{ahead:.1}")
    } else {
        format!("{ahead:.0}")
    }
}

/// Pure attention helper turning active upcoming corporate actions into [`Kind::Look`] insights.
///
/// Ready for terminal desk and dashboard attention panels without mutating any state.
#[must_use]
pub fn action_insights(actions: &[stockwise_types::UpcomingAction], now_ns: i64) -> Vec<Insight> {
    let active = crate::actions::active_on(actions.to_vec(), now_ns, false, None);
    let mut out = Vec::with_capacity(active.len());
    for action in active {
        let symbol = action.instrument.symbol();
        let kind_label = action.kind.label().replace('_', " ");
        let date_label = action
            .anchor_date()
            .or(action.filed_date)
            .map(|d| d.to_string())
            .unwrap_or_else(|| "undated".into());
        let id = format!(
            "action {} {} {}",
            action.instrument.canonical(),
            action.kind.label(),
            date_label
        );
        let fact = match action.anchor_date() {
            Some(date) => format!("{symbol} has an upcoming {kind_label} on {date}."),
            None => match action.filed_date {
                Some(filed) => format!("{symbol} filed a {kind_label} notice on {filed}."),
                None => format!("{symbol} has an upcoming {kind_label}."),
            },
        };
        let compare = match &action.terms {
            Some(terms) => format!("Terms: {terms}."),
            None => String::new(),
        };
        let age = match action.anchor_date() {
            Some(date) => {
                let today = stockwise_bus::holidays::exchange_date(&action.instrument, now_ns);
                let days = (date - today).num_days();
                match days {
                    0 => "today".into(),
                    1 => "in 1 day".into(),
                    n if n > 1 => format!("in {n} days"),
                    _ => String::new(),
                }
            }
            None => String::new(),
        };
        let mut notes = Vec::new();
        if action.single_source {
            notes.push("Reported by one source only.".to_string());
        }
        if action.disputed {
            notes.push("Sources disagree on date or terms.".to_string());
        }
        if !action.sources.is_empty() {
            let names: Vec<&str> = action.sources.iter().map(|s| s.source.as_str()).collect();
            notes.push(format!("Sources: {}.", names.join(", ")));
        }
        out.push(Insight {
            id,
            kind: Kind::Look,
            fact,
            compare,
            age,
            detail: notes.join(" "),
        });
    }
    out
}

#[cfg(test)]
#[path = "insights_tests.rs"]
mod tests;
