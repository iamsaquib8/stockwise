//! Orders for the user's Alpaca practice account that an AI app prepares and only a person can send.
//! No real money is involved: StockWise knows no address of an Alpaca account that has any.
//!
//! Staging writes one owner-only file and reaches no broker. `stockwise order confirm` reads it in a
//! terminal, shows it, and asks for a code that it makes up at that moment. So there is no secret
//! while an order waits, and nothing here could give one away.
//!
//! A program that runs as the same user can change these files. Whoever sends an order must
//! therefore show the one it read, send exactly that one from memory, and [`Store::claim`] it first.

use crate::ToolError;
use crate::server::{DISCLAIMER, McpContext, parse_order};
use crate::tool_error::saying;
use rmcp::model::{Tool, ToolAnnotations};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use stockwise_engine::{CostEstimate, CostModel};
use stockwise_types::{Currency, InstrumentId, Price, Qty, RiskLimits, Side, Tick, private_fs};
use stockwise_venues::history::now_ns;
use stockwise_venues::{MarketFeed, ensure_bookable};

const SECOND_NS: i64 = 1_000_000_000;
/// How long a staged order can be confirmed.
pub const LIFETIME_NS: i64 = 5 * 60 * SECOND_NS;
/// A waiting file this old can neither be confirmed nor be in use any more.
const ABANDONED: Duration = Duration::from_nanos(2 * LIFETIME_NS as u64);
/// How many can wait at a time, so that a person is not flooded.
const MAX_WAITING: usize = 5;
/// How long the record of a used order is kept, unless nobody knows what became of it.
const KEPT_NS: i64 = 30 * 24 * 3600 * SECOND_NS;
const MAX_FILE_BYTES: u64 = 16 * 1024;
/// A limit this far on the costly side of the last price is refused: a slip, or a trap.
const MAX_GAP_PCT: Decimal = dec!(5);
/// Older than any run of exchange holidays, so the share is halted or hardly trades.
const MAX_PRICE_AGE_NS: i64 = 5 * 24 * 3600 * SECOND_NS;
const MAX_QTY: Decimal = dec!(10_000_000);
const MAX_PRICE: Decimal = dec!(10_000_000);

/// An order for the Alpaca practice account that waits for a person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StagedOrder {
    /// Made by the server. Not a secret: it only names the order.
    pub id: String,
    /// Buy or sell.
    pub side: Side,
    /// A US share.
    pub instrument: InstrumentId,
    /// Whole shares.
    pub qty: Decimal,
    /// The worst price it may trade at.
    pub limit: Decimal,
    /// When it was staged.
    pub staged_ns: i64,
    /// The risk limits at that time.
    pub limits: RiskLimits,
}

impl StagedOrder {
    /// The id the broker knows it by. One order always has the same, so that a broker refuses to
    /// take it twice.
    #[must_use]
    pub fn client_order_id(&self) -> String {
        format!("stockwise-{}", self.id)
    }

    /// The most a buy can cost, or the least a sell brings in, before charges.
    #[must_use]
    pub fn amount(&self) -> Decimal {
        self.qty * self.limit
    }

    /// When it can no longer be confirmed.
    #[must_use]
    pub const fn expires_ns(&self) -> i64 {
        self.staged_ns.saturating_add(LIFETIME_NS)
    }

