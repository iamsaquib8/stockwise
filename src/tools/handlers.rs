//! Each tool's handler: checked arguments in, the JSON the matching command
//! prints with `--json` out (trimmed where a model doesn't need it all, such
//! as equity curves).

use super::{Args, ToolContext};
use crate::backtest::costs::CostPreset;
use crate::backtest::engine::Fill;
use crate::backtest::rules;
use crate::commands;
use crate::derivatives;
use crate::funds;
use crate::market::{self, Market};
use crate::output::{Format, round};
use crate::tax::Country;
use crate::views::{self, DataSource};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

pub(super) async fn run<D: DataSource>(
    ctx: &ToolContext<D>,
    name: &str,
    a: &Args,
) -> Result<Value> {
    match a.str("portfolio") {
        // The portfolio the caller named, in place of the active one, for
        // every report below. An invalid or unknown name stops here.
        Some(p) => {
            let named = views::WithPortfolio::new(&ctx.source, ctx.source.portfolio_named(p)?);
            dispatch(ctx, &named, name, a).await
        }
        None => dispatch(ctx, &ctx.source, name, a).await,
    }
}

/// The portfolio a call reads: the one it names, else the active one
/// (`default` is `portfolio.json`).
fn portfolio_label(a: &Args) -> String {
    let named = a
        .str("portfolio")
        .and_then(|n| crate::portfolio::normalize_name(Some(n)).ok());
    match named {
        Some(n) => n,
        None => crate::portfolio::active().map(str::to_string),
    }
    .unwrap_or_else(|| "default".into())
}

async fn dispatch<D: DataSource, S: DataSource>(
    ctx: &ToolContext<D>,
    src: &S,
    name: &str,
    a: &Args,
) -> Result<Value> {
    let m = a.market(ctx.market);
    // Room for the envelope around the data.
    let budget = ctx.max_result_bytes.saturating_sub(super::NOTE.len() + 400);
    match name {
        "quote" => quote(src, a, m).await,
        "history" => history(src, a, m, budget).await,
        "technical" => technical(src, a, m).await,
        "risk" => risk(src, a, m).await,
        "verdict" => verdict(src, a, m).await,
        "scorecard" => scorecard(src, a, m).await,
        "insights" => insights(src, a, m).await,
        "events" => events(src, a, m).await,
        "quarterly_results" => quarterly_results(src, a, m).await,
        "search" => search(src, a).await,
        "markets" => Ok(json!({
            "indices": views::markets(src, m, a.bool("crypto"), a.bool("fx"), a.bool("global")).await?
        })),
        "mf_search" => mf_search(a).await,
        "mf_nav" => mf_nav(a).await,
        "mf_sip" => mf_sip(a).await,
        "options_chain" => {
            let chain = chain(a, m).await?;
            Ok(chain_within(&chain, a.usize_or("strikes", 6), budget))
        }
        "options_pcr" => Ok(commands::pcr_json(&chain(a, m).await?)),
        "options_oi" => Ok(commands::oi_json(&chain(a, m).await?, a.usize_or("top", 5))),
        "options_maxpain" => {
            let mut v = commands::maxpain_view(&chain(a, m).await?)?;
            centre_curve(&mut v, 8);
            Ok(v)
        }
        "options_payoff" => options_payoff(a, m).await,
        "screen" => screen(src, a, m).await,
        "backtest" => backtest(src, a, m).await,
        "portfolio_summary" => {
            let base = a.str("base").map(str::to_ascii_uppercase);
            let mut v = serde_json::to_value(views::portfolio(src, m, base.as_deref()).await?)?;
            // Which portfolio this is, and the names the model may pass
            // as `portfolio` for another.
            v["portfolio"] = json!(portfolio_label(a));
            v["portfolios"] = json!(src.portfolio_names());
            Ok(v)
        }
        "holdings_lots" => holdings_lots(src, a, m),
        "tax_estimate" => tax_estimate(src, a, m).await,
        "tax_advance" => tax_advance(src, a).await,
        "harvest" => harvest(src, m).await,
        "rebalance" => rebalance(src, a, m).await,
        "portfolio_pme" => portfolio_pme(src, a, m).await,
        "portfolio_sell_preview" => portfolio_sell_preview(src, a, m).await,
        "mf_bleed" => mf_bleed(src, a, m).await,
        "income_calendar" => income_calendar(src, a, m).await,
        "calendar" => calendar(src, a, m).await,
        "ipo_board" => ipo_board(src, a).await,
        "ipo_analyze" => ipo_analyze(src, a).await,
        "goal_sip" => goal_sip(a, m),
        "goal_retire" => goal_retire(a, m),
        "goal_education" => goal_education(a, m),
        "goal_swp" => goal_swp(a, m),
        "goal_prepay" => goal_prepay(a, m),
        "goal_list" => goal_list(src, m).await,
        "networth_summary" => networth_summary(src, a, m).await,
        "alerts_list" => Ok(json!({ "alerts": views::alerts(src).await? })),
        "watchlist" => Ok(json!({ "watchlist": views::watchlist(src).await? })),
        "profile" => Ok(serde_json::to_value(super::current_profile(ctx))?),
        "profile_questions" => Ok(crate::onboarding::questions_json()),
        "portfolio_analyze" | "portfolio_checkup" | "market_conditions" | "picks"
        | "picks_review" | "verdicts" | "movers" | "dividends" | "goal_emergency" | "fit_check"
        | "changes_list" | "stock_action" | "portfolio_review" => {
            super::extra::run(ctx, src, name, a, m).await
        }
        "bonds_yields" | "bonds_list" | "bonds_calc" | "commodity" | "fx_history" | "returns"
        | "correlate" | "compare" | "portfolio_wrap" => {
            super::more::run(src, name, a, m, budget).await
        }
        "whats_hot" | "today" | "news_feed" | "monitor_status" | "digest" => {
            super::pulse::run(src, name, a, m).await
        }
        "order_preview" => order_preview(src, a).await,
        other => bail!("Tool '{}' has no handler", other),
    }
}

