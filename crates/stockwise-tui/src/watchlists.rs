//! In-TUI watchlist manager prompt and live reload for `watchlists.json`.

use crate::app::{DeskCommand, DeskState, WatchGroupState};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::path::PathBuf;
use stockwise_types::InstrumentId;
use stockwise_types::watchlists::{MOST_NAME_CHARS, MOST_NOTE_CHARS, Watchlist};

/// Maximum symbol input length in the watchlist prompt.
const MOST_SYMBOL_CHARS: usize = 40;

/// Configuration for loading and saving watchlists while the desk is open.
#[derive(Debug, Clone)]
pub struct WatchlistSource {
    /// Path to `watchlists.json`.
    pub path: PathBuf,
    /// `[[groups]]` from `stockwise.toml`, merged until adopted into the file.
    pub settings: Vec<Watchlist>,
}

/// Mutation emitted by the watchlist manager prompt for the runner to save.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchlistAction {
    /// Create a new watchlist group.
    Create { name: String },
    /// Rename an existing watchlist group.
    Rename { from: String, to: String },
    /// Delete an existing watchlist group.
    Delete { name: String },
    /// Move an existing watchlist group left (`-1`) or right (`+1`).
    Shift { name: String, by: isize },
    /// Add a symbol to the end of an existing watchlist group.
    AddSymbol { name: String, symbol: InstrumentId },
    /// Remove a symbol from an existing watchlist group.
    RemoveSymbol { name: String, symbol: InstrumentId },
    /// Write a note about a symbol, or forget it when the text is empty.
    SetNote { symbol: InstrumentId, text: String },
}

/// Active mode of the in-TUI watchlist manager bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchlistMode {
    /// Choosing an action (`c` create, `a` add, `r` rename, `d` delete, `x` remove, `<`/`>` move).
    Menu,
    /// Typing a name for a new watchlist.
    CreateName,
    /// Typing a new name for `from`.
    RenameName { from: String },
    /// Typing a symbol to add to `target`.
    AddSymbol { target: String },
    /// Confirming deletion of `name`.
    ConfirmDelete { name: String },
    /// Confirming removal of `symbol` from `name`.
    ConfirmRemove { name: String, symbol: InstrumentId },
    /// Typing a note about `symbol`.
    Note { symbol: InstrumentId },
}

/// State of the in-TUI watchlist manager bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchlistPrompt {
    /// Current step in the manager flow.
    pub mode: WatchlistMode,
    /// Editable text buffer (used for create/rename/add).
    pub input: String,
}

impl WatchlistPrompt {
    /// Open the manager in action-menu mode.
    #[must_use]
    pub const fn menu() -> Self {
        Self {
            mode: WatchlistMode::Menu,
            input: String::new(),
        }
    }

    /// Short prompt label for rendering in the bottom bar.
    #[must_use]
    pub fn label(&self) -> String {
        match &self.mode {
            WatchlistMode::Menu => {
                "Watchlists: [c] Create  [a] Add symbol  [r] Rename  [d] Delete group  [x] Remove symbol  [n] Note  [</>] Move  [Esc] Close".into()
            }
            WatchlistMode::CreateName => format!("New watchlist name: {}█", self.input),
            WatchlistMode::RenameName { from } => {
                format!("Rename `{from}` to: {}█", self.input)
            }
            WatchlistMode::AddSymbol { target } => {
                format!("Add symbol to `{target}`: {}█", self.input)
            }
            WatchlistMode::Note { symbol } => {
                format!("Note on {}: {}█", shown(symbol), self.input)
            }
            WatchlistMode::ConfirmDelete { name } => {
                format!("Delete watchlist `{name}`? [y/Enter] Yes  [n/Esc] Cancel")
            }
            WatchlistMode::ConfirmRemove { name, symbol } => {
                format!(
                    "Remove `{}` from `{name}`? [y/Enter] Yes  [n/Esc] Cancel",
                    shown(symbol)
                )
            }
        }
    }
}

pub(crate) fn shown(id: &InstrumentId) -> String {
    if id.venue() == "AUTO" {
        id.symbol().to_string()
    } else {
        id.to_string()
    }
}

impl DeskState {
    /// Open the in-TUI watchlist manager bar.
    pub fn open_watchlist_manager(&mut self) {
        self.watchlist_prompt = Some(WatchlistPrompt::menu());
    }

