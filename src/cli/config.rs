//! Declarative `stockwise.toml` configuration loader and strict safety guards.

use super::account;
use chrono::NaiveDate;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use stockwise_bus::holidays::{ExtraDay, ExtraDays, HolidayScope, SpecialSession};
use stockwise_engine::{
    FormatVersion, PriceList, SETTINGS_FILE_FORMAT, newer_format, parse_max_drawdown,
};
use stockwise_types::{
    Currency, InstrumentId, Lot, Money, Price, Qty, RiskLimits, StartingCash, TypesError,
};
use thiserror::Error;

/// Default market refresh interval in milliseconds.
pub const DEFAULT_REFRESH_MS: u64 = 1000;

/// Default maximum gross notional per order in safe paper mode.
pub const DEFAULT_MAX_ORDER_NOTIONAL: Decimal = dec!(100000);

/// Default maximum position weight percentage in safe paper mode.
pub const DEFAULT_MAX_POSITION_WEIGHT_PCT: Decimal = dec!(25);

/// Default maximum daily loss limit in safe paper mode.
pub const DEFAULT_MAX_DAILY_LOSS: Decimal = dec!(5000);

/// Execution mode for strategy runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExecutionMode {
    /// Simulated execution against the local paper backplane (always default).
    #[default]
    Paper,
    /// Explicit live broker/exchange execution (never allowed as config default).
    Live,
}

impl ExecutionMode {
    /// Lowercase canonical string label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Paper => "paper",
            Self::Live => "live",
        }
    }
}

impl fmt::Display for ExecutionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Default watchlist ordering in TUI and `watch` views.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortMode {
    /// Sort by intraday percentage change.
    #[default]
    ChangePct,
    /// Sort alphabetically by symbol.
    Alpha,
    /// Sort by position market value.
    Value,
    /// Preserve declarative config ordering.
    Custom,
}

impl FromStr for SortMode {
    type Err = ConfigError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "change_pct" | "change-pct" | "changepct" => Ok(Self::ChangePct),
            "alpha" => Ok(Self::Alpha),
            "value" => Ok(Self::Value),
            "custom" => Ok(Self::Custom),
            _ => Err(ConfigError::InvalidSortMode(raw.to_string())),
        }
    }
}

/// Typed errors returned while loading or validating `stockwise.toml`.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// `default_mode = "live"` is forbidden; live execution must always be explicit per invocation.
    #[error("default_mode = \"live\" is forbidden; live execution must be explicitly opted in")]
    ImplicitLiveForbidden,

    /// File I/O failure when reading a configuration file.
    #[error("failed to read configuration file: {0}")]
    Io(#[from] std::io::Error),

    /// The file was written for a newer version.
    #[error(
        "the settings file has format {found}, but this version reads up to {SETTINGS_FILE_FORMAT}; update stockwise"
    )]
    NewerFormat {
        /// Format named in the file.
        found: i64,
    },

    /// TOML syntax or schema deserialization error.
    #[error("invalid TOML configuration: {0}")]
    Toml(#[from] toml::de::Error),

    /// The same, for a file with a URL in it, whose lines are not shown.
    #[error("invalid TOML configuration at line {line}: {why}")]
    TomlHidden {
        /// Line number, `0` if unknown.
        line: usize,
        /// The parser's message.
        why: String,
    },

    /// Invalid instrument symbol in a watch group or lot.
    #[error("invalid symbol {raw:?}: {source}")]
    InvalidSymbol {
        /// Original raw symbol string.
        raw: String,
        /// Underlying `stockwise-types` error.
        #[source]
        source: TypesError,
    },

    /// Invalid or out-of-range decimal field (e.g. non-numeric, zero lot qty, non-positive price).
    #[error("invalid decimal for `{field}`: {raw:?}")]
    InvalidDecimal {
        /// Dotted configuration field name.
        field: String,
        /// Raw value or reason.
        raw: String,
    },

    /// Invalid base currency code.
    #[error("invalid currency {raw:?}: {source}")]
    InvalidCurrency {
        /// Raw currency string.
        raw: String,
        /// Underlying `stockwise-types` error.
        #[source]
        source: TypesError,
    },

    /// Unknown `default_mode` value.
    #[error("invalid default_mode {0:?}: expected \"paper\"")]
    InvalidMode(String),

    /// Unknown `sort` mode value.
    #[error("invalid sort mode {0:?}: expected change_pct, alpha, value, or custom")]
    InvalidSortMode(String),

    /// Unknown `charges` value.
    #[error(
        "invalid charges {0:?}: expected \"zerodha\" or \"groww\"; leave the line out for the usual charges"
    )]
    InvalidCharges(String),

    /// Unknown `quotes` value.
    #[error("invalid quotes {0:?}: expected \"openalgo\" or \"free\"")]
    InvalidQuotes(String),

    /// A `sec_contact` that cannot be sent.
    #[error("sec_contact {0}")]
    InvalidContact(#[from] stockwise_venues::edgar::ContactError),

    /// Invalid refresh interval (`refresh_ms = 0`).
    #[error("refresh_ms must be strictly positive, got {0}")]
    InvalidRefreshMs(u64),

    /// `[accounts.NAME]` with a name that no account can have.
    #[error("invalid [accounts]: {0}")]
    InvalidAccount(String),
    /// Invalid `[[holidays]]` entry in `stockwise.toml`.
    #[error("invalid holidays[{index}]: {why}")]
    InvalidHoliday {
        /// Zero-based index of the offending `[[holidays]]` table.
        index: usize,
        /// Plain-language reason.
        why: String,
    },

    /// Invalid `[portfolio_risk]` setting (e.g. rolling window too short).
    #[error("invalid `{field}`: {why}")]
    InvalidPortfolioRisk {
        /// Dotted configuration field name.
        field: String,
        /// Plain-language reason.
        why: String,
    },

    /// Risk limit validation failure from `stockwise-types`.
    #[error("invalid risk configuration: {0}")]
    InvalidRiskLimit(#[from] TypesError),
}

/// A parse error that does not quote a file holding a URL, which may be a webhook secret.
fn hide_urls(source: &str, err: toml::de::Error) -> ConfigError {
    if !source.contains("://") {
        return ConfigError::Toml(err);
    }
    let line = err
        .span()
        .map_or(0, |span| source[..span.start].matches('\n').count() + 1);
    let mut why = err.message();
    if why.contains("://") {
        why = "a value has the wrong type";
    }
    ConfigError::TomlHidden {
        line,
        why: why.to_string(),
    }
}

/// Named watchlist group declared via `[[groups]]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchGroup {
    /// Group display name.
    pub name: String,
    /// Canonical instruments in this group.
    pub watch: Vec<InstrumentId>,
}

/// Declarative long or short opening lot declared via `[[lots]]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigLot {
    /// Canonical instrument identifier.
    pub symbol: InstrumentId,
    /// Signed lot quantity (`> 0` long, `< 0` short).
    pub qty: Qty,
    /// Strictly positive entry price per unit.
    pub unit_cost: Price,
    /// Non-negative opening fee (defaults to `0`).
    pub fee: Decimal,
}

impl ConfigLot {
    /// Convert this declarative lot into a `stockwise_types::Lot` stamped with `opened_ts_ns`.
    #[cfg_attr(not(test), expect(dead_code))]
    #[must_use]
    pub const fn to_lot(&self, opened_ts_ns: i64) -> Lot {
        Lot {
            qty: self.qty,
            unit_cost: self.unit_cost,
            fee: self.fee,
            opened_ts_ns,
        }
    }
}

/// Optional terminal display toggles declared via `[display]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayConfig {
    /// Show the top portfolio summary header.
    pub summary: bool,
    /// Show declarative holdings P&L columns.
    pub holdings: bool,
    /// Show fundamentals strip (open, prev_close, day_range, 52w_range, volume).
    pub fundamentals_strip: bool,
    /// Show L2 order book / depth-of-market panel.
    pub orderbook: bool,
}

