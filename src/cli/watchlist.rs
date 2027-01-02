//! `watchlist`: the lists of the desk, changed from a script. The desk, AI apps and this command share them.

use super::OutputFormat;
use super::config::{WatchGroup, WorkspaceConfig};
use super::csv_escape;
use super::error::bail_invalid;
use anyhow::{Context, Result};
use clap::Subcommand;
use serde_json::{Value, json};
use std::path::Path;
use stockwise_types::InstrumentId;
use stockwise_types::watchlists::{
    self, Changed, SavedWatchlists, Watchlist, WatchlistError, change,
};

/// What to do with the watchlists.
#[derive(Debug, Clone, Subcommand)]
pub enum WatchlistCommand {
    /// List the watchlists and their symbols.
    #[command(after_help = "Example: stockwise watchlist ls --json")]
    Ls,
    /// Show one watchlist, with your notes.
    #[command(after_help = "Example: stockwise watchlist show core")]
    Show {
        /// The watchlist.
        name: String,
    },
    /// Write a note about a symbol, such as why you watch it. Without a text it shows the note, and without a
    /// symbol all notes. AI apps do not get them from StockWise.
    #[command(after_help = "Example: stockwise watchlist note TCS.NS wait for the results")]
    Note {
        /// The symbol.
        symbol: Option<String>,
        /// The note: one line, up to 200 characters. It takes the place of the one before.
        text: Vec<String>,
        /// Forget the note about this symbol.
        #[arg(long, requires = "symbol", conflicts_with = "text")]
        clear: bool,
    },
    /// Start a watchlist, after the others.
    #[command(
        after_help = "Example: stockwise watchlist create bse-smallcaps SHILCTECH.BO NETWEB.BO"
    )]
    Create {
        /// Its name, up to 40 characters.
        name: String,
        /// Symbols to start it with, separated by spaces or commas.
        #[arg(value_delimiter = ',')]
        symbols: Vec<String>,
    },
    /// Add symbols to the end of a watchlist.
    #[command(after_help = "Example: stockwise watchlist add bse-smallcaps SHILCTECH.BO,NETWEB.BO")]
    Add {
        /// The watchlist.
        name: String,
        /// Symbols, separated by spaces or commas.
        #[arg(value_delimiter = ',', required = true)]
        symbols: Vec<String>,
    },
    /// Take symbols out of a watchlist.
    #[command(after_help = "Example: stockwise watchlist remove bse-smallcaps NETWEB.BO")]
    Remove {
        /// The watchlist.
        name: String,
        /// Symbols, separated by spaces or commas.
        #[arg(value_delimiter = ',', required = true)]
        symbols: Vec<String>,
    },
    /// Delete a watchlist. Your settings file is unchanged.
    #[command(after_help = "Example: stockwise watchlist delete bse-smallcaps")]
    Delete {
        /// The watchlist.
        name: String,
    },
    /// Give a watchlist another name.
    #[command(after_help = "Example: stockwise watchlist rename core india")]
    Rename {
        /// The watchlist.
        name: String,
        /// Its new name.
        new_name: String,
    },
    /// Put a watchlist in another place on the desk.
    #[command(after_help = "Example: stockwise watchlist move bse-smallcaps 1")]
    Move {
        /// The watchlist.
        name: String,
        /// Its new place, from 1 for the first group of the desk.
        place: usize,
    },
}

/// The `[[groups]]` of the settings, as watchlists.
pub(super) fn settings_lists(cfg: &WorkspaceConfig) -> Vec<Watchlist> {
    let lists = cfg.groups.iter();
    lists
        .map(|g| Watchlist::new(g.name.clone(), g.watch.clone()))
        .collect()
}

/// `cfg` with the saved watchlists as its groups, so that every command sees the lists of the desk. A file
/// that cannot be read is said once, and the groups of the settings are used.
pub(super) fn with_saved(mut cfg: WorkspaceConfig) -> WorkspaceConfig {
    let settings = settings_lists(&cfg);
    match SavedWatchlists::load(&watchlists::path()) {
        Ok(saved) => {
            cfg.groups = saved
                .merged(&settings)
                .into_iter()
                .map(|list| WatchGroup {
                    name: list.name,
                    watch: list.symbols,
                })
                .collect();
        }
        Err(e) => eprintln!("warning: your saved watchlists are not used: {e}"),
    }
    cfg
}

/// Run `action`. `settings` are the groups of the settings file, before any saved list.
pub(super) fn execute(
    settings: &[Watchlist],
    action: &WatchlistCommand,
    format: OutputFormat,
) -> Result<()> {
    execute_at(&watchlists::path(), settings, action, format)
}

