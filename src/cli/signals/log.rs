//! Saving the signals of a check. The log itself is [`SignalLog`].

use super::{Row, output};
use crate::cli::account;
use crate::cli::exchange_time::local_date;
use std::path::{Path, PathBuf};
use stockwise_engine::{EngineError, LogEntry, SignalLog, TomlStrategySpec};
use stockwise_venues::backup::NOT_KEPT;
use stockwise_venues::route_venue;

/// Why a check was not saved.
pub(super) const IS_OTHER_PERIOD: &str = "because `--from` tests another period";
pub(super) const NOT_ASKED: &str = "because of `--no-log`";
const NOT_WRITTEN: &str = "your signal log could not be written";

/// Where the signals are saved.
pub(in crate::cli) fn log_path() -> PathBuf {
    account::shared("signals.db")
}

/// Save every answer among `rows` in the log at `path`, but none that Massive's prices gave, also those of a symbol that the rule looks at: an entry has a
/// close and is there for good. The signals are shown also when that fails, so
/// this returns a warning instead of an error.
pub(super) fn keep(
    rows: &mut [Row],
    spec: &TomlStrategySpec,
    path: &Path,
    now_ns: i64,
) -> Option<String> {
    let (from_massive, rows): (Vec<_>, Vec<_>) = rows
        .iter_mut()
        .filter(|row| row.tested().is_ok())
        .partition(|row| row.instead.is_some() || row.looked_at_instead);
    for row in from_massive {
        row.saved = Some(Err(NOT_KEPT));
    }
    if rows.is_empty() {
        return None;
    }
    let mut failed: Option<EngineError> = None;
    let log = SignalLog::open(path).map_err(|e| failed = Some(e)).ok();
    let (settings, settings_hash) = spec.signal_settings();
    for row in rows {
        let Ok(signal) = row.tested() else { continue };
        let entry = LogEntry {
            made_at_ns: now_ns,
            day: output::last_day(signal),
            since: signal.since_ns.map(|ns| local_date(&signal.instrument, ns)),
            instrument: signal.instrument.clone(),
            currency: signal.result.initial_cash.currency,
            answer: signal.answer.clone(),
            close: signal.last_bar.close.as_decimal(),
            official_close: !row.unofficial,
            source: route_venue(&signal.instrument).into(),
            strategy: spec.name.clone(),
            settings: settings.clone(),
            settings_hash: settings_hash.clone(),
            version: env!("CARGO_PKG_VERSION").into(),
        };
        let saved = log.as_ref().map(|log| log.add(&entry));
        row.saved = Some(match saved {
            Some(Ok(saved)) => Ok(saved),
            Some(Err(e)) => {
                failed.get_or_insert(e);
                Err(NOT_WRITTEN)
            }
            None => Err(NOT_WRITTEN),
        });
    }
    failed.map(|e| format!("signals were not saved in {}: {e}", path.display()))
}

/// Note why the answers among `rows` are not saved.
pub(super) fn leave_out(rows: &mut [Row], why: &'static str) {
    for row in rows.iter_mut().filter(|row| row.tested().is_ok()) {
        row.saved = Some(Err(why));
    }
}
