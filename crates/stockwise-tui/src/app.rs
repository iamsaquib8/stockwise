//! Pure application state, sorting, exact `Decimal` P&L helpers, and key handling for the TUI desk.

use crate::auto::{Answers, Auto, AutoKind};
use crate::keys::Palette;
use crate::marks::ChartTrade;
use crate::panes::Arrangement;
use crate::search::SearchLine;
use crate::split::OtherList;
use crate::status::Tone;
use crate::totals::{FxRates, Totals, comparable_values};
use crate::watchlists::{WatchlistAction, WatchlistPrompt};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;
use std::sync::Arc;
use stockwise_engine::{
    DEFAULT_BADGE_DAYS, EarningsCalendar, LONGEST_NOTE, OpenOrder, OrderSize, QuoteDate, StartPrice,
};
use stockwise_types::{
    Bar, Currency, Fill, InstrumentId, Money, OrderBookL2, Position, Price, Qty, RiskLimits,
    SessionState, Side, Split, SplitRatio, Tick,
};
use stockwise_venues::{SymbolState, SymbolStatus, close_for, route_venue};

/// Active tab on the StockWise terminal desk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeskTab {
    /// Tab `1`: Live multi-group watchlist with exact `Decimal` P&L.
    #[default]
    Watchlist,
    /// Tab `2`: Selected instrument OHLC chart with streaming SMA/EMA/RSI indicators.
    Chart,
    /// Tab `3`: Level-2 side-by-side Depth-of-Market order book.
    OrderBook,
    /// Tab `4`: Paper cash balances, open positions, recent fills, and risk gate status.
    Execution,
    /// Tab `5`: Approval queue for semi-auto bot proposals (`run --propose`).
    Queue,
    /// What saved signals say about the selected symbol. A pane of the desk, with no number of its own.
    Signal,
}

impl DeskTab {
    /// All tabs with a number, in the order of their keys (`1`–`5`).
    pub const ALL: [Self; 5] = [
        Self::Watchlist,
        Self::Chart,
        Self::OrderBook,
        Self::Execution,
        Self::Queue,
    ];

    /// Numeric tab index (`1`–`5`).
    #[must_use]
    pub const fn number(self) -> u8 {
        match self {
            Self::Watchlist | Self::Signal => 1,
            Self::Chart => 2,
            Self::OrderBook => 3,
            Self::Execution => 4,
            Self::Queue => 5,
        }
    }

    /// Short display label used in the top tab strip.
    #[must_use]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Watchlist => "Desk",
            Self::Chart => "Chart",
            Self::OrderBook => "Book",
            Self::Execution => "Exec",
            Self::Queue => "Queue",
            Self::Signal => "Signal",
        }
    }
}

/// Whose positions the watchlist and its totals show. The two are never added together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Account {
    /// What the user declared with `[[lots]]`.
    Holdings,
    /// The paper account.
    Paper,
}

impl Account {
    /// Name shown in the summary line.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Holdings => "Holdings",
            Self::Paper => "Paper",
        }
    }
}

/// What the user's broker holds, in a group of its own. It is in no total of another group, and never
/// becomes a holding of the user or of the paper account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerGroup {
    /// Where it is among the groups.
    pub(crate) index: usize,
    /// How many of each share.
    held: BTreeMap<InstrumentId, Decimal>,
}

/// Sort order applied to the active watchlist group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortOrder {
    /// Descending by intraday percentage change (`None` last).
    #[default]
    ChangePct,
    /// Descending by absolute mark-to-market position value (`None` last).
    Value,
    /// Ascending alphabetically by symbol, then venue.
    Alpha,
    /// Original configured insertion order.
    Custom,
}

impl SortOrder {
    /// Concise display label for the summary strip.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ChangePct => "CHG%",
            Self::Value => "VALUE",
            Self::Alpha => "ALPHA",
            Self::Custom => "CUSTOM",
        }
    }

    /// Cycle to the next sort order (`ChangePct -> Value -> Alpha -> Custom -> ChangePct`).
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::ChangePct => Self::Value,
            Self::Value => Self::Alpha,
            Self::Alpha => Self::Custom,
            Self::Custom => Self::ChangePct,
        }
    }
}

/// Single watchlist row carrying live quote fields and exact `Decimal` position metrics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchRow {
    /// Canonical instrument identifier (`VENUE:SYMBOL`).
    pub instrument: InstrumentId,
    /// Display venue identifier (e.g. `"BINANCE"`, `"COINBASE"`, `"YAHOO"`).
    pub venue: String,
    /// Currency of every amount in this row; `None` when the listing's is not known.
    pub currency: Option<Currency>,
    /// Last traded / mark price (`> 0`), or `None` until the first quote arrives.
    pub last: Option<Price>,
    /// Best bid price, if quoted.
    pub bid: Option<Price>,
    /// Best ask price, if quoted.
    pub ask: Option<Price>,
    /// Top-of-book spread (`ask - bid`), if both sides exist.
    pub spread: Option<Decimal>,
    /// Previous session close price for change % calculation.
    pub prev_close: Option<Price>,
    /// The last previous close the venue gave, and the time of the quote it came with.
    pub(crate) close: Option<(Price, i64)>,
    /// What the day began at, when the venue was last asked for the previous close.
    pub start: Option<StartPrice>,
    /// Percentage change versus `prev_close` (`((last - prev_close) / prev_close) * 100`).
    pub change_pct: Option<Decimal>,
    /// Whether anything is held, even when long and short lots cancel out.
    pub held: bool,
    /// Signed net open position quantity (`> 0` long, `< 0` short, `0` flat).
    pub qty: Decimal,
    /// Quantity-weighted average entry cost per unit, if a position is open.
    pub avg_cost: Option<Price>,
    /// Signed mark-to-market position value (`qty * last * multiplier`).
    pub market_value: Option<Decimal>,
    /// Exact unrealized P&L (`(last - avg_cost) * qty` or fee-adjusted `Position::unrealized_pnl`).
    pub unrealized_pnl: Option<Decimal>,
    /// How the price arrives: streamed, polled, or nothing yet.
    pub status: SymbolStatus,
    /// No answer from the feed for a while.
    pub stale: bool,
    /// Why the last request for a price failed, until one succeeds.
    pub error: Option<String>,
    /// Why the live socket is down, while prices are polled instead.
    pub stream_error: Option<String>,
    /// Market session the last price came with.
    pub session: SessionState,
    /// When the last price was made, by the venue's clock where it gives one.
    pub price_ts_ns: i64,
}

impl WatchRow {
    /// Whether `last` is a price from the latest update.
    fn is_current(&self) -> bool {
        self.error.is_none() && !self.stale && self.status != SymbolStatus::Connecting
    }

    /// Construct a flat row that waits for its first quote.
    #[must_use]
    pub fn new(instrument: InstrumentId) -> Self {
        Self {
            venue: route_venue(&instrument).to_ascii_uppercase(),
            currency: instrument.quote_currency().ok(),
            instrument,
            last: None,
            bid: None,
            ask: None,
            spread: None,
            prev_close: None,
            close: None,
            start: None,
            change_pct: None,
            held: false,
            qty: Decimal::ZERO,
            avg_cost: None,
            market_value: None,
            unrealized_pnl: None,
            status: SymbolStatus::Connecting,
            stale: false,
            error: None,
            stream_error: None,
            session: SessionState::Regular,
            price_ts_ns: 0,
        }
    }

    /// Recompute `spread`, `change_pct`, `market_value`, and `unrealized_pnl` using exact `Decimal`.
    ///
    /// For short positions (`qty < 0`), `(last - avg_cost) * qty` naturally yields positive P&L
    /// when `last < avg_cost` and negative P&L when `last > avg_cost`.
    pub fn recompute_metrics(&mut self) {
        self.spread = match (self.bid, self.ask) {
            (Some(bid), Some(ask)) => ask.as_decimal().checked_sub(bid.as_decimal()),
            _ => None,
        };
        self.recompute_change();
        if self.qty.is_zero() {
            self.market_value = None;
            self.unrealized_pnl = None;
        } else {
            self.market_value = self.last.and_then(|p| self.qty.checked_mul(p.as_decimal()));
            self.unrealized_pnl = self.avg_cost.and_then(|avg| {
                self.last?
                    .as_decimal()
                    .checked_sub(avg.as_decimal())?
                    .checked_mul(self.qty)
            });
        }
    }

