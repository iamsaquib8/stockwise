//! In-TUI watchlist manager prompt and live reload for `watchlists.json`.

use crate::app::{DeskCommand, DeskState, WatchGroupState, WatchRow};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::BTreeMap;
use std::path::PathBuf;
use stockwise_types::InstrumentId;
use stockwise_types::watchlists::{MOST_NAME_CHARS, Watchlist};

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
                "Watchlists: [c] Create  [a] Add symbol  [r] Rename  [d] Delete group  [x] Remove symbol  [</>] Move  [Esc] Close".into()
            }
            WatchlistMode::CreateName => format!("New watchlist name: {}█", self.input),
            WatchlistMode::RenameName { from } => {
                format!("Rename `{from}` to: {}█", self.input)
            }
            WatchlistMode::AddSymbol { target } => {
                format!("Add symbol to `{target}`: {}█", self.input)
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

    /// Index of the active group if it is a user-managed watchlist (not typed symbols, `holdings`, broker, or `Looked up`).
    fn is_special_group(&self, index: usize) -> bool {
        self.typed_group == Some(index)
            || self.holdings_group == Some(index)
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
                // When adding from the `Looked up` group, pre-fill the highlighted symbol.
                let prefill = if self.found_group == Some(self.active_group) {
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
                let Some(name) = self.active_managed_group_name() else {
                    self.watchlist_prompt = None;
                    self.status_line = "Cannot remove symbols from this group".into();
                    return None;
                };
                let Some(symbol) = self.selected_instrument() else {
                    self.watchlist_prompt = None;
                    self.status_line = "No symbol selected".into();
                    return None;
                };
                self.watchlist_prompt = Some(WatchlistPrompt {
                    mode: WatchlistMode::ConfirmRemove { name, symbol },
                    input: String::new(),
                });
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

    /// Replace user-managed watchlist groups with `lists` while preserving live quotes and special groups
    /// (typed symbols, `holdings`, broker, `Looked up`).
    pub fn apply_watchlists(&mut self, lists: Vec<Watchlist>) {
        let prev_group_name = self.active_group_state().map(|g| g.name.clone());
        let prev_symbol = self.selected_instrument();
        let on_typed = self.typed_group == Some(self.active_group);
        let other_on_typed = self
            .split
            .as_ref()
            .is_some_and(|o| self.typed_group == Some(o.group));
        let other_name = self.split.as_ref().and_then(|o| self.groups.get(o.group));
        let other_name = other_name.map(|g| g.name.clone());

        // Snapshot existing rows by instrument so live quotes are kept on reload.
        let mut live_rows: BTreeMap<InstrumentId, WatchRow> = BTreeMap::new();
        for group in &self.groups {
            for row in &group.rows {
                live_rows
                    .entry(row.instrument.clone())
                    .or_insert_with(|| row.clone());
            }
        }

        // Preserve special groups in their relative order.
        let mut holdings_group = self
            .holdings_group
            .and_then(|i| self.groups.get(i).cloned());
        let broker_group = self
            .broker
            .as_ref()
            .and_then(|b| self.groups.get(b.index).cloned());
        let found_group = self.found_group.and_then(|i| self.groups.get(i).cloned());

        // Before the lists, where the desk began with it.
        let typed_group = self.typed_group.and_then(|i| self.groups.get(i).cloned());
        self.typed_group = typed_group.is_some().then_some(0);
        let mut groups: Vec<WatchGroupState> = typed_group.into_iter().collect();
        groups.extend(lists.into_iter().map(|list| {
            let mut g = WatchGroupState::new(list.name, list.symbols);
            for row in &mut g.rows {
                if let Some(existing) = live_rows.get(&row.instrument) {
                    *row = existing.clone();
                }
            }
            g
        }));

        // Re-append holdings group only for declared positions no longer listed in any watchlist.
        let unlisted: Vec<InstrumentId> = self
            .declared_positions
            .iter()
            .map(|p| p.instrument.clone())
            .filter(|id| groups.iter().all(|g| !g.symbols.contains(id)))
            .collect();
        if !unlisted.is_empty() {
            let mut hg = holdings_group
                .take()
                .unwrap_or_else(|| WatchGroupState::new("holdings", Vec::new()));
            hg.symbols = InstrumentId::one_per_listing(unlisted);
            hg.rows = hg
                .symbols
                .iter()
                .map(|id| {
                    live_rows
                        .get(id)
                        .cloned()
                        .unwrap_or_else(|| WatchRow::new(id.clone()))
                })
                .collect();
            self.holdings_group = Some(groups.len());
            groups.push(hg);
        } else {
            self.holdings_group = None;
        }

        if let Some(bg) = broker_group {
            if let Some(broker) = self.broker.as_mut() {
                broker.index = groups.len();
            }
            groups.push(bg);
        }

        if let Some(fg) = found_group {
            self.found_group = Some(groups.len());
            groups.push(fg);
        } else {
            self.found_group = None;
        }

        self.groups = groups;
        self.sync_positions();

        // Restore active group by name, falling back to clamped index. A list can have the name of the typed group.
        let lists_from = usize::from(self.typed_group.is_some() && !on_typed);
        if let Some(name) = prev_group_name
            && let Some(idx) =
                (lists_from..self.groups.len()).find(|&i| self.groups[i].name == name)
        {
            self.active_group = idx;
        } else if self.groups.is_empty() {
            self.active_group = 0;
        } else {
            self.active_group = self.active_group.min(self.groups.len() - 1);
        }
        self.select(prev_symbol.as_ref());
        self.keep_split(other_name.as_deref(), other_on_typed);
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
    fn apply_watchlists_synthesizes_holdings_group_when_deleted_list_leaves_position_uncovered() {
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
        assert_eq!(state.holdings_group, None);

        // Deleting `core` leaves AAPL uncovered; synthesize `holdings` and keep its live quote.
        state.apply_watchlists(vec![]);
        assert_eq!(state.holdings_group, Some(0));
        assert_eq!(state.groups.len(), 1);
        assert_eq!(state.groups[0].name, "holdings");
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
