//! `sim deploy` and `sim drift`: the paper deployments `backtest
//! --deploy-paper` registers, and how their live results compare with the
//! backtest. The logic is in `crate::shadow`; this file prints.
//!
//! Imports are listed one by one (no `use super::*`): the shadow path must
//! never have order-placing commands in scope. A test in `shadow.rs` checks.

use crate::api::YahooClient;
use crate::display::{clean, format_price, print_header, print_kv, print_section};
use crate::market;
use crate::money;
use crate::notify::{Message, Notifier};
use crate::output::{self, Format};
use crate::shadow::{self, Check, Deployment, FillRule, OrderSide, Status, Verdict};
use anyhow::{Result, bail};
use chrono::Utc;
use colored::Colorize;
use serde_json::json;

fn currency(dep: &Deployment) -> Option<&str> {
    dep.currency.as_deref()
}

fn footer() {
    println!("\n  {}\n", shadow::DISCLAIMER.dimmed().italic());
}

fn fill_words(f: FillRule) -> &'static str {
    match f {
        FillRule::NextOpen => "next bar's open",
        FillRule::Close => "signal bar's close (optimistic)",
    }
}

fn side_words(side: OrderSide, opens: bool) -> &'static str {
    match (side, opens) {
        (OrderSide::Buy, true) => "buy",
        (OrderSide::Sell, true) => "sell short",
        (OrderSide::Buy, false) => "buy to cover",
        (OrderSide::Sell, false) => "sell",
    }
}