    fn recompute_change(&mut self) {
        self.change_pct = self.prev_close.and_then(|pc| {
            let base = pc.as_decimal();
            if base <= Decimal::ZERO {
                return None;
            }
            self.last?
                .as_decimal()
                .checked_sub(base)?
                .checked_mul(dec!(100))?
                .checked_div(base)
        });
    }

    /// Apply a live L1 quote [`Tick`] and refresh derived exact `Decimal` metrics.
    pub fn apply_tick(&mut self, tick: &Tick) {
        if let Some(unit) = tick.instrument.unit() {
            self.instrument = self.instrument.clone().with_unit(unit);
            self.currency = self.instrument.quote_currency().ok();
        }
        self.last = Some(tick.last);
        self.bid = tick.bid;
        self.ask = tick.ask;
        self.session = tick.session;
        self.price_ts_ns = tick.ts_ns;
        self.prev_close = close_for(tick.ts_ns, self.close);
        self.recompute_metrics();
    }

    /// Take quantity, cost, value and P&L from what is held of this instrument.
    pub fn apply_position(&mut self, held: Option<&Position>) {
        let held = held.filter(|pos| !pos.lots.is_empty());
        self.held = held.is_some();
        self.qty = held.map_or(Decimal::ZERO, Position::net_qty);
        self.avg_cost = held
            .and_then(Position::avg_unit_cost)
            .and_then(|avg| Price::try_new(avg).ok());
        let marked = held.zip(self.last);
        self.market_value = marked.and_then(|(pos, mark)| pos.checked_market_value(mark).ok());
        // A cost typed in pence would show a loss of 99%.
        let typed_small = |cost: Price, mark| {
            let unit = self.instrument.unit();
            unit.is_some_and(|unit| unit.looks_small(cost.as_decimal(), mark))
        };
        self.unrealized_pnl = marked
            .filter(|(_, mark)| !self.avg_cost.is_some_and(|cost| typed_small(cost, *mark)))
            .and_then(|(pos, mark)| pos.checked_unrealized_pnl(mark).ok());
    }

    /// Show no value and no P&L: the last price is in another unit than the holding.
    pub(crate) fn leave_unvalued(&mut self) {
        self.market_value = None;
        self.unrealized_pnl = None;
    }
}

/// Named watchlist group holding ordered target instruments and their live rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchGroupState {
    /// Group tab name (e.g. `"Crypto"`, `"US Tech"`, `"India"`).
    pub name: String,
    /// Configured instrument order (`SortOrder::Custom`).
    pub symbols: Vec<InstrumentId>,
    /// One row per symbol, there from the start. Private to the crate, so that a group can
    /// only be made by [`Self::new`].
    pub(crate) rows: Vec<WatchRow>,
    /// It fills itself, and can only be read.
    pub(crate) auto: Option<Auto>,
}

impl WatchGroupState {
    /// Create a group whose rows wait for their first quote.
    #[must_use]
    pub fn new(name: impl Into<String>, symbols: Vec<InstrumentId>) -> Self {
        let symbols = InstrumentId::one_per_listing(symbols);
        Self {
            name: name.into(),
            rows: symbols.iter().cloned().map(WatchRow::new).collect(),
            symbols,
            auto: None,
        }
    }
}

/// Guarded paper order ticket modal state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderTicket {
    /// Editable canonical instrument string (e.g. `"BINANCE:BTCUSDT"`).
    pub symbol: String,
    /// Order direction (`Side::Buy` or `Side::Sell`).
    pub side: Side,
    /// Editable quantity string (`> 0`).
    pub qty: String,
    /// Editable limit price string (empty means `OrderType::Market`).
    pub limit: String,
    /// Editable stop price string (empty means that the order does not wait for one).
    pub stop: String,
    /// Why the user places the order, in their own words.
    pub note: String,
    /// The limit is the last price that the ticket was opened with, and not one that was typed.
    pub(crate) limit_is_last: bool,
    /// Currently focused input field (`0`: Symbol, `1`: Qty, `2`: Limit, `3`: Stop, `4`: Note).
    pub focused_field: usize,
    /// Validation or risk-gate rejection message shown inside the modal.
    pub error: Option<String>,
    /// Informational submission status shown inside the modal.
    pub status: Option<String>,
    /// A split of this share was found while the ticket was open. Until Enter says that this was read, no
    /// other key counts: one typed before could make a wrong quantity.
    pub(crate) unread_split: bool,
}

impl OrderTicket {
    /// Number of editable text fields in the ticket (`Symbol`, `Qty`, `Limit`, `Stop`, `Note`).
    pub const FIELD_COUNT: usize = 5;

    /// Whether letters go into the field that has the focus, and do not choose the side.
    const fn takes_letters(&self) -> bool {
        matches!(self.focused_field, 0 | 4)
    }

    /// Initialize an order ticket pre-populated with `instrument` and optional reference price.
    #[must_use]
    pub fn for_instrument(instrument: &InstrumentId, reference: Option<Price>) -> Self {
        Self {
            symbol: instrument.to_string(),
            side: Side::Buy,
            qty: String::new(),
            limit: reference
                .map(|p| p.as_decimal().normalize().to_string())
                .unwrap_or_default(),
            stop: String::new(),
            note: String::new(),
            limit_is_last: reference.is_some(),
            focused_field: 1,
            error: None,
            status: None,
            unread_split: false,
        }
    }

    /// Empty the quantity when it was typed for the shares from before a split of `id`.
    pub(crate) fn note_split(&mut self, id: &InstrumentId) {
        // One that is not typed yet can become any share.
        let other = InstrumentId::from_str(self.symbol.trim());
        if other.is_ok_and(|other| other.canonical() != id.canonical()) {
            return;
        }
        self.qty.clear();
        let prices = match self.old_prices() {
            prices if prices.is_empty() => prices,
            prices => format!(" and{prices}"),
        };
        self.error = Some(format!(
            "A split was found: check the quantity{prices}. Enter to go on"
        ));
        self.status = None;
        self.unread_split = true;
    }

    /// The prices of the ticket, to be checked after a split: " the limit of 80 and the stop of 90". They stay:
    /// without its stop the order would not wait, and they may have been typed for the new shares.
    pub(crate) fn old_prices(&self) -> String {
        let prices = [("limit", &self.limit), ("stop", &self.stop)].into_iter();
        let prices = prices.filter(|(_, price)| !price.trim().is_empty());
        let prices: Vec<_> = prices
            .map(|(name, price)| format!(" the {name} of {}", price.trim()))
            .collect();
        prices.join(" and")
    }

    fn focused_buf_mut(&mut self) -> &mut String {
        match self.focused_field {
            0 => &mut self.symbol,
            1 => &mut self.qty,
            2 => &mut self.limit,
            3 => &mut self.stop,
            _ => &mut self.note,
        }
    }

    fn validate_and_build(&mut self) -> Option<DeskCommand> {
        let symbol = self.symbol.trim().to_ascii_uppercase();
        if symbol.is_empty() {
            self.error = Some("Symbol is required".into());
            self.status = None;
            return None;
        }
        if InstrumentId::from_str(&symbol).is_err() {
            self.error = Some(format!("Invalid instrument id: {symbol}"));
            self.status = None;
            return None;
        }
        let qty = match Decimal::from_str(self.qty.trim()) {
            Ok(q) if q > Decimal::ZERO => q,
            _ => {
                self.error = Some("Qty must be a positive decimal".into());
                self.status = None;
                return None;
            }
        };
        let limit_raw = self.limit.trim();
        let limit = if limit_raw.is_empty() {
            None
        } else {
            match Decimal::from_str(limit_raw) {
                Ok(p) if p > Decimal::ZERO => Some(p),
                _ => {
                    self.error = Some("Limit price must be positive (or blank for MKT)".into());
                    self.status = None;
                    return None;
                }
            }
        };
        let stop_raw = self.stop.trim();
        let stop = match Decimal::from_str(stop_raw) {
            _ if stop_raw.is_empty() => None,
            Ok(p) if p > Decimal::ZERO => Some(p),
            _ => {
                self.error = Some("Stop price must be positive (or blank for none)".into());
                self.status = None;
                return None;
            }
        };
        self.error = None;
        self.status = Some("Submitting paper order...".into());
        Some(DeskCommand::SubmitOrder {
            symbol,
            side: self.side,
            qty,
            limit,
            stop,
            note: (!self.note.trim().is_empty()).then(|| self.note.clone()),
        })
    }
}

