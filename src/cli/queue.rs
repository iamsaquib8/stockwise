//! `stockwise order queue`: inspect, approve, or reject staged bot proposals.

use crate::cli::config::WorkspaceConfig;
use crate::cli::error::{bail_invalid, bail_rejected};
use crate::cli::{OutputFormat, csv_escape, paper};
use anyhow::{Context, Result};
use clap::Subcommand;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::FromStr;
use stockwise_bus::{Clock, WallClock};
use stockwise_engine::{EngineError, Proposal, ProposalQueue, ProposalStatus};
use stockwise_types::{ExecutionEvent, InstrumentId, OrderIntent, Price, Qty, TimeInForce};
use stockwise_venues::{KeylessRouter, MarketFeed, waiting};

/// Subcommands under `stockwise order queue`.
#[derive(Debug, Clone, Subcommand)]
pub enum QueueCommand {
    /// List pending, approved, rejected, and expired order proposals.
    #[command(after_help = "Example: stockwise order queue list --status pending")]
    List {
        /// Filter by status: `pending`, `approving`, `approved`, `rejected`, or `expired`.
        #[arg(long)]
        status: Option<String>,
    },
    /// Approve a pending proposal and submit it to the paper account.
    #[command(after_help = "Example: stockwise order queue approve prop-1")]
    Approve {
        /// Proposal ID shown by `order queue list`.
        id: String,
    },
    /// Reject (dismiss) a pending proposal.
    #[command(after_help = "Example: stockwise order queue reject prop-1 --reason skip")]
    Reject {
        /// Proposal ID shown by `order queue list`.
        id: String,
        /// Optional reason for dismissing the proposal.
        #[arg(long)]
        reason: Option<String>,
    },
}

/// Path to the approval queue database beside the active paper ledger.
#[must_use]
pub(super) fn queue_path() -> PathBuf {
    stockwise_engine::proposal_queue::path_beside(&paper::db_path())
}

/// Dispatch `stockwise order queue ...`.
pub(super) async fn execute(
    cfg: &WorkspaceConfig,
    action: &QueueCommand,
    format: OutputFormat,
) -> Result<()> {
    let path = queue_path();
    let now_ns = WallClock::new().now_ns();
    match action {
        QueueCommand::List { status } => list(&path, status.as_deref(), now_ns, format),
        QueueCommand::Approve { id } => approve(cfg, &path, id, now_ns, format).await,
        QueueCommand::Reject { id, reason } => reject(&path, id, reason.as_deref(), now_ns, format),
    }
}

fn list(
    path: &std::path::Path,
    status_filter: Option<&str>,
    now_ns: i64,
    format: OutputFormat,
) -> Result<()> {
    let status = match status_filter {
        Some(raw) => match ProposalStatus::from_str(raw) {
            Ok(s) => Some(s),
            Err(msg) => bail_invalid!("{msg}"),
        },
        None => None,
    };
    let proposals = match ProposalQueue::open_read_only(path)
        .with_context(|| format!("failed to read approval queue at {}", path.display()))?
    {
        Some(queue) => queue
            .list_read_only(status, now_ns)
            .context("failed to query approval queue")?,
        None => Vec::new(),
    };
    match format {
        OutputFormat::Json => {
            let body = serde_json::json!({
                "paper_only": true,
                "proposals": proposals,
            });
            println!("{}", serde_json::to_string(&body)?);
        }
        OutputFormat::Csv => {
            println!(
                "id,status,strategy,symbol,side,qty,reference_price,currency,cost_model,fees,exit_fees,breakeven_price,risk_verdict,rationale"
            );
            for p in &proposals {
                println!(
                    "{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
                    csv_escape(&p.id),
                    p.status.as_str(),
                    csv_escape(&p.strategy),
                    csv_escape(&p.instrument.to_string()),
                    p.side_str(),
                    p.qty,
                    p.reference_price,
                    p.currency.code(),
                    csv_escape(&p.cost_model),
                    p.fees,
                    p.exit_fees,
                    p.breakeven_price
                        .map_or_else(String::new, |d| d.to_string()),
                    csv_escape(&p.risk_verdict.summary()),
                    csv_escape(&p.rationale),
                );
            }
        }
        OutputFormat::Human => {
            if proposals.is_empty() {
                println!("No order proposals in queue.");
                return Ok(());
            }
            for p in &proposals {
                println!("{}", format_proposal_line(p));
            }
        }
    }
    Ok(())
}

