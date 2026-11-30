//! Strategy tools: SIP and what-if calculators, intraday ideas, long-term picks, and AI reports.
//! Backtests live in `backtests.rs`.

use super::*;

// ── SIP/DCA Simulator ──

pub async fn cmd_sip(
    symbol: &str,
    amount: f64,
    period: &str,
    market: Market,
    fmt: Format,
) -> Result<()> {
    let resolved = market::resolve_symbol(symbol, market);
    let client = YahooClient::new().await?;
    let chart = client.get_chart(&resolved, period, "1mo").await?;
    let cur = chart.meta.as_ref().and_then(|m| m.currency.as_deref());
    let csym = market::currency_symbol(cur);

    // Monthly bars; null bars (halts) are dropped.
    let closes: Vec<f64> = chart
        .indicators
        .quote
        .first()
        .and_then(|q| q.close.as_ref())
        .map(|c| c.iter().filter_map(|v| *v).filter(|p| *p > 0.0).collect())
        .unwrap_or_default();
    let n = closes.len();

    if n < 2 {
        bail!("Not enough price data — try a longer period with -p");
    }

    let mut total_invested = 0.0;
    let mut total_units = 0.0;
    let mut value_history = Vec::new();
    let mut invested_history = Vec::new();
    let mut cashflows = Vec::new();

    for (i, &price) in closes.iter().enumerate() {
        total_units += amount / price;
        total_invested += amount;
        value_history.push(total_units * price);
        invested_history.push(total_invested);
        cashflows.push((i as f64 / 12.0, -amount));
    }

    let final_value = total_units * closes[n - 1];
    let total_return = ((final_value / total_invested) - 1.0) * 100.0;
    // XIRR: each instalment earns only from its own date, not the whole period.
    cashflows.push(((n - 1) as f64 / 12.0, final_value));
    let xirr = technical::xirr(&cashflows).map(|r| r * 100.0);

    if fmt == Format::Json {
        return output::print_json(&serde_json::json!({
            "symbol": resolved,
            "currency": cur,
            "period": period,
            "interval": "1mo",
            "monthly_amount": amount,
            "months": n,
            "total_invested": round(total_invested, 2),
            "final_value": round(final_value, 2),
            "profit": round(final_value - total_invested, 2),
            "total_return_percent": round(total_return, 2),
            "xirr_percent": round_opt(xirr, 2),
            "total_units": round(total_units, 4),
            "avg_cost": round(total_invested / total_units, 2),
            "current_price": closes[n - 1],
        }));
    }

    print_header(&format!(
        "SIP Simulator: {} — {}{}/month for {}",
        resolved, csym, amount, period
    ));

    // Chart: invested vs value
    for line in charts::dual_line_chart(
        &value_history,
        &invested_history,
        55,
        8,
        "Portfolio Value vs Amount Invested",
        "Value",
        "Invested",
    ) {
        println!("{}", line);
    }

    print_section("Results");
    print_kv("Months Invested", &n.to_string());
    print_kv("Monthly Amount", &format!("{}{:.2}", csym, amount));
    print_kv("Total Invested", &format!("{}{:.2}", csym, total_invested));
    print_kv(
        "Current Value",
        &format!("{}{:.2}", csym, final_value).bold().to_string(),
    );
    let profit = final_value - total_invested;
    let profit_str = if profit >= 0.0 {
        format!("+{}{:.2}", csym, profit).green().bold().to_string()
    } else {
        format!("-{}{:.2}", csym, profit.abs())
            .red()
            .bold()
            .to_string()
    };
    print_kv("Profit/Loss", &profit_str);
    let ret_str = if total_return >= 0.0 {
        format!("+{:.2}%", total_return).green().to_string()
    } else {
        format!("{:.2}%", total_return).red().to_string()
    };
    print_kv("Total Return", &ret_str);
    print_kv(
        "Annualized (XIRR)",
        &xirr.map_or("N/A".to_string(), |r| format!("{:.2}%", r)),
    );
    print_kv("Total Units", &format!("{:.4}", total_units));
    print_kv(
        "Avg Cost/Unit",
        &format!("{}{:.2}", csym, total_invested / total_units),
    );
    print_kv("Current Price", &format!("{}{:.2}", csym, closes[n - 1]));
    println!();
    Ok(())
}

