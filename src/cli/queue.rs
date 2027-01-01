//! `stockwise order queue`: inspect, approve, or reject staged bot proposals.

use crate::cli::config::WorkspaceConfig;
use crate::cli::error::{bail_invalid, bail_rejected};
use crate::cli::{OutputFormat, csv_escape, paper};
use anyhow::{Context, Result};
use clap::Subcommand;
use std::path::PathBuf;
use std::str::FromStr;
use stockwise_bus::{Clock, WallClock};
use stockwise_engine::{EngineError, Proposal, ProposalQueue, ProposalStatus, RiskVerdict};
use stockwise_types::{ExecutionEvent, OrderIntent, Price, Qty, TimeInForce};

/// Subcommands under `stockwise order queue`.
#[derive(Debug, Clone, Subcommand)]
pub enum QueueCommand {
    /// List pending, approved, rejected, and expired order proposals.
    #[command(after_help = "Example: stockwise order queue list --status pending")]
    List {
        /// Filter by status: `pending`, `approved`, `rejected`, or `expired`.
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
pub(super) fn execute(
    cfg: &WorkspaceConfig,
    action: &QueueCommand,
    format: OutputFormat,
) -> Result<()> {
    let path = queue_path();
    let now_ns = WallClock::new().now_ns();
    match action {
        QueueCommand::List { status } => list(&path, status.as_deref(), now_ns, format),
        QueueCommand::Approve { id } => approve(cfg, &path, id, now_ns, format),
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

fn approve(
    cfg: &WorkspaceConfig,
    path: &std::path::Path,
    id: &str,
    now_ns: i64,
    format: OutputFormat,
) -> Result<()> {
    let mut queue = ProposalQueue::open(path)
        .with_context(|| format!("failed to open approval queue at {}", path.display()))?;
    let Some(proposal) = queue
        .get_read_only(id, now_ns)
        .context("failed to read proposal")?
    else {
        bail_invalid!("proposal `{id}` not found");
    };
    if proposal.status != ProposalStatus::Pending {
        bail_rejected!("proposal `{id}` is already {}", proposal.status);
    }
    if let RiskVerdict::Rejected { reason } = &proposal.risk_verdict {
        bail_rejected!(
            "proposal `{id}` was rejected by the risk gate ({reason}) and cannot be approved"
        );
    }

    let ref_price = Price::try_new(proposal.reference_price)
        .with_context(|| format!("invalid reference price {}", proposal.reference_price))?;
    let client_order_id = format!("queue-{id}-{now_ns}");
    let intent = OrderIntent::Submit {
        client_order_id: client_order_id.clone(),
        instrument: proposal.instrument.clone(),
        side: proposal.side,
        qty: Qty::new(proposal.qty),
        order_type: proposal.order_type,
        tif: TimeInForce::Day,
    };

    let mut account = paper::open_account(cfg)?;
    let positions = account.positions()?;
    let mut marks = std::collections::BTreeMap::new();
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
    let event = account.submit_for_next_price(
        &intent,
        ref_price,
        proposal.currency,
        &costs,
        &cfg.risk,
        &marks,
        now_ns,
    )?;

    let (exec_id, rejected_reason) = match &event {
        ExecutionEvent::Accepted {
            client_order_id, ..
        } => (Some(client_order_id.clone()), None),
        ExecutionEvent::Filled(fill) => (Some(fill.client_order_id.clone()), None),
        ExecutionEvent::Rejected { reason, .. } => (None, Some(reason.clone())),
        ExecutionEvent::Cancelled { .. } => (None, Some("order was cancelled".into())),
    };
    if let Some(reason) = rejected_reason {
        bail_rejected!("paper account rejected proposal `{id}`: {reason}");
    }

    let approved = queue
        .approve(id, now_ns, exec_id)
        .map_err(|e| map_queue_error(e, id))?;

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
