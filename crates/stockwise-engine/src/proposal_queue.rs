//! Persistent approval queue for semi-automated trading (`stockwise run --propose`).
//!
//! Strategies evaluate rules through the exact same signal, sizing, cost, and risk-gate pipeline
//! as `run`, then stage resulting buy/sell proposals here instead of submitting orders directly.
//! A human reviews the exact `Decimal` broker charges, break-even price, and risk-gate verdict,
//! then approves or rejects each proposal explicitly.

use crate::costs::Charges;
use crate::error::EngineError;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;
use stockwise_types::{Currency, InstrumentId, OrderType, Side, private_fs};

/// Default file name of the SQLite approval queue database.
pub const QUEUE_FILE: &str = "approval_queue.db";

/// Default expiry window for a staged proposal: 24 hours.
pub const DEFAULT_TTL_NS: i64 = 24 * 60 * 60 * 1_000_000_000;

/// Schema version stored in `PRAGMA user_version`.
const FORMAT: i64 = 1;

const SCHEMA: &str = "
CREATE TABLE proposals (
    seq                 INTEGER PRIMARY KEY AUTOINCREMENT,
    id                  TEXT NOT NULL UNIQUE,
    strategy            TEXT NOT NULL,
    instrument          TEXT NOT NULL,
    side                TEXT NOT NULL,
    qty                 TEXT NOT NULL,
    reference_price     TEXT NOT NULL,
    currency            TEXT NOT NULL,
    order_type_json     TEXT NOT NULL,
    cost_model          TEXT NOT NULL,
    charges_json        TEXT NOT NULL,
    fees                TEXT NOT NULL,
    exit_fees           TEXT NOT NULL,
    breakeven_price     TEXT,
    risk_verdict_json   TEXT NOT NULL,
    rationale           TEXT NOT NULL,
    status              TEXT NOT NULL,
    created_ns          INTEGER NOT NULL,
    expires_ns          INTEGER NOT NULL,
    decided_ns          INTEGER,
    decision_reason     TEXT,
    execution_order_id  TEXT
);
CREATE INDEX idx_proposals_status ON proposals(status, expires_ns);
CREATE INDEX idx_proposals_dedup ON proposals(status, strategy, instrument, side, qty, order_type_json);
PRAGMA user_version = 1;
";

/// Lifecycle state of a staged order proposal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProposalStatus {
    /// Waiting for human approval or rejection.
    Pending,
    /// Claimed by an in-flight approval before submission to the paper account.
    Approving,
    /// Approved by a human and submitted to the paper account (or staged for practice).
    Approved,
    /// Explicitly dismissed by a human.
    Rejected,
    /// Passed `expires_ns` without human action.
    Expired,
}

impl ProposalStatus {
    /// Stable lowercase identifier for SQLite, CLI flags, JSON, and CSV.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approving => "approving",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Expired => "expired",
        }
    }
}

impl std::fmt::Display for ProposalStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ProposalStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "pending" => Ok(Self::Pending),
            "approving" => Ok(Self::Approving),
            "approved" => Ok(Self::Approved),
            "rejected" => Ok(Self::Rejected),
            "expired" => Ok(Self::Expired),
            other => Err(format!(
                "unknown proposal status `{other}` (expected pending, approving, approved, rejected, or expired)"
            )),
        }
    }
}

/// Result of running the pre-trade `RiskGate` on a proposed order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "lowercase")]
pub enum RiskVerdict {
    /// Passed all configured risk limits when staged.
    Allowed,
    /// Blocked by the risk gate when staged; cannot be approved directly.
    Rejected { reason: String },
}

impl RiskVerdict {
    /// Whether the risk gate allowed this proposal.
    #[must_use]
    pub const fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed)
    }

    /// Short human-readable summary.
    #[must_use]
    pub fn summary(&self) -> String {
        match self {
            Self::Allowed => "allowed".to_string(),
            Self::Rejected { reason } => format!("rejected: {reason}"),
        }
    }
}

