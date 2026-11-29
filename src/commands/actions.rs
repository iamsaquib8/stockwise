//! Where the rule-based actions of [`crate::action`] meet the commands:
//! `portfolio review`, the holding context behind `verdict` / `deep` / a bare
//! symbol, the Action column of `portfolio` and `checkup`, and `picks`.
//!
//! Nothing here decides an action: it gathers the inputs and calls
//! [`crate::action::decide`].

use super::*;
use crate::action::{self, Action, HoldingContext, Horizon, Kind};
use crate::api::Quote;
use crate::notes::NoteStore;
use crate::portfolio as pf;
use crate::research::Series;
use chrono::NaiveDate;
use futures_util::StreamExt;

/// Price-chart requests at a time while reviewing holdings.
const CHART_CONCURRENCY: usize = 6;

/// The user's notes (thesis limits). Only a missing notes file is an empty
/// store: one that cannot be read or is not valid JSON is an error, so no
/// action is decided as if the saved limits did not exist. Reading never
/// creates the data directory.
fn notes() -> Result<NoteStore> {
    crate::store::load_from(&crate::store::data_dir_location()?.join(crate::notes::FILE))
}

/// The action shown in place of a holding's when the notes file could not be
/// read: no call, with the reason, rather than one that skips the thesis
/// limits.
fn notes_unreadable(currency: &str, e: &anyhow::Error) -> Action {
    let mut a = Action::undecided(currency);
    a.held = true;
    a.reasons = vec![notes_problem(e)];
    a
}

/// The warning for an unreadable notes file.
fn notes_problem(e: &anyhow::Error) -> String {
    format!("Notes file could not be read ({e}); thesis limits unknown, so no call")
}

/// The next lot of `h` to turn long-term after `today`, under the tax rules
/// of the investor's residence: days, date and the tax that waiting saves
/// (short-term minus long-term rate on the lot's gain, quote currency).
fn next_long_term(
    h: &pf::Holding,
    price: f64,
    currency: Option<&str>,
    market: Market,
    today: NaiveDate,
) -> Option<(i64, NaiveDate, Option<f64>)> {
    let home = super::portfolio_analyze::residence(market);
    let (country, rule) = super::portfolio_analyze::term_rule(home, &h.symbol, currency, None);
    let default = country.and_then(|c| c.long_term_months());
    let mut best: Option<(i64, NaiveDate, Option<f64>)> = None;
    for lot in h.lots.iter().filter(|l| !l.date_estimated) {
        let Ok(bought) = NaiveDate::parse_from_str(&lot.date, "%Y-%m-%d") else {
            continue;
        };
        let Some(months) = rule.months_for(default, bought) else {
            continue;
        };
        let Some(on) = crate::sellpreview::long_term_from(bought, months) else {
            continue;
        };
        if on <= today || best.is_some_and(|(_, d, _)| d <= on) {
            continue;
        }
        let diff_minor =
            crate::tax::paise::from_rupees(price) - crate::tax::paise::from_rupees(lot.price);
        let gain_minor = crate::tax::paise::times(diff_minor, lot.qty).max(0);
        let saves = country.map(|c| {
            let saved_minor =
                crate::tax::paise::times(gain_minor, (c.st_rate() - c.lt_rate()) / 100.0);
            crate::tax::paise::to_rupees(saved_minor)
        });
        best = Some(((on - today).num_days(), on, saves));
    }
    best
}

/// The holding context for `r` in the active portfolio, or `None` when it
/// is not held. See [`holding_context_in`].
pub(crate) fn holding_context_for(
    r: &crate::research::Research,
    market: Market,
) -> Result<Option<HoldingContext>> {
    holding_context_in(&Portfolio::load()?, notes, r, market)
}

/// The holding context for `r` in `portfolio`, or `None` when it is not
/// held. `notes` is read only for a holding; its error is returned. Weight
/// is left unknown: the single-stock views do not value the whole portfolio
/// (`portfolio review` does).
pub(crate) fn holding_context_in(
    portfolio: &Portfolio,
    notes: impl FnOnce() -> Result<NoteStore>,
    r: &crate::research::Research,
    market: Market,
) -> Result<Option<HoldingContext>> {
    let Some(h) = portfolio.holding(&r.symbol) else {
        return Ok(None);
    };
    if h.shares <= 0.0 {
        return Ok(None);
    }
    let notes = notes()?;
    let today = chrono::Local::now().date_naive();
    let pe = r.fin.trailing_pe.or(r.quote.trailing_pe);
    let currency = r.currency.as_deref();
    Ok(Some(HoldingContext {
        shares: h.shares,
        avg_cost: h.avg_cost,
        weight_pct: None,
        lookthrough_weight_pct: None,
        target_weight_pct: portfolio.targets.get(&h.symbol).copied(),
        thesis_breaches: action::thesis_breaches(notes.get(&r.symbol), pe, r.fin.roe, None),
        next_long_term: r
            .price()
            .and_then(|p| next_long_term(h, p, currency, market, today)),
    }))
}

/// Re-decide a verdict's action as a holding when the active portfolio has
/// the stock.
pub(crate) fn apply_holding(
    v: &mut crate::verdict::DecisionVerdict,
    r: &crate::research::Research,
    market: Market,
) {
    if cfg!(test) {
        return;
    }
    let held = holding_context_for(r, market);
    set_holding_or_unknown(v, r, &crate::config::effective_profile(), held);
}

/// [`apply_holding`] against a given portfolio and notes (the MCP caller's
/// workspace) instead of the active ones. A portfolio that could not be
/// read makes the action a no call that says so, as unreadable notes do.
pub(crate) fn apply_holding_in(
    v: &mut crate::verdict::DecisionVerdict,
    r: &crate::research::Research,
    market: Market,
    profile: &crate::config::EffectiveProfile,
    portfolio: Result<&Portfolio, &anyhow::Error>,
    notes: impl FnOnce() -> Result<NoteStore>,
) {
    let held = match portfolio {
        Ok(p) => holding_context_in(p, notes, r, market),
        Err(e) => Err(anyhow::anyhow!("{e:#}")),
    };
    set_holding_or_unknown(v, r, profile, held);
}

