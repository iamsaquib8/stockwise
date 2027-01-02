//! Corporate-event calendar cache, local TOML/CSV overrides, and strategy earnings guardrails.
//!
//! Upcoming earnings dates can be loaded from the local cache under [`stockwise_types::folders`]
//! and overridden or extended with user-supplied TOML/CSV files (`corporate_events.toml`,
//! `corporate_events.csv`, `earnings.toml`, or `earnings.csv`). Everything works completely offline.

use crate::error::EngineError;
use crate::loss_limit::LossLimit;
use crate::reason::{Reason, ReasonKind, Reasons};
use crate::rebalance::BasketChoice;
use crate::short::Direction;
use crate::sim::OpenOrder;
use crate::strategy::{HeldOff, MissedRebalance, Strategy, StrategyContext, saved_state};
use chrono::{Duration, NaiveDate};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use stockwise_bus::EventEnvelope;
use stockwise_bus::holidays::{ExtraDays, exchange_date, is_trading_day};
use stockwise_types::{
    Bar, ExecutionEvent, InstrumentId, MarketEvent, OrderIntent, OrderType, Qty, TimeInForce,
    folders, private_fs,
};

/// Default horizon (in trading days) for showing an upcoming earnings badge in the TUI/dashboard.
pub const DEFAULT_BADGE_DAYS: usize = 14;

/// Cache file name stored under [`folders::cache_dir`].
pub const CACHE_FILE_NAME: &str = "corporate_events.json";

/// User override file names checked under [`folders::settings_dir`] and [`folders::data_dir`].
pub const OVERRIDE_FILE_NAMES: &[&str] = &[
    "corporate_events.toml",
    "corporate_events.csv",
    "earnings.toml",
    "earnings.csv",
];

/// Kind of scheduled corporate event.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CorporateEventKind {
    #[default]
    Earnings,
    BoardMeeting,
    Split,
    Bonus,
    Dividend,
}

impl CorporateEventKind {
    /// Parse a kind name case-insensitively (`earnings`, `board_meeting`, `split`, `bonus`, `dividend`).
    pub fn parse(raw: &str) -> Result<Self, EngineError> {
        match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "" | "earnings" | "results" => Ok(Self::Earnings),
            "board_meeting" | "board" => Ok(Self::BoardMeeting),
            "split" => Ok(Self::Split),
            "bonus" => Ok(Self::Bonus),
            "dividend" | "div" => Ok(Self::Dividend),
            other => Err(EngineError::InvalidCorporateEvents(format!(
                "unknown corporate event kind {other:?}; use earnings, board_meeting, split, bonus, or dividend"
            ))),
        }
    }

    /// Short label for badges and tables.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Earnings => "earnings",
            Self::BoardMeeting => "board meeting",
            Self::Split => "split",
            Self::Bonus => "bonus",
            Self::Dividend => "dividend",
        }
    }
}

/// A single scheduled corporate event for an instrument.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorporateEvent {
    pub instrument: InstrumentId,
    pub date: NaiveDate,
    #[serde(default)]
    pub kind: CorporateEventKind,
    #[serde(default = "default_source")]
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

fn default_source() -> String {
    "local".into()
}

/// A recorded suppression of an entry order because of an upcoming earnings event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EarningsBlock {
    pub instrument: InstrumentId,
    pub date: NaiveDate,
    pub earnings_date: NaiveDate,
    pub trading_days_away: usize,
    pub reason: String,
}