    /// Refuse anything but a plain limit order for whole US shares. Its broker is given the ticker
    /// alone, so a share of another exchange would become a US one.
    pub fn validate(&self) -> Result<(), String> {
        let symbol = self.instrument.symbol();
        let plain =
            (1..=5).contains(&symbol.len()) && symbol.bytes().all(|b| b.is_ascii_uppercase());
        if !plain || !self.instrument.is_us_listing() {
            return Err(format!(
                "`{}` cannot be staged: only US shares with a plain ticker, such as AAPL",
                self.instrument
            ));
        }
        ensure_bookable(&self.instrument, self.side, Qty::new(self.qty), &[])
            .map_err(|e| e.to_string())?;
        if self.qty <= Decimal::ZERO || self.qty > MAX_QTY || !self.qty.is_integer() {
            return Err(format!(
                "the quantity must be a whole number of shares, not {}",
                self.qty
            ));
        }
        let decimals = if self.limit < Decimal::ONE { 4 } else { 2 };
        if self.limit <= Decimal::ZERO
            || self.limit > MAX_PRICE
            || self.limit.normalize().scale() > decimals
        {
            return Err(format!(
                "the limit price must be above zero with at most {decimals} decimals, not {}",
                self.limit
            ));
        }
        self.limits.validate().map_err(|e| e.to_string())
    }

    /// Charges at the limit price. Slippage is zero there: a limit order never trades at a worse one.
    pub fn costs(&self) -> Result<CostEstimate, String> {
        let price = Price::try_new(self.limit).map_err(|e| e.to_string())?;
        CostModel::for_instrument(&self.instrument)
            .estimate_order(self.side, price, Qty::new(self.qty), Currency::USD, false)
            .ok_or_else(|| "the cost of this order cannot be worked out".into())
    }

    /// Limits that this order breaks by itself. What depends on the account is not looked at.
    #[must_use]
    pub fn broken_limits(&self, limits: &RiskLimits) -> Vec<String> {
        let mut broken = Vec::new();
        if limits.kill_switch_armed {
            broken.push("the kill switch is on".to_string());
        }
        if self.amount() > limits.max_order_notional {
            broken.push(format!(
                "its amount {} is above max_order_notional {}",
                self.amount(),
                limits.max_order_notional
            ));
        }
        broken
    }

    /// Whether `now` allows anything that the limits at staging did not.
    #[must_use]
    pub fn limits_loosened(&self, now: &RiskLimits) -> bool {
        let then = &self.limits;
        now.max_order_notional > then.max_order_notional
            || now.max_position_weight_pct > then.max_position_weight_pct
            || now.max_daily_loss > then.max_daily_loss
            || (then.kill_switch_armed && !now.kill_switch_armed)
    }

    /// Refuse when `tick` is no price to judge by, or the limit is far on its costly side.
    pub fn check_price(&self, tick: &Tick, now_ns: i64) -> Result<(), String> {
        if now_ns.saturating_sub(tick.ts_ns) > MAX_PRICE_AGE_NS {
            return Err(format!("the last price of {} is days old", self.instrument));
        }
        let gap = self.gap_pct(tick).ok_or_else(|| {
            format!(
                "the limit {} cannot be compared with the last price {}",
                self.limit, tick.last
            )
        })?;
        let costly = if self.side == Side::Buy { gap } else { -gap };
        if costly > MAX_GAP_PCT {
            return Err(format!(
                "the limit {} is {}% {} the last price {}; at most {MAX_GAP_PCT}% is accepted",
                self.limit,
                gap.abs().round_dp(2),
                if gap > Decimal::ZERO {
                    "above"
                } else {
                    "below"
                },
                tick.last
            ));
        }
        Ok(())
    }

    /// How far the limit is above the last price, in percent. `None` when that is no usable number.
    #[must_use]
    pub fn gap_pct(&self, tick: &Tick) -> Option<Decimal> {
        let last = tick.last.as_decimal();
        let gap = self.limit.checked_sub(last)?.checked_div(last)?;
        gap.checked_mul(Decimal::ONE_HUNDRED)
    }
}

/// What became of an order that was claimed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum Fate {
    /// It was about to be sent. Seen later, the program stopped in between, so nobody knows.
    Sending,
    /// The broker has it.
    Sent {
        /// What the broker answered.
        answer: String,
    },
    /// It certainly did not reach the market.
    NotSent {
        /// Why.
        reason: String,
    },
    /// It was sent and no clear answer came.
    Unknown {
        /// What went wrong.
        reason: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    order: StagedOrder,
    fate: Fate,
}

/// The waiting orders, in one folder of this user.
#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

