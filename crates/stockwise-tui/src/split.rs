//! Two watchlists side by side. The one with the focus is in the usual fields of [`DeskState`], so that search,
//! tickets and the chart follow it; this module keeps the other one.

use crate::app::{DeskCommand, DeskState, DeskTab, SortOrder, WatchRow};
use crate::status::Tone;
use stockwise_types::InstrumentId;

/// Narrower desks show only the list with the focus.
pub(crate) const SPLIT_WIDTH: u16 = 100;

/// The list beside the one with the focus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtherList {
    /// Index into the groups of the desk.
    pub(crate) group: usize,
    /// The symbol under its cursor. Not the row, because a new price can move that.
    pub(crate) selected: Option<InstrumentId>,
    pub(crate) sort: SortOrder,
    /// It is left of the list with the focus.
    pub(crate) on_left: bool,
}

impl DeskState {
    /// Show two lists, or one again. The list with the focus stays, and the next one joins it on the right.
    pub(crate) fn toggle_split(&mut self) {
        let hidden = self.tab != DeskTab::Watchlist && !self.shows(DeskTab::Watchlist);
        if hidden {
            self.set_tab(DeskTab::Watchlist);
        } else {
            self.focus(DeskTab::Watchlist);
        }
        if self.split.is_some() {
            if !hidden {
                self.split = None;
                self.say(Tone::Plain, "One list".into());
            }
            return;
        }
        if self.groups.len() < 2 {
            self.status_line = "There is only one list. Press w, then c, to start another".into();
            return;
        }
        let group = (self.active_group + 1) % self.groups.len();
        // The symbol, so that a new price does not put the cursor on another one.
        let first = self.rows_in_order(group, self.sort);
        let first = first.first().map(|row| row.instrument.clone());
        self.split = Some(OtherList {
            group,
            selected: first,
            sort: self.sort,
            on_left: false,
        });
        self.say(
            Tone::Plain,
            "Two lists: Tab goes from one to the other, W shows one".into(),
        );
    }

    /// Give the left or the right list the focus. Returns the symbol there when it is another one.
    pub(crate) fn focus_list(&mut self, left: bool) -> Option<DeskCommand> {
        let before = self.selected_instrument();
        let next = self.split.take_if(|other| other.on_left == left)?;
        self.split = Some(OtherList {
            group: self.active_group,
            selected: before.clone(),
            sort: self.sort,
            on_left: !left,
        });
        self.active_group = next.group;
        self.sort = next.sort;
        self.selected_row = 0;
        self.select(next.selected.as_ref());
        let now = self.selected_instrument();
        now.filter(|id| Some(id) != before.as_ref())
            .map(DeskCommand::SelectInstrument)
    }

    /// The rows of the other list in its order, and the one under its cursor.
    pub(crate) fn other_rows(&self, other: &OtherList) -> (Vec<&WatchRow>, usize) {
        let rows = self.rows_in_order(other.group, other.sort);
        let chosen = other.selected.as_ref();
        let row = rows.iter().position(|r| Some(&r.instrument) == chosen);
        (rows, row.unwrap_or(0))
    }

