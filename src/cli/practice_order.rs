//! `order confirm`: a person sends an order that an AI app prepared to their Alpaca practice account.
//!
//! [`place_practice_order`] is the only function of StockWise that makes a broker's account trade.
//! That account has no real money: [`AlpacaVenue`] knows no other address.
//!
//! An AI app never learns the code, because it is made up here after the order is shown, and is kept
//! nowhere. An AI that can also run programs as the same user is another matter: it can start this
//! command in a terminal of its own and read the code. Nothing here can tell it from a person.

use super::OutputFormat;
use super::config::WorkspaceConfig;
use super::error::{CliError, bail_invalid, bail_rejected};
use super::risk::RiskSource;
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::path::Path;
use stockwise_engine::benchmark::group_thousands;
use stockwise_engine::{EngineError, LiveBackplane, LiveConfirmation, LiveOrderRouter};
use stockwise_mcp::staged::{Fate, StagedOrder, Store};
use stockwise_types::{
    Currency, ExecutionEvent, InstrumentId, Money, OrderIntent, OrderType, Position, Price, Qty,
    RiskLimits, Side, Tick, TimeInForce,
};
use stockwise_venues::history::now_ns;
use stockwise_venues::{
    AccountOrder, AccountState, AlpacaCredentials, AlpacaVenue, ExecutionVenue, KeylessRouter,
    MarketFeed, OsKeyring, VenueError, load_credentials,
};

/// Without letters and digits that look alike.
const CODE_LETTERS: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
const CODE_LENGTH: usize = 6;

/// Variables that AI coding tools set for the programs they start. Leaving one out is easy, so this
/// only stops an AI that means no harm.
const AI_TOOLS: &[&str] = &[
    "AI_AGENT",
    "CLAUDECODE",
    "CLINE_ACTIVE",
    "CODEX_SANDBOX",
    "CODEX_THREAD_ID",
    "CURSOR_AGENT",
    "GEMINI_CLI",
    "OPENCODE",
];

/// The practice account, or a fake one in the tests.
#[async_trait]
trait PracticeAccount: Send + Sync {
    async fn account(&self) -> Result<AccountState, VenueError>;
    async fn submit(&self, intent: &OrderIntent) -> Result<ExecutionEvent, VenueError>;
}

#[async_trait]
impl PracticeAccount for AlpacaVenue {
    async fn account(&self) -> Result<AccountState, VenueError> {
        AlpacaVenue::account(self).await
    }

    async fn submit(&self, intent: &OrderIntent) -> Result<ExecutionEvent, VenueError> {
        ExecutionVenue::submit(self, intent).await
    }
}

/// Whoever sits at the terminal.
trait Person: Send {
    fn tell(&mut self, text: &str);
    /// What they type after seeing `prompt`.
    fn answer(&mut self, prompt: &str) -> Result<String>;
}

/// Where an order goes and what it is judged by.
struct Desk<'a> {
    store: &'a Store,
    account: &'a dyn PracticeAccount,
    feed: &'a dyn MarketFeed,
    /// The risk limits as they are at the moment of the call.
    limits: &'a (dyn Fn() -> Result<RiskLimits, String> + Send + Sync),
    /// Where they come from.
    settings: String,
}

/// The account as it was read once, for one order.
struct Snapshot<'a> {
    account: &'a dyn PracticeAccount,
    state: AccountState,
}

#[async_trait]
impl LiveOrderRouter for Snapshot<'_> {
    fn venue_id(&self) -> &str {
        "alpaca practice account"
    }

    /// A clear refusal is an answer. An error means that nobody knows whether the order arrived.
    async fn submit(&self, intent: &OrderIntent) -> Result<ExecutionEvent, EngineError> {
        match self.account.submit(intent).await {
            Ok(event) => Ok(event),
            Err(VenueError::Rejected { reason, .. }) => Ok(ExecutionEvent::Rejected {
                client_order_id: intent.client_order_id().to_string(),
                reason,
            }),
            Err(e) => Err(EngineError::VenueError(e.to_string())),
        }
    }

    async fn cancel(&self, _: &str, _: &InstrumentId) -> Result<ExecutionEvent, EngineError> {
        Err(EngineError::VenueError("not offered here".into()))
    }

    async fn positions(&self) -> Result<Vec<Position>, EngineError> {
        let held = self.state.holdings.iter();
        Ok(held.map(|h| h.position.clone()).collect())
    }

    async fn balances(&self) -> Result<Vec<Money>, EngineError> {
        Ok(vec![Money::new(self.state.cash, Currency::USD)])
    }
}

