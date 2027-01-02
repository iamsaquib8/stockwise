//! The line of the desk to find a share by typing. While it is open, every letter goes into it and no
//! other key of the desk works.

use crate::app::{DeskCommand, DeskState, DeskTab, WatchGroupState, WatchRow};
use crate::auto::GroupKey;
use crate::status::Tone;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::str::FromStr;
use stockwise_types::{InstrumentId, Tick};

/// Longer than any symbol.
const MOST_LETTERS: usize = 40;
/// The group of the shares that were looked up.
const FOUND: &str = "Looked up";

/// What is typed to find a share.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchLine {
    /// The letters, as capitals.
    pub typed: String,
    /// Whether a share in the lists contains them.
    pub found: bool,
    from: Place,
}

/// Where the desk was when the line was opened.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Place {
    tab: DeskTab,
    group: Option<GroupKey>,
    instrument: Option<InstrumentId>,
}

fn matches(row: &WatchRow, typed: &str) -> bool {
    let symbol = row.instrument.symbol().to_ascii_uppercase();
    // Another name of the same share, such as NSE:INFY.
    symbol.contains(typed) || InstrumentId::from_str(typed).is_ok_and(|id| id == row.instrument)
}

impl DeskState {
    pub(crate) fn open_search(&mut self) {
        let from = Place {
            tab: self.tab,
            group: self.key_of(self.active_group),
            instrument: self.selected_instrument(),
        };
        if self.tab == DeskTab::Execution {
            // It shows no share.
            self.focus(DeskTab::Watchlist);
        }
        self.search = Some(SearchLine {
            typed: String::new(),
            found: true,
            from,
        });
    }