fn symbol(a: &Args, m: Market) -> Result<String> {
    Ok(market::resolve_symbol(a.need_str("symbol")?, m))
}

fn period<'a>(a: &'a Args, default: &'a str) -> Result<&'a str> {
    let p = a.str("period").unwrap_or(default);
    views::check_period(p)?;
    Ok(p)
}

/// Keep the first `n` items of the array at `key`.
fn truncate_at(v: &mut Value, key: &str, n: usize) {
    if let Some(Value::Array(items)) = v.get_mut(key) {
        items.truncate(n);
    }
}

fn size(v: &impl serde::Serialize) -> usize {
    serde_json::to_string(v).map_or(0, |s| s.len())
}

/// The newest of `items` whose JSON fits in `budget` bytes, oldest first.
pub(super) fn newest_within<T: serde::Serialize>(items: &[T], budget: usize) -> &[T] {
    let mut used = 2;
    let mut start = items.len();
    while start > 0 {
        let next = size(&items[start - 1]) + 1;
        if used + next > budget {
            break;
        }
        used += next;
        start -= 1;
    }
    &items[start..]
}

/// The option chain with `strikes` each side of the money, or fewer until
/// it fits in `budget` bytes: the strikes nearest the money matter most.
fn chain_within(chain: &derivatives::OptionChain, strikes: usize, budget: usize) -> Value {
    let mut n = strikes.max(1);
    loop {
        let mut v = commands::chain_json(chain, n, None, 0.0);
        truncate_at(&mut v, "expiries", 6);
        v["strikes_each_side"] = json!(n);
        if n == 1 || size(&v) <= budget {
            return v;
        }
        n = (n * 2 / 3).max(1);
    }
}

async fn quote(src: &impl DataSource, a: &Args, m: Market) -> Result<Value> {
    let resolved: Vec<String> = a
        .list("symbols")
        .iter()
        .map(|s| market::resolve_symbol(s, m))
        .collect();
    let set = views::quotes(src, &resolved).await?;
    if set.quotes.is_empty() {
        bail!(
            "No quote for {}{}",
            set.missing.join(", "),
            market::not_found_hint(m)
        );
    }
    let rows: Vec<commands::QuoteRow> = set.quotes.iter().map(commands::QuoteRow::from).collect();
    Ok(json!({ "quotes": rows, "missing": set.missing }))
}

async fn history(src: &impl DataSource, a: &Args, m: Market, budget: usize) -> Result<Value> {
    let period = period(a, "6mo")?;
    let h = views::history(src, &symbol(a, m)?, period, m).await?;
    let closes: Vec<f64> = h.bars.iter().filter_map(|b| b.close).collect();
    let (first, last) = (closes.first().copied(), closes.last().copied());
    let high = h.bars.iter().filter_map(|b| b.high).reduce(f64::max);
    let low = h.bars.iter().filter_map(|b| b.low).reduce(f64::min);
    let limit = a.usize_or("limit", 60);
    let total = h.bars.len();
    // The newest bars, as many as fit next to the summary fields.
    let bars = newest_within(
        &h.bars[total.saturating_sub(limit)..],
        budget.saturating_sub(600),
    );
    Ok(json!({
        "symbol": h.symbol,
        "currency": h.currency,
        "period": h.period,
        "interval": h.interval,
        "bar_count": total,
        "first_close": first,
        "last_close": last,
        "change_percent": first.zip(last).filter(|(f, _)| *f != 0.0).map(|(f, l)| round((l / f - 1.0) * 100.0, 2)),
        "period_high": high,
        "period_low": low,
        "bars_shown": bars.len(),
        "bars": bars,
    }))
}

/// The closes of a chart, skipping missing values — what `risk` computes on.
fn closes(chart: &crate::api::ChartData) -> Vec<f64> {
    chart
        .indicators
        .quote
        .first()
        .and_then(|q| q.close.as_ref())
        .map(|c| c.iter().filter_map(|x| *x).collect())
        .unwrap_or_default()
}

async fn technical(src: &impl DataSource, a: &Args, m: Market) -> Result<Value> {
    let period = period(a, "6mo")?;
    let resolved = symbol(a, m)?;
    // Daily bars whatever the period (intraday for 1d and 5d), as `technical`.
    let interval = commands::indicator_interval(period);
    let chart = src
        .chart(&resolved, period, interval)
        .await
        .with_context(|| {
            format!(
                "No price history for {resolved}{}",
                market::not_found_hint(m)
            )
        })?;
    let (closes, highs, lows, volumes) = commands::aligned_hlcv(&chart);
    if closes.len() < 30 {
        bail!(
            "Not enough price data for technical analysis of {resolved} over {period} \
             ({} {} bars, 30 needed) — try a longer period such as 6mo",
            closes.len(),
            commands::interval_words(interval)
        );
    }
    let cur = chart.meta.as_ref().and_then(|m| m.currency.as_deref());
    Ok(commands::technical_json(
        &resolved, cur, period, interval, &closes, &highs, &lows, &volumes,
    ))
}

