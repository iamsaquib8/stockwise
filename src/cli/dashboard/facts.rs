//! From the settings and the saved prices to what the dashboard says.

use super::limits::Account;
use crate::cli::broker::Held;
use crate::cli::config::WorkspaceConfig;
use crate::cli::exchange_time::local_date;
use crate::cli::portfolio::{self, MAX_SILENCE_SECS};
use crate::cli::report::short;
use crate::cli::statusbar::{Row, change_pct, source_notes};
use chrono::{DateTime, Local, NaiveDate};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use stockwise_engine::insights::{
    self, Changes, Day, HoldingFact, IndexMove, Insight, PriceFact, Rate, RateGap, TestFact,
    Trouble, Unpriced, Verdict, movement,
};
use stockwise_engine::shell_quote;
use stockwise_types::{Currency, FxRates, InstrumentId, Lot, Position, Price, fmt_age};

const NS_PER_SEC: i64 = 1_000_000_000;
/// A market whose index moved more recently than this is shown as moving. Free quotes can be
/// 15 minutes late.
const MOVING_SECS: i64 = 20 * 60;
/// As in `FxRates`, which decides; this only says which rule it was.
const MAX_RATE_AGE_SECS: i64 = 3 * 86_400;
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
    /// Unix seconds of the last answer from the price source.
    pub prices_at: Option<i64>,
    /// When this was put together, such as `09:31`.
    pub checked: String,
    pub markets: Vec<Market>,
    pub changes: Changes,
    pub attention: Vec<Insight>,
    pub paper: Account,
    /// The name of the paper account, when there are several, and those of the others.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub other_accounts: Vec<String>,
    pub test: Option<Tested>,
    pub next: Vec<Next>,
    /// What the broker holds, apart from everything else here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broker: Option<Held>,
    /// Why prices are not from the source that the user chose.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub source_notes: Vec<String>,
    /// The shares with a page of their own: the holdings, then what only the paper account has.
    #[serde(skip)]
    pub shares: Vec<Share>,
    /// Parts of the holdings: by market when there are several, then the `[[groups]]` that have one of them.
    #[serde(skip)]
    pub groups: Vec<(String, Vec<InstrumentId>)>,
    /// What all holdings are worth, when a current rate lets them be added.
    #[serde(skip)]
    pub total: Option<(Currency, Decimal)>,
    /// Portfolio concentration, sector exposure, and benchmark beta/correlation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub risk: Option<stockwise_engine::risk_radar::RiskReport>,
    /// Upcoming ex-dividend dates known from cached feeds or overrides.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upcoming_dividends: Vec<UpcomingExDate>,
}

/// One upcoming ex-dividend entry displayed on the dashboard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct UpcomingExDate {
    pub symbol: String,
    pub ex_date: NaiveDate,
    pub amount: Decimal,
    pub currency: Currency,
}

/// One share as the pages show it. The numbers are those of `watch --portfolio`.
#[derive(Debug, Clone)]
pub(super) struct Share {
    /// Its number in the addresses of this run, so that no address names a share.
    pub number: usize,
    pub id: InstrumentId,
    /// As in `stockwise.toml`.
    pub symbol: String,
    /// Upcoming earnings badge such as `"E: 3d"`, if an event is known within the horizon.
    pub earnings_badge: Option<String>,
    pub currency: Option<Currency>,
    /// `None` when only the paper account has it.
    pub held: Option<Own>,
    pub last: Option<Decimal>,
    /// The change since the previous close, such as `TCS.NS is up 0.77%.`
    pub movement: Option<String>,
    pub day_pct: Option<Decimal>,
    /// The day of the price at its exchange.
    pub made_on: Option<NaiveDate>,
    pub age_secs: Option<i64>,
}

/// What the user has of a share, in its own currency.
#[derive(Debug, Clone)]
pub(super) struct Own {
    pub qty: Decimal,
    pub value: Option<Decimal>,
    /// Against what was paid.
    pub gain: Option<Decimal>,
    pub part: Option<Decimal>,
    /// Average price paid; `None` when it is not known.
    pub cost: Option<Decimal>,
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
    pub held: Option<&'a Held>,
    pub test: Option<TestFact>,
    pub paper: Account,
    /// Shares of the paper account, which have a page too.
    pub also: Vec<InstrumentId>,
    /// No prices have been asked for yet; `rows` are the ones saved last time.
    pub loading: bool,
    /// Local vault directory for offline daily bar risk metrics (never created).
    pub vault: Option<&'a Path>,
    /// Holdings settings directory for `sectors.csv` / `sector_cache.json`.
    pub holdings_dir: Option<&'a Path>,
    /// Unix seconds.
    pub now: i64,
}