/// A waiting order as it was read, for [`Store::claim`].
#[derive(Debug)]
pub struct Loaded {
    /// Send exactly this one.
    pub order: StagedOrder,
    text: Vec<u8>,
}

/// An order that nobody else can send any more.
#[derive(Debug)]
pub struct Claim {
    path: PathBuf,
    order: StagedOrder,
}

fn is_id(id: &str) -> bool {
    (6..=16).contains(&id.len()) && id.bytes().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9'))
}

fn new_id(mut n: u64) -> String {
    let mut out = Vec::new();
    while n > 0 {
        out.push(b"0123456789abcdefghijklmnopqrstuvwxyz"[(n % 36) as usize]);
        n /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

/// Read a small regular file, and nothing through a link.
fn read_file(path: &Path) -> io::Result<Vec<u8>> {
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return Err(io::Error::other("it is not a staged order"));
    }
    private_fs::tighten(path);
    std::fs::read(path)
}

/// Make sure that a new or removed name in `dir` survives a crash.
fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn create(path: &Path, text: &[u8]) -> io::Result<()> {
    let mut file = private_fs::create_new(path)?;
    file.write_all(text)?;
    file.sync_all()
}

impl Store {
    /// The folder beside the paper ledger. It is created with the first staged order.
    #[must_use]
    pub fn beside(paper_db: &Path) -> Self {
        Self {
            dir: paper_db.with_file_name("staged"),
        }
    }

    /// Let only one person confirm at a time, until the answer is dropped: two orders judged by the
    /// same account could break a limit together.
    pub fn lock(&self) -> Result<File, String> {
        let failed = |e: io::Error| format!("the folder of the waiting orders cannot be used: {e}");
        let file = self.lock_file("confirm.lock").map_err(failed)?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                Err("another confirmation is open; finish or close it first".into())
            }
            Err(std::fs::TryLockError::Error(e)) => Err(failed(e)),
        }
    }

    /// The file with this name, for a lock on it.
    fn lock_file(&self, name: &str) -> io::Result<File> {
        private_fs::create_dir_all(&self.dir)?;
        let path = self.dir.join(name);
        match private_fs::create_new(&path) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        File::options().write(true).open(&path)
    }

    fn waiting_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.waiting.json"))
    }

    fn used_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.used.json"))
    }

    /// Ids of the files with this ending.
    fn ids(&self, ending: &str) -> Vec<String> {
        let entries = std::fs::read_dir(&self.dir).into_iter().flatten().flatten();
        let mut ids: Vec<String> = entries
            .filter_map(|e| Some(e.file_name().to_str()?.strip_suffix(ending)?.to_string()))
            .filter(|id| is_id(id))
            .collect();
        ids.sort();
        ids
    }

    /// Orders that can still be confirmed, the oldest first.
    #[must_use]
    pub fn waiting(&self) -> Vec<StagedOrder> {
        let ids = self.ids(".waiting.json").into_iter();
        ids.filter_map(|id| Some(self.load(&id).ok()?.order))
            .collect()
    }

    /// Orders that were used, the oldest first.
    #[must_use]
    pub fn used(&self) -> Vec<(StagedOrder, Fate)> {
        let ids = self.ids(".used.json").into_iter();
        ids.filter_map(|id| {
            let text = read_file(&self.used_path(&id)).ok()?;
            let record: Record = serde_json::from_slice(&text).ok()?;
            Some((record.order, record.fate))
        })
        .collect()
    }

    /// Remove what ended long ago. An order that nobody knows the end of stays.
    fn tidy(&self) {
        let now = now_ns();
        // By the age of the file and not by what is in it: another program may be writing a new one, or
        // sending the order of an older one, at this moment.
        for id in self.ids(".waiting.json") {
            let path = self.waiting_path(&id);
            let written = path.symlink_metadata().and_then(|meta| meta.modified());
            if written.is_ok_and(|at| at.elapsed().is_ok_and(|age| age > ABANDONED)) {
                let _ = std::fs::remove_file(path);
            }
        }
        for (order, fate) in self.used() {
            if matches!(fate, Fate::Sent { .. } | Fate::NotSent { .. })
                && now - order.staged_ns > KEPT_NS
            {
                let _ = std::fs::remove_file(self.used_path(&order.id));
            }
        }
    }

    /// Keep `order` for a person. Its id and time are set here.
    fn put(&self, mut order: StagedOrder) -> Result<StagedOrder, String> {
        // Until this returns, no other program can add one after the count below.
        let alone = self.lock_file("stage.lock");
        let _alone = alone
            .and_then(|file| file.lock().map(|()| file))
            .map_err(|e| format!("the order could not be staged: {e}"))?;
        self.tidy();
        if self.waiting().len() >= MAX_WAITING {
            return Err(format!(
                "{MAX_WAITING} orders already wait for the user; let them confirm or cancel those first"
            ));
        }
        order.staged_ns = now_ns();
        let mut n = u64::try_from(order.staged_ns / 1_000_000).unwrap_or_default();
        loop {
            order.id = new_id(n);
            order.validate()?;
            let text = serde_json::to_vec_pretty(&order).map_err(|e| e.to_string())?;
            match create(&self.waiting_path(&order.id), &text) {
                Ok(()) => return Ok(order),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => n += 1,
                Err(e) => return Err(format!("the order could not be staged: {e}")),
            }
        }
    }

    /// Read a waiting order. Everything in its file is checked, because any program of this user can
    /// write there.
    pub fn load(&self, id: &str) -> Result<Loaded, String> {
        let gone = || {
            format!(
                "no order `{id}` waits here: it was sent, cancelled or has expired. Ask for a new one"
            )
        };
        if !is_id(id) || self.used_path(id).symlink_metadata().is_ok() {
            return Err(gone());
        }
        let text = read_file(&self.waiting_path(id)).map_err(|_| gone())?;
        let order: StagedOrder = serde_json::from_slice(&text)
            .map_err(|_| format!("the file of order `{id}` is damaged; stage it again"))?;
        let now = now_ns();
        if order.id != id || order.staged_ns > now {
            return Err(format!(
                "the file of order `{id}` was changed; stage it again"
            ));
        }
        if now >= order.expires_ns() {
            return Err(gone());
        }
        order.validate()?;
        Ok(Loaded { order, text })
    }

    /// Withdraw a waiting order.
    pub fn cancel(&self, id: &str) -> Result<(), String> {
        self.load(id)?;
        std::fs::remove_file(self.waiting_path(id))
            .map_err(|e| format!("order `{id}` could not be cancelled: {e}"))
    }

    /// Make the caller the only one who may send this order, for good. It must still wait, and its
    /// file must say what it said when it was read.
    pub fn claim(&self, loaded: Loaded) -> Result<Claim, String> {
        let id = loaded.order.id.clone();
        if self.load(&id)?.text != loaded.text {
            return Err(format!(
                "order `{id}` was changed while you looked at it. Nothing was sent; stage it again"
            ));
        }
        let path = self.used_path(&id);
        let record = Record {
            order: loaded.order.clone(),
            fate: Fate::Sending,
        };
        let text = serde_json::to_vec_pretty(&record).map_err(|e| e.to_string())?;
        // Only one of two programs can create the file. From here on the order is used, whatever
        // happens to this program.
        create(&path, &text)
            .and_then(|()| sync_dir(&self.dir))
            .map_err(|e| {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    format!("order `{id}` is being sent by another program. Nothing was sent here")
                } else {
                    format!("order `{id}` could not be marked as used, so it was not sent: {e}")
                }
            })?;
        let claim = Claim {
            path,
            order: loaded.order,
        };
        // `cancel` removes the same file. Only one of the two can, so an order that somebody was told
        // is withdrawn is never sent.
        if let Err(e) = std::fs::remove_file(self.waiting_path(&id)) {
            let _ = claim.finish(Fate::NotSent {
                reason: "it was withdrawn".into(),
            });
            return Err(format!(
                "order `{id}` was withdrawn while you looked at it. Nothing was sent: {e}"
            ));
        }
        Ok(claim)
    }
}

