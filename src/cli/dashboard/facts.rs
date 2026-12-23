//! From the settings and the saved prices to what the dashboard says.

use crate::cli::config::WorkspaceConfig;
use crate::cli::exchange_time::local_date;
use crate::cli::portfolio::{self, MAX_SILENCE_SECS};
use crate::cli::report::shell_quote;
use crate::cli::statusbar::{Row, change_pct};
use chrono::{DateTime, Local, NaiveDate};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use stockwise_engine::insights::{
    self, Changes, Day, HoldingFact, IndexMove, Insight, PaperFact, PriceFact, Rate, TestFact,
    Trouble, Unpriced, Verdict, movement,
};
use stockwise_types::{Currency, FxRates, InstrumentId, Position, fmt_age};

const NS_PER_SEC: i64 = 1_000_000_000;
/// A market whose index moved more recently than this is shown as moving. Free quotes can be
/// 15 minutes late.
const MOVING_SECS: i64 = 20 * 60;
const INDICES: [(&str, &str, &str); 2] = [
    ("^NSEI", "Nifty 50", "NSE"),
    ("^GSPC", "S&P 500", "New York"),
];

/// Which of its states the page is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum State {
    FirstRun,
    Loading,
    Offline,
    Ready,
}

/// When a market last made a price. Whether it is open is not said: there is no holiday calendar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct Market {
    pub name: &'static str,
    pub moving: bool,
    pub text: String,
}

/// Something to do next: a command to copy, or lines for the settings file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct Next {
    pub title: String,
    pub copy: String,
}

/// Everything the page shows.
#[derive(Debug, Clone, Serialize)]
pub(super) struct View {
    pub state: State,
    /// Unix seconds of the newest price here.
    pub prices_at: Option<i64>,
    pub markets: Vec<Market>,
    pub changes: Changes,
    pub attention: Vec<Insight>,
    pub paper: Option<PaperFact>,
    pub test: Option<Tested>,
    pub next: Vec<Next>,
}

/// The last backtest and what to think of it.
#[derive(Debug, Clone, Serialize)]
pub(super) struct Tested {
    pub fact: TestFact,
    pub verdict: Verdict,
    /// When it ran, such as `22 Dec 21:32`.
    pub when: String,
}

/// What the page is made from.
pub(super) struct Sources<'a> {
    pub cfg: &'a WorkspaceConfig,
    /// Why the settings file could not be read; `cfg` is then the last good one.
    pub config_error: Option<String>,
    pub rows: &'a [Row],
    pub test: Option<TestFact>,
    pub loading: bool,
    /// Unix seconds.
    pub now: i64,
}

/// Prices the page needs: every holding, the exchange rates and the two indices.
pub(super) fn wanted(cfg: &WorkspaceConfig) -> Vec<InstrumentId> {
    let mut ids: Vec<InstrumentId> = portfolio::declared_positions(cfg)
        .into_iter()
        .map(|p| p.instrument)
        .collect();
    let held = ids.iter().filter_map(|id| id.quote_currency().ok());
    let rates = FxRates::needed(held, cfg.currency);
    ids.extend(rates);
    ids.extend(
        INDICES
            .iter()
            .filter_map(|(symbol, ..)| symbol.parse().ok()),
    );
    let mut seen = BTreeSet::new();
    ids.retain(|id| seen.insert(id.clone()));
    ids
}

