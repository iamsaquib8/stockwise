//! Declarative TOML strategy parser and strategy resolver.

mod explain;

pub use explain::Explained;

use crate::calendar::BarSize;
use crate::earnings::{EarningsCalendar, EarningsGuardrail};
use crate::error::EngineError;
use crate::exits::{AtrStop, TrailingStopStrategy};
use crate::extension::EXTENSION_AVERAGE;
use crate::figures::Figures;
use crate::file_format::{FormatVersion, STRATEGY_FILE_FORMAT, newer_format};
use crate::grid::GridSpec;
use crate::loss_limit::{LossLimit, LossLimited, parse_max_drawdown};
use crate::periods::has_coins_and_shares;
use crate::rebalance::{self, Every, RebalanceStrategy, Weights};
use crate::replay::ReplayConfig;
use crate::room::RoomStrategy;
use crate::rules::{self, RuleCondition, RuleText, RulesStrategy, Screen};
use crate::session::warm_up;
use crate::short::{Direction, ShortTerms, why_no_short};
use crate::sizing::{DEFAULT_ORDER_QTY, SizeRule, SizedStrategy, parse_pct};
use crate::strategies::{BreakoutStrategy, RsiReversionStrategy, SmaCrossStrategy};
use crate::strategy::Strategy;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;
use stockwise_types::{Bar, InstrumentId, MarketEvent, Money, Qty, RiskLimits};

/// A target has to be below this. It only keeps the sums within what a number can hold.
const HIGHEST_TARGET_PCT: Decimal = dec!(100_000);

/// Supported built-in declarative strategy kinds for TOML files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StrategyKind {
    /// Fast/slow Simple Moving Average crossover.
    SmaCross,
    /// Wilder RSI mean-reversion.
    RsiReversion,
    /// Donchian-style channel breakout.
    Breakout,
    /// Conditions written in the file.
    Rules,
    /// A basket held at target weights.
    Rebalance,
}

/// Strictly validated TOML declarative strategy specification (`deny_unknown_fields`).
///
/// **Adding a field?** `run --once` knows a basket again by the `Debug` text of this struct. A new field changes that
/// text, and then every basket that runs already starts anew after an update and trades at once. So also add the name to
/// `SINCE_0_9_0` in `src/cli/run_once.rs`, which leaves it out while it is `None`. Do not rename, remove or move a field.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TomlStrategySpec {
    /// Format of the file. Left out, it is read as the first one.
    #[serde(default)]
    pub format_version: FormatVersion<STRATEGY_FILE_FORMAT>,
    /// Strategy name used in reports and order ID prefixes.
    pub name: String,
    /// Strategy family.
    pub kind: StrategyKind,
    /// Fixed order quantity as an exact decimal string (e.g. `"1.5"`). A file sets exactly one of
    /// this, `size` and `risk_per_trade`.
    pub order_qty: Option<String>,
    /// Buy this share of account equity, such as `"25%"`.
    pub size: Option<String>,
    /// Buy so much that a fall to the first stop loses this share of account equity, such as
    /// `"1%"`. Needs `trailing_stop_pct`, `stop_loss_pct` or `atr_stop_mult`.
    pub risk_per_trade: Option<String>,
    /// `"long"`, the default, or `"short"`: sell shares that are borrowed first and buy them back later. Short
    /// strategies need `borrow_rate` and work in backtests only, see [`Self::for_backtest`].
    pub side: Option<String>,
    /// What borrowed shares cost in a year, such as `"3%"` (for `side = "short"`).
    pub borrow_rate: Option<String>,
    /// Conditions that must all hold to buy (for `rules`).
    pub entry: Option<Vec<RuleCondition>>,
    /// Conditions that must all hold to sell (for `rules`).
    pub exit: Option<Vec<RuleCondition>>,
    /// More conditions that must all hold to buy (for `rules`).
    pub filter: Option<Vec<RuleCondition>>,
    /// Fast SMA period (for `sma_cross`).
    pub fast: Option<usize>,
    /// Slow SMA period (for `sma_cross`).
    pub slow: Option<usize>,
    /// RSI period (for `rsi_reversion`).
    pub period: Option<usize>,
    /// RSI oversold buy threshold (for `rsi_reversion`).
    pub oversold: Option<f64>,
    /// RSI overbought sell threshold (for `rsi_reversion`).
    pub overbought: Option<f64>,
    /// Breakout prior lookback bars (for `breakout`).
    pub lookback: Option<usize>,
    /// Open no position while the close is more than this many `atr(14)` beyond `sma(50)` (for `breakout`).
    pub max_extension_atr: Option<f64>,
    /// Exit when a close is this many percent below the highest close since entry (above the lowest one
    /// when it sells short), as an
    /// exact decimal string (`"5"` means 5%).
    pub trailing_stop_pct: Option<String>,
    /// Exit when a close is this many ATRs below the highest close since entry, or above the lowest one.
    pub atr_stop_mult: Option<f64>,
    /// ATR period for `atr_stop_mult` (default 14).
    pub atr_period: Option<usize>,
    /// Exit when a close is this many percent or more on the losing side of the average price paid, as an
    /// exact decimal string (`"8"` means 8%).
    pub stop_loss_pct: Option<String>,
    /// Exit when a close is this many percent or more on the winning side of the average price paid.
    pub take_profit_pct: Option<String>,
    /// Exit after a position was held for this many bars. The bar it was opened on counts.
    pub exit_after_bars: Option<usize>,
    /// Buy no more once the strategy's money is this many percent below its highest value at a close, as an exact
    /// decimal string (`"15"` means 15%). It still sells.
    pub max_drawdown_pct: Option<String>,
    /// Open no new position for the signals of this many bars after an exit. The bar of the exit counts.
    pub wait_after_exit: Option<usize>,
    /// Hold at most this many symbols at once. When more of them give a signal on one bar, `rank_by` decides,
    /// or their order in the list.
    pub max_positions: Option<usize>,
    /// Rebalance in every new period (for `rebalance`).
    pub every: Option<Every>,
    /// Rebalance when a holding is more than this many points off its target, such as `"5%"`
    /// (for `rebalance`).
    pub drift: Option<String>,
    /// Target weights (for `rebalance`): `"equal"`, the default, or one percentage per symbol.
    pub weights: Option<Weights>,
    /// Conditions a symbol must meet at a rebalance to be held (for `rebalance`).
    pub hold_if: Option<Vec<RuleCondition>>,
    /// Hold only this many symbols, the ones with the highest `rank_by` (for `rebalance`).
    pub top: Option<usize>,
    /// Sell a symbol only once it falls below this place, and not as soon as it leaves the `top` (for `rebalance`).
    pub keep: Option<usize>,
    /// Hold a symbol only if its average turnover of 20 bars is at least this, by currency, such as
    /// `{ INR = "50000000" }` (for `rebalance`).
    pub min_turnover: Option<BTreeMap<String, String>>,
    /// Value to rank symbols by, such as `"return(126)"` (for `rebalance` and `max_positions`).
    pub rank_by: Option<String>,
    /// What `rank_by = "score"` is made of (for `rebalance`): values such as `"return(126)"`, each with how much it
    /// counts, such as `"60%"`. Together they are 100%.
    pub score: Option<BTreeMap<String, String>>,
    /// Treat the basket as a screen in `run --once` (for `rebalance`): decide without a symbol that has no price yet and
    /// is not held, sell what left the list, and save each choice with its reasons. It changes no backtest.
    pub screen: Option<bool>,
    /// Leave out orders below this share of the account (for `rebalance`, default `"0.5%"`).
    pub min_trade: Option<String>,
    /// Suppress new entries within this many trading days of a known upcoming earnings date.
    pub avoid_earnings_days: Option<usize>,
    /// Exit an open position when within this many trading days of a known upcoming earnings date.
    pub exit_before_earnings_days: Option<usize>,
    /// Optional `[grid]` parameter sweep definition for `backtest --grid`.
    #[serde(default)]
    pub grid: Option<GridSpec>,
    /// The symbols of the run, set by [`Self::with_symbols`].
    #[serde(skip)]
    pub symbols: Vec<InstrumentId>,
    /// Those of `symbols` that are no longer in the user's list and are still held, set by [`Self::with_leaving`].
    #[serde(skip)]
    pub leaving: Vec<InstrumentId>,
    /// Bars of the other symbols that the rules look at, set by [`Self::with_references`].
    #[serde(skip)]
    pub references: Option<Arc<[Bar]>>,
    /// What is known of the companies, set by [`Self::with_figures`].
    #[serde(skip)]
    pub figures: Option<Arc<Figures>>,
    /// Upcoming or historical corporate events, set by [`Self::with_earnings`].
    #[serde(skip)]
    pub earnings: Option<Arc<EarningsCalendar>>,
    /// The size of the bars it is run on, set by [`Self::on_bars`]. A day until then.
    #[serde(skip)]
    pub bars: Option<BarSize>,
    /// Set by [`Self::for_backtest`].
    #[serde(skip)]
    pub may_sell_short: bool,
}