/// Format the refusal reason for an entry blocked due to upcoming earnings.
#[must_use]
pub fn blocked_message(trading_days_away: usize, earnings_date: NaiveDate) -> String {
    match trading_days_away {
        0 => format!("blocked: earnings today ({earnings_date})"),
        1 => format!("blocked: earnings in 1 trading day ({earnings_date})"),
        n => format!("blocked: earnings in {n} trading days ({earnings_date})"),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TomlCalendarFile {
    #[serde(default)]
    events: Vec<TomlEventEntry>,
    #[serde(default)]
    earnings: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TomlEventEntry {
    symbol: String,
    date: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    source: Option<String>,
}

/// In-memory index of corporate events, keyed by canonical [`InstrumentId`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EarningsCalendar {
    events: BTreeMap<InstrumentId, Vec<CorporateEvent>>,
}

impl EarningsCalendar {
    /// Create an empty calendar.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a calendar from an iterator of [`CorporateEvent`]s.
    #[must_use]
    pub fn from_events(events: impl IntoIterator<Item = CorporateEvent>) -> Self {
        let mut cal = Self::new();
        for event in events {
            cal.insert(event);
        }
        cal
    }

    /// Insert an event, keeping events per symbol sorted by `(date, kind)` and deduplicated.
    /// Later inserts with the same `(canonical_id, date, kind)` overwrite earlier ones.
    pub fn insert(&mut self, mut event: CorporateEvent) {
        let key = event.instrument.canonical();
        event.instrument = key.clone();
        let list = self.events.entry(key).or_default();
        if let Some(existing) = list
            .iter_mut()
            .find(|e| e.date == event.date && e.kind == event.kind)
        {
            *existing = event;
        } else {
            list.push(event);
            list.sort_by_key(|e| (e.date, e.kind));
        }
    }

    /// Merge `other` into `self`; entries in `other` override matching `(symbol, date, kind)`.
    pub fn merge(&mut self, other: &Self) {
        for events in other.events.values() {
            for event in events {
                self.insert(event.clone());
            }
        }
    }

    /// Parse a local TOML corporate-event file.
    ///
    /// Supports both `[[events]]` entries and shorthand `[earnings]` tables mapping
    /// symbol names to arrays of `YYYY-MM-DD` date strings.
    pub fn from_toml(text: &str) -> Result<Self, EngineError> {
        let parsed: TomlCalendarFile = toml::from_str(text).map_err(|e| {
            EngineError::InvalidCorporateEvents(format!("invalid corporate events TOML: {e}"))
        })?;
        let mut cal = Self::new();
        for entry in parsed.events {
            let instrument: InstrumentId = entry.symbol.trim().parse().map_err(|e| {
                EngineError::InvalidCorporateEvents(format!(
                    "invalid symbol {:?} in corporate events TOML: {e}",
                    entry.symbol
                ))
            })?;
            let date = parse_date(&entry.date, "corporate events TOML")?;
            let kind = match entry.kind.as_deref() {
                Some(raw) => CorporateEventKind::parse(raw)?,
                None => CorporateEventKind::Earnings,
            };
            cal.insert(CorporateEvent {
                instrument,
                date,
                kind,
                source: entry.source.unwrap_or_else(|| "toml".into()),
                note: entry.note.filter(|n| !n.trim().is_empty()),
            });
        }
        for (symbol, dates) in parsed.earnings {
            let instrument: InstrumentId = symbol.trim().parse().map_err(|e| {
                EngineError::InvalidCorporateEvents(format!(
                    "invalid symbol {symbol:?} in [earnings] TOML: {e}"
                ))
            })?;
            for raw_date in dates {
                let date = parse_date(&raw_date, "[earnings] TOML")?;
                cal.insert(CorporateEvent {
                    instrument: instrument.clone(),
                    date,
                    kind: CorporateEventKind::Earnings,
                    source: "toml".into(),
                    note: None,
                });
            }
        }
        Ok(cal)
    }

    /// Parse a local CSV corporate-event file (`symbol,date[,kind[,note]]`).
    ///
    /// An optional leading UTF-8 BOM, blank lines, and `#` comments are ignored.
    /// A header line starting with `symbol` is optional. Quoted CSV fields (including
    /// commas inside `note` and `""` escapes) are supported.
    pub fn from_csv(text: &str) -> Result<Self, EngineError> {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut cal = Self::new();
        let mut seen_data_line = false;
        for (idx, raw_line) in text.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let fields = parse_csv_fields(line, idx + 1)?;
            if !seen_data_line {
                seen_data_line = true;
                if fields
                    .first()
                    .is_some_and(|f| f.eq_ignore_ascii_case("symbol"))
                {
                    continue;
                }
            }
            if fields.len() < 2 {
                return Err(EngineError::InvalidCorporateEvents(format!(
                    "line {} of corporate events CSV needs at least `symbol,date`, got {line:?}",
                    idx + 1
                )));
            }
            let instrument: InstrumentId = fields[0].parse().map_err(|e| {
                EngineError::InvalidCorporateEvents(format!(
                    "invalid symbol {:?} on line {} of corporate events CSV: {e}",
                    fields[0],
                    idx + 1
                ))
            })?;
            let date = parse_date(
                &fields[1],
                &format!("line {} of corporate events CSV", idx + 1),
            )?;
            let kind = match fields.get(2) {
                Some(raw) => CorporateEventKind::parse(raw)?,
                None => CorporateEventKind::Earnings,
            };
            let note = fields
                .get(3)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            cal.insert(CorporateEvent {
                instrument,
                date,
                kind,
                source: "csv".into(),
                note,
            });
        }
        Ok(cal)
    }

    /// Parse a JSON cache file previously written by [`Self::save_cache`].
    pub fn from_json(text: &str) -> Result<Self, EngineError> {
        serde_json::from_str(text).map_err(|e| {
            EngineError::InvalidCorporateEvents(format!("invalid corporate events cache JSON: {e}"))
        })
    }

    /// Load a corporate-event file based on its extension (`.toml`, `.csv`, or `.json`).
    pub fn load_file(path: &Path) -> Result<Self, EngineError> {
        let text = std::fs::read_to_string(path).map_err(|source| EngineError::Io {
            path: path.display().to_string(),
            source,
        })?;
        match path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("toml") => Self::from_toml(&text),
            Some("csv") => Self::from_csv(&text),
            Some("json") => Self::from_json(&text),
            other => Err(EngineError::InvalidCorporateEvents(format!(
                "unsupported corporate events file extension {other:?} for {} (use .toml, .csv, or .json)",
                path.display()
            ))),
        }
    }

    /// Persist this calendar to a JSON cache file using private filesystem permissions.
    pub fn save_cache(&self, path: &Path) -> Result<(), EngineError> {
        if let Some(parent) = path.parent() {
            private_fs::create_dir_all(parent).map_err(|source| EngineError::Io {
                path: parent.display().to_string(),
                source,
            })?;
        }
        let body = serde_json::to_vec_pretty(self)?;
        private_fs::write(path, &body).map_err(|source| EngineError::Io {
            path: path.display().to_string(),
            source,
        })
    }

    /// Path of the default JSON cache file under [`folders::cache_dir`].
    #[must_use]
    pub fn default_cache_path() -> Option<PathBuf> {
        folders::cache_dir().map(|dir| dir.join(CACHE_FILE_NAME))
    }

    /// Candidate local override files checked under [`folders::settings_dir`] and [`folders::data_dir`].
    #[must_use]
    pub fn default_override_paths() -> Vec<PathBuf> {
        let mut paths = Vec::new();
        let mut push_dir = |dir: PathBuf| {
            for name in OVERRIDE_FILE_NAMES {
                let candidate = dir.join(name);
                if !paths.contains(&candidate) {
                    paths.push(candidate);
                }
            }
        };
        if let Some(dir) = folders::settings_dir() {
            push_dir(dir);
        }
        push_dir(folders::data_dir());
        paths
    }

    /// Load the cached corporate events and merge any local TOML/CSV overrides.
    ///
    /// Missing files are ignored. Returns the loaded calendar and any non-fatal warnings from
    /// malformed files.
    #[must_use]
    pub fn load_default_checked() -> (Self, Vec<String>) {
        let mut cal = Self::new();
        let mut warnings = Vec::new();
        if let Some(cache_path) = Self::default_cache_path()
            && cache_path.exists()
        {
            match Self::load_file(&cache_path) {
                Ok(loaded) => cal.merge(&loaded),
                Err(err) => warnings.push(format!("ignoring {}: {err}", cache_path.display())),
            }
        }
        for path in Self::default_override_paths() {
            if !path.exists() {
                continue;
            }
            match Self::load_file(&path) {
                Ok(loaded) => cal.merge(&loaded),
                Err(err) => warnings.push(format!("ignoring {}: {err}", path.display())),
            }
        }
        (cal, warnings)
    }

    /// Load the cached corporate events and merge any local TOML/CSV overrides.
    #[must_use]
    pub fn load_default() -> Self {
        Self::load_default_checked().0
    }

    /// Whether the calendar is completely empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Whether the calendar has any earnings dates for `id`.
    #[must_use]
    pub fn has_earnings_for(&self, id: &InstrumentId) -> bool {
        self.events_for(id)
            .iter()
            .any(|e| e.kind == CorporateEventKind::Earnings)
    }

    /// All events for `id`, sorted by `(date, kind)`.
    #[must_use]
    pub fn events_for(&self, id: &InstrumentId) -> &[CorporateEvent] {
        self.events.get(&id.canonical()).map_or(&[], Vec::as_slice)
    }

    /// All events across all instruments, sorted by instrument then `(date, kind)`.
    #[must_use]
    pub fn all_events(&self) -> Vec<&CorporateEvent> {
        self.events.values().flatten().collect()
    }

    /// Symbols from `symbols` that have no earnings dates in this calendar.
    #[must_use]
    pub fn missing_symbols<'a>(
        &self,
        symbols: impl IntoIterator<Item = &'a InstrumentId>,
    ) -> Vec<InstrumentId> {
        let mut seen = BTreeSet::new();
        let mut missing = Vec::new();
        for id in symbols {
            let key = id.canonical();
            if seen.insert(key.clone()) && !self.has_earnings_for(&key) {
                missing.push(id.clone());
            }
        }
        missing
    }

    /// Earliest earnings event for `id` on or after `from_date`.
    #[must_use]
    pub fn next_earnings(
        &self,
        id: &InstrumentId,
        from_date: NaiveDate,
    ) -> Option<&CorporateEvent> {
        self.events_for(id)
            .iter()
            .find(|e| e.kind == CorporateEventKind::Earnings && e.date >= from_date)
    }

    /// Number of trading days from `from_date` until the next earnings date on or after `from_date`.
    ///
    /// Returns `Some((0, edate))` if earnings are on `from_date` itself. Otherwise counts trading days
    /// strictly after `from_date` up to and including `edate` using [`is_trading_day`].
    #[must_use]
    pub fn trading_days_until_earnings(
        &self,
        id: &InstrumentId,
        from_date: NaiveDate,
    ) -> Option<(usize, NaiveDate)> {
        let event = self.next_earnings(id, from_date)?;
        let days = trading_days_between(id, from_date, event.date);
        Some((days, event.date))
    }

    /// Short display badge such as `"E: 3d"` when earnings are within `max_days` trading days.
    #[must_use]
    pub fn badge(
        &self,
        id: &InstrumentId,
        from_date: NaiveDate,
        max_days: usize,
    ) -> Option<String> {
        let (days, _) = self.trading_days_until_earnings(id, from_date)?;
        (days <= max_days).then(|| format!("E: {days}d"))
    }
}