/// Side-effect command returned by [`DeskState::handle_key`] for the live runner to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeskCommand {
    /// Submit a paper order through `PaperBackplane`.
    SubmitOrder {
        /// Canonical instrument string.
        symbol: String,
        /// Buy or Sell side.
        side: Side,
        /// Strictly positive order quantity.
        qty: Decimal,
        /// Optional limit price (`None` = market order).
        limit: Option<Decimal>,
        /// The price to wait for, for a stop order.
        stop: Option<Decimal>,
        /// The user's note on the order.
        note: Option<String>,
    },
    /// Emergency kill switch toggled to armed (`true`) or disarmed (`false`).
    KillSwitchToggled(bool),
    /// Active selected instrument changed; runner should load bars and L2 book.
    SelectInstrument(InstrumentId),
    /// Force an immediate refresh of quotes, bars, and order book.
    RefreshNow,
    /// Ask whether this share exists. The answer goes to [`DeskState::looked_up`].
    LookUp(InstrumentId),
    /// Approve a pending bot proposal and submit it to the paper account.
    ApproveProposal(String),
    /// Reject (dismiss) a pending bot proposal.
    RejectProposal(String),
    /// Save a change to the shared `watchlists.json`.
    Watchlist(WatchlistAction),
}

/// Action awaiting confirmation in the TUI approval-queue prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProposalAction {
    Approve,
    Reject,
}

/// Confirmation modal state for approving or rejecting a proposal in the Queue tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposalPrompt {
    pub id: String,
    pub action: ProposalAction,
    pub summary: String,
}

/// Complete state snapshot rendered by `crate::ui::draw`.
#[derive(Debug, Clone)]
pub struct DeskState {
    /// The pane with the focus. On a large window the others stand beside it.
    pub tab: DeskTab,
    /// The pane with the focus has the whole screen.
    pub(crate) zoomed: bool,
    /// The pane below the chart that had the focus last.
    pub(crate) last_lower: DeskTab,
    /// How much of the window the list and the panes below the chart have, in percent, where the user chose it.
    pub(crate) list_percent: Option<u16>,
    pub(crate) lower_percent: Option<u16>,
    /// Columns and rows of the window, for the keys and for what has to be fetched.
    pub size: (u16, u16),
    /// Index into `groups` for the active watchlist group.
    pub active_group: usize,
    /// Configured watchlist groups.
    pub groups: Vec<WatchGroupState>,
    /// Selected row index within the active group's `sorted_rows()`.
    pub selected_row: usize,
    /// Active watchlist sort order.
    pub sort: SortOrder,
    /// Default display and order currency.
    pub currency: Currency,
    /// Whose charges the desk's orders pay.
    pub charges: stockwise_engine::PriceList,
    /// Periodic live refresh interval in milliseconds.
    pub refresh_ms: u64,
    /// The desk's own halt key, `!`. See [`Self::halted_by`] for whether trading is halted.
    pub kill_switch_armed: bool,
    /// What else halts trading: an armed switch in the settings file, or a file nobody can read.
    pub settings_halt: Option<&'static str>,
    /// The limits the risk gate holds orders to, to be shown.
    pub risk_limits: Option<RiskLimits>,
    /// Optional portfolio risk & concentration radar snapshot.
    pub risk_report: Option<stockwise_engine::risk_radar::RiskReport>,
    /// Short status/feedback message displayed in the header and execution panel.
    pub status_line: String,
    /// What kind of message the one named here is. Any other text in `status_line` is a warning.
    pub(crate) toned: Option<(Tone, String)>,
    /// Persistent startup/radar note shown alongside `status_line` without being overwritten by transient updates.
    pub persistent_note: Option<String>,
    /// Last successful refresh timestamp label (e.g. `"14:23:05Z"`).
    pub last_updated: Option<String>,
    /// What the user wrote about each symbol.
    pub(crate) notes: BTreeMap<InstrumentId, String>,
    /// What saved signals and screens say, for the lists made of them.
    pub(crate) answers: Answers,
    /// The name of the paper account, when there are several.
    pub account: Option<String>,
    /// Paper holdings whose newest price is in another unit than they were booked in, and why that
    /// price does not value them.
    pub(crate) changed_units: BTreeMap<InstrumentId, String>,
    /// Why there are no bars to draw.
    pub bars_note: String,
    /// The days of `bars` that were left out or got a wider range, below the chart.
    pub bars_odd: String,
    /// Why there is no order book to draw.
    pub book_note: String,
    /// Historical OHLCV bars loaded for the selected instrument.
    pub bars: Vec<Bar>,
    /// Latest Level-2 order book snapshot for the selected instrument, if supported.
    pub book: Option<OrderBookL2>,
    /// Persisted paper cash balances.
    pub paper_cash: Vec<Money>,
    /// Persisted open paper positions.
    pub paper_positions: Vec<Position>,
    /// Paper orders waiting for a price, whose symbols need live quotes too.
    pub waiting_orders: Vec<OpenOrder>,
    /// Upcoming ex-dividend dates formatted for display in the desk header/footer.
    pub upcoming_dividends: Vec<String>,
    /// The last split of each share that was booked when the holdings on screen were read.
    pub(crate) known_splits: BTreeMap<InstrumentId, (i64, SplitRatio)>,
    /// Holdings the user declared with `[[lots]]`, shown instead of the paper positions.
    pub declared_positions: Vec<Position>,
    /// The user asked for the paper account although holdings are declared.
    pub show_paper: bool,
    /// The group with the symbols that the user typed for this desk, or the examples of a new user. It is
    /// no saved watchlist.
    pub typed_group: Option<usize>,
    /// The group with the holdings that the user's broker reports.
    pub(crate) broker: Option<BrokerGroup>,
    /// Most recent persisted paper fills (newest first).
    pub recent_fills: Vec<Fill>,
    /// Every trade of the paper account, in the shares that trade now.
    pub(crate) paper_trades: Vec<ChartTrade>,
    /// The trades that the user imported, as they were made.
    pub own_trades: Vec<ChartTrade>,
    /// The splits of the shares in `own_trades` that were on the chart, or why they are not known.
    pub(crate) own_splits: BTreeMap<InstrumentId, Result<Vec<Split>, String>>,
    /// Names of the strategies that traded on the paper account.
    pub strategies: BTreeSet<String>,
    /// The chart marks `own_trades`, not those of the paper account.
    pub own_marks: bool,
    pub hide_marks: bool,
    /// Active modal order ticket, if opened.
    pub order_ticket: Option<OrderTicket>,
    /// What the size of a market order costs, by share, or why that is not known. The runner looks it up
    /// for the open ticket.
    pub order_sizes: BTreeMap<InstrumentId, Result<OrderSize, String>>,
    /// Exchange rates for the converted total.
    pub fx: FxRates,
    /// User-added holidays and special sessions from `stockwise.toml`.
    pub holidays: stockwise_bus::holidays::ExtraDays,
    /// Cached / locally overridden corporate-event calendar for earnings badges.
    pub earnings: Arc<EarningsCalendar>,
    /// Wall-clock time of this frame, from which ages are measured.
    pub now_ns: i64,
    /// The line to find a share, while it is open. Then every letter goes into it.
    pub search: Option<SearchLine>,
    /// What was searched for last, for the next match.
    pub(crate) last_search: String,
    /// The share that was asked for with Enter, until another key is pressed.
    pub(crate) looking_for: Option<InstrumentId>,
    /// The group with the shares that were looked up.
    pub(crate) found_group: Option<usize>,
    /// Staged order proposals from `stockwise run --propose`.
    pub proposals: Vec<stockwise_engine::Proposal>,
    /// Selected row index in the Queue tab.
    pub selected_proposal: usize,
    /// Active approve/reject confirmation prompt in the Queue tab.
    pub proposal_prompt: Option<ProposalPrompt>,
    /// The in-TUI watchlist manager bar, while it is open.
    pub watchlist_prompt: Option<WatchlistPrompt>,
    /// The commands, while they are open. Then every letter goes into them.
    pub(crate) palette: Option<Palette>,
    /// The line of the help on top, while that is open.
    pub(crate) help: Option<usize>,
    /// The list beside the active one, while two are shown.
    pub split: Option<OtherList>,
    /// Signal for the runner event loop to exit cleanly.
    pub should_quit: bool,
}

