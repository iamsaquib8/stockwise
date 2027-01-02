//! Zero-friction `ratatui` live trading desk and terminal utilities for StockWise.

pub mod app;
mod feeds;
mod fit;
mod marks;
pub mod runner;
mod search;
mod status;
pub mod totals;
pub mod ui;
pub mod watchlists;

pub use app::{DeskCommand, DeskState, DeskTab, OrderTicket, SortOrder, WatchGroupState, WatchRow};
pub use marks::ChartTrade;
pub use runner::{handle_submit_order, run_desk};
pub use search::SearchLine;
pub use totals::{FxRates, Total, Totals};
pub use ui::draw;
pub use watchlists::{WatchlistAction, WatchlistMode, WatchlistPrompt, WatchlistSource};

use anyhow::{Context, Result, bail};

/// Crate identifier used during workspace initialization checks.
pub const CRATE_NAME: &str = env!("CARGO_PKG_NAME");

/// Parse `COLSxROWS`, e.g. `120x40`, enforcing bounds `20..=500` by `5..=200`.
pub fn parse_size(s: &str) -> Result<(u16, u16)> {
    let (w, h) = s
        .split_once(['x', 'X'])
        .context("Size must look like 100x30")?;
    let w: u16 = w.trim().parse().context("Bad column count")?;
    let h: u16 = h.trim().parse().context("Bad row count")?;
    if !(20..=500).contains(&w) || !(5..=200).contains(&h) {
        bail!("Size must be between 20x5 and 500x200");
    }
    Ok((w, h))
}

/// Draw one frame into memory and return it as text, for tests and screenshots.
#[must_use]
pub fn render_text(state: &DeskState, width: u16, height: u16) -> String {
    let Ok(mut terminal) =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height));
    let Ok(_) = terminal.draw(|frame| draw(frame, state));
    let buffer = terminal.backend().buffer();
    let cells = buffer.content().chunks(usize::from(width.max(1)));
    cells
        .map(|row| row.iter().map(|c| c.symbol()).collect::<String>() + "\n")
        .collect()
}

/// Restores the terminal state when dropped (normal exit, error return, or early `?`).
pub struct RestoreGuard;