    /// The groups changed: the other list is at `found` now, or gone, and then the one at its place is shown.
    pub(crate) fn keep_split(&mut self, found: Option<usize>) {
        let count = self.groups.len();
        if count < 2 {
            self.split = None;
        }
        let Some(other) = &mut self.split else {
            return;
        };
        other.group = found.unwrap_or(other.group).min(count - 1);
        if other.group == self.active_group {
            other.group = (other.group + 1) % count;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::WatchGroupState;
    use crate::render_text;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use stockwise_types::watchlists::Watchlist;
    use stockwise_types::{Currency, Price, Qty, SessionState, Tick};

    fn id(symbol: &str) -> InstrumentId {
        symbol.parse().unwrap()
    }

    fn group(name: &str, symbols: &[&str]) -> WatchGroupState {
        WatchGroupState::new(name, symbols.iter().map(|s| id(s)).collect())
    }

    fn desk() -> DeskState {
        let groups = vec![
            group("India", &["AAA.NS", "BBB.NS"]),
            group("Coins", &["BTC-USD", "ETH-USD"]),
            group("US", &["CCC"]),
        ];
        let mut state = DeskState::new(groups, Currency::INR, 1_000);
        state.sort = SortOrder::Custom;
        state
    }

    fn press(state: &mut DeskState, c: char) -> Option<DeskCommand> {
        state.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
    }

    fn at(state: &DeskState) -> String {
        state.selected_instrument().unwrap().symbol().to_string()
    }

    fn quote(state: &mut DeskState, symbol: &str, close: Decimal, last: Decimal) {
        let tick = Tick {
            instrument: id(symbol),
            last: Price::try_new(last).unwrap(),
            bid: None,
            ask: None,
            size: Qty::new(Decimal::ZERO),
            ts_ns: 1_000,
            session: SessionState::Regular,
        };
        state.apply_quote(&tick);
        state.apply_prev_close(&tick, Some(Price::try_new(close).unwrap()), 1_000);
    }

    /// The line of `screen` with both texts, in this order.
    fn has_line(screen: &str, left: &str, right: &str) -> bool {
        let mut lines = screen.lines();
        lines.any(|l| matches!((l.find(left), l.find(right)), (Some(a), Some(b)) if a < b))
    }

    /// The lists on the whole screen, without the other panes.
    fn lists(state: &DeskState, width: u16, height: u16) -> String {
        let mut state = state.clone();
        state.zoomed = true;
        render_text(&state, width, height)
    }

    #[test]
    fn two_lists_stand_side_by_side_and_one_again() {
        let mut state = desk();
        press(&mut state, 'W');
        for width in [100, 120, 160, 200] {
            let screen = lists(&state, width, 30);
            assert!(has_line(&screen, "> India", "Coins"), "{width}:\n{screen}");
            assert!(has_line(&screen, "AAA", "BTC-USD"), "{width}:\n{screen}");
            assert!(screen.contains("PAPER ORDERS"), "{width}:\n{screen}");
        }
        press(&mut state, 'W');
        assert_eq!(state.split, None);
        assert_eq!(at(&state), "AAA.NS");
        assert!(!lists(&state, 120, 30).contains("BTC-USD"));
    }

    #[test]
    fn only_the_list_with_the_focus_has_the_cursor_of_the_keys() {
        let mut state = desk();
        press(&mut state, 'W');
        let screen = lists(&state, 120, 30);
        assert!(has_line(&screen, "▸ AAA", "· BTC-USD"), "{screen}");
        press(&mut state, 'L');
        let screen = lists(&state, 120, 30);
        assert!(has_line(&screen, "· AAA", "▸ BTC-USD"), "{screen}");
        assert_eq!(screen.matches('▸').count(), 1, "{screen}");
    }

    #[test]
    fn a_narrow_desk_shows_the_list_with_the_focus_and_names_the_other() {
        let mut state = desk();
        press(&mut state, 'W');
        for width in [60, 80, 99] {
            let screen = render_text(&state, width, 24);
            assert!(screen.contains("AAA"), "{width}:\n{screen}");
            assert!(!screen.contains("BTC-USD"), "{width}:\n{screen}");
            assert!(screen.contains("L: Coins"), "{width}:\n{screen}");
        }
        press(&mut state, 'L');
        let screen = render_text(&state, 80, 24);
        assert!(screen.contains("BTC-USD"), "{screen}");
        assert!(screen.contains("H: India"), "{screen}");
    }

    #[test]
    fn each_list_keeps_its_cursor_its_order_and_its_group() {
        let mut state = desk();
        press(&mut state, 'W');
        press(&mut state, 'j');
        assert_eq!(at(&state), "BBB.NS");

        let moved = press(&mut state, 'L');
        assert_eq!(moved, Some(DeskCommand::SelectInstrument(id("BTC-USD"))));
        assert_eq!(press(&mut state, 'L'), None, "it has the focus already");
        press(&mut state, 's');
        assert_eq!(state.sort, SortOrder::ChangePct);
        state.handle_key(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::NONE));
        assert_eq!(at(&state), "CCC");

        press(&mut state, 'H');
        assert_eq!(
            (at(&state).as_str(), state.sort),
            ("BBB.NS", SortOrder::Custom)
        );
        let screen = lists(&state, 120, 30);
        assert!(has_line(&screen, "> India", "US"), "{screen}");
    }

    #[test]
    fn a_list_that_never_had_the_focus_keeps_its_cursor_too() {
        let mut state = desk();
        state.sort = SortOrder::ChangePct;
        quote(&mut state, "BTC-USD", dec!(100), dec!(120));
        press(&mut state, 'W');
        quote(&mut state, "ETH-USD", dec!(100), dec!(150));
        press(&mut state, 'L');
        assert_eq!(at(&state), "BTC-USD");
    }

    #[test]
    fn a_new_price_does_not_move_the_cursor_of_the_other_list() {
        let mut state = desk();
        state.sort = SortOrder::ChangePct;
        press(&mut state, 'W');
        press(&mut state, 'L');
        press(&mut state, 'j');
        let chosen = at(&state);
        press(&mut state, 'H');
        quote(&mut state, "BTC-USD", dec!(100), dec!(90));
        quote(&mut state, "ETH-USD", dec!(100), dec!(120));
        press(&mut state, 'L');
        assert_eq!(at(&state), chosen);
    }

    #[test]
    fn both_lists_are_quoted_and_get_their_exchange_rates() {
        let mut state = desk();
        assert!(!state.quoted_instruments().contains(&id("BTC-USD")));
        assert_eq!(state.needed_rates(), Vec::new());
        press(&mut state, 'W');
        let quoted = state.quoted_instruments();
        assert!(quoted.contains(&id("BTC-USD")) && quoted.contains(&id("AAA.NS")));
        assert_ne!(state.needed_rates(), Vec::new());
    }

    #[test]
    fn the_change_of_the_day_and_the_age_of_a_price_stay_in_half_the_width() {
        let mut state = desk();
        quote(&mut state, "BTC-USD", dec!(100), dec!(120));
        press(&mut state, 'W');
        let screen = lists(&state, 100, 30);
        let heads = screen.lines().find(|l| l.contains("SYMBOL")).unwrap();
        for name in ["SYMBOL", "STATE", "LAST", "CHG%"] {
            assert_eq!(heads.matches(name).count(), 2, "{name}:\n{screen}");
        }
        assert!(screen.contains("+20.00%"), "{screen}");
    }

    #[test]
    fn a_changed_file_keeps_both_lists_or_goes_back_to_one() {
        let mut state = desk();
        press(&mut state, 'W');
        let list = |name: &str, symbol: &str| Watchlist::new(name, vec![id(symbol)]);
        state.apply_watchlists(vec![
            list("US", "CCC"),
            list("Coins", "ETH-USD"),
            list("India", "AAA.NS"),
        ]);
        let screen = lists(&state, 120, 30);
        assert!(has_line(&screen, "> India", "Coins"), "{screen}");

        state.apply_watchlists(vec![list("US", "CCC"), list("India", "AAA.NS")]);
        let screen = lists(&state, 120, 30);
        assert!(has_line(&screen, "> India", "US"), "{screen}");

        state.apply_watchlists(vec![list("India", "AAA.NS")]);
        assert_eq!(state.split, None);
        assert_eq!(at(&state), "AAA.NS");
    }

    #[test]
    fn a_saved_list_with_the_typed_groups_name_stays_separate_on_reload() {
        let groups = vec![group("India", &["TCS.NS"]), group("India", &["INFY.NS"])];
        let mut state = DeskState::new(groups, Currency::INR, 1_000);
        state.typed_group = Some(0);
        state.sort = SortOrder::Custom;
        press(&mut state, 'W');

        let list = |name: &str, symbol: &str| Watchlist::new(name, vec![id(symbol)]);
        // Active is typed "India" (0), other is saved "India" (1).
        state.apply_watchlists(vec![list("India", "INFY.NS")]);
        assert_eq!(state.active_group, 0);
        assert_eq!(state.split.as_ref().unwrap().group, 1);
        let screen = lists(&state, 120, 30);
        assert!(has_line(&screen, "TCS", "INFY"), "{screen}");

        // A new saved list inserted before saved "India" shifts it to index 2.
        state.apply_watchlists(vec![list("US", "CCC"), list("India", "INFY.NS")]);
        assert_eq!(state.active_group, 0);
        assert_eq!(state.split.as_ref().unwrap().group, 2);

        // Reverse: focus saved "India" (2), other is typed "India" (0).
        press(&mut state, 'L');
        assert_eq!(state.active_group, 2);
        assert_eq!(state.split.as_ref().unwrap().group, 0);
        state.apply_watchlists(vec![list("India", "INFY.NS")]);
        assert_eq!(state.active_group, 1);
        assert_eq!(state.split.as_ref().unwrap().group, 0);
        let screen = lists(&state, 120, 30);
        assert!(has_line(&screen, "TCS", "INFY"), "{screen}");
    }

    #[test]
    fn deleting_the_active_group_moves_the_other_pane_to_a_different_group() {
        let mut state = desk();
        state.handle_key(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::NONE));
        press(&mut state, 'W');
        press(&mut state, 'L');
        assert_eq!(state.active_group, 2);
        assert_eq!(state.split.as_ref().unwrap().group, 1);

        let list = |name: &str, symbol: &str| Watchlist::new(name, vec![id(symbol)]);
        state.apply_watchlists(vec![list("India", "AAA.NS"), list("Coins", "BTC-USD")]);
        assert_eq!(state.active_group, 1);
        assert_eq!(state.split.as_ref().unwrap().group, 0);
        let screen = lists(&state, 120, 30);
        assert!(has_line(&screen, "India", "> Coins"), "{screen}");
    }

