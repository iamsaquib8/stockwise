//! A basket with `screen = true` in `run --once`: it goes on without symbols that have no price yet, sells what left the
//! list, and saves each choice as a screen, with the reason of every symbol.

use super::{List, kind, log_path, reason, saved_parts, sourced};
use crate::cli::history::DAY_NS;
use crate::cli::run_days::is_order_of;
use crate::cli::signals::prices::day_text;
use anyhow::Result;
use chrono::NaiveDate;
use rust_decimal::Decimal;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use stockwise_engine::screen::{days_to_sell, usual_turnover};
use stockwise_engine::screen_log::{Change, SCREEN_FORMAT};
use stockwise_engine::{
    BasketChoice, KeptAs, ListKind, OpenOrder, PortfolioLedger, SavedRow, SavedScreen, ScreenLog,
    TomlStrategySpec,
};
use stockwise_types::{Bar, Currency, InstrumentId, Side, StartingCash};
use stockwise_vault::{SegmentKind, Vault};
use stockwise_venues::route_venue;

/// So many days of saved prices tell the usual turnover.
const TURNOVER_DAYS: i64 = 45;

/// What a start needs to save its choice.
pub(in crate::cli) struct Screened {
    spec: TomlStrategySpec,
    list: List,
    cash: StartingCash,
    /// Where the prices are, for the turnover.
    vault: PathBuf,
    log: PathBuf,
}

impl Screened {
    /// `file` is the name of the list. Without one the symbols were typed, which are `listed`.
    pub(in crate::cli) fn new(
        spec: &TomlStrategySpec,
        file: Option<&str>,
        listed: &[InstrumentId],
        cash: &StartingCash,
        vault: PathBuf,
    ) -> Self {
        let names: Vec<&str> = listed.iter().map(InstrumentId::symbol).collect();
        Self {
            list: List {
                name: file.map_or_else(|| names.join(","), String::from),
                kind: Some(file.map_or(ListKind::Symbols, |_| ListKind::File)),
                ids: listed.to_vec(),
                file: None,
            },
            spec: spec.clone(),
            cash: cash.clone(),
            vault,
            log: log_path(),
        }
    }

    /// Save in another file, for tests.
    #[cfg(test)]
    pub(in crate::cli) fn saving_in(mut self, log: PathBuf) -> Self {
        self.log = log;
        self
    }

    /// Save `choice`, and say what comes in and what goes out and why. `newest` are the bars it was made on.
    pub(in crate::cli) fn tell(
        &self,
        choice: &BasketChoice,
        newest: &BTreeMap<InstrumentId, Bar>,
        made_at_ns: i64,
    ) -> Vec<String> {
        let screen = self.screen(choice, newest, made_at_ns);
        let name = |id: &InstrumentId| crate::cli::report::short(&id.to_string());
        let held = screen
            .rows
            .iter()
            .filter(|row| row.status.is_held())
            .count();
        let mut lines = vec![format!(
            "{} chose {held} of {} symbols from {}, after {}",
            screen.strategy,
            screen.rows.len(),
            screen.list,
            day_text(screen.day)
        )];
        for row in &screen.rows {
            let word = match row.change {
                Some(Change::New) => "in",
                Some(Change::Gone) => "out",
                None => continue,
            };
            let place = row
                .place
                .map_or_else(String::new, |place| format!(", place {place}"));
            lines.push(format!(
                "  {word}: {}{place}: {}",
                name(&row.symbol),
                row.why
            ));
        }
        lines.extend(choice.leaving.iter().map(left));
        let saved = ScreenLog::open(&self.log).and_then(|log| log.add(&screen));
        match saved {
            Ok(KeptAs::New | KeptAs::Same) => {}
            Ok(KeptAs::Differs) => lines.push(
                "note: another screen of this rule, list and day was saved before, and that one stays".into(),
            ),
            Err(e) => lines.push(format!("warning: this choice was not saved as a screen: {e}")),
        }
        lines
    }

    /// Say which of the orders `placed` sell what left the list, on a day without a choice.
    pub(in crate::cli) fn sold(&self, placed: &[OpenOrder]) -> Vec<String> {
        let sold = placed.iter().filter(|order| order.side == Side::Sell);
        let sold = sold.map(|order| &order.instrument);
        sold.filter(|id| self.spec.leaving.contains(id))
            .map(left)
            .collect()
    }