impl Default for DisplayConfig {
    fn default() -> Self {
        Self {
            summary: true,
            holdings: true,
            fundamentals_strip: true,
            orderbook: true,
        }
    }
}

/// Fully validated declarative workspace configuration (`stockwise.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawWorkspaceConfig")]
pub struct WorkspaceConfig {
    /// UI and quote polling interval in milliseconds (`> 0`).
    pub refresh_ms: u64,
    /// Default reporting currency.
    pub currency: Currency,
    /// Default execution mode (always [`ExecutionMode::Paper`]).
    pub default_mode: ExecutionMode,
    /// Whose charges orders and backtests pay.
    pub charges: PriceList,
    /// Default watchlist sort ordering.
    pub sort: SortMode,
    /// Terminal display section toggles.
    pub display: DisplayConfig,
    /// Named watchlist groups.
    pub groups: Vec<WatchGroup>,
    /// Declarative portfolio opening lots (long and short).
    pub lots: Vec<ConfigLot>,
    /// Pre-trade and intraday risk limits.
    pub risk: RiskLimits,
    /// `[paper] cash`: what each currency of a new paper account, and a backtest, begins with.
    pub starting_cash: StartingCash,
    /// `[risk] max_drawdown_pct`: how far each strategy may fall below its best day before it buys no more. A
    /// strategy file can only make it stricter.
    pub max_drawdown_pct: Option<Decimal>,
    /// `[accounts.NAME]`: what paper accounts of their own have instead of `risk` and `starting_cash`, by name.
    /// See [`Self::in_account`].
    pub accounts: BTreeMap<String, AccountSettings>,
    /// Price alerts for `watch --stream`, declared via `[[alerts]]`.
    pub alerts: Vec<AlertSpec>,
    /// Where `notify = ["webhook"]` posts to, unless the environment says otherwise.
    #[serde(skip_serializing)]
    pub webhook: Option<WebhookUrl>,
    /// Targets told about paper orders, risk limits and price feeds while a command runs.
    pub notify: Vec<String>,
    /// `[brokers.openalgo] url`, checked when it is used.
    #[serde(skip_serializing)]
    pub openalgo_url: Option<String>,
    /// `quotes = "openalgo"`: commands that show prices ask the user's own broker first.
    pub broker_quotes: bool,
    /// `[brokers.openalgo] holdings`: show what the broker holds, apart from the user's own holdings.
    pub broker_holdings: bool,
    /// `[brokers.zerodha] holdings`: show what Zerodha holds, apart from the user's own holdings.
    pub zerodha_holdings: bool,
    /// Whether AI apps may prepare orders for the user's Alpaca practice account.
    pub practice_orders: PracticeOrders,
    /// What AI apps may read. Use [`Self::shows_real_holdings`].
    pub ai_apps: AiApps,
    /// Whether finished backtests are noted in the log that later ones count.
    pub test_log: bool,
    /// What the user tells the SEC when company figures are asked for. Sent there only.
    pub sec_contact: Option<String>,
    /// User-added exchange holidays and special sessions declared via `[[holidays]]`.
    pub holidays: ExtraDays,
    /// Portfolio concentration & rolling beta thresholds declared via `[portfolio_risk]`.
    pub portfolio_risk: stockwise_engine::risk_radar::RiskThresholds,
    /// Manual symbol-to-sector overrides declared via `[sectors]` (uppercase keys).
    pub sectors: BTreeMap<String, String>,
}

/// `[ai_apps]`: what an AI app may read beside the paper account.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiApps {
    /// The user's real holdings, dated trades and what they earned.
    #[serde(default)]
    pub real_holdings: bool,
}

/// `[practice_orders]`: practice accounts that a person can send a prepared order to. None has real
/// money, and there is on purpose no setting for one that does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PracticeOrders {
    /// The Alpaca practice account.
    #[serde(default)]
    pub alpaca: bool,
}

/// One `[[alerts]]` entry; the condition is read when watching starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlertSpec {
    /// The condition, such as `AAPL > 350`.
    pub when: String,
    /// Added to the alert's text.
    pub note: Option<String>,
    /// `desktop` and/or `webhook`; the screen line is always printed.
    #[serde(default)]
    pub notify: Vec<String>,
}

/// A webhook URL. It carries a token, so it never shows in debug output.
#[derive(Clone, PartialEq, Eq, Deserialize)]
pub struct WebhookUrl(String);

impl fmt::Debug for WebhookUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WebhookUrl(hidden)")
    }
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            refresh_ms: DEFAULT_REFRESH_MS,
            currency: Currency::USD,
            default_mode: ExecutionMode::Paper,
            charges: PriceList::default(),
            sort: SortMode::ChangePct,
            display: DisplayConfig::default(),
            groups: Vec::new(),
            lots: Vec::new(),
            alerts: Vec::new(),
            webhook: None,
            notify: Vec::new(),
            openalgo_url: None,
            broker_quotes: false,
            broker_holdings: false,
            zerodha_holdings: false,
            practice_orders: PracticeOrders::default(),
            ai_apps: AiApps::default(),
            test_log: true,
            sec_contact: None,
            max_drawdown_pct: None,
            holidays: ExtraDays::default(),
            portfolio_risk: stockwise_engine::risk_radar::RiskThresholds::default(),
            sectors: BTreeMap::new(),
            risk: RiskLimits {
                max_order_notional: DEFAULT_MAX_ORDER_NOTIONAL,
                max_position_weight_pct: DEFAULT_MAX_POSITION_WEIGHT_PCT,
                max_daily_loss: DEFAULT_MAX_DAILY_LOSS,
                kill_switch_armed: false,
            },
            starting_cash: StartingCash::default(),
            accounts: BTreeMap::new(),
        }
    }
}

/// The settings of one paper account, those that it shares with the others included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AccountSettings {
    /// `[accounts.NAME.risk]` over `[risk]`. The kill switch of `[risk]` is in it too.
    pub risk: RiskLimits,
    /// `[accounts.NAME.risk] max_drawdown_pct`, else that of `[risk]`.
    pub max_drawdown_pct: Option<Decimal>,
    /// `[accounts.NAME] cash` over `[paper] cash`.
    pub starting_cash: StartingCash,
}

impl TryFrom<RawWorkspaceConfig> for WorkspaceConfig {
    type Error = ConfigError;

    fn try_from(raw: RawWorkspaceConfig) -> Result<Self, Self::Error> {
        Self::from_raw(raw)
    }
}

impl WorkspaceConfig {
    /// Parse and validate a declarative TOML configuration string.
    pub fn load_from_str(s: &str) -> Result<Self, ConfigError> {
        if let Some(found) = newer_format(s, SETTINGS_FILE_FORMAT) {
            return Err(ConfigError::NewerFormat { found });
        }
        let raw: RawWorkspaceConfig = toml::from_str(s).map_err(|err| hide_urls(s, err))?;
        Self::from_raw(raw)
    }