/// Decide `v`'s action as a holding, or, when the portfolio or notes could
/// not be read, make it a no call that says so.
fn set_holding_or_unknown(
    v: &mut crate::verdict::DecisionVerdict,
    r: &crate::research::Research,
    profile: &crate::config::EffectiveProfile,
    held: Result<Option<HoldingContext>>,
) {
    match held {
        Ok(Some(h)) => crate::verdict::set_holding(v, r, profile, h),
        Ok(None) => {}
        Err(e) => {
            let msg = format!("Portfolio or notes could not be read ({e}); holding status unknown");
            let mut no = Action::undecided(&v.currency);
            no.horizon = v.action.horizon;
            no.coverage = v.action.coverage;
            no.reasons = vec![msg.clone()];
            v.action = no;
            v.profile_notes.push(msg);
        }
    }
}

/// Structured quote-only action for a holding or watched stock (`today`,
/// `hot`, the digest and the Telegram bot). `notes` is read only for a
/// holding; when it could not be loaded, a holding gets a no call that says
/// so instead of an action that skips the thesis limits.
pub(crate) fn row_action(
    q: &Quote,
    h: Option<&pf::Holding>,
    weight_pct: Option<f64>,
    target_weight_pct: Option<f64>,
    notes: Result<&NoteStore, &anyhow::Error>,
    profile: &crate::config::EffectiveProfile,
    today: NaiveDate,
) -> Action {
    match (h, notes) {
        (Some(h), Ok(notes)) => {
            quick_holding_action(q, h, weight_pct, target_weight_pct, notes, profile, today)
        }
        (Some(_), Err(e)) => notes_unreadable(q.currency.as_deref().unwrap_or_default(), e),
        (None, _) => unheld_action(q, profile, today),
    }
}

/// Quote-only action for a stock not held. Reads no notes.
pub(crate) fn unheld_action(
    q: &Quote,
    profile: &crate::config::EffectiveProfile,
    today: NaiveDate,
) -> Action {
    // One clock reading; scored as of the last completed session.
    let now = chrono::Utc::now();
    let bars = cached_daily_bars(q, now);
    let i =
        action::completed_quote_inputs(q, &bars, Horizon::Long, today, now).with_profile(profile);
    action::decide(&i)
}

/// Daily bars `cache.db` already holds for the quote's symbol (saved by an
/// earlier `portfolio review`, `history` or the worker), so the quick Action
/// column applies the same ATR, 20-day-high and liquidity rules as `portfolio
/// review` instead of the 200-day average alone. Completed sessions only:
/// today's bar counts once the exchange has closed and the bar is the final
/// one (its close matches the quote's). Empty, so quote-only rules apply,
/// when fewer than 30 bars are cached, the newest is over 10 days old, the
/// quote is more than 25% away from the last cached close, or two cached
/// closes are a split apart (bars stored before and after a split are on
/// different bases and would fake an EXIT).
/// `q` is the quote as fetched: its price, live or not, only checks that the
/// cache is on the same basis; the decision price comes later.
pub(crate) fn cached_daily_bars(q: &Quote, now: chrono::DateTime<chrono::Utc>) -> Series {
    let Some(symbol) = q.symbol.as_deref() else {
        return Series::default();
    };
    let from = (now - chrono::Duration::days(420)).timestamp();
    let Some(bars) = crate::db::with_db(|db| db.get_bars(symbol, "1d", from, now.timestamp()))
    else {
        return Series::default();
    };
    let basis = QuoteBasis {
        price: q.regular_market_price,
        prev_close: q.regular_market_previous_close,
        sma50: q.fifty_day_average,
        sma200: q.two_hundred_day_average,
    };
    daily_series(symbol, &bars, basis, now)
}

/// What the quote says about the current share basis: its last price and
/// previous close (closes of the last two sessions, on today's basis) and
/// its own 50- and 200-day averages.
#[derive(Clone, Copy, Default)]
struct QuoteBasis {
    price: Option<f64>,
    prev_close: Option<f64>,
    sma50: Option<f64>,
    sma200: Option<f64>,
}

/// Largest gap between an average of the cached closes and the quote's own,
/// for the cache to count as on the quote's basis.
const AVERAGE_TOLERANCE: f64 = 0.03;