async fn approve(
    cfg: &WorkspaceConfig,
    path: &std::path::Path,
    id: &str,
    now_ns: i64,
    format: OutputFormat,
) -> Result<()> {
    let (feed, paper_db) = (KeylessRouter::new()?, paper::db_path());
    approve_priced(&feed, cfg, path, &paper_db, id, now_ns, format).await
}

/// [`approve_at`] with the prices of the other holdings from `feed`, which an order that adds risk
/// is judged by.
async fn approve_priced(
    feed: &dyn MarketFeed,
    cfg: &WorkspaceConfig,
    path: &std::path::Path,
    paper_db: &std::path::Path,
    id: &str,
    now_ns: i64,
    format: OutputFormat,
) -> Result<()> {
    let mut quotes = waiting::Quotes::default();
    let mut notes = Vec::new();
    // Asked for before the proposal is claimed: a slow feed must not leave it half approved.
    let proposal = ProposalQueue::open_read_only(path)?
        .map(|queue| queue.get_read_only(id, now_ns))
        .transpose()?
        .flatten();
    if let Some(proposal) = proposal.filter(|p| p.status == ProposalStatus::Pending)
        && paper_db.exists()
    {
        let (held, reduces) = {
            let account = paper::open_account_at(paper_db, cfg)?;
            let (side, qty) = (proposal.side, Qty::new(proposal.qty));
            let reduces = paper::only_reduces(&account, &proposal.instrument, side, qty)?;
            (account.positions()?, reduces)
        };
        if !reduces {
            let own = Price::try_new(proposal.reference_price)?;
            quotes.prices.insert(proposal.instrument.clone(), own);
            let currency = proposal.currency;
            waiting::fetch_marks(feed, &held, currency, now_ns, &mut quotes, &mut notes).await?;
        }
    }
    for note in notes {
        eprintln!("warning: {note}");
    }
    approve_at(cfg, path, paper_db, id, &quotes.prices, now_ns, format)
}

fn is_live_paper_status(status: &str) -> bool {
    matches!(status, "open" | "accepted" | "filled" | "partially_filled")
}