/// An order that passed every check, a moment ago.
struct Checked<'a> {
    gate: LiveBackplane<Snapshot<'a>>,
    intent: OrderIntent,
    tick: Tick,
    marks: BTreeMap<InstrumentId, Price>,
    limits: RiskLimits,
    state: AccountState,
}

impl Checked<'_> {
    fn held(&self, order: &StagedOrder) -> Decimal {
        let held = self.gate.ledger().position(&order.instrument);
        held.map_or(Decimal::ZERO, Position::net_qty)
    }

    /// What the person was shown about the account, without the prices, which always move.
    fn account(&self) -> (Decimal, Vec<(InstrumentId, Decimal)>, &[AccountOrder]) {
        let held = self.state.holdings.iter();
        let held = held.map(|h| (h.position.instrument.clone(), h.position.net_qty()));
        (self.state.cash, held.collect(), &self.state.open_orders)
    }
}

fn refused(why: impl Into<String>) -> anyhow::Error {
    CliError::Rejected(why.into()).into()
}

fn money(value: Decimal) -> String {
    group_thousands(&format!("{:.2}", value.round_dp(2)))
}

fn account_error(e: VenueError) -> anyhow::Error {
    let keys = matches!(&e, VenueError::Rejected { reason, .. } if reason.starts_with("HTTP 40"));
    let error = anyhow::Error::new(e);
    if keys {
        error.context(
            "Alpaca does not accept the saved keys for its practice account, so nothing was sent. Keys of an account \
             with real money do not work here. Save the keys of the practice account with `stockwise venue login alpaca`",
        )
    } else {
        error.context(
            "your Alpaca practice account could not be read completely, so nothing was sent",
        )
    }
}

impl<'a> Desk<'a> {
    /// Read everything anew and hold `order` to it. Sends nothing.
    async fn check(&self, order: &StagedOrder) -> Result<Checked<'a>> {
        let state = self.account.account().await.map_err(account_error)?;
        let id = &order.instrument;
        let tick = self.feed.fetch_quote(id).await;
        let tick =
            tick.with_context(|| format!("no current price of {id}, so nothing was sent"))?;
        order.check_price(&tick, now_ns()).map_err(refused)?;

        let mut marks: BTreeMap<InstrumentId, Price> = BTreeMap::new();
        for held in &state.holdings {
            marks.insert(held.position.instrument.clone(), held.price);
        }
        marks.insert(id.clone(), tick.last);
        let mut open_buys = Decimal::ZERO;
        let mut open_same = Decimal::ZERO;
        let mut same_side = Decimal::ZERO;
        for open in &state.open_orders {
            let price = match open.price.or_else(|| marks.get(&open.instrument).copied()) {
                Some(price) => price,
                None => {
                    let quote = self.feed.fetch_quote(&open.instrument).await;
                    let quote = quote.with_context(|| {
                        format!(
                            "the open order for {} has no price, so nothing was sent",
                            open.instrument
                        )
                    })?;
                    quote.last
                }
            };
            let value = open.remaining * price.as_decimal();
            if open.side == Side::Buy {
                open_buys += value;
            }
            if open.side == order.side && open.instrument == *id {
                open_same += value;
                same_side += open.remaining;
            }
        }

        // Read last, so that a switch turned on while the account was read still counts.
        let limits = (self.limits)().map_err(|why| {
            refused(format!(
                "the risk limits are not known, so nothing was sent: {why}"
            ))
        })?;
        if order.limits_loosened(&limits) {
            bail_rejected!(
                "the risk limits in {} are looser than those the order was prepared under. Nothing was sent. If you \
                 changed them, ask for the order again; if the AI app uses another settings file, pass that one with \
                 `--config`",
                self.settings
            );
        }

        let confirmed = LiveConfirmation {
            live: true,
            yes_live: true,
        };
        let snapshot = Snapshot {
            account: self.account,
            state: state.clone(),
        };
        let mut gate = LiveBackplane::new(snapshot, confirmed, limits)?;
        gate.reconcile_balances().await?;
        gate.reconcile_positions().await?;
        // Only those on the same side: the gate would take an open sale off the position, although a buy can
        // fill before it.
        for open in state.open_orders.iter().filter(|o| o.side == order.side) {
            gate.track_open_order(
                open.id.clone(),
                open.instrument.clone(),
                open.side,
                open.remaining,
            );
        }
        gate.set_venue_result(Money::new(state.today(), Currency::USD));