fn daily_series(
    symbol: &str,
    bars: &[crate::db::Bar],
    basis: QuoteBasis,
    now: chrono::DateTime<chrono::Utc>,
) -> Series {
    let price = basis.price;
    let mut s = Series::default();
    for b in bars {
        let Some(d) = chrono::DateTime::from_timestamp(b.ts, 0).map(|t| t.date_naive()) else {
            continue;
        };
        if !(b.close > 0.0 && b.high > 0.0 && b.low > 0.0) {
            continue;
        }
        s.dates.push(d);
        s.open.push(b.open);
        s.high.push(b.high);
        s.low.push(b.low);
        s.close.push(b.close);
        s.volume.push(b.volume);
    }
    // Sessions before today only: the cache writer never stores today's bar
    // (the quote gives today's close), so a today bar is not a final one.
    let market = crate::alerts::alert_market(symbol);
    let today = match market {
        Some(m) => crate::clock::session_date(m, now),
        None => now.date_naive(),
    };
    let keep = s.dates.iter().take_while(|d| **d < today).count();
    for v in [
        &mut s.open,
        &mut s.high,
        &mut s.low,
        &mut s.close,
        &mut s.volume,
    ] {
        v.truncate(keep);
    }
    s.dates.truncate(keep);
    // The newest cached bar must be the last session before today, the one
    // whose close the quote gives: a cache a session or more behind cannot
    // show its basis, whatever its closes happen to equal.
    let last_session = match market {
        Some(m) => (1..=14)
            .map(|k| today - chrono::Duration::days(k))
            .find(|d| crate::clock::hours(m, *d).is_some()),
        None => Some(today - chrono::Duration::days(1)),
    };
    let fresh = s.dates.last().copied() == last_session && last_session.is_some();
    // Proof the cache is on the quote's basis: its newest close (the last
    // session before today) is that session's close in the quote, to 0.01%.
    // Once today's session has opened that is the previous close; before it
    // opens (or on a day with no session) it is the last price. A live price
    // is never compared, so it cannot match an old-basis close by chance. A
    // whole cache on an older basis (a bonus it never saw, even 1:40) fails,
    // and so does a cache that is a session or more behind.
    let opened = match market {
        Some(m) => {
            crate::clock::hours(m, today).is_some_and(|h| now >= crate::clock::at(m, today, h.open))
        }
        None => true,
    };
    let last_session_close = if opened { basis.prev_close } else { price };
    let same_session = matches!(
        (last_session_close, s.close.last()),
        (Some(q), Some(c)) if q > 0.0 && (q / c - 1.0).abs() <= 0.0001
    );
    // Same mark of an unadjusted split as `providers::adjust::split_like_jump`.
    let no_jump = s
        .close
        .windows(2)
        .all(|w| (0.55..=1.8).contains(&(w[1] / w[0])));
    // Any split ratio (3:2, a 1:4 bonus) is caught by comparing averages of the
    // cached closes with the quote's own, which are on the quote's basis. At
    // least one must be checkable and every checkable one must agree.
    let mean = |k: usize| {
        (s.close.len() >= k).then(|| s.close[s.close.len() - k..].iter().sum::<f64>() / k as f64)
    };
    let checks: Vec<bool> = [(50, basis.sma50), (200, basis.sma200)]
        .into_iter()
        .filter_map(|(k, theirs)| {
            let theirs = theirs.filter(|v| v.is_finite() && *v > 0.0)?;
            Some((mean(k)? / theirs - 1.0).abs() <= AVERAGE_TOLERANCE)
        })
        .collect();
    let one_basis = no_jump && !checks.is_empty() && checks.iter().all(|ok| *ok);
    if s.close.len() < 30 || !fresh || !same_session || !one_basis {
        return Series::default();
    }
    s
}

/// Compact one-line summary of an [`Action`] that retains its invalidation
/// price for `BUY`, `ADD`, `HOLD` and `TRIM` alongside its reasons.
pub(crate) fn format_action_line(a: &Action) -> String {
    if a.kind == Kind::NoCall {
        return a.headline().trim_start_matches("ACTION: ").to_string();
    }
    let level = a
        .invalidation_price
        .map(|p| {
            format!(
                " (invalid below {}{p:.2})",
                crate::market::currency_symbol(Some(&a.currency))
            )
        })
        .unwrap_or_default();
    let reasons = a.reasons.join("; ");
    if reasons.is_empty() {
        format!("{}{level}", a.label)
    } else {
        format!("{}{level} — {reasons}", a.label)
    }
}

/// The one-line action `today`, `hot`, the digest and the Telegram bot show:
/// the quote-only rules (see [`quick_holding_action`]) for a holding, or for
/// a watched stock not held, including the invalidation level when present.
pub(crate) fn action_line(
    q: &Quote,
    h: Option<&pf::Holding>,
    weight_pct: Option<f64>,
    target_weight_pct: Option<f64>,
    notes: &NoteStore,
    profile: &crate::config::EffectiveProfile,
    today: NaiveDate,
) -> String {
    let a = row_action(
        q,
        h,
        weight_pct,
        target_weight_pct,
        Ok(notes),
        profile,
        today,
    );
    format_action_line(&a)
}

/// The user's notes (thesis limits), for callers outside this module. Only
/// a missing file is an empty store.
pub(crate) fn load_notes() -> Result<NoteStore> {
    notes()
}

/// A quick action for a holding from its quote and the daily bars already in
/// the cache (see [`cached_daily_bars`]); with none cached, quote-only (the
/// 50- and 200-day averages come from the quote and there is no ATR). For the
/// Action column of `portfolio` and `checkup`; `portfolio review` fetches
/// the history for the full rules.
pub(crate) fn quick_holding_action(
    q: &Quote,
    h: &pf::Holding,
    weight_pct: Option<f64>,
    target_weight_pct: Option<f64>,
    notes: &NoteStore,
    profile: &crate::config::EffectiveProfile,
    today: NaiveDate,
) -> Action {
    // One clock reading; scored as of the last completed session.
    let now = chrono::Utc::now();
    let bars = cached_daily_bars(q, now);
    let mut i =
        action::completed_quote_inputs(q, &bars, Horizon::Long, today, now).with_profile(profile);
    i.holding = Some(HoldingContext {
        shares: h.shares,
        avg_cost: h.avg_cost,
        weight_pct,
        target_weight_pct,
        thesis_breaches: action::thesis_breaches(
            notes.get(&h.symbol),
            q.trailing_pe,
            q.return_on_equity,
            weight_pct,
        ),
        ..Default::default()
    });
    action::decide(&i)
}

/// Fundamentals for the listed stocks among the holdings: the bulk quote
/// carries no ROE, margins, debt or sector, so each stock's quote is
/// completed (`quoteSummary`, then the exchange and keyed fallbacks) before
/// the rules read it. By symbol; funds, SGBs and failed lookups are absent.
pub(crate) async fn enriched_quotes(
    client: &YahooClient,
    portfolio: &Portfolio,
    val: &super::portfolio::Valuation,
) -> std::collections::HashMap<String, Quote> {
    if cfg!(test) {
        return Default::default();
    }
    let todo: Vec<Quote> = portfolio
        .holdings
        .iter()
        .filter(|h| !crate::offmarket::is_off_market(&h.symbol))
        .filter_map(|h| val.quote(&h.symbol).cloned())
        .filter(|q| {
            q.quote_type
                .as_deref()
                .is_none_or(|t| t.eq_ignore_ascii_case("EQUITY"))
        })
        .collect();
    enrich_quotes(client, todo).await
}