impl DeskState {
    /// Desk on the watchlist tab with nothing loaded yet.
    #[must_use]
    pub fn new(groups: Vec<WatchGroupState>, currency: Currency, refresh_ms: u64) -> Self {
        Self {
            tab: DeskTab::Watchlist,
            zoomed: false,
            last_lower: DeskTab::Signal,
            list_percent: None,
            lower_percent: None,
            size: (0, 0),
            active_group: 0,
            groups,
            selected_row: 0,
            sort: SortOrder::ChangePct,
            currency,
            charges: Default::default(),
            refresh_ms,
            kill_switch_armed: false,
            settings_halt: None,
            risk_limits: None,
            risk_report: None,
            status_line: String::new(),
            toned: None,
            persistent_note: None,
            last_updated: None,
            notes: BTreeMap::new(),
            answers: Answers::default(),
            account: None,
            changed_units: BTreeMap::new(),
            bars_note: String::new(),
            bars_odd: String::new(),
            book_note: String::new(),
            bars: Vec::new(),
            book: None,
            paper_cash: Vec::new(),
            paper_positions: Vec::new(),
            waiting_orders: Vec::new(),
            known_splits: BTreeMap::new(),
            declared_positions: Vec::new(),
            show_paper: false,
            typed_group: None,
            broker: None,
            recent_fills: Vec::new(),
            paper_trades: Vec::new(),
            own_trades: Vec::new(),
            own_splits: BTreeMap::new(),
            strategies: BTreeSet::new(),
            own_marks: false,
            hide_marks: false,
            order_ticket: None,
            order_sizes: BTreeMap::new(),
            fx: FxRates::default(),
            holidays: stockwise_bus::holidays::ExtraDays::default(),
            earnings: Arc::new(EarningsCalendar::default()),
            now_ns: 0,
            search: None,
            last_search: String::new(),
            looking_for: None,
            found_group: None,
            proposals: Vec::new(),
            selected_proposal: 0,
            proposal_prompt: None,
            watchlist_prompt: None,
            palette: None,
            help: None,
            split: None,
            should_quit: false,
            upcoming_dividends: Vec::new(),
        }
    }

    /// Show what the broker holds as the last group, called `name`.
    pub fn add_broker_group(&mut self, name: &str, held: Vec<(InstrumentId, Decimal)>) {
        let ids = held.iter().map(|(id, _)| id.clone()).collect();
        self.broker = Some(BrokerGroup {
            index: self.groups.len(),
            held: held.into_iter().collect(),
        });
        self.groups.push(WatchGroupState::new(name, ids));
        self.sync_positions();
    }

    /// Whether the active group is that of the broker.
    #[must_use]
    pub fn at_broker(&self) -> bool {
        self.broker
            .as_ref()
            .is_some_and(|b| b.index == self.active_group)
    }

    /// Whose quantities and values are on screen.
    #[must_use]
    pub fn holder(&self) -> &str {
        match self.active_group_state().filter(|_| self.at_broker()) {
            Some(group) => &group.name,
            None => self.account_of(self.active_group).label(),
        }
    }

    /// Return the currently active watchlist group, if any.
    #[must_use]
    pub fn active_group_state(&self) -> Option<&WatchGroupState> {
        self.groups.get(self.active_group)
    }

    /// Return rows of the active group sorted according to `self.sort`.
    #[must_use]
    pub fn sorted_rows(&self) -> Vec<&WatchRow> {
        self.rows_in_order(self.active_group, self.sort)
    }

    /// Rows of the group at `index` in the order `sort`.
    pub(crate) fn rows_in_order(&self, index: usize, sort: SortOrder) -> Vec<&WatchRow> {
        let mut rows = self.group_rows(index);
        match sort {
            SortOrder::ChangePct => rows.sort_by(|a, b| {
                cmp_opt_desc(a.change_pct, b.change_pct)
                    .then_with(|| a.instrument.cmp(&b.instrument))
            }),
            SortOrder::Value => {
                let sizes = comparable_values(&rows, &self.fx, self.currency, self.now_ns);
                rows.sort_by_cached_key(|row| {
                    let size = sizes.get(&row.instrument);
                    (
                        size.is_none(),
                        size.map(|(currency, value)| (*currency, Reverse(*value))),
                        row.instrument.clone(),
                    )
                });
            }
            SortOrder::Alpha => rows.sort_by(|a, b| {
                a.instrument
                    .symbol()
                    .cmp(b.instrument.symbol())
                    .then_with(|| a.instrument.venue().cmp(b.instrument.venue()))
            }),
            SortOrder::Custom => {}
        }
        rows
    }

    /// The account on screen: the declared holdings where there are any, unless the user
    /// asked for paper.
    #[must_use]
    pub fn account(&self) -> Account {
        if self.show_paper || self.declared_positions.iter().all(|p| p.lots.is_empty()) {
            Account::Paper
        } else {
            Account::Holdings
        }
    }

    fn active_rows(&self) -> Vec<&WatchRow> {
        self.group_rows(self.active_group)
    }

    /// Rows of the group at `index`.
    fn group_rows(&self, index: usize) -> Vec<&WatchRow> {
        let group = self.groups.get(index);
        group.map_or_else(Vec::new, |group| group.rows.iter().collect())
    }

    /// Switch between the declared holdings and the paper account.
    fn toggle_account(&mut self) -> Option<DeskCommand> {
        if self.account() == Account::Paper && !self.show_paper {
            self.status_line =
                "No holdings typed or imported: there is only the paper account".into();
            return None;
        }
        let selected = self.selected_instrument();
        let list = self.other_account_list();
        let mut switched_pane = false;
        if let Some(kind) = list {
            // These lists always show one account, so the other one is another list.
            let Some(index) = self.auto_list(kind) else {
                self.status_line = match kind {
                    AutoKind::Paper => "No open paper positions".into(),
                    _ => "No holdings typed or imported".into(),
                };
                return None;
            };
            self.show_paper = kind == AutoKind::Paper;
            if let Some(other) = self.split.as_ref().filter(|other| other.group == index) {
                let left = other.on_left;
                self.focus_list(left);
                switched_pane = true;
            } else {
                self.active_group = index;
            }
        } else {
            self.show_paper = !self.show_paper;
        }
        self.sync_positions();
        if !switched_pane {
            self.select(selected.as_ref());
        }
        self.say(Tone::Plain, format!("Showing: {}", self.account().label()));
        let now = self.selected_instrument();
        now.filter(|id| Some(id) != selected.as_ref())
            .map(DeskCommand::SelectInstrument)
    }

    /// Return the currently selected [`WatchRow`] inside the active sorted view.
    #[must_use]
    pub fn selected_watch_row(&self) -> Option<&WatchRow> {
        let rows = self.sorted_rows();
        rows.get(self.selected_row).copied()
    }

    /// Return the currently selected [`InstrumentId`], if any.
    #[must_use]
    pub fn selected_instrument(&self) -> Option<InstrumentId> {
        self.selected_watch_row().map(|row| row.instrument.clone())
    }

    /// Value and unrealized P&L of the active group, by currency.
    #[must_use]
    pub fn totals(&self) -> Totals {
        if self.at_broker() {
            // The broker does not say what a share cost, which leaves no value out.
            let mut rows: Vec<WatchRow> = self.active_rows().into_iter().cloned().collect();
            for row in &mut rows {
                row.unrealized_pnl = row.market_value.map(|_| Decimal::ZERO);
            }
            return Totals::of(&rows, &self.fx, self.currency, self.now_ns);
        }
        Totals::of(self.active_rows(), &self.fx, self.currency, self.now_ns)
    }

    /// Exchange-rate quotes that the totals of the active group and the order of both lists need.
    #[must_use]
    pub fn needed_rates(&self) -> Vec<InstrumentId> {
        let mut rows = self.active_rows();
        rows.extend(self.split.iter().flat_map(|o| self.group_rows(o.group)));
        FxRates::needed(rows.iter().filter_map(|r| r.currency), self.currency)
    }

    /// Advance to the next tab, and from the last to the first.
    pub fn next_tab(&mut self) {
        self.step_tab(1);
    }

    /// Move to the previous tab, and from the first to the last.
    pub fn prev_tab(&mut self) {
        self.step_tab(DeskTab::ALL.len() - 1);
    }

    fn step_tab(&mut self, by: usize) {
        let here = usize::from(self.open_tab().number()) - 1;
        self.set_tab(DeskTab::ALL[(here + by) % DeskTab::ALL.len()]);
    }

    /// The numbered tab on the screen: the desk, while several panes are shown.
    pub(crate) fn open_tab(&self) -> DeskTab {
        match self.arrangement(self.size) {
            Arrangement::Single => self.tab,
            _ => DeskTab::Watchlist,
        }
    }