/// A single staged order proposal awaiting (or past) human review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proposal {
    /// Unique human-friendly identifier (e.g. `prop-1`).
    pub id: String,
    /// Strategy name that generated the signal.
    pub strategy: String,
    /// Target instrument.
    pub instrument: InstrumentId,
    /// Buy or sell.
    pub side: Side,
    /// Exact order quantity.
    pub qty: Decimal,
    /// Reference price used for sizing, fee estimation, and risk checks.
    pub reference_price: Decimal,
    /// Settlement currency of all monetary amounts below.
    pub currency: Currency,
    /// Market, limit, stop, or stop-limit terms.
    pub order_type: OrderType,
    /// Cost model preset name (e.g. `groww`, `zerodha`, `us-zero`, `uk-shares`).
    pub cost_model: String,
    /// Exact itemized `Decimal` charges.
    pub charges: Charges,
    /// Total estimated charges, rounded as on a fill.
    pub fees: Decimal,
    /// Estimated charges to close the position again at `reference_price`.
    pub exit_fees: Decimal,
    /// Price at which closing recovers `fees + exit_fees`.
    pub breakeven_price: Option<Decimal>,
    /// Pre-trade risk-gate verdict at staging time.
    pub risk_verdict: RiskVerdict,
    /// Signal rationale or explanation for why this order was proposed.
    pub rationale: String,
    /// Current lifecycle state.
    pub status: ProposalStatus,
    /// Creation timestamp (UTC nanoseconds).
    pub created_ns: i64,
    /// Expiry timestamp (UTC nanoseconds).
    pub expires_ns: i64,
    /// Timestamp when approved, rejected, or expired (UTC nanoseconds).
    pub decided_ns: Option<i64>,
    /// Reason for rejection or expiry.
    pub decision_reason: Option<String>,
    /// Order ID created on the paper account when approved.
    pub execution_order_id: Option<String>,
}

impl Proposal {
    /// Lowercase order side label (`buy` or `sell`).
    #[must_use]
    pub const fn side_str(&self) -> &'static str {
        side_to_str(self.side)
    }
}

/// Input parameters to stage a new proposal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewProposal {
    pub strategy: String,
    pub instrument: InstrumentId,
    pub side: Side,
    pub qty: Decimal,
    pub reference_price: Decimal,
    pub currency: Currency,
    pub order_type: OrderType,
    pub cost_model: String,
    pub charges: Charges,
    pub fees: Decimal,
    pub exit_fees: Decimal,
    pub breakeven_price: Option<Decimal>,
    pub risk_verdict: RiskVerdict,
    pub rationale: String,
    pub created_ns: i64,
    pub expires_ns: i64,
}

/// Result of attempting to stage a proposal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageOutcome {
    /// Newly written to the approval queue.
    Staged(Proposal),
    /// Suppressed because an identical pending (unexpired) proposal already exists.
    Duplicate(Proposal),
}

/// Default approval-queue database path under `stockwise_types::folders::data_dir()`.
#[must_use]
pub fn default_path() -> PathBuf {
    stockwise_types::folders::data_dir().join(QUEUE_FILE)
}

/// Approval-queue database path beside a specific paper ledger database.
#[must_use]
pub fn path_beside(paper_db: &Path) -> PathBuf {
    paper_db.with_file_name(QUEUE_FILE)
}

/// Persistent SQLite-backed approval queue.
pub struct ProposalQueue {
    conn: Connection,
}

