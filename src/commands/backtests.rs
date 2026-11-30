//! Backtests: one symbol, a portfolio, walk-forward, CPCV, an index's
//! members, and the strategy list.

use super::*;
use backtest::costs::{Brokerage, CostModel, CostPreset};
use backtest::engine::{
    self, Asset, Fill, Metrics, Rebalance, SimConfig, SimResult, Trade, Weights,
};
use backtest::plugin;
use backtest::rules::{self, RegimeFilter, StrategyDef};
use backtest::stats::{self, MonteCarlo, SharpeTest};
use backtest::{Bars, cpcv, universe, walkforward};
use futures_util::StreamExt;
use serde_json::json;

/// Settings shared by every form of `backtest`.
pub struct BacktestOpts {
    /// `-s`: a built-in name, a strategy file name, or `file:PATH`
    pub strategy: String,
    pub params: Vec<(String, f64)>,
    pub costs: CostPreset,
    pub brokerage: Option<Brokerage>,
    pub slippage_bps: Option<f64>,
    pub fill: Fill,
    pub capital: f64,
    /// `--json` (the full result) or `--csv` (the trades).
    pub fmt: Format,
    /// `--deploy-paper NAME`: register the backtest as a paper deployment.
    pub deploy_paper: Option<String>,
    /// `--cash-sweep PCT`: yearly interest on idle cash, in place of the
    /// strategy file's `[cash] yield_pct`.
    pub cash_sweep_pct: Option<f64>,
    /// `--regime`: entry filters on top of the strategy file's `[regime]`.
    pub regime: Vec<RegimeFilter>,
    /// `--monte-carlo`: bootstrap bands of the result.
    pub monte_carlo: bool,
}

impl BacktestOpts {
    /// The strategy with `-P`, `--cash-sweep` and `--regime` applied.
    fn strategy(&self) -> Result<StrategyDef> {
        let mut def = rules::load(&self.strategy)?.with_params(&self.params)?;
        if let Some(y) = self.cash_sweep_pct {
            def.execution.cash_yield_pct = y;
        }
        if !self.regime.is_empty() {
            def = def.with_regime(&self.regime)?;
        }
        Ok(def)
    }

    /// A paper deployment copies the strategy file, so settings that exist
    /// only on the command line can't go with it.
    fn check_deployable(&self) -> Result<()> {
        if self.deploy_paper.is_some() && (self.cash_sweep_pct.is_some() || !self.regime.is_empty())
        {
            bail!(
                "--deploy-paper copies the strategy file: put --cash-sweep and --regime in it as \
                 [cash] yield_pct and [regime] instead"
            );
        }
        Ok(())
    }

    /// Refuse `--deploy-paper` and `--monte-carlo` where `form` has no use
    /// for them.
    fn refuse(&self, form: &str, deploy: bool, monte_carlo: bool) -> Result<()> {
        if deploy && self.deploy_paper.is_some() {
            bail!(
                "--deploy-paper works with `backtest SYMBOL` and `backtest portfolio`, not {form}"
            );
        }
        if monte_carlo && self.monte_carlo {
            bail!(
                "--monte-carlo works with `backtest SYMBOL`, `portfolio`, `walkforward` and \
                 `--universe`, not {form}"
            );
        }
        Ok(())
    }

    /// Monte Carlo bands of an equity curve, when `--monte-carlo` asks.
    fn monte_carlo(
        &self,
        capital: f64,
        times: &[i64],
        equity: &[f64],
        trades: &[Trade],
    ) -> Option<MonteCarlo> {
        self.monte_carlo.then(|| {
            stats::monte_carlo(
                capital,
                times,
                equity,
                trades,
                stats::MONTE_CARLO_SEED,
                stats::MONTE_CARLO_PATHS,
            )
        })
    }

    fn cost_model(&self, symbol: &str, currency: Option<&str>) -> Result<CostModel> {
        let mut m = self
            .costs
            .model_for(symbol, currency)
            .map_err(|e| anyhow::anyhow!(e))?;
        if let Some(b) = self.brokerage {
            m.brokerage = b;
        }
        if let Some(s) = self.slippage_bps {
            m.slippage_bps = s;
        }
        Ok(m)
    }

    fn sim_config(&self, def: &StrategyDef, costs: CostModel, symbols: &[String]) -> SimConfig {
        SimConfig {
            stop_loss_pct: def.stop_loss_pct,
            take_profit_pct: def.take_profit_pct,
            periods_per_year: engine::bars_per_year(symbols.iter().map(String::as_str)),
            execution: def.execution.clone(),
            ..SimConfig::single(self.capital, self.fill, costs)
        }
    }
}

/// Daily bars for `symbol`, with its currency.
async fn fetch_bars(
    client: &impl views::DataSource,
    symbol: &str,
    period: &str,
    market: Market,
) -> Result<(Bars, Option<String>)> {
    let chart = client.chart(symbol, period, "1d").await.with_context(|| {
        format!(
            "No price history for {symbol}{}",
            market::not_found_hint(market)
        )
    })?;
    let currency = chart.meta.as_ref().and_then(|m| m.currency.clone());
    // Dividends count: prices are scaled by Yahoo's adjclose when it is there.
    let bars = Bars::from_chart_total_return(&chart);
    if bars.is_empty() {
        bail!(
            "No price history for {}{}",
            symbol,
            market::not_found_hint(market)
        );
    }
    Ok((bars, currency))
}

/// Longer history for a regime symbol than the backtest's period, so its
/// indicators (a 200-day average) have a value from the first bar on.
fn regime_period(period: &str) -> &'static str {
    match period {
        "1d" | "5d" | "1w" | "1mo" | "3mo" | "6mo" | "ytd" | "1y" => "2y",
        "2y" => "5y",
        "5y" => "10y",
        _ => "max",
    }
}

/// Fetch the daily bars of every symbol the strategy's regime filters read.
/// Prices are as traded (index levels, VIX), not dividend-adjusted.
async fn attach_regime(
    client: &impl views::DataSource,
    def: &mut StrategyDef,
    period: &str,
    market: Market,
) -> Result<()> {
    let symbols: Vec<String> = def.regime_symbols().iter().map(|s| s.to_string()).collect();
    for symbol in symbols {
        let resolved = market::resolve_symbol(&symbol, market);
        let chart = client
            .chart(&resolved, regime_period(period), "1d")
            .await
            .with_context(|| format!("No price history for the [regime] symbol {resolved}"))?;
        let bars = Bars::from_chart(&chart);
        if bars.is_empty() {
            bail!("No price history for the [regime] symbol {resolved}");
        }
        def.attach_regime_bars(&symbol, bars);
    }
    Ok(())
}

/// Refuse to backtest on fewer bars than the strategy needs to warm up.
fn check_history(bars: &Bars, symbol: &str, period: &str, need: usize) -> Result<()> {
    let need = need.max(50);
    if bars.len() < need {
        bail!(
            "Only {} daily bars for {symbol} over {period}; this strategy needs at least {need}. \
             Use a longer period, e.g. -p 5y",
            bars.len()
        );
    }
    Ok(())
}

/// `-₹3,659.70` rather than `₹-3659.70`.
fn money(v: f64, cur: Option<&str>) -> String {
    if v < 0.0 {
        format!("-{}", format_price(-v, cur))
    } else {
        format_price(v, cur)
    }
}

fn signed_pct(v: f64) -> String {
    let s = format!("{v:+.2}%");
    if v >= 0.0 {
        s.green().to_string()
    } else {
        s.red().to_string()
    }
}

fn opt_signed_pct(v: Option<f64>) -> String {
    v.map_or_else(|| "N/A".dimmed().to_string(), signed_pct)
}

fn ratio(v: Option<f64>) -> String {
    v.map_or_else(|| "N/A".dimmed().to_string(), |x| format!("{x:.2}"))
}

/// Add the fields of `extra` (a struct or a JSON object) to the object `out`.
fn extend(out: &mut serde_json::Value, extra: impl serde::Serialize) -> Result<()> {
    if let (Some(o), serde_json::Value::Object(e)) =
        (out.as_object_mut(), serde_json::to_value(extra)?)
    {
        o.extend(e);
    }
    Ok(())
}

fn equity_json(times: &[i64], equity: &[f64]) -> Vec<serde_json::Value> {
    times
        .iter()
        .zip(equity)
        .map(|(t, v)| json!({ "date": backtest::date(*t), "value": v }))
        .collect()
}

