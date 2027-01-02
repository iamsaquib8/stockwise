//! How large the panes are, and how the desk looks when it is opened again.

use crate::app::{DeskState, DeskTab};
use crate::panes::{Arrangement, LOWER, has_room};
use crate::status::Tone;
use std::path::PathBuf;
use stockwise_types::desk_look::{DeskLook, LookError};

/// A list narrower than this has no room for a symbol, its price and its change.
const LEAST_LIST: u16 = 36;
/// The chart alone beside the list, and three panes below it.
const LEAST_BESIDE_ONE: u16 = 36;
const LEAST_BESIDE_THREE: u16 = 66;
const LEAST_LOWER: u16 = 6;
const LEAST_CHART: u16 = 9;
/// The top and the bottom line of the desk.
const BARS: u16 = 2;

/// The name of a pane in the file.
const NAMES: [(DeskTab, &str); 6] = [
    (DeskTab::Watchlist, "list"),
    (DeskTab::Chart, "chart"),
    (DeskTab::Signal, "signal"),
    (DeskTab::OrderBook, "book"),
    (DeskTab::Execution, "paper"),
    (DeskTab::Queue, "queue"),
];

fn name_of(pane: DeskTab) -> Option<String> {
    let found = NAMES.iter().find(|(known, _)| *known == pane);
    found.map(|(_, name)| (*name).to_string())
}

fn pane_of(name: Option<&String>) -> Option<DeskTab> {
    let found = NAMES
        .iter()
        .find(|(_, known)| Some(*known) == name.map(String::as_str));
    found.map(|(pane, _)| *pane)
}

/// `percent` of `all`, rounded down.
fn part(all: u16, percent: u16) -> u16 {
    u16::try_from(u32::from(all) * u32::from(percent) / 100).unwrap_or(u16::MAX)
}

/// The least percentage of `all` that is `cells`.
fn percent(cells: u16, all: u16) -> u16 {
    let percent = (u32::from(cells) * 100).div_ceil(u32::from(all.max(1)));
    u16::try_from(percent).unwrap_or(u16::MAX)
}

impl DeskState {
    /// The columns of the list in a window this wide that shows more than one pane.
    pub(crate) fn list_width(&self, width: u16, shape: Arrangement) -> u16 {
        let (usual, beside) = match shape {
            Arrangement::Wide => (part(width, 40).max(50), LEAST_BESIDE_THREE),
            _ => (width / 2, LEAST_BESIDE_ONE),
        };
        let wanted = self.list_percent.map_or(usual, |p| part(width, p));
        wanted.min(width.saturating_sub(beside)).max(LEAST_LIST)
    }

    /// The rows of the panes below the chart in a window this high.
    pub(crate) fn lower_height(&self, height: u16) -> u16 {
        let body = height.saturating_sub(BARS);
        let usual = part(body, 35).max(9);
        let wanted = self.lower_percent.map_or(usual, |p| part(body, p));
        // One row less than there is: a message takes it.
        let most = body.saturating_sub(LEAST_CHART + 1);
        wanted.min(most).max(LEAST_LOWER)
    }

    /// Move the edge beside the list (`<`, `>`) or the one below the chart (`-`, `+`) a little.
    pub(crate) fn resize(&mut self, key: char) {
        let (width, height) = self.size;
        let shape = self.arrangement(self.size);
        if shape == Arrangement::Single {
            self.status_line = if has_room(self.size) {
                "Sizes are for panes beside each other. Press z to show them".into()
            } else {
                "This window shows one pane at a time, so there are no sizes to change".into()
            };
            return;
        }
        let list = matches!(key, '<' | '>');
        let more = matches!(key, '>' | '+');
        let (now, step) = if list {
            (self.list_width(width, shape), (width / 40).max(1))
        } else {
            (self.lower_height(height), (height / 20).max(1))
        };
        let wanted = if more {
            now + step
        } else {
            now.saturating_sub(step)
        };
        let before = (self.list_percent, self.lower_percent);
        let new = if list {
            self.list_percent = Some(percent(wanted, width));
            self.list_width(width, shape)
        } else {
            self.lower_percent = Some(percent(wanted, height.saturating_sub(BARS)));
            self.lower_height(height)
        };
        if new == now {
            (self.list_percent, self.lower_percent) = before;
            let what = match key {
                '<' => "The list does not get narrower",
                '>' => "The list does not get wider in this window",
                '-' => "The panes below the chart do not get lower",
                _ => "The panes below the chart do not get higher in this window",
            };
            self.status_line = what.into();
        }
    }

    /// All panes in their usual sizes.
    pub(crate) fn reset_sizes(&mut self) {
        (self.list_percent, self.lower_percent) = (None, None);
        if self.tab != DeskTab::Queue {
            self.zoomed = false;
        }
        self.say(Tone::Plain, "All panes have their usual sizes".into());
    }

    /// What is saved of the desk as it is, with what `before` has that this version does not know.
    fn look(&self, before: &DeskLook) -> DeskLook {
        DeskLook {
            list_percent: self.list_percent,
            lower_percent: self.lower_percent,
            pane: name_of(self.tab),
            lower_pane: name_of(self.lower()),
            zoomed: self.zoomed,
            other: before.other.clone(),
            ..DeskLook::default()
        }
    }