// ── Forecast ──

pub async fn cmd_whatif(
    symbol: &str,
    amount: f64,
    date_str: &str,
    market: Market,
    fmt: Format,
) -> Result<()> {
    let resolved = market::resolve_symbol(symbol, market);
    let client = YahooClient::new().await?;

    // Determine period from date
    let target_date = chrono::NaiveDate::parse_from_str(date_str, "%Y-%m-%d")
        .context("Date format: YYYY-MM-DD")?;
    let today = chrono::Local::now().date_naive();
    let days = (today - target_date).num_days();
    let range = if days <= 30 {
        "1mo"
    } else if days <= 90 {
        "3mo"
    } else if days <= 180 {
        "6mo"
    } else if days <= 365 {
        "1y"
    } else if days <= 730 {
        "2y"
    } else {
        "5y"
    };

    let chart = client.get_chart(&resolved, range, "1d").await?;
    let cur = chart.meta.as_ref().and_then(|m| m.currency.as_deref());
    let csym = market::currency_symbol(cur);
    let timestamps = chart.timestamp.unwrap_or_default();
    let closes_raw = chart
        .indicators
        .quote
        .first()
        .and_then(|q| q.close.clone())
        .unwrap_or_default();
    // Pair each timestamp with its close, dropping bars with no price, so the
    // timestamp↔price index alignment can never drift (a null interior close
    // would otherwise shift every later index and pick the wrong buy price).
    let series: Vec<(i64, f64)> = timestamps
        .iter()
        .zip(closes_raw.iter())
        .filter_map(|(&ts, &c)| c.map(|p| (ts, p)))
        .collect();
    if series.is_empty() {
        bail!("No price data available for that range");
    }

    // Find closest price to target date
    let target_ts = target_date
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp();
    let mut best_idx = 0;
    let mut best_diff = i64::MAX;
    for (i, (ts, _)) in series.iter().enumerate() {
        let diff = (ts - target_ts).abs();
        if diff < best_diff {
            best_diff = diff;
            best_idx = i;
        }
    }

    let buy_price = series[best_idx].1;
    let Some(current) = series.last().map(|(_, p)| *p) else {
        bail!("No price data available for that range");
    };
    if buy_price <= 0.0 {
        bail!("Could not find a price for that date (use YYYY-MM-DD on or after the listing date)");
    }

    let shares = (amount / buy_price).floor();
    let invested = shares * buy_price;
    let value = shares * current;
    let pnl = value - invested;
    let pnl_pct = ((current / buy_price) - 1.0) * 100.0;

    let years = days as f64 / 365.0;
    let cagr = if years > 0.1 {
        ((current / buy_price).powf(1.0 / years) - 1.0) * 100.0
    } else {
        pnl_pct
    };

    if fmt == Format::Json {
        let buy_date = chrono::DateTime::from_timestamp(series[best_idx].0, 0)
            .map(|d| d.format("%Y-%m-%d").to_string());
        return output::print_json(&serde_json::json!({
            "symbol": resolved,
            "currency": cur,
            "amount": amount,
            "date": date_str,
            "buy_date": buy_date,
            "buy_price": buy_price,
            "shares": shares,
            "invested": round(invested, 2),
            "current_price": current,
            "value": round(value, 2),
            "pnl": round(pnl, 2),
            "pnl_percent": round(pnl_pct, 2),
            "cagr_percent": round(cagr, 2),
            "days": days,
            "years": round(years, 2),
        }));
    }

    print_header(&format!(
        "What If: {}{:.0} in {} on {}",
        csym, amount, resolved, date_str
    ));
    print_kv("Buy Date", date_str);
    print_kv("Buy Price", &format!("{}{:.2}", csym, buy_price));
    print_kv("Shares Bought", &format!("{:.0}", shares));
    print_kv("Amount Invested", &format!("{}{:.2}", csym, invested));
    println!();
    print_kv("Current Price", &format!("{}{:.2}", csym, current));
    print_kv(
        "Current Value",
        &format!("{}{:.2}", csym, value).bold().to_string(),
    );
    let pnl_str = if pnl >= 0.0 {
        format!("+{}{:.2} (+{:.2}%)", csym, pnl, pnl_pct)
            .green()
            .bold()
            .to_string()
    } else {
        format!("-{}{:.2} ({:.2}%)", csym, pnl.abs(), pnl_pct)
            .red()
            .bold()
            .to_string()
    };
    print_kv("Profit/Loss", &pnl_str);
    print_kv("CAGR", &format!("{:.1}%", cagr));
    print_kv(
        "Holding Period",
        &format!("{} days ({:.1} years)", days, years),
    );
    println!();
    Ok(())
}