        let held = gate.ledger().position(id);
        let closable = held.map_or(Decimal::ZERO, |p| p.closable_qty(order.side));
        let reduces = order.qty + same_side <= closable;
        // Some parts of an order with several legs may not be in the list of open orders. Alpaca counts
        // them here.
        let holding = state.holdings.iter().find(|h| h.position.instrument == *id);
        let available = holding.and_then(|h| h.available);
        if order.side == Side::Sell && reduces && available.is_none_or(|free| order.qty > free) {
            bail_rejected!(
                "this sells {} {id}, but Alpaca says that {} are free to sell. Nothing was sent",
                order.qty,
                available.map_or("an unknown number".into(), |free| free.to_string())
            );
        }
        if order.side == Side::Sell && !reduces {
            bail_rejected!(
                "this sells {} {id}, but your Alpaca practice account has {closable} to sell, and {same_side} of those \
                 are in open sell orders. Selling more than you hold is not offered. Nothing was sent",
                order.qty
            );
        }
        if !reduces {
            let size = order.amount() + open_same;
            if size > limits.max_order_notional {
                bail_rejected!(
                    "{} USD, with your open orders for {id}, is above max_order_notional {}. Nothing was sent",
                    money(size),
                    limits.max_order_notional
                );
            }
            let needed = order.amount() + order.costs().map_err(refused)?.fees + open_buys;
            if needed > state.cash {
                bail_rejected!(
                    "this needs {} USD, with your open buy orders, and the practice account has {} USD in cash. Buying \
                     with borrowed money is not offered. Nothing was sent",
                    money(needed),
                    money(state.cash)
                );
            }
        }
        let intent = OrderIntent::Submit {
            client_order_id: order.client_order_id(),
            instrument: id.clone(),
            side: order.side,
            qty: Qty::new(order.qty),
            order_type: OrderType::Limit {
                price: Price::try_new(order.limit)?,
            },
            tif: TimeInForce::Day,
        };
        let now = now_ns();
        gate.check_order(
            &intent,
            Some(tick.last),
            Currency::USD,
            Decimal::ONE,
            &marks,
            now,
        )
        .context("your risk limits refuse this order, so nothing was sent")?;
        Ok(Checked {
            gate,
            intent,
            tick,
            marks,
            limits,
            state,
        })
    }

    fn preview(&self, order: &StagedOrder, checked: &Checked<'_>) -> Result<String> {
        let (id, state) = (order.instrument.symbol(), &checked.state);
        let buying = order.side == Side::Buy;
        let time = |ns: i64| {
            chrono::DateTime::from_timestamp_nanos(ns)
                .format("%d %b %Y %H:%M:%S UTC")
                .to_string()
        };
        let costs = order.costs().map_err(refused)?;
        let mut out = format!(
            "ORDER FOR YOUR ALPACA PRACTICE ACCOUNT  (no real money)\n\n  {} {} {id}, limit {} USD\n  Good for one trading day: today, or the next one if the market has closed",
            if buying { "BUY" } else { "SELL" },
            group_thousands(&order.qty.to_string()),
            order.limit,
        );
        let mut line = |label: &str, text: String| out += &format!("\n  {label:<16} {text}");
        line(
            if buying {
                "Costs at most"
            } else {
                "Brings at least"
            },
            format!("{} USD", money(order.amount())),
        );
        line(
            "Charges",
            format!(
                "about {} USD; no slippage beyond the limit",
                money(costs.fees)
            ),
        );
        let gap = order.gap_pct(&checked.tick).unwrap_or_default();
        let gap = gap.round_dp(2).normalize();
        let compared = if gap.is_zero() {
            "the same".to_string()
        } else {
            let side = if gap > Decimal::ZERO {
                "above"
            } else {
                "below"
            };
            format!("{}% {side} it", gap.abs())
        };
        line(
            "Last price",
            format!(
                "{} USD at {} (free feed); the limit is {}",
                checked.tick.last,
                time(checked.tick.ts_ns),
                compared,
            ),
        );
        let held = checked.held(order);
        let after = held + order.side.sign() * order.qty;
        line("You hold", format!("{held} {id}, and {after} afterwards"));
        line(
            "Practice account",
            format!(
                "{} USD in cash, {} USD in all, {} USD since 16:00 in New York on the trading day before",
                money(state.cash),
                money(state.equity),
                money(state.today()),
            ),
        );
        for open in &state.open_orders {
            let price = open.price.map_or("market".into(), |p| p.to_string());
            line(
                "Open order",
                format!(
                    "{:?} {} {} at {price}",
                    open.side,
                    open.remaining,
                    open.instrument.symbol()
                ),
            );
        }
        let limits = &checked.limits;
        line(
            "Your limits",
            format!(
                "one order {} USD, one share {}% of the account, loss in a day {} USD",
                money(limits.max_order_notional),
                limits.max_position_weight_pct,
                money(limits.max_daily_loss),
            ),
        );
        line("Limits from", self.settings.clone());
        line(
            "Prepared by",
            format!(
                "an AI app at {}; valid until {}",
                time(order.staged_ns),
                time(order.expires_ns())
            ),
        );
        match state.moved {
            None => line(
                "Not known",
                "whether you moved money in or out of the practice account today; it would count as profit or loss"
                    .into(),
            ),
            Some(moved) if !moved.is_zero() => line(
                "Moved today",
                format!(
                    "{} USD in or out, as Alpaca says; the worse result with or without it counts",
                    money(moved)
                ),
            ),
            Some(_) => {}
        }
        Ok(out)
    }

    /// Show order `id` to `person` and send it to the Alpaca practice account when they type the code.
    /// The only place in StockWise that sends an order to a broker.
    async fn place_practice_order(&self, id: &str, person: &mut dyn Person) -> Result<String> {
        let _one_at_a_time = self.store.lock().map_err(refused)?;
        let loaded = self.store.load(id).map_err(refused)?;
        // From here on only this copy counts. The file is compared with it once more, by `claim`.
        let order = loaded.order.clone();
        let shown = self.check(&order).await?;
        person.tell(&self.preview(&order, &shown)?);

        let code = new_code()?;
        let typed = person.answer(&format!(
            "\nTo send it to your Alpaca practice account, type {code}. Anything else sends nothing: "
        ))?;
        if !typed.trim().eq_ignore_ascii_case(&code) {
            bail_rejected!("the code does not match. Nothing was sent");
        }

        let mut now = self.check(&order).await?;
        if now.account() != shown.account() {
            bail_rejected!(
                "your Alpaca practice account changed since you were shown it. Nothing was sent; look at the order again"
            );
        }
        if now.limits != shown.limits {
            bail_rejected!(
                "your risk limits changed since you were shown them. Nothing was sent; look at the order again"
            );
        }
        let claim = self.store.claim(loaded).map_err(refused)?;
        let answer = now
            .gate
            .submit_order(
                &now.intent,
                Some(now.tick.last),
                Currency::USD,
                Decimal::ONE,
                &now.marks,
                now_ns(),
            )
            .await;
        // AI apps can read the fate, so what the broker said about the account stays out of it.
        let (fate, outcome) = match answer {
            Ok(ExecutionEvent::Rejected { reason, .. }) => (
                Fate::NotSent {
                    reason: "Alpaca refused it".into(),
                },
                Err(refused(format!("Alpaca refused the order: {reason}"))),
            ),
            Ok(ExecutionEvent::Cancelled { .. }) => (
                Fate::Sent {
                    answer: "cancelled at once".into(),
                },
                Err(refused("Alpaca took the order and cancelled it at once")),
            ),
            Ok(ExecutionEvent::Filled(fill)) => {
                let text = format!("filled {} at {}", fill.fill_qty, fill.fill_price);
                let told = format!("Sent to your Alpaca practice account: {text}.");
                (Fate::Sent { answer: text }, Ok(told))
            }
            Ok(ExecutionEvent::Accepted { venue_order_id, .. }) => (
                Fate::Sent {
                    answer: "accepted".into(),
                },
                Ok(format!(
                    "Sent to your Alpaca practice account, which accepted it as {venue_order_id}. Whether it traded is \
                     shown there."
                )),
            ),
            Err(EngineError::RiskRejected { reason, .. }) => (
                Fate::NotSent {
                    reason: "the risk limits refused it".into(),
                },
                Err(refused(format!("{reason}. Nothing was sent"))),
            ),
            Err(e) => (
                Fate::Unknown {
                    reason: "no clear answer came from Alpaca".into(),
                },
                Err(anyhow!(
                    "IT IS NOT CLEAR what your Alpaca practice account has: {e}. Look there now for the order {}, and \
                     cancel it there if it is not what you confirmed. StockWise will not send it again",
                    order.client_order_id()
                )),
            ),
        };
        if let Err(e) = claim.finish(fate) {
            person.tell(&format!(
                "warning: what became of the order could not be saved, so AI apps are told that nobody knows: {e}"
            ));
        }
        outcome
    }
}