fn execute_at(
    path: &Path,
    settings: &[Watchlist],
    action: &WatchlistCommand,
    format: OutputFormat,
) -> Result<()> {
    let Some(answer) = apply_at(path, settings, action, format)? else {
        return Ok(());
    };
    let lists = SavedWatchlists::load(path)?.merged(settings);
    answer.print(&lists, format)
}

fn apply_at(
    path: &Path,
    settings: &[Watchlist],
    action: &WatchlistCommand,
    format: OutputFormat,
) -> Result<Option<Done>> {
    let answer = match action {
        WatchlistCommand::Ls => {
            let saved = SavedWatchlists::load(path)?;
            print_lists(path, &saved, settings, format)?;
            return Ok(None);
        }
        WatchlistCommand::Show { name } => {
            let saved = SavedWatchlists::load(path)?;
            let lists = saved.merged(settings);
            let Some(list) = lists.iter().find(|l| watchlists::same(&l.name, name)) else {
                let names = lists.iter().map(|l| l.name.clone()).collect();
                let name = name.clone();
                bail_invalid!("{}", WatchlistError::NoSuchList { name, names });
            };
            let rows: Vec<_> = list
                .symbols
                .iter()
                .map(|id| (id.clone(), saved.notes.get(id).cloned()))
                .collect();
            print_notes(Some(&list.name), &rows, format)?;
            return Ok(None);
        }
        WatchlistCommand::Note {
            symbol,
            text,
            clear,
        } => {
            if symbol.as_ref().is_some_and(|s| s.trim().is_empty()) {
                bail_invalid!("the symbol is empty");
            }
            let ids = parse_symbols(symbol.as_slice())?;
            let id = ids.first();
            if let (Some(id), true) = (id, *clear || !text.is_empty()) {
                let text = text.join(" ");
                if !clear && text.trim().is_empty() {
                    bail_invalid!("the note is empty; `--clear` forgets one");
                }
                edit(path, |saved| saved.set_note(id, &text))?;
            }
            let notes = SavedWatchlists::load(path)?.notes;
            let rows: Vec<_> = match id {
                Some(id) => vec![(id.clone(), notes.get(id).cloned())],
                None => notes.into_iter().map(|(id, n)| (id, Some(n))).collect(),
            };
            print_notes(None, &rows, format)?;
            return Ok(None);
        }
        WatchlistCommand::Create { name, symbols } => {
            let ids = InstrumentId::one_per_listing(parse_symbols(symbols)?);
            let count = ids.len();
            edit(path, |saved| saved.create(settings, name, ids.clone()))?;
            let name = watchlists::check_name(name)?;
            let changed = Changed {
                done: ids,
                unchanged: Vec::new(),
            };
            Done::Symbols {
                name,
                verb: "created",
                changed,
                note: (count == 0).then_some("add symbols with `stockwise watchlist add`"),
            }
        }
        WatchlistCommand::Add { name, symbols } => {
            let ids = parse_symbols(symbols)?;
            let (name, changed) = edit(path, |saved| saved.add(settings, name, &ids))?;
            Done::Symbols {
                name,
                verb: "added",
                changed,
                note: None,
            }
        }
        WatchlistCommand::Remove { name, symbols } => {
            let ids = parse_symbols(symbols)?;
            let (name, changed) = edit(path, |saved| saved.remove(settings, name, &ids))?;
            Done::Symbols {
                name,
                verb: "removed",
                changed,
                note: None,
            }
        }
        WatchlistCommand::Delete { name } => {
            let list = edit(path, |saved| saved.delete(settings, name))?;
            Done::Other(
                json!({ "deleted": list.name, "symbols": shown_all(&list.symbols) }),
                format!(
                    "Deleted the watchlist {} with {} symbols. Your settings file is unchanged",
                    list.name,
                    list.symbols.len()
                ),
            )
        }
        WatchlistCommand::Rename { name, new_name } => {
            let old = edit(path, |saved| saved.rename(settings, name, new_name))?;
            let new_name = watchlists::check_name(new_name)?;
            Done::Other(
                json!({ "renamed": old, "name": new_name }),
                format!("The watchlist {old} is now called {new_name}"),
            )
        }
        WatchlistCommand::Move { name, place } => {
            if *place == 0 {
                bail_invalid!("the first place is 1");
            }
            let (saved_name, to) = edit(path, |saved| {
                let lists = saved.merged(settings);
                let at = lists.iter().position(|l| l.name == *name).or_else(|| {
                    lists.iter().position(|l| {
                        l.name.eq_ignore_ascii_case(name)
                            || l.name.to_lowercase() == name.to_lowercase()
                    })
                });
                let at = at.unwrap_or(0).cast_signed();
                let to = saved.shift(settings, name, (*place - 1).cast_signed() - at)?;
                let saved_name = saved.lists[to].name.clone();
                Ok((saved_name, to))
            })?;
            Done::Other(
                json!({ "moved": saved_name, "place": to + 1 }),
                format!("{saved_name} is group {} of the desk", to + 1),
            )
        }
    };
    Ok(Some(answer))
}