fn status_words(dep: &Deployment) -> String {
    match dep.status {
        Status::Active => "active".green().to_string(),
        Status::Stopped => format!(
            "stopped{}",
            dep.stopped_at
                .as_deref()
                .map(|t| format!(" {}", &t[..t.len().min(10)]))
                .unwrap_or_default()
        )
        .yellow()
        .to_string(),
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

/// Told after `backtest --deploy-paper`: on stdout with the report, on
/// stderr when stdout carries JSON or CSV.
pub fn print_deployed(dep: &Deployment, fmt: Format) {
    if fmt != Format::Table {
        eprintln!(
            "Paper deployment `{}` registered: it trades {} from the first bar that closes after \
             now. `stockwise worker start` advances it; `stockwise sim drift {}` compares it with \
             this backtest.",
            dep.name,
            dep.symbols.join(", "),
            dep.name
        );
        return;
    }
    print_section("Paper Deployment");
    print_kv("Name", &dep.name.bold().to_string());
    print_kv(
        "Trades",
        &format!(
            "{} from the first daily bar that closes after now (paper only)",
            dep.symbols.join(", ")
        ),
    );
    print_kv(
        "Advances",
        "after each close with `stockwise worker start`, or now with `stockwise sim deploy run`",
    );
    print_kv("Compare", &format!("stockwise sim drift {}", dep.name));
}

// ── sim deploy list ──

pub fn cmd_sim_deploy_list(fmt: Format) -> Result<()> {
    let deps = shadow::load_all()?;
    if fmt == Format::Json {
        let rows: Vec<_> = deps
            .iter()
            .map(|d| {
                json!({
                    "name": d.name,
                    "status": d.status,
                    "strategy": d.strategy.name,
                    "symbols": d.symbols,
                    "market": d.market,
                    "currency": d.currency,
                    "start_date": d.start_date,
                    "capital": d.capital(),
                    "live_bars": d.book.live_bars,
                    "through": d.book.through,
                    "trades": d.book.trades.len(),
                    "open_positions": d.book.open.len(),
                    "equity": d.equity(),
                    "return_percent": d.return_pct(),
                })
            })
            .collect();
        return output::print_json(&rows);
    }
    print_header("Paper Deployments");
    if deps.is_empty() {
        println!(
            "\n  None yet. Forward-test a backtested strategy on paper:\n  {}\n",
            "stockwise backtest TCS -s rsi --deploy-paper rsi-tcs".cyan()
        );
        return Ok(());
    }
    println!(
        "  {:<18} {:<10} {:<20} {:<9} {:<11} {:>5} {:>6} {:>9}",
        "Name".bold(),
        "Strategy".bold(),
        "Symbols".bold(),
        "Status".bold(),
        "Since".bold(),
        "Bars".bold(),
        "Trades".bold(),
        "Return".bold(),
    );
    for d in &deps {
        let symbols = d.symbols.join(",");
        let symbols = if symbols.chars().count() > 20 {
            format!("{}…", symbols.chars().take(19).collect::<String>())
        } else {
            symbols
        };
        let status = match d.status {
            Status::Active => format!("{:<9}", "active").green(),
            Status::Stopped => format!("{:<9}", "stopped").yellow(),
        };
        let ret = format!("{:>9}", format!("{:+.2}%", d.return_pct()));
        let ret = if d.return_pct() >= 0.0 {
            ret.green()
        } else {
            ret.red()
        };
        println!(
            "  {:<18} {:<10} {:<20} {} {:<11} {:>5} {:>6} {}",
            d.name,
            clean(&d.strategy.name).chars().take(10).collect::<String>(),
            symbols,
            status,
            d.start_date,
            d.book.live_bars,
            d.book.trades.len(),
            ret,
        );
    }
    println!(
        "\n  {}",
        "Details: stockwise sim deploy show NAME · vs the backtest: stockwise sim drift NAME"
            .dimmed()
    );
    footer();
    Ok(())
}

// ── sim deploy show ──

fn show_json(dep: &Deployment) -> serde_json::Value {
    let b = &dep.book;
    let params = dep
        .strategy
        .definition()
        .map(|d| d.params)
        .unwrap_or_default();
    let bt = &dep.backtest;
    let avg = |v: &[f64]| (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64);
    json!({
        "name": dep.name,
        "status": dep.status,
        "created_at": dep.created_at,
        "stopped_at": dep.stopped_at,
        "market": dep.market,
        "interval": dep.interval,
        "symbols": dep.symbols,
        "currency": dep.currency,
        "start_date": dep.start_date,
        "capital": dep.capital(),
        "strategy": {
            "name": dep.strategy.name,
            "spec": dep.strategy.spec,
            "source": dep.strategy.source,
            "params": params,
            "overrides": dep.strategy.overrides,
        },
        "fill": dep.fill,
        "cost_model": dep.cost_model,
        "weights": dep.weights,
        "rebalance": dep.rebalance,
        "live_bars": b.live_bars,
        "through": b.through,
        "equity": dep.equity(),
        "return_percent": dep.return_pct(),
        "invested": money::from_minor(b.invested),
        "costs_paid": money::from_minor(b.costs),
        "skipped_entries": b.skipped_entries,
        "open_positions": b.open.iter().map(|p| json!({
            "symbol": p.symbol,
            "short": p.short,
            "qty": p.qty,
            "entry_date": p.entry_date,
            "entry_price": p.entry_price,
            "last_close": p.last_close,
            "value": money::from_minor(p.value),
            "unrealised_percent": p.unrealised_pct,
        })).collect::<Vec<_>>(),
        "pending_orders": b.pending,
        "adjustments": dep.adjustments,
        "fills": b.fills,
        "trades": b.trades.iter().map(|t| json!({
            "symbol": t.symbol,
            "entry_date": t.entry_date,
            "exit_date": t.exit_date,
            "qty": t.qty,
            "entry_price": t.entry_price,
            "exit_price": t.exit_price,
            "net_pnl": money::from_minor(t.net_pnl),
            "costs": money::from_minor(t.costs),
            "pnl_percent": t.return_pct,
            "bars_held": t.bars_held,
            "exit_reason": t.exit_reason,
        })).collect::<Vec<_>>(),
        "equity_curve": b.marks.iter().map(|m| json!({
            "date": m.date,
            "value": money::from_minor(m.equity),
        })).collect::<Vec<_>>(),
        "backtest": {
            "start": bt.start,
            "end": bt.end,
            "bars": bt.bars,
            "total_return_percent": bt.total_return_pct,
            "sharpe": bt.sharpe,
            "win_rate_percent": bt.win_rate_pct,
            "max_drawdown_percent": bt.max_drawdown_pct,
            "trades": bt.trades,
            "avg_slippage_bps": avg(&bt.slippage_bps),
        },
        "disclaimer": shadow::DISCLAIMER,
    })
}

pub fn cmd_sim_deploy_show(name: &str, fmt: Format) -> Result<()> {
    let dep = shadow::load(name)?;
    if fmt == Format::Json {
        return output::print_json(&show_json(&dep));
    }
    let cur = currency(&dep);
    let b = &dep.book;
    print_header(&format!(
        "Paper Deployment: {} — {}",
        dep.name,
        clean(&dep.strategy.name)
    ));
    print_kv("Status", &status_words(&dep));
    let params = dep
        .strategy
        .definition()
        .map(|d| crate::backtest::rules::format_params(&d.params))
        .unwrap_or_default();
    let params = if params.is_empty() {
        String::new()
    } else {
        format!(" · {params}")
    };
    print_kv(
        "Strategy",
        &format!(
            "{} (copied from {}){params}",
            clean(&dep.strategy.name),
            clean(&dep.strategy.source)
        ),
    );
    print_kv(
        "Symbols",
        &format!(
            "{} · -m {} · daily bars",
            dep.symbols.join(", "),
            dep.market
        ),
    );
    print_kv(
        "Deployed",
        &format!(
            "{} · trades bars from {} on",
            &dep.created_at[..dep.created_at.len().min(10)],
            dep.start_date
        ),
    );
    print_kv(
        "Fills",
        &format!(
            "{} · capital {}",
            fill_words(dep.fill),
            format_price(dep.capital(), cur)
        ),
    );
    print_kv(
        "Costs",
        &dep.cost_model.describe(market::currency_symbol(cur)),
    );

    print_section("Paper Account");
    match &b.through {
        Some(t) => print_kv("Live Bars", &format!("{} (through {t})", b.live_bars)),
        None => print_kv("Live Bars", "none yet: no bar has closed since deploying"),
    }
    print_kv(
        "Equity",
        &format!(
            "{} ({})",
            format_price(dep.equity(), cur),
            signed_pct(dep.return_pct())
        ),
    );
    print_kv(
        "Invested",
        &format_price(money::from_minor(b.invested), cur),
    );
    print_kv("Costs Paid", &format_price(money::from_minor(b.costs), cur));
    let wins = b.trades.iter().filter(|t| t.net_pnl > 0).count();
    print_kv(
        "Closed Trades",
        &if b.trades.is_empty() {
            "0".to_string()
        } else {
            format!(
                "{} ({:.0}% winners)",
                b.trades.len(),
                wins as f64 / b.trades.len() as f64 * 100.0
            )
        },
    );
    if b.skipped_entries > 0 {
        print_kv(
            "Skipped Entries",
            &format!("{} (capital below one share)", b.skipped_entries),
        );
    }
    for a in &dep.adjustments {
        print_kv(
            "Restated",
            &format!(
                "{} history × {:.4} after a split or bonus (seen {})",
                a.symbol, a.factor, a.date
            ),
        );
    }

    if !b.open.is_empty() {
        print_section("Open Positions");
        for p in &b.open {
            println!(
                "  {:<14} {} {} since {} at {} · last close {} ({})",
                p.symbol,
                if p.short { "short" } else { "long" },
                p.qty,
                p.entry_date,
                format_price(p.entry_price, cur),
                format_price(p.last_close, cur),
                signed_pct(p.unrealised_pct),
            );
        }
    }
    if !b.pending.is_empty() {
        print_section("Orders for the Next Open");
        for o in &b.pending {
            println!(
                "  {:<14} {} (signal at the {} close)",
                o.symbol,
                side_words(o.side, o.opens),
                o.signal_date
            );
        }
    }
    if !b.fills.is_empty() {
        print_section("Recent Fills");
        for f in b.fills.iter().rev().take(10) {
            println!(
                "  {}  {:<14} {:<12} {:>10} @ {:>12}  {}",
                f.date,
                f.symbol,
                side_words(f.side, f.opens),
                f.qty,
                format_price(f.fill_price, cur),
                f.reason.dimmed()
            );
        }
    }
    println!(
        "\n  {}",
        format!("vs the backtest: stockwise sim drift {}", dep.name).dimmed()
    );
    footer();
    Ok(())
}

// ── sim deploy run ──

pub async fn cmd_sim_deploy_run(name: Option<&str>, fmt: Format) -> Result<()> {
    if name.is_none() && shadow::load_all()?.is_empty() {
        if fmt == Format::Json {
            return output::print_json(&Vec::<shadow::Advance>::new());
        }
        println!(
            "\n  No paper deployments yet. Create one:\n  {}\n",
            "stockwise backtest TCS -s rsi --deploy-paper rsi-tcs".cyan()
        );
        return Ok(());
    }
    let client = YahooClient::new().await?;
    let runs = shadow::advance(&client, Utc::now(), name, true).await?;
    if fmt == Format::Json {
        output::print_json(&runs)?;
    } else {
        print_header("Paper Deployments: advanced");
        for a in &runs {
            match &a.error {
                Some(e) => println!("  {:<18} {} {}", a.name, "failed:".red(), clean(e)),
                None => println!(
                    "  {:<18} {} new bar(s), {} new fill(s) · {} live bars through {} · {}",
                    a.name,
                    a.new_bars,
                    a.new_fills,
                    a.live_bars,
                    a.through.as_deref().unwrap_or("—"),
                    signed_pct(a.return_percent),
                ),
            }
        }
        footer();
    }
    if name.is_some()
        && let Some(e) = runs.iter().find_map(|a| a.error.as_deref())
    {
        bail!("{e}");
    }
    Ok(())
}

// ── sim deploy stop / remove ──

pub fn cmd_sim_deploy_stop(name: &str) -> Result<()> {
    let now = Utc::now().to_rfc3339();
    let stopped = shadow::update(name, |d| {
        if d.status == Status::Stopped {
            return Ok(false);
        }
        d.status = Status::Stopped;
        d.stopped_at = Some(now);
        Ok(true)
    })?;
    if stopped {
        println!(
            "  {} `{name}` stopped: it will not trade again. Its paper account stays for \
             `sim deploy show` and `sim drift`.\n",
            "✓".green()
        );
    } else {
        println!("  `{name}` was already stopped.\n");
    }
    Ok(())
}

pub fn cmd_sim_deploy_remove(name: &str, yes: bool) -> Result<()> {
    let dep = shadow::load(name)?;
    if !yes {
        use std::io::{BufRead, IsTerminal, Write};
        if !std::io::stdin().is_terminal() {
            bail!("Refusing to delete paper deployment `{name}` without confirmation. Pass --yes.");
        }
        print!(
            "  Delete paper deployment `{}` and its paper account ({} fills)? Type {} to confirm: ",
            dep.name,
            dep.book.fills.len(),
            "yes".bold()
        );
        std::io::stdout().flush()?;
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        if line.trim() != "yes" {
            println!("  Cancelled — nothing was deleted.\n");
            return Ok(());
        }
    }
    shadow::remove(name)?;
    println!("  {} Removed `{}`.\n", "✓".green(), dep.name);
    Ok(())
}

// ── sim drift ──

fn check_words(c: Check) -> String {
    match c {
        Check::Ok => "ok".green().to_string(),
        Check::BelowP05 => "below P05".red().bold().to_string(),
        Check::AboveP95 => "above P95".red().bold().to_string(),
        Check::NotEnoughData => "—".dimmed().to_string(),
    }
}

pub fn cmd_sim_drift(name: &str, fmt: Format) -> Result<()> {
    let dep = shadow::load(name)?;
    let d = shadow::drift(&dep);
    if fmt == Format::Json {
        let mut v = serde_json::to_value(&d)?;
        if let Some(o) = v.as_object_mut() {
            o.insert("strategy".into(), json!(dep.strategy.name));
            o.insert("symbols".into(), json!(dep.symbols));
            o.insert("status".into(), json!(dep.status));
            o.insert("disclaimer".into(), json!(shadow::DISCLAIMER));
        }
        return output::print_json(&v);
    }
    print_header(&format!(
        "Drift: {} — {} vs its backtest",
        dep.name,
        clean(&dep.strategy.name)
    ));
    print_kv(
        "Live Sample",
        &format!(
            "{} bars{}, {} closed trade(s), {} signal fill(s)",
            d.live_bars,
            d.through
                .as_deref()
                .map(|t| format!(" through {t}"))
                .unwrap_or_default(),
            d.live_trades,
            d.signal_fills
        ),
    );
    let bt = &dep.backtest;
    print_kv(
        "Backtest",
        &format!(
            "{} → {}, {} bars, {} closed trades",
            bt.start, bt.end, bt.bars, bt.trades
        ),
    );
    print_kv(
        "Range",
        &format!(
            "P05–P95 of {} bootstrap paths of the backtest's daily returns, as long as the live \
             sample (seed {})",
            d.paths, d.seed
        ),
    );
    println!();
    println!(
        "  {:<14} {:>10} {:>10}   {:<27} {}",
        "Metric".bold(),
        "Live".bold(),
        "Backtest".bold(),
        "Range for this sample".bold(),
        "Check".bold()
    );
    let show = |metric: &str, v: Option<f64>| {
        v.map_or_else(|| "—".to_string(), |v| shadow::fmt_metric(metric, v))
    };
    for m in &d.metrics {
        let range = m.band.map_or_else(
            || "—".to_string(),
            |b| {
                format!(
                    "{} … {}",
                    shadow::fmt_metric(m.metric, b.p05),
                    shadow::fmt_metric(m.metric, b.p95)
                )
            },
        );
        println!(
            "  {:<14} {:>10} {:>10}   {:<27} {}",
            shadow::metric_label(m.metric),
            show(m.metric, m.live),
            show(m.metric, m.backtest),
            range,
            check_words(m.check)
        );
    }
    print_section("Verdict");
    match d.verdict {
        Verdict::Ok => println!(
            "  {} live results are inside the backtest's range",
            "OK".green().bold()
        ),
        Verdict::Degraded => {
            println!(
                "  {} live results fall outside the backtest's range: the market may have \
                 changed since the strategy was tested. Review it before relying on it.",
                "DEGRADED".red().bold()
            );
            for r in &d.reasons {
                println!("  · {r}");
            }
        }
        Verdict::InsufficientData => {
            println!("  {}", "NOT ENOUGH LIVE DATA".yellow().bold());
            for r in &d.reasons {
                println!("  {r}");
            }
        }
    }
    footer();
    Ok(())
}

// ── Worker ──

/// The worker's pass: advance every deployment that is due, and send one
/// notice when a deployment's drift turns degraded (again after it
/// recovers). Returns a JSON summary.
pub async fn shadow_pass(client: &YahooClient) -> Result<String> {
    let runs = shadow::advance(client, Utc::now(), None, false).await?;
    let notifier = Notifier::from_env();
    let mut notices = 0;
    for a in runs.iter().filter(|a| a.error.is_none() && a.new_bars > 0) {
        let Ok(dep) = shadow::load(&a.name) else {
            continue;
        };
        let d = shadow::drift(&dep);
        let degraded = d.verdict == Verdict::Degraded;
        if degraded == dep.drift_alerted {
            continue;
        }
        if degraded {
            let msg = Message::new(
                format!(
                    "Paper deployment {} has drifted from its backtest",
                    dep.name
                ),
                format!(
                    "{}\nDetails: stockwise sim drift {}",
                    d.reasons.join("\n"),
                    dep.name
                ),
            );
            // Not delivered: try again after the next bar.
            if !notifier.send_logged(&msg).await {
                continue;
            }
            notices += 1;
        }
        let _ = shadow::update(&dep.name, |x| {
            x.drift_alerted = degraded;
            Ok(())
        });
    }
    Ok(json!({
        "deployments": runs.len(),
        "new_bars": runs.iter().map(|a| a.new_bars).sum::<usize>(),
        "new_fills": runs.iter().map(|a| a.new_fills).sum::<usize>(),
        "errors": runs.iter().filter(|a| a.error.is_some()).count(),
        "drift_notices": notices,
    })
    .to_string())
}