impl Claim {
    /// The order to send.
    #[must_use]
    pub const fn order(&self) -> &StagedOrder {
        &self.order
    }

    /// Record what became of it.
    pub fn finish(self, fate: Fate) -> io::Result<()> {
        let record = Record {
            order: self.order,
            fate,
        };
        // On the disk before it takes the place of `Sending`, which a crash must not turn into nothing.
        let draft = self.path.with_extension("new");
        let _ = std::fs::remove_file(&draft);
        create(&draft, &serde_json::to_vec_pretty(&record)?)?;
        std::fs::rename(&draft, &self.path)?;
        self.path.parent().map_or(Ok(()), sync_dir)
    }
}

/// Names of the tools that exist only when the user turned staging on.
pub const TOOL_NAMES: &[&str] = &[
    "stage_practice_order",
    "list_practice_orders",
    "cancel_practice_order",
];

fn schema(properties: Value, required: &[&str]) -> std::sync::Arc<Map<String, Value>> {
    crate::server::schema_obj(properties, required)
}

pub(crate) fn tools() -> Vec<Tool> {
    let hints = |read_only, destructive, open_world| {
        ToolAnnotations::new()
            .read_only(read_only)
            .destructive(destructive)
            .idempotent(false)
            .open_world(open_world)
    };
    vec![
        Tool::new(
            "stage_practice_order",
            "Prepares an order for the user's Alpaca practice account (no real money) and sends NOTHING. Only the user can send it, within 5 minutes, by typing `stockwise order confirm` with the id in their own terminal. Never run that command yourself. Whole US shares with a limit price only. Use it only when the user asked for an order in their Alpaca practice account; for anything else use place_paper_order.",
            schema(
                json!({
                    "side": { "type": "string", "enum": ["buy", "sell"], "description": "Order side." },
                    "symbol": { "type": "string", "description": "Ticker of a US share, such as AAPL." },
                    "qty": { "type": "string", "description": "Whole number of shares." },
                    "limit": { "type": "string", "description": "Worst price to accept, in US dollars, at most 5% worse than the last price." }
                }),
                &["side", "symbol", "qty", "limit"],
            ),
        )
        .with_annotations(hints(false, false, true)),
        Tool::new(
            "list_practice_orders",
            "Only reads: the orders for the Alpaca practice account that wait for the user, and what became of the earlier ones.",
            schema(json!({}), &[]),
        )
        .with_annotations(hints(true, false, false).idempotent(true)),
        Tool::new(
            "cancel_practice_order",
            "Changes local data: withdraws an order for the Alpaca practice account that the user has not confirmed. It cannot cancel an order that was sent.",
            schema(
                json!({ "id": { "type": "string", "description": "Id that stage_practice_order returned." } }),
                &["id"],
            ),
        )
        .with_annotations(hints(false, true, false)),
    ]
}