/// Complete listed stocks' quotes (`quoteSummary`, then the exchange and
/// keyed fallbacks) so the action rules can read fundamentals. By symbol;
/// funds, ETFs and indices are left out.
pub(crate) async fn enrich_quotes(
    client: &YahooClient,
    quotes: Vec<Quote>,
) -> std::collections::HashMap<String, Quote> {
    if cfg!(test) {
        return Default::default();
    }
    let todo: Vec<Quote> = quotes
        .into_iter()
        .filter(|q| {
            q.quote_type
                .as_deref()
                .is_none_or(|t| t.eq_ignore_ascii_case("EQUITY"))
        })
        .collect();
    futures_util::stream::iter(todo.into_iter().map(|mut q| async move {
        let mut meta = crate::provenance::Meta::default();
        crate::research::enrich_quote_with(client, &mut q, false, &mut meta).await;
        let m = q.meta.get_or_insert_with(Default::default);
        m.merge(&meta);
        (q.symbol.clone().unwrap_or_default(), q)
    }))
    .buffered(CHART_CONCURRENCY)
    .collect::<Vec<_>>()
    .await
    .into_iter()
    .collect()
}

/// Quick actions for every holding of `portfolio` valued by `val`, by
/// symbol, reading `enriched` quotes where there are some. Off-market funds
/// and SGBs get NO CALL.
pub(crate) fn quick_actions(
    portfolio: &Portfolio,
    val: &super::portfolio::Valuation,
    enriched: &std::collections::HashMap<String, Quote>,
) -> std::collections::HashMap<String, Action> {
    let profile = crate::config::effective_profile();
    let notes = notes();
    let today = chrono::Local::now().date_naive();
    let totals = val.totals(portfolio);
    let complete = totals.unpriced.is_empty() && totals.unconverted.is_empty();
    portfolio
        .holdings
        .iter()
        .map(|h| {
            let weight = complete
                .then(|| {
                    val.price(&h.symbol)
                        .and_then(|p| val.to_base(&h.symbol, h.shares * p))
                        .filter(|_| totals.value > 0.0)
                        .map(|v| v / totals.value * 100.0)
                })
                .flatten();
            let notes = match &notes {
                Ok(n) => n,
                Err(e) => {
                    let currency = val
                        .currency(&h.symbol)
                        .unwrap_or_else(|| val.base().to_string());
                    return (h.symbol.clone(), notes_unreadable(&currency, e));
                }
            };
            let a = match enriched.get(&h.symbol).or_else(|| val.quote(&h.symbol)) {
                Some(q) => quick_holding_action(
                    q,
                    h,
                    weight,
                    portfolio.targets.get(&h.symbol).copied(),
                    notes,
                    &profile,
                    today,
                ),
                None => {
                    let currency = val
                        .currency(&h.symbol)
                        .unwrap_or_else(|| val.base().to_string());
                    let mut i =
                        action::Inputs::new(&h.symbol, &currency, today).with_profile(&profile);
                    i.is_stock = crate::market::AssetClass::of(&h.symbol)
                        == crate::market::AssetClass::Stock
                        && !crate::offmarket::is_fund(&h.symbol)
                        && !crate::offmarket::is_sgb(&h.symbol);
                    i.holding = Some(HoldingContext {
                        shares: h.shares,
                        avg_cost: h.avg_cost,
                        weight_pct: weight,
                        target_weight_pct: portfolio.targets.get(&h.symbol).copied(),
                        ..Default::default()
                    });
                    action::decide(&i)
                }
            };
            (h.symbol.clone(), a)
        })
        .collect()
}

/// One holding in `portfolio review`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ReviewRow {
    pub(crate) symbol: String,
    pub(crate) name: Option<String>,
    pub(crate) shares: f64,
    pub(crate) price: Option<f64>,
    pub(crate) currency: Option<String>,
    pub(crate) weight_pct: Option<f64>,
    pub(crate) pnl_pct: Option<f64>,
    pub(crate) action: Action,
}

/// How many holdings got each action.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub(crate) struct ReviewCounts {
    pub(crate) exit: usize,
    pub(crate) trim: usize,
    pub(crate) add: usize,
    pub(crate) hold: usize,
    pub(crate) no_call: usize,
}

/// `portfolio review --json`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Review {
    pub(crate) horizon: Horizon,
    pub(crate) base_currency: String,
    pub(crate) value: f64,
    pub(crate) counts: ReviewCounts,
    /// EXIT, TRIM, ADD, HOLD, then NO CALL; largest weight first within each.
    pub(crate) holdings: Vec<ReviewRow>,
    pub(crate) warnings: Vec<String>,
    pub(crate) methodology: &'static str,
    pub(crate) disclaimer: &'static str,
}

/// [`review`] for the MCP tool.
pub(crate) async fn portfolio_review_report(
    src: &impl views::DataSource,
    client: Option<&YahooClient>,
    market: Market,
    base: Option<&str>,
    horizon: Horizon,
) -> Result<Review> {
    review(src, client, market, base, horizon).await
}