pub(super) fn view(from: &Sources<'_>) -> View {
    let (cfg, rows) = (from.cfg, from.rows);
    let positions = portfolio::declared_positions(cfg);
    let prices_at = rows
        .iter()
        .filter(|r| r.last.is_some())
        .map(|r| r.fetched_at)
        .max();
    let offline = !from.loading && rows.iter().all(|r| r.stale || r.last.is_none());
    // Offline, everything is said as it was when the prices were last fetched.
    let at = prices_at.filter(|_| offline).unwrap_or(from.now);
    let moment = offline.then(|| clock(at, from.now));

    let quotes: BTreeMap<&str, &Row> = rows.iter().map(|r| (r.id.as_str(), r)).collect();
    let row = |id: &InstrumentId| quotes.get(id.to_string().as_str()).copied();
    let day = |id: &InstrumentId, ts_ns: i64| match &moment {
        Some(moment) => Day::Earlier(moment.clone()),
        None => day(local_date(id, ts_ns), local_date(id, at * NS_PER_SEC)),
    };
    let moves: Vec<(&str, Decimal, Day)> = INDICES
        .iter()
        .filter_map(|(symbol, name, _)| {
            let id: InstrumentId = symbol.parse().ok()?;
            let row = row(&id)?;
            Some((
                *name,
                change_pct(row.last?, row.prev?)?,
                day(&id, row.ts_ns?),
            ))
        })
        .collect();

    let report = portfolio::report(&positions, rows, cfg.currency, at);
    let facts: Vec<HoldingFact> = positions
        .iter()
        .filter(|p| !p.lots.is_empty())
        .zip(&report.holdings)
        .map(|(position, held)| {
            let silent = held.as_of.map_or(0, |t| at - t);
            let not_found = row(&position.instrument).is_some_and(|r| r.not_found);
            let price = match (held.last, held.price_ts_ns) {
                (None, _) if not_found => Err(Unpriced::NotFound),
                (Some(_), _) if held.currency.is_none() => Err(Unpriced::UnknownCurrency),
                (Some(_), _) if held.stale && silent > MAX_SILENCE_SECS => {
                    Err(Unpriced::Silent { secs: silent })
                }
                (Some(last), Some(ts_ns)) => Ok(PriceFact {
                    last,
                    prev: held.prev,
                    age_secs: (from.now - ts_ns / NS_PER_SEC).max(0),
                    day: day(&position.instrument, ts_ns),
                    over_24h: matches!(held.venue.as_str(), "binance" | "coinbase"),
                }),
                _ => Err(Unpriced::NoPrice),
            };
            HoldingFact {
                symbol: held.symbol.clone(),
                currency: held.currency,
                qty: held.qty,
                cost: average_cost(position),
                price,
                index: index_of(&position.instrument, &moves),
            }
        })
        .collect();

    let (rates, missing) = rates(&facts, rows, cfg.currency, at);
    let mut troubles = Vec::new();
    troubles.extend(
        from.config_error
            .clone()
            .map(|message| Trouble::Config { message }),
    );
    if offline {
        troubles.push(Trouble::Offline {
            since_secs: from.now - at,
        });
    }
    if !from.loading && !offline {
        troubles.extend(missing);
    }

    let state = match () {
        () if facts.is_empty() => State::FirstRun,
        () if from.loading => State::Loading,
        () if offline => State::Offline,
        () => State::Ready,
    };
    let mut changes = insights::changes(&facts, cfg.currency, &rates);
    let mut attention = insights::attention(&facts, cfg.currency, &rates, &troubles, None);
    match state {
        State::FirstRun => changes = first_run(&moves, cfg.currency),
        State::Loading if prices_at.is_none() => {
            changes.headline = match facts.len() {
                1 => "Getting the price of your holding.".into(),
                n => format!("Getting prices for your {n} holdings."),
            };
            changes.detail = String::new();
            for bar in changes.groups.iter_mut().flat_map(|g| &mut g.bars) {
                bar.why = "Waiting for its price.".into();
            }
            attention.retain(|i| i.fact.starts_with("stockwise.toml"));
        }
        State::Offline if prices_at.is_none() => {
            changes.headline = "No prices: the price source does not answer.".into();
        }
        _ => {}
    }
    let test = from.test.clone().map(|fact| Tested {
        verdict: insights::judge(&fact),
        when: DateTime::from_timestamp(fact.tested_at, 0)
            .map(|t| {
                t.with_timezone(&Local)
                    .format("%-d %b %Y, %H:%M")
                    .to_string()
            })
            .unwrap_or_default(),
        fact,
    });
    View {
        state,
        prices_at,
        markets: markets(rows, from.now),
        next: next(state, &facts, test.as_ref()),
        changes,
        attention,
        paper: None,
        test,
    }
}

fn average_cost(position: &Position) -> Decimal {
    position.avg_unit_cost().unwrap_or_default()
}

/// `at 18:42`, with the day when that was not today.
fn clock(at: i64, now: i64) -> String {
    let local = |secs| DateTime::from_timestamp(secs, 0).map(|t| t.with_timezone(&Local));
    match (local(at), local(now)) {
        (Some(at), Some(now)) if at.date_naive() == now.date_naive() => {
            at.format("at %H:%M").to_string()
        }
        (Some(at), _) => at.format("at %H:%M on %-d %b").to_string(),
        _ => "at an unknown time".into(),
    }
}

fn day(made: NaiveDate, today: NaiveDate) -> Day {
    match (today - made).num_days() {
        ..=0 => Day::Today,
        1..=6 => Day::Earlier(made.format("on %A").to_string()),
        _ => Day::Earlier(made.format("on %-d %b").to_string()),
    }
}

fn index_of(id: &InstrumentId, moves: &[(&str, Decimal, Day)]) -> Option<IndexMove> {
    let name = match id.quote_currency().ok()? {
        Currency::INR => "Nifty 50",
        Currency::USD if id.is_us_listing() => "S&P 500",
        _ => return None,
    };
    let (_, pct, _) = moves.iter().find(|(n, ..)| *n == name)?;
    Some(IndexMove {
        name: name.into(),
        pct: *pct,
    })
}