/// `2026-12-24T05:55:00Z`
pub(crate) fn time(ns: i64) -> String {
    let secs = ns.div_euclid(SECOND_NS);
    let of_day = secs.rem_euclid(86_400);
    let day = stockwise_venues::history::day_of(ns);
    let (h, m, s) = (of_day / 3_600, of_day / 60 % 60, of_day % 60);
    format!("{day}T{h:02}:{m:02}:{s:02}Z")
}

fn facts(order: &StagedOrder) -> Value {
    json!({
        "id": order.id,
        "side": order.side,
        "symbol": order.instrument.to_string(),
        "qty": order.qty.to_string(),
        "limit": order.limit.to_string(),
        "amount": order.amount().to_string(),
        "currency": "USD",
        "staged_at": time(order.staged_ns),
        "expires_at": time(order.expires_ns()),
    })
}

/// Run one of [`tools`].
pub(crate) async fn call(
    ctx: &McpContext,
    store: &Store,
    name: &str,
    args: &Map<String, Value>,
) -> Result<Value, ToolError> {
    let mut value = match name {
        "stage_practice_order" => stage(ctx, store, args).await?,
        "list_practice_orders" => {
            let used: Vec<Value> = store.used().iter().map(|(order, fate)| {
                let mut value = facts(order);
                value["outcome"] = json!(fate);
                if matches!(fate, Fate::Sending | Fate::Unknown { .. }) {
                    value["note"] = json!("nobody knows whether Alpaca has this order; the user must look at the practice account");
                }
                value
            }).collect();
            json!({
                "waiting": store.waiting().iter().map(facts).collect::<Vec<_>>(),
                "used": used,
            })
        }
        _ => {
            let id = args.get("id").and_then(Value::as_str).unwrap_or_default();
            store.cancel(id.trim()).map_err(ToolError::rejected)?;
            json!({ "cancelled": id.trim() })
        }
    };
    value["disclaimer"] = json!(DISCLAIMER);
    Ok(value)
}