/// Coins and shares in one strategy whose trades in `run` a backtest cannot show, see
/// [`TomlStrategySpec::check_symbols`].
#[derive(Clone, Copy)]
enum UnlikeRun {
    /// `run` can choose between the shares hours before the day of a coin is over.
    Chooses,
    /// The weeks end on different days, and a basket waits for all of its symbols.
    NeverTrades,
}

impl UnlikeRun {
    const fn refusal(self) -> &'static str {
        match self {
            Self::Chooses => {
                "max_positions cannot choose between coins and shares, because their days end at different times; \
                 leave max_positions out, or test the coins and the shares separately"
            }
            Self::NeverTrades => {
                "a basket of coins and shares needs daily or shorter bars, because their weeks end on different \
                 days; use daily bars, or test the coins and the shares separately"
            }
        }
    }

    const fn warning(self) -> &'static str {
        match self {
            Self::Chooses => {
                "max_positions chooses between coins and shares here, and their bars can end at different times. So \
                 `run` can choose before the day of a coin has ended, and a backtest of this is refused. Start one \
                 `run` for the coins and one for the shares to avoid it"
            }
            Self::NeverTrades => {
                "this basket will never trade: it has coins and shares on weekly bars, and their weeks end on \
                 different days. Use `--resolution 1d`"
            }
        }
    }
}

impl TomlStrategySpec {
    /// Read the text of a strategy file.
    pub fn from_toml(text: &str) -> Result<Self, EngineError> {
        refuse_newer("given as text", text)?;
        Ok(toml::from_str(text)?)
    }

    /// Built-in preset of `kind`, with every tunable parameter left at its default.
    fn preset(name: &str, kind: StrategyKind, order_qty: Qty) -> Self {
        Self {
            format_version: FormatVersion,
            name: name.into(),
            kind,
            order_qty: Some(order_qty.as_decimal().to_string()),
            size: None,
            risk_per_trade: None,
            side: None,
            borrow_rate: None,
            entry: None,
            exit: None,
            filter: None,
            fast: None,
            slow: None,
            period: None,
            oversold: None,
            overbought: None,
            lookback: None,
            max_extension_atr: None,
            trailing_stop_pct: None,
            atr_stop_mult: None,
            atr_period: None,
            stop_loss_pct: None,
            take_profit_pct: None,
            exit_after_bars: None,
            max_drawdown_pct: None,
            wait_after_exit: None,
            max_positions: None,
            every: None,
            drift: None,
            weights: None,
            hold_if: None,
            top: None,
            keep: None,
            min_turnover: None,
            rank_by: None,
            score: None,
            screen: None,
            min_trade: None,
            avoid_earnings_days: None,
            exit_before_earnings_days: None,
            grid: None,
            symbols: Vec::new(),
            leaving: Vec::new(),
            references: None,
            figures: None,
            earnings: None,
            bars: None,
            may_sell_short: false,
        }
    }

    fn fast(&self) -> usize {
        self.fast.unwrap_or(10)
    }

    fn slow(&self) -> usize {
        self.slow.unwrap_or(30)
    }

    fn period(&self) -> usize {
        self.period.unwrap_or(14)
    }

    fn oversold(&self) -> f64 {
        self.oversold.unwrap_or(30.0)
    }

    fn overbought(&self) -> f64 {
        self.overbought.unwrap_or(70.0)
    }

    fn lookback(&self) -> usize {
        self.lookback.unwrap_or(20)
    }

    fn atr_period(&self) -> usize {
        self.atr_period.unwrap_or(14)
    }

    /// Name the symbols of the run. `rebalance` needs them before [`Self::check_limits`] and
    /// [`Self::build`], to share the account between them; other kinds ignore them.
    #[must_use]
    pub fn with_symbols(mut self, symbols: &[InstrumentId]) -> Self {
        self.symbols = symbols.to_vec();
        self
    }

    /// Name those of the symbols that the basket has to sell, because they are no longer in the list.
    #[must_use]
    pub fn with_leaving(mut self, leaving: &[InstrumentId]) -> Self {
        self.leaving = leaving.to_vec();
        self
    }

    /// Whether `run --once` treats the basket as a screen.
    #[must_use]
    pub fn is_screen(&self) -> bool {
        self.screen == Some(true)
    }

    /// The strategy with the symbol `new` wherever it names `old`: in its weights and in its rules.
    #[must_use]
    pub fn renamed(mut self, old: &InstrumentId, new: &InstrumentId) -> Self {
        let is_old = |name: &str| name.parse().is_ok_and(|id: InstrumentId| id == *old);
        if let Some(Weights::Table(table)) = &mut self.weights {
            let named = std::mem::take(table).into_iter().map(|(name, weight)| {
                let name = if is_old(&name) { new.to_string() } else { name };
                (name, weight)
            });
            *table = named.collect();
        }
        let lists = [
            &mut self.entry,
            &mut self.exit,
            &mut self.filter,
            &mut self.hold_if,
        ];
        for condition in lists.into_iter().flatten().flatten() {
            condition.each(|text| *text = rules::renamed(text, old, new));
        }
        if let Some(text) = &mut self.rank_by {
            *text = rules::renamed(text, old, new);
        }
        if let Some(parts) = &mut self.score {
            let renamed = std::mem::take(parts).into_iter();
            *parts = renamed
                .map(|(part, weight)| (rules::renamed(&part, old, new), weight))
                .collect();
        }
        for symbol in self.symbols.iter_mut().filter(|s| *s == old) {
            *symbol = new.clone();
        }
        self
    }

    /// Run it on bars of this size. The rules count in it how many bars they need, and can look at larger bars
    /// with `on`.
    #[must_use]
    pub const fn on_bars(mut self, size: BarSize) -> Self {
        self.bars = Some(size);
        self
    }

    /// The symbols that the rules look at with `of`, which need not be traded.
    pub fn reference_symbols(&self) -> Result<Vec<InstrumentId>, EngineError> {
        let (mut symbols, _) = rules::references(&self.rule_text())?;
        symbols.extend(rules::references(&self.rank_text())?.0);
        Ok(InstrumentId::one_per_listing(symbols))
    }

    /// Let the strategy sell short, if its file says so. Only a backtest knows what that costs and when a
    /// broker would end it, and only with the settings of [`Self::config`]. Everywhere else [`Self::build`]
    /// refuses such a file.
    #[must_use]
    pub fn for_backtest(mut self) -> Self {
        self.may_sell_short = true;
        self
    }

    /// The terms of a strategy that sells short, `None` for all others. Fails when the file is not clear.
    pub fn short_terms(&self) -> Result<Option<ShortTerms>, EngineError> {
        let invalid = |message: String| Err(EngineError::InvalidStrategySpec(message));
        match (self.side.as_deref(), &self.borrow_rate) {
            (None | Some("long"), None) => Ok(None),
            (None | Some("long"), Some(_)) => {
                invalid("borrow_rate has no effect without side = \"short\"".into())
            }
            (Some("short"), None) => invalid(
                "side = \"short\" needs borrow_rate, what borrowing the shares costs in a year, such as \"3%\". \
                 Brokers publish it for each share; one that many people sell short can cost far more"
                    .into(),
            ),
            (Some("short"), Some(raw)) => match ShortTerms::parse(raw) {
                Ok(terms) => Ok(Some(terms)),
                Err(why) => invalid(why),
            },
            (Some(side), _) => invalid(format!(
                "side = {side:?} is not supported: use \"long\" or \"short\""
            )),
        }
    }

    /// `cfg` with what this strategy needs in it: the terms for selling short, or none.
    pub fn config(&self, cfg: &ReplayConfig) -> Result<ReplayConfig, EngineError> {
        let mut own = cfg.clone();
        own.cost_model.short = self.short_terms()?;
        own.allow_short |= own.cost_model.short.is_some();
        Ok(own)
    }

    /// Fail when the strategy sells short and one of its symbols cannot be, and when its rules look at bars
    /// that are not larger than those of [`Self::on_bars`]. Also when a backtest would trade coins and shares in
    /// another way than `run`.
    pub fn check_symbols(&self) -> Result<(), EngineError> {
        rules::check_sizes(&self.rule_text())?;
        rules::check_sizes(&self.rank_text())?;
        if let Some(unlike) = self.unlike_run() {
            return Err(EngineError::InvalidStrategySpec(unlike.refusal().into()));
        }
        if self.short_terms()?.is_none() {
            return Ok(());
        }
        match self.symbols.iter().find_map(why_no_short) {
            Some(why) => Err(EngineError::InvalidStrategySpec(why)),
            None => Ok(()),
        }
    }

    /// How `run` trades coins and shares together in another way than a backtest would.
    fn unlike_run(&self) -> Option<UnlikeRun> {
        if !has_coins_and_shares(&self.symbols) {
            return None;
        }
        if self.max_positions.is_some() {
            return Some(UnlikeRun::Chooses);
        }
        let weekly = self.bars == Some(BarSize::WEEK);
        (weekly && self.kind == StrategyKind::Rebalance).then_some(UnlikeRun::NeverTrades)
    }