    /// Ask whether to take the selected symbol out of its watchlist.
    pub(crate) fn ask_to_remove(&mut self) {
        self.watchlist_prompt = None;
        let Some(name) = self.active_managed_group_name() else {
            self.status_line = "Cannot remove symbols from this group".into();
            return;
        };
        let Some(symbol) = self.selected_instrument() else {
            self.status_line = "No symbol selected".into();
            return;
        };
        self.watchlist_prompt = Some(WatchlistPrompt {
            mode: WatchlistMode::ConfirmRemove { name, symbol },
            input: String::new(),
        });
    }

    /// Open the line for a note about the selected symbol, with the note it has.
    pub(crate) fn open_note(&mut self) {
        self.watchlist_prompt = self.selected_instrument().map(|symbol| WatchlistPrompt {
            input: self.notes.get(&symbol).cloned().unwrap_or_default(),
            mode: WatchlistMode::Note { symbol },
        });
        if self.watchlist_prompt.is_none() {
            self.status_line = "No symbol selected".into();
        }
    }

    /// Index of the active group if it is a user-managed watchlist (not typed symbols, one that fills itself, the broker's, or `Looked up`).
    fn is_special_group(&self, index: usize) -> bool {
        self.typed_group == Some(index)
            || self.groups.get(index).is_some_and(|g| g.auto.is_some())
            || self.found_group == Some(index)
            || self.broker.as_ref().is_some_and(|b| b.index == index)
    }

    /// Name of the active group if it is a user-managed watchlist.
    pub(crate) fn active_managed_group_name(&self) -> Option<String> {
        let idx = self.active_group;
        if self.is_special_group(idx) {
            return None;
        }
        self.groups.get(idx).map(|g| g.name.clone())
    }

    /// First user-managed watchlist name, if any.
    fn first_managed_group_name(&self) -> Option<String> {
        (0..self.groups.len())
            .find(|&idx| !self.is_special_group(idx))
            .and_then(|idx| self.groups.get(idx).map(|g| g.name.clone()))
    }

    /// Handle a key event while the watchlist manager bar is open.
    pub(crate) fn handle_watchlist_key(&mut self, key: KeyEvent) -> Option<DeskCommand> {
        let mode = self.watchlist_prompt.as_ref()?.mode.clone();
        let ctrl_or_alt = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);

        if matches!(key.code, KeyCode::Esc) {
            self.watchlist_prompt = None;
            return None;
        }

