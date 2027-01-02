//! The panes of the desk. [`DeskState::tab`] is the pane with the focus; on a large enough window the others
//! stand beside it, and they all show the symbol under the cursor of the list.

use crate::app::{DeskCommand, DeskState, DeskTab};

/// Smaller windows show one pane at a time.
const LEAST_WIDTH: u16 = 100;
const LEAST_HEIGHT: u16 = 24;
/// From here on the three lower panes have room beside each other.
const WIDE: u16 = 120;

/// The panes below the chart, from left to right.
pub(crate) const LOWER: [DeskTab; 3] = [DeskTab::Signal, DeskTab::OrderBook, DeskTab::Execution];

/// How many panes a window shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Arrangement {
    /// The one with the focus, on the whole screen.
    Single,
    /// The list, the chart and one pane below it.
    Normal,
    /// All of them.
    Wide,
}

/// Whether a window of this size can show several panes.
pub(crate) const fn has_room((width, height): (u16, u16)) -> bool {
    width >= LEAST_WIDTH && height >= LEAST_HEIGHT
}

impl DeskState {
    /// What a window of this size shows.
    pub(crate) fn arrangement(&self, size: (u16, u16)) -> Arrangement {
        let (width, _) = size;
        if !has_room(size) || self.zoomed || self.tab == DeskTab::Queue {
            Arrangement::Single
        } else if width < WIDE {
            Arrangement::Normal
        } else {
            Arrangement::Wide
        }
    }

    /// The pane below the chart where there is room for one: the last of them that had the focus.
    pub(crate) fn lower(&self) -> DeskTab {
        if LOWER.contains(&self.tab) {
            self.tab
        } else {
            self.last_lower
        }
    }

    /// Whether `pane` is on the screen.
    pub(crate) fn shows(&self, pane: DeskTab) -> bool {
        match self.arrangement(self.size) {
            Arrangement::Single => self.tab == pane,
            Arrangement::Normal => {
                matches!(pane, DeskTab::Watchlist | DeskTab::Chart) || self.lower() == pane
            }
            Arrangement::Wide => pane != DeskTab::Queue,
        }
    }

    /// Give `pane` the focus. The zoom stays as it is.
    pub(crate) fn focus(&mut self, pane: DeskTab) {
        self.last_lower = self.lower();
        self.tab = pane;
        self.last_lower = self.lower();
    }

    /// Go on to the next pane, or back. Two lists are two stops.
    pub(crate) fn step_pane(&mut self, back: bool) -> Option<DeskCommand> {
        let lists: &[Option<bool>] = match &self.split {
            Some(_) => &[Some(true), Some(false)],
            None => &[None],
        };
        let mut stops: Vec<(DeskTab, Option<bool>)> = Vec::new();
        stops.extend(lists.iter().map(|left| (DeskTab::Watchlist, *left)));
        stops.push((DeskTab::Chart, None));
        stops.extend(LOWER.map(|pane| (pane, None)));

        // The other list is on the left when the one with the focus is on the right.
        let side = self.split.as_ref().map(|other| !other.on_left);
        let side = side.filter(|_| self.tab == DeskTab::Watchlist);
        let here = stops.iter().position(|stop| *stop == (self.tab, side));
        let count = stops.len();
        let next = match here {
            Some(here) if back => (here + count - 1) % count,
            Some(here) => (here + 1) % count,
            None => 0,
        };
        let (pane, left) = stops[next];
        self.focus(pane);
        left.and_then(|left| self.focus_list(left))
    }