/// Approve with `prices` of the holdings.
pub(super) fn approve_at(
    cfg: &WorkspaceConfig,
    path: &std::path::Path,
    paper_db: &std::path::Path,
    id: &str,
    prices: &BTreeMap<InstrumentId, Price>,
    now_ns: i64,
    format: OutputFormat,
) -> Result<()> {
    let mut queue = ProposalQueue::open(path)
        .with_context(|| format!("failed to open approval queue at {}", path.display()))?;
    let proposal = match queue.begin_approval(id, now_ns) {
        Ok(p) => p,
        Err(e) => {
            if matches!(e, EngineError::InvalidParameter { .. })
                && let Ok(Some(existing)) = queue.get_read_only(id, now_ns)
                && existing.status == ProposalStatus::Approving
            {
                let cid = existing.client_order_id();
                let account = paper::open_account_at(paper_db, cfg)?;
                match account.order_status(&cid)? {
                    Some(st) if is_live_paper_status(&st) => {
                        let approved = queue
                            .finish_approval(id, now_ns, Some(cid))
                            .map_err(|err| map_queue_error(err, id))?;
                        return print_approved(&approved, None, format);
                    }
                    Some(st) if matches!(st.as_str(), "rejected" | "cancelled") => {
                        let msg =
                            format!("previous attempt {cid} was {st}; released `{id}` for retry");
                        let _ = queue.abort_approval_and_advance(id, Some(msg.clone()));
                        bail_rejected!("{msg}");
                    }
                    _ => {}
                }
            }
            return Err(map_queue_error(e, id));
        }
    };

    let ref_price = match Price::try_new(proposal.reference_price) {
        Ok(price) => price,
        Err(e) => {
            let _ = queue.abort_approval(id, Some(format!("invalid reference price: {e}")));
            return Err(e)
                .with_context(|| format!("invalid reference price {}", proposal.reference_price));
        }
    };
    let client_order_id = proposal.client_order_id();
    let intent = OrderIntent::Submit {
        client_order_id: client_order_id.clone(),
        instrument: proposal.instrument.clone(),
        side: proposal.side,
        qty: Qty::new(proposal.qty),
        order_type: proposal.order_type,
        tif: TimeInForce::Day,
    };

    let submit_res = (|| -> Result<ExecutionEvent> {
        let mut account = paper::open_account_at(paper_db, cfg)?;
        let positions = account.positions()?;
        let mut marks = prices.clone();
        marks.insert(proposal.instrument.clone(), ref_price);
        if paper::only_reduces(
            &account,
            &proposal.instrument,
            proposal.side,
            Qty::new(proposal.qty),
        )? {
            paper::mark_at_cost(&positions, proposal.currency, &mut marks);
        } else {
            account.begin_currency(proposal.currency)?;
        }

        let costs = cfg.charges.for_instrument(&proposal.instrument).at(now_ns);
        account.set_allow_short(false);
        let res = account.submit_for_next_price(
            &intent,
            ref_price,
            proposal.currency,
            &costs,
            &cfg.risk,
            &marks,
            now_ns,
        );
        account.set_allow_short(true);
        Ok(res?)
    })();

    let event = match submit_res {
        Ok(ev) => ev,
        Err(e) => {
            let existing_status = paper::open_account_at(paper_db, cfg)
                .and_then(|acc| Ok(acc.order_status(&client_order_id)?));
            match existing_status {
                Ok(Some(st)) if is_live_paper_status(&st) => {
                    let approved = queue
                        .finish_approval(id, now_ns, Some(client_order_id))
                        .map_err(|err| map_queue_error(err, id))?;
                    return print_approved(&approved, None, format);
                }
                Ok(Some(st)) if matches!(st.as_str(), "rejected" | "cancelled") => {
                    let _ = queue.abort_approval_and_advance(id, Some(format!("{e:#}")));
                }
                _ => {
                    let _ = queue.abort_approval(id, Some(format!("{e:#}")));
                }
            }
            return Err(e);
        }
    };

    let (exec_id, rejected_reason, cancelled) = match &event {
        ExecutionEvent::Accepted {
            client_order_id, ..
        } => (Some(client_order_id.clone()), None, false),
        ExecutionEvent::Filled(fill) => (Some(fill.client_order_id.clone()), None, false),
        ExecutionEvent::Rejected { reason, .. } => (None, Some(reason.clone()), false),
        ExecutionEvent::Cancelled { .. } => (None, Some("order was cancelled".into()), true),
    };
    if let Some(reason) = rejected_reason {
        if cancelled {
            let _ = queue.abort_approval_and_advance(id, Some(format!("paper account: {reason}")));
        } else {
            let existing_status = paper::open_account_at(paper_db, cfg)
                .and_then(|acc| Ok(acc.order_status(&client_order_id)?));
            match existing_status {
                Ok(Some(st)) if is_live_paper_status(&st) => {
                    let approved = queue
                        .finish_approval(id, now_ns, Some(client_order_id))
                        .map_err(|err| map_queue_error(err, id))?;
                    return print_approved(&approved, Some(&event), format);
                }
                Ok(Some(_)) => {
                    let _ = queue.abort_approval_and_advance(
                        id,
                        Some(format!("paper account rejected: {reason}")),
                    );
                }
                _ => {
                    let _ =
                        queue.abort_approval(id, Some(format!("paper account rejected: {reason}")));
                }
            }
        }
        bail_rejected!("paper account rejected proposal `{id}`: {reason}");
    }

    let approved = queue
        .finish_approval(id, now_ns, exec_id)
        .map_err(|e| map_queue_error(e, id))?;

    print_approved(&approved, Some(&event), format)
}

fn print_approved(
    approved: &Proposal,
    event: Option<&ExecutionEvent>,
    format: OutputFormat,
) -> Result<()> {
    match format {
        OutputFormat::Json => {
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({
                    "paper_only": true,
                    "proposal": approved,
                    "execution": event,
                }))?
            );
        }
        OutputFormat::Csv => {
            println!("id,status,execution_order_id,symbol,side,qty,reference_price,fees");
            println!(
                "{},{},{},{},{},{},{},{}",
                csv_escape(&approved.id),
                approved.status.as_str(),
                csv_escape(approved.execution_order_id.as_deref().unwrap_or("")),
                csv_escape(&approved.instrument.to_string()),
                approved.side_str(),
                approved.qty,
                approved.reference_price,
                approved.fees,
            );
        }
        OutputFormat::Human => {
            println!(
                "Approved {} -> paper order {} ({} {} {} @ {} {}, est. fees {} {})",
                approved.id,
                approved.execution_order_id.as_deref().unwrap_or("-"),
                approved.side_str(),
                approved.qty,
                approved.instrument,
                approved.reference_price,
                approved.currency.code(),
                approved.fees,
                approved.currency.code(),
            );
        }
    }
    Ok(())
}