    fn from_raw(raw: RawWorkspaceConfig) -> Result<Self, ConfigError> {
        let defaults = Self::default();

        let refresh_ms = raw.refresh_ms.unwrap_or(defaults.refresh_ms);
        if refresh_ms == 0 {
            return Err(ConfigError::InvalidRefreshMs(0));
        }

        let default_mode = match raw.default_mode {
            None => ExecutionMode::Paper,
            Some(ref mode) => match mode.trim().to_ascii_lowercase().as_str() {
                "paper" => ExecutionMode::Paper,
                "live" => return Err(ConfigError::ImplicitLiveForbidden),
                _ => return Err(ConfigError::InvalidMode(mode.clone())),
            },
        };

        let currency = match raw.currency {
            None => defaults.currency,
            Some(ref c) => {
                c.parse::<Currency>()
                    .map_err(|source| ConfigError::InvalidCurrency {
                        raw: c.clone(),
                        source,
                    })?
            }
        };

        let sec_contact = (raw.sec_contact.as_deref())
            .map(stockwise_venues::edgar::check_contact)
            .transpose()?
            .map(String::from);

        let charges = match raw.charges {
            None => defaults.charges,
            Some(broker) => match broker.trim().to_ascii_lowercase().as_str() {
                "zerodha" => PriceList::Zerodha,
                "groww" => PriceList::Groww,
                _ => return Err(ConfigError::InvalidCharges(broker)),
            },
        };

        let broker_quotes = match raw.quotes {
            None => false,
            Some(source) => match source.trim().to_ascii_lowercase().as_str() {
                "free" => false,
                "openalgo" => true,
                _ => return Err(ConfigError::InvalidQuotes(source)),
            },
        };
        let brokers = raw.brokers;
        let openalgo = brokers.as_ref().and_then(|b| b.openalgo.clone());
        let zerodha = brokers.and_then(|b| b.zerodha);

        let sort = match raw.sort {
            None => defaults.sort,
            Some(ref sm) => sm.parse::<SortMode>()?,
        };

        let display = match raw.display {
            None => defaults.display,
            Some(d) => DisplayConfig {
                summary: d.summary.unwrap_or(defaults.display.summary),
                holdings: d.holdings.unwrap_or(defaults.display.holdings),
                fundamentals_strip: d
                    .fundamentals_strip
                    .unwrap_or(defaults.display.fundamentals_strip),
                orderbook: d.orderbook.unwrap_or(defaults.display.orderbook),
            },
        };

        let mut groups = Vec::with_capacity(raw.groups.len());
        for g in raw.groups {
            let mut watch = Vec::with_capacity(g.watch.len());
            for sym in g.watch {
                let id = sym
                    .parse::<InstrumentId>()
                    .map_err(|source| ConfigError::InvalidSymbol { raw: sym, source })?;
                watch.push(id);
            }
            groups.push(WatchGroup {
                name: g.name,
                watch,
            });
        }

        let mut lots = Vec::with_capacity(raw.lots.len());
        for (idx, l) in raw.lots.into_iter().enumerate() {
            let symbol =
                l.symbol
                    .parse::<InstrumentId>()
                    .map_err(|source| ConfigError::InvalidSymbol {
                        raw: l.symbol,
                        source,
                    })?;

            let qty_dec = parse_exact_decimal(&format!("lots[{idx}].qty"), &l.qty)?;
            if qty_dec.is_zero() {
                return Err(ConfigError::InvalidDecimal {
                    field: format!("lots[{idx}].qty"),
                    raw: "0 (lot quantity must be non-zero)".to_string(),
                });
            }
            let qty = Qty::new(qty_dec);

            let cost_dec = parse_exact_decimal(&format!("lots[{idx}].unit_cost"), &l.unit_cost)?;
            let unit_cost = Price::try_new(cost_dec).map_err(|_| ConfigError::InvalidDecimal {
                field: format!("lots[{idx}].unit_cost"),
                raw: format!("{cost_dec} (price must be strictly positive)"),
            })?;

            let fee = match l.fee {
                None => Decimal::ZERO,
                Some(raw_fee) => {
                    let parsed = parse_exact_decimal(&format!("lots[{idx}].fee"), &raw_fee)?;
                    if parsed < Decimal::ZERO {
                        return Err(ConfigError::InvalidDecimal {
                            field: format!("lots[{idx}].fee"),
                            raw: format!("{parsed} (fee must be non-negative)"),
                        });
                    }
                    parsed
                }
            };

            lots.push(ConfigLot {
                symbol,
                qty,
                unit_cost,
                fee,
            });
        }

        let max_drawdown_pct = match raw.risk.as_ref().and_then(|r| r.max_drawdown_pct.as_ref()) {
            None => None,
            Some(raw) => Some(loss_limit(raw, "risk.max_drawdown_pct")?),
        };
        let risk = match raw.risk {
            None => defaults.risk,
            Some(r) => r.over(defaults.risk, "risk")?,
        };
        risk.validate()?;
        let starting_cash = cash_from(raw.paper.unwrap_or_default().cash, "paper.cash")?;
        let holidays = parse_holidays(raw.holidays)?;
        let portfolio_risk = parse_portfolio_risk(raw.portfolio_risk)?;
        let sectors = parse_sectors(raw.sectors);

        let mut accounts = BTreeMap::new();
        for (name, own) in raw.accounts {
            account::check_setting(&name).map_err(ConfigError::InvalidAccount)?;
            let own_loss = own.risk.as_ref().and_then(|r| r.max_drawdown_pct.as_ref());
            let own_loss = own_loss
                .map(|raw| loss_limit(raw, &format!("accounts.{name}.risk.max_drawdown_pct")))
                .transpose()?;
            let limits = match own.risk {
                None => risk,
                Some(r) => r.over(risk, &format!("accounts.{name}.risk"))?,
            };
            limits.validate()?;
            let cash = cash_from(own.cash, &format!("accounts.{name}.cash"))?;
            let settings = AccountSettings {
                risk: limits,
                max_drawdown_pct: own_loss.or(max_drawdown_pct),
                starting_cash: cash.before(&starting_cash),
            };
            accounts.insert(name, settings);
        }

        Ok(Self {
            refresh_ms,
            currency,
            default_mode,
            charges,
            sort,
            display,
            groups,
            lots,
            risk,
            starting_cash,
            accounts,
            alerts: raw.alerts,
            webhook: raw.alert_webhook,
            notify: raw.notify,
            broker_quotes,
            broker_holdings: openalgo.as_ref().is_some_and(|o| o.holdings),
            zerodha_holdings: zerodha.as_ref().is_some_and(|z| z.holdings),
            openalgo_url: openalgo.map(|o| o.url),
            practice_orders: raw.practice_orders,
            ai_apps: raw.ai_apps,
            test_log: raw.test_log.unwrap_or(defaults.test_log),
            sec_contact,
            max_drawdown_pct,
            holidays,
            portfolio_risk,
            sectors,
        })
    }

    /// `STOCKWISE_ALERT_WEBHOOK`, else `alert_webhook`.
    pub(super) fn alert_webhook(&self) -> Option<String> {
        std::env::var("STOCKWISE_ALERT_WEBHOOK")
            .ok()
            .filter(|url| !url.trim().is_empty())
            .or_else(|| self.webhook.as_ref().map(|url| url.0.clone()))
    }

    /// The webhook that orders, limits and feeds may go to. `used` is the settings file in use:
    /// only the one in the user's config folder counts, because a file in the folder a command runs
    /// in, or one named by `--config`, may have come from somebody else.
    pub(super) fn account_webhook(&self, used: Option<&Path>) -> Option<String> {
        self.alert_webhook().filter(|_| Self::is_own(used))
    }

    /// Whether `used` is the settings file in the user's config folder.
    fn is_own(used: Option<&Path>) -> bool {
        let own = Self::default_config_paths().into_iter().nth(1);
        used.is_some_and(|used| own.is_some_and(|own| used == own))
    }

    /// Whether AI apps may read the user's real shares by `used`, the settings file in use, as it is now. As
    /// for [`Self::account_webhook`], only the file in the user's config folder counts. No when it cannot be
    /// read.
    pub(super) fn shows_real_holdings(used: &Path) -> bool {
        Self::is_own(Some(used))
            && Self::load_from_path(used).is_ok_and(|cfg| cfg.ai_apps.real_holdings)
    }

    /// The settings as the paper account `name` has them. `None` is the usual one, and one without settings of its own
    /// has the same.
    #[must_use]
    pub fn in_account(mut self, name: Option<&str>) -> Self {
        if let Some(own) = name.and_then(|name| self.accounts.get(name)) {
            self.risk = own.risk;
            self.max_drawdown_pct = own.max_drawdown_pct;
            self.starting_cash = own.starting_cash.clone();
        }
        self
    }