    /// Go to the pane on the left (`H`), below (`J`), above (`K`) or on the right (`L`).
    pub(crate) fn go_to_pane(&mut self, key: char) -> Option<DeskCommand> {
        let shape = self.arrangement(self.size);
        let split = self.split.is_some();
        if shape == Arrangement::Single {
            // Two lists stand side by side there, or the other one is behind this one.
            return match key {
                'H' | 'L' if self.tab == DeskTab::Watchlist => self.focus_list(key == 'H'),
                _ => None,
            };
        }
        let place = LOWER.iter().position(|pane| *pane == self.tab);
        let to = match (self.tab, key) {
            (DeskTab::Watchlist, 'J' | 'K') if split => return self.focus_list(key == 'K'),
            (DeskTab::Watchlist, 'L') => DeskTab::Chart,
            (DeskTab::Chart, 'H') => DeskTab::Watchlist,
            (DeskTab::Chart, 'J') => self.lower(),
            (_, 'K') if place.is_some() => DeskTab::Chart,
            (_, 'H') if shape == Arrangement::Normal || place == Some(0) => DeskTab::Watchlist,
            (_, 'H') => LOWER[place? - 1],
            (_, 'L') if shape == Arrangement::Wide => *LOWER.get(place? + 1)?,
            _ => return None,
        };
        self.focus(to);
        None
    }