fn new_code() -> Result<String> {
    let mut bytes = [0_u8; CODE_LENGTH];
    getrandom::fill(&mut bytes).map_err(|e| anyhow!("no random code could be made: {e}"))?;
    let letters = bytes.map(|b| char::from(CODE_LETTERS[usize::from(b) % CODE_LETTERS.len()]));
    Ok(letters.iter().collect())
}

struct Terminal;

fn read_answer(
    prompt: &str,
    out: &mut impl Write,
    input: &mut impl std::io::BufRead,
) -> Result<String> {
    write!(out, "{prompt}").context("the prompt could not be shown")?;
    out.flush().context("the prompt could not be shown")?;
    let mut line = String::new();
    input
        .read_line(&mut line)
        .context("the code could not be read")?;
    Ok(line)
}

impl Person for Terminal {
    fn tell(&mut self, text: &str) {
        println!("{text}");
    }

    fn answer(&mut self, prompt: &str) -> Result<String> {
        read_answer(prompt, &mut std::io::stdout(), &mut std::io::stdin().lock())
    }
}

/// Refuse to ask anybody but a person at a terminal, as far as that can be told.
fn need_a_person(
    is_terminal: bool,
    variable: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<()> {
    if !is_terminal {
        bail_rejected!(
            "only a person at a terminal can confirm an order: input and output must not be piped or redirected"
        );
    }
    if let Some(name) = AI_TOOLS.iter().find(|name| variable(name).is_some()) {
        bail_rejected!(
            "an AI tool started this command ({name} is set). Open a terminal of your own and type it there yourself"
        );
    }
    Ok(())
}

fn list(store: &Store) {
    let waiting = store.waiting();
    if waiting.is_empty() {
        println!("No order waits for you.");
        return;
    }
    println!("Orders that wait for your Alpaca practice account (no real money):");
    for order in waiting {
        let left = (order.expires_ns() - now_ns()).max(0) / 1_000_000_000;
        println!(
            "  {}  {:?} {} {} at {} USD, {left} seconds left",
            order.id, order.side, order.qty, order.instrument, order.limit
        );
    }
    println!("Look at one and send it with `stockwise order confirm ID`.");
}

/// Execute `stockwise order confirm [ID]`.
pub(super) async fn run(
    cfg: &WorkspaceConfig,
    config: Option<&Path>,
    id: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    if format != OutputFormat::Human {
        bail_invalid!(
            "`order confirm` is for a person at a terminal, so it has no --json or --csv"
        );
    }
    let store = Store::beside(&super::paper::db_path());
    let Some(id) = id else {
        list(&store);
        return Ok(());
    };
    if !cfg.practice_orders.alpaca {
        bail_rejected!(
            "orders for your Alpaca practice account are turned off. To turn them on, add `alpaca = true` under \
             `[practice_orders]` to the settings file. If your AI app uses the settings file of a project, type this in \
             that project's folder, or add `--config` with the path of the file"
        );
    }
    let is_terminal = std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && std::io::stderr().is_terminal();
    need_a_person(is_terminal, |name| std::env::var_os(name))?;
    // Before the keys are read, so that a wrong id asks for nothing.
    store.load(id).map_err(refused)?;

    let settings = match WorkspaceConfig::path_in_use(config)? {
        Some(path) => path.display().to_string(),
        None => "the defaults, because there is no settings file".into(),
    };
    let keys: AlpacaCredentials = load_credentials("alpaca", &OsKeyring).context(
        "no keys of an Alpaca practice account are saved; save them with `stockwise venue login alpaca`",
    )?;
    let account = AlpacaVenue::new(keys)?;
    let feed = KeylessRouter::new().context("failed to initialize keyless feed router")?;
    let risk = RiskSource::new(config, None).starting_from(cfg.risk);
    let desk = Desk {
        store: &store,
        account: &account,
        feed: &feed,
        limits: &|| risk.current(),
        settings,
    };
    let done = desk.place_practice_order(id, &mut Terminal).await?;
    println!("{done}");
    Ok(())
}

#[cfg(test)]
#[path = "practice_order_tests.rs"]
mod tests;