/// Prices the page needs: every holding, the exchange rates, the two indices and the `paper` positions.
pub(super) fn wanted(cfg: &WorkspaceConfig, paper: Vec<InstrumentId>) -> Vec<InstrumentId> {
    let mut ids: Vec<InstrumentId> = portfolio::declared_positions(cfg)
        .into_iter()
        .map(|p| p.instrument)
        .collect();
    let held = ids.iter().flat_map(InstrumentId::possible_currencies);
    let rates = FxRates::needed(held, cfg.currency);
    ids.extend(rates);
    ids.extend(
        INDICES
            .iter()
            .filter_map(|(symbol, ..)| symbol.parse().ok()),
    );
    ids.extend(paper);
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
    // Prices of an earlier moment are judged as of then, and the headline names it.
    let earlier = prices_at.filter(|t| offline || from.now - t > MAX_SILENCE_SECS);
    let at = earlier.unwrap_or(from.now);
    let as_of = earlier.map(|t| clock(t, from.now));

    let quotes: BTreeMap<&str, &Row> = rows.iter().map(|r| (r.id.as_str(), r)).collect();
    let row = |id: &InstrumentId| quotes.get(id.to_string().as_str()).copied();
    let day = |id: &InstrumentId, ts_ns: i64| {
        day(local_date(id, ts_ns), local_date(id, from.now * NS_PER_SEC))
    };
    let moves: Vec<IndexMove> = INDICES
        .iter()
        .filter_map(|(symbol, name, _)| {
            let id: InstrumentId = symbol.parse().ok()?;
            let row = row(&id)?;
            Some(IndexMove {
                name: (*name).to_string(),
                pct: change_pct(row.last?, row.prev?)?,
                day: day(&id, row.ts_ns?),
            })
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
                symbol: short(&held.id),
                currency: held.currency,
                qty: held.qty,
                // A cost typed in pence would read as a loss of 99%.
                cost: average_cost(position).filter(|_| {
                    let id = row(&position.instrument).and_then(Row::instrument);
                    let last = held.last.and_then(|p| Price::try_new(p).ok());
                    !id.is_some_and(|id| portfolio::cost_looks_small(position, &id, last))
                }),
                coin: position.instrument.is_crypto_pair(),
                price,
                index: index_of(&position.instrument, &moves),
            }
        })
        .collect();

    let earnings = stockwise_engine::EarningsCalendar::load_default();
    let held = positions.iter().filter(|p| !p.lots.is_empty());
    let held = facts.iter().zip(&report.holdings).zip(held);
    let mut shares: Vec<Share> = held
        .map(|((fact, held), position)| Share {
            held: Some(Own {
                qty: held.qty,
                value: held.value,
                gain: held.gain.filter(|_| fact.cost.is_some()),
                part: held.pct_of_total,
                cost: fact.cost,
            }),
            ..share(
                &position.instrument,
                held.currency,
                rows,
                from.now,
                &earnings,
            )
        })
        .collect();
    for id in &from.also {
        if shares.iter().all(|s| s.id != *id) {
            shares.push(share(
                id,
                id.quote_currency().ok(),
                rows,
                from.now,
                &earnings,
            ));
        }
    }

    let (rates, missing) = rates(&facts, rows, cfg.currency, at);
    let mut troubles = Vec::new();
    troubles.extend(
        from.config_error
            .clone()
            .map(|message| Trouble::Config { message }),
    );
    if offline {
        troubles.push(Trouble::Offline {
            since_secs: prices_at.map_or(0, |t| from.now - t),
        });
    }
    if !from.loading && !offline {
        troubles.extend(missing);
    }

    let state = match () {
        () if facts.is_empty() => State::FirstRun,
        () if from.loading && prices_at.is_none() => State::Loading,
        () if offline => State::Offline,
        () => State::Ready,
    };
    let mut changes = insights::changes(&facts, cfg.currency, &rates, as_of.as_deref());
    let paper = match &from.paper {
        Account::Open(paper) => paper.facts.as_slice(),
        _ => &[],
    };
    let mut attention = insights::attention(&facts, cfg.currency, &rates, &troubles, paper);
    match state {
        State::FirstRun => changes = first_run(&moves, cfg.currency),
        State::Loading => {
            changes.headline = match facts.len() {
                1 => "Getting the price of your holding.".into(),
                n => format!("Getting prices for your {n} holdings."),
            };
            changes.detail = String::new();
            for bar in changes.groups.iter_mut().flat_map(|g| &mut g.bars) {
                bar.why = "Waiting for its price.".into();
            }
            attention.retain(|i| i.id == "config");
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
    let held_values: Vec<(InstrumentId, Currency, Decimal)> = shares
        .iter()
        .filter_map(|s| {
            let value = s.held.as_ref()?.value?;
            let curr = s.currency?;
            (value > Decimal::ZERO).then(|| (s.id.clone(), curr, value))
        })
        .collect();
    let risk = (!held_values.is_empty()).then(|| {
        let report = crate::cli::holdings::risk::report_from_values(
            &held_values,
            cfg,
            from.vault,
            from.holdings_dir,
        );
        if !from.loading {
            for breach in &report.all_breaches {
                let id = format!(
                    "risk:{}:{}:{}",
                    breach.currency,
                    match breach.kind {
                        stockwise_engine::risk_radar::BreachKind::SingleHolding => "single",
                        stockwise_engine::risk_radar::BreachKind::Sector => "sector",
                        stockwise_engine::risk_radar::BreachKind::Top5 => "top5",
                    },
                    breach.subject
                );
                let detail = match breach.kind {
                    stockwise_engine::risk_radar::BreachKind::SingleHolding => {
                        "Configure `[portfolio_risk] max_single_holding_pct` in stockwise.toml or run `stockwise holdings risk`.".to_string()
                    }
                    stockwise_engine::risk_radar::BreachKind::Sector => {
                        "Configure `[portfolio_risk] max_sector_pct` or override sectors in `[sectors]` / `holdings/sectors.csv`.".to_string()
                    }
                    stockwise_engine::risk_radar::BreachKind::Top5 => {
                        "Configure `[portfolio_risk] top5_concentration_pct` in stockwise.toml or run `stockwise holdings risk`.".to_string()
                    }
                };
                attention.push(Insight {
                    id,
                    kind: insights::Kind::Limit,
                    fact: breach.message.clone(),
                    compare: format!("{} / {} cap", breach.actual_pct, breach.limit_pct),
                    age: "now".into(),
                    detail,
                });
            }
        }
        report
    });
    View {
        account: None,
        other_accounts: Vec::new(),
        state,
        prices_at,
        checked: clock(from.now, from.now),
        markets: markets(rows, from.now),
        next: next(state, &facts, test.as_ref()),
        changes,
        attention,
        paper: from.paper.clone(),
        test,
        broker: from.held.cloned(),
        source_notes: source_notes(rows).into_iter().map(String::from).collect(),
        groups: groups(&shares, cfg),
        total: report.total.map(|sum| (sum.currency, sum.value)),
        risk,
        upcoming_dividends: Vec::new(),
        shares,
    }
}

fn groups(shares: &[Share], cfg: &WorkspaceConfig) -> Vec<(String, Vec<InstrumentId>)> {
    let market = |share: &Share| match share.currency {
        _ if share.id.is_crypto_pair() => "Coins",
        Some(Currency::INR) => "India",
        Some(Currency::USD) => "United States",
        _ => "Other markets",
    };
    let held: Vec<&Share> = shares.iter().filter(|s| s.held.is_some()).collect();
    let mut markets: Vec<(String, Vec<InstrumentId>)> = Vec::new();
    for share in &held {
        let name = market(share);
        match markets.iter_mut().find(|(known, _)| known == name) {
            Some((_, ids)) => ids.push(share.id.clone()),
            None => markets.push((name.into(), vec![share.id.clone()])),
        }
    }
    if markets.len() < 2 {
        markets.clear();
    }
    let own = cfg.groups.iter().filter_map(|group| {
        let ids = held.iter().filter(|s| group.watch.contains(&s.id));
        let ids: Vec<InstrumentId> = ids.map(|s| s.id.clone()).collect();
        (!ids.is_empty()).then(|| (group.name.clone(), ids))
    });
    markets.extend(own);
    markets
}

/// The price of `id` and how it moved.
fn share(
    id: &InstrumentId,
    currency: Option<Currency>,
    rows: &[Row],
    now: i64,
    earnings: &stockwise_engine::EarningsCalendar,
) -> Share {
    let symbol = short(&id.to_string());
    let name = id.to_string();
    let row = rows.iter().find(|r| r.id == name);
    let last = row.and_then(|r| r.last);
    let day_pct = row.and_then(|r| change_pct(r.last?, r.prev?));
    let made = row.and_then(|r| r.ts_ns);
    let today = local_date(id, now * NS_PER_SEC);
    let earnings_badge = earnings.badge(id, today, stockwise_engine::DEFAULT_BADGE_DAYS);
    Share {
        number: 0,
        currency,
        held: None,
        last,
        movement: day_pct.zip(made).map(|(pct, ts_ns)| {
            insights::movement(&symbol, pct, &day(local_date(id, ts_ns), today))
        }),
        day_pct,
        made_on: last.and(made).map(|ts_ns| local_date(id, ts_ns)),
        age_secs: last
            .and(made)
            .map(|ts_ns| (now - ts_ns / NS_PER_SEC).max(0)),
        id: id.clone(),
        symbol,
        earnings_badge,
    }
}

/// What one unit cost on average. Lots bought and sold together have no such price.
fn average_cost(position: &Position) -> Option<Decimal> {
    let sold = |lot: &Lot| lot.qty.as_decimal().is_sign_negative();
    let mixed = position.lots.iter().any(sold) && !position.lots.iter().all(sold);
    position.avg_unit_cost().filter(|_| !mixed)
}

/// `18:42`, with the day when that was not today.
fn clock(at: i64, now: i64) -> String {
    let local = |secs| DateTime::from_timestamp(secs, 0).map(|t| t.with_timezone(&Local));
    match (local(at), local(now)) {
        (Some(at), Some(now)) if at.date_naive() == now.date_naive() => {
            at.format("%H:%M").to_string()
        }
        (Some(at), _) => at.format("%H:%M on %-d %b").to_string(),
        _ => "an unknown time".into(),
    }
}

fn day(made: NaiveDate, today: NaiveDate) -> Day {
    match (today - made).num_days() {
        ..=0 => Day::Today,
        1..=6 => Day::Earlier(made.format("on %A").to_string()),
        _ => Day::Earlier(made.format("on %-d %b").to_string()),
    }
}

fn index_of(id: &InstrumentId, moves: &[IndexMove]) -> Option<IndexMove> {
    let name = match id.quote_currency().ok()? {
        _ if id.is_crypto_pair() => return None,
        Currency::INR => "Nifty 50",
        Currency::USD if id.is_us_listing() => "S&P 500",
        _ => return None,
    };
    moves.iter().find(|m| m.name == name).cloned()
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
        match fx.convert(Decimal::ONE, from, base, now_ns, &mut used) {
            Some(rate) => {
                let made = used.iter().filter_map(|id| fx.quote(id)).map(|(_, ts)| ts);
                found.push(Rate {
                    from,
                    rate,
                    age_secs: made.min().map_or(0, |ts| (now_ns - ts).max(0) / NS_PER_SEC),
                });
            }
            None => missing.push(Trouble::NoRate {
                currency: from,
                why: rate_gap(&FxRates::needed([from], base), rows, now),
            }),
        }
    }
    (found, missing)
}