    /// Open `tab` as its number does: the chart, the book and the paper account on the whole screen.
    pub fn set_tab(&mut self, tab: DeskTab) {
        self.focus(tab);
        self.zoomed = !matches!(tab, DeskTab::Watchlist | DeskTab::Queue);
    }

    /// Switch to the next watchlist group (wrapping around) and reset row selection.
    pub fn next_group(&mut self) {
        if self.groups.is_empty() {
            return;
        }
        self.active_group = (self.active_group + 1) % self.groups.len();
        self.selected_row = 0;
    }

    /// Switch to the previous watchlist group (wrapping around) and reset row selection.
    pub fn prev_group(&mut self) {
        if self.groups.is_empty() {
            return;
        }
        self.active_group = (self.active_group + self.groups.len() - 1) % self.groups.len();
        self.selected_row = 0;
    }

    /// Move row selection by signed `delta`, clamped to the active group's row count.
    pub fn move_selection(&mut self, delta: isize) {
        let len = self.sorted_rows().len();
        if len == 0 {
            self.selected_row = 0;
            return;
        }
        let max_idx = (len - 1) as isize;
        let next = (self.selected_row as isize)
            .saturating_add(delta)
            .clamp(0, max_idx);
        self.selected_row = next as usize;
    }

    /// Cycle sort order and clamp selection within bounds.
    pub fn cycle_sort(&mut self) {
        let selected = self.selected_instrument();
        self.sort = self.sort.next();
        self.select(selected.as_ref());
    }

    /// Apply a live L1 quote [`Tick`] to matching rows across all groups. Exchange
    /// rates arrive the same way.
    pub fn apply_quote(&mut self, tick: &Tick) {
        self.fx.record(tick, self.now_ns);
        let id = &tick.instrument;
        let held = [Account::Holdings, Account::Paper].map(|of| self.holding(of, id));
        let unusable = self.changed_units.contains_key(id);
        for index in 0..self.groups.len() {
            let account = self.account_of(index);
            let [holdings, paper] = &held;
            let (held, unusable) = match account {
                Account::Holdings => (holdings, false),
                Account::Paper => (paper, unusable),
            };
            for row in &mut self.groups[index].rows {
                if row.instrument == *id {
                    row.apply_tick(tick);
                    row.apply_position(held.as_ref());
                    if unusable {
                        row.leave_unvalued();
                    }
                }
            }
        }
    }

    /// Paper holdings as their newest price names them.
    pub(crate) fn priced_holdings(&self) -> BTreeSet<InstrumentId> {
        let held = self.rows().filter(|row| self.is_open(&row.instrument));
        held.map(|row| row.instrument.clone()).collect()
    }

    /// Set the paper holdings whose price is in another unit now, each with the reason to show.
    /// Returns whether they are others than before.
    pub(crate) fn set_changed_units(&mut self, changed: BTreeMap<InstrumentId, String>) -> bool {
        if changed == self.changed_units {
            return false;
        }
        let new = changed
            .iter()
            .find(|(id, why)| self.changed_units.get(*id) != Some(*why));
        if let Some((_, why)) = new {
            self.status_line.clone_from(why);
        }
        self.changed_units = changed;
        self.sync_positions();
        true
    }

    /// Set the price that a symbol's change is measured from, which came with `tick`.
    pub(crate) fn apply_prev_close(&mut self, tick: &Tick, close: Option<Price>, now_ns: i64) {
        let start = StartPrice::from_quote(tick, close, now_ns);
        for row in self.rows_mut().filter(|r| r.instrument == tick.instrument) {
            row.start = start;
            row.close = close.map(|c| (c, tick.ts_ns)).or(row.close);
            row.prev_close = close_for(row.price_ts_ns, row.close);
            row.recompute_change();
        }
    }

    /// Copy how each symbol is being fed into its rows. Rows that `feed` does not know keep
    /// their last price but are no longer quoted.
    pub fn sync_feed(&mut self, feed: impl Fn(&InstrumentId) -> Option<SymbolState>) {
        for row in self.rows_mut() {
            let state = feed(&row.instrument);
            let state = state.as_ref();
            row.status = state.map_or(SymbolStatus::Connecting, |s| s.status);
            row.stale = state.is_some_and(|s| s.stale);
            row.error = state.and_then(|s| s.error.as_ref()).map(|e| e.to_string());
            row.stream_error = state.and_then(|s| s.stream_error.clone());
        }
    }

    /// Symbols that need live quotes: the lists on screen, every open paper position and every
    /// waiting order.
    #[must_use]
    pub fn quoted_instruments(&self) -> Vec<InstrumentId> {
        let group = self.active_group_state().map_or(&[][..], |g| &g.symbols);
        let other = self.split.as_ref().and_then(|o| self.groups.get(o.group));
        let other = other.map_or(&[][..], |g| &g.symbols);
        let open = self.paper_positions.iter().map(|p| &p.instrument);
        let open = open.filter(|id| self.is_open(id));
        let waiting = self.waiting_orders.iter().map(|o| &o.instrument);
        let lists = group.iter().chain(other);
        lists.chain(open).chain(waiting).cloned().collect()
    }

    pub(crate) fn is_waiting(&self, instrument: &InstrumentId) -> bool {
        let mut orders = self.waiting_orders.iter();
        orders.any(|o| o.instrument == *instrument)
    }

    /// The price an order in `instrument` fills against, or why there is none.
    pub fn order_quote(&self, instrument: &InstrumentId) -> Result<Price, String> {
        if !self.quoted_instruments().contains(instrument) {
            return Err(format!(
                "No order placed: {} is not in this list, so it has no price. Add it to a group or open it with --watch.",
                instrument.symbol()
            ));
        }
        let row = self.rows().find(|row| row.instrument == *instrument);
        row.filter(|row| row.is_current())
            .and_then(|row| row.last)
            .ok_or_else(|| {
                let name = instrument.symbol();
                format!("No order placed: no current price for {name}. Try again shortly.")
            })
    }

    /// `instrument` with what the feed quotes it in, once a price has said so.
    pub(crate) fn identified(&self, instrument: InstrumentId) -> InstrumentId {
        let row = self.rows().find(|row| row.instrument == instrument);
        match row.and_then(|row| row.instrument.unit()) {
            Some(unit) => instrument.with_unit(unit),
            None => instrument,
        }
    }

    pub(crate) fn rows(&self) -> impl Iterator<Item = &WatchRow> {
        self.groups.iter().flat_map(|g| &g.rows)
    }

    pub(crate) fn rows_mut(&mut self) -> impl Iterator<Item = &mut WatchRow> {
        self.groups.iter_mut().flat_map(|g| &mut g.rows)
    }

    fn is_open(&self, instrument: &InstrumentId) -> bool {
        let mut positions = self.paper_positions.iter();
        positions.any(|p| p.instrument == *instrument && !p.lots.is_empty())
    }

    /// Put the cursor on `instrument` wherever sorting moved it.
    pub(crate) fn select(&mut self, instrument: Option<&InstrumentId>) {
        let rows = self.sorted_rows();
        let found = instrument.and_then(|id| rows.iter().position(|r| r.instrument == *id));
        match found {
            Some(index) => self.selected_row = index,
            None => self.move_selection(0),
        }
    }

    /// What `account` holds of `instrument`.
    pub(crate) fn holding(&self, account: Account, instrument: &InstrumentId) -> Option<Position> {
        let positions = match account {
            Account::Holdings => &self.declared_positions,
            Account::Paper => &self.paper_positions,
        };
        let mut all = positions
            .iter()
            .filter(|p| p.instrument == *instrument && !p.lots.is_empty());
        let mut held = all.next()?.clone();
        for more in all {
            // Costs are prices of the same listing, so they add up even where an old order was
            // booked under another currency's name.
            held.lots.extend(more.lots.iter().cloned());
        }
        Some(held)
    }

    /// Update every row's quantity, cost, value and fee-adjusted P&L from the holdings.
    pub fn sync_positions(&mut self) {
        // A new holding can sort its row to another place.
        let selected = self.selected_instrument();
        self.sync_auto_lists();
        for index in 0..self.groups.len() {
            let account = self.account_of(index);
            let mut rows = std::mem::take(&mut self.groups[index].rows);
            for row in &mut rows {
                row.apply_position(self.holding(account, &row.instrument).as_ref());
                if account == Account::Paper && self.changed_units.contains_key(&row.instrument) {
                    row.leave_unvalued();
                }
            }
            self.groups[index].rows = rows;
        }
        if let Some(broker) = &self.broker
            && let Some(group) = self.groups.get_mut(broker.index)
        {
            for row in &mut group.rows {
                row.apply_position(None);
                row.qty = broker
                    .held
                    .get(&row.instrument)
                    .copied()
                    .unwrap_or_default();
                row.held = !row.qty.is_zero();
                row.recompute_metrics();
            }
        }
        self.select(selected.as_ref());
    }