/// What a change did.
enum Done {
    Symbols {
        name: String,
        verb: &'static str,
        changed: Changed,
        note: Option<&'static str>,
    },
    Other(Value, String),
}

impl Done {
    fn print(self, lists: &[Watchlist], format: OutputFormat) -> Result<()> {
        match self {
            Self::Symbols {
                name,
                verb,
                changed,
                note,
            } => {
                let list = lists.iter().find(|l| l.name == name);
                let symbols = list.map(|l| shown_all(&l.symbols)).unwrap_or_default();
                let unchanged_key = if verb == "removed" {
                    "not_in_list"
                } else {
                    "already_in_list"
                };
                match format {
                    OutputFormat::Json => {
                        let out = json!({
                            "watchlist": name,
                            verb: shown_all(&changed.done),
                            unchanged_key: shown_all(&changed.unchanged),
                            "symbols": symbols,
                        });
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    }
                    OutputFormat::Csv => print_csv(list.into_iter()),
                    OutputFormat::Human => {
                        let done = shown_all(&changed.done);
                        match (verb, done.is_empty()) {
                            ("created", _) => println!("Created the watchlist {name}"),
                            (_, true) => println!("{name} is unchanged"),
                            _ => println!("{name}: {verb} {}", done.join(", ")),
                        }
                        if !changed.unchanged.is_empty() {
                            let which = if verb == "removed" {
                                "were not in it"
                            } else {
                                "were in it already"
                            };
                            println!("  {} {which}", shown_all(&changed.unchanged).join(", "));
                        }
                        if !symbols.is_empty() {
                            println!("  now: {}", symbols.join(", "));
                        }
                        if let Some(note) = note {
                            println!("  {note}");
                        }
                    }
                }
            }
            Self::Other(value, said) => match format {
                OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&value)?),
                OutputFormat::Csv => print_csv(lists.iter()),
                OutputFormat::Human => println!("{said}"),
            },
        }
        Ok(())
    }
}

