//! The keys of the desk, in one table. The bottom line, the help and the commands are made of it.

use crate::app::{DeskCommand, DeskState, DeskTab};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Longer than any command.
const MOST_LETTERS: usize = 40;

/// Where a key works.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum At {
    Everywhere,
    /// On every pane of the desk.
    Desk,
    /// On the list.
    List,
    /// While the chart is shown, and for `a` while it has the focus.
    Chart,
    Queue,
}

/// One row of the table.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Key {
    /// As it is shown.
    pub(crate) keys: &'static str,
    /// One or two words for the bottom line.
    pub(crate) short: &'static str,
    /// A sentence for the help, which is also the name of the command.
    pub(crate) what: &'static str,
    pub(crate) at: At,
    /// How long it stays in the bottom line when there is less room. 0 is never there.
    pub(crate) rank: u8,
    /// What the command presses. Keys that come in pairs have none.
    pub(crate) press: Option<char>,
}

const fn key(
    keys: &'static str,
    short: &'static str,
    what: &'static str,
    at: At,
    rank: u8,
    press: Option<char>,
) -> Key {
    Key {
        keys,
        short,
        what,
        at,
        rank,
        press,
    }
}

/// In the order of the bottom line and of the help.
pub(crate) const KEYS: [Key; 35] = [
    key(
        ":",
        "Commands",
        "Find a command by typing. Ctrl+K too",
        At::Everywhere,
        12,
        None,
    ),
    key("?", "Help", "Show all keys", At::Everywhere, 12, Some('?')),
    key(
        "a",
        "Approve",
        "Approve the selected proposal as a paper order",
        At::Queue,
        9,
        Some('a'),
    ),
    key(
        "x",
        "Reject",
        "Reject the selected proposal",
        At::Queue,
        9,
        Some('x'),
    ),
    key(
        "1-5",
        "Tabs",
        "Open a tab. ← and → go to the one beside it",
        At::Everywhere,
        6,
        None,
    ),
    key(
        "Tab",
        "Pane",
        "Go to the next pane, with Shift to the one before",
        At::Desk,
        8,
        None,
    ),
    key(
        "H J K L",
        "",
        "Go to the pane on the left, below, above or on the right",
        At::Desk,
        0,
        None,
    ),
    key(
        "z",
        "Zoom",
        "Zoom this pane, or show all again. Esc goes back too",
        At::Desk,
        6,
        Some('z'),
    ),
    key(
        "< >",
        "",
        "Make the list narrower or wider",
        At::Desk,
        0,
        None,
    ),
    key(
        "- +",
        "",
        "Make the panes below the chart lower or higher",
        At::Desk,
        0,
        None,
    ),
    key(
        "=",
        "",
        "Give all panes their usual sizes again",
        At::Desk,
        0,
        Some('='),
    ),
    key(
        "[ ]",
        "List",
        "Show the list before or after this one",
        At::Desk,
        7,
        None,
    ),
    key(
        "m",
        "Marks",
        "Mark your buys and sells on the chart, or not",
        At::Chart,
        9,
        Some('m'),
    ),
    key(
        "a",
        "Paper/Own",
        "Mark the trades of the paper account, or your own",
        At::Chart,
        8,
        Some('a'),
    ),
    key(
        "j k",
        "Move",
        "Go down or up. The arrows do the same",
        At::Everywhere,
        4,
        None,
    ),
    key(
        "g G",
        "",
        "Go to the first or the last row",
        At::Everywhere,
        0,
        None,
    ),
    key(
        "/",
        "Find",
        "Find a share by a part of its symbol",
        At::Everywhere,
        8,
        Some('/'),
    ),
    key(
        "w",
        "Lists",
        "Create, rename, delete and fill watchlists",
        At::Everywhere,
        5,
        Some('w'),
    ),
    key(
        "W",
        "Two lists",
        "Show two lists, or one again",
        At::Everywhere,
        3,
        Some('W'),
    ),
    key(
        "a",
        "Account",
        "Show your holdings or the paper account",
        At::List,
        4,
        Some('a'),
    ),
    key(
        "d",
        "Remove",
        "Take this symbol out of its list",
        At::List,
        2,
        Some('d'),
    ),
    key(
        "n",
        "Note",
        "Write a note on this symbol",
        At::Desk,
        3,
        Some('n'),
    ),
    key(
        "s",
        "Sort",
        "Sort the list in another order",
        At::Everywhere,
        4,
        Some('s'),
    ),
    key(
        "Enter",
        "",
        "Show the chart of this symbol on the whole screen",
        At::List,
        0,
        None,
    ),
    key(
        "o",
        "Order",
        "Open the ticket for a paper order",
        At::Everywhere,
        9,
        Some('o'),
    ),
    key(
        "b",
        "",
        "Open the ticket for a paper order to buy",
        At::Everywhere,
        0,
        Some('b'),
    ),
    key(
        "!",
        "Halt",
        "Halt new paper trades, or allow them again",
        At::Everywhere,
        9,
        Some('!'),
    ),
    key(
        "r",
        "Refresh",
        "Ask for fresh prices",
        At::Everywhere,
        2,
        Some('r'),
    ),
    key(
        "q",
        "Quit",
        "Close the desk. Ctrl+C too",
        At::Everywhere,
        11,
        Some('q'),
    ),
    key("w c", "", "New list: start a watchlist", At::List, 0, None),
    key("w a", "", "Add a symbol to this list", At::List, 0, None),
    key("w r", "", "Rename this list", At::List, 0, None),
    key("w d", "", "Delete this list", At::List, 0, None),
    key("w <", "", "Move this list to the left", At::List, 0, None),
    key("w >", "", "Move this list to the right", At::List, 0, None),
];

