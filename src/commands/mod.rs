//! Command handlers, one module per area. `main.rs` parses arguments and
//! calls the `cmd_*` functions re-exported at the bottom of this file.
//!
//! The imports and helpers here are shared: every submodule starts with
//! `use super::*;`.

use crate::alerts::{AlertCondition, AlertStore};
use crate::api::YahooClient;
use crate::backtest;
use crate::charts;
use crate::display::*;
use crate::i18n::{Msg, t, tf};
use crate::insights;
use crate::intraday;
use crate::longterm;
use crate::market::{self, Market};
use crate::output::{self, CsvRow, Format, round, round_opt};
use crate::portfolio::Portfolio;
use crate::scorecard;
use crate::simulator::{SimHistory, SimSession, SimTrade};
use crate::technical;
use crate::views;
use crate::watchlist::Watchlist;
use crate::wealth::WealthHistory;
use anyhow::{Context, Result, bail};
use colored::Colorize;
use serde::Serialize;

/// Bar interval for a look-back period (as `technical` fetches it).
pub(crate) fn period_to_interval(period: &str) -> &str {
    match period {
        "1d" => "5m",
        "5d" | "1w" => "15m",
        "1mo" => "1d",
        "3mo" | "6mo" => "1d",
        "1y" | "2y" => "1wk",
        "5y" | "10y" | "max" => "1mo",
        _ => "1d",
    }
}

/// An AI answer, indented, with the one-line educational disclaimer under
/// it. Every AI section ends this way.
fn print_ai_answer(text: &str) {
    for line in crate::display::clean(text).lines() {
        println!("  {}", line);
    }
    println!("  {}", crate::ai::DISCLAIMER.dimmed().italic());
}

fn resolve_symbols(symbols: &[String], market: Market) -> Vec<String> {
    symbols
        .iter()
        .map(|s| market::resolve_symbol(s, market))
        .collect()
}

mod actions;
mod alerting;
mod assistant;
mod background;
mod backtests;
mod bonds;
mod bot;
mod broker_selftest;
mod broker_sync;
mod calendar;
mod casbridge;
mod checkup;
mod commodities;
mod context;
mod doctor;
mod fno;
mod fundamentals;
mod funds;
mod holdings;
mod hot;
mod imports;
mod income;
mod init;
mod interfaces;
mod ipo;
mod markets;
mod monitoring;
mod overview;
mod planning;
pub(crate) mod portfolio;
mod portfolio_analyze;
mod practice;
mod research;
mod risk;
mod service;
mod setup;
mod sim;
mod statusbar;
mod strategies;
mod tax_season;
mod taxpreview;
mod technicals;
mod today;
mod trade;
mod update;
mod worker;

#[cfg(test)]
mod output_tests;

pub use actions::cmd_portfolio_review;
pub(crate) use actions::{
    apply_holding_in, enrich_quotes, enriched_quotes, format_action_line, load_notes,
    portfolio_review_report, row_action,
};
pub use alerting::*;
pub use assistant::*;
pub use background::*;
pub use backtests::*;
pub use bonds::*;
pub use bot::*;
pub use broker_selftest::*;
pub use broker_sync::*;
pub use calendar::*;
pub use casbridge::*;
pub use checkup::*;
pub use commodities::*;
pub use context::*;
pub use doctor::cmd_doctor;
pub use fno::*;
pub use fundamentals::*;
pub use funds::*;
pub use holdings::*;
pub use hot::*;
pub use income::*;
pub use init::*;
pub use interfaces::*;
pub use ipo::*;
pub use markets::*;
pub use monitoring::*;
pub use overview::*;
pub use planning::*;
pub use portfolio::*;
pub use portfolio_analyze::*;
pub use practice::*;
pub use research::*;
pub use risk::*;
pub use service::*;
pub use setup::*;
pub use sim::*;
pub use statusbar::*;
pub use strategies::*;
pub use tax_season::*;
pub use taxpreview::*;
pub use technicals::*;
pub use today::*;
pub use trade::*;
pub use update::*;
pub use worker::*;