fn print_lists(
    path: &Path,
    saved: &SavedWatchlists,
    settings: &[Watchlist],
    format: OutputFormat,
) -> Result<()> {
    let lists = saved.merged(settings);
    match format {
        OutputFormat::Json => {
            let all: Vec<Value> = lists
                .iter()
                .map(|list| {
                    json!({
                        "name": list.name,
                        "symbols": shown_all(&list.symbols),
                        "from_settings_file": saved.from_settings_only(settings, &list.name),
                    })
                })
                .collect();
            let out = json!({ "file": path, "watchlists": all });
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        OutputFormat::Csv => print_csv(lists.iter()),
        OutputFormat::Human => {
            if lists.is_empty() {
                println!(
                    "No watchlists yet. Start one with `stockwise watchlist create NAME SYMBOLS`"
                );
                return Ok(());
            }
            let wide = lists.iter().map(|l| l.name.chars().count()).max();
            let wide = wide.unwrap_or(0);
            for list in &lists {
                let symbols = shown_all(&list.symbols);
                let symbols = if symbols.is_empty() {
                    "(empty)".to_string()
                } else {
                    symbols.join(", ")
                };
                let mark = if saved.from_settings_only(settings, &list.name) {
                    "  (settings file)"
                } else {
                    ""
                };
                println!("{:<wide$}  {symbols}{mark}", list.name);
            }
            if saved != &SavedWatchlists::empty() {
                println!("\nSaved in {}", path.display());
            }
        }
    }
    Ok(())
}

/// Each symbol with its note. `list` is the watchlist they are from.
fn print_notes(
    list: Option<&str>,
    rows: &[(InstrumentId, Option<String>)],
    format: OutputFormat,
) -> Result<()> {
    match format {
        OutputFormat::Json => {
            let symbols = rows
                .iter()
                .map(|(id, note)| json!({ "symbol": shown(id), "note": note }));
            let mut out = json!({ "symbols": symbols.collect::<Vec<_>>() });
            if let Some(list) = list {
                out["watchlist"] = json!(list);
            }
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        OutputFormat::Csv => {
            println!("symbol,note");
            for (id, note) in rows {
                let note = note.as_deref().unwrap_or_default();
                println!("{},{}", csv_escape(&shown(id)), csv_escape(note));
            }
        }
        OutputFormat::Human => {
            if let Some(list) = list {
                println!("{list}");
            }
            if rows.is_empty() {
                println!(
                    "{}",
                    if list.is_some() {
                        "  (empty)"
                    } else {
                        NO_NOTES
                    }
                );
            }
            let wide = rows.iter().map(|(id, _)| shown(id).chars().count()).max();
            let wide = wide.unwrap_or(0);
            for (id, note) in rows {
                let none = if list.is_some() { "" } else { "(no note)" };
                let line = format!(
                    "  {:<wide$}  {}",
                    shown(id),
                    note.as_deref().unwrap_or(none)
                );
                println!("{}", line.trim_end());
            }
        }
    }
    Ok(())
}

const NO_NOTES: &str =
    "No notes yet. Write one with `stockwise watchlist note SYMBOL \"why you watch it\"`";

fn print_csv<'a>(lists: impl Iterator<Item = &'a Watchlist>) {
    println!("watchlist,symbol");
    for list in lists {
        for symbol in shown_all(&list.symbols) {
            println!("{},{}", csv_escape(&list.name), csv_escape(&symbol));
        }
    }
}

/// Change the lists, saying a mistake of the user as one.
fn edit<T>(
    path: &Path,
    edit: impl FnOnce(&mut SavedWatchlists) -> Result<T, WatchlistError>,
) -> Result<T> {
    match change(path, edit) {
        Ok(answer) => Ok(answer),
        Err(
            e @ (WatchlistError::NoSuchList { .. }
            | WatchlistError::Exists(_)
            | WatchlistError::BadName { .. }
            | WatchlistError::TooLong { .. }
            | WatchlistError::BadNote(_)),
        ) => bail_invalid!("{e}"),
        Err(e) => Err(e).context("your watchlists are unchanged"),
    }
}

/// Every symbol, or all those that are none.
fn parse_symbols(raw: &[String]) -> Result<Vec<InstrumentId>> {
    let mut ids = Vec::new();
    let mut bad = Vec::new();
    for symbol in raw.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        match symbol.parse::<InstrumentId>() {
            Ok(id) => ids.push(id),
            Err(e) => bad.push(format!("`{symbol}`: {e}")),
        }
    }
    if !bad.is_empty() {
        bail_invalid!(
            "no watchlist was changed, these are no symbols: {}",
            bad.join("; ")
        );
    }
    Ok(ids)
}

/// As the user typed it: `AAPL` rather than `AUTO:AAPL`.
pub(crate) fn shown(id: &InstrumentId) -> String {
    if id.venue() == "AUTO" {
        id.symbol().to_string()
    } else {
        id.to_string()
    }
}