    /// Show the pane with the focus on the whole screen, or all panes again.
    pub(crate) fn toggle_zoom(&mut self) {
        if self.tab == DeskTab::Queue {
            return;
        }
        if !self.zoomed && !has_room(self.size) {
            self.status_line = format!(
                "This window shows one pane at a time. Several need {LEAST_WIDTH} columns and {LEAST_HEIGHT} rows"
            );
            return;
        }
        self.zoomed = !self.zoomed;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{SortOrder, WatchGroupState};
    use crate::render_text;
    use ratatui::crossterm::event::{KeyCode, KeyEvent};
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use stockwise_types::{
        Bar, BookLevel, Currency, InstrumentId, Lot, Money, OrderBookL2, Position, Price, Qty,
        RiskLimits,
    };

    fn id(symbol: &str) -> InstrumentId {
        symbol.parse().unwrap()
    }

    fn px(price: Decimal) -> Price {
        Price::try_new(price).unwrap()
    }

    fn desk(size: (u16, u16)) -> DeskState {
        let groups = vec![
            WatchGroupState::new("India", vec![id("AAA.NS"), id("BBB.NS")]),
            WatchGroupState::new("Coins", vec![id("BTC-USD")]),
        ];
        let mut state = DeskState::new(groups, Currency::INR, 1_000);
        state.sort = SortOrder::Custom;
        state.size = size;
        state
    }

    /// With prices, a chart, a book and ten shares on paper.
    fn full(size: (u16, u16)) -> DeskState {
        let mut state = desk(size);
        for row in state.rows_mut() {
            row.last = Some(px(dec!(118.20)));
        }
        state.bars = (0..40)
            .map(|day| {
                let close = dec!(100) + Decimal::from(day % 7);
                Bar {
                    instrument: id("AAA.NS"),
                    open_ts_ns: i64::from(day) * 86_400_000_000_000,
                    close_ts_ns: i64::from(day + 1) * 86_400_000_000_000,
                    open: px(close - dec!(1)),
                    high: px(close + dec!(2)),
                    low: px(close - dec!(2)),
                    close: px(close),
                    volume: dec!(1000),
                }
            })
            .collect();
        let level = |price, qty| BookLevel {
            price: px(price),
            qty: Qty::new(qty),
        };
        state.book = Some(OrderBookL2 {
            instrument: id("AAA.NS"),
            ts_ns: 1,
            bids: vec![level(dec!(118.10), dec!(30)), level(dec!(118.05), dec!(5))],
            asks: vec![level(dec!(118.30), dec!(12)), level(dec!(118.35), dec!(40))],
        });
        let mut held = Position::new(id("AAA.NS"), Currency::INR, Decimal::ONE);
        held.lots.push(Lot {
            qty: Qty::new(dec!(10)),
            unit_cost: px(dec!(101)),
            fee: Decimal::ZERO,
            opened_ts_ns: 0,
        });
        state.paper_positions = vec![held];
        state.paper_cash = vec![Money::new(dec!(98990), Currency::INR)];
        state.risk_limits = Some(RiskLimits {
            max_order_notional: dec!(50000),
            max_position_weight_pct: dec!(25),
            max_daily_loss: dec!(1000),
            kill_switch_armed: false,
        });
        state.sync_positions();
        state
    }

    fn press(state: &mut DeskState, code: KeyCode) -> Option<DeskCommand> {
        state.handle_key(KeyEvent::from(code))
    }

    fn keys(state: &mut DeskState, keys: &str) {
        for key in keys.chars() {
            press(state, KeyCode::Char(key));
        }
    }

    fn drawn(state: &DeskState) -> String {
        render_text(state, state.size.0, state.size.1)
    }

    #[test]
    fn a_wide_window_shows_every_pane_of_the_selected_symbol() {
        for size in [(120, 24), (120, 30), (160, 45), (220, 60)] {
            let state = full(size);
            let screen = drawn(&state);
            for text in [
                "PAPER ORDERS",
                "> India",
                "SMA(20)",
                "Signal",
                "Book",
                "Paper & risk",
                "118.10",
                "118.30",
                "10 held at 101.00",
                "No saved signal",
            ] {
                assert!(screen.contains(text), "{text} {size:?}:\n{screen}");
            }
        }
    }

    #[test]
    fn a_normal_window_shows_the_lower_pane_that_had_the_focus_last() {
        let mut state = full((110, 30));
        let screen = drawn(&state);
        assert!(
            screen.contains("> India") && screen.contains("SMA(20)"),
            "{screen}"
        );
        assert!(
            screen.contains(" Signal ") && !screen.contains("Paper & risk"),
            "{screen}"
        );
        for _ in 0..4 {
            press(&mut state, KeyCode::Tab);
        }
        assert_eq!(state.tab, DeskTab::Execution);
        press(&mut state, KeyCode::Tab);
        assert_eq!(state.tab, DeskTab::Watchlist);
        let screen = drawn(&state);
        assert!(
            screen.contains("Paper & risk") && !screen.contains(" Signal "),
            "{screen}"
        );
        assert!(state.shows(DeskTab::Execution) && !state.shows(DeskTab::OrderBook));
    }

    #[test]
    fn a_small_window_shows_one_pane_as_before() {
        for size in [(80, 24), (99, 40), (160, 23)] {
            let mut state = full(size);
            let screen = drawn(&state);
            assert!(
                screen.contains("AAA.NS") && !screen.contains("SMA(20)"),
                "{screen}"
            );
            press(&mut state, KeyCode::Tab);
            let screen = drawn(&state);
            assert!(
                screen.contains("SMA(20)") && !screen.contains("BBB.NS"),
                "{screen}"
            );
            keys(&mut state, "z");
            assert!(!state.zoomed && state.status_line.contains("100 columns"));
        }
    }

    #[test]
    fn halted_and_paper_are_seen_at_every_size_and_in_every_pane() {
        for width in [40, 60, 80, 100, 110, 120, 200] {
            for halted in [false, true] {
                let mut state = full((width, 30));
                state.kill_switch_armed = halted;
                let word = if halted { "HALTED" } else { "PAPER" };
                for zoom in [false, true] {
                    state.zoomed = zoom;
                    for _ in 0..5 {
                        press(&mut state, KeyCode::Tab);
                        let first = drawn(&state).lines().next().unwrap().to_string();
                        assert!(first.contains(word), "{width} {:?}: {first}", state.tab);
                    }
                }
            }
        }
    }

    #[test]
    fn tab_goes_round_all_panes_and_both_lists() {
        let mut state = desk((160, 40));
        let order = |state: &mut DeskState, code| -> Vec<(DeskTab, String)> {
            let mut seen = Vec::new();
            for _ in 0..6 {
                press(state, code);
                let list = state.active_group_state().unwrap().name.clone();
                seen.push((state.tab, list));
            }
            seen
        };
        keys(&mut state, "W");
        let on = order(&mut state, KeyCode::Tab);
        let coins = || "Coins".to_string();
        assert_eq!(on[0], (DeskTab::Watchlist, coins()));
        assert_eq!(
            on[1],
            (DeskTab::Chart, coins()),
            "the chart follows the list"
        );
        assert_eq!(on[4].0, DeskTab::Execution);
        assert_eq!(on[5], (DeskTab::Watchlist, "India".to_string()));
        let back = order(&mut state, KeyCode::BackTab);
        assert_eq!(back[0].0, DeskTab::Execution);
        assert_eq!(back[4], (DeskTab::Watchlist, coins()));
        assert_eq!(back[5], (DeskTab::Watchlist, "India".to_string()));
    }

    #[test]
    fn capitals_go_to_the_pane_in_that_direction() {
        let mut state = desk((160, 40));
        let mut go = |path: &str, pane: DeskTab| {
            keys(&mut state, path);
            assert_eq!(state.tab, pane, "{path}");
        };
        go("H", DeskTab::Watchlist);
        go("L", DeskTab::Chart);
        go("J", DeskTab::Signal);
        go("L", DeskTab::OrderBook);
        go("L", DeskTab::Execution);
        go("L", DeskTab::Execution);
        go("K", DeskTab::Chart);
        go("J", DeskTab::Execution);
        go("HH", DeskTab::Signal);
        go("H", DeskTab::Watchlist);
        // One above the other, so down and up change the list.
        keys(&mut state, "WJ");
        assert_eq!(state.active_group, 1);
        keys(&mut state, "K");
        assert_eq!((state.active_group, state.tab), (0, DeskTab::Watchlist));
        keys(&mut state, "zL");
        assert_eq!((state.active_group, state.tab), (1, DeskTab::Watchlist));

        let mut state = desk((110, 40));
        keys(&mut state, "LJH");
        assert_eq!(state.tab, DeskTab::Watchlist, "only one is below the chart");
    }

    #[test]
    fn z_zooms_the_pane_and_the_numbers_still_open_one() {
        let mut state = full((160, 40));
        keys(&mut state, "z");
        let screen = drawn(&state);
        assert!(
            screen.contains("AAA.NS") && !screen.contains("SMA(20)"),
            "{screen}"
        );
        keys(&mut state, "z");
        assert!(drawn(&state).contains("SMA(20)"));
        for (key, pane, text) in [
            ('2', DeskTab::Chart, "Volume"),
            ('3', DeskTab::OrderBook, "BIDS"),
            ('4', DeskTab::Execution, "Recent Paper Fills"),
        ] {
            keys(&mut state, &key.to_string());
            let screen = drawn(&state);
            assert_eq!((state.tab, state.zoomed), (pane, true));
            assert!(
                screen.contains(text) && !screen.contains("BBB.NS"),
                "{screen}"
            );
            press(&mut state, KeyCode::Esc);
            assert_eq!((state.tab, state.zoomed), (pane, false));
        }
        keys(&mut state, "21");
        assert_eq!((state.tab, state.zoomed), (DeskTab::Watchlist, false));
        press(&mut state, KeyCode::Enter);
        assert_eq!((state.tab, state.zoomed), (DeskTab::Chart, true));
    }

    #[test]
    fn a_zoomed_pane_names_its_symbol_and_the_way_back() {
        for size in [(100, 24), (160, 40)] {
            let mut state = full(size);
            keys(&mut state, "z");
            for _ in 0..5 {
                let screen = drawn(&state);
                let last = screen.trim_end().lines().last().unwrap();
                assert!(
                    last.contains("z All panes") && last.contains("q Quit"),
                    "{last}"
                );
                // The account is that of all symbols.
                if state.tab != DeskTab::Execution {
                    assert!(screen.contains("AAA.NS"), "{:?}:\n{screen}", state.tab);
                }
                press(&mut state, KeyCode::Tab);
            }
        }
        // A small window has no other panes to go back to.
        let mut state = full((80, 24));
        keys(&mut state, "2");
        assert!(!drawn(&state).contains("All panes"));
    }

    #[test]
    fn brackets_change_the_list_and_arrows_the_tab() {
        let mut state = desk((160, 40));
        keys(&mut state, "L]");
        assert_eq!((state.active_group, state.tab), (1, DeskTab::Chart));
        keys(&mut state, "[");
        assert_eq!(state.active_group, 0);
        let mut seen = Vec::new();
        keys(&mut state, "1");
        for _ in 0..5 {
            press(&mut state, KeyCode::Right);
            seen.push(state.tab.number());
        }
        assert_eq!(seen, [2, 3, 4, 5, 1]);
        press(&mut state, KeyCode::Left);
        assert_eq!(state.tab, DeskTab::Queue);
    }

    #[test]
    fn j_and_k_move_the_list_whatever_pane_has_the_focus() {
        let mut state = desk((160, 40));
        for pane in [DeskTab::Chart, DeskTab::Signal, DeskTab::OrderBook] {
            state.focus(pane);
            let moved = press(&mut state, KeyCode::Char('j'));
            assert_eq!(moved, Some(DeskCommand::SelectInstrument(id("BBB.NS"))));
            keys(&mut state, "k");
        }
        keys(&mut state, "o");
        let ticket = state.order_ticket.as_ref().unwrap();
        assert!(ticket.symbol.contains("AAA.NS"));
    }

    #[test]
    fn two_lists_stand_one_above_the_other_beside_the_chart() {
        let mut state = full((140, 40));
        keys(&mut state, "W");
        let screen = drawn(&state);
        let line = |text: &str| screen.lines().position(|l| l.contains(text));
        assert!(
            line("> India").unwrap() < line("· BTC-USD").unwrap(),
            "{screen}"
        );
        assert!(screen.contains("SMA(20)"), "{screen}");
        assert_eq!(screen.matches('▸').count(), 1, "{screen}");
    }

    #[test]
    fn an_order_that_waits_shows_every_price_it_has() {
        use stockwise_engine::OpenOrder;
        use stockwise_types::{OrderType, Side, TimeInForce};
        let [stop, limit] = [dec!(112.50), dec!(111.75)].map(px);
        for (order_type, texts) in [
            (OrderType::Market, &["waits: BUY 2"][..]),
            (OrderType::Limit { price: limit }, &["111.75"]),
            (OrderType::Stop { trigger: stop }, &["stop 112.50"]),
            (
                OrderType::StopLimit {
                    trigger: stop,
                    limit,
                },
                &["stop 112.50", "limit 111.75"],
            ),
        ] {
            for size in [(120, 30), (160, 40), (110, 30)] {
                let mut state = full(size);
                state.focus(DeskTab::Execution);
                state.waiting_orders = vec![OpenOrder {
                    client_order_id: "one".into(),
                    instrument: id("AAA.NS"),
                    side: Side::Buy,
                    qty: Qty::new(dec!(2)),
                    order_type,
                    tif: TimeInForce::Gtc,
                    placed_ns: 1,
                    by_volume: None,
                }];
                let screen = drawn(&state).to_uppercase();
                for text in texts {
                    assert!(
                        screen.contains(&text.to_uppercase()),
                        "{text} {size:?}:\n{screen}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_small_book_shows_whole_quantities_where_there_is_room() {
        let mut state = full((160, 40));
        let book = state.book.as_mut().unwrap();
        book.bids[0].qty = Qty::new(dec!(0.00021344));
        let screen = drawn(&state);
        assert!(screen.contains("118.10 0.00021344"), "{screen}");
        state.size = (120, 30);
        let screen = drawn(&state);
        assert!(
            screen.contains("118.10") && !screen.contains("0.00021 "),
            "{screen}"
        );
    }

    #[test]
    fn a_pane_without_data_says_why() {
        let mut state = desk((160, 40));
        state.book_note = "No order book for AAA.NS: free share feeds have no depth".into();
        state.bars_note = "Loading daily bars for AAA.NS...".into();
        let screen = drawn(&state);
        for text in [
            "No order book for",
            "Loading daily bars",
            "Nothing held",
            "No saved signal",
        ] {
            assert!(screen.contains(text), "{text}:\n{screen}");
        }
        state.groups.clear();
        assert!(!drawn(&state).is_empty());
    }
}