    pub(crate) fn handle_search_key(&mut self, key: KeyEvent) -> Option<DeskCommand> {
        let before = self.selected_instrument();
        let line = self.search.as_mut()?;
        let ctrl_or_alt = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => {
                let from = self.search.take()?.from;
                self.tab = from.tab;
                self.return_to(&from);
            }
            KeyCode::Enter => return self.end_search(before),
            KeyCode::Backspace => {
                line.typed.pop();
                self.find_first();
            }
            KeyCode::Char(c)
                if !ctrl_or_alt && c.is_ascii_graphic() && line.typed.len() < MOST_LETTERS =>
            {
                line.typed.push(c.to_ascii_uppercase());
                self.find_first();
            }
            _ => {}
        }
        self.moved(before)
    }

    /// The new share, when the cursor is on another one than `before`.
    fn moved(&self, before: Option<InstrumentId>) -> Option<DeskCommand> {
        let now = self.selected_instrument();
        now.filter(|id| Some(id) != before.as_ref())
            .map(DeskCommand::SelectInstrument)
    }

    fn go_to(&mut self, group: usize, instrument: Option<&InstrumentId>) {
        self.active_group = group;
        self.select(instrument);
    }

    fn return_to(&mut self, from: &Place) {
        let group = from
            .group
            .as_ref()
            .and_then(|key| self.place_of(key))
            .unwrap_or_else(|| self.active_group.min(self.groups.len().saturating_sub(1)));
        self.go_to(group, from.instrument.as_ref());
    }

    /// Every group from the one on screen on, each with its shares in the order on screen that match.
    fn places(&mut self, typed: &str) -> Vec<(usize, InstrumentId)> {
        let on_screen = self.active_group;
        let count = self.groups.len();
        let mut places = Vec::new();
        for group in (0..count).map(|n| (on_screen + n) % count) {
            self.active_group = group;
            let rows = self.sorted_rows();
            let found = rows.into_iter().filter(|row| matches(row, typed));
            places.extend(found.map(|row| (group, row.instrument.clone())));
        }
        self.active_group = on_screen;
        places
    }

    /// Go to the first share that contains what is typed, or back to where the search began.
    fn find_first(&mut self) {
        let Some(line) = self.search.clone() else {
            return;
        };
        self.return_to(&line.from);
        let first = if line.typed.is_empty() {
            None
        } else {
            self.places(&line.typed).into_iter().next()
        };
        if let Some(line) = &mut self.search {
            line.found = first.is_some() || line.typed.is_empty();
        }
        if let Some((group, id)) = first {
            self.go_to(group, Some(&id));
        }
    }

    fn end_search(&mut self, before: Option<InstrumentId>) -> Option<DeskCommand> {
        let line = self.search.take()?;
        if line.typed.is_empty() {
            self.find_next();
            return self.moved(before);
        }
        if line.found {
            self.last_search = line.typed;
            return None;
        }
        self.tab = line.from.tab;
        match InstrumentId::from_str(&line.typed) {
            Ok(id) => {
                self.say(Tone::Plain, format!("Looking for {}...", id.symbol()));
                self.looking_for = Some(id.clone());
                Some(DeskCommand::LookUp(id))
            }
            Err(_) => {
                self.status_line = format!("{} is not in your list, and is no symbol", line.typed);
                None
            }
        }
    }

    /// Go from the share under the cursor to the next one that the last search finds.
    fn find_next(&mut self) {
        if self.last_search.is_empty() {
            return;
        }
        let typed = self.last_search.clone();
        let places = self.places(&typed);
        let row = self.selected_row;
        let here = self.active_group;
        // Those of this group that are above the cursor come last.
        let above: Vec<InstrumentId> = self
            .sorted_rows()
            .into_iter()
            .take(row + 1)
            .map(|row| row.instrument.clone())
            .collect();
        let is_above = |(group, id): &&(usize, InstrumentId)| *group == here && above.contains(id);
        let next = places.iter().find(|place| !is_above(place));
        match next.or(places.first()).cloned() {
            Some((group, id)) => self.go_to(group, Some(&id)),
            None => self.status_line = format!("Nothing in your lists contains {typed}"),
        }
    }

    /// Take in the answer to [`DeskCommand::LookUp`]: the first price of the share, or why there is none. A
    /// share that exists joins a group of its own until the desk is closed.
    pub fn looked_up(&mut self, id: &InstrumentId, answer: Result<Tick, String>) {
        let wanted = self.looking_for.take_if(|asked| *asked == *id).is_some();
        let tick = match answer {
            Ok(tick) => tick,
            Err(why) => {
                self.status_line = format!("{} was not added: {why}", id.symbol());
                return;
            }
        };
        let selected = self.selected_instrument();
        let group = *self.found_group.get_or_insert_with(|| {
            self.groups.push(WatchGroupState::new(FOUND, Vec::new()));
            self.groups.len() - 1
        });
        let found = &mut self.groups[group];
        if !found.symbols.contains(id) {
            found.symbols.push(id.clone());
            found.rows.push(WatchRow::new(id.clone()));
        }
        self.sync_positions();
        self.apply_quote(&tick);
        // A key that was pressed since then belongs to the share that was on screen.
        if wanted && let Some(found) = self.found_group {
            self.go_to(found, Some(id));
        } else {
            self.select(selected.as_ref());
        }
        self.status_line = format!(
            "{} is in the group \"{FOUND}\" until you close the desk. Your settings file is unchanged",
            id.symbol()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render_text;
    use rust_decimal_macros::dec;
    use stockwise_types::{Currency, Price, Qty, SessionState};

    fn id(symbol: &str) -> InstrumentId {
        symbol.parse().unwrap()
    }

    /// Two groups in the order of the settings.
    fn desk() -> DeskState {
        let group = |name: &str, symbols: &[&str]| {
            WatchGroupState::new(name, symbols.iter().map(|s| id(s)).collect())
        };
        let groups = vec![
            group(
                "india",
                &["TCS.NS", "INFY.NS", "HDFCBANK.NS", "ICICIBANK.NS"],
            ),
            group("us", &["AAPL", "NVDA", "BAC"]),
        ];
        let mut state = DeskState::new(groups, Currency::USD, 1_000);
        state.sort = crate::SortOrder::Custom;
        state
    }

    fn press(state: &mut DeskState, code: KeyCode) -> Option<DeskCommand> {
        state.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn typed(state: &mut DeskState, text: &str) {
        for c in text.chars() {
            press(state, KeyCode::Char(c));
        }
    }

    fn at(state: &DeskState) -> String {
        let selected = state.selected_instrument().unwrap();
        format!("{} {}", state.active_group, selected.symbol())
    }

    fn tick(symbol: &str) -> Tick {
        Tick {
            instrument: id(symbol),
            ts_ns: 1,
            last: Price::try_new(dec!(110)).unwrap(),
            size: Qty::default(),
            bid: None,
            ask: None,
            session: SessionState::Regular,
        }
    }

    #[test]
    fn typing_goes_to_the_first_share_that_contains_the_letters() {
        let mut state = desk();
        typed(&mut state, "/bank");
        assert_eq!(at(&state), "0 HDFCBANK.NS");
        press(&mut state, KeyCode::Enter);
        assert!(state.search.is_none());
        // The next match, and around.
        for want in ["0 ICICIBANK.NS", "0 HDFCBANK.NS"] {
            typed(&mut state, "/");
            press(&mut state, KeyCode::Enter);
            assert_eq!(at(&state), want);
        }
        // The group on screen comes first, then the others.
        typed(&mut state, "/a");
        assert_eq!(at(&state), "0 HDFCBANK.NS");
        typed(&mut state, "ap");
        assert_eq!(at(&state), "1 AAPL");
        press(&mut state, KeyCode::Backspace);
        press(&mut state, KeyCode::Backspace);
        assert_eq!(at(&state), "0 HDFCBANK.NS");
        press(&mut state, KeyCode::Enter);
        // On through both groups.
        let mut seen = Vec::new();
        for _ in 0..4 {
            typed(&mut state, "/");
            press(&mut state, KeyCode::Enter);
            seen.push(at(&state));
        }
        assert_eq!(seen, ["0 ICICIBANK.NS", "1 AAPL", "1 NVDA", "1 BAC"]);
        // Another name of a share in the list.
        typed(&mut state, "/nse:infy");
        assert_eq!(at(&state), "0 INFY.NS");
    }

    #[test]
    fn esc_goes_back_to_where_the_search_began() {
        let mut state = desk();
        press(&mut state, KeyCode::Down);
        for tab in DeskTab::ALL {
            state.set_tab(tab);
            typed(&mut state, "/nvd");
            assert_eq!(at(&state), "1 NVDA");
            assert_ne!(state.tab, DeskTab::Execution, "it shows no share");
            press(&mut state, KeyCode::Esc);
            assert_eq!((at(&state).as_str(), state.tab), ("0 INFY.NS", tab));
            assert!(state.search.is_none());
        }
        // Letters that nothing contains leave the cursor where it was.
        typed(&mut state, "/nvdx");
        assert_eq!(at(&state), "0 INFY.NS");
    }

    #[test]
    fn no_key_of_the_desk_works_while_the_line_is_open() {
        let printed = (' '..='~').map(KeyCode::Char);
        let others = [
            KeyCode::Tab,
            KeyCode::BackTab,
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::Left,
            KeyCode::Home,
            KeyCode::Delete,
            KeyCode::F(1),
        ];
        for tab in DeskTab::ALL {
            for code in printed.clone().chain(others) {
                for modifiers in [KeyModifiers::NONE, KeyModifiers::SHIFT, KeyModifiers::ALT] {
                    let mut state = desk();
                    state.set_tab(tab);
                    typed(&mut state, "/");
                    let shown = state.tab;
                    // Alone, and after letters that nothing contains.
                    for before in ["", "##"] {
                        typed(&mut state, before);
                        let command = state.handle_key(KeyEvent::new(code, modifiers));
                        let what = format!("{code:?} {modifiers:?} after {before:?} on {tab:?}");
                        assert!(
                            matches!(command, None | Some(DeskCommand::SelectInstrument(_))),
                            "{what}: {command:?}"
                        );
                        assert!(!state.should_quit, "{what}");
                        assert!(state.order_ticket.is_none(), "{what}");
                        assert!(!state.kill_switch_armed, "{what}");
                        assert!(!state.show_paper, "{what}");
                        assert_eq!(state.sort, crate::SortOrder::Custom, "{what}");
                        assert_eq!(state.tab, shown, "{what}");
                        assert!(state.search.is_some(), "{what}");
                    }
                }
            }
        }
        // Each printed key is a letter, also `/`.
        let mut state = desk();
        typed(&mut state, "/qo!s1234arjk[]/");
        assert_eq!(state.search.unwrap().typed, "QO!S1234ARJK[]/");
        // Ctrl+C still quits.
        let mut state = desk();
        typed(&mut state, "/");
        state.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(state.should_quit);
    }

    #[test]
    fn a_slash_on_the_order_ticket_is_no_search() {
        let mut state = desk();
        typed(&mut state, "o/");
        assert!(state.search.is_none() && state.order_ticket.is_some());
        // And the ticket is for the share that was found.
        let mut state = desk();
        typed(&mut state, "/nvda");
        press(&mut state, KeyCode::Enter);
        typed(&mut state, "o");
        let ticket = state.order_ticket.unwrap();
        assert_eq!(id(&ticket.symbol), id("NVDA"));
    }

    #[test]
    fn a_share_that_is_in_no_list_is_looked_up_and_added_until_the_desk_closes() {
        let mut state = desk();
        typed(&mut state, "/sbin.ns");
        assert_eq!(at(&state), "0 TCS.NS");
        let asked = press(&mut state, KeyCode::Enter);
        assert_eq!(asked, Some(DeskCommand::LookUp(id("SBIN.NS"))));
        assert_eq!(state.groups.len(), 2);
        state.looked_up(&id("SBIN.NS"), Ok(tick("SBIN.NS")));
        assert_eq!(at(&state), "2 SBIN.NS");
        assert_eq!(
            state.selected_watch_row().unwrap().last,
            Some(tick("SBIN.NS").last)
        );
        assert!(state.quoted_instruments().contains(&id("SBIN.NS")));
        let screen = render_text(&state, 100, 24);
        assert!(
            screen.contains("Your settings file is unchanged"),
            "{screen}"
        );
        // It is found like the others now.
        press(&mut state, KeyCode::Char(']'));
        typed(&mut state, "/sbi");
        assert_eq!(at(&state), "2 SBIN.NS");

        // One that does not exist is told and not added.
        press(&mut state, KeyCode::Esc);
        typed(&mut state, "/nosuch");
        press(&mut state, KeyCode::Enter);
        let none = Err("there is no such symbol".to_string());
        state.looked_up(&id("NOSUCH"), none);
        assert!(state.status_line.contains("NOSUCH was not added"));
        assert_eq!(state.rows().count(), 8);
        assert_eq!(at(&state), "0 TCS.NS");
    }

    #[test]
    fn an_answer_that_comes_late_does_not_move_the_cursor() {
        let mut state = desk();
        typed(&mut state, "/sbin.ns");
        press(&mut state, KeyCode::Enter);
        press(&mut state, KeyCode::Down);
        typed(&mut state, "o");
        state.looked_up(&id("SBIN.NS"), Ok(tick("SBIN.NS")));
        assert_eq!(at(&state), "0 INFY.NS");
        assert_eq!(id(&state.order_ticket.unwrap().symbol), id("INFY.NS"));
        assert_eq!(state.groups[2].symbols, [id("SBIN.NS")]);
    }

    #[test]
    fn looked_up_goes_to_found_group_even_after_auto_lists_shift_it() {
        let mut state = desk();
        let mut pos =
            stockwise_types::Position::new(id("AAPL"), Currency::USD, rust_decimal::Decimal::ONE);
        pos.lots.push(stockwise_types::Lot {
            qty: Qty::new(dec!(1)),
            unit_cost: Price::try_new(dec!(100)).unwrap(),
            fee: rust_decimal::Decimal::ZERO,
            opened_ts_ns: 0,
        });
        state.declared_positions = vec![pos];
        state.sync_positions();
        assert_eq!(
            state
                .groups
                .iter()
                .map(|g| g.name.as_str())
                .collect::<Vec<_>>(),
            ["india", "us", "Holdings"]
        );

        typed(&mut state, "/sbin.ns");
        press(&mut state, KeyCode::Enter);
        state.looked_up(&id("SBIN.NS"), Ok(tick("SBIN.NS")));

        assert_eq!(state.active_group_state().unwrap().name, "Looked up");
        assert_eq!(state.selected_instrument(), Some(id("SBIN.NS")));
        assert_eq!(state.active_group, state.found_group.unwrap());
    }

    #[test]
    fn search_origin_follows_auto_list_shifts_and_handles_removal() {
        let mut state = desk();
        let mut paper =
            stockwise_types::Position::new(id("MSFT"), Currency::USD, rust_decimal::Decimal::ONE);
        paper.lots.push(stockwise_types::Lot {
            qty: Qty::new(dec!(2)),
            unit_cost: Price::try_new(dec!(300)).unwrap(),
            fee: rust_decimal::Decimal::ZERO,
            opened_ts_ns: 0,
        });
        state.paper_positions = vec![paper];
        state.sync_positions();
        state.active_group = state.auto_list(crate::auto::AutoKind::Paper).unwrap();
        assert_eq!(state.active_group, 2);

        typed(&mut state, "/nvd");
        assert_eq!(at(&state), "1 NVDA");

        // Holdings appears before Paper, shifting Paper from index 2 to 3.
        let mut declared =
            stockwise_types::Position::new(id("AAPL"), Currency::USD, rust_decimal::Decimal::ONE);
        declared.lots.push(stockwise_types::Lot {
            qty: Qty::new(dec!(1)),
            unit_cost: Price::try_new(dec!(100)).unwrap(),
            fee: rust_decimal::Decimal::ZERO,
            opened_ts_ns: 0,
        });
        state.declared_positions = vec![declared];
        state.sync_positions();
        assert_eq!(state.auto_list(crate::auto::AutoKind::Paper), Some(3));

        // Backspace back to empty search and Esc both return to Paper at its new index.
        for _ in 0..3 {
            press(&mut state, KeyCode::Backspace);
        }
        assert_eq!(state.active_group_state().unwrap().name, "Paper");
        assert_eq!(state.selected_instrument(), Some(id("MSFT")));

        typed(&mut state, "nvd");
        assert_eq!(at(&state), "1 NVDA");
        press(&mut state, KeyCode::Esc);
        assert_eq!(state.active_group_state().unwrap().name, "Paper");
        assert_eq!(state.selected_instrument(), Some(id("MSFT")));

        // If the origin auto list disappears while search moved focus away, Esc stays safe.
        typed(&mut state, "/nvd");
        assert_eq!(at(&state), "1 NVDA");
        state.paper_positions.clear();
        state.sync_positions();
        assert_eq!(state.auto_list(crate::auto::AutoKind::Paper), None);
        press(&mut state, KeyCode::Esc);
        assert!(state.active_group < state.groups.len());
    }

    #[test]
    fn the_line_fits_80_columns() {
        let mut state = desk();
        let screen = render_text(&state, 80, 24);
        assert!(screen.contains("/ Find") && screen.contains("q Quit"));
        typed(&mut state, "/info");
        let screen = render_text(&state, 80, 24);
        assert!(screen.contains("Find: INFO"), "{screen}");
        assert!(
            screen.contains("not in your list. Enter looks for exactly this symbol"),
            "{screen}"
        );
        assert!(screen.contains("Enter Stay there   Esc Go back"));
        typed(&mut state, &"X".repeat(100));
        let screen = render_text(&state, 80, 24);
        assert!(screen.contains("not in your list"), "{screen}");
        // The keys come first, for a narrow window.
        assert!(render_text(&state, 40, 12).contains("Enter Stay there   Esc Go back"));
        for width in [20, 45] {
            assert!(render_text(&state, width, 5).contains("Find: INFO"));
        }
    }
}
