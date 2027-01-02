//! `folder`, and what every command does first: settle where things are saved.

use super::config::WorkspaceConfig;
use super::{
    OutputFormat, account, alerts, csv_escape, figures, holdings, paper, screens, signals,
};
use anyhow::{Context, Result};
use serde_json::json;
use std::path::{Path, PathBuf};
use stockwise_types::{folders, watchlists};

/// The variable of version 0.8.2 and before. Its folder had other files in it.
const OLD_VARIABLE: &str = "STOCKWISE_HOME";

/// See [`folders::choose`]. Says when a folder is new, because a typing mistake makes one too.
pub(super) fn choose(option: Option<&Path>) -> Result<()> {
    let is_new = folders::choose(option)?;
    if let Some((set_by, folder)) = folders::chosen() {
        if is_new {
            eprintln!(
                "note: {} is a new folder. {} makes StockWise save everything in it",
                folder.display(),
                set_by.name()
            );
        }
    } else if std::env::var_os(OLD_VARIABLE).is_some_and(|old| !old.is_empty()) {
        eprintln!(
            "warning: {OLD_VARIABLE} does nothing since version 0.9, so this uses the usual folder. \
             To save everything in one folder, set {}",
            folders::VARIABLE
        );
    }
    Ok(())
}

/// Print where everything is. `config` is that of `--config`.
pub(super) fn show(config: Option<&Path>, format: OutputFormat) -> Result<()> {
    let settings =
        WorkspaceConfig::path_in_use(config).context("cannot look for the settings file")?;
    let places: [(&str, &str, Option<PathBuf>); 10] = [
        ("settings", "Settings", settings),
        ("paper_account", "Paper account", Some(paper::db_path())),
        ("saved_prices", "Saved prices", Some(paper::vault_dir())),
        ("signal_log", "Saved signals", Some(signals::log_path())),
        ("screens", "Saved screens", Some(screens::log_path())),
        ("company_figures", "Your figures", Some(figures::own_path())),
        ("watchlists", "Watchlists", Some(watchlists::path())),
        ("alert_notes", "Alerts told", Some(alerts::notes_path())),
        ("holdings", "Your holdings", holdings::folder().ok()),
        ("cache", "Cache", folders::cache_dir()),
    ];
    let chosen = folders::chosen();
    // The usual one is among the places.
    let own = account::all()?.split_off(1);
    match format {
        OutputFormat::Json => {
            let mut out = json!({
                "folder": chosen.map(|(_, folder)| folder),
                "set_by": chosen.map(|(set_by, _)| set_by.name()),
            });
            for (key, _, path) in places {
                out[key] = json!(path);
            }
            let own = own.iter().map(|a| (a.id().to_string(), json!(a.path)));
            out["accounts"] = own.collect::<serde_json::Map<_, _>>().into();
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        OutputFormat::Csv => {
            println!("name,path");
            for (key, _, path) in places {
                let path = path.map(|p| p.display().to_string()).unwrap_or_default();
                println!("{key},{}", csv_escape(&path));
            }
            for a in own {
                let path = csv_escape(&a.path.display().to_string());
                println!("account {},{path}", a.id());
            }
        }
        OutputFormat::Human => {
            match chosen {
                Some((set_by, folder)) => {
                    println!("{} (set by {})\n", folder.display(), set_by.name());
                }
                None => println!(
                    "The usual folders of your computer. {} puts everything into one folder.\n",
                    folders::VARIABLE
                ),
            }
            for (_, name, path) in places {
                let path = path.map_or("none".into(), |p| p.display().to_string());
                println!("{name:<14} {path}");
            }
            if !own.is_empty() {
                println!("\nMore paper accounts, for `--account`:");
            }
            for a in own {
                println!("  {:<12} {}", a.id(), a.path.display());
            }
            println!("\nBroker keys are in the keyring of your system, the same for every folder.");
        }
    }
    Ok(())
}