/// Current rates into `base` for what is held, and trouble for each that is missing.
fn rates(
    facts: &[HoldingFact],
    rows: &[Row],
    base: Currency,
    now: i64,
) -> (Vec<Rate>, Vec<Trouble>) {
    let now_ns = now.saturating_mul(NS_PER_SEC);
    let mut fx = FxRates::default();
    for row in rows {
        if let (Ok(id), Some(last), Some(ts)) = (row.id.parse(), row.last, row.ts_ns) {
            fx.insert(id, last, ts, row.fetched_at.saturating_mul(NS_PER_SEC));
        }
    }
    let foreign: BTreeSet<Currency> = facts
        .iter()
        .filter(|f| f.price.is_ok())
        .filter_map(|f| f.currency)
        .filter(|c| *c != base)
        .collect();
    let mut found = Vec::new();
    let mut missing = Vec::new();
    for from in foreign {
        let mut used = BTreeSet::new();
        let oldest = |used: &BTreeSet<InstrumentId>| {
            let made = used.iter().filter_map(|id| fx.quote(id)).map(|(_, ts)| ts);
            made.min().map(|ts| (now_ns - ts).max(0) / NS_PER_SEC)
        };
        match fx.convert(Decimal::ONE, from, base, now_ns, &mut used) {
            Some(rate) => found.push(Rate {
                from,
                rate,
                age_secs: oldest(&used).unwrap_or_default(),
            }),
            None => {
                let needed = FxRates::needed([from], base).into_iter().collect();
                missing.push(Trouble::NoRate {
                    currency: from,
                    age_secs: oldest(&needed),
                });
            }
        }
    }
    (found, missing)
}

/// Before there are holdings, the two markets stand in for them.
fn first_run(moves: &[(&str, Decimal, Day)], base: Currency) -> Changes {
    let sentences: Vec<String> = moves
        .iter()
        .map(|(name, pct, day)| movement(&format!("The {name}"), *pct, day))
        .collect();
    Changes {
        headline: if sentences.is_empty() {
            "Add what you own to see how it did today.".into()
        } else {
            sentences.join(" ")
        },
        detail: "Add what you own, and this line says how your own money did and which holding moved it."
            .into(),
        groups: vec![insights::Group {
            title: String::new(),
            currency: base,
            bars: Vec::new(),
        }],
    }
}

fn markets(rows: &[Row], now: i64) -> Vec<Market> {
    INDICES
        .iter()
        .filter_map(|(symbol, _, name)| {
            let id: InstrumentId = symbol.parse().ok()?;
            let row = rows.iter().find(|r| r.id == id.to_string())?;
            let made = row.last.and(row.ts_ns)? / NS_PER_SEC;
            let age = (now - made).max(0);
            Some(Market {
                name,
                moving: age < MOVING_SECS,
                text: if age < MOVING_SECS {
                    format!("last price {} ago", fmt_age(age * NS_PER_SEC))
                } else {
                    let made = DateTime::from_timestamp(made, 0)?.with_timezone(&Local);
                    made.format("last price %a %H:%M").to_string()
                },
            })
        })
        .collect()
}

fn next(state: State, facts: &[HoldingFact], test: Option<&Tested>) -> Vec<Next> {
    let step = |title: &str, copy: String| Next {
        title: title.into(),
        copy,
    };
    let try_on = |symbol: &str| {
        format!(
            "stockwise backtest sma-cross --symbols {} --size 25% --cpcv",
            shell_quote(symbol)
        )
    };
    if state == State::FirstRun {
        return vec![
            step(
                "Add a holding to stockwise.toml",
                "[[lots]]\nsymbol = \"TCS.NS\"\nqty = \"20\"\nunit_cost = \"3900\"".into(),
            ),
            step("Test a strategy against holding", try_on("AAPL")),
            step(
                "Practise with paper money",
                "stockwise order buy AAPL 5 --dry-run".into(),
            ),
        ];
    }
    let mut out = Vec::new();
    let largest_fall = facts
        .iter()
        .filter_map(|f| {
            let price = f.price.as_ref().ok()?;
            Some((change_pct(price.last, price.prev?)?, f, price.last))
        })
        .min_by_key(|(pct, ..)| *pct);
    if let Some((_, fact, last)) = largest_fall {
        let level = (last * dec!(0.95)).round_sf(3).unwrap_or(last).normalize();
        out.push(step(
            &format!("Get told if {} falls another 5%", fact.symbol),
            format!(
                "stockwise watch {} --stream --alert {}",
                shell_quote(&fact.symbol),
                shell_quote(&format!("{} < {level}", fact.symbol))
            ),
        ));
        if test.is_none() {
            out.push(step(
                &format!("Test a strategy on {}", fact.symbol),
                try_on(&fact.symbol),
            ));
        }
    }
    if let Some(Tested { fact, verdict, .. }) = test {
        if verdict.too_small {
            let symbols = shell_quote(&fact.symbols.join(","));
            out.push(step(
                "Repeat the last test with a larger size",
                format!(
                    "stockwise backtest {} --symbols {symbols} --size 25% --cpcv",
                    shell_quote(&fact.strategy)
                ),
            ));
        } else if fact.pbo.is_none() && fact.no_trades.is_none() {
            out.push(step(
                "Check the last test for luck",
                format!("{} --cpcv", fact.command),
            ));
        }
    }
    out.push(step(
        "See the same numbers in the terminal",
        "stockwise watch --portfolio".into(),
    ));
    out
}

#[cfg(test)]
#[path = "facts_tests.rs"]
pub(crate) mod tests;