/// Review every holding of the active portfolio with the full rules: a
/// year of daily bars, the long-term score, weight, look-through weight
/// (with a client), notes, targets and the next long-term date.
pub(crate) async fn review(
    src: &impl views::DataSource,
    client: Option<&YahooClient>,
    market: Market,
    base: Option<&str>,
    horizon: Horizon,
) -> Result<Review> {
    // One clock reading before any quote or chart is fetched: a quote seen
    // after it can never pass for a close that came before it.
    let now = chrono::Utc::now();
    let g = super::portfolio_analyze::gather_inputs(src, client, market, base, true).await?;
    let report = super::portfolio_analyze::analysis_report(&g, market);
    let a = &report.analysis;
    let profile = crate::config::effective_profile();
    let notes = notes()?;
    let today = chrono::Local::now().date_naive();

    // What funds and ETFs hold of the same companies.
    let mut lookthrough = std::collections::HashMap::new();
    if let Some(c) = client
        && !cfg!(test)
    {
        let (x, _, _) =
            super::portfolio::build_xray(c, &g.portfolio, &g.val, market, pf::active()).await;
        for e in x.effective_holdings.iter().filter(|e| e.fund_value > 0.0) {
            lookthrough.insert(
                crate::xray::canonical_ticker(&e.symbol),
                e.effective_weight_pct,
            );
        }
    }

    let enriched = match client {
        Some(c) => enriched_quotes(c, &g.portfolio, &g.val).await,
        None => Default::default(),
    };
    let stocks: Vec<String> = a
        .positions
        .iter()
        .filter(|p| g.val.quote(&p.symbol).is_some())
        .map(|p| p.symbol.clone())
        .collect();
    let bars: std::collections::HashMap<String, (Series, Option<NaiveDate>)> =
        futures_util::stream::iter(stocks.into_iter().map(|sym| async move {
            let series = src
                .chart(&sym, "1y", "1d")
                .await
                .map(|c| Series::from_chart(&c))
                .unwrap_or_default();
            let next = src.next_results(&sym, today).await;
            (sym, (series, next))
        }))
        .buffered(CHART_CONCURRENCY)
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect();

    let complete_portfolio = a.left_out.is_empty();
    let mut rows = Vec::new();
    for p in &a.positions {
        let Some(h) = g.portfolio.holding(&p.symbol) else {
            continue;
        };
        let q = enriched.get(&p.symbol).or_else(|| g.val.quote(&p.symbol));
        let currency = p.currency.clone();
        let weight_pct = complete_portfolio.then_some(p.weight_pct).flatten();
        let action = match q {
            None => {
                let mut i =
                    action::Inputs::new(&p.symbol, currency.as_deref().unwrap_or("USD"), today)
                        .with_profile(&profile);
                i.horizon = horizon;
                i.is_stock = crate::market::AssetClass::of(&p.symbol)
                    == crate::market::AssetClass::Stock
                    && !crate::offmarket::is_fund(&p.symbol)
                    && !crate::offmarket::is_sgb(&p.symbol);
                i.holding = Some(HoldingContext {
                    shares: h.shares,
                    avg_cost: h.avg_cost,
                    weight_pct,
                    target_weight_pct: g.portfolio.targets.get(&p.symbol).copied(),
                    ..Default::default()
                });
                action::decide(&i)
            }
            Some(q) => {
                let (series, next) = bars.get(&p.symbol).cloned().unwrap_or_default();
                // Scored as of the last completed session at the review's
                // clock reading.
                let mut i = action::completed_quote_inputs(q, &series, horizon, today, now)
                    .with_profile(&profile);
                i.next_earnings = next;
                let to_base = g.val.to_base(&p.symbol, 1.0).filter(|r| *r > 0.0);
                i.portfolio_value = complete_portfolio
                    .then(|| to_base.map(|r| a.value / r))
                    .flatten();
                i.holding = Some(HoldingContext {
                    shares: h.shares,
                    avg_cost: h.avg_cost,
                    weight_pct,
                    lookthrough_weight_pct: complete_portfolio
                        .then(|| {
                            lookthrough
                                .get(&crate::xray::canonical_ticker(&p.symbol))
                                .copied()
                        })
                        .flatten(),
                    target_weight_pct: g.portfolio.targets.get(&p.symbol).copied(),
                    thesis_breaches: action::thesis_breaches(
                        notes.get(&p.symbol),
                        q.trailing_pe,
                        q.return_on_equity,
                        weight_pct,
                    ),
                    next_long_term: q
                        .regular_market_price
                        .and_then(|pr| next_long_term(h, pr, currency.as_deref(), market, today)),
                });
                action::decide(&i)
            }
        };
        rows.push(ReviewRow {
            symbol: p.symbol.clone(),
            name: p.name.clone(),
            shares: p.shares,
            price: p.value.map(|v| v / p.shares.max(f64::MIN_POSITIVE)),
            currency,
            weight_pct: p.weight_pct.map(|w| round(w, 2)),
            pnl_pct: p.pnl_pct.map(|v| round(v, 2)),
            action,
        });
    }
    sort_review(&mut rows);
    let mut counts = ReviewCounts::default();
    for r in &rows {
        match r.action.kind {
            Kind::Exit => counts.exit += 1,
            Kind::Trim => counts.trim += 1,
            Kind::Add => counts.add += 1,
            Kind::Hold => counts.hold += 1,
            _ => counts.no_call += 1,
        }
    }
    Ok(Review {
        horizon,
        base_currency: a.base_currency.clone(),
        value: round(a.value, 2),
        counts,
        holdings: rows,
        warnings: report.warnings.clone(),
        methodology: action::METHODOLOGY,
        disclaimer: action::DISCLAIMER,
    })
}

/// EXIT, TRIM, ADD, HOLD, NO CALL; the larger weight first within a kind.
fn sort_review(rows: &mut [ReviewRow]) {
    rows.sort_by(|a, b| {
        a.action
            .kind
            .review_rank()
            .cmp(&b.action.kind.review_rank())
            .then(
                b.weight_pct
                    .unwrap_or(0.0)
                    .total_cmp(&a.weight_pct.unwrap_or(0.0)),
            )
            .then(a.symbol.cmp(&b.symbol))
    });
}