        match mode {
            WatchlistMode::Menu => self.handle_watchlist_menu_key(key),
            WatchlistMode::CreateName => {
                self.handle_text_prompt(key, ctrl_or_alt, MOST_NAME_CHARS, |state, input| {
                    let name = input.trim();
                    if name.is_empty() {
                        state.status_line = "Watchlist name cannot be empty".into();
                        return None;
                    }
                    Some(DeskCommand::Watchlist(WatchlistAction::Create {
                        name: name.to_string(),
                    }))
                })
            }
            WatchlistMode::RenameName { from } => {
                self.handle_text_prompt(key, ctrl_or_alt, MOST_NAME_CHARS, |state, input| {
                    let to = input.trim();
                    if to.is_empty() {
                        state.status_line = "Watchlist name cannot be empty".into();
                        return None;
                    }
                    Some(DeskCommand::Watchlist(WatchlistAction::Rename {
                        from,
                        to: to.to_string(),
                    }))
                })
            }
            WatchlistMode::AddSymbol { target } => {
                self.handle_text_prompt(key, ctrl_or_alt, MOST_SYMBOL_CHARS, |state, input| {
                    let raw = input.trim();
                    if raw.is_empty() {
                        state.status_line = "Symbol cannot be empty".into();
                        return None;
                    }
                    match raw.parse::<InstrumentId>() {
                        Ok(symbol) => Some(DeskCommand::Watchlist(WatchlistAction::AddSymbol {
                            name: target,
                            symbol,
                        })),
                        Err(e) => {
                            state.status_line = format!("`{raw}` is not a valid symbol: {e}");
                            None
                        }
                    }
                })
            }
            WatchlistMode::Note { symbol } => {
                self.handle_text_prompt(key, ctrl_or_alt, MOST_NOTE_CHARS, |_, text| {
                    Some(DeskCommand::Watchlist(WatchlistAction::SetNote {
                        symbol,
                        text,
                    }))
                })
            }
            WatchlistMode::ConfirmDelete { name } => match key.code {
                KeyCode::Char('y' | 'Y') | KeyCode::Enter => {
                    self.watchlist_prompt = None;
                    Some(DeskCommand::Watchlist(WatchlistAction::Delete { name }))
                }
                KeyCode::Char('n' | 'N') => {
                    self.watchlist_prompt = None;
                    None
                }
                _ => None,
            },
            WatchlistMode::ConfirmRemove { name, symbol } => match key.code {
                KeyCode::Char('y' | 'Y') | KeyCode::Enter => {
                    self.watchlist_prompt = None;
                    Some(DeskCommand::Watchlist(WatchlistAction::RemoveSymbol {
                        name,
                        symbol,
                    }))
                }
                KeyCode::Char('n' | 'N') => {
                    self.watchlist_prompt = None;
                    None
                }
                _ => None,
            },
        }
    }

    fn handle_watchlist_menu_key(&mut self, key: KeyEvent) -> Option<DeskCommand> {
        match key.code {
            KeyCode::Char('c' | 'C') => {
                self.watchlist_prompt = Some(WatchlistPrompt {
                    mode: WatchlistMode::CreateName,
                    input: String::new(),
                });
                None
            }
            KeyCode::Char('a' | 'A') => {
                let target = self
                    .active_managed_group_name()
                    .or_else(|| self.first_managed_group_name());
                let Some(target) = target else {
                    self.watchlist_prompt = None;
                    self.status_line = "Create a watchlist first (press w then c)".into();
                    return None;
                };
                // From a list that is no watchlist, the highlighted symbol is the one to add.
                let own = self.active_managed_group_name().is_some();
                let prefill = if !own && self.typed_group != Some(self.active_group) {
                    self.selected_instrument()
                        .map(|id| shown(&id))
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                self.watchlist_prompt = Some(WatchlistPrompt {
                    mode: WatchlistMode::AddSymbol { target },
                    input: prefill,
                });
                None
            }
            KeyCode::Char('r' | 'R') => {
                let Some(from) = self.active_managed_group_name() else {
                    self.watchlist_prompt = None;
                    self.status_line = "This group cannot be renamed".into();
                    return None;
                };
                self.watchlist_prompt = Some(WatchlistPrompt {
                    input: from.clone(),
                    mode: WatchlistMode::RenameName { from },
                });
                None
            }
            KeyCode::Char('d' | 'D') => {
                let Some(name) = self.active_managed_group_name() else {
                    self.watchlist_prompt = None;
                    self.status_line = "This group cannot be deleted".into();
                    return None;
                };
                self.watchlist_prompt = Some(WatchlistPrompt {
                    mode: WatchlistMode::ConfirmDelete { name },
                    input: String::new(),
                });
                None
            }
            KeyCode::Char('x' | 'X') => {
                self.ask_to_remove();
                None
            }
            KeyCode::Char('n' | 'N') => {
                self.open_note();
                None
            }
            KeyCode::Char('<' | '[') => {
                let Some(name) = self.active_managed_group_name() else {
                    self.watchlist_prompt = None;
                    self.status_line = "This group cannot be moved".into();
                    return None;
                };
                self.watchlist_prompt = None;
                Some(DeskCommand::Watchlist(WatchlistAction::Shift {
                    name,
                    by: -1,
                }))
            }
            KeyCode::Char('>' | ']') => {
                let Some(name) = self.active_managed_group_name() else {
                    self.watchlist_prompt = None;
                    self.status_line = "This group cannot be moved".into();
                    return None;
                };
                self.watchlist_prompt = None;
                Some(DeskCommand::Watchlist(WatchlistAction::Shift {
                    name,
                    by: 1,
                }))
            }
            _ => None,
        }
    }

    fn handle_text_prompt(
        &mut self,
        key: KeyEvent,
        ctrl_or_alt: bool,
        max_chars: usize,
        on_enter: impl FnOnce(&mut Self, String) -> Option<DeskCommand>,
    ) -> Option<DeskCommand> {
        match key.code {
            KeyCode::Enter => {
                let prompt = self.watchlist_prompt.take()?;
                on_enter(self, prompt.input)
            }
            KeyCode::Backspace => {
                if let Some(prompt) = self.watchlist_prompt.as_mut() {
                    prompt.input.pop();
                }
                None
            }
            KeyCode::Char(c) if !ctrl_or_alt && !c.is_control() => {
                if let Some(prompt) = self.watchlist_prompt.as_mut()
                    && prompt.input.chars().count() < max_chars
                {
                    prompt.input.push(c);
                }
                None
            }
            _ => None,
        }
    }

    /// Replace the user's watchlists with `lists`. The other groups and all prices stay: typed symbols, the
    /// broker's holdings, `Looked up` and the lists that fill themselves.
    pub fn apply_watchlists(&mut self, lists: Vec<Watchlist>) {
        // So that no price is lost with the last list of a holding.
        self.sync_auto_lists();
        let active = self.key_of(self.active_group);
        let other = self.split.as_ref().and_then(|o| self.key_of(o.group));
        let selected = self.selected_instrument();
        let live = self.live_rows();

        let keep = |index: Option<usize>| index.and_then(|i| self.groups.get(i).cloned());
        let typed = keep(self.typed_group);
        let broker = keep(self.broker.as_ref().map(|b| b.index));
        let found = keep(self.found_group);
        let auto: Vec<_> = self
            .groups
            .iter()
            .filter(|g| g.auto.is_some())
            .cloned()
            .collect();

        // Before the lists, where the desk began with it.
        self.typed_group = typed.is_some().then_some(0);
        let mut groups: Vec<WatchGroupState> = typed.into_iter().collect();
        groups.extend(lists.into_iter().map(|list| {
            let mut group = WatchGroupState::new(list.name, list.symbols);
            group.take_rows(&live);
            group
        }));
        if let (Some(group), Some(broker)) = (broker, &mut self.broker) {
            broker.index = groups.len();
            groups.push(group);
        }
        self.found_group = found.is_some().then_some(groups.len());
        groups.extend(found);
        groups.extend(auto);
        self.groups = groups;

        // A list that is gone leaves its place to the next one.
        let last = self.groups.len().saturating_sub(1);
        let active = active.and_then(|key| self.place_of(&key));
        self.active_group = active.unwrap_or(self.active_group).min(last);
        let other = other.and_then(|key| self.place_of(&key));
        self.keep_split(other);
        self.sync_positions();
        self.select(selected.as_ref());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use stockwise_types::{Currency, Price, Qty, SessionState, Tick};

    fn id(s: &str) -> InstrumentId {
        s.parse().unwrap()
    }

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    #[test]
    fn create_and_add_emit_watchlist_commands() {
        let mut state = DeskState::new(
            vec![WatchGroupState::new("core", vec![id("AAPL")])],
            Currency::USD,
            1000,
        );
        assert!(state.handle_key(key('w')).is_none());
        assert!(state.handle_key(key('c')).is_none());
        for c in "bse-smallcaps".chars() {
            state.handle_key(key(c));
        }
        let cmd = state.handle_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(
            cmd,
            Some(DeskCommand::Watchlist(WatchlistAction::Create {
                name: "bse-smallcaps".into()
            }))
        );

        state.handle_key(key('w'));
        state.handle_key(key('a'));
        for c in "SHILCTECH.BO".chars() {
            state.handle_key(key(c));
        }
        let cmd = state.handle_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(
            cmd,
            Some(DeskCommand::Watchlist(WatchlistAction::AddSymbol {
                name: "core".into(),
                symbol: id("SHILCTECH.BO"),
            }))
        );
    }

    #[test]
    fn n_writes_a_note_about_the_selected_symbol_in_any_list() {
        let mut state = DeskState::new(
            vec![WatchGroupState::new("core", vec![id("AAPL")])],
            Currency::USD,
            1000,
        );
        state.typed_group = Some(0);
        state.handle_key(key('n'));
        for c in "buy below 180, q".chars() {
            state.handle_key(key(c));
        }
        assert!(!state.should_quit, "every letter goes into the note");
        let sent = state.handle_key(KeyEvent::from(KeyCode::Enter));
        let note = |text: &str| {
            Some(DeskCommand::Watchlist(WatchlistAction::SetNote {
                symbol: id("AAPL"),
                text: text.into(),
            }))
        };
        assert_eq!(sent, note("buy below 180, q"));

        state.notes.insert(id("AAPL"), "buy below 180".to_string());
        // A problem with the price comes first, also when there never was one.
        let screen = crate::render_text(&state, 100, 24);
        let (waits, said) = (
            screen.find("waiting for the first"),
            screen.find("Note: buy"),
        );
        assert!(waits.unwrap() < said.unwrap(), "{screen}");
        state.groups[0].rows[0].last = Some(Price::try_new(dec!(190)).unwrap());
        let screen = crate::render_text(&state, 100, 24);
        assert!(screen.contains(" Note: buy below 180 · AAPL"), "{screen}");
        state.groups[0].rows[0].error = Some("no answer".into());
        let screen = crate::render_text(&state, 100, 24);
        let (problem, said) = (screen.find("old. no answer"), screen.find("Note: buy"));
        assert!(problem.unwrap() < said.unwrap(), "{screen}");

        // The old text can be changed, and an empty one forgets the note.
        state.handle_key(key('n'));
        for _ in 0..13 {
            state.handle_key(KeyEvent::from(KeyCode::Backspace));
        }
        assert_eq!(state.handle_key(KeyEvent::from(KeyCode::Enter)), note(""));
        state.handle_key(key('n'));
        assert_eq!(state.handle_key(KeyEvent::from(KeyCode::Esc)), None);
        assert_eq!(state.watchlist_prompt, None);
    }

    #[test]
    fn the_end_of_a_long_note_is_seen_while_it_is_typed() {
        let mut state = DeskState::new(
            vec![WatchGroupState::new("core", vec![id("AAPL")])],
            Currency::USD,
            1000,
        );
        state.handle_key(key('n'));
        for c in format!("{} end", "x".repeat(150)).chars() {
            state.handle_key(key(c));
        }
        for width in [60, 80, 120] {
            let screen = crate::render_text(&state, width, 24);
            assert!(screen.contains("x end█"), "{width}:\n{screen}");
            assert!(screen.contains("Note on AAPL"), "{width}:\n{screen}");
        }
        // Wide characters take two cells each, and the name can be longer than the window.
        state.watchlist_prompt.as_mut().unwrap().input = format!("{}end", "界".repeat(100));
        for width in [20, 40, 80, 81] {
            let screen = crate::render_text(&state, width, 24);
            assert!(screen.contains("end█"), "{width}:\n{screen}");
        }
        let mode = WatchlistMode::RenameName {
            from: "a name that is rather long for it".into(),
        };
        state.watchlist_prompt = Some(WatchlistPrompt {
            mode,
            input: "the new name".into(),
        });
        let screen = crate::render_text(&state, 30, 24);
        assert!(screen.contains("new name█"), "{screen}");
    }

    #[test]
    fn d_asks_before_it_takes_a_symbol_out_of_its_list() {
        let mut state = DeskState::new(
            vec![WatchGroupState::new("core", vec![id("AAPL")])],
            Currency::USD,
            1000,
        );
        assert_eq!(state.handle_key(key('d')), None);
        let label = state.watchlist_prompt.as_ref().unwrap().label();
        assert!(label.contains("Remove `AAPL` from `core`?"), "{label}");
        assert_eq!(
            state.handle_key(key('y')),
            Some(DeskCommand::Watchlist(WatchlistAction::RemoveSymbol {
                name: "core".into(),
                symbol: id("AAPL"),
            }))
        );
        state.typed_group = Some(0);
        state.handle_key(key('d'));
        assert_eq!(state.watchlist_prompt, None);
        assert!(state.status_line.contains("Cannot remove"));
        // No other tab shows the list.
        state.typed_group = None;
        state.set_tab(crate::DeskTab::Chart);
        state.handle_key(key('d'));
        assert_eq!(state.watchlist_prompt, None);
    }

    #[test]
    fn delete_and_remove_require_confirmation() {
        let mut state = DeskState::new(
            vec![WatchGroupState::new("core", vec![id("AAPL")])],
            Currency::USD,
            1000,
        );
        state.handle_key(key('w'));
        state.handle_key(key('d'));
        assert!(state.handle_key(key('n')).is_none());
        assert!(state.watchlist_prompt.is_none());

        state.handle_key(key('w'));
        state.handle_key(key('d'));
        assert_eq!(
            state.handle_key(key('y')),
            Some(DeskCommand::Watchlist(WatchlistAction::Delete {
                name: "core".into()
            }))
        );

        state.handle_key(key('w'));
        state.handle_key(key('x'));
        assert_eq!(
            state.handle_key(key('y')),
            Some(DeskCommand::Watchlist(WatchlistAction::RemoveSymbol {
                name: "core".into(),
                symbol: id("AAPL"),
            }))
        );
    }

    #[test]
    fn apply_watchlists_preserves_quotes_and_special_groups() {
        let mut state = DeskState::new(
            vec![WatchGroupState::new("core", vec![id("AAPL")])],
            Currency::USD,
            1000,
        );
        let tick = Tick {
            instrument: id("AAPL"),
            ts_ns: 1,
            last: Price::try_new(dec!(200)).unwrap(),
            size: Qty::new(dec!(1)),
            bid: None,
            ask: None,
            session: SessionState::Regular,
        };
        state.apply_quote(&tick);
        state.add_broker_group("OpenAlgo", vec![(id("INFY.NS"), dec!(5))]);

        state.apply_watchlists(vec![
            Watchlist::new("ai", vec![id("NVDA")]),
            Watchlist::new("core", vec![id("AAPL"), id("MSFT")]),
        ]);

        let names: Vec<&str> = state.groups.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["ai", "core", "OpenAlgo"]);
        assert_eq!(state.active_group, 1);
        assert_eq!(
            state.groups[1].rows[0].last,
            Some(Price::try_new(dec!(200)).unwrap())
        );
        assert_eq!(state.groups[2].name, "OpenAlgo");
        assert!(state.broker.is_some());
        assert_eq!(state.selected_instrument(), Some(id("AAPL")));
    }

    #[test]
    fn a_holding_keeps_its_row_and_price_when_its_list_is_deleted() {
        let mut state = DeskState::new(
            vec![WatchGroupState::new("core", vec![id("AAPL")])],
            Currency::USD,
            1000,
        );
        let mut pos =
            stockwise_types::Position::new(id("AAPL"), Currency::USD, rust_decimal::Decimal::ONE);
        pos.lots.push(stockwise_types::Lot {
            qty: Qty::new(dec!(2)),
            unit_cost: Price::try_new(dec!(180)).unwrap(),
            fee: rust_decimal::Decimal::ZERO,
            opened_ts_ns: 0,
        });
        state.declared_positions.push(pos);
        let tick = Tick {
            instrument: id("AAPL"),
            ts_ns: 1,
            last: Price::try_new(dec!(200)).unwrap(),
            size: Qty::new(dec!(1)),
            bid: None,
            ask: None,
            session: SessionState::Regular,
        };
        state.apply_quote(&tick);

        state.apply_watchlists(vec![]);
        assert_eq!(state.groups.len(), 1);
        assert_eq!(state.groups[0].name, "Holdings");
        assert_eq!(state.groups[0].symbols, [id("AAPL")]);
        assert_eq!(
            state.groups[0].rows[0].last,
            Some(Price::try_new(dec!(200)).unwrap())
        );
    }

    #[test]
    fn typed_symbols_are_no_watchlist_to_change() {
        let typed = WatchGroupState::new("watch", vec![id("TCS.NS")]);
        let mut state = DeskState::new(vec![typed], Currency::INR, 1000);
        state.typed_group = Some(0);
        let press = |state: &mut DeskState, keys: &str| {
            for key in keys.chars() {
                state.handle_key(KeyEvent::from(KeyCode::Char(key)));
            }
        };
        press(&mut state, "wa");
        assert_eq!(state.watchlist_prompt, None);
        let said = &state.status_line;
        assert!(said.contains("Create a watchlist first"), "{said}");
        press(&mut state, "wd");
        assert_eq!(state.watchlist_prompt, None);

        state.apply_watchlists(vec![Watchlist::new("ai", Vec::new())]);
        press(&mut state, "wa");
        let label = state.watchlist_prompt.as_ref().unwrap().label();
        assert!(label.contains("`ai`"), "{label}");
    }
}