    fn set_look(&mut self, look: &DeskLook) {
        self.list_percent = look.list_percent;
        self.lower_percent = look.lower_percent;
        if let Some(lower) = pane_of(look.lower_pane.as_ref()).filter(|p| LOWER.contains(p)) {
            self.last_lower = lower;
        }
        if let Some(pane) = pane_of(look.pane.as_ref()) {
            self.focus(pane);
            self.zoomed = look.zoomed && pane != DeskTab::Queue;
        }
    }
}

/// The file with the look, and what is in it.
pub(crate) struct SavedLook {
    path: PathBuf,
    last: DeskLook,
    /// A file of a newer version stays as it is.
    newer: bool,
}

impl SavedLook {
    /// Give `state` the look it was closed with. A file that cannot be used is told, and the desk has its usual look.
    pub(crate) fn open(path: PathBuf, state: &mut DeskState) -> Self {
        let (last, newer) = match DeskLook::load(&path) {
            Ok(look) => {
                state.set_look(&look);
                (look, false)
            }
            Err(why) => {
                state.status_line = format!("The desk has its usual look: {why}");
                let newer = matches!(why, LookError::Newer { .. });
                // As it is now, so that the file is replaced by the first change and not before.
                (state.look(&DeskLook::default()), newer)
            }
        };
        Self { path, last, newer }
    }