    /// What the user has to know before `run` trades these coins and shares together. It needs
    /// [`Self::with_symbols`] and [`Self::on_bars`].
    #[must_use]
    pub fn warning_for_run(&self) -> Option<&'static str> {
        self.unlike_run().map(UnlikeRun::warning)
    }

    /// Bars needed of each of [`Self::reference_symbols`] before every condition can hold.
    #[must_use]
    pub fn reference_warmup_bars(&self) -> usize {
        // Rules that do not parse never run.
        let bars = |text| rules::references(&text).map_or(0, |(_, bars)| bars);
        bars(self.rule_text()).max(bars(self.rank_text()))
    }

    /// Give the rules the finished bars of [`Self::reference_symbols`], of all times: a bar counts for
    /// a decision only once it has ended.
    #[must_use]
    pub fn with_references(mut self, mut bars: Vec<Bar>) -> Self {
        bars.sort_by_key(|bar| bar.close_ts_ns);
        self.references = Some(bars.into());
        self
    }

    /// What the rules look at that is known of a company, such as `dividend_yield`. Give it to them with
    /// [`Self::with_figures`].
    pub fn figure_names(&self) -> Result<Vec<&'static str>, EngineError> {
        let mut names = rules::figure_names(&self.rule_text())?;
        names.extend(rules::figure_names(&self.rank_text())?);
        names.sort_unstable();
        names.dedup();
        Ok(names)
    }

    /// Give the rules what is known of the companies.
    #[must_use]
    pub fn with_figures(mut self, figures: Figures) -> Self {
        self.figures = Some(figures.into());
        self
    }

    /// Give the strategy a corporate-event calendar for `avoid_earnings_days` /
    /// `exit_before_earnings_days`.
    #[must_use]
    pub fn with_earnings(mut self, calendar: Arc<EarningsCalendar>) -> Self {
        self.earnings = Some(calendar);
        self
    }

    /// Whether the strategy specifies any earnings guardrail.
    #[must_use]
    pub const fn has_earnings_guardrail(&self) -> bool {
        self.avoid_earnings_days.is_some() || self.exit_before_earnings_days.is_some()
    }

    /// Fail when the rules need figures and got none.
    pub(crate) fn check_figures(&self) -> Result<(), EngineError> {
        match self
            .figure_names()?
            .first()
            .filter(|_| self.figures.is_none())
        {
            Some(name) => Err(EngineError::InvalidStrategySpec(format!(
                "the rules look at {name}, which this command does not know; `stockwise screen`, \
                 `stockwise backtest`, `stockwise compare` and `stockwise run --once` do"
            ))),
            None => Ok(()),
        }
    }

    /// The bars for the rules. Fails when they need some and got none.
    pub(crate) fn known_references(&self) -> Result<&[Bar], EngineError> {
        if let Some(bars) = &self.references {
            return Ok(bars);
        }
        match self.reference_symbols()?.first() {
            Some(symbol) => Err(EngineError::InvalidStrategySpec(format!(
                "the rules look at {}, and its prices were not loaded",
                symbol.to_string().trim_start_matches("AUTO:")
            ))),
            None => Ok(&[]),
        }
    }

    /// Replace the size with `raw`: `"25%"` of account equity, or a fixed quantity such as `"10"`.
    pub fn with_size(mut self, raw: &str) -> Result<Self, EngineError> {
        if self.kind == StrategyKind::Rebalance {
            return Err(EngineError::InvalidStrategySpec(
                "kind = \"rebalance\" takes its order sizes from the weights, so it can't be given \
                 a size"
                    .into(),
            ));
        }
        let raw = raw.trim().to_string();
        self.risk_per_trade = None;
        (self.size, self.order_qty) = if raw.ends_with('%') {
            (Some(raw), None)
        } else {
            (None, Some(raw))
        };
        self.sizing()?;
        Ok(self)
    }

    /// The size of each buy in a few words, the same for `"25%"` and `"25.0%"`.
    #[must_use]
    pub fn size_label(&self) -> String {
        if self.kind == StrategyKind::Rebalance {
            return "by weights".into();
        }
        match self.sizing() {
            Ok((_, Some(SizeRule::Equity(pct)))) => format!("{}% of the account", pct.normalize()),
            Ok((_, Some(SizeRule::Risk { risk_pct, .. }))) => {
                format!("{}% of the account at risk", risk_pct.normalize())
            }
            Ok((qty, None)) => qty.as_decimal().normalize().to_string(),
            Err(why) => why.to_string(),
        }
    }

    /// Fail when `limits` would refuse every order of this size.
    pub fn check_limits(&self, limits: &RiskLimits) -> Result<(), EngineError> {
        let max = limits.max_position_weight_pct;
        if self.kind == StrategyKind::Rebalance {
            self.check_fields()?;
            return self.rebalance_plan()?.check_weight(max);
        }
        match self.sizing()?.1.and_then(|rule| rule.known_weight_pct()) {
            Some(weight) if weight > max => Err(EngineError::InvalidStrategySpec(format!(
                "each {} would be {}% of the account, above max_position_weight_pct = {max} in \
                 the risk limits, so it would be refused; use a smaller size{}, or raise the limit",
                if self.short_terms()?.is_some() {
                    "short sale"
                } else {
                    "buy"
                },
                weight.round_dp(2).normalize(),
                if self.risk_per_trade.is_some() {
                    " or a wider stop"
                } else {
                    ""
                }
            ))),
            _ => Ok(()),
        }
    }

    /// Quantity to build the strategy with, and the rule that replaces it on every buy, if any.
    fn sizing(&self) -> Result<(Qty, Option<SizeRule>), EngineError> {
        let invalid = EngineError::InvalidStrategySpec;
        let any = Qty::new(DEFAULT_ORDER_QTY);
        match (&self.order_qty, &self.size, &self.risk_per_trade) {
            (Some(raw), None, None) => {
                let qty = Decimal::from_str(raw.trim()).map_err(|e| {
                    invalid(format!("invalid exact decimal order_qty {raw:?}: {e}"))
                })?;
                if qty <= Decimal::ZERO {
                    return Err(invalid(format!(
                        "order_qty must be strictly positive, got {qty}"
                    )));
                }
                Ok((Qty::new(qty), None))
            }
            (None, Some(raw), None) => {
                let pct = parse_pct("size", raw).map_err(|e| {
                    invalid(format!("{e} (use order_qty for a fixed number of shares)"))
                })?;
                Ok((any, Some(SizeRule::Equity(pct))))
            }
            (None, None, Some(raw)) => {
                let risk_pct = parse_pct("risk_per_trade", raw).map_err(invalid)?;
                let (trailing_pct, atr) = self.stops()?;
                // At the start both stops count from about the same price, so the closer one comes first.
                let stops = trailing_pct.into_iter().chain(self.fixed_exits()?.0);
                let stop_pct = stops.min();
                if stop_pct.is_none() && atr.is_none() {
                    return Err(invalid(
                        "risk_per_trade needs a stop to measure the risk: set trailing_stop_pct, \
                         stop_loss_pct or atr_stop_mult"
                            .into(),
                    ));
                }
                let rule = SizeRule::Risk {
                    risk_pct,
                    stop_pct,
                    atr,
                };
                Ok((any, Some(rule)))
            }
            _ => Err(invalid(
                "set exactly one of size (such as \"25%\"), order_qty (such as \"10\") and \
                 risk_per_trade (such as \"1%\")"
                    .into(),
            )),
        }
    }

    /// Fail on fields that the strategy kind would ignore, and on short strategies outside a backtest.
    pub(crate) fn check_fields(&self) -> Result<(), EngineError> {
        let invalid = |message| Err(EngineError::InvalidStrategySpec(message));
        if self.short_terms()?.is_some() {
            if self.kind == StrategyKind::Rebalance {
                return invalid(
                    "a basket (kind = \"rebalance\") cannot sell short; use another kind".into(),
                );
            }
            if !self.may_sell_short {
                return invalid(
                    "side = \"short\" works in backtests only: `stockwise backtest` and the AI tool \
                     `run_backtest`. Paper trading with `run`, signals and alerts cannot sell short"
                        .into(),
                );
            }
        }
        if self.kind == StrategyKind::Rebalance {
            return self.check_rebalance_fields();
        }
        if let Some(name) = self.rebalance_field() {
            let or = if name == "rank_by" {
                " or max_positions"
            } else {
                ""
            };
            return invalid(format!("`{name}` needs kind = \"rebalance\"{or}"));
        }
        let rules = [&self.entry, &self.exit, &self.filter];
        if self.kind != StrategyKind::Rules && rules.iter().any(|list| list.is_some()) {
            return invalid("entry, exit and filter need kind = \"rules\"".into());
        }
        let set = [
            ("fast", self.fast.is_some()),
            ("slow", self.slow.is_some()),
            ("period", self.period.is_some()),
            ("oversold", self.oversold.is_some()),
            ("overbought", self.overbought.is_some()),
            ("lookback", self.lookback.is_some()),
            ("max_extension_atr", self.max_extension_atr.is_some()),
        ];
        let (kind, used): (_, &[&str]) = match self.kind {
            StrategyKind::SmaCross => ("sma_cross", &["fast", "slow"]),
            StrategyKind::RsiReversion => ("rsi_reversion", &["period", "oversold", "overbought"]),
            StrategyKind::Breakout => ("breakout", &["lookback", "max_extension_atr"]),
            StrategyKind::Rules | StrategyKind::Rebalance => ("rules", &[]),
        };
        let Some((name, _)) = set.iter().find(|(n, set)| *set && !used.contains(n)) else {
            return Ok(());
        };
        let instead = if used.is_empty() {
            "write the number in a condition".to_string()
        } else {
            format!("use {}", used.join(", "))
        };
        invalid(format!(
            "`{name}` has no effect with kind = \"{kind}\"; {instead}"
        ))
    }

    pub(crate) fn rule_text(&self) -> RuleText {
        let list = |l: &Option<Vec<RuleCondition>>| l.clone().unwrap_or_default();
        RuleText {
            entry: list(&self.entry),
            exit: list(&self.exit),
            filter: list(&self.filter),
            hold_if: list(&self.hold_if),
            rank_by: self
                .rank_by
                .clone()
                .filter(|rank| self.max_positions.is_none() && !is_score(rank)),
            // Wrong weights are an error of `rebalance_plan`.
            score: self.score_parts().unwrap_or_default(),
            // A wrong one is an error of `rebalance_plan`.
            min_turnover: self.turnover_limits().unwrap_or_default(),
            base: self.bars,
            symbols: self.symbols.clone(),
            figures: self.figures.clone(),
        }
    }

    /// Forget `max_positions` and what ranks the symbols for it. Returns whether the file had it.
    pub fn leave_out_max_positions(&mut self) -> bool {
        let had = self.max_positions.take().is_some();
        if had {
            self.rank_by = None;
        }
        had
    }

    /// What ranks the symbols for `max_positions`.
    fn rank_text(&self) -> RuleText {
        RuleText {
            rank_by: self
                .rank_by
                .clone()
                .filter(|_| self.max_positions.is_some()),
            base: self.bars,
            symbols: self.symbols.clone(),
            figures: self.figures.clone(),
            ..RuleText::default()
        }
    }

    /// Validated percentages of the stop and the target that count from the price paid.
    fn fixed_exits(&self) -> Result<(Option<Decimal>, Option<Decimal>), EngineError> {
        fn invalid<T>(message: String) -> Result<T, EngineError> {
            Err(EngineError::InvalidStrategySpec(message))
        }
        let read = |name: &str, raw: &Option<String>| {
            let Some(raw) = raw else { return Ok(None) };
            match Decimal::from_str(raw.trim()) {
                Ok(pct) if pct > Decimal::ZERO => Ok(Some(pct)),
                Ok(pct) => invalid(format!("{name} must be more than 0, got {pct}")),
                Err(e) => invalid(format!("invalid exact decimal {name} {raw:?}: {e}")),
            }
        };
        let stop = read("stop_loss_pct", &self.stop_loss_pct)?;
        let target = read("take_profit_pct", &self.take_profit_pct)?;
        if let Some(pct) = stop.filter(|pct| *pct >= Decimal::ONE_HUNDRED) {
            return invalid(format!(
                "stop_loss_pct must be between 0 and 100, got {pct}"
            ));
        }
        // A price can double many times, but it cannot fall by all it is worth.
        let short = self.short_terms()?.is_some();
        let highest = if short {
            Decimal::ONE_HUNDRED
        } else {
            HIGHEST_TARGET_PCT
        };
        if let Some(pct) = target.filter(|pct| *pct >= highest) {
            return invalid(format!(
                "take_profit_pct must be below {highest}{}, got {pct}",
                if short { " with side = \"short\"" } else { "" }
            ));
        }
        Ok((stop, target))
    }

    /// Validated trailing percentage and ATR `(multiple, period)`.
    fn stops(&self) -> Result<(Option<Decimal>, Option<AtrStop>), EngineError> {
        let pct = match &self.trailing_stop_pct {
            None => None,
            Some(raw) => {
                let pct = Decimal::from_str(raw.trim()).map_err(|e| {
                    EngineError::InvalidStrategySpec(format!(
                        "invalid exact decimal trailing_stop_pct {raw:?}: {e}"
                    ))
                })?;
                if pct <= Decimal::ZERO || pct >= Decimal::ONE_HUNDRED {
                    return Err(EngineError::InvalidStrategySpec(format!(
                        "trailing_stop_pct must be between 0 and 100, got {pct}"
                    )));
                }
                Some(pct)
            }
        };
        let atr = match self.atr_stop_mult {
            None if self.atr_period.is_some() => {
                return Err(EngineError::InvalidStrategySpec(
                    "atr_period has no effect without atr_stop_mult".into(),
                ));
            }
            None => None,
            Some(mult) if !mult.is_finite() || mult <= 0.0 => {
                return Err(EngineError::InvalidStrategySpec(format!(
                    "atr_stop_mult must be a positive number, got {mult}"
                )));
            }
            Some(_) if self.atr_period() == 0 => {
                return Err(EngineError::InvalidStrategySpec(
                    "atr_stop_mult requires atr_period > 0".into(),
                ));
            }
            Some(mult) => Some((mult, self.atr_period())),
        };
        Ok((pct, atr))
    }

    /// Effective tunable parameters and stops, e.g. `"fast=10 slow=30 trailing_stop_pct=5"`.
    #[must_use]
    pub fn params_label(&self) -> String {
        let mut label = match self.kind {
            StrategyKind::SmaCross => format!("fast={} slow={}", self.fast(), self.slow()),
            StrategyKind::RsiReversion => format!(
                "period={} oversold={} overbought={}",
                self.period(),
                self.oversold(),
                self.overbought()
            ),
            StrategyKind::Breakout => {
                let cap = self.max_extension_atr;
                let cap = cap.map_or_else(String::new, |cap| format!(" max_extension_atr={cap}"));
                format!("lookback={}{cap}", self.lookback())
            }
            StrategyKind::Rules => {
                rules::label(&self.rule_text()).unwrap_or_else(|e| e.to_string())
            }
            StrategyKind::Rebalance => self.rebalance_label(),
        };
        label.push_str(&self.stops_label());
        if let Some(max) = self.max_positions {
            label.push_str(&format!(" max_positions={max}"));
            if let Some(rank) = &self.rank_by {
                label.push_str(&format!(" rank_by={}", rank.trim()));
            }
        }
        label
    }

    /// The stops as [`Self::params_label`] writes them, each with a space before it.
    fn stops_label(&self) -> String {
        let mut label = String::new();
        if let Some(pct) = &self.trailing_stop_pct {
            label.push_str(&format!(" trailing_stop_pct={}", pct.trim()));
        }
        if let Some(mult) = self.atr_stop_mult {
            label.push_str(&format!(
                " atr_stop_mult={mult} atr_period={}",
                self.atr_period()
            ));
        }
        for (name, pct) in [
            ("stop_loss_pct", &self.stop_loss_pct),
            ("take_profit_pct", &self.take_profit_pct),
        ] {
            if let Some(pct) = pct {
                label.push_str(&format!(" {name}={}", pct.trim()));
            }
        }
        if let Some(bars) = self.exit_after_bars {
            label.push_str(&format!(" exit_after_bars={bars}"));
        }
        if let Some(bars) = self.wait_after_exit {
            label.push_str(&format!(" wait_after_exit={bars}"));
        }
        if let Some(days) = self.avoid_earnings_days {
            label.push_str(&format!(" avoid_earnings_days={days}"));
        }
        if let Some(days) = self.exit_before_earnings_days {
            label.push_str(&format!(" exit_before_earnings_days={days}"));
        }
        if let (Some("short"), Some(rate)) = (self.side.as_deref(), &self.borrow_rate) {
            // Without spaces, because the settings of a label are apart by one.
            let rate: String = rate.split_whitespace().collect();
            label.push_str(&format!(" side=short borrow_rate={rate}"));
        }
        label
    }

    /// The kind and the settings in effect, without name and size, and their SHA-256 as hex. A
    /// saved record of a rule belongs to these settings. See also [`Self::test_settings`].
    #[must_use]
    pub fn signal_settings(&self) -> (String, String) {
        let mut spec = self.clone();
        // A signal looks at each share alone.
        spec.leave_out_max_positions();
        // "5" and "5.0" are the same stop.
        let stops = [
            &mut spec.trailing_stop_pct,
            &mut spec.stop_loss_pct,
            &mut spec.take_profit_pct,
        ];
        for pct in stops.into_iter().flatten() {
            if let Ok(number) = Decimal::from_str(pct.trim()) {
                *pct = number.normalize().to_string();
            }
        }
        let kind = match self.kind {
            StrategyKind::SmaCross => "sma_cross",
            StrategyKind::RsiReversion => "rsi_reversion",
            StrategyKind::Breakout => "breakout",
            StrategyKind::Rules => "rules",
            StrategyKind::Rebalance => "rebalance",
        };
        // `params_label` names only the windows, so `>` and `<` would read the same.
        let json = |list: &Option<Vec<RuleCondition>>| {
            let one_space = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
            let list = list.iter().flatten().map(|c| c.map(one_space));
            serde_json::Value::from_iter(list.map(|c| c.json())).to_string()
        };
        let params = if self.kind == StrategyKind::Rebalance {
            // "5%" and "5.0%" are the same share.
            let pct = |raw: &str| {
                let number = raw.trim().trim_end_matches('%').trim();
                Decimal::from_str(number)
                    .map_or_else(|_| raw.trim().into(), |n| format!("{}%", n.normalize()))
            };
            let weights = match &spec.weights {
                Some(Weights::Table(table)) => {
                    let one = |(symbol, share): (&String, &String)| {
                        let id = symbol.parse::<InstrumentId>();
                        let name = id.map_or(symbol.clone(), |id| id.canonical().to_string());
                        (name, pct(share))
                    };
                    let table: BTreeMap<String, String> = table.iter().map(one).collect();
                    serde_json::json!(table).to_string()
                }
                Some(Weights::Word(_)) | None => "equal".into(),
            };
            // The label has the rest, but neither the weights nor the conditions in full.
            format!(
                "{} weights={weights} hold_if={} rank_by={} min_trade={}",
                spec.params_label(),
                json(&spec.hold_if),
                spec.rank_by.as_deref().map_or("none", str::trim),
                pct(spec.min_trade.as_deref().unwrap_or("0.5%")),
            )
        } else if self.kind == StrategyKind::Rules {
            format!(
                "entry={} filter={} exit={}{}",
                json(&spec.entry),
                json(&spec.filter),
                json(&spec.exit),
                spec.stops_label()
            )
        } else {
            spec.params_label()
        };
        with_hash(format!("{kind} {params}"))
    }

    /// [`Self::signal_settings`] with what a signal of one share leaves out: `max_positions`, which chooses between
    /// symbols, and `max_drawdown_pct`, which looks at the money.
    #[must_use]
    pub fn test_settings(&self) -> (String, String) {
        let (mut settings, _) = self.signal_settings();
        if let Some(max) = self.max_positions {
            let rank = self.rank_by.as_deref().unwrap_or("none");
            let rank: Vec<&str> = rank.split_whitespace().collect();
            settings.push_str(&format!(" max_positions={max} rank_by={}", rank.join(" ")));
        }
        if let Some(raw) = &self.max_drawdown_pct {
            // "15" and "15.0" are the same limit.
            let pct = parse_max_drawdown(raw);
            let pct = pct.map_or_else(|_| raw.trim().into(), |pct| pct.normalize().to_string());
            settings.push_str(&format!(" max_drawdown_pct={pct}"));
        }
        with_hash(settings)
    }

    /// Bars needed before the strategy can emit its first signal.
    #[must_use]
    pub fn warmup_bars(&self) -> usize {
        let signal = match self.kind {
            StrategyKind::SmaCross => self.slow(),
            StrategyKind::RsiReversion => self.period(),
            StrategyKind::Breakout => match self.max_extension_atr {
                Some(_) => self.lookback().max(EXTENSION_AVERAGE),
                None => self.lookback(),
            },
            // Rules that do not parse never run.
            StrategyKind::Rules | StrategyKind::Rebalance => {
                rules::warmup_bars(&self.rule_text()).unwrap_or(0)
            }
        };
        // Without another stop, a size from the risk waits for the ATR.
        let needs_atr = self.risk_per_trade.is_some()
            && self.atr_stop_mult.is_some()
            && self.trailing_stop_pct.is_none()
            && self.stop_loss_pct.is_none();
        let rank = match self.rank_text() {
            none if none.is_empty() => 0,
            text => rules::warmup_bars(&text).unwrap_or(0),
        };
        signal
            .max(if needs_atr { self.atr_period() } else { 0 })
            .max(rank)
    }

    /// This spec (first) plus the valid parameter sets around it: each window at 0.5x, 1x and
    /// 1.5x (`breakout` also 0.75x, 1.25x and 2x), and RSI thresholds 5 points either side. For
    /// `rules`, each indicator's window alone, then all of them together. For `rebalance`, the other
    /// periods, the drift at 0.5x and 1.5x, and the windows as for `rules`. Exits, sizes and the other
    /// numbers in conditions stay as they are.
    #[must_use]
    pub fn parameter_neighbourhood(&self) -> Vec<Self> {
        let scale = |n: usize, quarters: usize| n.saturating_mul(quarters).div_ceil(4);
        let mut out = vec![self.clone()];
        let mut push = |candidate: Self| {
            let label = candidate.params_label();
            if candidate.clone().build().is_ok() && out.iter().all(|s| s.params_label() != label) {
                out.push(candidate);
            }
        };
        match self.kind {
            StrategyKind::SmaCross => {
                for f in [2, 4, 6] {
                    for s in [2, 4, 6] {
                        push(Self {
                            fast: Some(scale(self.fast(), f)),
                            slow: Some(scale(self.slow(), s)),
                            ..self.clone()
                        });
                    }
                }
            }
            StrategyKind::RsiReversion => {
                for p in [2, 4, 6] {
                    for shift in [-5.0, 0.0, 5.0] {
                        push(Self {
                            period: Some(scale(self.period(), p)),
                            oversold: Some(self.oversold() + shift),
                            overbought: Some(self.overbought() - shift),
                            ..self.clone()
                        });
                    }
                }
            }
            StrategyKind::Breakout => {
                for l in [2, 3, 4, 5, 6, 8] {
                    push(Self {
                        lookback: Some(scale(self.lookback(), l)),
                        ..self.clone()
                    });
                }
            }
            StrategyKind::Rules => {
                for text in rules::neighbours(&self.rule_text()).unwrap_or_default() {
                    push(Self {
                        entry: Some(text.entry),
                        exit: Some(text.exit),
                        filter: self.filter.as_ref().map(|_| text.filter),
                        ..self.clone()
                    });
                }
            }
            StrategyKind::Rebalance => rebalance::neighbours(self).into_iter().for_each(push),
        }
        out
    }

    /// [`Self::build`], then show the strategy the `earlier` bars so that its indicators are ready.
    pub fn build_warm(
        &self,
        earlier: &[MarketEvent],
        cash: Money,
    ) -> Result<Box<dyn Strategy>, EngineError> {
        let mut strategy = self.clone().build()?;
        let cash = (self.kind != StrategyKind::Rebalance).then_some(cash);
        warm_up(strategy.as_mut(), earlier, cash)?;
        Ok(strategy)
    }

    /// The limit of `max_drawdown_pct`.
    pub fn max_drawdown(&self) -> Result<Option<Decimal>, EngineError> {
        let raw = self.max_drawdown_pct.as_deref();
        raw.map(parse_max_drawdown).transpose()
    }

    /// The strategy with the stricter one of its own limit and `other`, such as the one in the settings.
    pub fn with_max_drawdown(mut self, other: Option<Decimal>) -> Result<Self, EngineError> {
        let own = self.max_drawdown()?;
        if let Some(other) = other
            && own.is_none_or(|own| other < own)
        {
            self.max_drawdown_pct = Some(other.normalize().to_string());
        }
        Ok(self)
    }

    /// Validate and instantiate this declarative spec as a boxed [`Strategy`].
    pub fn build(self) -> Result<Box<dyn Strategy>, EngineError> {
        let pct = self.max_drawdown()?;
        let basket = self.kind == StrategyKind::Rebalance;
        let strategy = self.build_unlimited()?;
        Ok(match pct {
            Some(pct) => Box::new(LossLimited::new(strategy, LossLimit { pct, basket })),
            None => strategy,
        })
    }

    fn build_unlimited(self) -> Result<Box<dyn Strategy>, EngineError> {
        let trimmed_name = self.name.trim();
        if trimmed_name.is_empty() {
            return Err(EngineError::InvalidStrategySpec(
                "strategy name must not be empty".into(),
            ));
        }
        self.check_fields()?;
        self.check_figures()?;
        if self.kind == StrategyKind::Rebalance {
            let plan = self.rebalance_plan()?;
            let text = self.rule_text();
            let bars = self.known_references()?;
            let basket = RebalanceStrategy::new(trimmed_name, plan, &text, bars)?;
            return Ok(Box::new(basket));
        }
        let (qty, size_rule) = self.sizing()?;
        let (trailing_pct, atr) = self.stops()?;
        let (stop_loss_pct, take_profit_pct) = self.fixed_exits()?;
        for (name, bars) in [
            ("exit_after_bars", self.exit_after_bars),
            ("wait_after_exit", self.wait_after_exit),
            ("max_positions", self.max_positions),
            ("avoid_earnings_days", self.avoid_earnings_days),
            ("exit_before_earnings_days", self.exit_before_earnings_days),
        ] {
            if bars == Some(0) {
                return Err(EngineError::InvalidStrategySpec(format!(
                    "{name} must be 1 or more"
                )));
            }
        }
        if let (Some(avoid), Some(exit_before)) =
            (self.avoid_earnings_days, self.exit_before_earnings_days)
            && exit_before > avoid
        {
            return Err(EngineError::InvalidStrategySpec(format!(
                "exit_before_earnings_days ({exit_before}) cannot exceed avoid_earnings_days ({avoid})"
            )));
        }
        let direction = match self.short_terms()? {
            Some(_) => Direction::Short,
            None => Direction::Long,
        };

        let strategy: Box<dyn Strategy> = match self.kind {
            StrategyKind::SmaCross => {
                let fast = self.fast();
                let slow = self.slow();
                if fast == 0 || slow == 0 || fast >= slow {
                    return Err(EngineError::InvalidStrategySpec(format!(
                        "sma_cross requires 0 < fast < slow, got fast={fast}, slow={slow}"
                    )));
                }
                Box::new(
                    SmaCrossStrategy::new(trimmed_name, fast, slow, qty).with_direction(direction),
                )
            }
            StrategyKind::RsiReversion => {
                let period = self.period();
                let oversold = self.oversold();
                let overbought = self.overbought();
                if period == 0 {
                    return Err(EngineError::InvalidStrategySpec(
                        "rsi_reversion requires period > 0".into(),
                    ));
                }
                if !oversold.is_finite()
                    || !overbought.is_finite()
                    || oversold <= 0.0
                    || overbought >= 100.0
                    || oversold >= overbought
                {
                    return Err(EngineError::InvalidStrategySpec(format!(
                        "rsi_reversion requires 0 < oversold < overbought < 100, got ({oversold}, {overbought})"
                    )));
                }
                Box::new(
                    RsiReversionStrategy::new(trimmed_name, period, oversold, overbought, qty)
                        .with_direction(direction),
                )
            }
            StrategyKind::Breakout => {
                let lookback = self.lookback();
                if lookback == 0 {
                    return Err(EngineError::InvalidStrategySpec(
                        "breakout requires lookback > 0".into(),
                    ));
                }
                let mut breakout =
                    BreakoutStrategy::new(trimmed_name, lookback, qty).with_direction(direction);
                if let Some(atrs) = self.max_extension_atr {
                    if !atrs.is_finite() || atrs <= 0.0 {
                        return Err(EngineError::InvalidStrategySpec(format!(
                            "max_extension_atr must be a positive number, got {atrs}"
                        )));
                    }
                    breakout = breakout.with_max_extension(atrs);
                }
                Box::new(breakout)
            }
            StrategyKind::Rules => {
                let (text, bars) = (self.rule_text(), self.known_references()?);
                let rules = RulesStrategy::new(trimmed_name, &text, bars, qty)?;
                Box::new(rules.with_direction(direction))
            }
            StrategyKind::Rebalance => unreachable!("returned above"),
        };
        let wrapped = trailing_pct.is_some()
            || atr.is_some()
            || stop_loss_pct.is_some()
            || take_profit_pct.is_some()
            || self.exit_after_bars.is_some()
            || self.wait_after_exit.is_some();
        let stopped: Box<dyn Strategy> = if wrapped {
            let mut stops =
                TrailingStopStrategy::new(strategy, trailing_pct, atr).with_direction(direction);
            if let Some(pct) = stop_loss_pct {
                stops = stops.with_stop_loss(pct);
            }
            if let Some(pct) = take_profit_pct {
                stops = stops.with_take_profit(pct);
            }
            if let Some(bars) = self.exit_after_bars {
                stops = stops.with_exit_after(bars);
            }
            if let Some(bars) = self.wait_after_exit {
                stops = stops.with_wait_after_exit(bars);
            }
            Box::new(stops)
        } else {
            strategy
        };
        let chosen: Box<dyn Strategy> = match self.max_positions {
            Some(max) => {
                let text = self.rank_text();
                let ranks = match self.rank_by {
                    Some(_) => Some(Screen::new(&text, self.known_references()?)?),
                    None => None,
                };
                Box::new(RoomStrategy::new(
                    stopped,
                    max,
                    direction,
                    ranks,
                    &self.symbols,
                ))
            }
            None => stopped,
        };
        let sized: Box<dyn Strategy> = match size_rule {
            Some(rule) => Box::new(SizedStrategy::new(chosen, rule).with_direction(direction)),
            None => chosen,
        };
        Ok(match (self.has_earnings_guardrail(), self.earnings) {
            (true, Some(calendar)) => Box::new(EarningsGuardrail::new(
                sized,
                calendar,
                self.avoid_earnings_days,
                self.exit_before_earnings_days,
                direction,
            )),
            _ => sized,
        })
    }
}