fn reject(
    path: &std::path::Path,
    id: &str,
    reason: Option<&str>,
    now_ns: i64,
    format: OutputFormat,
) -> Result<()> {
    let mut queue = ProposalQueue::open(path)
        .with_context(|| format!("failed to open approval queue at {}", path.display()))?;
    let rejected = queue
        .reject(id, now_ns, reason.map(ToOwned::to_owned))
        .map_err(|e| map_queue_error(e, id))?;

    match format {
        OutputFormat::Json => {
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({
                    "paper_only": true,
                    "proposal": rejected,
                }))?
            );
        }
        OutputFormat::Csv => {
            println!("id,status,decision_reason");
            println!(
                "{},{},{}",
                csv_escape(&rejected.id),
                rejected.status.as_str(),
                csv_escape(rejected.decision_reason.as_deref().unwrap_or("")),
            );
        }
        OutputFormat::Human => {
            let suffix = rejected
                .decision_reason
                .as_deref()
                .map(|r| format!(" ({r})"))
                .unwrap_or_default();
            println!("Rejected {}{suffix}", rejected.id);
        }
    }
    Ok(())
}

fn map_queue_error(err: EngineError, id: &str) -> anyhow::Error {
    match err {
        EngineError::OrderNotFound(_) => {
            crate::cli::error::CliError::InvalidInput(format!("proposal `{id}` not found")).into()
        }
        EngineError::InvalidParameter { detail, .. } => {
            crate::cli::error::CliError::Rejected(detail).into()
        }
        other => other.into(),
    }
}