    /// Build a live mark-price map from all known watchlist rows for risk-gate valuation.
    #[must_use]
    pub fn marks_map(&self) -> BTreeMap<InstrumentId, Price> {
        let mut marks = BTreeMap::new();
        for row in self.rows() {
            if let Some(last) = row.last {
                marks.insert(row.instrument.clone(), last);
            }
        }
        marks
    }

    /// Build a mark-price map containing only usable current watchlist quotes.
    #[must_use]
    pub fn current_marks_map(&self) -> BTreeMap<InstrumentId, Price> {
        let mut marks = BTreeMap::new();
        for row in self.rows() {
            if row.is_current()
                && let Some(last) = row.last
            {
                marks.insert(row.instrument.clone(), last);
            }
        }
        marks
    }

    /// When the prices in [`Self::marks_map`] were made, and what their day began at.
    pub fn quote_dates(&self) -> BTreeMap<InstrumentId, QuoteDate> {
        let date = |row: &WatchRow| QuoteDate {
            ts_ns: (row.session == SessionState::Regular).then_some(row.price_ts_ns),
            start: row.start,
        };
        self.rows()
            .map(|row| (row.instrument.clone(), date(row)))
            .collect()
    }

    /// Instruments whose price in [`Self::marks_map`] is left over from an earlier update.
    pub fn stale_marks(&self) -> BTreeSet<InstrumentId> {
        self.rows()
            .filter(|row| !row.is_current())
            .map(|row| row.instrument.clone())
            .collect()
    }

    /// Upcoming earnings badge (such as `"E: 3d"`) for `instrument`, if within the display horizon.
    #[must_use]
    pub fn earnings_badge(&self, instrument: &InstrumentId) -> Option<String> {
        let date = stockwise_bus::holidays::exchange_date(instrument, self.now_ns);
        self.earnings.badge(instrument, date, DEFAULT_BADGE_DAYS)
    }

    /// Who halts trading: the key `!`, the settings file or both. `None` while it is allowed.
    #[must_use]
    pub fn halted_by(&self) -> Option<String> {
        match (self.kill_switch_armed, self.settings_halt) {
            (true, None) => Some("you (!)".into()),
            (true, Some(settings)) => Some(format!("you (!) and {settings}")),
            (false, settings) => settings.map(Into::into),
        }
    }

    /// Toggle the emergency kill switch and return its new armed state.
    pub fn toggle_kill_switch(&mut self) -> bool {
        self.kill_switch_armed = !self.kill_switch_armed;
        let (tone, said) = match self.halted_by() {
            Some(by) => (
                Tone::Bad,
                format!("Trading: halted by {by}. Orders that add risk are blocked"),
            ),
            None => (Tone::Good, "Trading: allowed (paper)".into()),
        };
        self.say(tone, said);
        self.kill_switch_armed
    }

    /// Open the guarded order ticket modal pre-filled from the selected instrument.
    pub fn open_order_ticket(&mut self) {
        let ticket = match self.selected_watch_row() {
            Some(row) => OrderTicket::for_instrument(&row.instrument, row.last),
            None => match self.selected_instrument() {
                Some(inst) => OrderTicket::for_instrument(&inst, None),
                None => OrderTicket {
                    symbol: String::new(),
                    side: Side::Buy,
                    qty: String::new(),
                    limit: String::new(),
                    stop: String::new(),
                    note: String::new(),
                    limit_is_last: false,
                    focused_field: 0,
                    error: None,
                    status: None,
                    unread_split: false,
                },
            },
        };
        self.order_ticket = Some(ticket);
    }

    /// The share of the open ticket, when its order would be a market order.
    pub(crate) fn sized_by_ticket(&self) -> Option<InstrumentId> {
        let ticket = self.order_ticket.as_ref()?;
        // While the symbol is typed it names other shares.
        if ticket.focused_field == 0 || !ticket.limit.trim().is_empty() {
            return None;
        }
        let id = InstrumentId::from_str(&ticket.symbol.trim().to_ascii_uppercase()).ok()?;
        Some(self.identified(id))
    }

    /// What the open ticket says about the size of its order.
    pub(crate) fn size_line(&self) -> Option<String> {
        let id = self.sized_by_ticket()?;
        let qty = Decimal::from_str(self.order_ticket.as_ref()?.qty.trim()).ok()?;
        let size = match self.order_sizes.get(&id) {
            None => return Some("Reading how much is traded...".into()),
            Some(Err(_)) => return Some("Size not checked, volume not known".into()),
            Some(Ok(size)) => size,
        };
        let price = self.order_quote(&id).ok()?;
        let share = size.impact_bps(Qty::new(qty)) / Decimal::ONE_HUNDRED;
        let cost = price.as_decimal().checked_mul(qty)?.checked_mul(share)? / Decimal::ONE_HUNDRED;
        Some(format!(
            "Size costs {}, {}%",
            cost.round_dp(2),
            share.round_dp(3).normalize()
        ))
    }

    /// Open a confirmation prompt for approving or rejecting the selected proposal.
    pub fn open_proposal_prompt(&mut self, action: ProposalAction) {
        let Some(p) = self.proposals.get(self.selected_proposal) else {
            self.status_line = "No proposal selected".into();
            return;
        };
        if p.status != stockwise_engine::ProposalStatus::Pending {
            self.status_line = format!("{} is already {}", p.id, p.status);
            return;
        }
        if action == ProposalAction::Approve && !p.risk_verdict.is_allowed() {
            self.say(
                Tone::Bad,
                format!(
                    "{} cannot be approved: risk gate {}",
                    p.id,
                    p.risk_verdict.summary()
                ),
            );
            return;
        }
        let verb = match action {
            ProposalAction::Approve => "Approve (paper)",
            ProposalAction::Reject => "Reject",
        };
        self.proposal_prompt = Some(ProposalPrompt {
            id: p.id.clone(),
            action,
            summary: format!(
                "{verb} {}: {} {} {} @ {} {} (est. fees {} {})?",
                p.id,
                p.side_str(),
                p.qty,
                p.instrument,
                p.reference_price,
                p.currency.code(),
                p.fees,
                p.currency.code(),
            ),
        });
    }

    /// Close the order ticket modal without submitting.
    pub fn close_order_ticket(&mut self) {
        self.order_ticket = None;
    }