/// Whether `rank_by` asks for the parts of `[score]`.
pub(crate) fn is_score(rank_by: &str) -> bool {
    rank_by.trim() == "score"
}

/// Parse an inline TOML strategy definition into a boxed [`Strategy`].
pub fn parse_toml_strategy(toml_str: &str) -> Result<Box<dyn Strategy>, EngineError> {
    TomlStrategySpec::from_toml(toml_str)?.build()
}

fn refuse_newer(path: &str, text: &str) -> Result<(), EngineError> {
    match newer_format(text, STRATEGY_FILE_FORMAT) {
        None => Ok(()),
        Some(found) => Err(EngineError::NewerStrategyFile {
            path: path.into(),
            found,
            supported: STRATEGY_FILE_FORMAT,
        }),
    }
}

fn load_toml_spec(path: &Path) -> Result<(TomlStrategySpec, String), EngineError> {
    let text = std::fs::read_to_string(path).map_err(|source| EngineError::Io {
        path: path.display().to_string(),
        source,
    })?;
    refuse_newer(&path.display().to_string(), &text)?;
    let spec = toml::from_str(&text).map_err(|source| EngineError::TomlParse {
        path: path.display().to_string(),
        source,
    })?;
    Ok((spec, text))
}

/// Read and parse a TOML strategy definition from `path`.
pub fn load_toml_strategy(path: &Path) -> Result<Box<dyn Strategy>, EngineError> {
    load_toml_spec(path)?.0.build()
}