/// What a command does.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Act {
    /// Press these keys, after going to where they work.
    Press(At, Vec<char>),
    Tab(DeskTab),
    Pane(DeskTab),
    List(usize),
}

/// One line of the commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) name: String,
    /// The key that does the same, where there is one.
    pub(crate) keys: &'static str,
    /// Another word that finds it.
    word: &'static str,
    act: Act,
}

/// The line to type a command, while it is open.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Palette {
    pub(crate) typed: String,
    /// Which of the commands that fit is chosen.
    pub(crate) chosen: usize,
}

impl DeskState {
    /// Whether a key that works `at` a place does something now.
    pub(crate) fn works(&self, key: &Key) -> bool {
        let queue = self.tab == DeskTab::Queue;
        let chart = self.tab == DeskTab::Chart;
        match key.at {
            At::Everywhere => true,
            At::Desk => !queue,
            // `a` belongs to the chart only while that has the focus.
            At::List if key.keys == "a" => !queue && !chart,
            At::List => self.tab == DeskTab::Watchlist,
            At::Chart if key.keys == "a" => chart,
            At::Chart => self.shows(DeskTab::Chart),
            At::Queue => queue,
        }
    }

    /// What the bottom line calls `key` now.
    pub(crate) fn short_name(&self, key: &Key) -> &'static str {
        match key.keys {
            "z" if self.zoomed => "All panes",
            "W" if self.split.is_some() => "One list",
            _ => key.short,
        }
    }

    fn entries(&self) -> Vec<Entry> {
        let lists = self.groups.iter().enumerate().map(|(index, group)| Entry {
            name: format!("List: {}", group.name),
            keys: "",
            word: "",
            act: Act::List(index),
        });
        let tabs = ["1", "2", "3", "4", "5"];
        let tabs = DeskTab::ALL.iter().zip(tabs).map(|(tab, keys)| Entry {
            name: format!("Tab: {}", tab.short_label()),
            keys,
            word: "",
            act: Act::Tab(*tab),
        });
        let panes = [
            ("Pane: List", DeskTab::Watchlist),
            ("Pane: Chart", DeskTab::Chart),
            ("Pane: Signal", DeskTab::Signal),
            ("Pane: Book", DeskTab::OrderBook),
            ("Pane: Paper & risk", DeskTab::Execution),
        ];
        let panes = panes.into_iter().map(|(name, pane)| Entry {
            name: name.into(),
            keys: "",
            word: "",
            act: Act::Pane(pane),
        });
        let queue = self.tab == DeskTab::Queue;
        let keys = KEYS.iter().filter(|key| key.at != At::Queue || queue);
        let keys = keys.filter_map(|key| {
            // `w c` is typed as two keys.
            let typed: Vec<char> = key.keys.chars().filter(|c| *c != ' ').collect();
            let press = match key.press {
                Some(press) => vec![press],
                None if key.keys.starts_with("w ") => typed,
                None => return None,
            };
            Some(Entry {
                name: key.what.into(),
                keys: key.keys,
                word: key.short,
                act: Act::Press(key.at, press),
            })
        });
        lists.chain(tabs).chain(panes).chain(keys).collect()
    }

    /// The commands that fit what is typed, the best first.
    pub(crate) fn fitting(&self, typed: &str) -> Vec<Entry> {
        let typed = typed.to_lowercase();
        // The short word of the first drafts for a watchlist.
        let words = typed.split_whitespace();
        let words: Vec<&str> = words.map(|w| if w == "wl" { "list" } else { w }).collect();
        let mut fitting: Vec<(usize, Entry)> = self
            .entries()
            .into_iter()
            .filter_map(|entry| {
                let name = format!("{} {}", entry.name, entry.word).to_lowercase();
                Some((fit(&name, &words)?, entry))
            })
            .collect();
        // The sort keeps the order of those that fit as well.
        fitting.sort_by_key(|(worse, _)| *worse);
        fitting.into_iter().map(|(_, entry)| entry).collect()
    }

    pub(crate) fn handle_palette_key(&mut self, key: KeyEvent) -> Option<DeskCommand> {
        let ctrl_or_alt = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let palette = self.palette.as_mut()?;
        match key.code {
            KeyCode::Esc => self.palette = None,
            KeyCode::Up | KeyCode::BackTab => palette.chosen = palette.chosen.saturating_sub(1),
            KeyCode::Down | KeyCode::Tab => {
                let typed = palette.typed.clone();
                let last = self.fitting(&typed).len().saturating_sub(1);
                if let Some(palette) = &mut self.palette {
                    palette.chosen = (palette.chosen + 1).min(last);
                }
            }
            KeyCode::Backspace => {
                palette.typed.pop();
                palette.chosen = 0;
            }
            KeyCode::Char(c)
                if !ctrl_or_alt
                    && !c.is_control()
                    && palette.typed.chars().count() < MOST_LETTERS =>
            {
                palette.typed.push(c);
                palette.chosen = 0;
            }
            KeyCode::Enter => {
                let palette = self.palette.take()?;
                let entry = self.fitting(&palette.typed).into_iter().nth(palette.chosen);
                let Some(entry) = entry else {
                    self.status_line = format!("No command fits \"{}\"", palette.typed);
                    return None;
                };
                return self.run(entry.act);
            }
            _ => {}
        }
        None
    }

    fn run(&mut self, act: Act) -> Option<DeskCommand> {
        let before = self.selected_instrument();
        match act {
            Act::Tab(tab) => self.set_tab(tab),
            Act::Pane(pane) => self.focus(pane),
            Act::List(index) => {
                if self.tab == DeskTab::Queue {
                    self.set_tab(DeskTab::Watchlist);
                }
                self.active_group = index;
                self.selected_row = 0;
            }
            Act::Press(at, keys) => {
                match at {
                    At::Everywhere | At::Queue => {}
                    At::Desk if self.tab == DeskTab::Queue => self.set_tab(DeskTab::Watchlist),
                    At::Desk => {}
                    At::List if self.shows(DeskTab::Watchlist) => self.focus(DeskTab::Watchlist),
                    At::List => self.set_tab(DeskTab::Watchlist),
                    At::Chart if self.shows(DeskTab::Chart) => self.focus(DeskTab::Chart),
                    At::Chart => self.set_tab(DeskTab::Chart),
                }
                let mut command = None;
                for key in keys {
                    command = self.handle_key(KeyEvent::from(KeyCode::Char(key)));
                }
                return command;
            }
        }
        let now = self.selected_instrument();
        now.filter(|id| Some(id) != before.as_ref())
            .map(DeskCommand::SelectInstrument)
    }

    /// The help: first the keys of this place, then those of everywhere. Each line is a key and what it does, and
    /// one without a key is a heading.
    pub(crate) fn help_lines(&self) -> Vec<(&'static str, &'static str)> {
        let here = match self.tab {
            DeskTab::Queue => "On the queue",
            DeskTab::Chart => "On the chart",
            DeskTab::Watchlist => "On the list",
            _ => "On this pane",
        };
        let all = |at: fn(At) -> bool| {
            let keys = KEYS.iter().filter(move |key| at(key.at) && self.works(key));
            keys.map(|key| (key.keys, key.what))
        };
        let mut lines = vec![("", here)];
        lines.extend(all(|at| matches!(at, At::List | At::Chart | At::Queue)));
        if lines.len() == 1 {
            lines.clear();
        }
        if self.tab != DeskTab::Queue {
            lines.push(("", "On the desk"));
            lines.extend(all(|at| at == At::Desk));
        }
        lines.push(("", "Everywhere"));
        lines.extend(all(|at| at == At::Everywhere));
        lines.push((
            "",
            "Orders are paper orders. Educational, no advice: DISCLAIMER.md",
        ));
        lines
    }

    /// The help is open at a line; any other key closes it.
    pub(crate) fn handle_help_key(&mut self, key: KeyEvent) {
        let Some(line) = self.help else {
            return;
        };
        let last = self.help_lines().len().saturating_sub(1);
        self.help = match key.code {
            KeyCode::Char('j') | KeyCode::Down => Some((line + 1).min(last)),
            KeyCode::Char('k') | KeyCode::Up => Some(line.saturating_sub(1)),
            KeyCode::PageDown | KeyCode::Char(' ') => Some((line + 10).min(last)),
            KeyCode::PageUp => Some(line.saturating_sub(10)),
            _ => None,
        };
    }
}