    /// Process a terminal [`KeyEvent`] and emit an optional side-effect [`DeskCommand`].
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<DeskCommand> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c')) {
            self.should_quit = true;
            return None;
        }

        if self.order_ticket.is_some() {
            return self.handle_ticket_key(key);
        }
        if let Some(prompt) = self.proposal_prompt.clone() {
            return match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                    self.proposal_prompt = None;
                    Some(match prompt.action {
                        ProposalAction::Approve => DeskCommand::ApproveProposal(prompt.id),
                        ProposalAction::Reject => DeskCommand::RejectProposal(prompt.id),
                    })
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.proposal_prompt = None;
                    self.say(Tone::Plain, "Cancelled".into());
                    None
                }
                _ => None,
            };
        }
        // Whoever goes on is not moved to the share when the answer comes.
        self.looking_for = None;
        if self.help.is_some() {
            self.handle_help_key(key);
            return None;
        }
        if self.palette.is_some() {
            return self.handle_palette_key(key);
        }
        if self.search.is_some() {
            return self.handle_search_key(key);
        }
        if self.watchlist_prompt.is_some() {
            return self.handle_watchlist_key(key);
        }
        // What was said about the last key does not belong to this one.
        self.status_line.clear();

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            // With Ctrl no letter is the key of the desk that it is alone.
            if key.code == KeyCode::Char('k') {
                self.palette = Some(Palette::default());
            }
            return None;
        }

        match key.code {
            KeyCode::Char(':') => {
                self.palette = Some(Palette::default());
                None
            }
            KeyCode::Char('?') => {
                self.help = Some(0);
                None
            }
            KeyCode::Char(key @ ('g' | 'G')) => {
                let all = isize::MAX;
                let by = if key == 'g' { -all } else { all };
                if self.tab == DeskTab::Queue {
                    let last = self.proposals.len().saturating_sub(1);
                    self.selected_proposal = if key == 'g' { 0 } else { last };
                    return None;
                }
                let prev = self.selected_row;
                self.move_selection(by);
                let moved = self.selected_row != prev;
                self.selected_instrument()
                    .filter(|_| moved)
                    .map(DeskCommand::SelectInstrument)
            }
            KeyCode::Char('q') | KeyCode::Char('Q') => {
                self.should_quit = true;
                None
            }
            KeyCode::Char('1') => {
                self.set_tab(DeskTab::Watchlist);
                None
            }
            KeyCode::Char('2') => {
                self.set_tab(DeskTab::Chart);
                self.selected_instrument()
                    .map(DeskCommand::SelectInstrument)
            }
            KeyCode::Char('3') => {
                self.set_tab(DeskTab::OrderBook);
                self.selected_instrument()
                    .map(DeskCommand::SelectInstrument)
            }
            KeyCode::Char('4') => {
                self.set_tab(DeskTab::Execution);
                None
            }
            KeyCode::Char('5') => {
                self.set_tab(DeskTab::Queue);
                None
            }
            KeyCode::Char('j') | KeyCode::Down if self.tab == DeskTab::Queue => {
                if !self.proposals.is_empty() {
                    self.selected_proposal =
                        (self.selected_proposal + 1).min(self.proposals.len() - 1);
                }
                None
            }
            KeyCode::Char('k') | KeyCode::Up if self.tab == DeskTab::Queue => {
                self.selected_proposal = self.selected_proposal.saturating_sub(1);
                None
            }
            KeyCode::Char('a') | KeyCode::Char('A') if self.tab == DeskTab::Queue => {
                self.open_proposal_prompt(ProposalAction::Approve);
                None
            }
            KeyCode::Char('x') | KeyCode::Char('X') if self.tab == DeskTab::Queue => {
                self.open_proposal_prompt(ProposalAction::Reject);
                None
            }
            KeyCode::Left => {
                self.prev_tab();
                None
            }
            KeyCode::Right => {
                self.next_tab();
                None
            }
            KeyCode::Tab => self.step_pane(false),
            KeyCode::BackTab => self.step_pane(true),
            KeyCode::Char(key @ ('H' | 'J' | 'K' | 'L')) => self.go_to_pane(key),
            KeyCode::Char('z') => {
                self.toggle_zoom();
                None
            }
            KeyCode::Char(key @ ('<' | '>' | '-' | '+')) if self.tab != DeskTab::Queue => {
                self.resize(key);
                None
            }
            KeyCode::Char('=') if self.tab != DeskTab::Queue => {
                self.reset_sizes();
                None
            }
            KeyCode::Esc => {
                self.zoomed = false;
                None
            }
            KeyCode::Char('[' | ']') if self.tab == DeskTab::Queue => None,
            KeyCode::Char(']') => {
                self.next_group();
                self.selected_instrument()
                    .map(DeskCommand::SelectInstrument)
            }
            KeyCode::Char('[') => {
                self.prev_group();
                self.selected_instrument()
                    .map(DeskCommand::SelectInstrument)
            }
            KeyCode::Char('j') | KeyCode::Down => {
                let prev = self.selected_row;
                self.move_selection(1);
                if self.selected_row != prev {
                    self.selected_instrument()
                        .map(DeskCommand::SelectInstrument)
                } else {
                    None
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                let prev = self.selected_row;
                self.move_selection(-1);
                if self.selected_row != prev {
                    self.selected_instrument()
                        .map(DeskCommand::SelectInstrument)
                } else {
                    None
                }
            }
            KeyCode::Char('s') | KeyCode::Char('S') => {
                self.cycle_sort();
                self.say(Tone::Plain, format!("Sorted by {}", self.sort.label()));
                None
            }
            KeyCode::Char('a') | KeyCode::Char('A') if self.tab == DeskTab::Chart => {
                self.switch_marks();
                None
            }
            KeyCode::Char('a') | KeyCode::Char('A') => self.toggle_account(),
            KeyCode::Char('m') | KeyCode::Char('M') if self.shows(DeskTab::Chart) => {
                self.toggle_marks();
                None
            }
            KeyCode::Char('o' | 'O' | 'b') => {
                self.open_order_ticket();
                None
            }
            KeyCode::Char('/') => {
                self.open_search();
                None
            }
            KeyCode::Char('w') => {
                self.open_watchlist_manager();
                None
            }
            KeyCode::Char('d') if self.tab == DeskTab::Watchlist => {
                self.ask_to_remove();
                None
            }
            KeyCode::Char('n') if self.tab != DeskTab::Queue => {
                self.open_note();
                None
            }
            KeyCode::Char('W') => {
                self.toggle_split();
                None
            }
            KeyCode::Char('!') => {
                let armed = self.toggle_kill_switch();
                Some(DeskCommand::KillSwitchToggled(armed))
            }
            KeyCode::Char('r') | KeyCode::Char('R') => {
                self.say(Tone::Plain, "Asked for fresh prices".into());
                Some(DeskCommand::RefreshNow)
            }
            KeyCode::Enter if self.tab == DeskTab::Watchlist => {
                self.set_tab(DeskTab::Chart);
                self.selected_instrument()
                    .map(DeskCommand::SelectInstrument)
            }
            _ => None,
        }
    }

    fn handle_ticket_key(&mut self, key: KeyEvent) -> Option<DeskCommand> {
        let ticket = self.order_ticket.as_mut()?;
        let ctrl_or_alt = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if ticket.unread_split && key.code != KeyCode::Esc {
            ticket.unread_split = key.code != KeyCode::Enter;
            return None;
        }

        match key.code {
            KeyCode::Esc => {
                self.order_ticket = None;
                None
            }
            KeyCode::Tab | KeyCode::Down => {
                ticket.focused_field = (ticket.focused_field + 1) % OrderTicket::FIELD_COUNT;
                None
            }
            KeyCode::BackTab | KeyCode::Up => {
                ticket.focused_field = (ticket.focused_field + OrderTicket::FIELD_COUNT - 1)
                    % OrderTicket::FIELD_COUNT;
                None
            }
            KeyCode::Enter => ticket.validate_and_build(),
            KeyCode::Backspace => {
                ticket.focused_buf_mut().pop();
                ticket.limit_is_last &= ticket.focused_field != 2;
                ticket.error = None;
                None
            }
            KeyCode::Char(c @ ('b' | 'B')) if !ticket.takes_letters() || ctrl_or_alt => {
                let _ = c;
                ticket.side = Side::Buy;
                ticket.error = None;
                None
            }
            KeyCode::Char(c @ ('s' | 'S')) if !ticket.takes_letters() || ctrl_or_alt => {
                let _ = c;
                ticket.side = Side::Sell;
                ticket.error = None;
                None
            }
            KeyCode::Char(c) if !ctrl_or_alt => {
                match ticket.focused_field {
                    0 if c.is_ascii_graphic() => {
                        ticket.symbol.push(c.to_ascii_uppercase());
                        ticket.error = None;
                    }
                    1 => {
                        if c.is_ascii_digit() || (c == '.' && !ticket.qty.contains('.')) {
                            ticket.qty.push(c);
                            ticket.error = None;
                        }
                    }
                    2 if c.is_ascii_digit() || (c == '.' && !ticket.limit.contains('.')) => {
                        ticket.limit.push(c);
                        ticket.limit_is_last = false;
                        ticket.error = None;
                    }
                    3 if c.is_ascii_digit() || (c == '.' && !ticket.stop.contains('.')) => {
                        // The last price is on the wrong side of any stop, and nobody typed it.
                        if std::mem::take(&mut ticket.limit_is_last) {
                            ticket.limit.clear();
                        }
                        ticket.stop.push(c);
                        ticket.error = None;
                    }
                    4 if !c.is_control() && ticket.note.chars().count() < LONGEST_NOTE => {
                        ticket.note.push(c);
                        ticket.error = None;
                    }
                    _ => {}
                }
                None
            }
            _ => None,
        }
    }
}