/// Resolve a built-in identifier or TOML file path to its declarative spec.
pub fn resolve_strategy_spec(
    spec: &str,
    default_qty: Qty,
) -> Result<TomlStrategySpec, EngineError> {
    Ok(resolve_strategy_source(spec, default_qty)?.0)
}

/// [`resolve_strategy_spec`] with the text of the file it was read from, which can change later. `None` for
/// a built-in strategy.
pub fn resolve_strategy_source(
    spec: &str,
    default_qty: Qty,
) -> Result<(TomlStrategySpec, Option<String>), EngineError> {
    let trimmed = spec.trim();
    let (name, kind) = match trimmed {
        "sma-cross" | "sma_cross" => ("sma-cross", StrategyKind::SmaCross),
        "rsi-reversion" | "rsi_reversion" => ("rsi-reversion", StrategyKind::RsiReversion),
        "breakout" => ("breakout", StrategyKind::Breakout),
        _ => {
            let (spec, text) = load_toml_spec(Path::new(trimmed))?;
            return Ok((spec, Some(text)));
        }
    };
    Ok((TomlStrategySpec::preset(name, kind, default_qty), None))
}

/// Resolve a strategy by built-in identifier or TOML file path.
pub fn resolve_strategy(spec: &str, default_qty: Qty) -> Result<Box<dyn Strategy>, EngineError> {
    resolve_strategy_spec(spec, default_qty)?.build()
}