    /// What the paper account `name` begins with.
    #[must_use]
    pub fn starting_cash_of(&self, name: Option<&str>) -> &StartingCash {
        let own = name.and_then(|name| self.accounts.get(name));
        own.map_or(&self.starting_cash, |own| &own.starting_cash)
    }

    /// Read and validate configuration from an explicit file path.
    pub fn load_from_path(path: &Path) -> Result<Self, ConfigError> {
        let content = std::fs::read_to_string(path)?;
        Self::load_from_str(&content)
    }

    /// Candidate default configuration file locations in lookup precedence order.
    #[must_use]
    pub fn default_config_paths() -> Vec<PathBuf> {
        // A test must never read the settings of the person who runs it.
        #[cfg(test)]
        return ["stockwise.toml", "config.toml"]
            .map(account::shared)
            .to_vec();
        #[cfg(not(test))]
        {
            let mut paths = vec![PathBuf::from("stockwise.toml")];
            if let Some(cfg_dir) = stockwise_types::folders::settings_dir() {
                paths.push(cfg_dir.join("config.toml"));
            }
            paths
        }
    }

    /// Absolute path of the settings file in use: `explicit`, else the first default that exists.
    pub fn path_in_use(explicit: Option<&Path>) -> std::io::Result<Option<PathBuf>> {
        if let Some(path) = explicit {
            return std::path::absolute(path).map(Some);
        }
        for path in Self::default_config_paths() {
            match std::fs::symlink_metadata(&path) {
                Ok(_) => return std::path::absolute(path).map(Some),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(None)
    }

    /// Load the first existing default config (`./stockwise.toml` or `~/.config/stockwise/config.toml`),
    /// returning safe paper defaults when neither exists.
    /// Broken symlinks fail loudly with [`ConfigError::Io`] instead of falling back to defaults.
    pub fn load_default_with_path() -> Result<(Self, Option<PathBuf>), ConfigError> {
        for path in Self::default_config_paths() {
            match std::fs::symlink_metadata(&path) {
                Ok(_) => return Ok((Self::load_from_path(&path)?, Some(path))),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(ConfigError::Io(e)),
            }
        }
        Ok((Self::default(), None))
    }

    /// Collect all configured watchlist symbols across all groups in order.
    #[must_use]
    pub fn all_watch_symbols(&self) -> Vec<InstrumentId> {
        self.groups
            .iter()
            .flat_map(|g| g.watch.iter().cloned())
            .collect()
    }
}

/// Exact decimal input accepted in TOML (string or integer — never binary float).
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum ExactDecimalInput {
    Str(String),
    Int(i64),
}

fn parse_exact_decimal(field: &str, input: &ExactDecimalInput) -> Result<Decimal, ConfigError> {
    match input {
        ExactDecimalInput::Str(s) => {
            let trimmed = s.trim();
            Decimal::from_str(trimmed).map_err(|_| ConfigError::InvalidDecimal {
                field: field.to_string(),
                raw: s.clone(),
            })
        }
        ExactDecimalInput::Int(i) => Ok(Decimal::from(*i)),
    }
}

fn parse_holiday_time(field: &str, raw: &str) -> Result<u16, String> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    let ok_fmt = bytes.len() == 5
        && bytes[2] == b':'
        && bytes[0].is_ascii_digit()
        && bytes[1].is_ascii_digit()
        && bytes[3].is_ascii_digit()
        && bytes[4].is_ascii_digit();
    if !ok_fmt {
        return Err(format!("`{field}` must be HH:MM (24-hour), got {raw:?}"));
    }
    let hour: u16 = trimmed[0..2].parse().unwrap_or(99);
    let minute: u16 = trimmed[3..5].parse().unwrap_or(99);
    if hour >= 24 || minute >= 60 {
        return Err(format!("`{field}` is not a valid clock time: {raw:?}"));
    }
    Ok(hour * 60 + minute)
}

fn parse_holidays(raw: Vec<RawHoliday>) -> Result<ExtraDays, ConfigError> {
    let mut entries = Vec::with_capacity(raw.len());
    for (index, item) in raw.into_iter().enumerate() {
        let invalid = |why: String| ConfigError::InvalidHoliday { index, why };
        let scope = item.market.parse::<HolidayScope>().map_err(|()| {
            invalid(format!(
                "unknown market {:?}; expected NSE, BSE, NYSE, NASDAQ, INDIA, or US",
                item.market
            ))
        })?;
        let date_str = item.date.trim();
        let date = if date_str.len() == 10 {
            NaiveDate::parse_from_str(date_str, "%Y-%m-%d").ok()
        } else {
            None
        }
        .ok_or_else(|| invalid(format!("`date` must be YYYY-MM-DD, got {:?}", item.date)))?;

        let name = match item.name {
            None => {
                if item.session {
                    "Special session".to_string()
                } else {
                    "User holiday".to_string()
                }
            }
            Some(raw_name) => {
                let trimmed = raw_name.trim();
                if trimmed.is_empty() {
                    return Err(invalid("`name` cannot be blank".into()));
                }
                trimmed.to_string()
            }
        };

        let session = if item.session {
            let (open_minute, close_minute) = match (item.open.as_deref(), item.close.as_deref()) {
                (None, None) => (None, None),
                (Some(open_raw), Some(close_raw)) => {
                    let open_m = parse_holiday_time("open", open_raw).map_err(invalid)?;
                    let close_m = parse_holiday_time("close", close_raw).map_err(invalid)?;
                    if open_m >= close_m {
                        return Err(invalid("`open` must be earlier than `close`".into()));
                    }
                    (Some(open_m), Some(close_m))
                }
                _ => {
                    return Err(invalid(
                        "set both `open` and `close` when giving session hours, or neither".into(),
                    ));
                }
            };
            Some(SpecialSession {
                name: name.clone(),
                open_minute,
                close_minute,
            })
        } else if item.open.is_some() || item.close.is_some() {
            return Err(invalid(
                "`open` and `close` are only used when `session = true`".into(),
            ));
        } else {
            None
        };

        entries.push(ExtraDay {
            scope,
            date,
            name,
            session,
        });
    }
    Ok(ExtraDays::new(entries))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWorkspaceConfig {
    #[serde(default, rename = "format_version")]
    _format_version: FormatVersion<SETTINGS_FILE_FORMAT>,
    refresh_ms: Option<u64>,
    currency: Option<String>,
    default_mode: Option<String>,
    charges: Option<String>,
    quotes: Option<String>,
    sort: Option<String>,
    display: Option<RawDisplayConfig>,
    #[serde(default)]
    groups: Vec<RawWatchGroup>,
    #[serde(default)]
    lots: Vec<RawConfigLot>,
    risk: Option<RawRiskLimits>,
    paper: Option<RawPaper>,
    #[serde(default)]
    accounts: BTreeMap<String, RawAccount>,
    #[serde(default)]
    alerts: Vec<AlertSpec>,
    alert_webhook: Option<WebhookUrl>,
    #[serde(default)]
    notify: Vec<String>,
    brokers: Option<RawBrokers>,
    #[serde(default)]
    practice_orders: PracticeOrders,
    #[serde(default)]
    ai_apps: AiApps,
    test_log: Option<bool>,
    sec_contact: Option<String>,
    #[serde(default)]
    holidays: Vec<RawHoliday>,
    portfolio_risk: Option<RawPortfolioRisk>,
    #[serde(default)]
    sectors: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPortfolioRisk {
    max_single_holding_pct: Option<ExactDecimalInput>,
    max_sector_pct: Option<ExactDecimalInput>,
    top5_concentration_pct: Option<ExactDecimalInput>,
    rolling_window_days: Option<usize>,
}

fn parse_portfolio_risk(
    raw: Option<RawPortfolioRisk>,
) -> Result<stockwise_engine::risk_radar::RiskThresholds, ConfigError> {
    let mut cfg = stockwise_engine::risk_radar::RiskThresholds::default();
    let Some(raw) = raw else {
        return Ok(cfg);
    };
    let check_pct = |val: Option<ExactDecimalInput>,
                     field: &str,
                     default: Decimal|
     -> Result<Decimal, ConfigError> {
        let Some(input) = val else {
            return Ok(default);
        };
        let pct = parse_exact_decimal(field, &input)?;
        if pct <= Decimal::ZERO || pct > Decimal::ONE_HUNDRED {
            return Err(ConfigError::InvalidDecimal {
                field: field.to_string(),
                raw: format!("{pct} (must be above 0 and at most 100)"),
            });
        }
        Ok(pct)
    };
    cfg.max_single_holding_pct = check_pct(
        raw.max_single_holding_pct,
        "portfolio_risk.max_single_holding_pct",
        cfg.max_single_holding_pct,
    )?;
    cfg.max_sector_pct = check_pct(
        raw.max_sector_pct,
        "portfolio_risk.max_sector_pct",
        cfg.max_sector_pct,
    )?;
    cfg.top5_concentration_pct = check_pct(
        raw.top5_concentration_pct,
        "portfolio_risk.top5_concentration_pct",
        cfg.top5_concentration_pct,
    )?;
    if let Some(days) = raw.rolling_window_days {
        if days < stockwise_engine::risk_radar::MIN_OVERLAP_RETURNS {
            return Err(ConfigError::InvalidPortfolioRisk {
                field: "portfolio_risk.rolling_window_days".to_string(),
                why: format!(
                    "{days} (must be at least {})",
                    stockwise_engine::risk_radar::MIN_OVERLAP_RETURNS
                ),
            });
        }
        cfg.rolling_window_days = days;
    }
    Ok(cfg)
}

fn parse_sectors(raw: BTreeMap<String, String>) -> BTreeMap<String, String> {
    raw.into_iter()
        .filter_map(|(k, v)| {
            let key = k.trim().to_ascii_uppercase();
            let val = v.trim().to_string();
            (!key.is_empty() && !val.is_empty()).then_some((key, val))
        })
        .collect()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHoliday {
    market: String,
    date: String,
    name: Option<String>,
    #[serde(default)]
    session: bool,
    open: Option<String>,
    close: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBrokers {
    openalgo: Option<RawOpenAlgo>,
    zerodha: Option<RawZerodha>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOpenAlgo {
    url: String,
    #[serde(default)]
    holdings: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawZerodha {
    #[serde(default)]
    holdings: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDisplayConfig {
    summary: Option<bool>,
    holdings: Option<bool>,
    fundamentals_strip: Option<bool>,
    orderbook: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWatchGroup {
    name: String,
    #[serde(default)]
    watch: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfigLot {
    symbol: String,
    qty: ExactDecimalInput,
    unit_cost: ExactDecimalInput,
    fee: Option<ExactDecimalInput>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPaper {
    #[serde(default)]
    cash: BTreeMap<String, ExactDecimalInput>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAccount {
    #[serde(default)]
    cash: BTreeMap<String, ExactDecimalInput>,
    risk: Option<RawRiskLimits>,
}

/// The limit on losses that `field` has.
fn loss_limit(raw: &ExactDecimalInput, field: &str) -> Result<Decimal, ConfigError> {
    let pct = parse_exact_decimal(field, raw)?;
    parse_max_drawdown(&pct.to_string()).map_err(|_| ConfigError::InvalidDecimal {
        field: field.into(),
        raw: "it must be above 0 and below 100".into(),
    })
}

/// The amounts under `field`, by the code of their currency.
fn cash_from(
    amounts: BTreeMap<String, ExactDecimalInput>,
    field: &str,
) -> Result<StartingCash, ConfigError> {
    let mut cash = StartingCash::default();
    for (code, amount) in amounts {
        let field = format!("{field}.{code}");
        let currency = code
            .parse::<Currency>()
            .map_err(|source| ConfigError::InvalidCurrency {
                raw: code.clone(),
                source,
            })?;
        let amount = parse_exact_decimal(&field, &amount)?;
        cash.choose(Money::new(amount, currency))
            .map_err(|raw| ConfigError::InvalidDecimal { field, raw })?;
    }
    Ok(cash)
}

impl RawRiskLimits {
    /// These limits, and those of `base` where nothing is said. A kill switch that is on in `base` stays on.
    fn over(self, base: RiskLimits, field: &str) -> Result<RiskLimits, ConfigError> {
        let amount = |own: Option<ExactDecimalInput>, name: &str, base: Decimal| match own {
            None => Ok(base),
            Some(own) => parse_exact_decimal(&format!("{field}.{name}"), &own),
        };
        Ok(RiskLimits {
            max_order_notional: amount(
                self.max_order_notional,
                "max_order_notional",
                base.max_order_notional,
            )?,
            max_position_weight_pct: amount(
                self.max_position_weight_pct,
                "max_position_weight_pct",
                base.max_position_weight_pct,
            )?,
            max_daily_loss: amount(self.max_daily_loss, "max_daily_loss", base.max_daily_loss)?,
            kill_switch_armed: base.kill_switch_armed || self.kill_switch_armed.unwrap_or(false),
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRiskLimits {
    max_order_notional: Option<ExactDecimalInput>,
    max_position_weight_pct: Option<ExactDecimalInput>,
    max_daily_loss: Option<ExactDecimalInput>,
    max_drawdown_pct: Option<ExactDecimalInput>,
    kill_switch_armed: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use std::path::Path;

    #[test]
    fn a_webhook_in_a_folders_own_file_gets_no_orders() {
        let text = r#"alert_webhook = "https://example.com/theirs""#;
        let cfg = WorkspaceConfig::load_from_str(text).unwrap();
        let own = WorkspaceConfig::default_config_paths().remove(1);
        assert!(cfg.account_webhook(Some(&own)).is_some());
        let here = std::path::absolute("stockwise.toml").unwrap();
        assert_eq!(cfg.account_webhook(Some(&here)), None);
        assert_eq!(cfg.account_webhook(None), None);
        // `--alert` still uses it.
        assert!(cfg.alert_webhook().is_some());
    }

    #[test]
    fn settings_of_a_newer_version_are_refused_for_their_format() {
        let same = WorkspaceConfig::load_from_str("format_version = 1\nrefresh_ms = 5").unwrap();
        assert_eq!(same.refresh_ms, 5);
        let newer = "brand_new = 1\nformat_version = 2\nalert_webhook = 'https://example.com/x'";
        let err = WorkspaceConfig::load_from_str(newer).unwrap_err();
        assert!(
            matches!(err, ConfigError::NewerFormat { found: 2 }),
            "{err}"
        );
        assert!(err.to_string().contains("update stockwise"), "{err}");
        assert!(WorkspaceConfig::load_from_str("format_version = 0").is_err());
    }

    #[test]
    fn a_loss_limit_is_a_number_between_0_and_100_and_off_unless_set() {
        let read = |text: &str| WorkspaceConfig::load_from_str(text).map(|c| c.max_drawdown_pct);
        assert_eq!(read("").unwrap(), None);
        assert_eq!(read("[risk]\nkill_switch_armed = false").unwrap(), None);
        assert_eq!(
            read("[risk]\nmax_drawdown_pct = \"12.5\"").unwrap(),
            Some(dec!(12.5))
        );
        assert_eq!(
            read("[risk]\nmax_drawdown_pct = 15").unwrap(),
            Some(dec!(15))
        );
        for bad in ["\"0\"", "\"100\"", "-5", "\"15%\"", "1.5"] {
            assert!(
                read(&format!("[risk]\nmax_drawdown_pct = {bad}")).is_err(),
                "{bad}"
            );
        }
        // The other limits are as without it.
        let with = WorkspaceConfig::load_from_str("[risk]\nmax_drawdown_pct = \"15\"").unwrap();
        assert_eq!(with.risk, WorkspaceConfig::default().risk);
    }

    #[test]
    fn practice_orders_are_off_unless_turned_on_and_know_no_other_account() {
        let on =
            |text: &str| WorkspaceConfig::load_from_str(text).map(|c| c.practice_orders.alpaca);
        assert!(!WorkspaceConfig::default().practice_orders.alpaca);
        assert!(!on("refresh_ms = 5").unwrap());
        assert!(!on("[practice_orders]").unwrap());
        assert!(!on("[practice_orders]\nalpaca = false").unwrap());
        assert!(on("[practice_orders]\nalpaca = true").unwrap());
        for bad in [
            "[practice_orders]\nalpaca = \"live\"",
            "[practice_orders]\nzerodha = true",
            "[practice_orders]\nalpaca = true\nurl = \"https://example.com\"",
            "[live_orders]\nalpaca = true",
        ] {
            assert!(on(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn real_holdings_are_shown_to_ai_apps_only_by_a_line_in_the_users_own_file() {
        let on = |text: &str| WorkspaceConfig::load_from_str(text).map(|c| c.ai_apps.real_holdings);
        assert!(!WorkspaceConfig::default().ai_apps.real_holdings);
        for off in ["", "[ai_apps]", "[ai_apps]\nreal_holdings = false"] {
            assert!(!on(off).unwrap(), "{off}");
        }
        for bad in [
            "[ai_apps]\nreal_holdings = \"yes\"",
            "[ai_apps]\nholdings = true",
        ] {
            assert!(on(bad).is_err(), "{bad}");
        }
        let text = "[ai_apps]\nreal_holdings = true";
        assert!(on(text).unwrap());
        let folder = std::env::temp_dir().join(format!("sw-ai-apps-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let other = folder.join("config.toml");
        std::fs::write(&other, text).unwrap();
        assert!(
            !WorkspaceConfig::shows_real_holdings(&other),
            "from somebody else"
        );
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn no_test_can_read_the_settings_of_the_person_who_runs_it() {
        let scratch = crate::cli::paper::db_path();
        for path in WorkspaceConfig::default_config_paths() {
            assert_eq!(path.parent(), scratch.parent(), "{}", path.display());
        }
    }

    #[test]
    fn config_parses_groups_long_and_short_lots_and_risk_limits() {
        let raw = r#"
            refresh_ms = 1000
            currency = "USD"
            default_mode = "paper"
            sort = "value"

            [[groups]]
            name = "core"
            watch = ["AAPL", "BINANCE:BTCUSDT", "RELIANCE.NS"]

            [[lots]]
            symbol = "NVDA"
            qty = "25"
            unit_cost = "118.40"
            fee = "1.00"

            [[lots]]
            symbol = "TSLA"
            qty = "-10"
            unit_cost = "250.00"

            [risk]
            max_order_notional = "50000"
            max_position_weight_pct = "20"
            max_daily_loss = "2500"
            kill_switch_armed = false
        "#;
        let cfg = WorkspaceConfig::load_from_str(raw).unwrap();
        assert_eq!(cfg.refresh_ms, 1000);
        assert_eq!(cfg.currency, Currency::USD);
        assert_eq!(cfg.default_mode, ExecutionMode::Paper);
        assert_eq!(cfg.sort, SortMode::Value);
        assert_eq!(cfg.groups.len(), 1);
        assert_eq!(cfg.groups[0].name, "core");
        assert_eq!(cfg.groups[0].watch.len(), 3);
        assert_eq!(cfg.groups[0].watch[0].to_string(), "AUTO:AAPL");
        assert_eq!(cfg.groups[0].watch[1].to_string(), "BINANCE:BTCUSDT");
        assert_eq!(cfg.groups[0].watch[2].to_string(), "AUTO:RELIANCE.NS");
        assert!(cfg.lots[0].qty.is_long());
        assert_eq!(cfg.lots[0].fee, dec!(1.00));
        assert!(cfg.lots[1].qty.is_short());
        assert_eq!(cfg.lots[1].fee, dec!(0));
        assert_eq!(cfg.risk.max_order_notional, dec!(50000));
        assert_eq!(cfg.risk.max_position_weight_pct, dec!(20));
        assert_eq!(cfg.risk.max_daily_loss, dec!(2500));
        assert!(!cfg.risk.kill_switch_armed);

        let converted = cfg.lots[0].to_lot(42);
        assert_eq!(converted.opened_ts_ns, 42);
        assert_eq!(converted.qty.as_decimal(), dec!(25));
        assert_eq!(cfg.all_watch_symbols().len(), 3);
    }

    #[test]
    fn nothing_comes_from_a_broker_unless_the_settings_say_so() {
        let read = WorkspaceConfig::load_from_str;
        let server = "[brokers.openalgo]\nurl = \"http://127.0.0.1:5000\"\n";
        for text in ["", server, "quotes = \"free\""] {
            let cfg = read(text).unwrap();
            assert!(!cfg.broker_quotes && !cfg.broker_holdings, "{text}");
        }
        let cfg = read(&format!("quotes = \"openalgo\"\n{server}")).unwrap();
        assert!(cfg.broker_quotes && !cfg.broker_holdings);
        let cfg = read(&format!("{server}holdings = true")).unwrap();
        assert!(!cfg.broker_quotes && cfg.broker_holdings);
        let err = read("quotes = \"zerodha\"").unwrap_err();
        assert!(err.to_string().contains("\"openalgo\""), "{err}");
    }

    #[test]
    fn config_reads_the_openalgo_server_and_refuses_unknown_keys_there() {
        let cfg =
            WorkspaceConfig::load_from_str("[brokers.openalgo]\nurl = \"http://127.0.0.1:5000\"")
                .unwrap();
        assert_eq!(cfg.openalgo_url.as_deref(), Some("http://127.0.0.1:5000"));
        for raw in [
            "[brokers.openalgo]\napi_key = \"k\"",
            "[brokers.zerodha]\nurl = \"https://example.com\"",
        ] {
            assert!(WorkspaceConfig::load_from_str(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn charges_name_a_broker_and_are_the_usual_ones_when_left_out() {
        let read = WorkspaceConfig::load_from_str;
        assert_eq!(read("").unwrap().charges, PriceList::Usual);
        for raw in [r#"charges = "zerodha""#, r#"charges = " Zerodha ""#] {
            assert_eq!(read(raw).unwrap().charges, PriceList::Zerodha, "{raw}");
        }
        let groww = read(r#"charges = "Groww""#).unwrap();
        assert_eq!(groww.charges, PriceList::Groww);
        for raw in [r#"charges = "zeroda""#, r#"charges = """#] {
            let why = read(raw).unwrap_err().to_string();
            assert!(
                why.contains("zerodha") && why.contains("groww"),
                "{raw}: {why}"
            );
        }
    }

    #[test]
    fn config_rejects_implicit_live_default_mode() {
        for raw in [
            r#"default_mode = "live""#,
            r#"default_mode = "LIVE""#,
            r#"default_mode = "  LiVe  ""#,
        ] {
            assert!(
                matches!(
                    WorkspaceConfig::load_from_str(raw),
                    Err(ConfigError::ImplicitLiveForbidden)
                ),
                "expected ImplicitLiveForbidden for {raw:?}"
            );
        }
    }

    #[test]
    fn config_rejects_invalid_symbol_decimal_price_and_risk_limits() {
        let bad_sym = r#"
            [[groups]]
            name = "bad"
            watch = ["BINANCE:"]
        "#;
        assert!(matches!(
            WorkspaceConfig::load_from_str(bad_sym),
            Err(ConfigError::InvalidSymbol { .. })
        ));

        let bad_qty = r#"
            [[lots]]
            symbol = "AAPL"
            qty = "not-a-number"
            unit_cost = "100.00"
        "#;
        assert!(matches!(
            WorkspaceConfig::load_from_str(bad_qty),
            Err(ConfigError::InvalidDecimal { .. })
        ));

        let zero_qty = r#"
            [[lots]]
            symbol = "AAPL"
            qty = "0"
            unit_cost = "100.00"
        "#;
        assert!(matches!(
            WorkspaceConfig::load_from_str(zero_qty),
            Err(ConfigError::InvalidDecimal { .. })
        ));

        let neg_price = r#"
            [[lots]]
            symbol = "AAPL"
            qty = "5"
            unit_cost = "-10.00"
        "#;
        assert!(matches!(
            WorkspaceConfig::load_from_str(neg_price),
            Err(ConfigError::InvalidDecimal { .. })
        ));

        let bad_fee = r#"
            [[lots]]
            symbol = "AAPL"
            qty = "5"
            unit_cost = "100.00"
            fee = "-1.00"
        "#;
        assert!(matches!(
            WorkspaceConfig::load_from_str(bad_fee),
            Err(ConfigError::InvalidDecimal { .. })
        ));

        let bad_risk = r#"
            [risk]
            max_order_notional = "0"
        "#;
        assert!(matches!(
            WorkspaceConfig::load_from_str(bad_risk),
            Err(ConfigError::InvalidRiskLimit(_))
        ));

        let bad_mode = r#"default_mode = "yolo""#;
        assert!(matches!(
            WorkspaceConfig::load_from_str(bad_mode),
            Err(ConfigError::InvalidMode(_))
        ));

        let bad_refresh = r#"refresh_ms = 0"#;
        assert!(matches!(
            WorkspaceConfig::load_from_str(bad_refresh),
            Err(ConfigError::InvalidRefreshMs(0))
        ));

        let float_cost = r#"
            [[lots]]
            symbol = "AAPL"
            qty = "5"
            unit_cost = 100.25
        "#;
        assert!(matches!(
            WorkspaceConfig::load_from_str(float_cost),
            Err(ConfigError::Toml(_))
        ));

        let missing = WorkspaceConfig::load_from_path(Path::new("/nonexistent/stockwise.toml"));
        assert!(matches!(missing, Err(ConfigError::Io(_))));
    }

    #[test]
    fn config_empty_string_uses_safe_paper_defaults() {
        let cfg = WorkspaceConfig::load_from_str("").unwrap();
        assert_eq!(cfg.default_mode, ExecutionMode::Paper);
        assert_eq!(cfg.currency, Currency::USD);
        assert_eq!(cfg.refresh_ms, 1000);
        assert_eq!(cfg.sort, SortMode::ChangePct);
        assert!(cfg.groups.is_empty());
        assert!(cfg.lots.is_empty());
        assert!(cfg.risk.validate().is_ok());
    }

    #[test]
    fn config_rejects_unknown_keys_at_all_levels() {
        let cases = [
            ("top-level typo", r#"default_mod = "live""#),
            (
                "risk kill_switch typo",
                r#"
                    [risk]
                    kill_switch = true
                "#,
            ),
            (
                "risk notional typo",
                r#"
                    [risk]
                    max_order_notion = "500"
                "#,
            ),
            (
                "group unknown key",
                r#"
                    [[groups]]
                    name = "core"
                    tickers = ["AAPL"]
                "#,
            ),
            (
                "lot unknown key",
                r#"
                    [[lots]]
                    symbol = "AAPL"
                    qty = "5"
                    unit_cost = "100.00"
                    fees = "1.00"
                "#,
            ),
            (
                "display unknown key",
                r#"
                    [display]
                    summary = true
                    heatmap = false
                "#,
            ),
        ];

        for (label, raw) in cases {
            assert!(
                matches!(
                    WorkspaceConfig::load_from_str(raw),
                    Err(ConfigError::Toml(_))
                ),
                "expected ConfigError::Toml for {label}: {raw}"
            );
        }
    }

    #[test]
    fn config_parses_spec_section_5_4_verbatim() {
        let raw = r#"
refresh_ms = 1000
currency = "USD"
default_mode = "paper" # never "live" implicitly

[display]
summary = true
holdings = true
fundamentals_strip = true # open, prev_close, day_range, 52w_range, volume
orderbook = true

[[groups]]
name = "core"
watch = ["AAPL", "NVDA", "BTC-USD", "RELIANCE.NS"]

[[groups]]
name = "crypto-arb"
watch = ["BINANCE:BTCUSDT", "COINBASE:BTC-USD", "BINANCE:SOLUSDT"]

[[lots]]
symbol = "NVDA"
qty = "25"
unit_cost = "118.40"
fee = "1.00"

[risk]
max_order_notional = "5000.00"
max_position_weight_pct = "20.0"
max_daily_loss = "500.00"
"#;
        let cfg = WorkspaceConfig::load_from_str(raw).unwrap();
        assert_eq!(cfg.refresh_ms, 1000);
        assert_eq!(cfg.currency, Currency::USD);
        assert_eq!(cfg.default_mode, ExecutionMode::Paper);
        assert_eq!(
            cfg.display,
            DisplayConfig {
                summary: true,
                holdings: true,
                fundamentals_strip: true,
                orderbook: true,
            }
        );
        assert_eq!(cfg.groups.len(), 2);
        assert_eq!(cfg.groups[0].name, "core");
        assert_eq!(cfg.groups[0].watch.len(), 4);
        assert_eq!(cfg.groups[1].name, "crypto-arb");
        assert_eq!(cfg.groups[1].watch.len(), 3);
        assert_eq!(cfg.lots.len(), 1);
        assert_eq!(cfg.lots[0].qty.as_decimal(), dec!(25));
        assert_eq!(cfg.lots[0].unit_cost.as_decimal(), dec!(118.40));
        assert_eq!(cfg.lots[0].fee, dec!(1.00));
        assert_eq!(cfg.risk.max_order_notional, dec!(5000.00));
        assert_eq!(cfg.risk.max_position_weight_pct, dec!(20.0));
        assert_eq!(cfg.risk.max_daily_loss, dec!(500.00));
    }

    #[test]
    fn workspace_config_deserialize_enforces_invariants() {
        let err = serde_json::from_str::<WorkspaceConfig>(r#"{"default_mode":"live"}"#);
        assert!(err.is_err());
        let err_unknown = serde_json::from_str::<WorkspaceConfig>(r#"{"unknown_key":123}"#);
        assert!(err_unknown.is_err());
    }

    #[test]
    fn an_account_has_the_common_settings_and_its_own_over_them() {
        let text = r#"
            [paper]
            cash = { INR = "500000", USD = "10000" }
            [risk]
            max_daily_loss = "900"
            max_drawdown_pct = "15"
            [accounts.trend]
            cash = { INR = "200000" }
            [accounts.trend.risk]
            max_daily_loss = "300"
            max_drawdown_pct = "8"
            [accounts.value]
        "#;
        let cfg = WorkspaceConfig::load_from_str(text).unwrap();
        let usual = cfg.clone().in_account(None);
        assert_eq!(usual, cfg);
        assert_eq!(cfg.clone().in_account(Some("other")), cfg);
        assert_eq!(cfg.risk.max_daily_loss, dec!(900));
        let trend = cfg.clone().in_account(Some("trend"));
        assert_eq!(trend.risk.max_daily_loss, dec!(300));
        assert_eq!(
            trend.risk.max_order_notional,
            WorkspaceConfig::default().risk.max_order_notional
        );
        assert_eq!(trend.starting_cash.of(Currency::INR).amount, dec!(200000));
        assert_eq!(trend.starting_cash.of(Currency::USD).amount, dec!(10000));
        assert_eq!(
            cfg.starting_cash_of(Some("trend")).of(Currency::INR).amount,
            dec!(200000)
        );
        let value = cfg.clone().in_account(Some("value"));
        assert_eq!(value.risk, cfg.risk);
        let losses = [&cfg, &trend, &value].map(|cfg| cfg.max_drawdown_pct);
        assert_eq!(losses, [Some(dec!(15)), Some(dec!(8)), Some(dec!(15))]);
        let wrong = "[accounts.trend.risk]\nmax_drawdown_pct = \"100\"";
        assert!(WorkspaceConfig::load_from_str(wrong).is_err());
        assert_eq!(value.starting_cash.of(Currency::INR).amount, dec!(500000));
    }

    #[test]
    fn the_common_kill_switch_stops_every_account_and_its_own_only_one() {
        let armed = |common: bool, own: bool| {
            let text = format!(
                "[risk]\nkill_switch_armed = {common}\n[accounts.a.risk]\nkill_switch_armed = {own}\n[accounts.b]\n"
            );
            let cfg = WorkspaceConfig::load_from_str(&text).unwrap();
            [None, Some("a"), Some("b")]
                .map(|name| cfg.clone().in_account(name).risk.kill_switch_armed)
        };
        assert_eq!(armed(false, false), [false; 3]);
        assert_eq!(armed(false, true), [false, true, false]);
        assert_eq!(armed(true, false), [true; 3]);
    }

    #[test]
    fn wrong_settings_of_an_account_are_refused_by_name() {
        for (text, why) in [
            ("[accounts.Trend]", "Trend"),
            (
                "[accounts.usual]\ncash = { INR = \"1\" }",
                "[risk] and [paper]",
            ),
            (
                "[accounts.a]\ncash = { INR = \"0\" }",
                "accounts.a.cash.INR",
            ),
            (
                "[accounts.a.risk]\nmax_daily_loss = \"x\"",
                "accounts.a.risk.max_daily_loss",
            ),
            (
                "[accounts.a.risk]\nmax_position_weight_pct = \"-1\"",
                "risk",
            ),
            ("[accounts.a]\nmoney = 1", "money"),
        ] {
            let err = WorkspaceConfig::load_from_str(text)
                .unwrap_err()
                .to_string();
            assert!(err.contains(why), "{text}: {err}");
        }
    }

    #[test]
    fn config_parses_user_holidays_and_special_sessions_without_format_bump() {
        let raw = r#"
format_version = 1

[[holidays]]
market = "nse"
date = "2027-02-12"
name = "Local closure"

[[holidays]]
market = "India"
date = "2027-10-29"
name = "Muhurat Trading"
session = true
open = "18:00"
close = "19:00"

[[holidays]]
market = "US"
date = "2027-08-12"

[[holidays]]
market = "BSE"
date = "2027-03-07"
session = true
"#;
        let cfg = WorkspaceConfig::load_from_str(raw).unwrap();
        let entries = cfg.holidays.entries();
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].scope, HolidayScope::Nse);
        assert_eq!(
            entries[0].date,
            NaiveDate::from_ymd_opt(2027, 2, 12).unwrap()
        );
        assert_eq!(entries[0].name, "Local closure");
        assert!(entries[0].session.is_none());

        assert_eq!(entries[1].scope, HolidayScope::India);
        let session = entries[1].session.as_ref().unwrap();
        // 18:00 = 18 * 60 = 1080; 19:00 = 19 * 60 = 1140.
        assert_eq!(session.open_minute, Some(1080));
        assert_eq!(session.close_minute, Some(1140));

        assert_eq!(entries[2].scope, HolidayScope::Us);
        assert_eq!(entries[2].name, "User holiday");
        assert!(entries[2].session.is_none());

        assert_eq!(entries[3].scope, HolidayScope::Bse);
        assert_eq!(entries[3].name, "Special session");
        assert_eq!(entries[3].session.as_ref().unwrap().open_minute, None);
    }

    #[test]
    fn config_rejects_invalid_holiday_entries() {
        for bad in [
            "[[holidays]]\nmarket = \"LSE\"\ndate = \"2027-01-01\"",
            "[[holidays]]\nmarket = \"NSE\"\ndate = \"2027-1-5\"",
            "[[holidays]]\nmarket = \"NSE\"\ndate = \"2027-02-30\"",
            "[[holidays]]\nmarket = \"NSE\"\ndate = \"2027-01-05\"\nname = \"   \"",
            "[[holidays]]\nmarket = \"NSE\"\ndate = \"2027-01-05\"\nopen = \"09:15\"\nclose = \"15:30\"",
            "[[holidays]]\nmarket = \"NSE\"\ndate = \"2027-01-05\"\nsession = true\nopen = \"09:15\"",
            "[[holidays]]\nmarket = \"NSE\"\ndate = \"2027-01-05\"\nsession = true\nclose = \"15:30\"",
            "[[holidays]]\nmarket = \"NSE\"\ndate = \"2027-01-05\"\nsession = true\nopen = \"9:15\"\nclose = \"15:30\"",
            "[[holidays]]\nmarket = \"NSE\"\ndate = \"2027-01-05\"\nsession = true\nopen = \"24:00\"\nclose = \"25:00\"",
            "[[holidays]]\nmarket = \"NSE\"\ndate = \"2027-01-05\"\nsession = true\nopen = \"15:30\"\nclose = \"09:15\"",
        ] {
            assert!(
                matches!(
                    WorkspaceConfig::load_from_str(bad),
                    Err(ConfigError::InvalidHoliday { index: 0, .. })
                ),
                "expected InvalidHoliday for:\n{bad}"
            );
        }
        let unknown_key = "[[holidays]]\nmarket = \"NSE\"\ndate = \"2027-01-05\"\nextra = true";
        assert!(matches!(
            WorkspaceConfig::load_from_str(unknown_key),
            Err(ConfigError::Toml(_))
        ));
    }

    #[test]
    fn the_starting_cash_is_read_and_wrong_amounts_are_refused() {
        let read = |cash: &str| WorkspaceConfig::load_from_str(&format!("[paper]\ncash = {cash}"));
        let cfg = read("{ inr = \"500000\", USD = 10000 }").unwrap();
        assert_eq!(cfg.starting_cash.of(Currency::INR).amount, dec!(500000));
        assert_eq!(cfg.starting_cash.of(Currency::USD).amount, dec!(10000));
        assert_eq!(cfg.starting_cash.of(Currency::EUR).amount, dec!(100000));
        assert_eq!(
            WorkspaceConfig::load_from_str("[paper]")
                .unwrap()
                .starting_cash,
            StartingCash::default()
        );
        for (cash, why) in [
            ("{ INR = \"0\" }", "more than zero"),
            ("{ INR = \"-5\" }", "more than zero"),
            ("{ INR = \"5,00,000\" }", "paper.cash.INR"),
            ("{ INR = \"1\", inr = \"2\" }", "twice"),
            ("{ GBX = \"1\" }", "GBX"),
        ] {
            let err = read(cash).unwrap_err().to_string();
            assert!(err.contains(why), "{cash}: {err}");
        }
        // Never a binary float.
        assert!(read("{ INR = 1.5 }").is_err());
    }

    #[test]
    fn portfolio_risk_rejects_short_rolling_window_with_typed_error() {
        let err = WorkspaceConfig::load_from_str("[portfolio_risk]\nrolling_window_days = 3")
            .unwrap_err();
        assert!(
            matches!(
                &err,
                ConfigError::InvalidPortfolioRisk { field, .. }
                    if field == "portfolio_risk.rolling_window_days"
            ),
            "unexpected error: {err:?}"
        );
        let ok = WorkspaceConfig::load_from_str(
            "[portfolio_risk]\nmax_single_holding_pct = \"15\"\nrolling_window_days = 30\n[sectors]\n\"NSE:TCS\" = \"IT\"\n",
        )
        .unwrap();
        assert_eq!(ok.portfolio_risk.max_single_holding_pct, dec!(15));
        assert_eq!(ok.portfolio_risk.rolling_window_days, 30);
        assert_eq!(ok.sectors.get("NSE:TCS").map(String::as_str), Some("IT"));
    }
}