/// Count trading days strictly after `from_date` up to and including `to_date`.
/// Returns `0` when `to_date <= from_date`.
#[must_use]
pub fn trading_days_between(id: &InstrumentId, from_date: NaiveDate, to_date: NaiveDate) -> usize {
    if to_date <= from_date {
        return 0;
    }
    let extra = ExtraDays::default();
    let mut count = 0usize;
    let mut cursor = from_date + Duration::days(1);
    while cursor <= to_date {
        if is_trading_day(id, cursor, &extra) {
            count += 1;
        }
        cursor += Duration::days(1);
    }
    count
}

fn parse_csv_fields(line: &str, line_num: usize) -> Result<Vec<String>, EngineError> {
    let mut fields = Vec::new();
    let mut chars = line.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        let mut field = String::new();
        if chars.peek() == Some(&'"') {
            chars.next();
            let mut closed = false;
            while let Some(c) = chars.next() {
                if c == '"' {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        field.push('"');
                    } else {
                        closed = true;
                        break;
                    }
                } else {
                    field.push(c);
                }
            }
            if !closed {
                return Err(EngineError::InvalidCorporateEvents(format!(
                    "unclosed quote on line {line_num} of corporate events CSV"
                )));
            }
            while chars.peek().is_some_and(|c| c.is_whitespace()) {
                chars.next();
            }
            fields.push(field.trim().to_string());
            match chars.next() {
                Some(',') => continue,
                None => break,
                Some(other) => {
                    return Err(EngineError::InvalidCorporateEvents(format!(
                        "unexpected character {other:?} after quoted field on line {line_num} of corporate events CSV"
                    )));
                }
            }
        } else {
            let mut ended_with_comma = false;
            for c in chars.by_ref() {
                if c == ',' {
                    ended_with_comma = true;
                    break;
                }
                field.push(c);
            }
            fields.push(field.trim().to_string());
            if !ended_with_comma {
                break;
            }
        }
    }
    Ok(fields)
}