/// `intraday`: the signal scanner. It shows what the nine strategies see in
/// each stock; it does not size positions or set entries, stops or targets.
/// `amount` and `target_pct` are still accepted so existing scripts run, but
/// they are not used.
pub async fn cmd_intraday(
    amount: Option<f64>,
    target_pct: Option<f64>,
    strategy: Option<&str>,
    market: Market,
) -> Result<()> {
    // The bot plans around exchange sessions (entries, square-off times).
    market.require_bot_support("intraday")?;
    // Load the optional rule first so a bad file fails before any scanning.
    let rule = match strategy {
        Some(s) => {
            let def = backtest::rules::load(s)?;
            if let Some(sym) = def.regime_symbols().first() {
                bail!(
                    "intraday -s takes strategies whose [regime] reads the traded symbol only; \
                     {} reads {sym}",
                    def.name
                );
            }
            Some(def.compile()?)
        }
        None => None,
    };
    let csym = market.currency_symbol();
    let market_name = market.label();

    print_header(&format!("Intraday Signal Scanner — {} Market", market_name));
    println!(
        "  {}\n",
        "Signals from 9 strategies. No position sizes, entries, stops or targets are given."
            .dimmed()
    );
    if amount.is_some() || target_pct.is_some() {
        println!(
            "  {} Capital and target are no longer used here. `stockwise sim` paper-trades with a capital you choose.\n",
            "ⓘ".dimmed()
        );
    }

    let client = YahooClient::new().await?;

    // Sector heat
    if market == Market::In {
        println!("  {} Scanning sectors...", "⟳".yellow());
        if let Ok(heats) = intraday::scan_sector_heat(&client).await {
            print_section("Sector Heat");
            for h in &heats {
                let bar_len = (h.change_pct.abs() * 5.0).min(20.0) as usize;
                let bar = if h.change_pct >= 0.0 {
                    "█".repeat(bar_len.max(1)).green().to_string()
                } else {
                    "█".repeat(bar_len.max(1)).red().to_string()
                };
                let pct = if h.change_pct >= 0.0 {
                    format!("{:+.2}%", h.change_pct).green().to_string()
                } else {
                    format!("{:+.2}%", h.change_pct).red().to_string()
                };
                let hot = if h.hot {
                    " HOT".yellow().bold().to_string()
                } else {
                    String::new()
                };
                println!("  {:<12} {} {}{}", h.name, bar, pct, hot);
            }
        }
    }

    // Scan stocks
    let extra = rule
        .as_ref()
        .map_or(String::new(), |r| format!(" + rule `{}`", r.name));
    println!(
        "\n  {} Scanning stocks with 9 strategies{}...\n",
        "⟳".yellow(),
        extra
    );
    let signals = intraday::scan_intraday_with(&client, market, rule.as_ref()).await?;

    // Market regime summary
    let regimes: Vec<_> = signals.iter().map(|s| &s.regime).collect();
    let uptrend = regimes
        .iter()
        .filter(|r| {
            matches!(
                r,
                intraday::MarketRegime::Uptrend | intraday::MarketRegime::StrongUptrend
            )
        })
        .count();
    let downtrend = regimes
        .iter()
        .filter(|r| {
            matches!(
                r,
                intraday::MarketRegime::Downtrend | intraday::MarketRegime::StrongDowntrend
            )
        })
        .count();
    println!(
        "  Trend breadth: {} in uptrend, {} in downtrend, {} ranging\n",
        uptrend.to_string().green(),
        downtrend.to_string().red(),
        signals.len() - uptrend - downtrend
    );

    // Top signals table
    print_section("Signal Scanner");
    println!(
        "  {:<14} {:>8} {:>8} {:>5} {:>6} {:>8} {:>7} {:>5}",
        "Symbol".bold(),
        "Price".bold(),
        "Chg%".bold(),
        "RSI".bold(),
        "Vol".bold(),
        "Regime".bold(),
        "Score".bold(),
        "Agree".bold()
    );
    println!("  {}", "─".repeat(72).dimmed());

    for s in signals.iter().take(15) {
        let chg = if s.change_pct >= 0.0 {
            format!("{:+.2}%", s.change_pct).green().to_string()
        } else {
            format!("{:+.2}%", s.change_pct).red().to_string()
        };
        let rsi_str = s.rsi.map_or("—".into(), |r| {
            let t = format!("{:.0}", r);
            if r < 35.0 {
                t.green().to_string()
            } else if r > 70.0 {
                t.red().to_string()
            } else {
                t
            }
        });
        let regime_str = match s.regime {
            intraday::MarketRegime::StrongUptrend => "▲▲".green().to_string(),
            intraday::MarketRegime::Uptrend => "▲".green().to_string(),
            intraday::MarketRegime::Ranging => "─".yellow().to_string(),
            intraday::MarketRegime::Downtrend => "▼".red().to_string(),
            intraday::MarketRegime::StrongDowntrend => "▼▼".red().to_string(),
        };
        let score_str = if s.score >= 70.0 {
            format!("{:.0}", s.score).green().bold().to_string()
        } else if s.score >= 55.0 {
            format!("{:.0}", s.score).yellow().to_string()
        } else {
            format!("{:.0}", s.score).dimmed().to_string()
        };
        let conf_str = match s.confidence {
            intraday::Confidence::High => "H".green().bold().to_string(),
            intraday::Confidence::Medium => "M".yellow().to_string(),
            intraday::Confidence::Low => "L".dimmed().to_string(),
        };
        println!(
            "  {:<14} {:>8} {:>8} {:>5} {:>6} {:>8} {:>7} {:>5}",
            s.symbol.cyan(),
            format!("{}{:.2}", csym, s.price),
            chg,
            rsi_str,
            if s.volume_known {
                format!("{:.1}x", s.volume_ratio)
            } else {
                "—".to_string()
            },
            regime_str,
            score_str,
            conf_str
        );
    }

    // Which strategies fired for the strongest signals.
    let detailed: Vec<_> = signals
        .iter()
        .filter(|s| s.score >= 50.0 && s.confidence != intraday::Confidence::Low)
        .take(5)
        .collect();
    if detailed.is_empty() {
        println!(
            "\n  {}",
            "No stock has several strategies agreeing right now.".yellow()
        );
    } else {
        print_section("Strategies Behind the Strongest Signals");
        for (i, s) in detailed.iter().enumerate() {
            println!();
            println!(
                "  {}  {} — {} [{} · {} agreement]",
                format!("#{}", i + 1).bold().cyan(),
                s.symbol.bold().cyan(),
                s.name,
                s.regime,
                match s.confidence {
                    intraday::Confidence::High => "HIGH".green().bold().to_string(),
                    intraday::Confidence::Medium => "MEDIUM".yellow().to_string(),
                    intraday::Confidence::Low => "LOW".dimmed().to_string(),
                }
            );
            println!("  {}", "─".repeat(55).dimmed());
            for st in &s.strategies {
                println!(
                    "    {} {} ({:.0}, {}): {}",
                    "→".cyan(),
                    st.name,
                    st.strength,
                    st.direction.lean(),
                    st.reason.dimmed()
                );
            }
        }
    }

    println!("\n  {}", "─".repeat(60).dimmed());
    println!(
        "  {}",
        "Signals describe the price data; they are not recommendations and not financial advice."
            .red()
            .italic()
    );
    println!();
    Ok(())
}