impl ProposalQueue {
    /// Open or create the approval queue at `path`.
    pub fn open(path: &Path) -> Result<Self, EngineError> {
        if let Some(parent) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            private_fs::create_dir_all(parent).map_err(|source| EngineError::Io {
                path: parent.display().to_string(),
                source,
            })?;
        }
        private_fs::prepare_sqlite(path);
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        if user_version(&conn)? == 0 {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if user_version(&tx)? == 0 {
                tx.execute_batch(SCHEMA)?;
            }
            tx.commit()?;
        }
        Ok(Self { conn })
    }

    /// Open an existing approval queue strictly read-only. Returns `Ok(None)` if the file does
    /// not exist yet.
    pub fn open_read_only(path: &Path) -> Result<Option<Self>, EngineError> {
        if !path.exists() {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        if user_version(&conn)? < FORMAT {
            return Ok(None);
        }
        Ok(Some(Self { conn }))
    }

    /// Open an in-memory approval queue (for unit tests).
    pub fn open_in_memory() -> Result<Self, EngineError> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self { conn })
    }

    /// Mark all pending proposals with `expires_ns <= now_ns` as `expired`.
    pub fn expire_due(&self, now_ns: i64) -> Result<usize, EngineError> {
        let changed = self.conn.execute(
            "UPDATE proposals
             SET status = 'expired',
                 decided_ns = ?1,
                 decision_reason = 'expired before human approval'
             WHERE status = 'pending' AND expires_ns <= ?1",
            params![now_ns],
        )?;
        Ok(changed)
    }

    /// Stage a new proposal, expiring stale entries first and suppressing an identical active
    /// pending proposal (`strategy`, `instrument`, `side`, `qty`, `order_type`).
    pub fn stage(&mut self, new: NewProposal) -> Result<StageOutcome, EngineError> {
        if new.qty <= Decimal::ZERO {
            return Err(EngineError::InvalidParameter {
                name: "qty",
                detail: "proposed quantity must be positive".into(),
            });
        }
        if new.reference_price <= Decimal::ZERO {
            return Err(EngineError::InvalidParameter {
                name: "reference_price",
                detail: "proposed reference price must be positive".into(),
            });
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE proposals
             SET status = 'expired',
                 decided_ns = ?1,
                 decision_reason = 'expired before human approval'
             WHERE status = 'pending' AND expires_ns <= ?1",
            params![new.created_ns],
        )?;
        let order_type_json =
            serde_json::to_string(&new.order_type).map_err(|e| EngineError::InvalidParameter {
                name: "order_type",
                detail: format!("order_type json: {e}"),
            })?;
        let side_str = side_to_str(new.side);
        let qty_str = new.qty.normalize().to_string();
        let inst_str = new.instrument.to_string();

        if let Some(existing) = tx
            .query_row(
                "SELECT id, strategy, instrument, side, qty, reference_price, currency,
                        order_type_json, cost_model, charges_json, fees, exit_fees,
                        breakeven_price, risk_verdict_json, rationale, status,
                        created_ns, expires_ns, decided_ns, decision_reason, execution_order_id
                 FROM proposals
                 WHERE status = 'pending'
                   AND strategy = ?1
                   AND instrument = ?2
                   AND side = ?3
                   AND qty = ?4
                   AND order_type_json = ?5
                 ORDER BY seq DESC
                 LIMIT 1",
                params![
                    &new.strategy,
                    &inst_str,
                    side_str,
                    &qty_str,
                    &order_type_json
                ],
                row_to_proposal,
            )
            .optional()?
        {
            tx.commit()?;
            return Ok(StageOutcome::Duplicate(existing));
        }

        let charges_json =
            serde_json::to_string(&new.charges).map_err(|e| EngineError::InvalidParameter {
                name: "charges",
                detail: format!("charges json: {e}"),
            })?;
        let risk_verdict_json = serde_json::to_string(&new.risk_verdict).map_err(|e| {
            EngineError::InvalidParameter {
                name: "risk_verdict",
                detail: format!("risk_verdict json: {e}"),
            }
        })?;
        let currency_str = new.currency.code();
        let ref_price_str = new.reference_price.normalize().to_string();
        let fees_str = new.fees.to_string();
        let exit_fees_str = new.exit_fees.to_string();
        let breakeven_str = new.breakeven_price.map(|d| d.to_string());
        let temp_id = format!("__tmp-{}", new.created_ns);

        tx.execute(
            "INSERT INTO proposals (
                id, strategy, instrument, side, qty, reference_price, currency,
                order_type_json, cost_model, charges_json, fees, exit_fees,
                breakeven_price, risk_verdict_json, rationale, status,
                created_ns, expires_ns
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, 'pending', ?16, ?17)",
            params![
                temp_id,
                new.strategy,
                inst_str,
                side_str,
                qty_str,
                ref_price_str,
                currency_str,
                order_type_json,
                new.cost_model,
                charges_json,
                fees_str,
                exit_fees_str,
                breakeven_str,
                risk_verdict_json,
                new.rationale,
                new.created_ns,
                new.expires_ns,
            ],
        )?;
        let seq = tx.last_insert_rowid();
        let id = format!("prop-{seq}");
        tx.execute(
            "UPDATE proposals SET id = ?1 WHERE seq = ?2",
            params![&id, seq],
        )?;
        tx.commit()?;

        Ok(StageOutcome::Staged(Proposal {
            id,
            strategy: new.strategy,
            instrument: new.instrument,
            side: new.side,
            qty: new.qty.normalize(),
            reference_price: new.reference_price.normalize(),
            currency: new.currency,
            order_type: new.order_type,
            cost_model: new.cost_model,
            charges: new.charges,
            fees: new.fees,
            exit_fees: new.exit_fees,
            breakeven_price: new.breakeven_price,
            risk_verdict: new.risk_verdict,
            rationale: new.rationale,
            status: ProposalStatus::Pending,
            created_ns: new.created_ns,
            expires_ns: new.expires_ns,
            decided_ns: None,
            decision_reason: None,
            execution_order_id: None,
        }))
    }

    /// List proposals ordered newest first. Expires overdue pending proposals before querying.
    pub fn list(
        &self,
        status: Option<ProposalStatus>,
        now_ns: i64,
    ) -> Result<Vec<Proposal>, EngineError> {
        let _ = self.expire_due(now_ns)?;
        self.list_read_only(status, now_ns)
    }

    /// Read proposals without writing to SQLite. Any `pending` row past `expires_ns` is projected
    /// as `expired` in the returned view.
    pub fn list_read_only(
        &self,
        status: Option<ProposalStatus>,
        now_ns: i64,
    ) -> Result<Vec<Proposal>, EngineError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, strategy, instrument, side, qty, reference_price, currency,
                    order_type_json, cost_model, charges_json, fees, exit_fees,
                    breakeven_price, risk_verdict_json, rationale, status,
                    created_ns, expires_ns, decided_ns, decision_reason, execution_order_id
             FROM proposals
             ORDER BY seq DESC",
        )?;
        let rows = stmt.query_map([], row_to_proposal)?;
        let mut out = Vec::new();
        for row in rows {
            let mut p = row?;
            if p.status == ProposalStatus::Pending && p.expires_ns <= now_ns {
                p.status = ProposalStatus::Expired;
                p.decided_ns = Some(p.expires_ns);
                p.decision_reason = Some("expired before human approval".into());
            }
            if status.is_none_or(|want| p.status == want) {
                out.push(p);
            }
        }
        Ok(out)
    }

    /// Fetch a single proposal by ID without mutating storage.
    pub fn get_read_only(&self, id: &str, now_ns: i64) -> Result<Option<Proposal>, EngineError> {
        let mut proposal = self
            .conn
            .query_row(
                "SELECT id, strategy, instrument, side, qty, reference_price, currency,
                        order_type_json, cost_model, charges_json, fees, exit_fees,
                        breakeven_price, risk_verdict_json, rationale, status,
                        created_ns, expires_ns, decided_ns, decision_reason, execution_order_id
                 FROM proposals
                 WHERE id = ?1",
                params![id],
                row_to_proposal,
            )
            .optional()?;
        if let Some(p) = &mut proposal
            && p.status == ProposalStatus::Pending
            && p.expires_ns <= now_ns
        {
            p.status = ProposalStatus::Expired;
            p.decided_ns = Some(p.expires_ns);
            p.decision_reason = Some("expired before human approval".into());
        }
        Ok(proposal)
    }

    /// Atomically claim a pending, unexpired, risk-allowed proposal by transitioning it to
    /// `approving` inside an `IMMEDIATE` transaction before submitting it to the paper account.
    ///
    /// Call [`Self::finish_approval`] after submission succeeds, or [`Self::abort_approval`] if
    /// submission fails or is rejected without creating an order.
    pub fn begin_approval(&mut self, id: &str, now_ns: i64) -> Result<Proposal, EngineError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE proposals
             SET status = 'expired',
                 decided_ns = ?1,
                 decision_reason = 'expired before human approval'
             WHERE status = 'pending' AND expires_ns <= ?1",
            params![now_ns],
        )?;
        let Some(mut p) = tx
            .query_row(
                "SELECT id, strategy, instrument, side, qty, reference_price, currency,
                        order_type_json, cost_model, charges_json, fees, exit_fees,
                        breakeven_price, risk_verdict_json, rationale, status,
                        created_ns, expires_ns, decided_ns, decision_reason, execution_order_id
                 FROM proposals
                 WHERE id = ?1",
                params![id],
                row_to_proposal,
            )
            .optional()?
        else {
            return Err(EngineError::OrderNotFound(id.to_string()));
        };
        if p.status != ProposalStatus::Pending {
            return Err(EngineError::InvalidParameter {
                name: "proposal",
                detail: format!("proposal `{id}` is already {}", p.status),
            });
        }
        if let RiskVerdict::Rejected { reason } = &p.risk_verdict {
            return Err(EngineError::InvalidParameter {
                name: "proposal",
                detail: format!(
                    "proposal `{id}` was rejected by the risk gate ({reason}) and cannot be approved"
                ),
            });
        }
        let changed = tx.execute(
            "UPDATE proposals
             SET status = 'approving',
                 decided_ns = ?1
             WHERE id = ?2 AND status = 'pending'",
            params![now_ns, id],
        )?;
        if changed != 1 {
            return Err(EngineError::InvalidParameter {
                name: "proposal",
                detail: format!("proposal `{id}` could not be claimed for approval"),
            });
        }
        tx.commit()?;
        p.status = ProposalStatus::Approving;
        p.decided_ns = Some(now_ns);
        Ok(p)
    }

    /// Finalize an `approving` proposal as `approved` once the paper order has been submitted.
    pub fn finish_approval(
        &mut self,
        id: &str,
        now_ns: i64,
        execution_order_id: Option<String>,
    ) -> Result<Proposal, EngineError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(mut p) = tx
            .query_row(
                "SELECT id, strategy, instrument, side, qty, reference_price, currency,
                        order_type_json, cost_model, charges_json, fees, exit_fees,
                        breakeven_price, risk_verdict_json, rationale, status,
                        created_ns, expires_ns, decided_ns, decision_reason, execution_order_id
                 FROM proposals
                 WHERE id = ?1",
                params![id],
                row_to_proposal,
            )
            .optional()?
        else {
            return Err(EngineError::OrderNotFound(id.to_string()));
        };
        if p.status != ProposalStatus::Approving {
            return Err(EngineError::InvalidParameter {
                name: "proposal",
                detail: format!("proposal `{id}` is {}, not approving", p.status),
            });
        }
        tx.execute(
            "UPDATE proposals
             SET status = 'approved',
                 decided_ns = ?1,
                 decision_reason = NULL,
                 execution_order_id = ?2
             WHERE id = ?3 AND status = 'approving'",
            params![now_ns, &execution_order_id, id],
        )?;
        tx.commit()?;
        p.status = ProposalStatus::Approved;
        p.decided_ns = Some(now_ns);
        p.decision_reason = None;
        p.execution_order_id = execution_order_id;
        Ok(p)
    }

    /// Revert an `approving` proposal back to `pending` when submission failed or was rejected
    /// before creating an order, recording the optional failure reason for inspection.
    pub fn abort_approval(&mut self, id: &str, reason: Option<String>) -> Result<(), EngineError> {
        let reason_text = reason.filter(|r| !r.trim().is_empty());
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE proposals
             SET status = 'pending',
                 decided_ns = NULL,
                 decision_reason = ?1
             WHERE id = ?2 AND status = 'approving'",
            params![&reason_text, id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Mark a pending, unexpired, risk-allowed proposal as `approved`.
    pub fn approve(
        &mut self,
        id: &str,
        now_ns: i64,
        execution_order_id: Option<String>,
    ) -> Result<Proposal, EngineError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE proposals
             SET status = 'expired',
                 decided_ns = ?1,
                 decision_reason = 'expired before human approval'
             WHERE status = 'pending' AND expires_ns <= ?1",
            params![now_ns],
        )?;
        let Some(mut p) = tx
            .query_row(
                "SELECT id, strategy, instrument, side, qty, reference_price, currency,
                        order_type_json, cost_model, charges_json, fees, exit_fees,
                        breakeven_price, risk_verdict_json, rationale, status,
                        created_ns, expires_ns, decided_ns, decision_reason, execution_order_id
                 FROM proposals
                 WHERE id = ?1",
                params![id],
                row_to_proposal,
            )
            .optional()?
        else {
            return Err(EngineError::OrderNotFound(id.to_string()));
        };
        if p.status != ProposalStatus::Pending {
            return Err(EngineError::InvalidParameter {
                name: "proposal",
                detail: format!("proposal `{id}` is already {}", p.status),
            });
        }
        if let RiskVerdict::Rejected { reason } = &p.risk_verdict {
            return Err(EngineError::InvalidParameter {
                name: "proposal",
                detail: format!(
                    "proposal `{id}` was rejected by the risk gate ({reason}) and cannot be approved"
                ),
            });
        }
        tx.execute(
            "UPDATE proposals
             SET status = 'approved',
                 decided_ns = ?1,
                 execution_order_id = ?2
             WHERE id = ?3 AND status = 'pending'",
            params![now_ns, &execution_order_id, id],
        )?;
        tx.commit()?;
        p.status = ProposalStatus::Approved;
        p.decided_ns = Some(now_ns);
        p.execution_order_id = execution_order_id;
        Ok(p)
    }

    /// Mark a pending, unexpired proposal as `rejected` with an optional human reason.
    pub fn reject(
        &mut self,
        id: &str,
        now_ns: i64,
        reason: Option<String>,
    ) -> Result<Proposal, EngineError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE proposals
             SET status = 'expired',
                 decided_ns = ?1,
                 decision_reason = 'expired before human approval'
             WHERE status = 'pending' AND expires_ns <= ?1",
            params![now_ns],
        )?;
        let Some(mut p) = tx
            .query_row(
                "SELECT id, strategy, instrument, side, qty, reference_price, currency,
                        order_type_json, cost_model, charges_json, fees, exit_fees,
                        breakeven_price, risk_verdict_json, rationale, status,
                        created_ns, expires_ns, decided_ns, decision_reason, execution_order_id
                 FROM proposals
                 WHERE id = ?1",
                params![id],
                row_to_proposal,
            )
            .optional()?
        else {
            return Err(EngineError::OrderNotFound(id.to_string()));
        };
        if p.status != ProposalStatus::Pending {
            return Err(EngineError::InvalidParameter {
                name: "proposal",
                detail: format!("proposal `{id}` is already {}", p.status),
            });
        }
        let reason_text = reason.filter(|r| !r.trim().is_empty());
        tx.execute(
            "UPDATE proposals
             SET status = 'rejected',
                 decided_ns = ?1,
                 decision_reason = ?2
             WHERE id = ?3 AND status = 'pending'",
            params![now_ns, &reason_text, id],
        )?;
        tx.commit()?;
        p.status = ProposalStatus::Rejected;
        p.decided_ns = Some(now_ns);
        p.decision_reason = reason_text;
        Ok(p)
    }

    /// Number of currently pending (unexpired) proposals.
    pub fn pending_count_read_only(&self, now_ns: i64) -> Result<usize, EngineError> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM proposals WHERE status = 'pending' AND expires_ns > ?1",
            params![now_ns],
            |row| row.get(0),
        )?;
        Ok(usize::try_from(count).unwrap_or(0))
    }
}