/// What is wrong with the first of `needed` that cannot be used.
fn rate_gap(needed: &[InstrumentId], rows: &[Row], now: i64) -> RateGap {
    for id in needed {
        let id = id.to_string();
        let row = rows.iter().find(|r| r.id == id && r.last.is_some());
        let Some((row, ts_ns)) = row.and_then(|r| Some((r, r.ts_ns?))) else {
            return RateGap::Never;
        };
        let made = now - ts_ns / NS_PER_SEC;
        let silent = now - row.fetched_at;
        if made > MAX_RATE_AGE_SECS {
            return RateGap::Old { secs: made };
        }
        if silent > MAX_SILENCE_SECS {
            return RateGap::Silent { secs: silent };
        }
    }
    RateGap::Never
}

/// Before there are holdings, the two markets stand in for them.
fn first_run(moves: &[IndexMove], base: Currency) -> Changes {
    let sentences: Vec<String> = moves
        .iter()
        .map(|m| movement(&format!("The {}", m.name), m.pct, &m.day))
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
        percents: String::new(),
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
    if let Some((pct, fact, last)) = largest_fall {
        let level = (last * dec!(0.95)).round_sf(3).unwrap_or(last).normalize();
        out.push(step(
            &format!(
                "Get told if {} falls {}5%",
                fact.symbol,
                if pct < Decimal::ZERO { "another " } else { "" }
            ),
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
            out.push(step(
                "Repeat the last test with a larger size",
                fact.larger.clone(),
            ));
        } else if fact.pbo.is_none() && fact.no_trades.is_none() {
            out.push(step("Check the last test for luck", fact.command.clone()));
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