// ── AI-Powered Reports ──

/// Most stocks a long-term scan fetches a year of prices for. Requests are
/// spaced 200 ms apart, so an index of 500 would take minutes.
const LONGTERM_CHART_LIMIT: usize = 60;

/// Long-term scores of `quotes`. Every quote is scored on its fundamentals
/// first; the [`LONGTERM_CHART_LIMIT`] highest then get a year of prices
/// (volatility, Monte Carlo) and their final score. Only those are
/// returned, with a note on stderr when the rest were left out.
pub(super) async fn longterm_scores(
    client: &YahooClient,
    quotes: &[crate::api::Quote],
) -> Vec<longterm::LongTermScore> {
    longterm_scan(client, quotes).await.0
}

/// [`longterm_scores`] plus the quotes the scores were computed from (the
/// finalists' enriched copies, a failed lookup kept as a warning on each),
/// for the provenance of the run.
/// Where one finalist's price history came from: its source when not
/// Yahoo, the date of its last bar, and the chart's warnings.
#[derive(Default)]
struct HistoryInfo {
    source: Option<String>,
    last: Option<chrono::NaiveDate>,
    warnings: Vec<String>,
}

async fn longterm_scan(
    client: &YahooClient,
    quotes: &[crate::api::Quote],
) -> (
    Vec<longterm::LongTermScore>,
    Vec<(crate::api::Quote, HistoryInfo)>,
) {
    use futures_util::StreamExt;
    let mut first: Vec<(&crate::api::Quote, Option<f64>)> = quotes
        .iter()
        .map(|q| (q, longterm::score_for_longterm(q, None).total()))
        .collect();
    if first.len() > LONGTERM_CHART_LIMIT {
        first.sort_by(|a, b| b.1.unwrap_or(f64::MIN).total_cmp(&a.1.unwrap_or(f64::MIN)));
        eprintln!(
            "  \u{24d8} {} stocks scored on fundamentals; the {} highest get a year of prices for the final score.",
            first.len(),
            LONGTERM_CHART_LIMIT
        );
        first.truncate(LONGTERM_CHART_LIMIT);
    }
    futures_util::stream::iter(first.into_iter().map(|(q, _)| async move {
        // The bulk quote has no margins, debt, beta or growth: fetch them
        // for the finalists so quality and safety are scored on data.
        let mut q = q.clone();
        for w in crate::research::enrich_quote(client, &mut q, false).await {
            q.meta.get_or_insert_with(Default::default).warn(w);
        }
        let sym = q.symbol.as_deref().unwrap_or("");
        let mut info = HistoryInfo::default();
        let hist = match client.get_chart(sym, "1y", "1d").await {
            Ok(c) => {
                if let Some(m) = &c.meta {
                    info.source = m.data_source.clone();
                    info.warnings = m.warnings.clone();
                }
                let retained: Vec<_> = c
                    .dated_closes()
                    .into_iter()
                    .filter(|(_, px)| *px > 0.0 && px.is_finite())
                    .collect();
                info.last = retained.last().map(|(d, _)| *d);
                let closes: Vec<f64> = retained.into_iter().map(|(_, px)| px).collect();
                (!closes.is_empty()).then_some(closes)
            }
            Err(e) => {
                info.warnings
                    .push(format!("{sym}: price history unavailable ({e:#})"));
                None
            }
        };
        let score = longterm::score_for_longterm(&q, hist.as_deref());
        (score, (q, info))
    }))
    .buffered(8)
    .collect::<Vec<_>>()
    .await
    .into_iter()
    .unzip()
}

