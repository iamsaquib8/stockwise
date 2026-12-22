//! SQLite WAL-backed `PaperBackplane` persisting cash balances, orders, and fills.

use crate::costs::CostModel;
use crate::error::EngineError;
use crate::ledger::PortfolioLedger;
use crate::risk_gate::RiskGate;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;
use stockwise_bus::{Clock, WallClock};
use stockwise_types::{
    Currency, ExecutionEvent, Fill, InstrumentId, Money, OrderIntent, OrderType, Position, Price,
    Qty, RiskLimits, Side, private_fs,
};

const NS_PER_UTC_DAY: i64 = 86_400 * 1_000_000_000;

/// Compute the UTC calendar day bucket for a nanosecond epoch timestamp.
pub(crate) const fn utc_day_index(ts_ns: i64) -> i64 {
    ts_ns.div_euclid(NS_PER_UTC_DAY)
}

const SCHEMA_SQL: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS cash (
    currency TEXT PRIMARY KEY,
    amount   TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS orders (
    client_order_id TEXT PRIMARY KEY,
    venue_order_id  TEXT NOT NULL,
    instrument      TEXT NOT NULL,
    side            TEXT NOT NULL,
    qty             TEXT NOT NULL,
    order_type      TEXT NOT NULL,
    tif             TEXT NOT NULL,
    status          TEXT NOT NULL,
    ts_ns           INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS fills (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    client_order_id TEXT NOT NULL,
    venue_order_id  TEXT NOT NULL,
    instrument      TEXT NOT NULL,
    side            TEXT NOT NULL,
    fill_price      TEXT NOT NULL,
    fill_qty        TEXT NOT NULL,
    fee_amount      TEXT NOT NULL,
    fee_currency    TEXT NOT NULL,
    ts_ns           INTEGER NOT NULL
);
"#;

fn encode_currency(ccy: Currency) -> String {
    format!("{}:{}", ccy.code(), ccy.minor_scale())
}

fn decode_currency(raw: &str) -> Result<Currency, EngineError> {
    Currency::from_str(raw).map_err(EngineError::from)
}

fn decode_decimal(raw: &str, name: &'static str) -> Result<Decimal, EngineError> {
    Decimal::from_str(raw).map_err(|e| EngineError::InvalidParameter {
        name,
        detail: format!("invalid stored decimal {raw:?}: {e}"),
    })
}

fn encode_side(side: Side) -> &'static str {
    match side {
        Side::Buy => "BUY",
        Side::Sell => "SELL",
    }
}

fn decode_side(raw: &str) -> Result<Side, EngineError> {
    match raw {
        "BUY" => Ok(Side::Buy),
        "SELL" => Ok(Side::Sell),
        other => Err(EngineError::InvalidParameter {
            name: "side",
            detail: format!("unknown stored side {other:?}"),
        }),
    }
}

fn row_to_fill(row: &rusqlite::Row<'_>) -> Result<Fill, EngineError> {
    let client_order_id: String = row.get(0)?;
    let venue_order_id: String = row.get(1)?;
    let inst_raw: String = row.get(2)?;
    let side_raw: String = row.get(3)?;
    let price_raw: String = row.get(4)?;
    let qty_raw: String = row.get(5)?;
    let fee_raw: String = row.get(6)?;
    let fee_ccy_raw: String = row.get(7)?;
    let ts_ns: i64 = row.get(8)?;

    let instrument: InstrumentId = inst_raw.parse()?;
    let side = decode_side(&side_raw)?;
    let fill_price = Price::try_new(decode_decimal(&price_raw, "fill_price")?)?;
    let fill_qty = Qty::new(decode_decimal(&qty_raw, "fill_qty")?);
    let fee_currency = decode_currency(&fee_ccy_raw)?;
    let fee_amount = decode_decimal(&fee_raw, "fee_amount")?;

    Ok(Fill {
        client_order_id,
        venue_order_id,
        instrument,
        side,
        fill_price,
        fill_qty,
        fee: Money::new(fee_amount, fee_currency),
        ts_ns,
    })
}

enum MatchOutcome {
    Fill { fill_price: Price },
    Rest { stored_order_type: OrderType },
}

/// Check that an order can be priced with `cost_model` at `reference_price`.
///
/// Resting orders are stored without their cost model, so an intraday-priced order that would
/// not fill at once is refused instead of being charged as delivery later.
pub fn check_order_pricing(
    order_type: OrderType,
    side: Side,
    reference_price: Price,
    cost_model: &CostModel,
) -> Result<(), EngineError> {
    match_paper_order(order_type, side, reference_price, cost_model).map(|_| ())
}

fn match_paper_order(
    order_type: OrderType,
    side: Side,
    reference_price: Price,
    cost_model: &CostModel,
) -> Result<MatchOutcome, EngineError> {
    let outcome = match_order_type(order_type, side, reference_price, cost_model)?;
    if cost_model.is_intraday() && matches!(outcome, MatchOutcome::Rest { .. }) {
        return Err(EngineError::InvalidParameter {
            name: "intraday",
            detail: format!(
                "this order would not fill at the current price {reference_price}, and waiting \
                 orders cannot keep intraday charges; use a market order or a limit that fills \
                 now, or leave intraday out"
            ),
        });
    }
    Ok(outcome)
}

fn match_order_type(
    order_type: OrderType,
    side: Side,
    reference_price: Price,
    cost_model: &CostModel,
) -> Result<MatchOutcome, EngineError> {
    match order_type {
        OrderType::Market => {
            let fill_price = cost_model.try_fill_price(side, reference_price).ok_or(
                EngineError::InvalidSlippage {
                    side,
                    price: reference_price.as_decimal(),
                    slippage_bps: cost_model.slippage_bps,
                },
            )?;
            Ok(MatchOutcome::Fill { fill_price })
        }
        OrderType::Limit { price: limit } => match side {
            Side::Buy if reference_price <= limit => Ok(MatchOutcome::Fill {
                fill_price: reference_price,
            }),
            Side::Sell if reference_price >= limit => Ok(MatchOutcome::Fill {
                fill_price: reference_price,
            }),
            _ => Ok(MatchOutcome::Rest {
                stored_order_type: order_type,
            }),
        },
        OrderType::Stop { trigger } => {
            let triggered = match side {
                Side::Buy => reference_price >= trigger,
                Side::Sell => reference_price <= trigger,
            };
            if triggered {
                let fill_price = cost_model.try_fill_price(side, reference_price).ok_or(
                    EngineError::InvalidSlippage {
                        side,
                        price: reference_price.as_decimal(),
                        slippage_bps: cost_model.slippage_bps,
                    },
                )?;
                Ok(MatchOutcome::Fill { fill_price })
            } else {
                Ok(MatchOutcome::Rest {
                    stored_order_type: order_type,
                })
            }
        }
        OrderType::StopLimit { trigger, limit } => {
            let triggered = match side {
                Side::Buy => reference_price >= trigger,
                Side::Sell => reference_price <= trigger,
            };
            if !triggered {
                return Ok(MatchOutcome::Rest {
                    stored_order_type: order_type,
                });
            }
            let marketable = match side {
                Side::Buy => reference_price <= limit,
                Side::Sell => reference_price >= limit,
            };
            if marketable {
                Ok(MatchOutcome::Fill {
                    fill_price: reference_price,
                })
            } else {
                Ok(MatchOutcome::Rest {
                    stored_order_type: OrderType::Limit { price: limit },
                })
            }
        }
    }
}

fn build_marks(
    ledger: &PortfolioLedger,
    currency: Currency,
    target_instrument: &InstrumentId,
    reference_price: Price,
    extra_marks: Option<&BTreeMap<InstrumentId, Price>>,
) -> Result<BTreeMap<InstrumentId, Price>, EngineError> {
    let mut marks = BTreeMap::new();
    for pos in ledger.positions.values() {
        if pos.currency != currency || pos.net_qty().is_zero() {
            continue;
        }
        if let Some(m) = extra_marks
            .and_then(|map| map.get(&pos.instrument))
            .copied()
        {
            marks.insert(pos.instrument.clone(), m);
        } else if pos.instrument == *target_instrument {
            marks.insert(pos.instrument.clone(), reference_price);
        } else {
            return Err(EngineError::MissingReferencePrice(pos.instrument.clone()));
        }
    }
    marks.insert(target_instrument.clone(), reference_price);
    Ok(marks)
}

fn load_ledger_from_conn(
    conn: &Connection,
    today_day: i64,
) -> Result<(PortfolioLedger, u64), EngineError> {
    let mut ledger = PortfolioLedger::new();
    {
        let mut cash_stmt =
            conn.prepare("SELECT currency, amount FROM cash ORDER BY currency ASC")?;
        let cash_rows = cash_stmt.query_map([], |row| {
            let ccy: String = row.get(0)?;
            let amt: String = row.get(1)?;
            Ok((ccy, amt))
        })?;
        for item in cash_rows {
            let (ccy_raw, amt_raw) = item?;
            ledger.set_cash(Money::new(
                decode_decimal(&amt_raw, "cash.amount")?,
                decode_currency(&ccy_raw)?,
            ));
        }
    }

    let max_id: i64 = conn.query_row("SELECT COALESCE(MAX(id), 0) FROM fills", [], |r| r.get(0))?;
    let order_count: i64 = conn.query_row("SELECT COUNT(*) FROM orders", [], |r| r.get(0))?;
    let fill_seq = max_id.max(order_count).max(0) as u64;

    let mut stmt = conn.prepare(
        "SELECT client_order_id, venue_order_id, instrument, side, fill_price, fill_qty, fee_amount, fee_currency, ts_ns
         FROM fills
         ORDER BY id ASC",
    )?;
    let rows = stmt.query_map([], |row| Ok(row_to_fill(row)))?;
    for item in rows {
        let fill = item??;
        let currency = fill.fee.currency;
        let pos = ledger
            .positions
            .entry(fill.instrument.clone())
            .or_insert_with(|| Position::new(fill.instrument.clone(), currency, Decimal::ONE));
        let realized_delta = pos.apply_fill(&fill)?;
        if utc_day_index(fill.ts_ns) == today_day && !realized_delta.is_zero() {
            let entry = ledger
                .daily_realized_pnl
                .entry(currency)
                .or_insert(Decimal::ZERO);
            *entry = entry
                .checked_add(realized_delta)
                .ok_or(EngineError::Overflow("daily realized pnl"))?;
        }
        ledger.fills.push(fill);
    }

    Ok((ledger, fill_seq))
}

/// Persistent SQLite WAL paper-trading execution backplane.
pub struct PaperBackplane {
    conn: Connection,
    ledger: PortfolioLedger,
    fill_seq: u64,
}

impl PaperBackplane {
    /// Open or create a WAL-mode SQLite paper ledger at `path` and restore existing state.
    pub fn open(path: &Path) -> Result<Self, EngineError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            private_fs::create_dir_all(parent).map_err(|source| EngineError::Io {
                path: parent.display().to_string(),
                source,
            })?;
        }
        private_fs::prepare_sqlite(path);
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA_SQL)?;
        let mut backplane = Self {
            conn,
            ledger: PortfolioLedger::new(),
            fill_seq: 0,
        };
        backplane.reload_ledger()?;
        Ok(backplane)
    }

    /// Open an isolated in-memory SQLite paper ledger (ideal for tests and ephemeral sessions).
    pub fn open_in_memory() -> Result<Self, EngineError> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA_SQL)?;
        Ok(Self {
            conn,
            ledger: PortfolioLedger::new(),
            fill_seq: 0,
        })
    }

    /// Read-only reference to the in-memory synchronized [`PortfolioLedger`].
    #[must_use]
    pub const fn ledger(&self) -> &PortfolioLedger {
        &self.ledger
    }

    /// Deposit exact `money` into the persistent paper cash ledger.
    pub fn deposit(&mut self, money: Money) -> Result<(), EngineError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let encoded_ccy = encode_currency(money.currency);
        let current_raw: Option<String> = tx
            .query_row(
                "SELECT amount FROM cash WHERE currency = ?1",
                params![&encoded_ccy],
                |r| r.get(0),
            )
            .optional()?;
        let current = match current_raw {
            Some(raw) => Money::new(decode_decimal(&raw, "cash.amount")?, money.currency),
            None => Money::zero(money.currency),
        };
        let updated = current.checked_add(money)?;
        tx.execute(
            "INSERT INTO cash (currency, amount) VALUES (?1, ?2)
             ON CONFLICT(currency) DO UPDATE SET amount = excluded.amount",
            params![encoded_ccy, updated.amount.to_string()],
        )?;
        tx.commit()?;
        self.ledger.set_cash(updated);
        Ok(())
    }

    /// Seed initial `money` into the paper cash ledger only when no balance row exists yet
    /// for `money.currency`. Returns `true` if seeded, `false` if the currency was already initialized.
    pub fn ensure_currency_cash(&mut self, money: Money) -> Result<bool, EngineError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let encoded_ccy = encode_currency(money.currency);
        let exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM cash WHERE currency = ?1",
                params![&encoded_ccy],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_some() {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO cash (currency, amount) VALUES (?1, ?2)",
            params![encoded_ccy, money.amount.to_string()],
        )?;
        tx.commit()?;
        self.ledger.set_cash(money);
        Ok(true)
    }

    /// Validate `intent` against `risk`, simulate execution with `cost_model`, persist atomically
    /// to SQLite, and return the resulting [`ExecutionEvent`].
    pub fn execute_order(
        &mut self,
        intent: &OrderIntent,
        reference_price: Price,
        currency: Currency,
        cost_model: &CostModel,
        risk: &RiskLimits,
    ) -> Result<ExecutionEvent, EngineError> {
        self.execute_order_inner(
            intent,
            reference_price,
            currency,
            cost_model,
            risk,
            None,
            WallClock::new().now_ns(),
        )
    }

    /// Same as [`Self::execute_order`], accepting live mark prices for other open positions.
    pub fn execute_order_with_marks(
        &mut self,
        intent: &OrderIntent,
        reference_price: Price,
        currency: Currency,
        cost_model: &CostModel,
        risk: &RiskLimits,
        marks: &BTreeMap<InstrumentId, Price>,
    ) -> Result<ExecutionEvent, EngineError> {
        self.execute_order_inner(
            intent,
            reference_price,
            currency,
            cost_model,
            risk,
            Some(marks),
            WallClock::new().now_ns(),
        )
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn execute_order_at(
        &mut self,
        intent: &OrderIntent,
        reference_price: Price,
        currency: Currency,
        cost_model: &CostModel,
        risk: &RiskLimits,
        extra_marks: Option<&BTreeMap<InstrumentId, Price>>,
        now_ns: i64,
    ) -> Result<ExecutionEvent, EngineError> {
        self.execute_order_inner(
            intent,
            reference_price,
            currency,
            cost_model,
            risk,
            extra_marks,
            now_ns,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_order_inner(
        &mut self,
        intent: &OrderIntent,
        reference_price: Price,
        currency: Currency,
        cost_model: &CostModel,
        risk: &RiskLimits,
        extra_marks: Option<&BTreeMap<InstrumentId, Price>>,
        now_ns: i64,
    ) -> Result<ExecutionEvent, EngineError> {
        risk.validate()?;
        let today_day = utc_day_index(now_ns);

        match intent {
            OrderIntent::Cancel {
                client_order_id, ..
            } => self.cancel_order(client_order_id),
            OrderIntent::Amend {
                client_order_id,
                instrument,
                new_qty,
                new_limit,
            } => {
                intent.validate()?;
                let tx = self
                    .conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)?;
                let (ledger, fill_seq) = load_ledger_from_conn(&tx, today_day)?;

                let existing_row: Option<(String, String, String, String, String, String)> = tx
                    .query_row(
                        "SELECT venue_order_id, instrument, side, qty, order_type, status
                         FROM orders
                         WHERE client_order_id = ?1",
                        params![client_order_id],
                        |r| {
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                                r.get(4)?,
                                r.get(5)?,
                            ))
                        },
                    )
                    .optional()?;
                let Some((venue_order_id, inst_raw, side_raw, qty_raw, ot_raw, status)) =
                    existing_row
                else {
                    return Err(EngineError::OrderNotFound(client_order_id.clone()));
                };
                if !matches!(status.as_str(), "open" | "accepted") {
                    return Ok(ExecutionEvent::Rejected {
                        client_order_id: client_order_id.clone(),
                        reason: format!("cannot amend order in status {status}"),
                    });
                }

                let existing_inst: InstrumentId = inst_raw.parse()?;
                if existing_inst != *instrument {
                    return Ok(ExecutionEvent::Rejected {
                        client_order_id: client_order_id.clone(),
                        reason: format!(
                            "amend instrument mismatch: existing {existing_inst}, requested {instrument}"
                        ),
                    });
                }
                let existing_side = decode_side(&side_raw)?;
                let existing_qty = Qty::new(decode_decimal(&qty_raw, "orders.qty")?);
                let existing_order_type: OrderType = serde_json::from_str(&ot_raw)?;

                let marks =
                    build_marks(&ledger, currency, instrument, reference_price, extra_marks)?;
                let mut gate = RiskGate::new(*risk);
                if let Err(reason) = gate.check_amend(
                    intent,
                    existing_side,
                    existing_qty,
                    existing_order_type,
                    Some(reference_price),
                    Decimal::ONE,
                    currency,
                    &ledger,
                    &marks,
                    now_ns,
                ) {
                    return Ok(ExecutionEvent::Rejected {
                        client_order_id: client_order_id.clone(),
                        reason: reason.to_string(),
                    });
                }

                if let Some(q) = new_qty {
                    tx.execute(
                        "UPDATE orders SET qty = ?1 WHERE client_order_id = ?2",
                        params![q.as_decimal().to_string(), client_order_id],
                    )?;
                }
                if let Some(lim) = new_limit {
                    let updated_ot = crate::risk_gate::effective_amend_order_type(
                        existing_order_type,
                        Some(*lim),
                    );
                    let ot_json = serde_json::to_string(&updated_ot)?;
                    tx.execute(
                        "UPDATE orders SET order_type = ?1 WHERE client_order_id = ?2",
                        params![ot_json, client_order_id],
                    )?;
                }
                tx.commit()?;
                self.ledger = ledger;
                self.fill_seq = fill_seq;
                Ok(ExecutionEvent::Accepted {
                    client_order_id: client_order_id.clone(),
                    venue_order_id,
                })
            }
            OrderIntent::Submit {
                client_order_id,
                instrument,
                side,
                qty,
                order_type,
                tif,
            } => {
                // Serialize authorization + commit inside a single BEGIN IMMEDIATE transaction
                // so concurrent handles cannot overwrite cash or bypass daily-loss limits.
                let tx = self
                    .conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)?;
                let (mut ledger, mut fill_seq) = load_ledger_from_conn(&tx, today_day)?;
                let next_venue_id = |seq: &mut u64| {
                    *seq = seq.saturating_add(1);
                    format!("paper-{seq}")
                };

                let marks =
                    build_marks(&ledger, currency, instrument, reference_price, extra_marks)?;
                let mut gate = RiskGate::new(*risk);
                let mut reject_reason = gate
                    .check_order(
                        intent,
                        Some(reference_price),
                        Decimal::ONE,
                        currency,
                        &ledger,
                        &marks,
                        now_ns,
                    )
                    .err();

                let match_outcome = if reject_reason.is_none() {
                    let outcome =
                        match_paper_order(*order_type, *side, reference_price, cost_model)?;
                    if let (MatchOutcome::Fill { fill_price }, OrderType::Stop { .. }) =
                        (&outcome, order_type)
                    {
                        let exec_intent = OrderIntent::Submit {
                            client_order_id: client_order_id.clone(),
                            instrument: instrument.clone(),
                            side: *side,
                            qty: *qty,
                            order_type: OrderType::Market,
                            tif: *tif,
                        };
                        let mut exec_gate = RiskGate::new(*risk);
                        reject_reason = exec_gate
                            .check_order(
                                &exec_intent,
                                Some(*fill_price),
                                Decimal::ONE,
                                currency,
                                &ledger,
                                &marks,
                                now_ns,
                            )
                            .err();
                    }
                    Some(outcome)
                } else {
                    None
                };

                if let Some(reason) = reject_reason {
                    let venue_order_id = next_venue_id(&mut fill_seq);
                    let ot_json = serde_json::to_string(order_type)?;
                    let tif_json = serde_json::to_string(tif)?;
                    tx.execute(
                        "INSERT INTO orders (client_order_id, venue_order_id, instrument, side, qty, order_type, tif, status, ts_ns)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'rejected', ?8)",
                        params![
                            client_order_id,
                            venue_order_id,
                            instrument.to_string(),
                            encode_side(*side),
                            qty.as_decimal().to_string(),
                            ot_json,
                            tif_json,
                            now_ns,
                        ],
                    )?;
                    tx.commit()?;
                    self.ledger = ledger;
                    self.fill_seq = fill_seq;
                    return Ok(ExecutionEvent::Rejected {
                        client_order_id: client_order_id.clone(),
                        reason: reason.to_string(),
                    });
                }

                let venue_order_id = next_venue_id(&mut fill_seq);
                let tif_json = serde_json::to_string(tif)?;
                match match_outcome.expect("match_outcome computed when reject_reason is None") {
                    MatchOutcome::Rest { stored_order_type } => {
                        let ot_json = serde_json::to_string(&stored_order_type)?;
                        tx.execute(
                            "INSERT INTO orders (client_order_id, venue_order_id, instrument, side, qty, order_type, tif, status, ts_ns)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'open', ?8)",
                            params![
                                client_order_id,
                                venue_order_id,
                                instrument.to_string(),
                                encode_side(*side),
                                qty.as_decimal().to_string(),
                                ot_json,
                                tif_json,
                                now_ns,
                            ],
                        )?;
                        tx.commit()?;
                        self.ledger = ledger;
                        self.fill_seq = fill_seq;
                        Ok(ExecutionEvent::Accepted {
                            client_order_id: client_order_id.clone(),
                            venue_order_id,
                        })
                    }
                    MatchOutcome::Fill { fill_price } => {
                        let fee = cost_model.compute_fees(
                            *side,
                            fill_price,
                            *qty,
                            Decimal::ONE,
                            currency,
                        );
                        let fill = Fill {
                            client_order_id: client_order_id.clone(),
                            venue_order_id: venue_order_id.clone(),
                            instrument: instrument.clone(),
                            side: *side,
                            fill_price,
                            fill_qty: *qty,
                            fee,
                            ts_ns: now_ns,
                        };

                        // Apply to reloaded ledger inside transaction; any error rolls back tx.
                        ledger.apply_fill(&fill, currency, Decimal::ONE)?;
                        let new_cash = ledger.cash_balance(currency);
                        let ot_json = serde_json::to_string(order_type)?;

                        tx.execute(
                            "INSERT INTO orders (client_order_id, venue_order_id, instrument, side, qty, order_type, tif, status, ts_ns)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'filled', ?8)",
                            params![
                                client_order_id,
                                venue_order_id,
                                instrument.to_string(),
                                encode_side(*side),
                                qty.as_decimal().to_string(),
                                ot_json,
                                tif_json,
                                now_ns,
                            ],
                        )?;
                        tx.execute(
                            "INSERT INTO fills (client_order_id, venue_order_id, instrument, side, fill_price, fill_qty, fee_amount, fee_currency, ts_ns)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                            params![
                                fill.client_order_id,
                                fill.venue_order_id,
                                fill.instrument.to_string(),
                                encode_side(fill.side),
                                fill.fill_price.as_decimal().to_string(),
                                fill.fill_qty.as_decimal().to_string(),
                                fill.fee.amount.to_string(),
                                encode_currency(fill.fee.currency),
                                fill.ts_ns,
                            ],
                        )?;
                        tx.execute(
                            "INSERT INTO cash (currency, amount) VALUES (?1, ?2)
                             ON CONFLICT(currency) DO UPDATE SET amount = excluded.amount",
                            params![
                                encode_currency(new_cash.currency),
                                new_cash.amount.to_string()
                            ],
                        )?;
                        tx.commit()?;

                        self.ledger = ledger;
                        self.fill_seq = fill_seq;
                        Ok(ExecutionEvent::Filled(fill))
                    }
                }
            }
        }
    }

    /// Return all non-flat positions in deterministic instrument order.
    pub fn positions(&self) -> Result<Vec<Position>, EngineError> {
        Ok(self
            .ledger
            .positions
            .values()
            .filter(|p| !p.net_qty().is_zero())
            .cloned()
            .collect())
    }

    /// Return all persisted cash balances ordered deterministically by currency.
    pub fn cash_balances(&self) -> Result<Vec<Money>, EngineError> {
        let mut stmt = self
            .conn
            .prepare("SELECT currency, amount FROM cash ORDER BY currency ASC")?;
        let rows = stmt.query_map([], |row| {
            let ccy: String = row.get(0)?;
            let amt: String = row.get(1)?;
            Ok((ccy, amt))
        })?;
        let mut out = Vec::new();
        for item in rows {
            let (ccy_raw, amt_raw) = item?;
            out.push(Money::new(
                decode_decimal(&amt_raw, "cash.amount")?,
                decode_currency(&ccy_raw)?,
            ));
        }
        Ok(out)
    }

    /// Return the most recent `limit` persisted fills (newest first).
    pub fn recent_fills(&self, limit: usize) -> Result<Vec<Fill>, EngineError> {
        let mut stmt = self.conn.prepare(
            "SELECT client_order_id, venue_order_id, instrument, side, fill_price, fill_qty, fee_amount, fee_currency, ts_ns
             FROM fills
             ORDER BY id DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |row| Ok(row_to_fill(row)))?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item??);
        }
        Ok(out)
    }

    /// Return all persisted fills for a specific `client_order_id` (newest first).
    pub fn fills_for_order(&self, client_order_id: &str) -> Result<Vec<Fill>, EngineError> {
        let mut stmt = self.conn.prepare(
            "SELECT client_order_id, venue_order_id, instrument, side, fill_price, fill_qty, fee_amount, fee_currency, ts_ns
             FROM fills
             WHERE client_order_id = ?1
             ORDER BY id DESC",
        )?;
        let rows = stmt.query_map(params![client_order_id], |row| Ok(row_to_fill(row)))?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item??);
        }
        Ok(out)
    }

    /// Return up to `limit` persisted fills, optionally filtering by `client_order_id` before limiting.
    pub fn recent_fills_filtered(
        &self,
        client_order_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Fill>, EngineError> {
        match client_order_id {
            Some(oid) => {
                let mut stmt = self.conn.prepare(
                    "SELECT client_order_id, venue_order_id, instrument, side, fill_price, fill_qty, fee_amount, fee_currency, ts_ns
                     FROM fills
                     WHERE client_order_id = ?1
                     ORDER BY id DESC
                     LIMIT ?2",
                )?;
                let rows =
                    stmt.query_map(params![oid, limit as i64], |row| Ok(row_to_fill(row)))?;
                let mut out = Vec::new();
                for item in rows {
                    out.push(item??);
                }
                Ok(out)
            }
            None => self.recent_fills(limit),
        }
    }

    /// Cancel an open/accepted order by `client_order_id` in the SQLite orders table.
    pub fn cancel_order(&mut self, client_order_id: &str) -> Result<ExecutionEvent, EngineError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let status: Option<String> = tx
            .query_row(
                "SELECT status FROM orders WHERE client_order_id = ?1",
                params![client_order_id],
                |r| r.get(0),
            )
            .optional()?;
        match status.as_deref() {
            Some("open") | Some("accepted") => {
                tx.execute(
                    "UPDATE orders SET status = 'cancelled' WHERE client_order_id = ?1",
                    params![client_order_id],
                )?;
                tx.commit()?;
                Ok(ExecutionEvent::Cancelled {
                    client_order_id: client_order_id.to_string(),
                })
            }
            Some(other) => Ok(ExecutionEvent::Rejected {
                client_order_id: client_order_id.to_string(),
                reason: format!("cannot cancel order in status {other}"),
            }),
            None => Err(EngineError::OrderNotFound(client_order_id.to_string())),
        }
    }

    /// Insert a resting open order record (useful for testing cancellation or pending order flows).
    pub fn record_open_order(
        &mut self,
        intent: &OrderIntent,
        ts_ns: i64,
    ) -> Result<String, EngineError> {
        intent.validate()?;
        let OrderIntent::Submit {
            client_order_id,
            instrument,
            side,
            qty,
            order_type,
            tif,
        } = intent
        else {
            return Err(EngineError::InvalidParameter {
                name: "intent",
                detail: "record_open_order requires OrderIntent::Submit".into(),
            });
        };
        let venue_order_id = self.next_venue_order_id();
        self.conn.execute(
            "INSERT INTO orders (client_order_id, venue_order_id, instrument, side, qty, order_type, tif, status, ts_ns)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'open', ?8)",
            params![
                client_order_id,
                venue_order_id,
                instrument.to_string(),
                encode_side(*side),
                qty.as_decimal().to_string(),
                serde_json::to_string(order_type)?,
                serde_json::to_string(tif)?,
                ts_ns,
            ],
        )?;
        Ok(venue_order_id)
    }

    fn next_venue_order_id(&mut self) -> String {
        self.fill_seq = self.fill_seq.saturating_add(1);
        format!("paper-{}", self.fill_seq)
    }

    fn reload_ledger(&mut self) -> Result<(), EngineError> {
        self.reload_ledger_at(WallClock::new().now_ns())
    }

    fn reload_ledger_at(&mut self, now_ns: i64) -> Result<(), EngineError> {
        let today_day = utc_day_index(now_ns);
        let (ledger, fill_seq) = load_ledger_from_conn(&self.conn, today_day)?;
        self.ledger = ledger;
        self.fill_seq = fill_seq;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use stockwise_types::TimeInForce;

    fn test_risk() -> RiskLimits {
        RiskLimits {
            max_order_notional: dec!(50000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(10000),
            kill_switch_armed: false,
        }
    }

    #[test]
    fn paper_backplane_persists_cash_positions_and_fills_across_reopen() {
        let dir = std::env::temp_dir().join(format!(
            "stockwise_paper_test_{}_{}",
            std::process::id(),
            WallClock::new().now_ns()
        ));
        let db_path = dir.join("paper.db");
        let inst: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let px = Price::try_new(dec!(200)).unwrap();

        {
            let mut paper = PaperBackplane::open(&db_path).unwrap();
            paper
                .deposit(Money::new(dec!(25000.00), Currency::USD))
                .unwrap();
            let buy = OrderIntent::Submit {
                client_order_id: "p-buy-1".into(),
                instrument: inst.clone(),
                side: Side::Buy,
                qty: Qty::new(dec!(10)),
                order_type: OrderType::Market,
                tif: TimeInForce::Ioc,
            };
            let exec = paper
                .execute_order(&buy, px, Currency::USD, &CostModel::us_zero(), &test_risk())
                .unwrap();
            assert!(matches!(exec, ExecutionEvent::Filled(_)));

            // Test open order cancel persistence
            let open_lim = OrderIntent::Submit {
                client_order_id: "p-lim-1".into(),
                instrument: inst.clone(),
                side: Side::Sell,
                qty: Qty::new(dec!(5)),
                order_type: OrderType::Limit {
                    price: Price::try_new(dec!(220)).unwrap(),
                },
                tif: TimeInForce::Gtc,
            };
            paper.record_open_order(&open_lim, 123).unwrap();
            let cancelled = paper.cancel_order("p-lim-1").unwrap();
            assert!(matches!(cancelled, ExecutionEvent::Cancelled { .. }));
        }

        // Reopen from disk and verify exact state recovery.
        let reopened = PaperBackplane::open(&db_path).unwrap();
        let balances = reopened.cash_balances().unwrap();
        assert_eq!(balances.len(), 1);
        // 10 * 200 * 1.0005 slippage = 2001.00 => 25000 - 2001 = 22999.00
        assert_eq!(balances[0].amount, dec!(22999.00));
        let positions = reopened.positions().unwrap();
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].instrument, inst);
        assert_eq!(positions[0].net_qty(), dec!(10));
        let fills = reopened.recent_fills(10).unwrap();
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].client_order_id, "p-buy-1");

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn submit(id: &str, side: Side, order_type: OrderType) -> OrderIntent {
        OrderIntent::Submit {
            client_order_id: id.into(),
            instrument: "NSE:RELIANCE".parse().unwrap(),
            side,
            qty: Qty::new(dec!(10)),
            order_type,
            tif: TimeInForce::Day,
        }
    }

    #[test]
    fn preview_fee_equals_fill_fee_for_delivery_and_intraday() {
        let inst: InstrumentId = "NSE:RELIANCE".parse().unwrap();
        let px = Price::try_new(dec!(1000)).unwrap();
        // 10 shares with 5 bps slippage: buy turnover 10005, sell turnover 9995.
        // Delivery buy : 10.005 brokerage + 10.005 STT + 0.2971485 exchange + 0.010005 SEBI
        //                + 1.85618763 GST + 1.50075 stamp = 23.67409113
        // Delivery sell: 9.995 + 9.995 + 0.2968515 + 0.009995 + 1.85433237 + 15.93 DP
        //                = 38.08117887
        // Intraday buy : 3.0015 + 0.2971485 + 0.010005 + 0.59555763 + 0.30015 stamp = 4.20436113
        // Intraday sell: 2.9985 + 2.49875 STT + 0.2968515 + 0.009995 + 0.59496237 = 6.39905887
        for (intraday, side, want) in [
            (false, Side::Buy, dec!(23.67)),
            (false, Side::Sell, dec!(38.08)),
            (true, Side::Buy, dec!(4.20)),
            (true, Side::Sell, dec!(6.40)),
        ] {
            let mut paper = PaperBackplane::open_in_memory().unwrap();
            paper
                .deposit(Money::new(dec!(100000), Currency::INR))
                .unwrap();
            if side == Side::Sell {
                let seed = submit("seed", Side::Buy, OrderType::Market);
                paper
                    .execute_order(&seed, px, Currency::INR, &CostModel::none(), &test_risk())
                    .unwrap();
            }
            let model = CostModel::for_order(&inst, intraday).unwrap();
            let preview = model
                .estimate_order(side, px, Qty::new(dec!(10)), Currency::INR, true)
                .unwrap();
            let order = submit("o", side, OrderType::Market);
            let event = paper
                .execute_order(&order, px, Currency::INR, &model, &test_risk())
                .unwrap();
            let ExecutionEvent::Filled(fill) = event else {
                panic!("expected a fill, got {event:?}");
            };
            assert_eq!(preview.fees, want, "{side:?} intraday={intraday}");
            assert_eq!(fill.fee.amount, want, "{side:?} intraday={intraday}");
            assert_eq!(fill.fill_price.as_decimal(), preview.fill_price);
        }
    }

    #[test]
    fn intraday_order_that_would_rest_is_refused_and_not_stored() {
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        paper
            .deposit(Money::new(dec!(100000), Currency::INR))
            .unwrap();
        let px = Price::try_new(dec!(1000)).unwrap();
        let limit = |p| OrderType::Limit {
            price: Price::try_new(p).unwrap(),
        };
        let intraday = CostModel::in_intraday();
        let mut run = |id: &str, order_type, model: &CostModel| {
            paper.execute_order(
                &submit(id, Side::Buy, order_type),
                px,
                Currency::INR,
                model,
                &test_risk(),
            )
        };

        let err = run("wait", limit(dec!(990)), &intraday).unwrap_err();
        assert!(err.to_string().contains("would not fill"), "{err}");
        assert!(check_order_pricing(limit(dec!(990)), Side::Buy, px, &intraday).is_err());

        // The refused ID was not stored, so it can be used again without intraday.
        let rested = run("wait", limit(dec!(990)), &CostModel::in_delivery()).unwrap();
        assert!(matches!(rested, ExecutionEvent::Accepted { .. }));

        // A limit that fills now is fine: 3 + 0.297 + 0.01 + 0.59526 GST + 0.30 stamp = 4.20226.
        let ExecutionEvent::Filled(fill) = run("now", limit(dec!(1000)), &intraday).unwrap() else {
            panic!("expected a fill");
        };
        assert_eq!(fill.fee.amount, dec!(4.20));
    }

    #[test]
    fn paper_backplane_in_memory_enforces_risk_rejection() {
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        paper
            .deposit(Money::new(dec!(10000), Currency::USD))
            .unwrap();
        let inst: InstrumentId = "ALPACA:NVDA".parse().unwrap();
        let mut armed = test_risk();
        armed.kill_switch_armed = true;
        let buy = OrderIntent::Submit {
            client_order_id: "blocked-1".into(),
            instrument: inst,
            side: Side::Buy,
            qty: Qty::new(dec!(1)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        let ev = paper
            .execute_order(
                &buy,
                Price::try_new(dec!(100)).unwrap(),
                Currency::USD,
                &CostModel::none(),
                &armed,
            )
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Rejected { .. }));
        assert!(paper.recent_fills(10).unwrap().is_empty());
    }

    #[test]
    fn paper_backplane_rests_non_marketable_orders_and_validates_amend() {
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        paper
            .deposit(Money::new(dec!(10000), Currency::USD))
            .unwrap();
        let inst: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let ref_px = Price::try_new(dec!(100)).unwrap();

        // Buy limit @ 95 when ref is 100 must rest as Accepted (status 'open').
        let resting_buy = OrderIntent::Submit {
            client_order_id: "lim-rest-1".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Limit {
                price: Price::try_new(dec!(95)).unwrap(),
            },
            tif: TimeInForce::Gtc,
        };
        let ev = paper
            .execute_order(
                &resting_buy,
                ref_px,
                Currency::USD,
                &CostModel::none(),
                &test_risk(),
            )
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Accepted { .. }));
        assert!(paper.recent_fills(10).unwrap().is_empty());
        assert_eq!(
            paper.ledger().cash_balance(Currency::USD).amount,
            dec!(10000)
        );
        let status: String = paper
            .conn
            .query_row(
                "SELECT status FROM orders WHERE client_order_id = 'lim-rest-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "open");

        // Un-triggered buy stop @ 105 when ref is 100 must rest.
        let resting_stop = OrderIntent::Submit {
            client_order_id: "stp-rest-1".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(5)),
            order_type: OrderType::Stop {
                trigger: Price::try_new(dec!(105)).unwrap(),
            },
            tif: TimeInForce::Gtc,
        };
        let ev = paper
            .execute_order(
                &resting_stop,
                ref_px,
                Currency::USD,
                &CostModel::none(),
                &test_risk(),
            )
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Accepted { .. }));

        // StopLimit triggered (ref=100 >= trigger=98) but not marketable (ref=100 > limit=95) rests as Limit.
        let sl_order = OrderIntent::Submit {
            client_order_id: "sl-rest-1".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(2)),
            order_type: OrderType::StopLimit {
                trigger: Price::try_new(dec!(98)).unwrap(),
                limit: Price::try_new(dec!(95)).unwrap(),
            },
            tif: TimeInForce::Gtc,
        };
        let ev = paper
            .execute_order(
                &sl_order,
                ref_px,
                Currency::USD,
                &CostModel::none(),
                &test_risk(),
            )
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Accepted { .. }));
        let stored_ot: String = paper
            .conn
            .query_row(
                "SELECT order_type FROM orders WHERE client_order_id = 'sl-rest-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(matches!(
            serde_json::from_str::<OrderType>(&stored_ot).unwrap(),
            OrderType::Limit { price } if price == Price::try_new(dec!(95)).unwrap()
        ));

        // Marketable buy limit @ 105 when ref is 100 fills immediately at ref_px (100).
        let mktable_buy = OrderIntent::Submit {
            client_order_id: "lim-fill-1".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(2)),
            order_type: OrderType::Limit {
                price: Price::try_new(dec!(105)).unwrap(),
            },
            tif: TimeInForce::Gtc,
        };
        let ev = paper
            .execute_order(
                &mktable_buy,
                ref_px,
                Currency::USD,
                &CostModel::none(),
                &test_risk(),
            )
            .unwrap();
        match ev {
            ExecutionEvent::Filled(f) => assert_eq!(f.fill_price, ref_px),
            other => panic!("expected immediate fill, got {other:?}"),
        }

        // Amend with kill switch armed is rejected and leaves resting order unchanged.
        let mut armed = test_risk();
        armed.kill_switch_armed = true;
        let amend_armed = OrderIntent::Amend {
            client_order_id: "lim-rest-1".into(),
            instrument: inst.clone(),
            new_qty: Some(Qty::new(dec!(20))),
            new_limit: None,
        };
        let ev = paper
            .execute_order(
                &amend_armed,
                ref_px,
                Currency::USD,
                &CostModel::none(),
                &armed,
            )
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Rejected { .. }));

        // Amend exceeding max_order_notional against effective order (qty=10 * new_limit=120 = 1200 > 1000) is rejected.
        let mut tight = test_risk();
        tight.max_order_notional = dec!(1000);
        let amend_px = OrderIntent::Amend {
            client_order_id: "lim-rest-1".into(),
            instrument: inst.clone(),
            new_qty: None,
            new_limit: Some(Price::try_new(dec!(120)).unwrap()),
        };
        let ev = paper
            .execute_order(&amend_px, ref_px, Currency::USD, &CostModel::none(), &tight)
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Rejected { .. }));
        let saved_qty: String = paper
            .conn
            .query_row(
                "SELECT qty FROM orders WHERE client_order_id = 'lim-rest-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(saved_qty, "10");

        // Invalid amend (qty <= 0) returns Err.
        let bad_amend = OrderIntent::Amend {
            client_order_id: "lim-rest-1".into(),
            instrument: inst.clone(),
            new_qty: Some(Qty::new(dec!(0))),
            new_limit: None,
        };
        assert!(
            paper
                .execute_order(
                    &bad_amend,
                    ref_px,
                    Currency::USD,
                    &CostModel::none(),
                    &test_risk()
                )
                .is_err()
        );

        // Valid amend succeeds and persists atomically.
        let ok_amend = OrderIntent::Amend {
            client_order_id: "lim-rest-1".into(),
            instrument: inst,
            new_qty: Some(Qty::new(dec!(8))),
            new_limit: Some(Price::try_new(dec!(94)).unwrap()),
        };
        let ev = paper
            .execute_order(
                &ok_amend,
                ref_px,
                Currency::USD,
                &CostModel::none(),
                &test_risk(),
            )
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Accepted { .. }));
        let saved_qty: String = paper
            .conn
            .query_row(
                "SELECT qty FROM orders WHERE client_order_id = 'lim-rest-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(saved_qty, "8");
    }

    #[test]
    fn paper_amend_stop_with_new_limit_preserves_trigger_as_stop_limit() {
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        paper
            .deposit(Money::new(dec!(10000), Currency::USD))
            .unwrap();
        let inst: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let ref_px = Price::try_new(dec!(100)).unwrap();

        let stop_order = OrderIntent::Submit {
            client_order_id: "stop-amend-1".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(2)),
            order_type: OrderType::Stop {
                trigger: Price::try_new(dec!(105)).unwrap(),
            },
            tif: TimeInForce::Day,
        };
        let ev = paper
            .execute_order(
                &stop_order,
                ref_px,
                Currency::USD,
                &CostModel::none(),
                &test_risk(),
            )
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Accepted { .. }));

        let amend = OrderIntent::Amend {
            client_order_id: "stop-amend-1".into(),
            instrument: inst,
            new_qty: None,
            new_limit: Some(Price::try_new(dec!(106)).unwrap()),
        };
        let ev = paper
            .execute_order(
                &amend,
                ref_px,
                Currency::USD,
                &CostModel::none(),
                &test_risk(),
            )
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Accepted { .. }));

        let ot_json: String = paper
            .conn
            .query_row(
                "SELECT order_type FROM orders WHERE client_order_id = 'stop-amend-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let saved_ot: OrderType = serde_json::from_str(&ot_json).unwrap();
        assert_eq!(
            saved_ot,
            OrderType::StopLimit {
                trigger: Price::try_new(dec!(105)).unwrap(),
                limit: Price::try_new(dec!(106)).unwrap(),
            }
        );
    }

    #[test]
    fn paper_backplane_serializes_concurrent_handles_and_restores_daily_pnl() {
        // Pin a fixed midday UTC timestamp so the test never flakes across midnight.
        const TEST_NOW_NS: i64 = 20_000 * NS_PER_UTC_DAY + 12 * 3_600 * 1_000_000_000;
        let dir = std::env::temp_dir().join(format!(
            "stockwise_paper_conc_{}_{}",
            std::process::id(),
            WallClock::new().now_ns()
        ));
        let db_path = dir.join("paper.db");
        let aapl: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let msft: InstrumentId = "ALPACA:MSFT".parse().unwrap();

        let mut h1 = PaperBackplane::open(&db_path).unwrap();
        h1.deposit(Money::new(dec!(10000), Currency::USD)).unwrap();
        // Open h2 BEFORE h1 executes so h2's in-memory ledger is stale.
        let mut h2 = PaperBackplane::open(&db_path).unwrap();

        let risk = RiskLimits {
            max_order_notional: dec!(10000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(100),
            kill_switch_armed: false,
        };

        // h1 buys 10 AAPL @ 100 and sells 10 @ 85 => cash = 9850, daily realized P&L = -150 (breaches -100)
        let buy1 = OrderIntent::Submit {
            client_order_id: "c-buy-1".into(),
            instrument: aapl.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        let sell1 = OrderIntent::Submit {
            client_order_id: "c-sell-1".into(),
            instrument: aapl.clone(),
            side: Side::Sell,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        h1.execute_order_at(
            &buy1,
            Price::try_new(dec!(100)).unwrap(),
            Currency::USD,
            &CostModel::none(),
            &risk,
            None,
            TEST_NOW_NS,
        )
        .unwrap();
        h1.execute_order_at(
            &sell1,
            Price::try_new(dec!(85)).unwrap(),
            Currency::USD,
            &CostModel::none(),
            &risk,
            None,
            TEST_NOW_NS,
        )
        .unwrap();

        // Stale handle h2 MUST see h1's daily loss after BEGIN IMMEDIATE reload and reject!
        let buy2 = OrderIntent::Submit {
            client_order_id: "c-buy-2".into(),
            instrument: msft.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(1)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        let ev = h2
            .execute_order_at(
                &buy2,
                Price::try_new(dec!(200)).unwrap(),
                Currency::USD,
                &CostModel::none(),
                &risk,
                None,
                TEST_NOW_NS,
            )
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Rejected { .. }));

        // With a wider daily-loss limit, h2 reloads h1's cash (9850) instead of overwriting with stale 10000.
        let wide_risk = RiskLimits {
            max_daily_loss: dec!(5000),
            ..risk
        };
        let buy3 = OrderIntent::Submit {
            client_order_id: "c-buy-3".into(),
            instrument: msft.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(2)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        let ev = h2
            .execute_order_at(
                &buy3,
                Price::try_new(dec!(200)).unwrap(),
                Currency::USD,
                &CostModel::none(),
                &wide_risk,
                None,
                TEST_NOW_NS,
            )
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Filled(_)));
        assert_eq!(h2.ledger().cash_balance(Currency::USD).amount, dec!(9450));

        // Verify reload_ledger_at restores the pinned day's daily realized P&L (-150).
        let mut reopened = PaperBackplane::open(&db_path).unwrap();
        reopened.reload_ledger_at(TEST_NOW_NS).unwrap();
        assert_eq!(reopened.ledger().daily_pnl(Currency::USD), dec!(-150));

        // Multi-symbol order without a live mark for open MSFT must fail with MissingReferencePrice.
        let buy_aapl_again = OrderIntent::Submit {
            client_order_id: "c-buy-4".into(),
            instrument: aapl,
            side: Side::Buy,
            qty: Qty::new(dec!(1)),
            order_type: OrderType::Market,
            tif: TimeInForce::Ioc,
        };
        let err = h2
            .execute_order_at(
                &buy_aapl_again,
                Price::try_new(dec!(100)).unwrap(),
                Currency::USD,
                &CostModel::none(),
                &wide_risk,
                None,
                TEST_NOW_NS,
            )
            .unwrap_err();
        assert!(matches!(err, EngineError::MissingReferencePrice(ref i) if *i == msft));

        // Providing live mark for open MSFT via marks succeeds.
        let mut marks = BTreeMap::new();
        marks.insert(msft, Price::try_new(dec!(200)).unwrap());
        let ev = h2
            .execute_order_at(
                &buy_aapl_again,
                Price::try_new(dec!(100)).unwrap(),
                Currency::USD,
                &CostModel::none(),
                &wide_risk,
                Some(&marks),
                TEST_NOW_NS,
            )
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Filled(_)));

        // Move old fills back by 2 UTC days and verify reload resets daily_pnl to 0.
        let two_days_ago = TEST_NOW_NS - 2 * NS_PER_UTC_DAY;
        h2.conn
            .execute("UPDATE fills SET ts_ns = ?1", params![two_days_ago])
            .unwrap();
        h2.reload_ledger_at(TEST_NOW_NS).unwrap();
        assert_eq!(h2.ledger().daily_pnl(Currency::USD), dec!(0));

        // Verify fills_for_order & recent_fills_filtered filter BEFORE limiting.
        let filtered = h2.fills_for_order("c-buy-1").unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].client_order_id, "c-buy-1");
        let filtered_lim = h2.recent_fills_filtered(Some("c-buy-1"), 1).unwrap();
        assert_eq!(filtered_lim.len(), 1);
        assert_eq!(filtered_lim[0].client_order_id, "c-buy-1");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn paper_backplane_authorizes_triggered_stop_at_execution_price() {
        let mut paper = PaperBackplane::open_in_memory().unwrap();
        paper
            .deposit(Money::new(dec!(50000), Currency::USD))
            .unwrap();
        let inst: InstrumentId = "ALPACA:AAPL".parse().unwrap();
        let risk = RiskLimits {
            max_order_notional: dec!(1500),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(10000),
            kill_switch_armed: false,
        };

        // Stop triggered at 100, fills at gap-up reference price 200 -> 10 * 200 = 2000 > 1500 -> rejected!
        let stop_buy = OrderIntent::Submit {
            client_order_id: "stp-gap-1".into(),
            instrument: inst.clone(),
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Stop {
                trigger: Price::try_new(dec!(100)).unwrap(),
            },
            tif: TimeInForce::Gtc,
        };
        let ev = paper
            .execute_order(
                &stop_buy,
                Price::try_new(dec!(200)).unwrap(),
                Currency::USD,
                &CostModel::none(),
                &risk,
            )
            .unwrap();
        match ev {
            ExecutionEvent::Rejected { reason, .. } => {
                assert!(reason.contains("2000"), "unexpected reason: {reason}");
            }
            other => panic!("expected Rejection on gap-up stop fill, got {other:?}"),
        }
        assert!(paper.recent_fills(10).unwrap().is_empty());

        // Untriggered stop (ref = 90 < trigger = 100) still rests because 10 * 100 <= 1500.
        let stop_rest = OrderIntent::Submit {
            client_order_id: "stp-rest-ok".into(),
            instrument: inst,
            side: Side::Buy,
            qty: Qty::new(dec!(10)),
            order_type: OrderType::Stop {
                trigger: Price::try_new(dec!(100)).unwrap(),
            },
            tif: TimeInForce::Gtc,
        };
        let ev = paper
            .execute_order(
                &stop_rest,
                Price::try_new(dec!(90)).unwrap(),
                Currency::USD,
                &CostModel::none(),
                &risk,
            )
            .unwrap();
        assert!(matches!(ev, ExecutionEvent::Accepted { .. }));
    }
}