async fn risk(src: &impl DataSource, a: &Args, m: Market) -> Result<Value> {
    let period = period(a, "1y")?;
    let resolved = symbol(a, m)?;
    // Daily bars, as `risk` annualizes with 252 trading days.
    let chart = src.chart(&resolved, period, "1d").await.with_context(|| {
        format!(
            "No price history for {resolved}{}",
            market::not_found_hint(m)
        )
    })?;
    let closes = closes(&chart);
    if closes.len() < 30 {
        bail!(
            "Not enough price data for risk analysis of {resolved} over {period} ({} bars) — \
             try a longer period such as 1y or 2y",
            closes.len()
        );
    }
    let cur = chart.meta.as_ref().and_then(|m| m.currency.as_deref());
    Ok(commands::risk_json(&resolved, cur, period, &closes))
}

async fn verdict(src: &impl DataSource, a: &Args, m: Market) -> Result<Value> {
    let resolved = symbol(a, m)?;
    let r = crate::research::fetch(
        src.yahoo().await?,
        &resolved,
        m,
        60,
        crate::research::Needs::VERDICT,
    )
    .await?;
    verdict_value(&r)
}

/// The tool result: pillar scores, coverage, the facts behind them and the
/// engine's `action`. No other rating or level is ever added here.
pub(super) fn verdict_value(r: &crate::research::Research) -> Result<Value> {
    let cards = crate::insights::generate_rich_insights(r);
    let v = crate::verdict::generate_verdict(r, &cards);
    Ok(serde_json::to_value(v)?)
}

async fn scorecard(src: &impl DataSource, a: &Args, m: Market) -> Result<Value> {
    let resolved = symbol(a, m)?;
    let r = crate::research::fetch(
        src.yahoo().await?,
        &resolved,
        m,
        60,
        crate::research::Needs::STATEMENTS,
    )
    .await?;
    let report = crate::scorecard::generate_scorecard_report(&r);
    Ok(serde_json::to_value(report)?)
}

async fn insights(src: &impl DataSource, a: &Args, m: Market) -> Result<Value> {
    let resolved = symbol(a, m)?;
    let r = crate::research::fetch(
        src.yahoo().await?,
        &resolved,
        m,
        60,
        crate::research::Needs::VERDICT,
    )
    .await?;
    let cards = crate::insights::generate_rich_insights(&r);
    Ok(json!({
        "symbol": r.symbol,
        "name": r.name,
        "currency": r.currency,
        "price": r.price(),
        "shareholding": r.holdings,
        "insights": cards,
    }))
}

async fn events(src: &impl DataSource, a: &Args, m: Market) -> Result<Value> {
    let resolved = symbol(a, m)?;
    let days = a.i64("days").unwrap_or(90);
    let r = crate::research::fetch(
        src.yahoo().await?,
        &resolved,
        m,
        days,
        crate::research::Needs::ALL,
    )
    .await?;
    let evts = crate::events::build_events(&r);
    let upcoming = crate::events::upcoming(&r);
    let digest = crate::events::digest(&evts);
    Ok(json!({
        "symbol": r.symbol,
        "name": r.name,
        "days": days,
        "digest": digest,
        "upcoming": upcoming,
        "events": evts,
    }))
}

/// Quarterly or annual results of one ticker, as `results --json`.
async fn quarterly_results(src: &impl DataSource, a: &Args, m: Market) -> Result<Value> {
    let n = a.usize_or("quarters", 8);
    let annual = a.bool("annual");
    let c = crate::results::collect(
        src.yahoo().await?,
        a.need_str("symbol")?,
        m,
        crate::results::default_store(),
        !annual,
        true,
    )
    .await?;
    Ok(if annual {
        crate::results::annual_json(&c, n)
    } else {
        crate::results::quarterly_json(&c, n)
    })
}

async fn search(src: &impl DataSource, a: &Args) -> Result<Value> {
    let mut results = src.search(a.need_str("query")?).await?;
    results.truncate(a.usize_or("limit", 10));
    Ok(json!({ "results": results }))
}

async fn ipo_board(src: &impl DataSource, a: &Args) -> Result<Value> {
    let filter = crate::ipo::BoardFilter::from_name(a.str("board"));
    let view = crate::ipo::fetch_board(src.yahoo().await?, filter, a.usize_or("recent", 6)).await?;
    let v = serde_json::to_value(&view)?;
    // Verdicts given over MCP join the track record like the CLI's.
    let _ = tokio::task::spawn_blocking(move || crate::commands::log_board(&view)).await;
    Ok(v)
}

async fn ipo_analyze(src: &impl DataSource, a: &Args) -> Result<Value> {
    let series = match a.str("board") {
        Some("mainboard") => Some("EQ"),
        Some("sme") => Some("SME"),
        _ => None,
    };
    let analysis = crate::ipo::fetch_analysis(
        src.yahoo().await?,
        a.need_str("symbol")?,
        series,
        a.f64("capital"),
        None,
    )
    .await?;
    let mut v = serde_json::to_value(&analysis)?;
    let _ = tokio::task::spawn_blocking(move || crate::commands::log_analysis(&analysis)).await;
    // Per-category rows repeat what the summary fields already say.
    if let Some(sub) = v.get_mut("subscription").and_then(Value::as_object_mut) {
        sub.remove("categories");
    }
    Ok(v)
}