/// The text of `portfolio review`.
pub(crate) fn render_review(r: &Review) -> String {
    let mut o = String::new();
    let c = &r.counts;
    o.push_str(&format!(
        "  {} exit · {} trim · {} add · {} hold · {} no call   ({} horizon, methodology {})\n\n",
        c.exit,
        c.trim,
        c.add,
        c.hold,
        c.no_call,
        r.horizon.as_str(),
        r.methodology
    ));
    for row in &r.holdings {
        let weight = row
            .weight_pct
            .map_or(String::new(), |w| format!("  {w:.1}% of portfolio"));
        let pnl = row
            .pnl_pct
            .map_or(String::new(), |p| format!("  P&L {p:+.1}%"));
        let name = row.name.as_deref().unwrap_or_default();
        o.push_str(&format!(
            "  {}  {}{weight}{pnl}\n",
            row.symbol.bold(),
            name.dimmed()
        ));
        let block = crate::verdict::render_action(&row.action);
        for line in block.lines() {
            // The disclaimer is printed once, at the end.
            if line.trim_start().starts_with("Methodology") {
                continue;
            }
            o.push_str("  ");
            o.push_str(line);
            o.push('\n');
        }
        o.push('\n');
    }
    for w in &r.warnings {
        o.push_str(&format!("  {} {w}\n", "!".yellow()));
    }
    o.push_str(&format!("  {}\n", r.disclaimer.dimmed().italic()));
    o
}

/// `stockwise portfolio review`.
pub async fn cmd_portfolio_review(
    market: Market,
    base: Option<&str>,
    horizon: Horizon,
    fmt: Format,
) -> Result<()> {
    let portfolio = Portfolio::load()?;
    if portfolio.holdings.is_empty() {
        bail!("{}", t(Msg::PortfolioEmpty));
    }
    let client = YahooClient::new().await?;
    let src = views::LiveSource::new();
    if fmt.is_table() {
        eprintln!(
            "  {} Reviewing {} holdings (prices, a year of daily bars, look-through)...",
            "⟳".yellow(),
            portfolio.holdings.len()
        );
    }
    let r = review(&src, Some(&client), market, base, horizon).await?;
    match fmt {
        Format::Json => output::print_json(&r),
        Format::Csv => output::print_csv(&review_csv(&r)),
        Format::Table => {
            print_header(&format!("Portfolio review ({} horizon)", horizon.as_str()));
            print!("{}", render_review(&r));
            Ok(())
        }
    }
}

/// One `portfolio review --csv` row.
#[derive(Debug, Serialize)]
pub(crate) struct ReviewCsv {
    symbol: String,
    action: &'static str,
    confidence: &'static str,
    weight_pct: Option<f64>,
    pnl_pct: Option<f64>,
    invalidation_price: Option<f64>,
    review_by: Option<String>,
    size_shares: Option<f64>,
    reasons: String,
    tax_note: Option<String>,
    disclaimer: &'static str,
}

impl CsvRow for ReviewCsv {
    const COLUMNS: &'static [&'static str] = &[
        "symbol",
        "action",
        "confidence",
        "weight_pct",
        "pnl_pct",
        "invalidation_price",
        "review_by",
        "size_shares",
        "reasons",
        "tax_note",
        "disclaimer",
    ];
}