    fn screen(
        &self,
        choice: &BasketChoice,
        newest: &BTreeMap<InstrumentId, Bar>,
        made_at_ns: i64,
    ) -> SavedScreen {
        let (settings, settings_hash) = self.spec.signal_settings();
        let currency = self
            .list
            .ids
            .iter()
            .find_map(|id| id.quote_currency().ok())
            .unwrap_or(Currency::USD);
        let chosen = choice
            .rows
            .iter()
            .filter(|row| row.judged.status.is_held())
            .count();
        let parts = Decimal::from(self.spec.top.unwrap_or(chosen).max(1));
        let amount = (self.cash.of(currency).amount / parts).round_dp(2);
        let day = |day: i64| {
            i32::try_from(day)
                .ok()
                .and_then(NaiveDate::from_epoch_days)
                .unwrap_or_default()
        };
        let vault = Vault::open(&self.vault).ok();
        let saved = |id: &InstrumentId| {
            let from_ns = made_at_ns - TURNOVER_DAYS * DAY_NS;
            let bars = vault
                .as_ref()?
                .read_bars(id, SegmentKind::Bars1d, from_ns, made_at_ns);
            bars.ok()
        };
        let mut rows: Vec<SavedRow> = (choice.rows.iter())
            .map(|row| {
                let (id, one) = (&row.instrument, &row.judged);
                let bar = newest.get(id).filter(|_| row.close.is_some());
                SavedRow {
                    symbol: id.canonical(),
                    kind: kind(id).into(),
                    status: one.status,
                    place: one.place,
                    rank: one.rank,
                    why: match row.close {
                        Some(_) => reason(&self.spec, one, id),
                        None => "there was no price of that day yet".into(),
                    },
                    day: row.close.map(|_| day(choice.day)),
                    close: row.close.map(|close| close.as_decimal()),
                    // `run` says so itself, but not for each bar.
                    official_close: None,
                    days_to_sell: saved(id)
                        .and_then(|bars| days_to_sell(amount, usual_turnover(&bars)?)),
                    source: route_venue(id).into(),
                    change: match (one.status.is_held(), row.held) {
                        (true, false) => Some(Change::New),
                        (false, true) => Some(Change::Gone),
                        _ => None,
                    },
                    figures: sourced(&self.spec, id, bar.map_or(&[], std::slice::from_ref)),
                    parts: saved_parts(one),
                    // Only `screen check` loads the bars that it needs.
                    extension_atr: None,
                }
            })
            .collect();
        rows.sort_by_key(|row| (row.place.is_none(), row.place, row.status));
        SavedScreen {
            format: SCREEN_FORMAT,
            day: day(choice.day),
            made_at_ns,
            list: self.list.name.clone(),
            list_kind: self.list.kind.unwrap_or(ListKind::Symbols),
            currency,
            strategy: self.spec.name.clone(),
            settings,
            settings_hash,
            version: env!("CARGO_PKG_VERSION").into(),
            amount: Some(amount),
            top: self.spec.top,
            keep: self.spec.keep,
            rows,
        }
    }
}

fn left(id: &InstrumentId) -> String {
    let name = crate::cli::report::short(&id.to_string());
    format!("  out: {name}: it is no longer in the list")
}

/// The shares that `strategy` bought and still holds in the account of `ledger`, and those that one of its `orders` still
/// buys, as far as they are not in `listed`. `days` is the folder with the notes of `run --once`.
pub(in crate::cli) fn left_the_list(
    ledger: &PortfolioLedger,
    orders: &[OpenOrder],
    days: &Path,
    strategy: &str,
    listed: &[InstrumentId],
) -> Vec<InstrumentId> {
    let mut own: BTreeMap<&InstrumentId, Decimal> = BTreeMap::new();
    for fill in &ledger.fills {
        if is_order_of(days, strategy, &fill.client_order_id) {
            *own.entry(&fill.instrument).or_default() +=
                fill.side.sign() * fill.fill_qty.as_decimal();
        }
    }
    let bought = orders.iter().filter(|order| {
        order.side == Side::Buy && is_order_of(days, strategy, &order.client_order_id)
    });
    let bought = bought.map(|order| &order.instrument);
    let bought = bought.filter(|id| !listed.contains(id));
    let held = own.into_iter().filter(|(id, qty)| {
        let position = ledger.position(id).map_or(Decimal::ZERO, |p| p.net_qty());
        *qty > Decimal::ZERO && position > Decimal::ZERO && !listed.contains(id)
    });
    let all: BTreeSet<&InstrumentId> = held.map(|(id, _)| id).chain(bought).collect();
    all.into_iter().cloned().collect()
}

/// What the account of `ledger` holds of `ids`.
pub(in crate::cli) fn held(ledger: &PortfolioLedger, ids: &[InstrumentId]) -> Vec<InstrumentId> {
    let holds = |id: &&InstrumentId| ledger.position(id).is_some_and(|p| !p.net_qty().is_zero());
    ids.iter().filter(holds).cloned().collect()
}

/// Fail for a strategy that only `run --once` can follow.
pub(in crate::cli) fn ensure_once(spec: &TomlStrategySpec, once: bool) -> Result<()> {
    let figures = spec.figure_names()?;
    if once || (!spec.is_screen() && figures.is_empty()) {
        return Ok(());
    }
    let why = figures.first().map_or_else(
        || "`screen = true` needs".to_string(),
        |name| format!("the rules look at {name}, and a `run` that stays on would not hear of a new one. They need"),
    );
    crate::cli::error::bail_invalid!(
        "{why} `run --once`, which the computer starts once a day, see docs/paper.md"
    )
}
