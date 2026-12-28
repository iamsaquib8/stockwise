//! Things a user may want to be told: orders, risk limits, connections. The engine and the feeds
//! report them and whoever listens delivers them. Without a listener nothing happens.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

/// What happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    OrderFilled,
    OrderPartlyFilled,
    OrderRefused,
    OrderCancelled,
    /// Refused by a risk limit.
    OrderBlocked,
    DailyLoss,
    /// A strategy has lost so much since its best day that it buys no more.
    StrategyStopped,
    KillSwitch,
    ConnectionLost,
    ConnectionBack,
    /// One symbol has no prices while its feed answers for others.
    SymbolLost,
    SymbolBack,
    /// `run --once` ended with an error.
    RunFailed,
    /// `run --once` came too late for a day.
    RunMissed,
    /// `signal check --tell-changes` found something to tell.
    SignalsChanged,
    /// A price or a trigger the user asked for.
    Alert,
    /// `alert test`.
    Test,
}

impl Kind {
    /// The name in a webhook's `event` field.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::OrderFilled => "order_filled",
            Self::OrderPartlyFilled => "order_partly_filled",
            Self::OrderRefused => "order_refused",
            Self::OrderCancelled => "order_cancelled",
            Self::OrderBlocked => "order_blocked",
            Self::DailyLoss => "daily_loss_limit",
            Self::StrategyStopped => "strategy_stopped",
            Self::KillSwitch => "kill_switch",
            Self::ConnectionLost => "connection_lost",
            Self::ConnectionBack => "connection_back",
            Self::SymbolLost => "price_lost",
            Self::SymbolBack => "price_back",
            Self::RunFailed => "run_failed",
            Self::RunMissed => "run_missed",
            Self::SignalsChanged => "signals_changed",
            Self::Alert => "alert",
            Self::Test => "test",
        }
    }

    /// Whether it happened in one paper account.
    #[must_use]
    pub const fn is_about_an_account(self) -> bool {
        match self {
            Self::OrderFilled
            | Self::OrderPartlyFilled
            | Self::OrderRefused
            | Self::OrderCancelled
            | Self::OrderBlocked
            | Self::DailyLoss
            | Self::KillSwitch
            | Self::RunFailed
            | Self::RunMissed
            | Self::StrategyStopped => true,
            Self::ConnectionLost
            | Self::ConnectionBack
            | Self::SymbolLost
            | Self::SymbolBack
            | Self::SignalsChanged
            | Self::Alert
            | Self::Test => false,
        }
    }
}

/// One thing that happened, told once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub kind: Kind,
    /// The symbol, venue or currency it is about.
    pub subject: String,
    /// A sentence for a person.
    pub message: String,
    /// The same in parts. Never an account number or a balance.
    pub fields: Vec<(&'static str, Value)>,
    /// When it happened, which may be well before it is delivered.
    pub at: SystemTime,
}

impl Notice {
    #[must_use]
    pub fn new(kind: Kind, subject: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind,
            subject: subject.into(),
            message: message.into(),
            fields: Vec::new(),
            at: SystemTime::now(),
        }
    }

    #[must_use]
    pub fn with(mut self, name: &'static str, value: impl Into<Value>) -> Self {
        self.fields.push((name, value.into()));
        self
    }

    /// Say which paper account it is about, when that is not the usual one.
    #[must_use]
    pub fn of_account(mut self, name: &str) -> Self {
        self.message = format!("[{name}] {}", self.message);
        self.with("account", name)
    }

    /// The field `name`, if there is one.
    #[must_use]
    pub fn field(&self, name: &str) -> Option<&str> {
        let found = self.fields.iter().find(|(n, _)| *n == name);
        found.and_then(|(_, v)| v.as_str())
    }
}

/// Takes each notice. It must return at once: it is called while trading.
pub type Listener = Box<dyn Fn(Notice) + Send + Sync>;

static LISTENER: OnceLock<Listener> = OnceLock::new();
static ACCOUNTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
/// `Some` while warnings are kept for a full-screen program instead of printed.
static HELD: Mutex<Option<Vec<String>>> = Mutex::new(None);

/// Listen for the rest of the process. Only the first listener counts.
pub fn listen(listener: Listener) {
    let _ = LISTENER.set(listener);
}

pub fn send(notice: Notice) {
    if let Some(listener) = LISTENER.get() {
        listener(notice);
    }
}

/// Tell about the orders of the paper account at `path`. Copies made to preview an order are at
/// other paths, so they say nothing.
pub fn watch_account(path: &Path) {
    let mut accounts = ACCOUNTS.lock().unwrap_or_else(|e| e.into_inner());
    accounts.push(path.to_path_buf());
}

#[must_use]
pub fn is_watched(path: &Path) -> bool {
    let accounts = ACCOUNTS.lock().unwrap_or_else(|e| e.into_inner());
    accounts.iter().any(|a| a == path)
}

/// Print a warning, or keep it while [`hold_warnings`] is on.
pub fn warn(text: String) {
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    match held.as_mut() {
        Some(list) => list.push(text),
        None => eprintln!("{text}"),
    }
}

/// Keep warnings for [`take_warnings`]: printing would spoil a full screen.
pub fn hold_warnings(hold: bool) {
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    match (hold, held.take()) {
        (true, list) => *held = Some(list.unwrap_or_default()),
        (false, list) => list.into_iter().flatten().for_each(|w| eprintln!("{w}")),
    }
}

#[must_use]
pub fn take_warnings() -> Vec<String> {
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    held.as_mut().map(std::mem::take).unwrap_or_default()
}