fn parse_date(raw: &str, context: &str) -> Result<NaiveDate, EngineError> {
    let trimmed = raw.trim();
    NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").map_err(|e| {
        EngineError::InvalidCorporateEvents(format!(
            "invalid date {trimmed:?} in {context} (expected YYYY-MM-DD): {e}"
        ))
    })
}

#[derive(Serialize, Deserialize)]
struct SavedGuardrail {
    #[serde(default)]
    earnings_exit_seq: u64,
    #[serde(default)]
    inner: Option<Value>,
}

/// Wraps any [`Strategy`] to suppress new entries within `avoid_days` trading days of an upcoming
/// earnings date, and optionally exit open positions within `exit_before_days` trading days.
pub(crate) struct EarningsGuardrail {
    inner: Box<dyn Strategy>,
    calendar: Arc<EarningsCalendar>,
    avoid_days: Option<usize>,
    exit_before_days: Option<usize>,
    direction: Direction,
    blocked_reasons: BTreeMap<InstrumentId, String>,
    blocked_log: Vec<EarningsBlock>,
    own_reasons: Reasons,
    pending_exits: BTreeMap<InstrumentId, BTreeMap<String, Decimal>>,
    order_prefix: String,
    exit_seq: u64,
}

impl EarningsGuardrail {
    pub(crate) fn new(
        inner: Box<dyn Strategy>,
        calendar: Arc<EarningsCalendar>,
        avoid_days: Option<usize>,
        exit_before_days: Option<usize>,
        direction: Direction,
    ) -> Self {
        Self {
            inner,
            calendar,
            avoid_days,
            exit_before_days,
            direction,
            blocked_reasons: BTreeMap::new(),
            blocked_log: Vec::new(),
            own_reasons: Reasons::new(),
            pending_exits: BTreeMap::new(),
            order_prefix: String::new(),
            exit_seq: 0,
        }
    }

    fn earnings_hit(&self, inst: &InstrumentId, date: NaiveDate) -> Option<(usize, NaiveDate)> {
        let (days, edate) = self.calendar.trading_days_until_earnings(inst, date)?;
        let avoid_hit = self.avoid_days.is_some_and(|n| days <= n);
        let exit_hit = self.exit_before_days.is_some_and(|m| days <= m);
        (avoid_hit || exit_hit).then_some((days, edate))
    }

    fn has_pending_exit(&self, inst: &InstrumentId) -> bool {
        self.pending_exits
            .get(&inst.canonical())
            .is_some_and(|orders| !orders.is_empty())
    }

    fn track_exit_intent(&mut self, intent: &OrderIntent) {
        if let OrderIntent::Submit {
            client_order_id,
            instrument,
            side,
            qty,
            ..
        } = intent
            && *side == self.direction.exit()
        {
            self.pending_exits
                .entry(instrument.canonical())
                .or_default()
                .insert(client_order_id.clone(), qty.as_decimal());
        }
    }