pub async fn cmd_longterm(
    amount: Option<f64>,
    market: Market,
    universe: Option<market::Universe>,
    json: bool,
) -> Result<()> {
    market.require_bot_support("longterm")?;
    let client = YahooClient::new().await?;
    let quotes = super::markets::universe_quotes(&client, market, universe).await?;
    let csym = market.currency_symbol();
    let monthly = amount.unwrap_or(10000.0);

    if json {
        let (mut scores, scored) = longterm_scan(&client, &quotes).await;
        longterm::rank(&mut scores);
        let meta = longterm_meta(&scored, &scores);
        let rows: Vec<serde_json::Value> = scores.iter().map(longterm_json).collect();
        return crate::output::print_json(&serde_json::json!({ "scores": rows, "meta": meta }));
    }

    print_header(&format!("Long-Term Scores — {} Market", market.label()));
    println!(
        "  {} Scoring {} stocks across 6 pillars + Monte Carlo...\n",
        "⟳".yellow(),
        quotes.len()
    );

    let (mut scores, scored) = longterm_scan(&client, &quotes).await;
    longterm::rank(&mut scores);

    print!("{}", longterm::render_report(&scores, monthly, csym));
    println!("  {}", longterm_meta(&scored, &scores).footer().dimmed());
    println!();
    Ok(())
}

