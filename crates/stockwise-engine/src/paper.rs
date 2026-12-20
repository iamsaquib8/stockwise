//! SQLite WAL-backed `PaperBackplane` persisting cash balances, orders, and fills.

use crate::costs::CostModel;
use crate::error::EngineError;
use crate::ledger::PortfolioLedger;
use crate::risk_gate::RiskGate;
use rusqlite::{Connection, OptionalExtension, params};
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::path::Path;
use std::str::FromStr;
use stockwise_bus::{Clock, WallClock};
use stockwise_types::{
    Currency, ExecutionEvent, Fill, InstrumentId, Money, OrderIntent, OrderType, Position, Price,
    Qty, RiskLimits, Side,
};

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
            std::fs::create_dir_all(parent).map_err(|source| EngineError::Io {
                path: parent.display().to_string(),
                source,
            })?;
        }
        let conn = Connection::open(path)?;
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
        let current = self.ledger.cash_balance(money.currency);
        let updated = current.checked_add(money)?;
        self.conn.execute(
            "INSERT INTO cash (currency, amount) VALUES (?1, ?2)
             ON CONFLICT(currency) DO UPDATE SET amount = excluded.amount",
            params![
                encode_currency(updated.currency),
                updated.amount.to_string()
            ],
        )?;
        self.ledger.set_cash(updated);
        Ok(())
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
        risk.validate()?;
        let now_ns = WallClock::new().now_ns();

        match intent {
            OrderIntent::Cancel {
                client_order_id, ..
            } => self.cancel_order(client_order_id),
            OrderIntent::Amend {
                client_order_id,
                new_qty,
                new_limit,
                ..
            } => {
                let status: Option<String> = self
                    .conn
                    .query_row(
                        "SELECT status FROM orders WHERE client_order_id = ?1",
                        params![client_order_id],
                        |r| r.get(0),
                    )
                    .optional()?;
                match status.as_deref() {
                    Some("open") | Some("accepted") => {
                        let venue_order_id: String = self.conn.query_row(
                            "SELECT venue_order_id FROM orders WHERE client_order_id = ?1",
                            params![client_order_id],
                            |r| r.get(0),
                        )?;
                        if let Some(q) = new_qty {
                            self.conn.execute(
                                "UPDATE orders SET qty = ?1 WHERE client_order_id = ?2",
                                params![q.as_decimal().to_string(), client_order_id],
                            )?;
                        }
                        if let Some(lim) = new_limit {
                            let ot_json = serde_json::to_string(&OrderType::Limit { price: *lim })?;
                            self.conn.execute(
                                "UPDATE orders SET order_type = ?1 WHERE client_order_id = ?2",
                                params![ot_json, client_order_id],
                            )?;
                        }
                        Ok(ExecutionEvent::Accepted {
                            client_order_id: client_order_id.clone(),
                            venue_order_id,
                        })
                    }
                    Some(other) => Ok(ExecutionEvent::Rejected {
                        client_order_id: client_order_id.clone(),
                        reason: format!("cannot amend order in status {other}"),
                    }),
                    None => Err(EngineError::OrderNotFound(client_order_id.clone())),
                }
            }
            OrderIntent::Submit {
                client_order_id,
                instrument,
                side,
                qty,
                order_type,
                tif,
            } => {
                let mut marks = BTreeMap::new();
                marks.insert(instrument.clone(), reference_price);
                let mut gate = RiskGate::new(*risk);
                if let Err(reason) = gate.check_order(
                    intent,
                    Some(reference_price),
                    Decimal::ONE,
                    currency,
                    &self.ledger,
                    &marks,
                    now_ns,
                ) {
                    let venue_order_id = self.next_venue_order_id();
                    let ot_json = serde_json::to_string(order_type)?;
                    let tif_json = serde_json::to_string(tif)?;
                    self.conn.execute(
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
                    return Ok(ExecutionEvent::Rejected {
                        client_order_id: client_order_id.clone(),
                        reason: reason.to_string(),
                    });
                }

                let base_px = match order_type {
                    OrderType::Market => reference_price,
                    OrderType::Limit { price } => *price,
                    OrderType::Stop { trigger } => *trigger,
                    OrderType::StopLimit { limit, .. } => *limit,
                };
                let fill_px = match order_type {
                    OrderType::Limit { .. } => base_px,
                    _ => cost_model.try_fill_price(*side, base_px).ok_or(
                        EngineError::InvalidSlippage {
                            side: *side,
                            price: base_px.as_decimal(),
                            slippage_bps: cost_model.slippage_bps,
                        },
                    )?,
                };
                let fee = cost_model.compute_fees(*side, fill_px, *qty, Decimal::ONE, currency);
                let venue_order_id = self.next_venue_order_id();
                let fill = Fill {
                    client_order_id: client_order_id.clone(),
                    venue_order_id: venue_order_id.clone(),
                    instrument: instrument.clone(),
                    side: *side,
                    fill_price: fill_px,
                    fill_qty: *qty,
                    fee,
                    ts_ns: now_ns,
                };

                // Apply to a staged clone so any validation error leaves DB & memory untouched.
                let mut staged = self.ledger.clone();
                staged.apply_fill(&fill, currency, Decimal::ONE)?;
                let new_cash = staged.cash_balance(currency);

                let ot_json = serde_json::to_string(order_type)?;
                let tif_json = serde_json::to_string(tif)?;
                let tx = self.conn.transaction()?;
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

                self.ledger = staged;
                Ok(ExecutionEvent::Filled(fill))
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

    /// Cancel an open/accepted order by `client_order_id` in the SQLite orders table.
    pub fn cancel_order(&mut self, client_order_id: &str) -> Result<ExecutionEvent, EngineError> {
        let status: Option<String> = self
            .conn
            .query_row(
                "SELECT status FROM orders WHERE client_order_id = ?1",
                params![client_order_id],
                |r| r.get(0),
            )
            .optional()?;
        match status.as_deref() {
            Some("open") | Some("accepted") => {
                self.conn.execute(
                    "UPDATE orders SET status = 'cancelled' WHERE client_order_id = ?1",
                    params![client_order_id],
                )?;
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
        let mut ledger = PortfolioLedger::new();
        for balance in self.cash_balances()? {
            ledger.set_cash(balance);
        }

        let max_id: i64 =
            self.conn
                .query_row("SELECT COALESCE(MAX(id), 0) FROM fills", [], |r| r.get(0))?;
        let order_count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM orders", [], |r| r.get(0))?;
        self.fill_seq = max_id.max(order_count).max(0) as u64;

        let mut stmt = self.conn.prepare(
            "SELECT client_order_id, venue_order_id, instrument, side, fill_price, fill_qty, fee_amount, fee_currency, ts_ns
             FROM fills
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], |row| Ok(row_to_fill(row)))?;
        for item in rows {
            let fill = item??;
            let pos = ledger
                .positions
                .entry(fill.instrument.clone())
                .or_insert_with(|| {
                    Position::new(fill.instrument.clone(), fill.fee.currency, Decimal::ONE)
                });
            let _ = pos.apply_fill(&fill)?;
            ledger.fills.push(fill);
        }

        self.ledger = ledger;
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
}