/// `settings` and their SHA-256 as hex.
fn with_hash(settings: String) -> (String, String) {
    let hash = Sha256::digest(settings.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    (settings, hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(body: &str) -> (String, String) {
        let spec: TomlStrategySpec = toml::from_str(body).unwrap();
        spec.signal_settings()
    }

    /// Two different rules with the same settings would count as one, in the saved signals and in the list of
    /// backtests.
    #[test]
    fn every_field_is_part_of_the_settings_or_left_out_on_purpose() {
        // A new field stops this from compiling: add it here, and to the pairs or the reasons below.
        let TomlStrategySpec {
            // The same rule under another name, in another size, or in a file with its format named.
            format_version: _,
            name: _,
            order_qty: _,
            size: _,
            risk_per_trade: _,
            // Not in a file: which shares are tested, and their bars.
            symbols: _,
            references: _,
            figures: _,
            // Not in a file: a backtest sets it.
            may_sell_short: _,
            // Each of these has a pair below.
            kind: _,
            side: _,
            borrow_rate: _,
            entry: _,
            exit: _,
            filter: _,
            fast: _,
            slow: _,
            period: _,
            oversold: _,
            overbought: _,
            lookback: _,
            max_extension_atr: _,
            trailing_stop_pct: _,
            atr_stop_mult: _,
            atr_period: _,
            exit_after_bars: _,
            stop_loss_pct: _,
            take_profit_pct: _,
            wait_after_exit: _,
            max_positions: _,
            max_drawdown_pct: _,
            every: _,
            drift: _,
            weights: _,
            hold_if: _,
            top: _,
            keep: _,
            min_turnover: _,
            rank_by: _,
            score: _,
            // It changes what `run --once` does and not what the rule chooses.
            screen: _,
            leaving: _,
            min_trade: _,
            // The size of the bars, which each test in the list has beside its settings.
            avoid_earnings_days: _,
            exit_before_earnings_days: _,
            earnings: _,
            bars: _,
            grid: _,
        } = resolve_strategy_spec("sma-cross", Qty::new(dec!(1))).unwrap();

        let rules = "kind='rules'\nentry=['rsi(14) < 30']\nexit=['rsi(14) > 70']";
        let basket = "kind='rebalance'\nevery='month'";
        for (field, one, other) in [
            ("kind", "kind='breakout'", "kind='sma_cross'"),
            ("fast", "kind='sma_cross'", "kind='sma_cross'\nfast=9"),
            ("slow", "kind='sma_cross'", "kind='sma_cross'\nslow=31"),
            (
                "period",
                "kind='rsi_reversion'",
                "kind='rsi_reversion'\nperiod=15",
            ),
            (
                "oversold",
                "kind='rsi_reversion'",
                "kind='rsi_reversion'\noversold=29",
            ),
            (
                "overbought",
                "kind='rsi_reversion'",
                "kind='rsi_reversion'\noverbought=71",
            ),
            (
                "lookback",
                "kind='breakout'",
                "kind='breakout'\nlookback=21",
            ),
            (
                "max_extension_atr",
                "kind='breakout'",
                "kind='breakout'\nmax_extension_atr=3.0",
            ),
            (
                "the value at entry",
                "kind='rules'\nentry=['close > 5']\nexit=['close < highest(5)']",
                "kind='rules'\nentry=['close > 5']\nexit=['close < highest(5) at entry']",
            ),
            (
                "entry",
                rules,
                "kind='rules'\nentry=['rsi(14) > 30']\nexit=['rsi(14) > 70']",
            ),
            (
                "exit",
                rules,
                "kind='rules'\nentry=['rsi(14) < 30']\nexit=['rsi(14) < 70']",
            ),
            ("filter", rules, &format!("{rules}\nfilter=['close > 5']")),
            (
                "trailing_stop_pct",
                rules,
                &format!("{rules}\ntrailing_stop_pct='5'"),
            ),
            (
                "atr_stop_mult",
                rules,
                &format!("{rules}\natr_stop_mult=2.0"),
            ),
            (
                "atr_period",
                &format!("{rules}\natr_stop_mult=2.0"),
                &format!("{rules}\natr_stop_mult=2.0\natr_period=15"),
            ),
            (
                "exit_after_bars",
                rules,
                &format!("{rules}\nexit_after_bars=5"),
            ),
            (
                "stop_loss_pct",
                rules,
                &format!("{rules}\nstop_loss_pct='8'"),
            ),
            (
                "take_profit_pct",
                rules,
                &format!("{rules}\ntake_profit_pct='8'"),
            ),
            (
                "stop_loss_pct as a target",
                &format!("{rules}\nstop_loss_pct='8'"),
                &format!("{rules}\ntake_profit_pct='8'"),
            ),
            (
                "wait_after_exit",
                rules,
                &format!("{rules}\nwait_after_exit=5"),
            ),
            (
                "side",
                rules,
                &format!("{rules}\nside='short'\nborrow_rate='3%'"),
            ),
            (
                "side of a built-in strategy",
                "kind='breakout'",
                "kind='breakout'\nside='short'\nborrow_rate='3%'",
            ),
            (
                "borrow_rate",
                &format!("{rules}\nside='short'\nborrow_rate='3%'"),
                &format!("{rules}\nside='short'\nborrow_rate='4%'"),
            ),
            ("every", basket, "kind='rebalance'\nevery='quarter'"),
            ("drift", basket, &format!("{basket}\ndrift='5%'")),
            (
                "weights",
                &format!("{basket}\n[weights]\nAAPL='40%'\nMSFT='50%'"),
                &format!("{basket}\n[weights]\nAAPL='50%'\nMSFT='40%'"),
            ),
            (
                "hold_if",
                basket,
                &format!("{basket}\nhold_if=['close > sma(200)']"),
            ),
            (
                "hold_if with the same window",
                &format!("{basket}\nhold_if=['close > sma(200)']"),
                &format!("{basket}\nhold_if=['close < sma(200)']"),
            ),
            (
                "top",
                &format!("{basket}\ntop=2\nrank_by='return(126)'"),
                &format!("{basket}\ntop=3\nrank_by='return(126)'"),
            ),
            (
                "keep",
                &format!("{basket}\ntop=2\nrank_by='return(126)'"),
                &format!("{basket}\ntop=2\nrank_by='return(126)'\nkeep=4"),
            ),
            (
                "score",
                &format!("{basket}\ntop=2\nrank_by='score'\n[score]\nclose='50%'\nvolume='50%'"),
                &format!("{basket}\ntop=2\nrank_by='score'\n[score]\nclose='40%'\nvolume='60%'"),
            ),
            (
                "min_turnover",
                basket,
                &format!("{basket}\nmin_turnover={{USD='5'}}"),
            ),
            (
                "rank_by",
                &format!("{basket}\ntop=2\nrank_by='return(126)'"),
                &format!("{basket}\ntop=2\nrank_by='return(63)'"),
            ),
            ("min_trade", basket, &format!("{basket}\nmin_trade='1%'")),
        ] {
            let [one, other] = [one, other].map(|body| settings(&format!("name='t'\n{body}")));
            assert_ne!(one.1, other.1, "`{field}` is not in {}", other.0);
        }
        // They count in the list of backtests, and not for a signal, which looks at one share and at no money.
        for (one, other) in [
            ("", "max_positions=2"),
            ("max_positions=2", "max_positions=3"),
            ("", "max_drawdown_pct='15'"),
            ("max_drawdown_pct='15'", "max_drawdown_pct='14'"),
            ("max_positions=2", "max_positions=2\nmax_drawdown_pct='15'"),
            ("max_positions=2", "max_positions=2\nrank_by='return(126)'"),
            (
                "max_positions=2\nrank_by='return(126)'",
                "max_positions=2\nrank_by='return(63)'",
            ),
        ] {
            for kind in [rules, "kind='breakout'"] {
                let [one, other] = [one, other].map(|more| {
                    let text = format!("name='t'\norder_qty='1'\n{kind}\n{more}");
                    TomlStrategySpec::from_toml(&text).unwrap()
                });
                assert_eq!(one.signal_settings(), other.signal_settings());
                assert_ne!(one.test_settings().1, other.test_settings().1, "{other:?}");
            }
        }
        let limited = |pct: &str| {
            let text = format!("name='t'\norder_qty='1'\n{rules}\nmax_drawdown_pct='{pct}'");
            TomlStrategySpec::from_toml(&text).unwrap().test_settings()
        };
        assert_eq!(limited("15"), limited(" 15.0 "));
        // Without them there is one kind of settings.
        let plain =
            TomlStrategySpec::from_toml(&format!("name='t'\norder_qty='1'\n{rules}")).unwrap();
        assert_eq!(plain.test_settings(), plain.signal_settings());
        // The same basket in other words.
        let [one, other] = [
            "min_trade='0.5%'\n[weights]\nAAPL='40%'",
            "[weights]\n'NASDAQ:AAPL'='40.0%'",
        ]
        .map(|more| settings(&format!("name='t'\n{basket}\n{more}")));
        assert_eq!(one, other);
    }

    #[test]
    fn size_and_name_do_not_change_the_settings() {
        let one = settings("name='a'\nkind='sma_cross'\norder_qty='1'");
        let other = settings("name='b'\nkind='sma_cross'\nsize='25%'\nfast=10\nslow=30");
        assert_eq!(one, other);
        assert_eq!(one.0, "sma_cross fast=10 slow=30");
    }

    #[test]
    fn a_changed_condition_changes_the_settings() {
        let rules = |filter: &str| {
            settings(&format!(
                "name='t'\nkind='rules'\norder_qty='1'\nentry=['rsi(14) < 30']\n\
                 exit=['rsi(14) > 70']\nfilter={filter}\ntrailing_stop_pct='5'"
            ))
        };
        let above = rules("['close > sma(200)']");
        assert_eq!(
            above.0,
            r#"rules entry=["rsi(14) < 30"] filter=["close > sma(200)"] exit=["rsi(14) > 70"] trailing_stop_pct=5"#
        );
        assert_eq!(above, rules("['  close  >   sma(200) ']"));
        assert_ne!(above.1, rules("['close < sma(200)']").1);
        let both = rules("['close > sma(200)', 'close > 5']");
        let either = rules("[{ any_of = ['close > sma(200)', 'close > 5'] }]");
        assert_ne!(both.1, either.1);
    }

    #[test]
    fn an_exit_after_some_bars_is_part_of_the_settings() {
        for kind in [
            "kind='sma_cross'",
            "kind='rules'\nentry=['rsi(14) < 30']\nexit=['rsi(14) > 70']",
        ] {
            let after = |exit: &str| settings(&format!("name='t'\norder_qty='1'\n{kind}\n{exit}"));
            let ten = after("exit_after_bars=10");
            assert!(ten.0.ends_with(" exit_after_bars=10"), "{}", ten.0);
            assert_ne!(ten.1, after("exit_after_bars=11").1);
            assert_ne!(ten.1, after("").1);
        }
    }

    #[test]
    fn a_stop_written_in_another_way_is_the_same_rule() {
        for kind in [
            "kind='sma_cross'",
            "kind='rules'\nentry=['rsi(14) < 30']\nexit=['rsi(14) > 70']",
        ] {
            let stop = |pct: &str| {
                settings(&format!(
                    "name='t'\norder_qty='1'\n{kind}\ntrailing_stop_pct='{pct}'"
                ))
            };
            let five = stop("5");
            assert!(five.0.ends_with(" trailing_stop_pct=5"), "{}", five.0);
            for same in ["5.0", " 5.00 ", "05"] {
                assert_eq!(five, stop(same), "{same}");
            }
            assert_ne!(five.1, stop("5.5").1);
        }
    }

    #[test]
    fn the_hash_of_sma_cross_is_fixed() {
        // A change of the label would cut every share off from its saved record.
        let (_, hash) = settings("name='t'\nkind='sma_cross'\norder_qty='1'");
        assert_eq!(
            hash,
            "cef6061cd45d2bc740c09ac42ca5405ad5fcba429d1077235fb19df2625bd3f5"
        );
    }

    #[test]
    fn a_setting_of_another_kind_is_refused_with_the_right_key() {
        for (text, wrong, right) in [
            ("kind='breakout'\nperiod=55", "`period`", "use lookback"),
            (
                "kind='sma_cross'\nlookback=55",
                "`lookback`",
                "use fast, slow",
            ),
            (
                "kind='rsi_reversion'\nslow=20",
                "`slow`",
                "use period, oversold, overbought",
            ),
        ] {
            let text = format!("name='t'\norder_qty='1'\n{text}");
            let spec: TomlStrategySpec = toml::from_str(&text).unwrap();
            let err = spec.build().map(|_| ()).unwrap_err().to_string();
            assert!(err.contains(wrong) && err.contains(right), "{err}");
        }
    }

    #[test]
    fn resolves_builtin_strategies_and_parses_toml_v2() {
        let s1 = resolve_strategy("sma-cross", Qty::new(dec!(2))).unwrap();
        assert_eq!(s1.name(), "sma-cross");
        let s2 = resolve_strategy("rsi-reversion", Qty::new(dec!(2))).unwrap();
        assert_eq!(s2.name(), "rsi-reversion");
        let s3 = resolve_strategy("breakout", Qty::new(dec!(2))).unwrap();
        assert_eq!(s3.name(), "breakout");

        let parsed = parse_toml_strategy(
            r#"
            name = "my-fast-sma"
            kind = "sma_cross"
            order_qty = "1.25"
            fast = 5
            slow = 15
            "#,
        )
        .unwrap();
        assert_eq!(parsed.name(), "my-fast-sma");

        let rsi = parse_toml_strategy(
            r#"
            name = "my-rsi"
            kind = "rsi_reversion"
            order_qty = "0.5"
            period = 7
            oversold = 25.0
            overbought = 75.0
            "#,
        )
        .unwrap();
        assert_eq!(rsi.name(), "my-rsi");

        let bo = parse_toml_strategy(
            r#"
            name = "my-bo"
            kind = "breakout"
            order_qty = "10"
            lookback = 12
            "#,
        )
        .unwrap();
        assert_eq!(bo.name(), "my-bo");
    }

    #[test]
    fn rejects_unknown_fields_and_invalid_params() {
        let unknown = parse_toml_strategy(
            r#"
            name = "bad"
            kind = "sma_cross"
            order_qty = "1"
            mystery_flag = true
            "#,
        );
        assert!(matches!(unknown, Err(EngineError::TomlInlineParse(_))));

        let bad_periods = parse_toml_strategy(
            r#"
            name = "bad"
            kind = "sma_cross"
            order_qty = "1"
            fast = 20
            slow = 10
            "#,
        );
        assert!(matches!(
            bad_periods,
            Err(EngineError::InvalidStrategySpec(_))
        ));

        let bad_qty = parse_toml_strategy(
            r#"
            name = "bad"
            kind = "breakout"
            order_qty = "0"
            "#,
        );
        assert!(matches!(bad_qty, Err(EngineError::InvalidStrategySpec(_))));

        let bad_rsi = parse_toml_strategy(
            r#"
            name = "bad"
            kind = "rsi_reversion"
            order_qty = "1"
            oversold = 80.0
            overbought = 20.0
            "#,
        );
        assert!(matches!(bad_rsi, Err(EngineError::InvalidStrategySpec(_))));
    }

    fn spec_with(extra: &str) -> TomlStrategySpec {
        toml::from_str(&format!(
            "name = 't'\nkind = 'breakout'\norder_qty = '1'\n{extra}"
        ))
        .unwrap()
    }

    #[test]
    fn rejects_invalid_stops() {
        for (extra, needle) in [
            ("trailing_stop_pct = '0'", "trailing_stop_pct"),
            ("trailing_stop_pct = '-5'", "trailing_stop_pct"),
            ("trailing_stop_pct = '100'", "trailing_stop_pct"),
            ("trailing_stop_pct = '5%'", "trailing_stop_pct"),
            ("atr_stop_mult = 0.0", "atr_stop_mult"),
            ("atr_stop_mult = -1.0", "atr_stop_mult"),
            ("atr_stop_mult = nan", "atr_stop_mult"),
            ("atr_stop_mult = inf", "atr_stop_mult"),
            ("atr_stop_mult = 3.0\natr_period = 0", "atr_period"),
            ("atr_period = 14", "atr_stop_mult"),
            ("exit_after_bars = 0", "exit_after_bars"),
        ] {
            match spec_with(extra).build() {
                Err(EngineError::InvalidStrategySpec(msg)) => {
                    assert!(msg.contains(needle), "{extra}: {msg}");
                }
                Err(e) => panic!("{extra}: unexpected error {e}"),
                Ok(_) => panic!("{extra}: accepted"),
            }
        }
        // Exact decimals are strings, like order_qty.
        assert!(
            parse_toml_strategy(
                "name = 't'\nkind = 'breakout'\norder_qty = '1'\ntrailing_stop_pct = 5.0"
            )
            .is_err()
        );
    }

    #[test]
    fn stops_show_in_the_label_and_survive_the_neighbourhood() {
        let spec =
            spec_with("trailing_stop_pct = '7.5'\natr_stop_mult = 3.0\nexit_after_bars = 30");
        assert_eq!(
            spec.params_label(),
            "lookback=20 trailing_stop_pct=7.5 atr_stop_mult=3 atr_period=14 exit_after_bars=30"
        );
        let sets = spec.parameter_neighbourhood();
        assert_eq!(sets.len(), 6);
        for s in sets {
            assert!(s.params_label().ends_with(
                "trailing_stop_pct=7.5 atr_stop_mult=3 atr_period=14 exit_after_bars=30"
            ));
        }
    }

    #[test]
    fn parameter_neighbourhood_starts_with_base_and_holds_only_valid_unique_sets() {
        for name in ["sma-cross", "rsi-reversion", "breakout"] {
            let base = resolve_strategy_spec(name, Qty::new(dec!(1))).unwrap();
            let sets = base.parameter_neighbourhood();
            assert_eq!(sets[0], base);
            assert!(sets.len() >= 6, "{name}: {}", sets.len());
            let labels: std::collections::BTreeSet<String> =
                sets.iter().map(TomlStrategySpec::params_label).collect();
            assert_eq!(labels.len(), sets.len(), "{name} has duplicate sets");
            assert!(sets.into_iter().all(|s| s.build().is_ok()));
        }

        // fast=1.5x would reach or pass slow=0.5x here, so those pairs are dropped.
        let tight: TomlStrategySpec =
            toml::from_str("name = 't'\nkind = 'sma_cross'\norder_qty = '1'\nfast = 8\nslow = 10")
                .unwrap();
        assert!(
            tight
                .parameter_neighbourhood()
                .iter()
                .all(|s| s.fast() < s.slow())
        );
    }

    #[test]
    fn exits_from_the_price_paid_are_checked_and_named() {
        let text = |lines: &str| {
            format!("name = 'x'\nkind = 'breakout'\norder_qty = '1'\nlookback = 5\n{lines}")
        };
        let spec = |lines: &str| TomlStrategySpec::from_toml(&text(lines)).unwrap();
        let all = "stop_loss_pct = ' 8.0 '\ntake_profit_pct = '250'\nwait_after_exit = 5";
        assert_eq!(
            spec(all).params_label(),
            "lookback=5 stop_loss_pct=8.0 take_profit_pct=250 wait_after_exit=5"
        );
        assert_eq!(
            spec(all).signal_settings(),
            spec("stop_loss_pct = '8'\ntake_profit_pct = '250.00'\nwait_after_exit = 5")
                .signal_settings()
        );
        // The label and the hash of a file without them stay as they were.
        assert_eq!(spec("").params_label(), "lookback=5");
        assert!(spec(all).build().is_ok());
        assert!(spec(all).parameter_neighbourhood().len() > 1);
        let short = "side = 'short'\nborrow_rate = '3%'\n";
        for (lines, why) in [
            ("stop_loss_pct = '0'".to_string(), "more than 0"),
            ("stop_loss_pct = '100'".into(), "between 0 and 100"),
            ("take_profit_pct = '-2'".into(), "more than 0"),
            ("take_profit_pct = '100000'".into(), "below 100000"),
            ("take_profit_pct = '8%'".into(), "invalid exact decimal"),
            (
                format!("{short}take_profit_pct = '100'"),
                "below 100 with side",
            ),
            ("wait_after_exit = 0".into(), "1 or more"),
            ("exit_after_bars = 0".into(), "1 or more"),
        ] {
            let built = spec(&lines).for_backtest().build();
            let err = built.err().expect(&lines).to_string();
            assert!(err.contains(why), "{lines}: {err}");
        }
    }
}