fn cmp_opt_desc(a: Option<Decimal>, b: Option<Decimal>) -> Ordering {
    match (a, b) {
        (Some(x), Some(y)) => y.cmp(&x),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stockwise_types::Lot;

    fn position(symbol: &str, qty: Decimal, cost: Decimal) -> Position {
        let mut position = Position::new(symbol.parse().unwrap(), Currency::USD, Decimal::ONE);
        position.lots.push(Lot {
            qty: Qty::new(qty),
            unit_cost: Price::try_new(cost).unwrap(),
            fee: Decimal::ZERO,
            opened_ts_ns: 0,
        });
        position
    }

    fn press(state: &mut DeskState, c: char) {
        state.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }

    fn figures(state: &DeskState) -> Vec<(&str, Decimal, Decimal, Decimal)> {
        let held = state.sorted_rows().into_iter().filter(|r| r.held);
        held.map(|r| {
            (
                r.instrument.symbol(),
                r.qty,
                r.market_value.unwrap_or_default(),
                r.unrealized_pnl.unwrap_or_default(),
            )
        })
        .collect()
    }

    /// 15 AAPL declared at 150 and 20 on paper at 180, now 200; 5 MSFT on paper only.
    #[test]
    fn what_the_broker_holds_is_in_a_group_of_its_own() {
        let ids = |raw: &[&str]| raw.iter().map(|s| s.parse().unwrap()).collect::<Vec<_>>();
        let groups = vec![WatchGroupState::new("core", ids(&["SBIN.NS"]))];
        let mut state = DeskState::new(groups, Currency::INR, 1000);
        // The paper account has a share that only the broker's group lists.
        let mut paper = Position::new("INFY.NS".parse().unwrap(), Currency::INR, Decimal::ONE);
        paper.lots.push(stockwise_types::Lot {
            qty: stockwise_types::Qty::new(dec!(1)),
            unit_cost: Price::try_new(dec!(1000)).unwrap(),
            fee: Decimal::ZERO,
            opened_ts_ns: 0,
        });
        state.paper_positions.push(paper);
        let held = vec![
            ("SBIN.NS".parse().unwrap(), dec!(7)),
            ("INFY.NS".parse().unwrap(), dec!(3)),
        ];
        state.add_broker_group("OpenAlgo", held);
        for row in state.rows_mut() {
            row.last = Some(Price::try_new(dec!(100)).unwrap());
        }
        state.sync_positions();

        // The user's own group shows nothing of it, and neither does its total.
        assert_eq!(
            (state.holder(), state.totals().by_currency.len()),
            ("Paper", 0)
        );
        assert!(state.sorted_rows().iter().all(|row| !row.held));
        assert!(state.declared_positions.is_empty());
        assert_eq!(state.paper_positions[0].net_qty(), dec!(1));
        let listed = state.groups[2].rows[0].instrument.symbol();
        assert_eq!(listed, "INFY.NS", "the paper share is still listed");

        state.active_group = 1;
        assert_eq!(state.holder(), "OpenAlgo");
        let mut shown: Vec<_> = state
            .sorted_rows()
            .iter()
            .map(|r| (r.qty, r.market_value))
            .collect();
        shown.sort();
        assert_eq!(
            shown,
            [(dec!(3), Some(dec!(300))), (dec!(7), Some(dec!(700)))]
        );
        let totals = state.totals();
        assert_eq!(
            (totals.by_currency[0].value, totals.left_out),
            (dec!(1000), 0)
        );
        let screen = crate::render_text(&state, 100, 24);
        assert!(
            screen.contains("OpenAlgo") && !screen.contains("P&L "),
            "{screen}"
        );
    }

    #[test]
    fn holdings_and_paper_are_never_added_together() {
        let group =
            |name: &str, symbol: &str| WatchGroupState::new(name, vec![symbol.parse().unwrap()]);
        let groups = vec![group("us", "NVDA")];
        let mut state = DeskState::new(groups, Currency::USD, 1_000);
        state.declared_positions = vec![position("AAPL", dec!(15), dec!(150))];
        state.paper_positions = vec![
            position("AAPL", dec!(20), dec!(180)),
            position("MSFT", dec!(5), dec!(90)),
        ];
        state.sync_positions();
        state.active_group = 1;
        for (symbol, last) in [("AAPL", dec!(200)), ("MSFT", dec!(100))] {
            let id: InstrumentId = symbol.parse().unwrap();
            for row in state.rows_mut().filter(|r| r.instrument == id) {
                row.last = Some(Price::try_new(last).unwrap());
            }
        }
        state.sync_positions();

        assert_eq!(state.account(), Account::Holdings);
        assert_eq!(figures(&state), [("AAPL", dec!(15), dec!(3000), dec!(750))]);
        assert_eq!(state.totals().by_currency[0].value, dec!(3000));
        let screen = crate::render_text(&state, 80, 24);
        assert!(
            screen.contains("Holdings") && !screen.contains("35"),
            "{screen}"
        );

        press(&mut state, 'a');
        assert_eq!(state.account(), Account::Paper);
        state.sort = SortOrder::Value;
        assert_eq!(
            figures(&state),
            [
                ("AAPL", dec!(20), dec!(4000), dec!(400)),
                ("MSFT", dec!(5), dec!(500), dec!(50)),
            ]
        );
        assert_eq!(state.totals().by_currency[0].value, dec!(4500));
        let screen = crate::render_text(&state, 80, 24);
        assert!(
            screen.contains("Paper │") && !screen.contains("35"),
            "{screen}"
        );

        press(&mut state, 'a');
        assert_eq!(figures(&state), [("AAPL", dec!(15), dec!(3000), dec!(750))]);

        state.declared_positions.clear();
        state.sync_positions();
        press(&mut state, 'a');
        assert_eq!(state.account(), Account::Paper);
        assert!(state.status_line.contains("only the paper account"));
    }

    #[test]
    fn a_ticket_with_a_stop_forgets_the_limit_that_nobody_typed() {
        let last = Price::try_new(Decimal::from(1100)).unwrap();
        let typed = |text: &str, state: &mut DeskState| {
            for c in text.chars() {
                state.handle_key(KeyEvent::from(KeyCode::Char(c)));
            }
        };
        let mut state = DeskState::new(Vec::new(), Currency::USD, 5_000);
        state.order_ticket = Some(OrderTicket::for_instrument(
            &"AAPL".parse().unwrap(),
            Some(last),
        ));
        typed("s10", &mut state);
        for _ in 0..2 {
            state.handle_key(KeyEvent::from(KeyCode::Tab));
        }
        typed("1050", &mut state);
        let sent = state.handle_key(KeyEvent::from(KeyCode::Enter));
        let Some(DeskCommand::SubmitOrder {
            side, limit, stop, ..
        }) = sent
        else {
            panic!("{sent:?}")
        };
        assert_eq!(
            (side, limit, stop),
            (Side::Sell, None, Some(Decimal::from(1050)))
        );

        // A limit of the user's own stays.
        state.order_ticket = Some(OrderTicket::for_instrument(&"AAPL".parse().unwrap(), None));
        typed("s10", &mut state);
        state.handle_key(KeyEvent::from(KeyCode::Tab));
        typed("1040", &mut state);
        state.handle_key(KeyEvent::from(KeyCode::Tab));
        typed("1050", &mut state);
        let sent = state.handle_key(KeyEvent::from(KeyCode::Enter));
        let Some(DeskCommand::SubmitOrder { limit, stop, .. }) = sent else {
            panic!("{sent:?}")
        };
        assert_eq!(
            (limit, stop),
            (Some(Decimal::from(1040)), Some(Decimal::from(1050)))
        );
    }

    #[test]
    fn a_note_takes_every_letter_and_does_not_choose_the_side() {
        let mut state = DeskState::new(Vec::new(), Currency::USD, 5_000);
        state.order_ticket = Some(OrderTicket::for_instrument(&"AAPL".parse().unwrap(), None));
        let typed = |text: &str, state: &mut DeskState| {
            for c in text.chars() {
                state.handle_key(KeyEvent::from(KeyCode::Char(c)));
            }
        };
        typed("10", &mut state);
        for _ in 0..3 {
            state.handle_key(KeyEvent::from(KeyCode::Tab));
        }
        let note = "Breakout, stop at 1050 ₹";
        typed(note, &mut state);
        let sent = state.handle_key(KeyEvent::from(KeyCode::Enter));
        let Some(DeskCommand::SubmitOrder {
            side, note: got, ..
        }) = sent
        else {
            panic!("{sent:?}")
        };
        assert_eq!((side, got.as_deref()), (Side::Buy, Some(note)));

        typed(&"x".repeat(600), &mut state);
        let ticket = state.order_ticket.as_ref().unwrap();
        assert_eq!(ticket.note.chars().count(), LONGEST_NOTE);
    }
}