async fn stage(
    ctx: &McpContext,
    store: &Store,
    args: &Map<String, Value>,
) -> Result<Value, ToolError> {
    let asked = parse_order(ctx.charges, args, String::new())?;
    let Some(limit) = asked.limit else {
        return Err(ToolError::invalid(
            "an order for the Alpaca practice account needs a `limit` price",
        ));
    };
    let limits = ctx.limits().map_err(|why| {
        ToolError::rejected(format!(
            "the risk limits are not known, so nothing was staged: {why}"
        ))
    })?;
    let order = StagedOrder {
        id: String::new(),
        side: asked.side,
        instrument: asked.instrument,
        qty: asked.qty.as_decimal().normalize(),
        limit: limit.as_decimal().normalize(),
        staged_ns: 0,
        limits,
    };
    order.validate().map_err(ToolError::invalid)?;
    let costs = order.costs().map_err(ToolError::invalid)?;
    let broken = order.broken_limits(&limits);
    // A sell may only close a holding, which the limits allow. That is known at the broker.
    if order.side == Side::Buy && !broken.is_empty() {
        return Err(ToolError::rejected(format!(
            "nothing was staged: {}",
            broken.join("; ")
        )));
    }
    let router = ctx.router.as_ref().ok_or_else(|| {
        ToolError::offline("live quotes are not enabled (offline mode), so nothing was staged")
    })?;
    let tick = router
        .fetch_quote(&order.instrument)
        .await
        .map_err(saying("no current price, so nothing was staged"))?;
    order
        .check_price(&tick, now_ns())
        .map_err(ToolError::rejected)?;
    let gap = order.gap_pct(&tick).unwrap_or_default().round_dp(2);

    let order = store.put(order).map_err(ToolError::rejected)?;
    let mut value = facts(&order);
    let more = json!({
        "sent": false,
        "account": "Alpaca practice account, no real money",
        "last_price": tick.last.to_string(),
        "limit_above_last_pct": gap.to_string(),
        "estimated_charges": costs.fees.to_string(),
        "cost_model": costs.model,
        "slippage": costs.slippage.to_string(),
        "slippage_note": "a limit order never trades at a worse price than its limit, so the amount is the worst case",
        "risk_limits": {
            "kept": broken.is_empty(),
            "broken": broken,
            "note": if broken.is_empty() {
                "order size and kill switch are fine; cash, holdings, open orders, position weight and today's loss are read from the practice account when the user confirms"
            } else {
                "the user can only send this if it closes a holding"
            },
        },
        "next": format!(
            "Tell the user to check it and to type `stockwise order confirm {}` in their own terminal within 5 minutes. Do not run it for them.",
            order.id
        ),
    });
    if let (Some(value), Some(more)) = (value.as_object_mut(), more.as_object()) {
        value.extend(more.clone());
    }
    Ok(value)
}