/// Provenance of a `longterm` run: the scan's fundamentals, plus how many
/// scored stocks had no price history for their volatility.
fn longterm_meta(
    scored: &[(crate::api::Quote, HistoryInfo)],
    scores: &[longterm::LongTermScore],
) -> crate::provenance::Meta {
    let mut meta = crate::provenance::for_scan(scored.iter().map(|(q, _)| q));
    for (_, h) in scored {
        if let Some(s) = &h.source {
            meta.add_source(s);
        }
        for w in &h.warnings {
            meta.warn(w.clone());
        }
    }
    // The oldest history behind any score, apart from the quote time.
    if let Some(oldest) = scored.iter().filter_map(|(_, h)| h.last).min() {
        meta.history_as_of = Some(oldest.to_string());
    }
    if let Some(w) = volatility_warning(scores) {
        meta.warn(w);
    }
    let no_vol = scores
        .iter()
        .filter(|s| s.monte_carlo_median.is_none())
        .count();
    if no_vol * 2 > scores.len() {
        meta.missing.push("volatility".into());
    }
    meta
}

/// How many scored stocks have no simulated range, split into those with no
/// price history and those whose history was too short to measure volatility.
fn volatility_warning(scores: &[longterm::LongTermScore]) -> Option<String> {
    let missing = |history: bool| {
        scores
            .iter()
            .filter(|s| s.monte_carlo_median.is_none() && s.has_price_history == history)
            .count()
    };
    let (absent, short) = (missing(false), missing(true));
    let mut why = Vec::new();
    if absent > 0 {
        why.push(format!("{absent} with no price history"));
    }
    if short > 0 {
        why.push(format!(
            "{short} with insufficient history to measure volatility"
        ));
    }
    (!why.is_empty()).then(|| {
        format!(
            "volatility missing for {} of {} scored stocks ({})",
            absent + short,
            scores.len(),
            why.join(", ")
        )
    })
}