    #[test]
    fn one_list_cannot_be_split_and_the_desk_says_why() {
        let mut state = desk();
        state.groups.truncate(1);
        press(&mut state, 'W');
        assert_eq!(state.split, None);
        assert!(
            state.status_line.contains("only one list"),
            "{}",
            state.status_line
        );
        state.groups.clear();
        press(&mut state, 'W');
        assert_eq!(state.split, None);
    }

    #[test]
    fn from_another_tab_the_lists_come_first() {
        let mut state = desk();
        state.set_tab(DeskTab::Chart);
        press(&mut state, 'W');
        assert_eq!(state.tab, DeskTab::Watchlist);
        assert!(state.split.is_some());
        state.set_tab(DeskTab::Chart);
        press(&mut state, 'W');
        assert!(state.split.is_some(), "it is shown again, not closed");
        state.set_tab(DeskTab::Chart);
        assert_eq!(
            press(&mut state, 'L'),
            None,
            "the other list is not on screen"
        );
    }

    #[test]
    fn a_small_w_still_opens_the_manager() {
        let mut state = desk();
        press(&mut state, 'w');
        assert!(state.watchlist_prompt.is_some() && state.split.is_none());
    }

    #[test]
    fn no_key_in_the_bottom_line_is_cut_off() {
        let mut state = desk();
        for split in [false, true] {
            if split {
                press(&mut state, 'W');
            }
            for tab in DeskTab::ALL {
                state.set_tab(tab);
                for width in [80, 100, 120, 140, 170] {
                    let screen = render_text(&state, width, 24);
                    let last = screen.trim_end_matches('\n').lines().last().unwrap();
                    let whole = last.contains("q Quit") && last.contains(": Commands");
                    assert!(whole, "{tab:?} {width}: {last}");
                }
            }
        }
    }
}