/// A scheme by AMFI code (`122639`, `MF:122639`) or ISIN.
fn find_scheme<'a>(schemes: &'a [funds::Scheme], key: &str) -> Result<&'a funds::Scheme> {
    let key = key.trim();
    let id = crate::offmarket::fund_id(key).unwrap_or(key);
    crate::offmarket::find_scheme(schemes, id).with_context(|| {
        format!("No scheme with code or ISIN {id} in AMFI's NAV list; find it with mf_search")
    })
}

async fn mf_search(a: &Args) -> Result<Value> {
    let schemes = funds::load_amfi_shared().await?;
    let mut hits = funds::search(&schemes, a.need_str("query")?);
    match a.str("plan") {
        Some("direct") => hits.retain(|s| s.is_direct()),
        Some("regular") => hits.retain(|s| !s.is_direct()),
        _ => {}
    }
    let total = hits.len();
    hits.truncate(a.usize_or("limit", 10));
    Ok(json!({ "total_matches": total, "schemes": hits }))
}

async fn mf_nav(a: &Args) -> Result<Value> {
    let (schemes, ter) = tokio::join!(funds::load_amfi_shared(), funds::load_ter());
    let schemes = schemes?;
    let scheme = find_scheme(&schemes, a.need_str("scheme")?)?;
    let ter = ter.ok().and_then(|t| t.for_scheme(scheme));
    Ok(serde_json::to_value(commands::NavRow {
        scheme,
        ter: &ter,
    })?)
}

async fn mf_sip(a: &Args) -> Result<Value> {
    let key = a.need_str("scheme")?;
    let id = crate::offmarket::fund_id(key).unwrap_or(key);
    let code = match id.parse::<u32>() {
        Ok(code) => code,
        Err(_) => find_scheme(&funds::load_amfi_shared().await?, key)?.code,
    };
    let amount = a.need_f64("monthly")?;
    let run = commands::run_sip(code, amount, a.str("period").unwrap_or("5y")).await?;
    let mut v = run.json(code, amount);
    // One row per instalment is more than a model needs.
    if let Some(o) = v.as_object_mut() {
        o.remove("history");
    }
    Ok(v)
}

async fn chain(a: &Args, m: Market) -> Result<derivatives::OptionChain> {
    let expiry = match a.str("expiry") {
        None => None,
        Some(e) => Some(
            derivatives::parse_expiry(e)
                .with_context(|| format!("Expiry '{e}' is not a date like 2026-11-27"))?,
        ),
    };
    derivatives::fetch_chain(a.need_str("symbol")?, m, expiry).await
}

/// Keep `half` points either side of the max-pain strike.
fn centre_curve(v: &mut Value, half: usize) {
    let strike = v["max_pain"].as_f64();
    if let (Some(k), Some(Value::Array(curve))) = (strike, v.get_mut("curve")) {
        let i = curve
            .iter()
            .position(|p| p["strike"].as_f64() == Some(k))
            .unwrap_or(0);
        let lo = i.saturating_sub(half);
        let hi = (i + half + 1).min(curve.len());
        *curve = curve[lo..hi].to_vec();
    }
}

async fn options_payoff(a: &Args, m: Market) -> Result<Value> {
    use crate::payoff::Preset;
    let strategy = match a.need_str("strategy")? {
        "bull-call" => Preset::BullCall,
        "bear-put" => Preset::BearPut,
        "straddle" => Preset::Straddle,
        "strangle" => Preset::Strangle,
        "iron-condor" => Preset::IronCondor,
        "butterfly" => Preset::Butterfly,
        "covered-call" => Preset::CoveredCall,
        other => bail!("Unknown strategy '{}'", other),
    };
    let expiry = match a.str("expiry") {
        None => None,
        Some(e) => Some(
            derivatives::parse_expiry(e)
                .with_context(|| format!("Expiry '{e}' is not a date like 2026-11-27"))?,
        ),
    };
    let args = commands::PayoffArgs {
        legs: Vec::new(),
        strategy: Some(strategy),
        width: a.f64("width"),
        expiry,
        lots: a.i64("lots").unwrap_or(1) as u32,
        lot_size: None,
        rate_pct: None,
        div_yield_pct: 0.0,
        iv_pct: None,
        today: false,
        json: true,
    };
    let analysis = commands::payoff_analysis(a.need_str("symbol")?, &args, m).await?;
    let mut v = analysis.json(&args);
    // 120 grid points draw a chart; 20 describe the shape.
    if let Some(Value::Array(curve)) = v.get_mut("curve") {
        let step = curve.len().div_ceil(20).max(1);
        let last = curve.last().cloned();
        let mut thin: Vec<Value> = curve.iter().step_by(step).cloned().collect();
        if let Some(l) = last
            && thin.last() != Some(&l)
        {
            thin.push(l);
        }
        *curve = thin;
    }
    Ok(v)
}

async fn screen(src: &impl DataSource, a: &Args, m: Market) -> Result<Value> {
    m.require_stocks("screen")?;
    let universe = m.universe();
    let refs: Vec<&str> = universe.iter().map(String::as_str).collect();
    let quotes = src.quotes(&refs).await?;
    let (title, matches) = commands::screen_matches(a.need_str("category")?, &quotes)?;
    let total = matches.len();
    let rows: Vec<commands::ScreenRow> = matches
        .into_iter()
        .take(a.usize_or("limit", 20))
        .map(commands::ScreenRow::from)
        .collect();
    Ok(json!({
        "screen": title,
        "universe": m.label(),
        "scanned": quotes.len(),
        "matches": total,
        "stocks": rows,
    }))
}