fn format_proposal_line(p: &Proposal) -> String {
    let breakeven = p
        .breakeven_price
        .map(|d| format!(" breakeven={d}"))
        .unwrap_or_default();
    let reason = p
        .decision_reason
        .as_deref()
        .map(|r| format!(" [{r}]"))
        .unwrap_or_default();
    format!(
        "{} [{}] {} {} {} {} @ {} {} | {} fees={} (exit={}){} | risk: {} | {}{}",
        p.id,
        p.status.as_str(),
        p.strategy,
        p.side_str(),
        p.qty,
        p.instrument,
        p.reference_price,
        p.currency.code(),
        p.cost_model,
        p.fees,
        p.exit_fees,
        breakeven,
        p.risk_verdict.summary(),
        p.rationale,
        reason,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use stockwise_engine::{Charges, NewProposal, RiskVerdict, StageOutcome};
    use stockwise_types::{Currency, OrderType, Side};

    fn sell_proposal(now_ns: i64) -> NewProposal {
        NewProposal {
            strategy: "sma-cross".into(),
            instrument: "AAPL".parse().unwrap(),
            side: Side::Sell,
            qty: dec!(5),
            reference_price: dec!(180),
            currency: Currency::USD,
            order_type: OrderType::Market,
            cost_model: "us-zero".into(),
            charges: Charges {
                brokerage: dec!(0),
                stt: dec!(0),
                exchange: dec!(0),
                sebi: dec!(0),
                gst: dec!(0),
                stamp: dec!(0),
                dp: dec!(0),
            },
            fees: dec!(0),
            exit_fees: dec!(0),
            breakeven_price: Some(dec!(180)),
            risk_verdict: RiskVerdict::Allowed,
            rationale: "exit signal".into(),
            created_ns: now_ns,
            expires_ns: now_ns + stockwise_engine::DEFAULT_TTL_NS,
        }
    }

    #[test]
    fn approve_rejects_short_sell_and_reverts_to_pending() {
        let dir = std::env::temp_dir().join(format!(
            "stockwise-cli-queue-short-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = WorkspaceConfig::default();
        let paper_db = dir.join("paper.db");
        let qpath = stockwise_engine::proposal_queue::path_beside(&paper_db);
        let now_ns = WallClock::new().now_ns();

        let mut queue = ProposalQueue::open(&qpath).unwrap();
        let StageOutcome::Staged(p) = queue.stage(sell_proposal(now_ns)).unwrap() else {
            panic!("expected staged");
        };
        drop(queue);

        let err = approve_at(
            &cfg,
            &qpath,
            &paper_db,
            &p.id,
            &BTreeMap::new(),
            now_ns + 1,
            OutputFormat::Human,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("rejected"), "{msg}");

        let ro = ProposalQueue::open_read_only(&qpath).unwrap().unwrap();
        let stored = ro.get_read_only(&p.id, now_ns + 2).unwrap().unwrap();
        assert_eq!(stored.status, ProposalStatus::Pending);
        assert!(stored.execution_order_id.is_none());
        assert!(stored.decision_reason.is_some());
        assert_eq!(stored.approval_attempt, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn approve_retries_with_new_attempt_id_after_refusal() {
        let dir = std::env::temp_dir().join(format!(
            "stockwise-cli-queue-retry-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = WorkspaceConfig::default();
        cfg.risk.kill_switch_armed = true;
        let paper_db = dir.join("paper.db");
        let qpath = stockwise_engine::proposal_queue::path_beside(&paper_db);
        let now_ns = WallClock::new().now_ns();

        let mut buy = sell_proposal(now_ns);
        buy.side = Side::Buy;
        let mut queue = ProposalQueue::open(&qpath).unwrap();
        let StageOutcome::Staged(p) = queue.stage(buy).unwrap() else {
            panic!("expected staged");
        };
        drop(queue);

        let err = approve_at(
            &cfg,
            &qpath,
            &paper_db,
            &p.id,
            &BTreeMap::new(),
            now_ns + 1,
            OutputFormat::Human,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("kill switch"), "{err:#}");

        cfg.risk.kill_switch_armed = false;
        approve_at(
            &cfg,
            &qpath,
            &paper_db,
            &p.id,
            &BTreeMap::new(),
            now_ns + 2,
            OutputFormat::Human,
        )
        .unwrap();

        let ro = ProposalQueue::open_read_only(&qpath).unwrap().unwrap();
        let stored = ro.get_read_only(&p.id, now_ns + 3).unwrap().unwrap();
        assert_eq!(stored.status, ProposalStatus::Approved);
        assert_eq!(
            stored.execution_order_id.as_deref(),
            Some("queue-prop-1-a1")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every share costs 110 USD, or nobody answers.
    struct Feed(bool);

    #[async_trait::async_trait]
    impl MarketFeed for Feed {
        fn id(&self) -> &str {
            "test"
        }

        async fn fetch_quote(
            &self,
            id: &InstrumentId,
        ) -> Result<stockwise_types::Tick, stockwise_venues::VenueError> {
            if !self.0 {
                return Err(stockwise_venues::VenueError::Disconnected("test".into()));
            }
            Ok(stockwise_types::Tick {
                instrument: id.clone(),
                ts_ns: WallClock::new().now_ns(),
                last: Price::try_new(dec!(110)).unwrap(),
                size: Qty::new(dec!(0)),
                bid: None,
                ask: None,
                session: stockwise_types::SessionState::Regular,
            })
        }

        async fn fetch_bars(
            &self,
            _: &InstrumentId,
            _: &str,
            _: usize,
        ) -> Result<Vec<stockwise_types::Bar>, stockwise_venues::VenueError> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn a_buy_is_approved_while_another_share_is_held() {
        let dir =
            std::env::temp_dir().join(format!("stockwise-cli-queue-held-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = WorkspaceConfig::default();
        let paper_db = dir.join("paper.db");
        let qpath = stockwise_engine::proposal_queue::path_beside(&paper_db);
        let now_ns = WallClock::new().now_ns();
        let mut account = paper::open_account_at(&paper_db, &cfg).unwrap();
        account.begin_currency(Currency::USD).unwrap();
        account
            .execute_order(
                &OrderIntent::Submit {
                    client_order_id: "held".into(),
                    instrument: "MSFT".parse().unwrap(),
                    side: Side::Buy,
                    qty: Qty::new(dec!(1)),
                    order_type: OrderType::Market,
                    tif: TimeInForce::Ioc,
                },
                Price::try_new(dec!(100)).unwrap(),
                Currency::USD,
                &stockwise_engine::CostModel::none(),
                &cfg.risk,
            )
            .unwrap();
        assert_eq!(account.positions().unwrap().len(), 1);
        drop(account);
        let mut buy = sell_proposal(now_ns);
        buy.side = Side::Buy;
        let mut queue = ProposalQueue::open(&qpath).unwrap();
        queue.stage(buy).unwrap();
        drop(queue);
        let approve = async |answers| {
            let feed = Feed(answers);
            let format = OutputFormat::Human;
            approve_priced(&feed, &cfg, &qpath, &paper_db, "prop-1", now_ns + 1, format).await
        };
        let status = || {
            let queue = ProposalQueue::open_read_only(&qpath).unwrap().unwrap();
            let found = queue.get_read_only("prop-1", now_ns + 2).unwrap();
            found.unwrap().status
        };
        // Without a price of the other share nothing is claimed, so it can be tried again.
        let why = format!("{:#}", approve(false).await.unwrap_err());
        assert!(why.contains("MSFT"), "{why}");
        assert_eq!(status(), ProposalStatus::Pending);
        approve(true).await.unwrap();
        assert_eq!(status(), ProposalStatus::Approved);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