    /// Save the look if it is another one. Returns why it could not be saved, once for each look.
    pub(crate) fn save(&mut self, state: &DeskState) -> Option<String> {
        let look = state.look(&self.last);
        if self.newer || look == self.last {
            return None;
        }
        let saved = look.save(&self.path);
        self.last = look;
        let why = saved.err()?;
        Some(format!("The look of the desk is not saved: {why}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::WatchGroupState;
    use crate::render_text;
    use ratatui::crossterm::event::{KeyCode, KeyEvent};
    use stockwise_types::Currency;

    const SIZES: [(u16, u16); 6] = [
        (100, 24),
        (119, 30),
        (120, 24),
        (137, 41),
        (160, 45),
        (400, 150),
    ];

    fn desk(size: (u16, u16)) -> DeskState {
        let symbols = ["AAA.NS", "BBB.NS"].map(|s| s.parse().unwrap());
        let groups = vec![WatchGroupState::new("India", symbols.to_vec())];
        let mut state = DeskState::new(groups, Currency::INR, 1_000);
        state.size = size;
        state
    }

    fn press(state: &mut DeskState, key: char) {
        state.handle_key(KeyEvent::from(KeyCode::Char(key)));
    }

    /// The columns of the list and the rows of the panes below the chart.
    fn sizes(state: &DeskState) -> (u16, u16) {
        let (width, height) = state.size;
        let shape = state.arrangement(state.size);
        (state.list_width(width, shape), state.lower_height(height))
    }

    fn drawn(state: &DeskState) -> String {
        render_text(state, state.size.0, state.size.1)
    }

    struct Folder(PathBuf);

    impl Folder {
        fn new(tag: &str) -> Self {
            let name = format!("stockwise-desk-look-{tag}-{}", std::process::id());
            let folder = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&folder);
            std::fs::create_dir_all(&folder).unwrap();
            Self(folder)
        }

        fn file(&self) -> PathBuf {
            self.0.join("desk.json")
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn four_keys_move_two_edges_and_equals_puts_them_back() {
        for size in SIZES {
            let mut state = desk(size);
            let usual = sizes(&state);
            press(&mut state, '>');
            let wider = sizes(&state);
            assert!(wider.0 > usual.0 && wider.1 == usual.1, "{size:?}");
            press(&mut state, '<');
            press(&mut state, '<');
            assert!(sizes(&state).0 < usual.0, "{size:?}");
            press(&mut state, '+');
            let higher = sizes(&state);
            assert!(higher.1 > usual.1, "{size:?}");
            press(&mut state, '-');
            press(&mut state, '-');
            assert!(sizes(&state).1 < usual.1, "{size:?}");
            assert!(state.status_line.is_empty(), "{}", state.status_line);
            press(&mut state, '=');
            assert_eq!(sizes(&state), usual);
            assert!(state.status_line.contains("usual sizes"));
        }
    }

    #[test]
    fn the_edge_on_the_screen_moves() {
        let mut state = desk((160, 45));
        let edge = |state: &DeskState| {
            let screen = drawn(state);
            let line = screen.lines().nth(1).unwrap().to_string();
            line.chars().position(|c| c == '┐').unwrap()
        };
        let before = edge(&state);
        press(&mut state, '>');
        assert_eq!(edge(&state), before + 4);
    }

    #[test]
    fn no_key_makes_a_pane_too_small_to_read() {
        for size in SIZES {
            for key in ['<', '>', '-', '+'] {
                let mut state = desk(size);
                let mut before = None;
                while before != Some(sizes(&state)) {
                    before = Some(sizes(&state));
                    press(&mut state, key);
                }
                assert!(state.status_line.contains("not get"), "{key} {size:?}");
                let screen = drawn(&state);
                for text in ["PAPER ORDERS", "AAA.NS", "Signal", "No daily bars"] {
                    state.bars_note = "No daily bars".into();
                    let screen = drawn(&state);
                    assert!(screen.contains(text), "{text} {key} {size:?}:\n{screen}");
                }
                assert!(screen.contains("q Quit"), "{screen}");
                // One press the other way is enough to go back from there.
                let back = match key {
                    '<' => '>',
                    '>' => '<',
                    '-' => '+',
                    _ => '-',
                };
                press(&mut state, back);
                assert_ne!(Some(sizes(&state)), before, "{key} {size:?}");
            }
        }
    }

    #[test]
    fn sizes_need_panes_beside_each_other() {
        for (size, zoom, text) in [((80, 24), false, "one pane"), ((160, 40), true, "Press z")] {
            let mut state = desk(size);
            state.zoomed = zoom;
            for key in ['<', '>', '-', '+'] {
                press(&mut state, key);
                assert!(state.status_line.contains(text), "{}", state.status_line);
                assert_eq!((state.list_percent, state.lower_percent), (None, None));
            }
            press(&mut state, '=');
            assert!(!state.zoomed);
        }
    }

    #[test]
    fn the_desk_opens_as_it_was_closed() {
        let folder = Folder::new("again");
        let mut state = desk((160, 45));
        let mut saved = SavedLook::open(folder.file(), &mut state);
        assert_eq!(saved.save(&state), None);
        for key in ">>+L".chars() {
            press(&mut state, key);
        }
        state.focus(DeskTab::OrderBook);
        state.focus(DeskTab::Chart);
        press(&mut state, 'z');
        assert_eq!(saved.save(&state), None);

        let mut again = desk((160, 45));
        let mut saved = SavedLook::open(folder.file(), &mut again);
        assert!(again.status_line.is_empty(), "{}", again.status_line);
        assert_eq!((again.tab, again.zoomed), (DeskTab::Chart, true));
        assert_eq!(again.lower(), DeskTab::OrderBook);
        press(&mut again, 'z');
        press(&mut state, 'z');
        assert_eq!(sizes(&again), sizes(&state));

        // Usual sizes are remembered too.
        press(&mut again, '=');
        assert_eq!(saved.save(&again), None);
        let mut third = desk((160, 45));
        SavedLook::open(folder.file(), &mut third);
        assert_eq!(sizes(&third), sizes(&desk((160, 45))));
    }

    #[test]
    fn a_look_from_a_large_window_fits_a_smaller_one() {
        let folder = Folder::new("fits");
        for (list, lower) in [(0, 0), (1, 99), (99, 1), (65_535, 65_535)] {
            let text = format!(r#"{{"list_percent": {list}, "lower_percent": {lower}}}"#);
            std::fs::write(folder.file(), text).unwrap();
            for size in SIZES {
                let mut state = desk(size);
                SavedLook::open(folder.file(), &mut state);
                let (width, height) = sizes(&state);
                assert!(width >= LEAST_LIST && width <= size.0 - LEAST_BESIDE_ONE);
                assert!(height >= LEAST_LOWER && height + LEAST_CHART + BARS < size.1);
                assert!(drawn(&state).contains("AAA.NS"));
            }
        }
    }

    #[test]
    fn a_file_that_cannot_be_used_is_told_and_only_a_damaged_one_is_replaced() {
        let folder = Folder::new("told");
        for (text, replaced) in [("{", true), (r#"{"format_version": 9}"#, false)] {
            std::fs::write(folder.file(), text).unwrap();
            let mut state = desk((160, 45));
            let mut saved = SavedLook::open(folder.file(), &mut state);
            assert!(state.status_line.contains("usual look"));
            assert!(state.status_line.contains("desk.json"));
            assert_eq!(saved.save(&state), None);
            let file = || std::fs::read_to_string(folder.file()).unwrap();
            assert_eq!(file(), text, "nothing was changed yet");
            press(&mut state, '>');
            assert_eq!(saved.save(&state), None);
            assert_eq!(file() != text, replaced);
        }
        // A pane of a later version is no reason to refuse the rest.
        std::fs::write(folder.file(), r#"{"pane": "overview", "list_percent": 50}"#).unwrap();
        let mut state = desk((160, 45));
        SavedLook::open(folder.file(), &mut state);
        assert_eq!((state.tab, sizes(&state).0), (DeskTab::Watchlist, 80));
        assert!(state.status_line.is_empty());
    }

    #[test]
    fn a_look_that_cannot_be_saved_is_told_once() {
        let folder = Folder::new("once");
        // A file where the folder should be.
        std::fs::write(folder.0.join("file"), "").unwrap();
        let path = folder.0.join("file").join("desk.json");
        let mut state = desk((160, 45));
        let mut saved = SavedLook {
            path,
            last: DeskLook::default(),
            newer: false,
        };
        press(&mut state, '>');
        assert!(saved.save(&state).unwrap().contains("not saved"));
        assert_eq!(saved.save(&state), None);
    }
}