fn print_strategy(def: &StrategyDef) {
    // A shared plugin file's name and description are outside text.
    let name = crate::display::clean(&def.name);
    let title = if def.description.is_empty() {
        name.into_owned()
    } else {
        format!("{} — {}", name, crate::display::clean(&def.description))
    };
    print_kv("Strategy", &title);
    if def.plugin.is_some() {
        print_kv(
            "Signals",
            &format!("WASM plugin {} (ABI v{})", def.source, plugin::ABI_VERSION),
        );
    }
    let join = |c: &[String]| {
        let c: Vec<String> = c.iter().map(|x| rules::render(x, &def.params)).collect();
        if c.len() == 1 {
            c[0].clone()
        } else {
            c.iter()
                .map(|x| format!("({x})"))
                .collect::<Vec<_>>()
                .join(" and ")
        }
    };
    if def.plugin.is_none() {
        print_kv("Entry", &join(&def.entry));
    }
    let mut exit = if def.exit.is_empty() {
        Vec::new()
    } else {
        vec![join(&def.exit)]
    };
    if let Some(sl) = def.stop_loss_pct {
        exit.push(format!("stop {sl}%"));
    }
    if let Some(tp) = def.take_profit_pct {
        exit.push(format!("target {tp}%"));
    }
    let x = &def.execution;
    if let Some(t) = x.trailing_stop_pct {
        exit.push(format!("trailing stop {t}%"));
    }
    if let Some(m) = x.trailing_atr_mult {
        exit.push(format!("trailing stop {m}×ATR({})", x.atr_period));
    }
    if !exit.is_empty() {
        print_kv("Exit", &exit.join(" · "));
    }
    if let Some(p) = describe_position(x) {
        print_kv("Position", &p);
    }
    if !def.regime.is_empty() {
        let filters: Vec<String> = def
            .regime
            .iter()
            .map(|r| rules::render(&r.describe(), &def.params))
            .collect();
        print_kv(
            "Regime Filter",
            &format!("enter only while {}", filters.join(" and ")),
        );
    }
    if x.cash_yield_pct > 0.0 {
        print_kv("Idle Cash", &format!("earns {}% a year", x.cash_yield_pct));
    }
    if let Some(t) = x.tax {
        print_kv(
            "Tax on Gains",
            &format!(
                "{}% short-term, {}% long-term (held {}+ days); losses offset later gains",
                t.short_term_pct, t.long_term_pct, t.long_term_days
            ),
        );
    }
    if !def.params.is_empty() {
        print_kv("Parameters", &rules::format_params(&def.params));
    }
}