    fn make_pre_earnings_exit(
        &mut self,
        inst: &InstrumentId,
        qty: Decimal,
        days: usize,
        edate: NaiveDate,
    ) -> OrderIntent {
        self.exit_seq += 1;
        let prefix = if self.order_prefix.is_empty() {
            self.inner.name().to_string()
        } else {
            self.order_prefix.clone()
        };
        let client_order_id = format!("{prefix}-earn-exit-{}", self.exit_seq);
        let text = format!(
            "exit before earnings in {days} trading {} ({edate})",
            if days == 1 { "day" } else { "days" }
        );
        self.own_reasons.push((
            client_order_id.clone(),
            Reason::new(ReasonKind::EarningsExit, text),
        ));
        let intent = OrderIntent::Submit {
            client_order_id,
            instrument: inst.clone(),
            side: self.direction.exit(),
            qty: Qty::new(qty),
            order_type: OrderType::Market,
            tif: TimeInForce::Day,
        };
        self.track_exit_intent(&intent);
        intent
    }

    fn filter_intents(
        &mut self,
        intents: Vec<OrderIntent>,
        waiting: &[OpenOrder],
        date_for: impl Fn(&InstrumentId) -> NaiveDate,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let entry_side = self.direction.entry();
        let exit_side = self.direction.exit();
        let mut out = Vec::with_capacity(intents.len());
        let mut exiting_instruments = BTreeSet::new();

        for intent in &intents {
            if let OrderIntent::Submit {
                instrument, side, ..
            } = intent
                && *side == exit_side
            {
                exiting_instruments.insert(instrument.canonical());
            }
        }

        for intent in intents {
            if let OrderIntent::Submit {
                instrument, side, ..
            } = &intent
            {
                if *side == exit_side {
                    self.track_exit_intent(&intent);
                } else if *side == entry_side {
                    let date = date_for(instrument);
                    if let Some((days, edate)) = self.earnings_hit(instrument, date) {
                        let reason = blocked_message(days, edate);
                        self.blocked_reasons
                            .insert(instrument.canonical(), reason.clone());
                        self.blocked_log.push(EarningsBlock {
                            instrument: instrument.clone(),
                            date,
                            earnings_date: edate,
                            trading_days_away: days,
                            reason,
                        });
                        continue;
                    }
                    self.blocked_reasons.remove(&instrument.canonical());
                }
            }
            out.push(intent);
        }

        // If `exit_before_earnings_days` is active and we have a held position without an
        // existing exit order in flight, ensure a pre-earnings exit order is emitted.
        if let Some(m) = self.exit_before_days {
            let held: Vec<InstrumentId> = ctx
                .ledger
                .positions
                .keys()
                .filter(|id| !self.direction.held(ctx, id).is_zero())
                .cloned()
                .collect();
            for inst in held {
                let key = inst.canonical();
                let waiting_exit = waiting
                    .iter()
                    .any(|o| o.instrument.canonical() == key && o.side == exit_side);
                if exiting_instruments.contains(&key) || self.has_pending_exit(&key) || waiting_exit
                {
                    continue;
                }
                let date = date_for(&inst);
                if let Some((days, edate)) = self.calendar.trading_days_until_earnings(&inst, date)
                    && days <= m
                {
                    let qty = self.direction.held(ctx, &inst);
                    out.push(self.make_pre_earnings_exit(&inst, qty, days, edate));
                }
            }
        }

        out
    }

    fn update_status_for(&mut self, inst: &InstrumentId, date: NaiveDate) {
        if let Some((days, edate)) = self.earnings_hit(inst, date) {
            self.blocked_reasons
                .insert(inst.canonical(), blocked_message(days, edate));
        } else {
            self.blocked_reasons.remove(&inst.canonical());
        }
    }
}

impl Strategy for EarningsGuardrail {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        self.own_reasons.clear();
        let inst = env.payload.instrument();
        let ts_ns = match &env.payload {
            MarketEvent::Bar(bar) => bar.open_ts_ns,
            MarketEvent::Tick(tick) => tick.ts_ns,
            MarketEvent::BookSnapshot(book) => book.ts_ns,
        };
        let event_date = exchange_date(inst, ts_ns);
        self.update_status_for(inst, event_date);

        let intents = self.inner.on_event(env, ctx);
        let entry_side = self.direction.entry();
        let exit_side = self.direction.exit();
        let mut out = Vec::with_capacity(intents.len());
        let mut exiting_instruments = BTreeSet::new();

        for intent in intents {
            if let OrderIntent::Submit {
                instrument, side, ..
            } = &intent
            {
                if *side == exit_side {
                    exiting_instruments.insert(instrument.canonical());
                    self.track_exit_intent(&intent);
                } else if *side == entry_side {
                    let check_date = if instrument.canonical() == inst.canonical() {
                        event_date
                    } else {
                        exchange_date(instrument, ts_ns)
                    };
                    if let Some((days, edate)) = self.earnings_hit(instrument, check_date) {
                        let reason = blocked_message(days, edate);
                        self.blocked_reasons
                            .insert(instrument.canonical(), reason.clone());
                        self.blocked_log.push(EarningsBlock {
                            instrument: instrument.clone(),
                            date: check_date,
                            earnings_date: edate,
                            trading_days_away: days,
                            reason,
                        });
                        continue;
                    }
                    self.blocked_reasons.remove(&instrument.canonical());
                }
            }
            out.push(intent);
        }