fn shown_all(ids: &[InstrumentId]) -> Vec<String> {
    ids.iter().map(shown).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "stockwise-watchlist-cli-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join(watchlists::FILE_NAME)
    }

    fn settings() -> Vec<Watchlist> {
        let cfg = WorkspaceConfig::load_from_str(
            "[[groups]]\nname = 'core'\nwatch = ['AAPL', 'TCS.NS']\n",
        )
        .unwrap();
        settings_lists(&cfg)
    }

    fn run(path: &Path, action: WatchlistCommand) -> Result<()> {
        execute_at(path, &settings(), &action, OutputFormat::Json)
    }

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn create_add_remove_and_delete_change_the_file() {
        let path = scratch("flow");
        let name = "bse-smallcaps".to_string();
        run(
            &path,
            WatchlistCommand::Create {
                name: name.clone(),
                symbols: strings(&["SHILCTECH.BO"]),
            },
        )
        .unwrap();
        run(
            &path,
            WatchlistCommand::Add {
                name: "BSE-smallcaps".into(),
                symbols: strings(&["NETWEB.BO", "SHILCTECH.BO"]),
            },
        )
        .unwrap();
        let lists = SavedWatchlists::load(&path).unwrap().merged(&settings());
        assert_eq!(lists[1].name, name);
        assert_eq!(shown_all(&lists[1].symbols), ["SHILCTECH.BO", "NETWEB.BO"]);
        run(
            &path,
            WatchlistCommand::Remove {
                name: name.clone(),
                symbols: strings(&["SHILCTECH.BO"]),
            },
        )
        .unwrap();
        run(
            &path,
            WatchlistCommand::Move {
                name: name.clone(),
                place: 1,
            },
        )
        .unwrap();
        let lists = SavedWatchlists::load(&path).unwrap().merged(&settings());
        assert_eq!(lists[0].name, name);
        assert_eq!(shown_all(&lists[0].symbols), ["NETWEB.BO"]);
        run(&path, WatchlistCommand::Delete { name }).unwrap();
        let lists = SavedWatchlists::load(&path).unwrap().merged(&settings());
        assert_eq!(lists.len(), 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_wrong_symbol_or_name_changes_nothing_and_is_invalid_input() {
        let path = scratch("wrong");
        let err = run(
            &path,
            WatchlistCommand::Add {
                name: "core".into(),
                symbols: strings(&["NVDA", "A:B:C"]),
            },
        )
        .unwrap_err();
        assert_eq!(super::super::error::error_code(&err), "invalid_input");
        assert!(err.to_string().contains("`A:B:C`"), "{err}");
        let err = run(
            &path,
            WatchlistCommand::Delete {
                name: "nope".into(),
            },
        )
        .unwrap_err();
        assert_eq!(super::super::error::error_code(&err), "invalid_input");
        assert!(!path.exists());
    }

    #[test]
    fn a_note_is_written_kept_and_cleared() {
        let path = scratch("note");
        let note = |symbol: Option<&str>, text: Option<&str>, clear| {
            let action = WatchlistCommand::Note {
                symbol: symbol.map(Into::into),
                text: text.into_iter().map(Into::into).collect(),
                clear,
            };
            run(&path, action)
        };
        let saved = || SavedWatchlists::load(&path).unwrap().notes;
        note(None, None, false).unwrap();
        note(Some("TCS.NS"), None, false).unwrap();
        assert!(!path.exists(), "looking writes nothing");
        note(Some("TCS.NS"), Some("results on 12 January"), false).unwrap();
        let tcs: InstrumentId = "NSE:TCS".parse().unwrap();
        assert_eq!(saved()[&tcs], "results on 12 January");
        for (symbol, text) in [("TCS.NS", "two\nlines"), ("TCS.NS", " "), ("A:B:C", "x")] {
            let err = note(Some(symbol), Some(text), false).unwrap_err();
            assert_eq!(super::super::error::error_code(&err), "invalid_input");
        }
        assert_eq!(saved().len(), 1);
        for (text, clear) in [(None, true), (Some("x"), false), (None, false)] {
            let err = note(Some(" "), text, clear).unwrap_err();
            assert_eq!(super::super::error::error_code(&err), "invalid_input");
        }
        note(Some("TCS.NS"), None, true).unwrap();
        assert!(saved().is_empty());

        let show = |name: &str| run(&path, WatchlistCommand::Show { name: name.into() });
        show("CORE").unwrap();
        let err = show("nope").unwrap_err();
        assert!(err.to_string().contains("there are core"), "{err}");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn move_matches_name_case_insensitively() {
        let path = scratch("move-case");
        run(
            &path,
            WatchlistCommand::Create {
                name: "ai".into(),
                symbols: strings(&["NVDA"]),
            },
        )
        .unwrap();
        run(
            &path,
            WatchlistCommand::Create {
                name: "energy".into(),
                symbols: strings(&["XOM"]),
            },
        )
        .unwrap();
        // Order is [core, ai, energy]. Moving "AI" to place 2 must keep it at index 1
        // (with a case-sensitive lookup `at` fell back to 0 and shifted it to index 2).
        run(
            &path,
            WatchlistCommand::Move {
                name: "AI".into(),
                place: 2,
            },
        )
        .unwrap();
        let lists = SavedWatchlists::load(&path).unwrap().merged(&settings());
        let names: Vec<&str> = lists.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, ["core", "ai", "energy"]);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn create_deduplicates_reported_symbols() {
        let path = scratch("create-dedup");
        let done = apply_at(
            &path,
            &settings(),
            &WatchlistCommand::Create {
                name: "india".into(),
                symbols: strings(&["TCS.NS", "NSE:TCS", "INFY.NS", "INFY.NS"]),
            },
            OutputFormat::Json,
        )
        .unwrap()
        .unwrap();
        let Done::Symbols { changed, .. } = done else {
            panic!("expected Done::Symbols");
        };
        assert_eq!(shown_all(&changed.done), ["TCS.NS", "INFY.NS"]);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