/// How badly `name` fits the `words`: 0 when it starts with the first one. `None` when it does not fit.
fn fit(name: &str, words: &[&str]) -> Option<usize> {
    let mut worst = 0;
    for (n, word) in words.iter().enumerate() {
        let place = match name.find(word) {
            Some(0) if n == 0 => 0,
            Some(at) if name[..at].ends_with([' ', ':']) => 1,
            Some(_) => 2,
            None if has_letters(name, word) => 3,
            None => return None,
        };
        worst = worst.max(place);
    }
    Some(worst)
}

/// Whether `name` has the letters of `word` in their order, such as `rfr` for refresh.
fn has_letters(name: &str, word: &str) -> bool {
    let mut letters = name.chars();
    word.chars().all(|c| letters.any(|l| l == c))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{SortOrder, WatchGroupState};
    use crate::render_text;
    use stockwise_types::Currency;

    const TABS: [DeskTab; 6] = [
        DeskTab::Watchlist,
        DeskTab::Chart,
        DeskTab::OrderBook,
        DeskTab::Execution,
        DeskTab::Queue,
        DeskTab::Signal,
    ];

    fn desk(size: (u16, u16)) -> DeskState {
        let group = |name: &str, symbols: [&str; 3]| {
            WatchGroupState::new(name, symbols.map(|s| s.parse().unwrap()).to_vec())
        };
        let groups = vec![
            group("India", ["AAA.NS", "BBB.NS", "CCC.NS"]),
            group("Coins", ["BTC-USD", "ETH-USD", "SOL-USD"]),
        ];
        let mut state = DeskState::new(groups, Currency::INR, 1_000);
        state.sort = SortOrder::Custom;
        state.size = size;
        state
    }

    fn press(state: &mut DeskState, keys: &str) -> Option<DeskCommand> {
        let mut command = None;
        for key in keys.chars() {
            command = state.handle_key(KeyEvent::from(KeyCode::Char(key)));
        }
        command
    }

    /// Open the commands, type `text` and press Enter.
    fn command(state: &mut DeskState, text: &str) -> Option<DeskCommand> {
        press(state, ":");
        press(state, text);
        state.handle_key(KeyEvent::from(KeyCode::Enter))
    }

    #[test]
    fn every_key_that_does_something_is_in_the_table() {
        for tab in TABS {
            for c in '!'..='~' {
                let mut state = desk((160, 40));
                state.focus(tab);
                state.selected_row = 1;
                let before = format!("{state:?}");
                let command = state.handle_key(KeyEvent::from(KeyCode::Char(c)));
                let does = command.is_some() || format!("{state:?}") != before;
                let named = |key: &&Key| {
                    let lower = c.to_ascii_lowercase().to_string();
                    let digits = key.keys == "1-5" && ('1'..='5').contains(&c);
                    let mut names = key.keys.split(' ');
                    !key.keys.starts_with("w ")
                        && (digits || names.any(|name| name == c.to_string() || name == lower))
                };
                let listed = KEYS
                    .iter()
                    .filter(|key| state_works(tab, key))
                    .any(|k| named(&k));
                if does {
                    assert!(listed, "`{c}` works on {tab:?} and is in no help");
                }
            }
        }
    }

    fn state_works(tab: DeskTab, key: &Key) -> bool {
        let mut state = desk((160, 40));
        state.focus(tab);
        state.works(key)
    }

    #[test]
    fn the_bottom_line_keeps_what_matters_at_every_width() {
        for tab in TABS {
            for width in 44..=220 {
                let mut state = desk((width, 30));
                state.focus(tab);
                let screen = render_text(&state, width, 30);
                let last = screen.trim_end().lines().last().unwrap();
                for text in [": Commands", "? Help", "q Quit"] {
                    assert!(last.contains(text), "{text} {tab:?} {width}: {last}");
                }
            }
        }
        let mut state = desk((200, 30));
        let last = |state: &DeskState| {
            let screen = render_text(state, 200, 30);
            screen.trim_end().lines().last().unwrap().to_string()
        };
        assert!(last(&state).contains("W Two lists") && last(&state).contains("z Zoom"));
        assert!(last(&state).contains("Educational") && last(&state).contains("DISCLAIMER.md"));
        press(&mut state, "Wz");
        assert!(last(&state).contains("W One list") && last(&state).contains("z All panes"));
        press(&mut state, "5");
        assert!(last(&state).contains("x Reject") && !last(&state).contains("d Remove"));
    }

    #[test]
    fn the_help_has_the_keys_of_the_place_first_and_can_be_read_to_its_end() {
        for size in [(60, 16), (80, 24), (160, 50)] {
            let mut state = desk(size);
            press(&mut state, "?");
            let draw = |state: &DeskState| render_text(state, size.0, size.1);
            let first = draw(&state);
            assert!(
                first.contains("On the list") && first.contains("PAPER"),
                "{first}"
            );
            let mut seen = first.clone();
            for _ in 0..40 {
                assert_eq!(press(&mut state, "j"), None);
                seen += &draw(&state);
            }
            for key in KEYS.iter().filter(|key| state.works(key)) {
                let start: String = key.what.chars().take(20).collect();
                assert!(seen.contains(&start), "{start} {size:?}");
            }
            assert!(seen.contains("no advice"), "{seen}");
            // The help takes every key, and closes.
            assert_eq!(press(&mut state, "q"), None);
            assert!(!state.should_quit && state.help.is_none());
        }
    }

    #[test]
    fn a_command_does_what_its_key_does() {
        let mut state = desk((160, 40));
        assert!(matches!(
            command(&mut state, "refresh"),
            Some(DeskCommand::RefreshNow)
        ));
        command(&mut state, "sort");
        assert_eq!(state.sort, SortOrder::ChangePct);
        command(&mut state, "tab: book");
        assert_eq!((state.tab, state.zoomed), (DeskTab::OrderBook, true));
        command(&mut state, "pane signal");
        assert_eq!(state.tab, DeskTab::Signal);
        let moved = command(&mut state, "coins");
        assert!(matches!(moved, Some(DeskCommand::SelectInstrument(_))));
        assert_eq!(state.active_group, 1);
        command(&mut state, "wl india");
        assert_eq!(state.active_group, 0);
        // These work on the list, so the list gets the focus first.
        command(&mut state, "rename this");
        let label = state.watchlist_prompt.as_ref().unwrap().label();
        assert!(label.contains("Rename `India`"), "{label}");
        state.handle_key(KeyEvent::from(KeyCode::Esc));
        command(&mut state, "new list");
        let label = state.watchlist_prompt.as_ref().unwrap().label();
        assert!(label.contains("New watchlist name"), "{label}");
        state.handle_key(KeyEvent::from(KeyCode::Esc));
        command(&mut state, "qit");
        assert!(state.should_quit, "the letters in their order are enough");
    }

    #[test]
    fn no_command_places_or_approves_an_order_by_itself() {
        for tab in TABS {
            let count = {
                let mut state = desk((160, 40));
                state.focus(tab);
                state.fitting("").len()
            };
            for n in 0..count {
                let mut state = desk((160, 40));
                state.focus(tab);
                press(&mut state, ":");
                for _ in 0..n {
                    state.handle_key(KeyEvent::from(KeyCode::Down));
                }
                let done = state.handle_key(KeyEvent::from(KeyCode::Enter));
                let order = matches!(
                    done,
                    Some(DeskCommand::SubmitOrder { .. } | DeskCommand::ApproveProposal(_))
                );
                assert!(!order, "{tab:?} {n}: {done:?}");
                assert_eq!(state.palette, None);
            }
        }
    }

    #[test]
    fn every_letter_goes_into_the_commands_and_esc_closes_them() {
        let mut state = desk((160, 40));
        state.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert_eq!(state.selected_row, 0);
        for c in '!'..='~' {
            assert_eq!(press(&mut state, &c.to_string()), None);
        }
        assert!(!state.should_quit && !state.kill_switch_armed && state.order_ticket.is_none());
        let screen = render_text(&state, 80, 24);
        assert!(
            screen.contains("No command fits") && screen.contains("PAPER"),
            "{screen}"
        );
        assert_eq!(state.handle_key(KeyEvent::from(KeyCode::Enter)), None);
        assert!(state.status_line.contains("No command fits"));
        press(&mut state, ":");
        state.handle_key(KeyEvent::from(KeyCode::Esc));
        assert_eq!(state.palette, None);
        press(&mut state, ":");
        state.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(state.should_quit);
    }

    #[test]
    fn the_chosen_command_is_always_on_the_screen() {
        for size in [(40, 12), (80, 24), (160, 40)] {
            let mut state = desk(size);
            press(&mut state, ":");
            for _ in 0..60 {
                let screen = render_text(&state, size.0, size.1);
                let over = screen.lines().skip(1).take(16);
                assert!(over.filter(|l| l.contains("│ ▸ ")).count() >= 1, "{screen}");
                state.handle_key(KeyEvent::from(KeyCode::Down));
            }
        }
    }

    #[test]
    fn b_opens_a_ticket_and_g_goes_to_the_ends() {
        let mut state = desk((160, 40));
        assert!(press(&mut state, "G").is_some());
        assert_eq!(state.selected_row, 2);
        press(&mut state, "g");
        assert_eq!(state.selected_row, 0);
        press(&mut state, "b");
        let ticket = state.order_ticket.as_ref().unwrap();
        assert_eq!(ticket.side, stockwise_types::Side::Buy);
        assert!(ticket.symbol.contains("AAA.NS"));
    }
}