async fn backtest(src: &impl DataSource, a: &Args, m: Market) -> Result<Value> {
    let strategy = a.str("strategy").unwrap_or("rsi");
    // Only bundled strategies: a model must not point this at files.
    if !rules::is_builtin_name(strategy) {
        bail!(
            "Unknown strategy '{}'. Built-in strategies: {}",
            strategy,
            rules::builtin_names().join(", ")
        );
    }
    let period = a.str("period").unwrap_or("2y");
    let opts = commands::BacktestOpts {
        strategy: strategy.to_string(),
        params: Vec::new(),
        costs: CostPreset::Auto,
        brokerage: None,
        slippage_bps: None,
        fill: Fill::NextOpen,
        capital: a.f64("capital").unwrap_or(100_000.0),
        fmt: Format::Json,
        deploy_paper: None,
        cash_sweep_pct: None,
        regime: Vec::new(),
        monte_carlo: false,
    };
    let run = commands::run_single(src, a.need_str("symbol")?, period, &opts, m).await?;
    let mut v = run.json(period, &opts)?;
    if let Some(o) = v.as_object_mut() {
        o.remove("equity");
        if let Some(Value::Array(trades)) = o.get_mut("trades") {
            let n = trades.len();
            trades.drain(..n.saturating_sub(10));
        }
        o.insert(
            "trades_shown".into(),
            json!("the 10 most recent; trade_count has the total"),
        );
    }
    Ok(v)
}

/// The tax rules for lot terms and estimates: the user's choice, else the
/// market's country (India for everything but the US and UK).
fn country(a: &Args, m: Market) -> Result<Country> {
    let code = match (a.str("country"), m) {
        (Some(c), _) => c,
        (None, Market::Us) => "us",
        (None, Market::Global(market::Exchange::Uk)) => "uk",
        (None, _) => "in",
    };
    Country::parse(code).with_context(|| format!("Unsupported country '{code}'"))
}