fn review_csv(r: &Review) -> Vec<ReviewCsv> {
    r.holdings
        .iter()
        .map(|row| ReviewCsv {
            symbol: row.symbol.clone(),
            action: row.action.label,
            confidence: row.action.confidence.label(),
            weight_pct: row.weight_pct,
            pnl_pct: row.pnl_pct,
            invalidation_price: row.action.invalidation_price,
            review_by: row.action.review_by.clone(),
            size_shares: row.action.size_hint.as_ref().and_then(|s| s.shares),
            reasons: row.action.reasons.join("; "),
            tax_note: row.action.tax_note.clone(),
            disclaimer: row.action.disclaimer,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action::testing::assert_action_well_formed;

    #[test]
    fn cached_bars_are_used_only_when_fresh_and_consistent() {
        // 2026-11-27 is an NSE trading day; bars are stamped 09:30 IST.
        let today = NaiveDate::from_ymd_opt(2026, 11, 27).unwrap();
        let ist = |h: u32, m: u32| {
            crate::clock::at(
                crate::market::Market::In,
                today,
                chrono::NaiveTime::from_hms_opt(h, m, 0).unwrap(),
            )
        };
        let bar = |days_ago: i64, close: f64| crate::db::Bar {
            ts: (today - chrono::Duration::days(days_ago))
                .and_hms_opt(4, 0, 0)
                .unwrap()
                .and_utc()
                .timestamp(),
            open: close,
            high: close + 1.0,
            low: close - 1.0,
            close,
            volume: 1000.0,
        };
        // The quote: live 101 at 11:00, previous close 100, 50-day average 100.
        let quote = |price: f64, prev: f64| QuoteBasis {
            price: Some(price),
            prev_close: Some(prev),
            sma50: Some(100.0),
            sma200: None,
        };
        // 60 sessions up to yesterday (close 100), plus a bar for today.
        let mut bars: Vec<_> = (1..=60).rev().map(|d| bar(d, 100.0)).collect();
        bars.push(bar(0, 90.0));
        // 11:00 IST: today's bar is still trading and is left out; yesterday's
        // close is the quote's previous close.
        let s = daily_series("TCS.NS", &bars, quote(101.0, 100.0), ist(11, 0));
        assert_eq!(s.close.len(), 60);
        assert_eq!(s.dates.last(), Some(&(today - chrono::Duration::days(1))));
        // 16:00 IST: today's bar is never a cached final one; yesterday's
        // close is still the quote's previous close.
        let s = daily_series("TCS.NS", &bars, quote(90.0, 100.0), ist(16, 0));
        assert_eq!(s.close.len(), 60);
        // 08:00 IST, before the open: the last price is yesterday's close.
        let s = daily_series("TCS.NS", &bars, quote(100.0, 98.0), ist(8, 0));
        assert_eq!(s.close.len(), 60);
        // A split the cache has not seen: quote 20, cache 100. Not used.
        assert!(
            daily_series("TCS.NS", &bars, quote(20.0, 20.5), ist(11, 0))
                .close
                .is_empty()
        );
        // Closes on two bases (200 then 100 after a 2:1 split) are never mixed.
        let mut mixed: Vec<_> = (31..=60).rev().map(|d| bar(d, 200.0)).collect();
        mixed.extend((1..=30).rev().map(|d| bar(d, 100.0)));
        assert!(
            daily_series("TCS.NS", &mixed, quote(101.0, 100.0), ist(11, 0))
                .close
                .is_empty()
        );
        // A 3:2 split: closes 150 then 100 (a 0.67 step).
        let mut three_two: Vec<_> = (11..=60).rev().map(|d| bar(d, 150.0)).collect();
        three_two.extend((1..=10).rev().map(|d| bar(d, 100.0)));
        assert!(
            daily_series("TCS.NS", &three_two, quote(101.0, 100.0), ist(11, 0))
                .close
                .is_empty()
        );
        // A whole cache on the basis before a 1:40 bonus (102.50, one basis,
        // averages within 3%) left by a stale write: not the quote's basis.
        let stale: Vec<_> = (1..=60).rev().map(|d| bar(d, 102.5)).collect();
        assert!(
            daily_series("TCS.NS", &stale, quote(101.0, 100.0), ist(11, 0))
                .close
                .is_empty()
        );
        // While trading, a live price equal to an old-basis close proves
        // nothing: the previous close (100) decides, so the stale 102.50
        // cache is refused even when the live price is 102.50.
        assert!(
            daily_series("TCS.NS", &stale, quote(102.5, 100.0), ist(11, 0))
                .close
                .is_empty()
        );
        // With no previous close after the open, the basis cannot be shown:
        // a live price equal to the cached close is not evidence.
        let no_prev = QuoteBasis {
            prev_close: None,
            ..quote(100.0, 100.0)
        };
        assert!(
            daily_series("TCS.NS", &bars, no_prev, ist(11, 0))
                .close
                .is_empty()
        );
        // One session behind after a 1:40 bonus: 60 old closes at 102.50 end
        // two days ago; the post-bonus close yesterday happens to be 102.50
        // too and the quote's 50-day average is 100.05. The newest bar is not
        // yesterday's session, so the closes prove nothing: not used.
        let behind_stale: Vec<_> = (2..=61).rev().map(|d| bar(d, 102.5)).collect();
        let coincide = QuoteBasis {
            price: Some(103.0),
            prev_close: Some(102.5),
            sma50: Some(100.05),
            sma200: None,
        };
        assert!(
            daily_series("TCS.NS", &behind_stale, coincide, ist(11, 0))
                .close
                .is_empty()
        );
        // A cache a session behind cannot show its basis: not used.
        let behind: Vec<_> = (2..=61).rev().map(|d| bar(d, 99.0)).collect();
        assert!(
            daily_series("TCS.NS", &behind, quote(101.0, 100.0), ist(11, 0))
                .close
                .is_empty()
        );
        // Without any quote average to check against, not used.
        let none = QuoteBasis {
            sma50: None,
            ..quote(101.0, 100.0)
        };
        assert!(
            daily_series("TCS.NS", &bars, none, ist(11, 0))
                .close
                .is_empty()
        );
        // Stale: newest bar 30 days old.
        let old: Vec<_> = (30..=90).rev().map(|d| bar(d, 100.0)).collect();
        assert!(
            daily_series("TCS.NS", &old, quote(100.0, 100.0), ist(11, 0))
                .close
                .is_empty()
        );
        // Too few bars.
        assert!(
            daily_series("TCS.NS", &bars[40..], quote(101.0, 100.0), ist(11, 0))
                .close
                .is_empty()
        );
    }

    #[test]
    fn a_stale_cache_leaves_the_action_on_the_quotes_basis() {
        // After a 1:40 bonus a stale write left 60 closes at 102.50. The
        // quote (previous close 100, 200-day 98) is on the new basis: the
        // cache is refused and the action reads the quote alone.
        let today = NaiveDate::from_ymd_opt(2026, 11, 27).unwrap();
        let live = crate::clock::at(
            crate::market::Market::In,
            today,
            chrono::NaiveTime::from_hms_opt(11, 0, 0).unwrap(),
        );
        let stale: Vec<_> = (1..=60)
            .rev()
            .map(|d| crate::db::Bar {
                ts: (today - chrono::Duration::days(d))
                    .and_hms_opt(4, 0, 0)
                    .unwrap()
                    .and_utc()
                    .timestamp(),
                open: 102.5,
                high: 104.0,
                low: 101.0,
                close: 102.5,
                volume: 1000.0,
            })
            .collect();
        let q = Quote {
            symbol: Some("TCS.NS".into()),
            currency: Some("INR".into()),
            quote_type: Some("EQUITY".into()),
            regular_market_price: Some(101.0),
            regular_market_previous_close: Some(100.0),
            fifty_day_average: Some(100.0),
            two_hundred_day_average: Some(98.0),
            ..Default::default()
        };
        let basis = QuoteBasis {
            price: q.regular_market_price,
            prev_close: q.regular_market_previous_close,
            sma50: q.fifty_day_average,
            sma200: q.two_hundred_day_average,
        };
        let bars = daily_series("TCS.NS", &stale, basis, live);
        assert!(bars.close.is_empty());
        let i = action::completed_quote_inputs(&q, &bars, Horizon::Long, today, live);
        // Price, close and the 200-day average all on the quote's basis; no
        // ATR or 20-day high from the old basis.
        assert_eq!(i.tech.close, Some(100.0));
        assert_eq!(i.tech.sma200, Some(98.0));
        assert_eq!((i.tech.atr14, i.tech.high_close20), (None, None));
    }

    fn row(sym: &str, kind: Kind, weight: f64) -> ReviewRow {
        let mut a = Action::undecided("INR");
        a.kind = kind;
        a.label = kind.label();
        ReviewRow {
            symbol: sym.into(),
            name: None,
            shares: 1.0,
            price: Some(1.0),
            currency: Some("INR".into()),
            weight_pct: Some(weight),
            pnl_pct: None,
            action: a,
        }
    }

    #[test]
    fn review_is_sorted_exit_trim_add_hold() {
        let mut rows = vec![
            row("A", Kind::Hold, 5.0),
            row("B", Kind::NoCall, 9.0),
            row("C", Kind::Add, 3.0),
            row("D", Kind::Exit, 1.0),
            row("E", Kind::Trim, 12.0),
            row("F", Kind::Hold, 8.0),
        ];
        sort_review(&mut rows);
        let order: Vec<&str> = rows.iter().map(|r| r.symbol.as_str()).collect();
        assert_eq!(order, ["D", "E", "C", "F", "A", "B"]);
    }

    #[test]
    fn review_csv_has_its_columns() {
        let r = Review {
            horizon: Horizon::Short,
            base_currency: "INR".into(),
            value: 1.0,
            counts: ReviewCounts::default(),
            holdings: vec![row("A", Kind::NoCall, 1.0)],
            warnings: vec![],
            methodology: action::METHODOLOGY,
            disclaimer: action::DISCLAIMER,
        };
        let rows = review_csv(&r);
        let (missing, extra) = crate::output::missing_columns(&rows[0]);
        assert!(
            missing.is_empty() && extra.is_empty(),
            "{missing:?} {extra:?}"
        );
        assert_eq!(rows[0].disclaimer, action::DISCLAIMER);
        assert_action_well_formed(&serde_json::to_string(&r).unwrap());
        assert_action_well_formed(&render_review(&r));
    }

    #[test]
    fn next_long_term_finds_the_earliest_future_lot() {
        let mut p = Portfolio::default();
        for (q, price, date) in [
            (10.0, 100.0, "2025-12-01"),
            (5.0, 120.0, "2026-01-10"),
            (5.0, 90.0, "2024-01-10"),
        ] {
            p.add_lot("TCS.NS", pf::Lot::new(q, price, date, "manual"));
        }
        let h = p.holding("TCS.NS").unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 11, 21).unwrap();
        let (days, on, saves) = next_long_term(h, 150.0, Some("INR"), Market::In, today).unwrap();
        assert_eq!(on, NaiveDate::from_ymd_opt(2026, 12, 2).unwrap());
        assert_eq!(days, 11);
        // 10 x 50 gain x (20% - 12.5%).
        assert!((saves.unwrap() - 37.5).abs() < 1e-9, "{saves:?}");

        // Exact minor-unit arithmetic avoids penny drift (`100.25 - 100.15` -> ₹0.08).
        let mut p2 = Portfolio::default();
        p2.add_lot("TCS.NS", pf::Lot::new(10.0, 100.15, "2025-12-01", "manual"));
        let h2 = p2.holding("TCS.NS").unwrap();
        let (_, _, drift_free) =
            next_long_term(h2, 100.25, Some("INR"), Market::In, today).unwrap();
        assert_eq!(drift_free, Some(0.08));
    }

    fn tcs() -> (crate::research::Research, Portfolio) {
        let mut r = crate::research::Research::default();
        r.symbol = "TCS.NS".into();
        r.currency = Some("INR".into());
        let mut p = Portfolio::default();
        p.add_lot("TCS.NS", pf::Lot::new(10.0, 100.0, "2025-12-01", "manual"));
        (r, p)
    }

    #[test]
    fn unreadable_notes_make_a_holding_no_call() {
        let (r, p) = tcs();
        let profile = crate::config::EffectiveProfile::default();
        let mut v = crate::verdict::generate_verdict(&r, &[]);
        apply_holding_in(&mut v, &r, Market::In, &profile, Ok(&p), || {
            Err(anyhow::anyhow!("notes.json is not valid JSON"))
        });
        assert_eq!(v.action.kind, Kind::NoCall);
        assert!(
            v.action.reasons[0].contains("not valid JSON"),
            "{:?}",
            v.action
        );

        // Readable notes: decided as a holding.
        let mut v = crate::verdict::generate_verdict(&r, &[]);
        apply_holding_in(&mut v, &r, Market::In, &profile, Ok(&p), || {
            Ok(NoteStore::default())
        });
        assert!(v.action.held, "{:?}", v.action);

        // Not held: the notes are not read and the action is left as it is.
        let mut v = crate::verdict::generate_verdict(&r, &[]);
        let before = v.action.clone();
        apply_holding_in(
            &mut v,
            &r,
            Market::In,
            &profile,
            Ok(&Portfolio::default()),
            || -> Result<NoteStore> { panic!("notes read for a stock not held") },
        );
        assert_eq!(v.action.kind, before.kind);
        assert!(!v.action.held);

        // An unreadable portfolio: holding status unknown, so no call.
        let mut v = crate::verdict::generate_verdict(&r, &[]);
        let err = anyhow::anyhow!("portfolio.json is not valid JSON");
        apply_holding_in(
            &mut v,
            &r,
            Market::In,
            &profile,
            Err(&err),
            || -> Result<NoteStore> { panic!("notes read without a portfolio") },
        );
        assert_eq!(v.action.kind, Kind::NoCall);
        assert!(
            v.action.reasons[0].contains("portfolio.json"),
            "{:?}",
            v.action
        );
    }

    #[test]
    fn row_action_with_unreadable_notes() {
        let (_, p) = tcs();
        let h = p.holding("TCS.NS").unwrap();
        let q = Quote {
            symbol: Some("TCS.NS".into()),
            currency: Some("INR".into()),
            regular_market_price: Some(120.0),
            ..Default::default()
        };
        let profile = crate::config::EffectiveProfile::default();
        let today = NaiveDate::from_ymd_opt(2026, 11, 21).unwrap();
        let e = anyhow::anyhow!("Cannot read notes.json");
        let a = row_action(&q, Some(h), None, None, Err(&e), &profile, today);
        assert_eq!(a.kind, Kind::NoCall);
        assert!(a.held);
        assert!(a.reasons[0].contains("Cannot read notes.json"), "{a:?}");
        // A stock not held reads no notes, so it is decided as usual.
        let unheld = row_action(&q, None, None, None, Err(&e), &profile, today);
        assert_eq!(unheld, unheld_action(&q, &profile, today));
    }
}
