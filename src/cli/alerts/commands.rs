//! `stockwise alert`: save the address of a target, forget it, or send it a test message.

use super::deliver::{self, Target};
use super::notify;
use crate::cli::OutputFormat;
use crate::cli::config::WorkspaceConfig;
use crate::cli::error::bail_invalid;
use anyhow::{Context, Result, anyhow, bail};
use clap::Subcommand;
use std::io::IsTerminal;
use stockwise_bus::{Kind, Notice};
use stockwise_venues::{KeylessRouter, OsKeyring, SecretBackend};

/// Check your alerts once, and set up where they are sent: desktop, webhook, slack, discord, telegram
/// and pagerduty.
#[derive(Debug, Clone, Subcommand)]
pub enum AlertCommand {
    /// Check every `[[alerts]]` of your settings once, send what is new, and end. Start it with cron,
    /// launchd or systemd. The exit code is 1 when an alert could not be checked or a message did not go
    /// out, else 0.
    #[command(after_help = "Example: stockwise alert check --dry-run")]
    Check {
        /// Show what would be told. Nothing is sent or saved.
        #[arg(long)]
        dry_run: bool,
    },
    /// Save the address of a target in the OS keyring. It is read from stdin, so that it stays
    /// out of your shell history.
    #[command(after_help = "Example: stockwise alert set slack")]
    Set {
        /// webhook, slack, discord, telegram or pagerduty.
        #[arg(value_parser = Target::NAMES)]
        target: String,
    },
    /// Remove a saved address.
    #[command(after_help = "Example: stockwise alert forget slack")]
    Forget {
        /// webhook, slack, discord, telegram or pagerduty.
        #[arg(value_parser = Target::NAMES)]
        target: String,
    },
    /// Send one test message.
    #[command(after_help = "Example: stockwise alert test slack")]
    Test {
        /// desktop, webhook, slack, discord, telegram or pagerduty.
        #[arg(value_parser = Target::NAMES)]
        target: String,
    },
}

fn store() -> Result<OsKeyring> {
    let keyring = OsKeyring;
    keyring.available().context("OS keyring unavailable")?;
    Ok(keyring)
}

fn needs_address(name: &str) -> Result<Target> {
    let target = Target::parse(name).map_err(|why| anyhow!(why))?;
    if target == Target::Desktop {
        bail_invalid!("desktop notifications need no address");
    }
    Ok(target)
}

/// Check `address` and keep it for `target`.
pub(super) fn save(target: Target, address: &str, store: &dyn SecretBackend) -> Result<()> {
    let address = address.trim();
    if address.is_empty() {
        bail_invalid!("no address was given on stdin");
    }
    if let Err(why) = deliver::address(target, address) {
        bail_invalid!("{why}");
    }
    store
        .set(&notify::account(target), address)
        .context("failed storing the address")?;
    Ok(())
}

/// Execute `stockwise alert …`. `webhook` is the one of the user's own settings.
pub(crate) async fn run(
    cfg: &WorkspaceConfig,
    action: &AlertCommand,
    webhook: Option<String>,
    format: OutputFormat,
) -> Result<()> {
    match action {
        AlertCommand::Check { dry_run } => {
            let feed = KeylessRouter::new().context("failed to initialize keyless feed router")?;
            // As in `watch --stream`, these conditions go to the webhook of the settings in use.
            let webhook = cfg.alert_webhook();
            super::once::run(&feed, &cfg.alerts, webhook, *dry_run, format).await?;
        }
        AlertCommand::Set { target } => {
            let target = needs_address(target)?;
            if std::io::stdin().is_terminal() {
                eprintln!("Paste the {} address, then press Enter:", target.name());
            }
            let mut line = String::new();
            std::io::stdin()
                .read_line(&mut line)
                .context("failed reading the address from stdin")?;
            let keyring = store()?;
            save(target, &line, &keyring)?;
            println!("stored the {} address in {}", target.name(), keyring.name());
        }
        AlertCommand::Forget { target } => {
            let target = needs_address(target)?;
            store()?
                .delete(&notify::account(target))
                .context("failed removing the address")?;
            println!("removed the {} address", target.name());
        }
        AlertCommand::Test { target } => {
            let target = Target::parse(target).map_err(|why| anyhow!(why))?;
            let address = match super::resolve(target, webhook.as_deref()) {
                Ok(address) => address,
                Err(why) => bail_invalid!("{why}"),
            };
            let message = "StockWise test message: alerts to this target work";
            let notice = Notice::new(Kind::Test, "test", message);
            let id = format!("test-{}", std::process::id());
            if let Err(failure) = deliver::deliver(&address, &notice, &id).await {
                bail!(
                    "the test message to {} failed: {}",
                    target.name(),
                    failure.why
                );
            }
            println!("sent a test message to {}", target.name());
        }
    }
    Ok(())
}