fn user_version(conn: &Connection) -> Result<i64, EngineError> {
    Ok(conn.query_row("PRAGMA user_version", [], |row| row.get(0))?)
}

const fn side_to_str(side: Side) -> &'static str {
    match side {
        Side::Buy => "buy",
        Side::Sell => "sell",
    }
}

fn parse_side(raw: &str) -> Result<Side, rusqlite::Error> {
    match raw {
        "buy" => Ok(Side::Buy),
        "sell" => Ok(Side::Sell),
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            format!("invalid side `{other}`").into(),
        )),
    }
}

fn parse_decimal(col: usize, raw: String) -> Result<Decimal, rusqlite::Error> {
    Decimal::from_str(&raw).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(col, rusqlite::types::Type::Text, Box::new(e))
    })
}

fn parse_json<T: for<'de> Deserialize<'de>>(col: usize, raw: String) -> Result<T, rusqlite::Error> {
    serde_json::from_str(&raw).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(col, rusqlite::types::Type::Text, Box::new(e))
    })
}

fn row_to_proposal(row: &rusqlite::Row<'_>) -> Result<Proposal, rusqlite::Error> {
    let id: String = row.get(0)?;
    let strategy: String = row.get(1)?;
    let inst_raw: String = row.get(2)?;
    let instrument = InstrumentId::from_str(&inst_raw).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let side_raw: String = row.get(3)?;
    let side = parse_side(&side_raw)?;
    let qty = parse_decimal(4, row.get(4)?)?;
    let reference_price = parse_decimal(5, row.get(5)?)?;
    let currency_raw: String = row.get(6)?;
    let currency = Currency::from_str(&currency_raw).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let order_type: OrderType = parse_json(7, row.get(7)?)?;
    let cost_model: String = row.get(8)?;
    let charges: Charges = parse_json(9, row.get(9)?)?;
    let fees = parse_decimal(10, row.get(10)?)?;
    let exit_fees = parse_decimal(11, row.get(11)?)?;
    let breakeven_raw: Option<String> = row.get(12)?;
    let breakeven_price = breakeven_raw.map(|s| parse_decimal(12, s)).transpose()?;
    let risk_verdict: RiskVerdict = parse_json(13, row.get(13)?)?;
    let rationale: String = row.get(14)?;
    let status_raw: String = row.get(15)?;
    let status = ProposalStatus::from_str(&status_raw).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(15, rusqlite::types::Type::Text, e.into())
    })?;
    let created_ns: i64 = row.get(16)?;
    let expires_ns: i64 = row.get(17)?;
    let decided_ns: Option<i64> = row.get(18)?;
    let decision_reason: Option<String> = row.get(19)?;
    let execution_order_id: Option<String> = row.get(20)?;

    Ok(Proposal {
        id,
        strategy,
        instrument,
        side,
        qty,
        reference_price,
        currency,
        order_type,
        cost_model,
        charges,
        fees,
        exit_fees,
        breakeven_price,
        risk_verdict,
        rationale,
        status,
        created_ns,
        expires_ns,
        decided_ns,
        decision_reason,
        execution_order_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn sample(now_ns: i64, ttl_ns: i64) -> NewProposal {
        NewProposal {
            strategy: "sma-cross".into(),
            instrument: "NSE:INFY".parse().unwrap(),
            side: Side::Buy,
            qty: dec!(10),
            reference_price: dec!(1500),
            currency: Currency::INR,
            order_type: OrderType::Market,
            cost_model: "zerodha".into(),
            charges: Charges {
                brokerage: dec!(0),
                stt: dec!(15),
                exchange: dec!(0.4455),
                sebi: dec!(0.015),
                gst: dec!(0.08289),
                stamp: dec!(2.25),
                dp: dec!(0),
            },
            fees: dec!(17.79),
            exit_fees: dec!(30.93),
            breakeven_price: Some(dec!(1504.88)),
            risk_verdict: RiskVerdict::Allowed,
            rationale: "sma(20) crossed above sma(50)".into(),
            created_ns: now_ns,
            expires_ns: now_ns + ttl_ns,
        }
    }

    #[test]
    fn stage_deduplicates_identical_pending_proposals() {
        let mut q = ProposalQueue::open_in_memory().unwrap();
        let first = match q.stage(sample(1_000, 10_000)).unwrap() {
            StageOutcome::Staged(p) => p,
            StageOutcome::Duplicate(_) => panic!("expected staged"),
        };
        assert_eq!(first.id, "prop-1");
        assert_eq!(first.status, ProposalStatus::Pending);

        let second = q.stage(sample(2_000, 10_000)).unwrap();
        assert!(matches!(second, StageOutcome::Duplicate(p) if p.id == "prop-1"));

        // Different quantity creates a new proposal.
        let mut bigger = sample(3_000, 10_000);
        bigger.qty = dec!(20);
        assert!(matches!(q.stage(bigger).unwrap(), StageOutcome::Staged(p) if p.id == "prop-2"));
        assert_eq!(
            q.list(Some(ProposalStatus::Pending), 3_000).unwrap().len(),
            2
        );
    }

    #[test]
    fn expired_proposals_cannot_be_approved_and_allow_restaging() {
        let mut q = ProposalQueue::open_in_memory().unwrap();
        let p = match q.stage(sample(1_000, 500)).unwrap() {
            StageOutcome::Staged(p) => p,
            StageOutcome::Duplicate(_) => panic!("expected staged"),
        };
        let err = q.approve(&p.id, 1_500, Some("ord-1".into())).unwrap_err();
        assert!(err.to_string().contains("expired"), "{err}");

        let list = q.list(Some(ProposalStatus::Expired), 1_500).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "prop-1");

        // After expiry, the same signal can be staged again.
        let restaged = q.stage(sample(2_000, 500)).unwrap();
        assert!(matches!(restaged, StageOutcome::Staged(p) if p.id == "prop-2"));
    }

    #[test]
    fn risk_gate_rejected_proposal_cannot_be_approved() {
        let mut q = ProposalQueue::open_in_memory().unwrap();
        let mut rejected = sample(1_000, 10_000);
        rejected.risk_verdict = RiskVerdict::Rejected {
            reason: "order notional exceeds limit".into(),
        };
        let p = match q.stage(rejected).unwrap() {
            StageOutcome::Staged(p) => p,
            StageOutcome::Duplicate(_) => panic!("expected staged"),
        };
        let err = q.approve(&p.id, 2_000, None).unwrap_err();
        assert!(err.to_string().contains("risk gate"), "{err}");

        // Rejecting it explicitly works.
        let dismissed = q.reject(&p.id, 2_500, Some("too large".into())).unwrap();
        assert_eq!(dismissed.status, ProposalStatus::Rejected);
        assert_eq!(dismissed.decision_reason.as_deref(), Some("too large"));
    }

    #[test]
    fn queue_persists_across_reopen_with_exact_decimal_values() {
        let dir = std::env::temp_dir().join(format!("stockwise-queue-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join(QUEUE_FILE);

        {
            let mut q = ProposalQueue::open(&path).unwrap();
            let StageOutcome::Staged(p) = q.stage(sample(1_000, 10_000)).unwrap() else {
                panic!("expected staged");
            };
            assert_eq!(p.charges.exchange, dec!(0.4455));
            assert_eq!(p.charges.gst, dec!(0.08289));
        }

        let ro = ProposalQueue::open_read_only(&path).unwrap().unwrap();
        let items = ro.list_read_only(None, 2_000).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].qty, dec!(10));
        assert_eq!(items[0].charges.exchange, dec!(0.4455));
        assert_eq!(items[0].charges.gst, dec!(0.08289));
        assert_eq!(items[0].breakeven_price, Some(dec!(1504.88)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn begin_approval_blocks_concurrent_double_approval_and_supports_abort_and_finish() {
        let dir =
            std::env::temp_dir().join(format!("stockwise-queue-race-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join(QUEUE_FILE);

        let mut q1 = ProposalQueue::open(&path).unwrap();
        let mut q2 = ProposalQueue::open(&path).unwrap();
        let StageOutcome::Staged(p) = q1.stage(sample(1_000, 10_000)).unwrap() else {
            panic!("expected staged");
        };

        let claimed = q1.begin_approval(&p.id, 2_000).unwrap();
        assert_eq!(claimed.status, ProposalStatus::Approving);

        // Second connection cannot claim or approve the same proposal while in flight.
        let err = q2.begin_approval(&p.id, 2_001).unwrap_err();
        assert!(err.to_string().contains("approving"), "{err}");
        let err = q2
            .approve(&p.id, 2_002, Some("ord-dup".into()))
            .unwrap_err();
        assert!(err.to_string().contains("approving"), "{err}");

        // Aborting returns it to pending with the failure reason preserved.
        q1.abort_approval(&p.id, Some("insufficient cash".into()))
            .unwrap();
        let reverted = q2.get_read_only(&p.id, 2_003).unwrap().unwrap();
        assert_eq!(reverted.status, ProposalStatus::Pending);
        assert_eq!(
            reverted.decision_reason.as_deref(),
            Some("insufficient cash")
        );

        // Retry claims and finishes cleanly, clearing the earlier abort reason.
        let reclaimed = q2.begin_approval(&p.id, 2_100).unwrap();
        assert_eq!(reclaimed.status, ProposalStatus::Approving);
        let finished = q2
            .finish_approval(&p.id, 2_101, Some("queue-prop-1".into()))
            .unwrap();
        assert_eq!(finished.status, ProposalStatus::Approved);
        assert_eq!(finished.execution_order_id.as_deref(), Some("queue-prop-1"));
        assert!(finished.decision_reason.is_none());

        // Cannot re-claim after approval.
        let err = q1.begin_approval(&p.id, 2_200).unwrap_err();
        assert!(err.to_string().contains("approved"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