        if let Some(m) = self.exit_before_days
            && !exiting_instruments.contains(&inst.canonical())
            && !self.has_pending_exit(inst)
            && let qty = self.direction.held(ctx, inst)
            && !qty.is_zero()
            && let Some((days, edate)) = self.calendar.trading_days_until_earnings(inst, event_date)
            && days <= m
        {
            out.push(self.make_pre_earnings_exit(inst, qty, days, edate));
        }

        out
    }

    fn reasons(&self) -> Reasons {
        let mut all = self.inner.reasons();
        all.extend(self.own_reasons.iter().cloned());
        all
    }

    fn on_bars_end(
        &mut self,
        now_ns: i64,
        waiting: &[OpenOrder],
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let intents = self.inner.on_bars_end(now_ns, waiting, ctx);
        if intents.is_empty() {
            return intents;
        }
        self.filter_intents(intents, waiting, |id| exchange_date(id, now_ns), ctx)
    }

    fn on_execution(&mut self, env: &EventEnvelope<ExecutionEvent>, ctx: &StrategyContext<'_>) {
        match &env.payload {
            ExecutionEvent::Cancelled { client_order_id }
            | ExecutionEvent::Rejected {
                client_order_id, ..
            } => {
                self.pending_exits.retain(|_, orders| {
                    orders.remove(client_order_id);
                    !orders.is_empty()
                });
            }
            ExecutionEvent::Filled(fill) => {
                let key = fill.instrument.canonical();
                if self.direction.held(ctx, &fill.instrument).is_zero() {
                    self.pending_exits.remove(&key);
                } else if fill.side == self.direction.exit()
                    && let Some(orders) = self.pending_exits.get_mut(&key)
                {
                    if let Some(remaining) = orders.get_mut(&fill.client_order_id) {
                        *remaining -= fill.fill_qty.as_decimal();
                        if *remaining <= Decimal::ZERO {
                            orders.remove(&fill.client_order_id);
                        }
                    }
                    if orders.is_empty() {
                        self.pending_exits.remove(&key);
                    }
                }
            }
            ExecutionEvent::Accepted { .. } => {}
        }
        self.inner.on_execution(env, ctx);
    }

    fn on_staged(&mut self, id: &str, waits_as: &str) {
        self.inner.on_staged(id, waits_as);
    }

    fn on_reference(&mut self, bar: &Bar) {
        self.inner.on_reference(bar);
    }

    fn set_order_prefix(&mut self, prefix: &str) {
        self.order_prefix = prefix.to_string();
        self.inner.set_order_prefix(prefix);
    }

    fn save(&self) -> Option<Value> {
        let inner = self.inner.save();
        if self.exit_seq == 0 {
            return inner;
        }
        serde_json::to_value(SavedGuardrail {
            earnings_exit_seq: self.exit_seq,
            inner,
        })
        .ok()
    }

    fn restore(&mut self, saved: &Value) -> Result<(), EngineError> {
        if let Some(obj) = saved.as_object()
            && obj.contains_key("earnings_exit_seq")
        {
            let state: SavedGuardrail = saved_state(saved)?;
            self.exit_seq = state.earnings_exit_seq;
            return state
                .inner
                .map_or(Ok(()), |inner| self.inner.restore(&inner));
        }
        self.inner.restore(saved)
    }

    fn missed_rebalance(&self) -> Option<MissedRebalance> {
        self.inner.missed_rebalance()
    }

    fn take_choice(&mut self) -> Option<BasketChoice> {
        self.inner.take_choice()
    }

    fn leave_out(&mut self, symbols: &[InstrumentId], newest: &Bar) {
        self.inner.leave_out(symbols, newest);
    }

    fn loss_limit(&self) -> Option<LossLimit> {
        self.inner.loss_limit()
    }

    fn bars_to_wait(&self, instrument: &InstrumentId) -> Option<usize> {
        self.inner.bars_to_wait(instrument)
    }

    fn held_off(&self, instrument: &InstrumentId) -> Option<HeldOff> {
        self.inner.held_off(instrument)
    }

    fn blocked_reason(&self, instrument: &InstrumentId) -> Option<String> {
        self.blocked_reasons
            .get(&instrument.canonical())
            .cloned()
            .or_else(|| self.inner.blocked_reason(instrument))
    }

    fn earnings_blocks(&self) -> Vec<EarningsBlock> {
        let mut all = self.inner.earnings_blocks();
        all.extend(self.blocked_log.iter().cloned());
        all
    }

    fn warnings(&self) -> Vec<String> {
        self.inner.warnings()
    }

    fn left_out(&self) -> Vec<String> {
        let mut out = self.inner.left_out();
        if !self.blocked_log.is_empty() {
            let n = self.blocked_log.len();
            let noun = if n == 1 { "entry" } else { "entries" };
            let setting = if self.avoid_days.is_some() {
                "avoid_earnings_days"
            } else {
                "exit_before_earnings_days"
            };
            out.push(format!("{n} {noun} blocked by {setting}"));
        }
        out
    }

    fn clear_warnings(&mut self) {
        self.blocked_log.clear();
        self.inner.clear_warnings();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_toml_events_and_shorthand_earnings() {
        let toml = r#"
[earnings]
"INFY.NS" = ["2026-01-16", "2026-04-17"]

[[events]]
symbol = "AAPL"
date = "2026-01-29"
kind = "earnings"
note = "Q1 FY26"

[[events]]
symbol = "AAPL"
date = "2026-02-10"
kind = "board_meeting"
"#;
        let cal = EarningsCalendar::from_toml(toml).unwrap();
        let infy: InstrumentId = "INFY.NS".parse().unwrap();
        let aapl: InstrumentId = "AAPL".parse().unwrap();
        let msft: InstrumentId = "MSFT".parse().unwrap();

        assert!(cal.has_earnings_for(&infy));
        assert!(cal.has_earnings_for(&aapl));
        assert!(!cal.has_earnings_for(&msft));
        assert_eq!(cal.events_for(&infy).len(), 2);
        assert_eq!(cal.events_for(&aapl).len(), 2);
        assert_eq!(
            cal.next_earnings(&aapl, NaiveDate::from_ymd_opt(2026, 1, 20).unwrap())
                .unwrap()
                .note
                .as_deref(),
            Some("Q1 FY26")
        );
        assert_eq!(cal.missing_symbols([&infy, &aapl, &msft]), vec![msft]);
    }

    #[test]
    fn parses_csv_with_header_comments_and_defaults() {
        let csv = r#"
# Local overrides for NSE small caps
symbol,date,kind,note
INFY.NS,2026-01-16,earnings,Q3 results
TCS.NS,2026-01-12
RELIANCE.NS,2026-01-20,board_meeting,Dividend decision
"#;
        let cal = EarningsCalendar::from_csv(csv).unwrap();
        let infy: InstrumentId = "INFY.NS".parse().unwrap();
        let tcs: InstrumentId = "TCS.NS".parse().unwrap();
        let rel: InstrumentId = "RELIANCE.NS".parse().unwrap();

        assert_eq!(cal.events_for(&infy).len(), 1);
        assert!(cal.has_earnings_for(&tcs));
        assert!(!cal.has_earnings_for(&rel));
        assert_eq!(
            cal.events_for(&rel)[0].kind,
            CorporateEventKind::BoardMeeting
        );
    }

    #[test]
    fn counts_trading_days_skipping_weekends() {
        let aapl: InstrumentId = "AAPL".parse().unwrap();
        // 2026-01-09 is Friday, 2026-01-12 is Monday.
        let fri = NaiveDate::from_ymd_opt(2026, 1, 9).unwrap();
        let mon = NaiveDate::from_ymd_opt(2026, 1, 12).unwrap();
        let wed = NaiveDate::from_ymd_opt(2026, 1, 14).unwrap();
        assert_eq!(trading_days_between(&aapl, fri, fri), 0);
        assert_eq!(trading_days_between(&aapl, fri, mon), 1);
        assert_eq!(trading_days_between(&aapl, fri, wed), 3);
    }

    #[test]
    fn badge_formats_countdown_within_horizon() {
        let aapl: InstrumentId = "AAPL".parse().unwrap();
        let edate = NaiveDate::from_ymd_opt(2026, 1, 14).unwrap();
        let cal = EarningsCalendar::from_events([CorporateEvent {
            instrument: aapl.clone(),
            date: edate,
            kind: CorporateEventKind::Earnings,
            source: "test".into(),
            note: None,
        }]);
        let fri = NaiveDate::from_ymd_opt(2026, 1, 9).unwrap();
        assert_eq!(cal.badge(&aapl, fri, 5), Some("E: 3d".into()));
        assert_eq!(cal.badge(&aapl, fri, 2), None);
        assert_eq!(cal.badge(&aapl, edate, 5), Some("E: 0d".into()));
    }

    #[test]
    fn parses_csv_with_bom_comments_header_and_quoted_notes() {
        let csv = "\u{feff}\n# Local overrides\nSYMBOL,DATE,KIND,NOTE\nINFY.NS,2026-01-16,earnings,\"Q3 results, \"\"revised\"\"\"\n";
        let cal = EarningsCalendar::from_csv(csv).unwrap();
        let infy: InstrumentId = "INFY.NS".parse().unwrap();
        let events = cal.events_for(&infy);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].note.as_deref(), Some("Q3 results, \"revised\""));
        assert!(EarningsCalendar::from_csv("AAPL,2026-01-14,earnings,\"unclosed").is_err());
    }

    #[test]
    fn rejects_invalid_csv_and_toml() {
        assert!(EarningsCalendar::from_csv("BAD_LINE").is_err());
        assert!(EarningsCalendar::from_csv("AAPL,not-a-date").is_err());
        assert!(EarningsCalendar::from_csv("AAPL,2026-01-10,bogus").is_err());
        assert!(EarningsCalendar::from_toml("[earnings]\nAAPL = [\"2026-99-99\"]").is_err());
    }

    #[test]
    fn round_trips_json_cache() {
        let aapl: InstrumentId = "AAPL".parse().unwrap();
        let cal = EarningsCalendar::from_events([CorporateEvent {
            instrument: aapl,
            date: NaiveDate::from_ymd_opt(2026, 1, 29).unwrap(),
            kind: CorporateEventKind::Earnings,
            source: "cache".into(),
            note: Some("Q1".into()),
        }]);
        let json = serde_json::to_string(&cal).unwrap();
        let restored = EarningsCalendar::from_json(&json).unwrap();
        assert_eq!(cal, restored);
    }

    #[test]
    fn blocks_cross_symbol_entries_respects_waiting_exits_and_restores_legacy_state() {
        use crate::ledger::PortfolioLedger;
        use chrono::TimeZone;
        use rust_decimal_macros::dec;
        use stockwise_bus::{EventPriority, MonotonicSeq, SimulatedClock};
        use stockwise_types::{Currency, Fill, Money, Price, Side};

        struct CrossSymbolInner(InstrumentId);
        impl Strategy for CrossSymbolInner {
            fn name(&self) -> &str {
                "cross"
            }
            fn on_event(
                &mut self,
                _env: &EventEnvelope<MarketEvent>,
                _ctx: &StrategyContext<'_>,
            ) -> Vec<OrderIntent> {
                vec![OrderIntent::Submit {
                    client_order_id: "cross-buy".into(),
                    instrument: self.0.clone(),
                    side: Side::Buy,
                    qty: Qty::new(dec!(1)),
                    order_type: OrderType::Market,
                    tif: TimeInForce::Day,
                }]
            }
            fn on_bars_end(
                &mut self,
                _now_ns: i64,
                _waiting: &[OpenOrder],
                _ctx: &StrategyContext<'_>,
            ) -> Vec<OrderIntent> {
                vec![OrderIntent::Submit {
                    client_order_id: "cross-end-buy".into(),
                    instrument: self.0.clone(),
                    side: Side::Buy,
                    qty: Qty::new(dec!(1)),
                    order_type: OrderType::Market,
                    tif: TimeInForce::Day,
                }]
            }
        }

        let aapl: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let msft: InstrumentId = "ALPACA:MSFT".parse().unwrap();
        let ts_ns = chrono::Utc
            .with_ymd_and_hms(2026, 1, 13, 14, 30, 0)
            .unwrap()
            .timestamp_nanos_opt()
            .unwrap();
        let cal = Arc::new(EarningsCalendar::from_events([
            CorporateEvent {
                instrument: aapl.clone(),
                date: NaiveDate::from_ymd_opt(2026, 1, 15).unwrap(),
                kind: CorporateEventKind::Earnings,
                source: "test".into(),
                note: None,
            },
            CorporateEvent {
                instrument: msft.clone(),
                date: NaiveDate::from_ymd_opt(2026, 1, 15).unwrap(),
                kind: CorporateEventKind::Earnings,
                source: "test".into(),
                note: None,
            },
        ]));

        let mut ledger = PortfolioLedger::new();
        ledger
            .deposit(Money::new(dec!(100_000), Currency::USD))
            .unwrap();
        let p = Price::try_new(dec!(100)).unwrap();
        ledger
            .apply_fill(
                &Fill {
                    client_order_id: "buy-1".into(),
                    venue_order_id: "v-1".into(),
                    instrument: aapl.clone(),
                    side: Side::Buy,
                    fill_qty: Qty::new(dec!(10)),
                    fill_price: p,
                    fee: Money::new(Decimal::ZERO, Currency::USD),
                    ts_ns,
                },
                Currency::USD,
                Decimal::ONE,
            )
            .unwrap();
        let mut prices = BTreeMap::new();
        prices.insert(aapl.clone(), p);
        let clock = SimulatedClock::new(ts_ns);
        let ctx = StrategyContext::new(&clock, &ledger, &prices);

        let mut guardrail = EarningsGuardrail::new(
            Box::new(CrossSymbolInner(msft)),
            cal,
            None,
            Some(2),
            Direction::Long,
        );
        // Legacy raw-inner saved state should be accepted without error.
        guardrail.restore(&serde_json::json!({})).unwrap();

        let waiting = [OpenOrder {
            client_order_id: "existing-exit".into(),
            instrument: aapl.clone(),
            side: Side::Sell,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Market,
            tif: TimeInForce::Day,
            placed_ns: ts_ns,
            by_volume: None,
        }];
        let end_intents = guardrail.on_bars_end(ts_ns, &waiting, &ctx);
        assert!(
            end_intents.is_empty(),
            "expected waiting exit to suppress duplicate exit and MSFT entry to be blocked: {end_intents:?}"
        );
        assert!(
            guardrail
                .left_out()
                .iter()
                .any(|l| l.contains("exit_before_earnings_days")),
            "unexpected left_out: {:?}",
            guardrail.left_out()
        );

        let env = EventEnvelope::new(
            MonotonicSeq(1),
            ts_ns,
            EventPriority::Market,
            MarketEvent::Bar(Bar {
                instrument: aapl,
                open_ts_ns: ts_ns,
                close_ts_ns: ts_ns + 6 * 3_600 * 1_000_000_000,
                open: p,
                high: p,
                low: p,
                close: p,
                volume: dec!(10_000),
            }),
        );
        let intents = guardrail.on_event(&env, &ctx);
        assert_eq!(
            intents.len(),
            1,
            "expected only pre-earnings exit, got {intents:?}"
        );
        assert_eq!(intents[0].client_order_id(), "cross-earn-exit-1");
    }
}