fn longterm_json(s: &longterm::LongTermScore) -> serde_json::Value {
    serde_json::json!({
        "symbol": s.symbol,
        "name": s.name,
        "price": s.price,
        "currency": s.currency,
        "total_score": s.total(),
        "data_coverage": s.data_coverage,
        "pillars": {
            "valuation": s.pillar_data[0].then_some(s.valuation_score),
            "growth": s.pillar_data[1].then_some(s.growth_score),
            "quality": s.pillar_data[2].then_some(s.quality_score),
            "momentum": s.pillar_data[3].then_some(s.momentum_score),
            "dividend": s.pillar_data[4].then_some(s.dividend_score),
            "safety": s.pillar_data[5].then_some(s.safety_score),
        },
        "raised_by": s.raised_by,
        "lowered_by": s.lowered_by,
        "est_annual_return_percent": s.est_annual_return,
        "simulated_5y_return_percent": {
            "p10": s.monte_carlo_p10,
            "median": s.monte_carlo_median,
            "p90": s.monte_carlo_p90,
        },
    })
}

// ── Tax Calculator ──

pub async fn cmd_report(what: &str, market: Market) -> Result<()> {
    // Asking for a report is the opt-in: a configured cloud provider is used.
    let mut ai = crate::ai::AiClient::connect_explicit().await;
    if !ai.is_available().await {
        bail!("{}", ai.unavailable_reason());
    }

    let client = YahooClient::new().await?;

    match what {
        "intraday" => {
            market.require_bot_support("report intraday")?;
            println!(
                "  {} Generating intraday market notes with AI...\n",
                "⟳".yellow()
            );
            let signals = intraday::scan_intraday(&client, market).await?;
            // Build summary for AI
            let mut data = String::new();
            for s in signals.iter().take(10) {
                let vol = if s.volume_known {
                    format!("{:.1}x", s.volume_ratio)
                } else {
                    "N/A".to_string()
                };
                data.push_str(&format!("{}: price={:.2}, chg={:+.2}%, RSI={}, vol={}, regime={}, score={:.0}, strategies={}\n",
                    s.symbol, s.price, s.change_pct,
                    s.rsi.map_or("N/A".into(), |r| format!("{:.0}", r)),
                    vol, s.regime, s.score,
                    s.strategies.iter().map(|st| st.name).collect::<Vec<_>>().join("+")
                ));
            }
            let report = ai.generate_intraday_report(&data).await?;
            print_header("AI Intraday Market Notes");
            println!();
            print_ai_answer(&report);
            println!();
        }
        "longterm" => {
            println!(
                "  {} Generating long-term research notes...\n",
                "⟳".yellow()
            );
            market.require_bot_support("report longterm")?;
            // Only the 15 largest by market cap go in (the S&P 500 and
            // built-in NIFTY 500 lists are alphabetical).
            let mut quotes = super::markets::universe_quotes(&client, market, None).await?;
            quotes.sort_by(|a, b| {
                b.market_cap
                    .unwrap_or(0.0)
                    .total_cmp(&a.market_cap.unwrap_or(0.0))
            });
            quotes.truncate(15);
            let mut data = String::new();
            for q in quotes.iter().take(15) {
                let sym = q.symbol.as_deref().unwrap_or("?");
                data.push_str(&format!("{}: price={:.2}, P/E={}, fwdP/E={}, div={}, chg={:+.2}%, 50MA={:.2}, 200MA={:.2}\n",
                    sym, q.regular_market_price.unwrap_or(0.0),
                    q.trailing_pe.map_or("N/A".into(), |v| format!("{:.1}", v)),
                    q.forward_pe.map_or("N/A".into(), |v| format!("{:.1}", v)),
                    q.dividend_yield_fraction().map_or("0".into(), |v| format!("{:.2}%", v * 100.0)),
                    q.regular_market_change_percent.unwrap_or(0.0),
                    q.fifty_day_average.unwrap_or(0.0), q.two_hundred_day_average.unwrap_or(0.0),
                ));
            }
            let report = ai.generate_longterm_report(&data).await?;
            print_header("AI Long-Term Research Notes");
            println!();
            print_ai_answer(&report);
            println!();
        }
        "portfolio" => {
            let portfolio = Portfolio::load()?;
            if portfolio.holdings.is_empty() {
                println!("  {}", "Portfolio is empty.".dimmed());
                return Ok(());
            }
            println!("  {} Analyzing your portfolio...\n", "⟳".yellow());
            let symbols: Vec<String> = portfolio
                .holdings
                .iter()
                .map(|h| h.symbol.clone())
                .collect();
            // Funds at their NAV and SGBs from NSE, like `portfolio`; a
            // missing price is N/A, never 0.
            let val = super::portfolio::value_holdings(&client, &symbols, market, None).await?;
            let mut data = String::new();
            for h in &portfolio.holdings {
                let price = val.price(&h.symbol);
                let pnl = match price {
                    Some(p) if h.avg_cost > 0.0 => {
                        format!("{:+.1}%", (p / h.avg_cost - 1.0) * 100.0)
                    }
                    _ => "N/A".into(),
                };
                let name = val
                    .mark(&h.symbol)
                    .and_then(|m| m.name.clone())
                    .map(|n| format!(" ({n})"))
                    .unwrap_or_default();
                data.push_str(&format!(
                    "{}{}: {} {}, avg={:.2}, now={}, P&L={}, P/E={}\n",
                    h.symbol,
                    name,
                    h.shares,
                    crate::offmarket::unit_word(&h.symbol),
                    h.avg_cost,
                    price.map_or("N/A".into(), |p| format!("{p:.2}")),
                    pnl,
                    val.quote(&h.symbol)
                        .and_then(|q| q.trailing_pe)
                        .map_or("N/A".into(), |v| format!("{:.1}", v)),
                ));
            }
            let report = ai.generate_portfolio_report(&data).await?;
            print_header("AI Portfolio Notes");
            println!();
            print_ai_answer(&report);
            println!();
        }
        "stock" => {
            println!("  Usage: stockwise report stock <SYMBOL>");
            println!("  Example: stockwise report stock RELIANCE");
        }
        _ => {
            // Treat as a stock symbol
            let resolved = market::resolve_symbol(what, market);
            println!(
                "  {} Analyzing {} with AI...\n",
                "⟳".yellow(),
                resolved.cyan()
            );
            let quotes = client.get_quote(&[resolved.as_str()]).await?;
            let q = quotes.first().context("Symbol not found")?;
            let stock_data = crate::ai::StockData::from_quote(q);
            let report = ai.analyze_stock(&stock_data).await?;
            print_header(&format!("AI Analysis: {}", resolved));
            println!();
            print_ai_answer(&report);
            println!();
        }
    }

    println!(
        "  {}",
        format!("Generated by {} ({}).", ai.provider().name(), ai.model())
            .dimmed()
            .italic()
    );
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volatility_warning_separates_absent_and_short_history() {
        let mut q = crate::api::Quote::default();
        q.symbol = Some("AAA".into());
        q.trailing_pe = Some(20.0);
        let closes: Vec<f64> = (0..252)
            .map(|i| 100.0 + (i as f64 * 0.07).sin() * 12.0)
            .collect();
        let scores = vec![
            longterm::score_for_longterm(&q, Some(&closes)),
            longterm::score_for_longterm(&q, Some(&[100.0, 101.0])),
            longterm::score_for_longterm(&q, None),
        ];
        assert_eq!(
            volatility_warning(&scores).as_deref(),
            Some(
                "volatility missing for 2 of 3 scored stocks (1 with no price history, 1 with insufficient history to measure volatility)"
            )
        );
        assert_eq!(volatility_warning(&scores[..1]), None);
    }
}