fn holdings_lots(src: &impl DataSource, a: &Args, m: Market) -> Result<Value> {
    let p = src.portfolio().map_err(|e| e.context(views::LocalData))?;
    let country = country(a, m)?;
    let today = chrono::Local::now().date_naive();
    let only = match a.str("symbol") {
        None => None,
        Some(s) => {
            let held = commands::held_symbol(&p, s, m);
            if p.holding(&held).is_none() {
                bail!(
                    "{} is not in the portfolio (holdings: {})",
                    held,
                    p.holdings
                        .iter()
                        .map(|h| h.symbol.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            Some(held)
        }
    };
    let mut lots = Vec::new();
    for h in p
        .holdings
        .iter()
        .filter(|h| only.as_ref().is_none_or(|s| *s == h.symbol))
    {
        for (i, lot) in h.lots.iter().enumerate() {
            let bought = chrono::NaiveDate::parse_from_str(&lot.date, "%Y-%m-%d").ok();
            lots.push(json!({
                "symbol": h.symbol,
                "lot": i + 1,
                "date": lot.date,
                "date_estimated": lot.date_estimated,
                "qty": lot.qty,
                "price": lot.price,
                "cost": round(lot.cost(), 2),
                "days_held": bought.map(|d| (today - d).num_days()),
                "term": bought.map(|d| if country.is_long_term(d, today) { "long" } else { "short" }),
                "source": lot.source,
            }));
        }
    }
    let total = lots.len();
    lots.truncate(a.usize_or("limit", 100));
    let sales: Vec<&crate::portfolio::Sale> = p
        .realized
        .iter()
        .filter(|s| only.as_ref().is_none_or(|o| *o == s.symbol))
        .rev()
        .take(20)
        .collect();
    Ok(json!({
        "tax_rules": country.name(),
        "long_term_after_months": country.long_term_months(),
        "total_lots": total,
        "lots": lots,
        "recent_sales": sales,
    }))
}

async fn tax_estimate(src: &impl DataSource, a: &Args, m: Market) -> Result<Value> {
    let country = country(a, m)?;
    let p = src.portfolio().map_err(|e| e.context(views::LocalData))?;
    // Splits Yahoo reports that the lots have not taken yet are counted.
    let (p, val, pending) = commands::tax_view(src, &p, m).await?;
    let today = chrono::Local::now().date_naive();
    let report = commands::tax_report(country, &p, &val, today);
    let mut v = commands::tax_json(country, &report, today);
    let warnings = commands::tax_warnings(&pending, &val);
    if !warnings.is_empty() {
        v["warnings"] = json!(warnings);
    }
    Ok(v)
}

async fn tax_advance(src: &impl DataSource, a: &Args) -> Result<Value> {
    let p = src.portfolio().map_err(|e| e.context(views::LocalData))?;
    let symbols: Vec<String> = p.realized.iter().map(|s| s.symbol.clone()).collect();
    let marks = commands::sale_marks(src, &symbols).await;
    let fmvs = commands::advance_fmvs(&p).await;
    let schedule = commands::advance_tax_schedule(
        &p,
        a.str("fy"),
        &a.f64("paid")
            .map(|amount| vec![crate::tax::AdvancePayment { date: None, amount }])
            .unwrap_or_default(),
        &marks,
        &fmvs,
    )?;
    let mut v = serde_json::to_value(schedule)?;
    // Old lots left without their 31 Jan 2018 price, and why.
    if !fmvs.notes.is_empty() {
        v["warnings"] = json!(fmvs.notes);
    }
    Ok(v)
}

async fn harvest(src: &impl DataSource, m: Market) -> Result<Value> {
    let p = src.portfolio().map_err(|e| e.context(views::LocalData))?;
    let today = chrono::Local::now().date_naive();
    let (summary, _) = commands::harvest_summary(src, &p, m, today).await?;
    Ok(serde_json::to_value(summary)?)
}

async fn rebalance(src: &impl DataSource, a: &Args, m: Market) -> Result<Value> {
    let p = src.portfolio().map_err(|e| e.context(views::LocalData))?;
    if p.holdings.is_empty() {
        let plan = crate::rebalance::RebalancePlan::empty(commands::market_currency(m));
        return Ok(serde_json::to_value(plan)?);
    }
    let args = commands::RebalanceArgs {
        inflow: a.f64("inflow"),
        with_sells: a.bool("with_sells"),
        raise: a.f64("raise"),
        cash_buffer: a.f64("cash_buffer"),
        drift: a.f64("drift"),
        ..Default::default()
    };
    let (plan, _) = commands::rebalance_plan(src, &p, &args, m, None).await?;
    Ok(serde_json::to_value(plan)?)
}

async fn portfolio_pme(src: &impl DataSource, a: &Args, m: Market) -> Result<Value> {
    let p = src.portfolio().map_err(|e| e.context(views::LocalData))?;
    let report =
        commands::portfolio_pme_report(src, &p, a.str("benchmark"), m, a.str("base")).await?;
    Ok(serde_json::to_value(report)?)
}

async fn portfolio_sell_preview(src: &impl DataSource, a: &Args, m: Market) -> Result<Value> {
    let p = src.portfolio().map_err(|e| e.context(views::LocalData))?;
    let resolved = commands::held_symbol(&p, a.need_str("symbol")?, m);
    if p.holding(&resolved).is_none() {
        bail!("{resolved} is not in your portfolio");
    }
    let qty = a.need_f64("quantity")?;
    let today = crate::portfolio::today();
    let date = match a.str("date") {
        Some(d) => crate::portfolio::parse_date(d)?,
        None => crate::portfolio::parse_date(&today)?,
    };
    let (price, cur) = match a.f64("price") {
        Some(price) => (
            price,
            crate::portfolio::symbol_currency(&resolved).map(str::to_string),
        ),
        None if date.to_string() != today => {
            bail!("Give price when date is not today")
        }
        None => commands::live_sale_price(&resolved, m).await?,
    };
    let out = commands::build_sell_preview(&p, &resolved, qty, price, cur, date, m).await?;
    Ok(commands::sell_preview_json(&out))
}

async fn mf_bleed(src: &impl DataSource, a: &Args, m: Market) -> Result<Value> {
    let p = src.portfolio().map_err(|e| e.context(views::LocalData))?;
    let report = commands::build_bleed_report(&p, a.f64("return_pct").unwrap_or(10.0), m).await?;
    Ok(serde_json::to_value(report)?)
}

async fn income_calendar(src: &impl DataSource, a: &Args, m: Market) -> Result<Value> {
    let p = src.portfolio().map_err(|e| e.context(views::LocalData))?;
    let months = a.i64("months").unwrap_or(12).clamp(1, 60) as u32;
    let summary_only = a.bool("summary_only");
    if p.holdings.is_empty() {
        let base_cur = crate::commands::market_currency(m);
        let today = chrono::Local::now().date_naive();
        let report = crate::income::generate_income_report(&p, &[], base_cur, None, today, months);
        return Ok(serde_json::to_value(report)?);
    }
    let raw_symbols: Vec<String> = p.holdings.iter().map(|h| h.symbol.clone()).collect();
    let resolved: Vec<String> = raw_symbols
        .iter()
        .map(|s| market::resolve_symbol(s, m))
        .collect();
    let val = commands::value_holdings(src, &resolved, m, None).await?;
    let today = chrono::Local::now().date_naive();

    let holdings_data =
        crate::income::assemble_holdings_data(&p, &val.quotes, &resolved, val.base());
    let mut report = crate::income::generate_income_report(
        &p,
        &holdings_data,
        val.base(),
        Some(&val.fx),
        today,
        months,
    );

    if summary_only {
        for m in &mut report.monthly_schedule {
            m.items.clear();
        }
        for h in &mut report.holdings {
            h.lots_yoc.clear();
        }
    }

    Ok(serde_json::to_value(report)?)
}

async fn calendar(src: &impl DataSource, a: &Args, m: Market) -> Result<Value> {
    let mut symbols: Vec<String> = a
        .list("symbols")
        .iter()
        .map(|s| market::resolve_symbol(s, m))
        .collect();
    if symbols.is_empty() {
        let p = src.portfolio().map_err(|e| e.context(views::LocalData))?;
        let wl = src.watchlist().map_err(|e| e.context(views::LocalData))?;
        symbols.extend(p.holdings.into_iter().map(|h| h.symbol));
        symbols.extend(wl.symbols);
    }
    let mut seen = std::collections::HashSet::new();
    symbols.retain(|s| seen.insert(s.clone()));
    symbols.truncate(30);
    if symbols.is_empty() {
        return Ok(json!({
            "events": [],
            "note": "No symbols: pass some, or add holdings or a watchlist",
        }));
    }
    let days = a.i64("days").unwrap_or(30) as u32;
    let client = src.yahoo().await?;
    let (rows, _, notes) = commands::calendar_rows(client, &symbols, days).await;
    Ok(json!({
        "symbols": symbols,
        "days": days,
        "events": rows,
        "source_notes": notes,
    }))
}

fn pct(a: &Args, name: &str, default: f64) -> f64 {
    a.f64(name).unwrap_or(default)
}

/// Months to the goal from `years`, `months` or `by`.
fn goal_months(a: &Args) -> Result<u32> {
    let given = ["years", "months", "by"]
        .iter()
        .filter(|k| a.str(k).is_some() || a.f64(k).is_some())
        .count();
    if given > 1 {
        bail!("Give only one of 'years', 'months' or 'by'");
    }
    if let Some(y) = a.i64("years") {
        return Ok(y as u32 * 12);
    }
    if let Some(m) = a.i64("months") {
        return Ok(m as u32);
    }
    if let Some(by) = a.str("by") {
        return crate::goals::months_until(chrono::Local::now().date_naive(), by)
            .map_err(anyhow::Error::msg);
    }
    bail!("Missing required argument 'years' (or give 'months' or 'by')")
}

fn tax_kind(a: &Args) -> Option<crate::goals::TaxKind> {
    use clap::ValueEnum;
    a.str("tax")
        .and_then(|k| crate::goals::TaxKind::from_str(k, true).ok())
}

fn sip_request(a: &Args, target: f64, months: u32) -> crate::goals::SipRequest {
    let mut req = crate::goals::SipRequest::new(target, months, crate::goals::Region::Other);
    req.return_pct = a.f64("return_pct");
    req.step_up_pct = pct(a, "step_up_pct", 0.0);
    req.savings = pct(a, "savings", 0.0);
    req.tax_kind = tax_kind(a);
    req.slab_pct = a.f64("slab_pct");
    req.exit_load_pct = a.f64("exit_load_pct");
    req.net = a.bool("net");
    req.glide = a.bool("glide_path");
    req
}

fn goal_sip(a: &Args, m: Market) -> Result<Value> {
    commands::check_tax_region(tax_kind(a), m)?;
    let months = goal_months(a)?;
    let mut req = sip_request(a, a.need_f64("target")?, months);
    req.inflation_pct = a.f64("inflation_pct");
    let report = commands::goal_sip_report(req, m);
    commands::goal_json("sip", commands::market_currency(m), &report)
}

fn goal_retire(a: &Args, m: Market) -> Result<Value> {
    let plan = commands::retire_plan(
        &commands::RetireArgs {
            monthly_expense: a.need_f64("monthly_expense")?,
            years_to_retire: a.i64("years_to_retire").unwrap_or(1) as u32,
            years_in_retirement: a.i64("years_in_retirement").unwrap_or(1) as u32,
            inflation_pct: pct(a, "inflation_pct", 6.0),
            return_pre_pct: pct(a, "return_pre_pct", 12.0),
            return_post_pct: pct(a, "return_post_pct", 7.0),
            step_up_pct: pct(a, "step_up_pct", 0.0),
            savings: pct(a, "savings", 0.0),
            monthly_income: pct(a, "monthly_income", 0.0),
            buffer_years: a.i64("buffer_years").unwrap_or(0) as u32,
            legacy: pct(a, "legacy", 0.0),
        },
        m,
    );
    commands::goal_json("retire", commands::market_currency(m), &plan)
}

fn goal_education(a: &Args, m: Market) -> Result<Value> {
    commands::check_tax_region(tax_kind(a), m)?;
    let months = goal_months(a)?;
    let cost = a.need_f64("cost")?;
    let req = sip_request(a, cost, months);
    let plan = commands::education_plan(cost, pct(a, "inflation_pct", 8.0), req, m);
    commands::goal_json("education", commands::market_currency(m), &plan)
}

fn goal_swp(a: &Args, m: Market) -> Result<Value> {
    let plan = commands::swp_plan(
        &commands::SwpArgs {
            corpus: a.need_f64("corpus")?,
            cost: a.f64("cost"),
            withdrawal: a.need_f64("withdrawal")?,
            inflation_pct: pct(a, "inflation_pct", 6.0),
            return_pct: pct(a, "return_pct", 10.0),
            years: a.i64("years").unwrap_or(30) as u32,
            fd_return_pct: pct(a, "fd_return_pct", 7.0),
            slab_pct: pct(a, "slab_pct", 30.0),
        },
        m,
    );
    commands::goal_json("swp", commands::market_currency(m), &plan)
}

fn goal_prepay(a: &Args, m: Market) -> Result<Value> {
    commands::check_tax_region(tax_kind(a), m)?;
    let (extra, lump_sum) = (pct(a, "extra", 0.0), pct(a, "lump_sum", 0.0));
    if extra <= 0.0 && lump_sum <= 0.0 {
        bail!("Give 'extra' (a monthly amount) and/or 'lump_sum'");
    }
    let plan = commands::prepay_plan(
        &commands::PrepayArgs {
            principal: a.need_f64("principal")?,
            loan_rate_pct: a.need_f64("loan_rate_pct")?,
            remaining_months: a.i64("remaining_months").unwrap_or(1) as u32,
            extra,
            lump_sum,
            return_pct: a.f64("return_pct"),
            tax: tax_kind(a),
            slab_pct: a.f64("slab_pct"),
        },
        m,
    );
    commands::goal_json("prepay", commands::market_currency(m), &plan)
}

async fn goal_list(src: &impl DataSource, m: Market) -> Result<Value> {
    let rows = commands::goal_rows(Some(src), m).await?;
    let mut v = serde_json::to_value(&rows)?;
    round_json(&mut v);
    Ok(json!({"goal": "list", "currency": commands::market_currency(m), "goals": v}))
}

/// `networth --json`: every portfolio plus the net-worth ledger.
async fn networth_summary(src: &impl DataSource, a: &Args, m: Market) -> Result<Value> {
    let base = a
        .str("base")
        .map(crate::currency_code)
        .transpose()
        .map_err(anyhow::Error::msg)?;
    let as_of = a
        .str("as_of")
        .map(crate::networth::parse_date)
        .transpose()
        .map_err(anyhow::Error::msg)?;
    let report = commands::networth_report(src, m, base.as_deref(), as_of, false, false).await?;
    Ok(serde_json::to_value(&report)?)
}

fn round_json(v: &mut Value) {
    match v {
        Value::Number(n) if n.is_f64() => {
            if let Some(x) = n.as_f64() {
                *v = json!((x * 100.0).round() / 100.0);
            }
        }
        Value::Array(a) => a.iter_mut().for_each(round_json),
        Value::Object(o) => o.values_mut().for_each(round_json),
        _ => {}
    }
}

/// The symbol as a shell word. `&` (M&M, J&KBANK) is a command separator in
/// bash and zsh and a parse error in PowerShell, so such symbols go in single
/// quotes, which those shells accept. Windows `cmd.exe` does not treat `'` as
/// a quote; `next_step` tells its users to use double quotes. The symbol is
/// already limited to letters, digits, `&` and `-`, so nothing inside the
/// quotes needs escaping.
fn shell_symbol(sym: &str) -> String {
    if sym.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        sym.to_string()
    } else {
        format!("'{sym}'")
    }
}

/// A dry-run check of an order the user is considering. Sends nothing and
/// never reads broker credentials: it prices the order from the last quote
/// and returns the `stockwise trade` command, whose own preview, value cap
/// and typed confirmation then apply.
async fn order_preview(src: &impl DataSource, a: &Args) -> Result<Value> {
    use crate::brokers::{self, OrderKind, Side};
    let side = match a.need_str("side")? {
        "buy" => Side::Buy,
        _ => Side::Sell,
    };
    let qty = a.i64("quantity").unwrap_or(0) as u32;
    // The symbol ends up in a command the user may paste into a shell.
    let sym = brokers::nse_symbol(a.need_str("symbol")?)?;
    if sym.len() > 20
        || !sym
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '&' || c == '-')
    {
        bail!(
            "'{}' is not an NSE symbol (letters, digits, & and - only)",
            sym
        );
    }
    // Orders go through Indian brokers on NSE, whatever the default market.
    // `stockwise trade` sends the symbol as typed, but the quote lookup
    // rewrites aliases (HDFC to HDFCBANK, L&T to LT). Price exactly what the
    // command will trade: refuse a symbol the alias table would change.
    let resolved = market::resolve_symbol(&sym, Market::In);
    if resolved != format!("{sym}.NS") {
        match resolved.strip_suffix(".NS") {
            Some(ticker) => bail!(
                "'{sym}' is an alias: quotes would price {ticker}, but `stockwise trade` sends \
                 '{sym}' as typed. Use the NSE ticker {ticker} instead"
            ),
            None => bail!(
                "'{sym}' is not an NSE equity symbol (it names {resolved}). Use the NSE trading \
                 symbol of the stock"
            ),
        }
    }
    let (limit, trigger) = (a.f64("limit"), a.f64("trigger"));
    let kind = match (limit, trigger) {
        (None, None) => OrderKind::Market,
        (Some(price), None) => OrderKind::Limit { price },
        (Some(price), Some(trigger)) => OrderKind::StopLimit { trigger, price },
        (None, Some(trigger)) => OrderKind::StopMarket { trigger },
    };
    let quotes = views::quotes(src, std::slice::from_ref(&resolved)).await?;
    if quotes.quotes.is_empty() {
        bail!("No NSE quote for {resolved}; check the symbol with the search tool");
    }
    let last = quotes.quotes.first().and_then(|q| q.regular_market_price);
    brokers::validate_order(side, &kind, last)?;
    let est = brokers::estimate_value(&kind, qty, last);
    let broker = a.need_str("broker")?;
    let mut command = format!(
        "stockwise trade {} {} {} --broker {}",
        if side == Side::Buy { "buy" } else { "sell" },
        shell_symbol(&sym),
        qty,
        broker
    );
    if let Some(p) = limit {
        command.push_str(&format!(" --limit {p}"));
    }
    if let Some(t) = trigger {
        command.push_str(&format!(" --trigger {t}"));
    }
    Ok(json!({
        "status": "preview only — nothing was sent to a broker",
        "side": if side == Side::Buy { "BUY" } else { "SELL" },
        "symbol": sym,
        "exchange": "NSE",
        "quantity": qty,
        "order_type": match kind {
            OrderKind::Market => "MARKET",
            OrderKind::Limit { .. } => "LIMIT",
            OrderKind::StopLimit { .. } => "SL",
            OrderKind::StopMarket { .. } => "SL-M",
        },
        "limit": limit,
        "trigger": trigger,
        "last_price": last,
        "estimated_value_inr": est.map(|v| round(v, 2)),
        "dry_run_command": format!("{command} --dry-run"),
        "command": command,
        "next_step": format!(
            "Show the user the command. Only they can place the order: `stockwise trade` \
             shows its own preview, checks max_order_value from their broker config and \
             asks them to type yes. Try --dry-run first.{}",
            if command.contains('\'') {
                " The symbol is in single quotes, which bash, zsh and PowerShell accept. In \
                 Windows cmd.exe use double quotes instead (\"M&M\")."
            } else {
                ""
            }
        ),
    }))
}