impl Drop for RestoreGuard {
    fn drop(&mut self) {
        ratatui::restore();
        stockwise_bus::notice::hold_warnings(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use rust_decimal_macros::dec;
    use stockwise_types::{
        Bar, BookLevel, Currency, Fill, InstrumentId, Money, OrderBookL2, Position, Price, Qty,
        SessionState, Side, Tick,
    };

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn sample_state() -> DeskState {
        let btc: InstrumentId = "BINANCE:BTCUSDT".parse().unwrap();
        let eth: InstrumentId = "BINANCE:ETHUSDT".parse().unwrap();
        let aapl: InstrumentId = "YAHOO:AAPL".parse().unwrap();

        let mut btc_row = WatchRow::new(btc.clone());
        btc_row.last = Some(Price::try_new(dec!(65000.00)).unwrap());
        btc_row.bid = Some(Price::try_new(dec!(64999.50)).unwrap());
        btc_row.ask = Some(Price::try_new(dec!(65000.50)).unwrap());
        btc_row.prev_close = Some(Price::try_new(dec!(62500.00)).unwrap());
        btc_row.qty = dec!(0.5);
        btc_row.avg_cost = Some(Price::try_new(dec!(60000.00)).unwrap());
        btc_row.recompute_metrics();

        let mut eth_row = WatchRow::new(eth.clone());
        eth_row.last = Some(Price::try_new(dec!(3200.00)).unwrap());
        eth_row.bid = Some(Price::try_new(dec!(3199.00)).unwrap());
        eth_row.ask = Some(Price::try_new(dec!(3201.00)).unwrap());
        eth_row.prev_close = Some(Price::try_new(dec!(3300.00)).unwrap());
        eth_row.qty = dec!(-2);
        eth_row.avg_cost = Some(Price::try_new(dec!(3400.00)).unwrap());
        eth_row.recompute_metrics();

        let mut aapl_row = WatchRow::new(aapl.clone());
        aapl_row.last = Some(Price::try_new(dec!(195.25)).unwrap());
        aapl_row.prev_close = Some(Price::try_new(dec!(192.00)).unwrap());
        aapl_row.recompute_metrics();

        let bars: Vec<Bar> = (0..30)
            .map(|i| {
                let base = dec!(60000) + rust_decimal::Decimal::from(i * 150);
                let delta = if i % 3 == 0 { dec!(-120) } else { dec!(180) };
                let open = base;
                let close = base + delta;
                let high = open.max(close) + dec!(100);
                let low = open.min(close) - dec!(90);
                Bar {
                    instrument: btc.clone(),
                    open_ts_ns: i64::from(i) * 86_400_000_000_000,
                    close_ts_ns: (i64::from(i) + 1) * 86_400_000_000_000,
                    open: Price::try_new(open).unwrap(),
                    high: Price::try_new(high).unwrap(),
                    low: Price::try_new(low).unwrap(),
                    close: Price::try_new(close).unwrap(),
                    volume: dec!(1000) + rust_decimal::Decimal::from(i * 40),
                }
            })
            .collect();

        let book = OrderBookL2 {
            instrument: btc.clone(),
            ts_ns: 1_700_000_000_000_000_000,
            bids: vec![
                BookLevel {
                    price: Price::try_new(dec!(64999.50)).unwrap(),
                    qty: Qty::new(dec!(1.5)),
                },
                BookLevel {
                    price: Price::try_new(dec!(64998.00)).unwrap(),
                    qty: Qty::new(dec!(3.25)),
                },
            ],
            asks: vec![
                BookLevel {
                    price: Price::try_new(dec!(65000.50)).unwrap(),
                    qty: Qty::new(dec!(2.0)),
                },
                BookLevel {
                    price: Price::try_new(dec!(65002.00)).unwrap(),
                    qty: Qty::new(dec!(4.5)),
                },
            ],
        };

        let mut pos_long = Position::new(btc.clone(), Currency::USDT, dec!(1));
        let fill_btc = Fill {
            client_order_id: "c1".into(),
            venue_order_id: "paper-1".into(),
            instrument: btc.clone(),
            side: Side::Buy,
            fill_price: Price::try_new(dec!(60000.00)).unwrap(),
            fill_qty: Qty::new(dec!(0.5)),
            fee: Money::new(dec!(0.00), Currency::USDT),
            ts_ns: 1_700_000_000_000_000_000,
        };
        pos_long.apply_fill(&fill_btc).unwrap();

        let mut pos_short = Position::new(eth.clone(), Currency::USDT, dec!(1));
        let fill_eth = Fill {
            client_order_id: "c2".into(),
            venue_order_id: "paper-2".into(),
            instrument: eth.clone(),
            side: Side::Sell,
            fill_price: Price::try_new(dec!(3400.00)).unwrap(),
            fill_qty: Qty::new(dec!(2)),
            fee: Money::new(dec!(0.00), Currency::USDT),
            ts_ns: 1_700_000_010_000_000_000,
        };
        pos_short.apply_fill(&fill_eth).unwrap();

        DeskState {
            groups: vec![
                WatchGroupState {
                    name: "Crypto".into(),
                    symbols: vec![btc.clone(), eth.clone()],
                    rows: vec![btc_row, eth_row],
                },
                WatchGroupState {
                    name: "US Equities".into(),
                    symbols: vec![aapl],
                    rows: vec![aapl_row],
                },
            ],
            status_line: "Ready".into(),
            last_updated: Some("12:00:00Z".into()),
            bars,
            book: Some(book),
            paper_cash: vec![Money::new(dec!(100000.00), Currency::USDT)],
            paper_positions: vec![pos_long, pos_short],
            recent_fills: vec![fill_eth, fill_btc],
            ..DeskState::new(Vec::new(), Currency::USDT, 5_000)
        }
    }

    #[test]
    fn tui_links_core() {
        assert_eq!(CRATE_NAME, "stockwise-tui");
        assert_eq!(stockwise_types::CRATE_NAME, "stockwise-types");
        assert_eq!(stockwise_bus::CRATE_NAME, "stockwise-bus");
        assert_eq!(stockwise_vault::CRATE_NAME, "stockwise-vault");
        assert_eq!(stockwise_venues::CRATE_NAME, "stockwise-venues");
        assert_eq!(stockwise_engine::CRATE_NAME, "stockwise-engine");
    }

    #[test]
    fn parse_size_validates_format_and_bounds() {
        assert_eq!(parse_size("120x40").unwrap(), (120, 40));
        assert_eq!(parse_size(" 100 X 30 ").unwrap(), (100, 30));
        assert_eq!(parse_size("20x5").unwrap(), (20, 5));
        assert_eq!(parse_size("500x200").unwrap(), (500, 200));

        assert!(parse_size("19x40").is_err());
        assert!(parse_size("501x40").is_err());
        assert!(parse_size("120x4").is_err());
        assert!(parse_size("120x201").is_err());
        assert!(parse_size("120").is_err());
        assert!(parse_size("axb").is_err());
    }

    #[test]
    fn render_all_tabs_modal_and_kill_switch_at_120x40_and_80x24() {
        for (w, h) in [(120_u16, 40_u16), (80_u16, 24_u16)] {
            let mut state = sample_state();

            for tab in DeskTab::ALL {
                state.set_tab(tab);
                let rendered = render_text(&state, w, h);
                assert!(rendered.contains("StockWise"));
                assert!(rendered.contains("PAPER"));
                match tab {
                    DeskTab::Watchlist => {
                        assert!(rendered.contains("BTCUSDT"));
                        assert!(rendered.contains("ETHUSDT"));
                    }
                    DeskTab::Chart => {
                        assert!(rendered.contains("SMA(20)"));
                        assert!(rendered.contains("EMA(9)"));
                        assert!(rendered.contains("RSI(14)"));
                    }
                    DeskTab::OrderBook => {
                        assert!(rendered.contains("BIDS"));
                        assert!(rendered.contains("ASKS"));
                    }
                    DeskTab::Execution => {
                        assert!(rendered.contains("Paper Cash"));
                        assert!(rendered.contains("RiskGate"));
                    }
                    DeskTab::Queue => {
                        assert!(rendered.contains("Approval Queue"));
                    }
                }
            }

            // Order ticket modal overlay
            state.set_tab(DeskTab::Watchlist);
            state.open_order_ticket();
            let modal_text = render_text(&state, w, h);
            assert!(modal_text.contains("PAPER ORDER TICKET"));
            state.close_order_ticket();

            // Kill-switch HALTED banner
            state.toggle_kill_switch();
            let halted_text = render_text(&state, w, h);
            assert!(halted_text.contains("HALTED"));
        }
    }

    #[test]
    fn render_empty_desk_state_without_panic() {
        let empty = DeskState::new(Vec::new(), Currency::USD, 5_000);
        for tab in DeskTab::ALL {
            let mut s = empty.clone();
            s.set_tab(tab);
            assert!(!render_text(&s, 80, 24).is_empty());
        }
    }

    #[test]
    fn nothing_a_new_user_needs_is_cut_off_at_80_columns() {
        let ids = ["RELIANCE.NS", "AAPL"].map(|s| s.parse().unwrap()).to_vec();
        let group = WatchGroupState::new("watch", ids);
        let mut state = DeskState::new(vec![group], Currency::USD, 1_000);
        state.last_updated = Some("12:00:00Z".into());
        let screen = render_text(&state, 80, 24);
        for text in [
            "12:00:00Z",
            "RELIANCE.NS",
            "loading",
            "q Quit",
            "waiting for the first",
        ] {
            assert!(screen.contains(text), "{text} is missing:\n{screen}");
        }
        state.set_tab(DeskTab::Execution);
        let screen = render_text(&state, 80, 24);
        assert!(
            screen.contains("Press o to place a paper order."),
            "{screen}"
        );
        assert!(screen.contains("No paper fills yet."), "{screen}");
    }

    #[test]
    fn keybindings_drive_tabs_groups_selection_sort_ticket_kill_switch_and_quit() {
        let mut state = sample_state();

        // Tab switching 1-4
        state.handle_key(key(KeyCode::Char('2')));
        assert_eq!(state.tab, DeskTab::Chart);
        state.handle_key(key(KeyCode::Char('3')));
        assert_eq!(state.tab, DeskTab::OrderBook);
        state.handle_key(key(KeyCode::Char('4')));
        assert_eq!(state.tab, DeskTab::Execution);
        state.handle_key(key(KeyCode::Char('1')));
        assert_eq!(state.tab, DeskTab::Watchlist);

        // Selection movement j/k clamped cleanly
        assert_eq!(state.selected_row, 0);
        let cmd = state.handle_key(key(KeyCode::Char('j')));
        assert!(matches!(cmd, Some(DeskCommand::SelectInstrument(_))));
        assert_eq!(state.selected_row, 1);
        state.handle_key(key(KeyCode::Char('j')));
        assert_eq!(state.selected_row, 1);
        state.handle_key(key(KeyCode::Char('k')));
        assert_eq!(state.selected_row, 0);

        // Group cycling Tab / BackTab
        let _ = state.handle_key(key(KeyCode::Tab));
        assert_eq!(state.active_group, 1);
        assert_eq!(state.selected_row, 0);
        let _ = state.handle_key(key(KeyCode::BackTab));
        assert_eq!(state.active_group, 0);

        // Sort cycling
        assert_eq!(state.sort, SortOrder::ChangePct);
        state.handle_key(key(KeyCode::Char('s')));
        assert_eq!(state.sort, SortOrder::Value);
        state.handle_key(key(KeyCode::Char('s')));
        assert_eq!(state.sort, SortOrder::Alpha);
        state.handle_key(key(KeyCode::Char('s')));
        assert_eq!(state.sort, SortOrder::Custom);
        state.handle_key(key(KeyCode::Char('s')));
        assert_eq!(state.sort, SortOrder::ChangePct);

        // Order ticket open, type qty, toggle sell, submit
        state.handle_key(key(KeyCode::Char('o')));
        assert!(state.order_ticket.is_some());
        state.handle_key(key(KeyCode::Char('s')));
        state.handle_key(key(KeyCode::Char('1')));
        state.handle_key(key(KeyCode::Char('.')));
        state.handle_key(key(KeyCode::Char('5')));
        let submit = state.handle_key(key(KeyCode::Enter));
        assert_eq!(
            submit,
            Some(DeskCommand::SubmitOrder {
                symbol: "BINANCE:BTCUSDT".into(),
                side: Side::Sell,
                qty: dec!(1.5),
                limit: Some(dec!(65000)),
                stop: None,
                note: None,
            })
        );
        state.handle_key(key(KeyCode::Esc));
        assert!(state.order_ticket.is_none());

        // Kill switch toggle
        let ks = state.handle_key(key(KeyCode::Char('!')));
        assert_eq!(ks, Some(DeskCommand::KillSwitchToggled(true)));
        assert!(state.kill_switch_armed);

        // Quit
        assert!(!state.should_quit);
        state.handle_key(key(KeyCode::Char('q')));
        assert!(state.should_quit);
    }

    #[test]
    fn exact_decimal_unrealized_pnl_for_long_and_short_lots() {
        let btc: InstrumentId = "BINANCE:BTCUSDT".parse().unwrap();
        let eth: InstrumentId = "BINANCE:ETHUSDT".parse().unwrap();

        // Long: +0.5 BTC bought @ 60,000.00, mark moves to 65,123.45 -> +2,561.725
        let mut long_row = WatchRow::new(btc.clone());
        long_row.qty = dec!(0.5);
        long_row.avg_cost = Some(Price::try_new(dec!(60000)).unwrap());
        long_row.apply_tick(&Tick {
            instrument: btc,
            ts_ns: 1,
            last: Price::try_new(dec!(65123.45)).unwrap(),
            size: Qty::ZERO,
            bid: Some(Price::try_new(dec!(65123.40)).unwrap()),
            ask: Some(Price::try_new(dec!(65123.50)).unwrap()),
            session: SessionState::Regular,
        });
        assert_eq!(long_row.spread, Some(dec!(0.10)));
        assert_eq!(long_row.market_value, Some(dec!(32561.725)));
        assert_eq!(long_row.unrealized_pnl, Some(dec!(2561.725)));

        // Short profitable: -2 ETH sold @ 3,400.00, mark drops to 3,200.00 -> +400.00
        let mut short_row = WatchRow::new(eth.clone());
        short_row.qty = dec!(-2);
        short_row.avg_cost = Some(Price::try_new(dec!(3400)).unwrap());
        short_row.apply_tick(&Tick {
            instrument: eth.clone(),
            ts_ns: 2,
            last: Price::try_new(dec!(3200.00)).unwrap(),
            size: Qty::ZERO,
            bid: Some(Price::try_new(dec!(3199.50)).unwrap()),
            ask: Some(Price::try_new(dec!(3200.50)).unwrap()),
            session: SessionState::Regular,
        });
        assert_eq!(short_row.market_value, Some(dec!(-6400.00)));
        assert_eq!(short_row.unrealized_pnl, Some(dec!(400.00)));

        // Short losing: mark rallies to 3,550.25 -> -300.50
        short_row.apply_tick(&Tick {
            instrument: eth,
            ts_ns: 3,
            last: Price::try_new(dec!(3550.25)).unwrap(),
            size: Qty::ZERO,
            bid: None,
            ask: None,
            session: SessionState::Regular,
        });
        assert_eq!(short_row.market_value, Some(dec!(-7100.50)));
        assert_eq!(short_row.unrealized_pnl, Some(dec!(-300.50)));
    }

    #[test]
    fn the_badge_says_that_orders_are_paper_at_every_usual_width() {
        let mut state = DeskState::new(Vec::new(), Currency::INR, 1_000);
        state.last_updated = Some("14:23:05Z".into());
        for width in [80, 100, 160] {
            let screen = render_text(&state, width, 24);
            let header = screen.lines().next().unwrap();
            for part in ["StockWise", "[4] Exec", "PAPER ORDERS", "14:23:05Z"] {
                assert!(
                    header.contains(part),
                    "{width}: {part} missing in {header:?}"
                );
            }
        }
    }

    /// With several paper accounts, every tab says where an order goes.
    #[test]
    fn the_header_names_the_paper_account() {
        let mut state = DeskState::new(Vec::new(), Currency::USD, 1_000);
        state.account = Some("trend-following".into());
        for tab in DeskTab::ALL {
            state.tab = tab;
            for width in [80, 160] {
                let screen = render_text(&state, width, 24);
                let header = screen.lines().next().unwrap();
                assert!(header.contains("PAPER: trend"), "{width}: {header:?}");
            }
        }
        state.tab = DeskTab::Execution;
        let screen = render_text(&state, 120, 30);
        assert!(
            screen.contains("Paper Cash, account trend-following"),
            "{screen}"
        );
        state.kill_switch_armed = true;
        assert!(render_text(&state, 80, 24).contains("HALTED"));
    }

    #[test]
    fn the_chart_names_the_days_that_were_left_out() {
        let mut state = DeskState::new(Vec::new(), Currency::USD, 1_000);
        state.tab = DeskTab::Chart;
        let px = Price::try_new(dec!(100)).unwrap();
        state.bars = vec![Bar {
            instrument: "AAPL".parse().unwrap(),
            open_ts_ns: 0,
            close_ts_ns: 1,
            open: px,
            high: px,
            low: px,
            close: px,
            volume: dec!(1),
        }];
        assert!(!render_text(&state, 80, 40).contains("left out"));
        state.bars_odd = " left out: 2024-05-01 ".into();
        assert!(render_text(&state, 80, 40).contains("left out: 2024-05-01"));
    }

    #[test]
    fn each_volume_bar_stands_under_its_candle() {
        let mut state = DeskState::new(Vec::new(), Currency::USD, 1_000);
        state.tab = DeskTab::Chart;
        for days in [3_usize, 60, 250] {
            for day in [0, days / 3, days - 1] {
                // Only this day reaches the top of the chart, and only this day has volume.
                state.bars = (0..days)
                    .map(|i| Bar {
                        instrument: "AAPL".parse().unwrap(),
                        open_ts_ns: i as i64,
                        close_ts_ns: i as i64 + 1,
                        open: Price::try_new(dec!(100)).unwrap(),
                        high: Price::try_new(if i == day { dec!(200) } else { dec!(101) }).unwrap(),
                        low: Price::try_new(dec!(99)).unwrap(),
                        close: Price::try_new(dec!(100)).unwrap(),
                        volume: if i == day { dec!(1000) } else { dec!(0) },
                    })
                    .collect();
                for width in [80, 120, 200] {
                    let screen = render_text(&state, width, 40);
                    let columns = |wanted: fn(char) -> bool| -> Vec<usize> {
                        let line = screen.lines().find(|l| l.contains(wanted)).unwrap();
                        let found = line.chars().enumerate().filter(|(_, c)| wanted(*c));
                        found.map(|(i, _)| i).collect()
                    };
                    let wick = columns(|c| ('\u{2801}'..='\u{28ff}').contains(&c));
                    let volume = columns(|c| ('\u{2581}'..='\u{2588}').contains(&c));
                    assert_eq!(wick, volume, "day {day} of {days} at {width} columns");
                }
            }
        }
    }

    #[cfg(feature = "personal")]
    #[test]
    fn amfi_nav_renders_as_continuous_line_without_volume_sparkline() {
        let id: InstrumentId = "AMFI:120503".parse().unwrap();
        let group = WatchGroupState::new("mf", vec![id.clone()]);
        let mut state = DeskState::new(vec![group], Currency::INR, 1_000);
        state.tab = DeskTab::Chart;
        let navs = [
            dec!(100.1234),
            dec!(102.5000),
            dec!(101.7500),
            dec!(105.4321),
        ];
        state.bars = navs
            .into_iter()
            .enumerate()
            .map(|(i, nav)| {
                let px = Price::try_new(nav).unwrap();
                Bar {
                    instrument: id.clone(),
                    open_ts_ns: i as i64 * 86_400 * 1_000_000_000,
                    close_ts_ns: i as i64 * 86_400 * 1_000_000_000,
                    open: px,
                    high: px,
                    low: px,
                    close: px,
                    volume: rust_decimal::Decimal::ZERO,
                }
            })
            .collect();
        state.bars_odd =
            " source: amfi  last: 2026-12-31  0 missing weekdays (may include holidays) ".into();

        let screen = render_text(&state, 100, 32);
        assert!(screen.contains("Daily NAV Line (source: amfi)"), "{screen}");
        assert!(screen.contains("last: 2026-12-31"), "{screen}");
        assert!(
            screen.contains("missing weekdays (may include holidays)"),
            "{screen}"
        );
        assert!(screen.contains("NAV Series (no volume)"), "{screen}");
        assert!(
            screen.contains("no intraday OHLC or traded volume"),
            "{screen}"
        );
        assert!(!screen.contains("OHLC Candles"), "{screen}");
        assert!(
            !screen
                .chars()
                .any(|c| ('\u{2581}'..='\u{2588}').contains(&c)),
            "must not render a zero-volume sparkline:\n{screen}"
        );
    }
}