/// `[position]` in words, or `None` for the default (long, all-in, whole shares).
fn describe_position(x: &engine::Execution) -> Option<String> {
    let mut parts = Vec::new();
    if x.is_short() {
        parts.push(if x.borrow_rate_pct > 0.0 {
            format!("short, borrow fee {}% a year", x.borrow_rate_pct)
        } else {
            "short".to_string()
        });
    }
    match x.sizing {
        engine::Sizing::AllIn => {}
        engine::Sizing::FixedFraction { fraction_pct } => {
            parts.push(format!("{fraction_pct}% of the sleeve per entry"));
        }
        engine::Sizing::AtrRisk { risk_pct, atr_mult } => parts.push(format!(
            "size to lose {risk_pct}% of the sleeve on a {atr_mult}×ATR({}) move",
            x.atr_period
        )),
    }
    if x.fractional {
        parts.push("fractional shares".to_string());
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// A quantity: whole shares as an integer, fractions to six places.
fn qty(q: f64) -> String {
    if q.fract() == 0.0 {
        format!("{q:.0}")
    } else {
        format!("{q:.6}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    }
}

fn print_settings(opts: &BacktestOpts, costs: &CostModel, cur: Option<&str>) {
    let csym = market::currency_symbol(cur);
    let fill = match opts.fill {
        Fill::NextOpen => "next bar's open",
        Fill::Close => "signal bar's close (optimistic)",
    };
    print_kv(
        "Fills",
        &format!("{fill} · capital {}", format_price(opts.capital, cur)),
    );
    print_kv("Costs", &costs.describe(csym));
}

/// Equity curve rescaled so the starting capital is 100.
fn print_chart(equity: &[f64], capital: f64, title: &str) {
    let scaled: Vec<f64> = equity.iter().map(|v| v / capital * 100.0).collect();
    let up = scaled.last().is_some_and(|v| *v >= 100.0);
    println!();
    for line in charts::line_chart(&scaled, 55, 8, if up { "green" } else { "red" }, title) {
        println!("{line}");
    }
}

/// Probabilistic and Deflated Sharpe, when the sample allows them.
fn print_sharpe_test(t: Option<&SharpeTest>) {
    let Some(t) = t else { return };
    print_kv(
        "Probabilistic Sharpe",
        &format!(
            "{:.0}% chance the true Sharpe is above 0 (this sample)",
            t.probabilistic_sharpe * 100.0
        ),
    );
    let trials = if t.trials == 1 {
        "1 parameter set tried".to_string()
    } else {
        format!(
            "{} parameter sets tried; luck alone would show Sharpe {:.2}",
            t.trials, t.expected_max_sharpe
        )
    };
    print_kv(
        "Deflated Sharpe",
        &format!("{:.0}% ({trials})", t.deflated_sharpe * 100.0),
    );
}

/// Cash interest and tax, when the strategy has them.
fn print_carry(r: &SimResult, cur: Option<&str>) {
    if r.interest > 0.0 {
        print_kv("Interest on Idle Cash", &format_price(r.interest, cur));
    }
    if r.costs.borrow > 0.0 {
        print_kv("Borrow Fees (in costs)", &format_price(r.costs.borrow, cur));
    }
    if r.tax > 0.0 {
        print_kv("Tax on Gains", &format_price(r.tax, cur));
    }
}

fn money_band(b: &stats::Band, cur: Option<&str>) -> String {
    format!(
        "P05 {} · P50 {} · P95 {}",
        money(b.p05, cur),
        money(b.p50, cur),
        money(b.p95, cur)
    )
}

fn pct_band(b: &stats::Band) -> String {
    format!(
        "P05 {:+.2}% · P50 {:+.2}% · P95 {:+.2}%",
        b.p05, b.p50, b.p95
    )
}

/// `--monte-carlo`: bands of final equity, CAGR and drawdown.
fn print_monte_carlo(mc: Option<&MonteCarlo>, cur: Option<&str>) {
    let Some(mc) = mc else { return };
    print_section(&format!(
        "Monte Carlo ({} paths, seed {})",
        mc.paths, mc.seed
    ));
    for (label, o) in [("daily returns", &mc.daily), ("trades", &mc.trades)] {
        let Some(o) = o else {
            print_kv(
                &format!("Resampled {label}"),
                &"too few to resample".dimmed().to_string(),
            );
            continue;
        };
        print_kv(
            &format!("Final Equity ({label})"),
            &money_band(&o.final_equity, cur),
        );
        if let Some(c) = &o.cagr_pct {
            print_kv(&format!("CAGR ({label})"), &pct_band(c));
        }
        print_kv(
            &format!("Max Drawdown ({label})"),
            &format!(
                "P05 {:.2}% · P50 {:.2}% · P95 {:.2}%",
                o.max_drawdown_pct.p05, o.max_drawdown_pct.p50, o.max_drawdown_pct.p95
            ),
        );
        print_kv(
            &format!("Ends Below Capital ({label})"),
            &format!("{:.0}% of paths", o.loss_probability_pct),
        );
    }
    println!(
        "  {}",
        "Draws with replacement from this backtest's own results: the spread luck and order \
         alone could give the same edge, not a forecast."
            .dimmed()
    );
}

/// How many entry signals the regime filters turned off.
fn print_regime_blocked(def: &StrategyDef, blocked: usize) {
    if !def.regime.is_empty() {
        print_kv("Blocked by Regime", &format!("{blocked} entry signal(s)"));
    }
}

/// JSON fields for the regime filter and Monte Carlo, present only when
/// they apply.
fn v2_json(def: &StrategyDef, regime_blocked: usize, mc: Option<&MonteCarlo>) -> serde_json::Value {
    let mut o = serde_json::Map::new();
    if !def.regime.is_empty() {
        o.insert("regime_blocked_entries".into(), json!(regime_blocked));
    }
    if let Some(mc) = mc {
        o.insert("monte_carlo".into(), json!(mc));
    }
    serde_json::Value::Object(o)
}

/// JSON fields for cash interest, tax and the Sharpe test, present only
/// when they apply.
fn extras_json(r: &SimResult, test: Option<&SharpeTest>) -> serde_json::Value {
    let mut o = serde_json::Map::new();
    if r.interest != 0.0 {
        o.insert("cash_interest".into(), json!(r.interest));
    }
    if r.tax != 0.0 {
        o.insert("tax_paid".into(), json!(r.tax));
    }
    if let Some(t) = test {
        o.insert("sharpe_test".into(), json!(t));
    }
    serde_json::Value::Object(o)
}

fn print_risk(m: &Metrics) {
    print_kv("CAGR", &opt_signed_pct(m.cagr_pct));
    print_kv(
        "Max Drawdown",
        &format!("-{:.2}%", m.max_drawdown_pct).red().to_string(),
    );
    print_kv(
        "Sharpe / Sortino",
        &format!("{} / {}", ratio(m.sharpe), ratio(m.sortino)),
    );
    print_kv(
        "Exposure",
        &format!("{:.0}% invested on average", m.exposure_pct),
    );
}

fn print_costs(net: &Metrics, gross: &Metrics, capital: f64, cur: Option<&str>) {
    print_kv(
        "Net Return (after costs)",
        &signed_pct(net.total_return_pct).bold().to_string(),
    );
    print_kv(
        "Gross Return (no costs)",
        &signed_pct(gross.total_return_pct),
    );
    print_kv(
        "Costs Paid",
        &format!(
            "{} ({:.2}% of capital)",
            format_price(net.costs, cur),
            net.costs / capital * 100.0
        ),
    );
}

fn print_trade_stats(m: &Metrics, skipped: usize) {
    let wins = m
        .win_rate_pct
        .map_or(String::new(), |w| format!(" ({w:.0}% winners)"));
    print_kv("Trades", &format!("{}{wins}", m.trades));
    if m.trades > 0 {
        print_kv(
            "Avg Win / Avg Loss",
            &format!(
                "{} / {}",
                opt_signed_pct(m.avg_win_pct),
                opt_signed_pct(m.avg_loss_pct)
            ),
        );
        print_kv("Profit Factor", &ratio(m.profit_factor));
    }
    if skipped > 0 {
        print_kv(
            "Skipped Entries",
            &format!("{skipped} (capital below one share)")
                .yellow()
                .to_string(),
        );
    }
}

fn print_trades(trades: &[Trade], cur: Option<&str>, with_symbol: bool) {
    if trades.is_empty() {
        return;
    }
    print_section("Recent Trades");
    let sym_col = if with_symbol { 14 } else { 0 };
    println!(
        "  {:<sym_col$}{:<11} {:<11} {:>6} {:>11} {:>11} {:>9}  {}",
        if with_symbol { "Symbol" } else { "" }.bold(),
        "Entry".bold(),
        "Exit".bold(),
        "Qty".bold(),
        "Entry Px".bold(),
        "Exit Px".bold(),
        "Net".bold(),
        "Reason".bold(),
    );
    for t in trades.iter().rev().take(10) {
        let sym = if with_symbol {
            format!("{:<14}", t.symbol)
        } else {
            String::new()
        };
        let reason = match t.exit_reason {
            engine::ExitReason::Signal => "signal",
            engine::ExitReason::StopLoss => "stop",
            engine::ExitReason::TrailingStop => "trailing",
            engine::ExitReason::TakeProfit => "target",
            engine::ExitReason::Rebalance => "rebalance",
            engine::ExitReason::EndOfData => "still open",
        };
        // Pad before colouring so ANSI codes don't break the alignment.
        let net = format!("{:>9}", format!("{:+.2}%", t.return_pct));
        let net = if t.net_pnl >= 0.0 {
            net.green()
        } else {
            net.red()
        };
        println!(
            "  {sym}{:<11} {:<11} {:>6} {:>11} {:>11} {}  {}",
            t.entry_date,
            t.exit_date,
            qty(t.qty),
            format_price(t.entry_price, cur),
            format_price(t.exit_price, cur),
            net,
            reason.dimmed()
        );
    }
}

fn footer() {
    println!(
        "\n  {}",
        "Backtests use historical data. Past results ≠ future performance."
            .dimmed()
            .italic()
    );
    println!();
}

fn single(symbol: &str, bars: &Bars, def: &StrategyDef, cfg: &SimConfig) -> Result<SimResult> {
    let signals = def.compile()?.signals(bars)?;
    Ok(engine::simulate(
        &[Asset {
            symbol,
            bars,
            signals: &signals,
        }],
        cfg,
    ))
}

/// Trades as CSV rows (`--csv`): one row per round trip, oldest exit first.
impl CsvRow for engine::Trade {
    const COLUMNS: &'static [&'static str] = &[
        "symbol",
        "entry_date",
        "exit_date",
        "qty",
        "entry_price",
        "exit_price",
        "gross_pnl",
        "costs",
        "net_pnl",
        "pnl_percent",
        "bars_held",
        "exit_reason",
    ];
}

/// `backtest SYMBOL --json`. Headline numbers are after costs;
/// `gross_return_percent` is the same rules without them.
pub(crate) fn single_json(
    symbol: &str,
    currency: Option<&str>,
    period: &str,
    bars: &Bars,
    def: &StrategyDef,
    opts: &BacktestOpts,
    costs: &CostModel,
    net: &SimResult,
    gross: &Metrics,
    buy_hold_pct: f64,
    sharpe_test: Option<&SharpeTest>,
) -> Result<serde_json::Value> {
    let m = net.metrics();
    let mut out = json!({
        "symbol": symbol,
        "currency": currency,
        "strategy": def.name,
        "period": period,
        "interval": "1d",
        "bars": bars.len(),
        "start": backtest::date(bars.time[0]),
        "end": backtest::date(bars.time[bars.len() - 1]),
        "fill": opts.fill,
        "capital": opts.capital,
    });
    extend(&mut out, &m)?;
    extend(
        &mut out,
        json!({
            "gross_return_percent": gross.total_return_pct,
            "buy_hold_return_percent": buy_hold_pct,
            "alpha_percent": m.total_return_pct - buy_hold_pct,
            "skipped_entries": net.skipped_entries,
            "costs": net.costs,
            "cost_model": costs,
            "rules": def,
            "trades": net.trades,
            "equity": equity_json(&net.times, &net.equity),
        }),
    )?;
    extend(&mut out, extras_json(net, sharpe_test))?;
    Ok(out)
}

// ── backtest SYMBOL ──

/// One symbol backtested with and without costs, next to buy and hold.
pub(crate) struct SingleRun {
    pub(crate) resolved: String,
    pub(crate) currency: Option<String>,
    pub(crate) bars: Bars,
    pub(crate) def: StrategyDef,
    pub(crate) costs: CostModel,
    pub(crate) net: SimResult,
    pub(crate) gross: SimResult,
    pub(crate) buy_hold_pct: f64,
    pub(crate) sharpe_test: Option<SharpeTest>,
    /// Entry signals the regime filters turned off.
    pub(crate) regime_blocked: usize,
    pub(crate) monte_carlo: Option<MonteCarlo>,
}

impl SingleRun {
    /// `backtest SYMBOL --json`.
    pub(crate) fn json(&self, period: &str, opts: &BacktestOpts) -> Result<serde_json::Value> {
        let mut out = single_json(
            &self.resolved,
            self.currency.as_deref(),
            period,
            &self.bars,
            &self.def,
            opts,
            &self.costs,
            &self.net,
            &self.gross.metrics(),
            self.buy_hold_pct,
            self.sharpe_test.as_ref(),
        )?;
        extend(
            &mut out,
            v2_json(&self.def, self.regime_blocked, self.monte_carlo.as_ref()),
        )?;
        Ok(out)
    }
}

/// Backtest `opts.strategy` on `symbol`'s daily bars from `src`.
pub(crate) async fn run_single(
    src: &impl views::DataSource,
    symbol: &str,
    period: &str,
    opts: &BacktestOpts,
    market: Market,
) -> Result<SingleRun> {
    let mut def = opts.strategy()?;
    let resolved = market::resolve_symbol(symbol, market);
    let (bars, currency) = fetch_bars(src, &resolved, period, market).await?;
    attach_regime(src, &mut def, period, market).await?;
    check_history(&bars, &resolved, period, def.compile()?.lookback() + 10)?;

    let costs = opts.cost_model(&resolved, currency.as_deref())?;
    let cfg = opts.sim_config(&def, costs.clone(), std::slice::from_ref(&resolved));
    let net = single(&resolved, &bars, &def, &cfg)?;
    let gross = single(&resolved, &bars, &def, &cfg.gross())?;
    let buy_hold_pct = backtest::buy_and_hold_pct(&bars).unwrap_or(0.0);
    let trials = stats::grid_trials(&def, &[(&resolved, &bars)], &cfg)?;
    let sharpe_test = stats::sharpe_test(&stats::curve(&net), &trials, cfg.periods_per_year);
    let regime_blocked = if def.regime.is_empty() {
        0
    } else {
        def.compile()?.signals_counted(&bars)?.1
    };
    let monte_carlo = opts.monte_carlo(net.capital, &net.times, &net.equity, &net.trades);
    Ok(SingleRun {
        resolved,
        currency,
        bars,
        def,
        costs,
        net,
        gross,
        buy_hold_pct,
        sharpe_test,
        regime_blocked,
        monte_carlo,
    })
}

/// `--deploy-paper NAME` after `backtest SYMBOL`: keep forward-testing the
/// strategy on paper (`sim deploy`, `sim drift`).
fn deploy_single(
    name: &str,
    run: &SingleRun,
    opts: &BacktestOpts,
    market: Market,
) -> Result<crate::shadow::Deployment> {
    let symbols = std::slice::from_ref(&run.resolved);
    let cfg = opts.sim_config(&run.def, run.costs.clone(), symbols);
    crate::shadow::register(
        crate::shadow::Registration {
            name,
            market,
            symbols,
            currency: run.currency.as_deref(),
            strategy: crate::shadow::StrategyCopy::from_def(
                &opts.strategy,
                &opts.params,
                &run.def,
            )?,
            def: &run.def,
            cfg: &cfg,
            bars: vec![&run.bars],
            result: &run.net,
        },
        chrono::Utc::now(),
    )
}

pub async fn cmd_backtest(
    symbol: &str,
    period: &str,
    opts: BacktestOpts,
    market: Market,
) -> Result<()> {
    // Strategy errors need no network.
    let def = opts.strategy()?;
    opts.check_deployable()?;
    if let Some(name) = &opts.deploy_paper {
        crate::shadow::check_new(name, &def)?;
    }
    let client = YahooClient::new().await?;
    let run = run_single(&client, symbol, period, &opts, market).await?;
    let deployed = match &opts.deploy_paper {
        Some(name) => Some(deploy_single(name, &run, &opts, market)?),
        None => None,
    };
    if opts.fmt == Format::Json {
        output::print_json(&run.json(period, &opts)?)?;
        if let Some(d) = &deployed {
            print_deployed(d, opts.fmt);
        }
        return Ok(());
    }
    let SingleRun {
        resolved,
        currency,
        bars,
        def,
        costs,
        net,
        gross,
        buy_hold_pct: bh,
        sharpe_test,
        regime_blocked,
        monte_carlo,
    } = run;
    let cur = currency.as_deref();
    let (m, gm) = (net.metrics(), gross.metrics());

    if opts.fmt == Format::Csv {
        output::print_csv(&net.trades)?;
        if let Some(d) = &deployed {
            print_deployed(d, opts.fmt);
        }
        return Ok(());
    }

    print_header(&format!(
        "Backtest: {} — {} ({}, {} → {})",
        resolved,
        def.name,
        period,
        backtest::date(bars.time[0]),
        backtest::date(bars.time[bars.len() - 1]),
    ));
    print_strategy(&def);
    print_settings(&opts, &costs, cur);
    print_chart(
        &net.equity,
        opts.capital,
        "Equity after costs (start = 100)",
    );

    print_section("Performance");
    print_costs(&m, &gm, opts.capital, cur);
    print_kv("Buy & Hold Return", &signed_pct(bh));
    print_kv(
        "Alpha (net vs B&H)",
        &signed_pct(m.total_return_pct - bh).bold().to_string(),
    );
    print_carry(&net, cur);
    print_risk(&m);
    print_sharpe_test(sharpe_test.as_ref());

    print_section("Trade Statistics");
    print_trade_stats(&m, net.skipped_entries);
    print_regime_blocked(&def, regime_blocked);
    print_trades(&net.trades, cur, false);
    print_monte_carlo(monte_carlo.as_ref(), cur);
    if let Some(d) = &deployed {
        print_deployed(d, opts.fmt);
    }

    let mut ai = crate::ai::AiClient::connect().await;
    if ai.auto_available().await {
        let data = format!(
            "Strategy: {} ({}), Period: {}, Net return after Indian/US trading costs: {:.2}%, \
             Gross: {:.2}%, Buy&Hold: {:.2}%, Win rate: {}, Trades: {}, Max DD: {:.1}%, Sharpe: {}",
            def.name,
            def.description,
            period,
            m.total_return_pct,
            gm.total_return_pct,
            bh,
            m.win_rate_pct.map_or("N/A".into(), |w| format!("{w:.0}%")),
            m.trades,
            m.max_drawdown_pct,
            m.sharpe.map_or("N/A".into(), |s| format!("{s:.2}"))
        );
        print_section(&format!("AI Interpretation ({})", ai.provider().name()));
        if let Ok(interp) = ai.interpret_backtest(&data).await {
            print_ai_answer(&interp);
        }
    }
    footer();
    Ok(())
}

// ── backtest portfolio ──

pub async fn cmd_backtest_portfolio(
    symbols: &[String],
    weights: Weights,
    rebalance: Rebalance,
    period: &str,
    opts: BacktestOpts,
    market: Market,
) -> Result<()> {
    let mut def = opts.strategy()?;
    let lookback = def.compile()?.lookback();
    let resolved = resolve_symbols(symbols, market);
    for (i, s) in resolved.iter().enumerate() {
        if resolved[..i].contains(s) {
            bail!("{s} is listed twice");
        }
    }
    let initial = weights
        .initial(resolved.len())
        .map_err(|e| anyhow::anyhow!(e))?;
    if def.execution.is_short() && rebalance != Rebalance::None {
        bail!(
            "--rebalance works with long strategies only; this strategy sells short \
             ([position] side = \"short\")"
        );
    }
    if weights == Weights::InverseVol && rebalance == Rebalance::None {
        bail!(
            "--weights inverse-vol needs --rebalance monthly or quarterly: weights come from the \
             trailing 63 days at each rebalance"
        );
    }
    opts.check_deployable()?;
    if let Some(name) = &opts.deploy_paper {
        crate::shadow::check_new(name, &def)?;
    }

    let client = YahooClient::new().await?;
    let mut data = Vec::new();
    for s in &resolved {
        let (bars, cur) = fetch_bars(&client, s, period, market).await?;
        check_history(&bars, s, period, lookback + 10)?;
        data.push((bars, cur));
    }
    attach_regime(&client, &mut def, period, market).await?;
    let strategy = def.compile()?;
    let currency = data[0].1.clone();
    if data.iter().any(|(_, c)| *c != currency) {
        let list: Vec<String> = resolved
            .iter()
            .zip(&data)
            .map(|(s, (_, c))| format!("{s} {}", c.as_deref().unwrap_or("?")))
            .collect();
        bail!(
            "Mixed currencies ({}). A portfolio backtest needs every symbol in one currency",
            list.join(", ")
        );
    }
    let cur = currency.as_deref();
    let (signals, blocked): (Vec<_>, Vec<usize>) = resolved
        .iter()
        .zip(&data)
        .map(|(s, (b, _))| {
            strategy
                .signals_counted(b)
                .with_context(|| format!("signals for {s}"))
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .unzip();
    let regime_blocked: usize = blocked.iter().sum();
    let assets: Vec<Asset> = resolved
        .iter()
        .zip(&data)
        .zip(&signals)
        .map(|((s, (bars, _)), signals)| Asset {
            symbol: s,
            bars,
            signals,
        })
        .collect();

    // One cost model for the whole portfolio: every symbol must agree on it.
    let costs = opts.cost_model(&resolved[0], cur)?;
    for s in &resolved[1..] {
        if opts.cost_model(s, cur)? != costs {
            bail!(
                "{} and {s} need different cost models (stocks, crypto and FX are charged \
                 differently). Pass one with --costs, or backtest them separately",
                resolved[0]
            );
        }
    }
    let cfg = SimConfig {
        weights: weights.clone(),
        rebalance,
        ..opts.sim_config(&def, costs.clone(), &resolved)
    };
    let net = engine::simulate(&assets, &cfg);
    let gross = engine::simulate(&assets, &cfg.gross());
    let data_refs: Vec<(&str, &Bars)> = resolved
        .iter()
        .zip(&data)
        .map(|(s, (b, _))| (s.as_str(), b))
        .collect();
    let trials = stats::grid_trials(&def, &data_refs, &cfg)?;
    let sharpe_test = stats::sharpe_test(&stats::curve(&net), &trials, cfg.periods_per_year);
    let (m, gm) = (net.metrics(), gross.metrics());
    let monte_carlo = opts.monte_carlo(net.capital, &net.times, &net.equity, &net.trades);
    let bh: f64 = data
        .iter()
        .zip(&initial)
        .map(|((b, _), w)| w * backtest::buy_and_hold_pct(b).unwrap_or(0.0))
        .sum();
    let deployed = match &opts.deploy_paper {
        Some(name) => Some(crate::shadow::register(
            crate::shadow::Registration {
                name,
                market,
                symbols: &resolved,
                currency: cur,
                strategy: crate::shadow::StrategyCopy::from_def(
                    &opts.strategy,
                    &opts.params,
                    &def,
                )?,
                def: &def,
                cfg: &cfg,
                bars: data.iter().map(|(b, _)| b).collect(),
                result: &net,
            },
            chrono::Utc::now(),
        )?),
        None => None,
    };

    if opts.fmt == Format::Csv {
        output::print_csv(&net.trades)?;
        if let Some(d) = &deployed {
            print_deployed(d, opts.fmt);
        }
        return Ok(());
    }
    if opts.fmt == Format::Json {
        let mut out = json!({
            "symbols": resolved,
            "currency": currency,
            "strategy": def.name,
            "period": period,
            "interval": "1d",
            "weights": weights,
            "rebalance": rebalance,
            "rebalances": net.rebalances,
            "fill": opts.fill,
            "capital": opts.capital,
        });
        extend(&mut out, &m)?;
        extend(
            &mut out,
            json!({
                "gross_return_percent": gm.total_return_pct,
                "buy_hold_return_percent": bh,
                "alpha_percent": m.total_return_pct - bh,
                "skipped_entries": net.skipped_entries,
                "costs": net.costs,
                "cost_model": costs,
                "rules": def,
                "per_symbol": net.assets,
                "trades": net.trades,
                "equity": equity_json(&net.times, &net.equity),
            }),
        )?;
        extend(&mut out, extras_json(&net, sharpe_test.as_ref()))?;
        extend(
            &mut out,
            v2_json(&def, regime_blocked, monte_carlo.as_ref()),
        )?;
        output::print_json(&out)?;
        if let Some(d) = &deployed {
            print_deployed(d, opts.fmt);
        }
        return Ok(());
    }

    print_header(&format!(
        "Portfolio Backtest: {} symbols — {} ({})",
        resolved.len(),
        def.name,
        period
    ));
    print_strategy(&def);
    let w = match &weights {
        Weights::Equal => "equal".to_string(),
        Weights::InverseVol => "inverse volatility (trailing 63 days)".to_string(),
        Weights::Fixed(_) => "fixed".to_string(),
    };
    let reb = match rebalance {
        Rebalance::None => "never".to_string(),
        r => format!("{} ({} times)", value_label(r), net.rebalances),
    };
    print_kv("Weights / Rebalance", &format!("{w} / {reb}"));
    print_settings(&opts, &costs, cur);
    print_chart(
        &net.equity,
        opts.capital,
        "Portfolio equity after costs (start = 100)",
    );

    print_section("Performance");
    print_costs(&m, &gm, opts.capital, cur);
    print_kv("Buy & Hold (same weights)", &signed_pct(bh));
    print_kv(
        "Alpha (net vs B&H)",
        &signed_pct(m.total_return_pct - bh).bold().to_string(),
    );
    print_carry(&net, cur);
    print_risk(&m);
    print_sharpe_test(sharpe_test.as_ref());
    print_trade_stats(&m, net.skipped_entries);
    print_regime_blocked(&def, regime_blocked);

    print_section("Per Symbol");
    println!(
        "  {:<14} {:>7} {:>7} {:>7} {:>14} {:>13} {:>9}",
        "Symbol".bold(),
        "Weight".bold(),
        "Trades".bold(),
        "Win %".bold(),
        "Net P&L".bold(),
        "Contribution".bold(),
        "Held".bold(),
    );
    for a in &net.assets {
        let contrib = format!("{:>13}", format!("{:+.2}%", a.contribution_pct));
        let contrib = if a.contribution_pct >= 0.0 {
            contrib.green()
        } else {
            contrib.red()
        };
        println!(
            "  {:<14} {:>6.0}% {:>7} {:>7} {:>14} {} {:>8.0}%",
            a.symbol,
            a.initial_weight * 100.0,
            a.trades,
            a.win_rate_pct.map_or("—".into(), |w| format!("{w:.0}%")),
            money(a.pnl, cur),
            contrib,
            a.exposure_pct
        );
    }
    print_trades(&net.trades, cur, true);
    print_monte_carlo(monte_carlo.as_ref(), cur);
    if let Some(d) = &deployed {
        print_deployed(d, opts.fmt);
    }
    footer();
    Ok(())
}

fn value_label(r: Rebalance) -> &'static str {
    match r {
        Rebalance::None => "never",
        Rebalance::Monthly => "monthly",
        Rebalance::Quarterly => "quarterly",
    }
}

// ── backtest walkforward ──

pub async fn cmd_backtest_walkforward(
    symbol: &str,
    train: walkforward::Window,
    test: walkforward::Window,
    period: &str,
    opts: BacktestOpts,
    market: Market,
) -> Result<()> {
    if opts.deploy_paper.is_some() {
        bail!(
            "--deploy-paper works with `backtest SYMBOL` and `backtest portfolio`: walk-forward \
             changes parameters every window, so there is no single rulebook to deploy"
        );
    }
    let mut def = opts.strategy()?;
    let resolved = market::resolve_symbol(symbol, market);
    let client = YahooClient::new().await?;
    let (bars, currency) = fetch_bars(&client, &resolved, period, market).await?;
    attach_regime(&client, &mut def, period, market).await?;
    let cur = currency.as_deref();
    let costs = opts.cost_model(&resolved, cur)?;
    let cfg = opts.sim_config(&def, costs.clone(), std::slice::from_ref(&resolved));
    // Window lengths count bars: trading days for stocks, every day for crypto.
    let (train, test) = (
        train.bars(cfg.periods_per_year),
        test.bars(cfg.periods_per_year),
    );
    let wf = walkforward::run(&def, &resolved, &bars, train, test, &cfg)?;
    let monte_carlo = opts.monte_carlo(opts.capital, &wf.times, &wf.equity, &wf.trades);

    if opts.fmt == Format::Csv {
        return output::print_csv(&wf.trades);
    }
    if opts.fmt == Format::Json {
        let mut out = json!({
            "symbol": resolved,
            "currency": currency,
            "strategy": def.name,
            "period": period,
            "interval": "1d",
            "fill": opts.fill,
            "capital": opts.capital,
            "cost_model": costs,
            "rules": def,
        });
        extend(&mut out, &wf)?;
        extend(
            &mut out,
            json!({ "equity": equity_json(&wf.times, &wf.equity) }),
        )?;
        if let Some(mc) = &monte_carlo {
            extend(&mut out, json!({ "monte_carlo": mc }))?;
        }
        return output::print_json(&out);
    }

    print_header(&format!(
        "Walk-Forward: {} — {} ({})",
        resolved, def.name, period
    ));
    print_strategy(&def);
    print_kv(
        "Windows",
        &format!(
            "train {} / test {} trading days, rolling; {} parameter set{} per window",
            train,
            test,
            wf.combos,
            if wf.combos == 1 { "" } else { "s" }
        ),
    );
    if def.grid.is_empty() {
        print_kv(
            "Note",
            &"no [grid] in this strategy — nothing to tune, so this checks stability only"
                .yellow()
                .to_string(),
        );
    }
    print_settings(&opts, &costs, cur);
    print_chart(
        &wf.equity,
        opts.capital,
        "Out-of-sample equity after costs (start = 100)",
    );

    print_section("Windows (in-sample → out-of-sample)");
    let tuned: Vec<&String> = def.grid.keys().collect();
    println!(
        "  {:<23} {:<22} {:>10} {:>7} {:>9} {:>8} {:>7}",
        "Test window".bold(),
        "Chosen".bold(),
        "IS /yr".bold(),
        "IS Shp".bold(),
        "OOS".bold(),
        "OOS Shp".bold(),
        "Trades".bold(),
    );
    for f in &wf.folds {
        let chosen: Vec<String> = tuned
            .iter()
            .map(|k| format!("{k}={}", f.params[*k]))
            .collect();
        let chosen = if chosen.is_empty() {
            "—".to_string()
        } else {
            chosen.join(" ")
        };
        let oos = format!("{:>9}", format!("{:+.2}%", f.out_of_sample.return_pct));
        let oos = if f.out_of_sample.return_pct >= 0.0 {
            oos.green()
        } else {
            oos.red()
        };
        println!(
            "  {:<23} {:<22} {:>10} {:>7} {} {:>8} {:>7}",
            format!("{} → {}", f.out_of_sample.start, f.out_of_sample.end),
            chosen,
            f.in_sample
                .annualised_pct
                .map_or("N/A".into(), |v| format!("{v:+.1}%")),
            f.in_sample
                .sharpe
                .map_or("N/A".into(), |v| format!("{v:.2}")),
            oos,
            f.out_of_sample
                .sharpe
                .map_or("N/A".into(), |v| format!("{v:.2}")),
            f.out_of_sample.trades,
        );
    }

    let m = &wf.out_of_sample;
    print_section("Out-of-Sample Result");
    print_kv(
        "Net Return (after costs)",
        &signed_pct(m.total_return_pct).bold().to_string(),
    );
    print_kv(
        "Gross Return (no costs)",
        &signed_pct(wf.out_of_sample_gross_return_pct),
    );
    print_kv(
        "Costs Paid",
        &format!(
            "{} ({:.2}% of capital)",
            format_price(m.costs, cur),
            m.costs / opts.capital * 100.0
        ),
    );
    print_risk(m);
    print_trade_stats(m, 0);

    print_section("Overfitting Check");
    print_kv(
        "In-Sample (avg/yr)",
        &format!(
            "{}  Sharpe {}",
            opt_signed_pct(wf.in_sample_annualised_pct),
            ratio(wf.in_sample_sharpe)
        ),
    );
    print_kv(
        "Out-of-Sample (/yr)",
        &format!(
            "{}  Sharpe {}",
            opt_signed_pct(wf.out_of_sample_annualised_pct),
            ratio(m.sharpe)
        ),
    );
    print_kv(
        "Walk-Forward Efficiency",
        &wf.efficiency
            .map_or("N/A".dimmed().to_string(), |e| format!("{:.0}%", e * 100.0)),
    );
    let verdict = match wf.verdict {
        walkforward::Verdict::Robust => "ROBUST".green().bold(),
        walkforward::Verdict::Degraded => "DEGRADED".yellow().bold(),
        walkforward::Verdict::LikelyOverfit => "LIKELY OVERFIT".red().bold(),
        walkforward::Verdict::NoEdge => "NO EDGE".red().bold(),
        walkforward::Verdict::Inconclusive => "INCONCLUSIVE".dimmed().bold(),
    };
    print_kv("Verdict", &format!("{verdict} — {}", wf.verdict_reason));
    print_sharpe_test(wf.sharpe_test.as_ref());
    print_monte_carlo(monte_carlo.as_ref(), cur);
    footer();
    Ok(())
}

// ── backtest cpcv ──

/// `backtest cpcv --csv`: one row per split.
#[derive(Serialize)]
struct SplitCsv {
    split: usize,
    /// Test groups, numbered from 1, space-separated.
    test_groups: String,
    /// `name=value` pairs, space-separated.
    params: String,
    train_bars: usize,
    test_bars: usize,
    in_sample_sharpe: f64,
    out_of_sample_sharpe: f64,
    out_of_sample_rank: f64,
    logit: Option<f64>,
}

impl CsvRow for SplitCsv {
    const COLUMNS: &'static [&'static str] = &[
        "split",
        "test_groups",
        "params",
        "train_bars",
        "test_bars",
        "in_sample_sharpe",
        "out_of_sample_sharpe",
        "out_of_sample_rank",
        "logit",
    ];
}

pub async fn cmd_backtest_cpcv(
    symbol: &str,
    settings: cpcv::Settings,
    period: &str,
    opts: BacktestOpts,
    market: Market,
) -> Result<()> {
    opts.refuse("`backtest cpcv`", true, true)?;
    let mut def = opts.strategy()?;
    let resolved = market::resolve_symbol(symbol, market);
    let client = YahooClient::new().await?;
    let (bars, currency) = fetch_bars(&client, &resolved, period, market).await?;
    attach_regime(&client, &mut def, period, market).await?;
    let cur = currency.as_deref();
    let costs = opts.cost_model(&resolved, cur)?;
    let cfg = opts.sim_config(&def, costs.clone(), std::slice::from_ref(&resolved));
    let cv = cpcv::run(&def, &resolved, &bars, &cfg, settings)?;

    if opts.fmt == Format::Csv {
        let rows: Vec<SplitCsv> = cv
            .splits
            .iter()
            .enumerate()
            .map(|(i, s)| SplitCsv {
                split: i + 1,
                test_groups: s
                    .test_groups
                    .iter()
                    .map(|g| g.to_string())
                    .collect::<Vec<_>>()
                    .join(" "),
                params: rules::format_params(&s.params),
                train_bars: s.train_bars,
                test_bars: s.test_bars,
                in_sample_sharpe: s.in_sample_sharpe,
                out_of_sample_sharpe: s.out_of_sample_sharpe,
                out_of_sample_rank: s.out_of_sample_rank,
                logit: s.logit,
            })
            .collect();
        return output::print_csv(&rows);
    }
    if opts.fmt == Format::Json {
        let mut out = json!({
            "symbol": resolved,
            "currency": currency,
            "strategy": def.name,
            "period": period,
            "interval": "1d",
            "fill": opts.fill,
            "capital": opts.capital,
            "cost_model": costs,
            "rules": def,
        });
        extend(&mut out, &cv)?;
        return output::print_json(&out);
    }

    print_header(&format!(
        "Purged Cross-Validation: {} — {} ({})",
        resolved, def.name, period
    ));
    print_strategy(&def);
    print_kv(
        "Splits",
        &format!(
            "{} groups of ~{} bars, {} tested at a time: {} splits, {} paths ({} → {})",
            cv.groups,
            cv.bars / cv.groups,
            cv.test_groups,
            cv.splits.len(),
            cv.paths.len(),
            cv.start,
            cv.end
        ),
    );
    print_kv(
        "Purge / Embargo",
        &format!(
            "{} / {} bars dropped from training before / after each test group",
            cv.purge_bars, cv.embargo_bars
        ),
    );
    print_kv(
        "Parameter Sets",
        &format!("{} tried in every split", cv.combos),
    );
    if def.grid.is_empty() {
        print_kv(
            "Note",
            &"no [grid] in this strategy — nothing is chosen, so this checks stability only"
                .yellow()
                .to_string(),
        );
    }
    print_settings(&opts, &costs, cur);

    print_section("Splits (train → test)");
    let tuned: Vec<&String> = def.grid.keys().collect();
    println!(
        "  {:<12} {:<26} {:>7} {:>8} {:>9}",
        "Test groups".bold(),
        "Chosen".bold(),
        "IS Shp".bold(),
        "OOS Shp".bold(),
        "OOS rank".bold(),
    );
    for s in &cv.splits {
        let groups: Vec<String> = s.test_groups.iter().map(|g| g.to_string()).collect();
        let chosen: Vec<String> = tuned
            .iter()
            .map(|k| format!("{k}={}", s.params[*k]))
            .collect();
        let chosen = if chosen.is_empty() {
            "—".to_string()
        } else {
            chosen.join(" ")
        };
        let oos = format!("{:>8.2}", s.out_of_sample_sharpe);
        let oos = if s.out_of_sample_sharpe >= 0.0 {
            oos.green()
        } else {
            oos.red()
        };
        println!(
            "  {:<12} {:<26} {:>7.2} {} {:>9}",
            groups.join(","),
            chosen,
            s.in_sample_sharpe,
            oos,
            format!("{:.1}/{}", s.out_of_sample_rank, cv.combos),
        );
    }

    print_section("Out-of-Sample Paths");
    let b = &cv.path_sharpe;
    print_kv(
        "Path Sharpe",
        &format!("P05 {:.2} · P50 {:.2} · P95 {:.2}", b.p05, b.p50, b.p95),
    );
    print_kv("Path Return", &pct_band(&cv.path_return_percent));
    print_kv(
        "Paths with Sharpe > 0",
        &format!(
            "{} of {} ({:.0}%)",
            cv.paths.iter().filter(|p| p.sharpe > 0.0).count(),
            cv.paths.len(),
            cv.positive_paths_percent
        ),
    );

    print_section("Overfitting Check");
    match cv.pbo {
        Some(p) => {
            let low = cv
                .splits
                .iter()
                .filter(|s| s.logit.is_some_and(|l| l <= 0.0))
                .count();
            let text = format!(
                "{:.0}% — in {low} of {} splits the train-set winner ranked in the bottom half \
                 out of sample",
                p * 100.0,
                cv.splits.len()
            );
            let text = if p > 0.5 {
                text.red().to_string()
            } else {
                text
            };
            print_kv("Prob. of Overfitting (PBO)", &text);
        }
        None => print_kv(
            "Prob. of Overfitting (PBO)",
            &"N/A — one parameter set, nothing was selected"
                .dimmed()
                .to_string(),
        ),
    }
    footer();
    Ok(())
}

// ── backtest --universe ──

/// Most members fetched at once.
const UNIVERSE_CONCURRENCY: usize = 6;

pub async fn cmd_backtest_universe(
    universe: market::Universe,
    period: &str,
    opts: BacktestOpts,
) -> Result<()> {
    opts.refuse("`backtest --universe`", true, false)?;
    if universe.bse_groups().is_some() {
        bail!(
            "--universe {} covers thousands of BSE stocks; backtest an NSE index instead \
             (nifty50, nifty100, nifty500, banknifty, ...)",
            universe.nse_index()
        );
    }
    // The universes are NSE indices: their members are NSE symbols.
    let market = Market::In;
    let mut def = opts.strategy()?;
    let need = def.compile()?.lookback() + 10;
    let client = YahooClient::new().await?;
    let members = super::markets::scan_symbols(&client, market, Some(universe))
        .await?
        .symbols;
    attach_regime(&client, &mut def, period, market).await?;
    if opts.fmt == Format::Table {
        eprintln!(
            "  {} Backtesting {} {} members over {period}…",
            "ⓘ".dimmed(),
            members.len(),
            universe.nse_index()
        );
    }
    let fetched: Vec<(String, Result<(Bars, Option<String>)>)> =
        futures_util::stream::iter(members.iter().map(|s| {
            let client = &client;
            async move { (s.clone(), fetch_bars(client, s, period, market).await) }
        }))
        .buffered(UNIVERSE_CONCURRENCY)
        .collect()
        .await;
    let mut skipped: Vec<serde_json::Value> = Vec::new();
    let mut data: Vec<(String, Bars)> = Vec::new();
    for (symbol, r) in fetched {
        let reason = match r {
            Err(e) => format!("{e:#}"),
            Ok((_, cur)) if cur.as_deref().is_some_and(|c| c != "INR") => {
                format!("priced in {}", cur.unwrap_or_default())
            }
            Ok((bars, _)) if bars.len() < need.max(50) => {
                format!(
                    "{} daily bars; the strategy needs {}",
                    bars.len(),
                    need.max(50)
                )
            }
            Ok((bars, _)) => {
                data.push((symbol, bars));
                continue;
            }
        };
        skipped.push(json!({ "symbol": symbol, "reason": reason }));
    }
    let Some((first, _)) = data.first() else {
        bail!(
            "None of the {} members of {} has enough price history over {period}",
            members.len(),
            universe.nse_index()
        );
    };
    let costs = opts.cost_model(first, Some("INR"))?;
    let symbols: Vec<String> = data.iter().map(|(s, _)| s.clone()).collect();
    let cfg = opts.sim_config(&def, costs.clone(), &symbols);
    let refs: Vec<(&str, &Bars)> = data.iter().map(|(s, b)| (s.as_str(), b)).collect();
    let u = universe::run(&def, &refs, &cfg)?;
    let pf = u.portfolio.metrics();
    let monte_carlo = opts.monte_carlo(
        u.portfolio.capital,
        &u.portfolio.times,
        &u.portfolio.equity,
        &u.portfolio.trades,
    );

    if opts.fmt == Format::Csv {
        return output::print_csv(&u.rows);
    }
    if opts.fmt == Format::Json {
        let mut portfolio = serde_json::to_value(&pf)?;
        extend(
            &mut portfolio,
            json!({
                "buy_hold_return_percent": u.portfolio_buy_hold_pct,
                "alpha_percent": pf.total_return_pct - u.portfolio_buy_hold_pct,
                "skipped_entries": u.portfolio.skipped_entries,
                "costs": u.portfolio.costs,
                "equity": equity_json(&u.portfolio.times, &u.portfolio.equity),
            }),
        )?;
        let mut out = json!({
            "universe": universe.nse_index(),
            "strategy": def.name,
            "period": period,
            "interval": "1d",
            "fill": opts.fill,
            "capital": opts.capital,
            "cost_model": costs,
            "rules": def,
            "members": members.len(),
            "skipped": skipped,
            "summary": u.summary,
            "per_symbol": u.rows,
            "portfolio": portfolio,
        });
        if let Some(mc) = &monte_carlo {
            extend(&mut out, json!({ "monte_carlo": mc }))?;
        }
        return output::print_json(&out);
    }

    let cur = Some("INR");
    print_header(&format!(
        "Universe Backtest: {} — {} ({})",
        universe.nse_index(),
        def.name,
        period
    ));
    print_strategy(&def);
    print_settings(&opts, &costs, cur);
    print_kv(
        "Members",
        &format!(
            "{} backtested, {} skipped; each alone with the whole capital, then all together",
            u.rows.len(),
            skipped.len()
        ),
    );

    let s = &u.summary;
    print_section("Across Members (each alone)");
    print_kv(
        "Made Money",
        &format!("{:.0}% of members", s.profitable_percent),
    );
    print_kv(
        "Beat Buy & Hold",
        &format!("{:.0}% of members", s.beat_buy_hold_percent),
    );
    print_kv(
        "Median / Mean Return",
        &format!(
            "{} / {}",
            signed_pct(s.median_return_percent),
            signed_pct(s.mean_return_percent)
        ),
    );
    print_kv(
        "Median Buy & Hold",
        &signed_pct(s.median_buy_hold_return_percent),
    );
    print_kv(
        "Median Sharpe / Max DD",
        &format!(
            "{} / -{:.2}%",
            ratio(s.median_sharpe),
            s.median_max_drawdown_percent
        ),
    );
    print_kv("Trades", &s.trade_count.to_string());

    print_section("Per Symbol (best first)");
    println!(
        "  {:<16} {:>9} {:>9} {:>7} {:>8} {:>7} {:>6}",
        "Symbol".bold(),
        "Net".bold(),
        "B&H".bold(),
        "Sharpe".bold(),
        "Max DD".bold(),
        "Trades".bold(),
        "Win %".bold(),
    );
    let mut rows: Vec<&universe::Row> = u.rows.iter().collect();
    rows.sort_by(|a, b| b.total_return_percent.total_cmp(&a.total_return_percent));
    for r in rows {
        let net = format!("{:>9}", format!("{:+.2}%", r.total_return_percent));
        let net = if r.total_return_percent >= 0.0 {
            net.green()
        } else {
            net.red()
        };
        println!(
            "  {:<16} {} {:>9} {:>7} {:>8} {:>7} {:>6}",
            r.symbol,
            net,
            format!("{:+.2}%", r.buy_hold_return_percent),
            r.sharpe.map_or("—".into(), |v| format!("{v:.2}")),
            format!("-{:.1}%", r.max_drawdown_percent),
            r.trade_count,
            r.win_rate_percent
                .map_or("—".into(), |w| format!("{w:.0}%")),
        );
    }

    print_section(&format!(
        "Equal-Weight Portfolio ({} sleeves)",
        u.rows.len()
    ));
    print_kv(
        "Net Return (after costs)",
        &signed_pct(pf.total_return_pct).bold().to_string(),
    );
    print_kv(
        "Buy & Hold (same weights)",
        &signed_pct(u.portfolio_buy_hold_pct),
    );
    print_carry(&u.portfolio, cur);
    print_risk(&pf);
    print_trade_stats(&pf, u.portfolio.skipped_entries);
    if !skipped.is_empty() {
        let list: Vec<&str> = skipped
            .iter()
            .filter_map(|v| v["symbol"].as_str())
            .take(10)
            .collect();
        print_kv(
            "Skipped Members",
            &format!(
                "{}{}",
                list.join(", "),
                if skipped.len() > 10 { ", …" } else { "" }
            )
            .dimmed()
            .to_string(),
        );
    }
    print_monte_carlo(monte_carlo.as_ref(), cur);
    println!(
        "\n  {}",
        "Members are today's: stocks that left the index or were delisted are missing, so \
         results lean towards survivors."
            .yellow()
    );
    footer();
    Ok(())
}

// ── backtest strategies ──

pub fn cmd_backtest_strategies(files: &[String], json: bool) -> Result<()> {
    if !files.is_empty() {
        let results: Vec<(String, Result<StrategyDef>)> = files
            .iter()
            .map(|f| {
                let path = f.strip_prefix("file:").unwrap_or(f);
                (f.clone(), rules::load_file(std::path::Path::new(path)))
            })
            .collect();
        return report_files(&results, json);
    }

    let builtins = rules::builtins();
    let dir = rules::strategies_dir();
    // A build without the `wasm-plugins` feature lists plugins as skipped
    // rather than as broken files.
    let (files, skipped): (Vec<_>, Vec<_>) = dir
        .as_deref()
        .map(rules::user_strategy_files)
        .unwrap_or_default()
        .into_iter()
        .partition(|p| plugin::SUPPORTED || !rules::is_plugin_file(p));
    let mine: Vec<(String, Result<StrategyDef>)> = files
        .into_iter()
        .map(|p| (p.display().to_string(), rules::load_file(&p)))
        .collect();

    if json {
        let out = json!({
            "builtin": builtins
                .iter()
                .map(|(d, aliases)| json!({ "aliases": aliases, "strategy": d }))
                .collect::<Vec<_>>(),
            "directory": dir,
            "user": mine
                .iter()
                .map(|(path, r)| match r {
                    Ok(d) => json!({ "path": path, "ok": true, "strategy": d }),
                    Err(e) => json!({ "path": path, "ok": false, "error": format!("{e:#}") }),
                })
                .collect::<Vec<_>>(),
            "skipped_plugins": skipped,
        });
        output::print_json(&out)?;
    } else {
        print_header("Backtest Strategies");
        print_section("Built-in");
        for (d, aliases) in &builtins {
            let alias = if aliases.is_empty() {
                String::new()
            } else {
                format!(" (also {})", aliases.join(", "))
            };
            println!("  {:<8} {}{}", d.name.bold(), d.description, alias.dimmed());
        }
        print_section("Yours");
        match &dir {
            Some(d) => println!("  {} {}", "Folder:".dimmed(), d.display()),
            None => println!("  {}", "No home directory; use -s file:PATH".dimmed()),
        }
        if mine.is_empty() && skipped.is_empty() {
            println!(
                "  {}",
                "No strategy files yet. Copy one from examples/strategies/ to get started."
                    .dimmed()
            );
        }
        for (path, r) in &mine {
            print_file_status(path, r, true);
        }
        if !skipped.is_empty() {
            println!(
                "  {}",
                format!(
                    "{} WASM plugin(s) skipped: this build has no plugin support \
                     (cargo install stockwise --features wasm-plugins)",
                    skipped.len()
                )
                .yellow()
            );
        }
        println!(
            "\n  {}",
            "Run one with `stockwise backtest SYMBOL -s NAME`. Format: docs/backtesting.md"
                .dimmed()
        );
        println!();
    }
    let bad = mine.iter().filter(|(_, r)| r.is_err()).count();
    if bad > 0 {
        bail!("{bad} strategy file(s) have errors");
    }
    Ok(())
}

/// One line per strategy file. In the strategies folder, a file named like a
/// built-in (`rsi.toml`) can't be run as `-s rsi`, so say so.
fn print_file_status(path: &str, r: &Result<StrategyDef>, in_folder: bool) {
    let p = std::path::Path::new(path);
    match r {
        Ok(d) => {
            let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned());
            let shadow = if in_folder && stem.as_deref().is_some_and(rules::is_builtin_name) {
                " — the built-in of this name wins; run it with -s file:PATH"
                    .yellow()
                    .to_string()
            } else {
                String::new()
            };
            let kind = if d.plugin.is_some() {
                format!(" [WASM, ABI v{}]", plugin::ABI_VERSION)
                    .dimmed()
                    .to_string()
            } else {
                String::new()
            };
            println!(
                "  {} {:<16} {}{}{}",
                "✓".green(),
                d.name.bold(),
                d.description,
                kind,
                shadow
            );
        }
        Err(e) => {
            let name = p.file_name().map_or(path.into(), |n| n.to_string_lossy());
            println!("  {} {}", "✗".red(), name.bold());
            println!("      {}", format!("{e:#}").red());
        }
    }
}

fn report_files(results: &[(String, Result<StrategyDef>)], json: bool) -> Result<()> {
    if json {
        let out: Vec<_> = results
            .iter()
            .map(|(path, r)| match r {
                Ok(d) => json!({ "path": path, "ok": true, "strategy": d }),
                Err(e) => json!({ "path": path, "ok": false, "error": format!("{e:#}") }),
            })
            .collect();
        output::print_json(&out)?;
    } else {
        println!();
        for (path, r) in results {
            print_file_status(path, r, false);
        }
        println!();
    }
    let bad = results.iter().filter(|(_, r)| r.is_err()).count();
    if bad > 0 {
        bail!("{bad} strategy file(s) have errors");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> BacktestOpts {
        BacktestOpts {
            strategy: "rsi".into(),
            params: Vec::new(),
            costs: CostPreset::None,
            brokerage: None,
            slippage_bps: None,
            fill: Fill::NextOpen,
            capital: 10_000.0,
            fmt: Format::Json,
            deploy_paper: None,
            cash_sweep_pct: None,
            regime: Vec::new(),
            monte_carlo: false,
        }
    }

    #[test]
    fn cash_sweep_flag_sets_the_idle_cash_rate() {
        let plain = opts().strategy().unwrap();
        assert_eq!(plain.execution.cash_yield_pct, 0.0);
        let o = BacktestOpts {
            cash_sweep_pct: Some(10.0),
            ..opts()
        };
        let def = o.strategy().unwrap();
        assert_eq!(def.execution.cash_yield_pct, 10.0);
        // 366 flat bars, 365 calendar days: rsi never fires, so all the
        // cash earns 10%.
        let bars = Bars::from_closes(&[100.0; 366]);
        let cfg = o.sim_config(&def, CostModel::none(), &["X.NS".to_string()]);
        let r = single("X.NS", &bars, &def, &cfg).unwrap();
        assert!(r.trades.is_empty());
        assert!((r.interest - 1_000.0).abs() < 1e-6);
        assert!((r.equity[365] - 11_000.0).abs() < 1e-6);
    }

    #[test]
    fn regime_flags_join_the_strategy_and_block_paper_deployment() {
        let f = RegimeFilter::parse_cli("^NSEI: close > sma(200)").unwrap();
        let o = BacktestOpts {
            regime: vec![f],
            ..opts()
        };
        let def = o.strategy().unwrap();
        assert_eq!(def.regime_symbols(), ["^NSEI"]);
        assert!(o.check_deployable().is_ok());
        let deploy = BacktestOpts {
            deploy_paper: Some("x".into()),
            ..o
        };
        let e = format!("{:#}", deploy.check_deployable().unwrap_err());
        assert!(e.contains("[regime]"));
        let mc = BacktestOpts {
            monte_carlo: true,
            ..opts()
        };
        assert!(mc.refuse("`backtest cpcv`", true, true).is_err());
        assert!(opts().refuse("`backtest cpcv`", true, true).is_ok());
    }

    #[test]
    fn regime_symbols_fetch_more_history() {
        assert_eq!(regime_period("1y"), "2y");
        assert_eq!(regime_period("2y"), "5y");
        assert_eq!(regime_period("5y"), "10y");
        assert_eq!(regime_period("10y"), "max");
        assert_eq!(regime_period("max"), "max");
    }

    #[test]
    fn monte_carlo_and_regime_keys_appear_only_when_used() {
        let def = opts().strategy().unwrap();
        assert_eq!(v2_json(&def, 0, None), json!({}));
        let o = BacktestOpts {
            monte_carlo: true,
            regime: vec![RegimeFilter::parse_cli("weekly: close > sma(10)").unwrap()],
            ..opts()
        };
        let def = o.strategy().unwrap();
        let mc = o.monte_carlo(100.0, &[0, 86_400, 172_800], &[101.0, 99.0, 102.0], &[]);
        let v = v2_json(&def, 3, mc.as_ref());
        assert_eq!(v["regime_blocked_entries"], 3);
        assert_eq!(v["monte_carlo"]["seed"], stats::MONTE_CARLO_SEED);
        assert_eq!(v["monte_carlo"]["paths"], stats::MONTE_CARLO_PATHS);
        assert!(v["monte_carlo"]["trades"].is_null());
        assert_eq!(v["monte_carlo"]["daily"]["draws"], 3);
    }
}
