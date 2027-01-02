//! Buys and sells on the chart. It only reads: the paper account, or the trades that the user imported.

use crate::app::DeskState;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use stockwise_bus::hours::{session_date, session_day};
use stockwise_types::{Bar, InstrumentId, Side, Split};

/// One buy or sale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChartTrade {
    pub instrument: InstrumentId,
    /// The day of its session, counted from 1970-01-01, as [`session_day`] gives it.
    pub day: i64,
    /// Later trades of a day have a larger one.
    pub at_ns: i64,
    pub side: Side,
    pub qty: Decimal,
    pub price: Decimal,
    /// The strategy, or `you`.
    pub who: String,
}

impl ChartTrade {
    /// The trade in the shares that trade after `splits`, as the prices on a chart are.
    #[must_use]
    pub fn in_new_shares(mut self, splits: &[Split]) -> Self {
        for split in splits {
            // A listed ratio that is no split leaves the number of shares alone.
            let Some(ratio) = split.ratio else { continue };
            if self.day < session_day(&self.instrument, split.ex_ns)
                && let (Some(qty), Some(price)) = (ratio.qty(self.qty), ratio.price(self.price))
            {
                (self.qty, self.price) = (qty, price);
            }
        }
        self
    }
}

/// The trades of one candle.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Mark {
    pub buys: usize,
    pub sells: usize,
    qty: Decimal,
    value: Decimal,
}

impl Mark {
    fn add(&mut self, trade: &ChartTrade) {
        match trade.side {
            Side::Buy => self.buys += 1,
            Side::Sell => self.sells += 1,
        }
        if let Some(value) = trade.qty.checked_mul(trade.price) {
            self.count(trade.qty, value);
        }
    }

    /// A sum too large to hold leaves the average as it is.
    fn count(&mut self, qty: Decimal, value: Decimal) {
        let sums = self.qty.checked_add(qty).zip(self.value.checked_add(value));
        if let Some(sums) = sums {
            (self.qty, self.value) = sums;
        }
    }

    pub(crate) fn join(&mut self, other: &Self) {
        self.buys += other.buys;
        self.sells += other.sells;
        self.count(other.qty, other.value);
    }

    /// The average price.
    pub(crate) fn price(&self) -> Option<Decimal> {
        self.value.checked_div(self.qty)
    }

    /// Different shapes, so that nobody needs the colours.
    pub(crate) const fn symbol(&self) -> char {
        match (self.buys, self.sells) {
            (_, 0) => '▲',
            (0, _) => '▼',
            _ => '◆',
        }
    }

    /// How many trades it stands for, when it is more than one.
    pub(crate) fn number(&self) -> Option<char> {
        match self.buys + self.sells {
            0 | 1 => None,
            n => Some(
                u32::try_from(n)
                    .ok()
                    .and_then(|n| char::from_digit(n, 10))
                    .unwrap_or('+'),
            ),
        }
    }
}

/// What the chart shows of the trades of its share.
#[derive(Debug, Default)]
pub(crate) struct Marks {
    /// By the place of the candle.
    pub days: BTreeMap<usize, Mark>,
    pub newest: Option<ChartTrade>,
    /// Trades from before the first candle, after the last one, and on days without one.
    pub older: usize,
    pub newer: usize,
    pub between: usize,
}

impl Marks {
    fn new(trades: Vec<ChartTrade>, bars: &[Bar]) -> Self {
        let day = |bar: &Bar| session_day(&bar.instrument, bar.open_ts_ns);
        let candles: BTreeMap<i64, usize> =
            bars.iter().enumerate().map(|(n, b)| (day(b), n)).collect();
        let first = candles.keys().next().copied();
        let last = candles.keys().next_back().copied();
        let mut marks = Self::default();
        for trade in trades {
            if let Some(place) = candles.get(&trade.day) {
                marks.days.entry(*place).or_default().add(&trade);
                let is_newer =
                    |shown: &ChartTrade| (shown.day, shown.at_ns) <= (trade.day, trade.at_ns);
                if marks.newest.as_ref().is_none_or(is_newer) {
                    marks.newest = Some(trade);
                }
            } else if first.is_none_or(|first| trade.day < first) {
                marks.older += 1;
            } else if last.is_some_and(|last| trade.day > last) {
                marks.newer += 1;
            } else {
                marks.between += 1;
            }
        }
        marks
    }

    /// The trades that have no mark, in words.
    pub(crate) fn not_drawn(&self) -> String {
        let parts = [
            (self.older, "older"),
            (self.newer, "newer"),
            (self.between, "without a candle"),
        ];
        let parts = parts.iter().filter(|(n, _)| *n > 0);
        parts.map(|(n, what)| format!(" · {n} {what}")).collect()
    }
}

/// Whether the newest trade was `bought` or `sold`, and its day such as `22 Dec`.
pub(crate) fn words(trade: &ChartTrade) -> (&'static str, String) {
    let done = match trade.side {
        Side::Buy => "bought",
        Side::Sell => "sold",
    };
    let noon = trade.day.saturating_mul(86_400_000_000_000) + 43_200_000_000_000;
    let day = session_date(&trade.instrument, noon);
    (done, day.format("%-d %b").to_string())
}

impl DeskState {
    /// The marks for the share on the chart. `None` when there is nothing to say, and `Err` when the trades cannot
    /// be drawn at the right price.
    pub(crate) fn marks(&self) -> Option<Result<Marks, String>> {
        if self.hide_marks || self.bars.is_empty() {
            return None;
        }
        let id = self.selected_instrument()?;
        let all = if self.own_marks {
            &self.own_trades
        } else {
            &self.paper_trades
        };
        let trades = all.iter().filter(|trade| trade.instrument == id).cloned();
        let mut trades: Vec<ChartTrade> = trades.collect();
        if trades.is_empty() {
            return None;
        }
        if self.own_marks {
            // The account knows its splits, a file from a broker does not.
            let splits = match self.own_splits.get(&id) {
                None => return Some(Err("looking for splits first".into())),
                Some(Err(why)) => return Some(Err(format!("not known if it was split: {why}"))),
                Some(Ok(splits)) => splits,
            };
            trades = trades
                .into_iter()
                .map(|trade| trade.in_new_shares(splits))
                .collect();
        }
        Some(Ok(Marks::new(trades, &self.bars)))
    }

    /// The share whose splits have to be known for the marks, and the day of its first trade.
    pub(crate) fn wants_splits(&self) -> Option<(InstrumentId, i64)> {
        if !self.own_marks || self.hide_marks || !self.shows(crate::DeskTab::Chart) {
            return None;
        }
        let id = self.selected_instrument()?;
        let own = self.own_trades.iter().filter(|t| t.instrument == id);
        let first = own.map(|t| t.day).min()?;
        Some((id, first))
    }

    /// `a` on the chart: the trades of the paper account, or those that were imported. Never both.
    pub(crate) fn switch_marks(&mut self) {
        if self.own_trades.is_empty() {
            self.status_line =
                "No imported trades: the chart marks those of the paper account".into();
            return;
        }
        self.own_marks = !self.own_marks;
        self.status_line = format!("The chart marks {}", self.whose_marks());
    }

    fn whose_marks(&self) -> &'static str {
        if self.own_marks {
            "the trades you imported"
        } else {
            "the trades of the paper account"
        }
    }

    pub(crate) fn toggle_marks(&mut self) {
        self.hide_marks = !self.hide_marks;
        self.status_line = if self.hide_marks {
            "Buys and sells are not marked".into()
        } else {
            format!("The chart marks {}", self.whose_marks())
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DeskTab, WatchGroupState, render_text};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use rust_decimal_macros::dec;
    use stockwise_types::{Currency, Price, SplitRatio};

    const DAY_NS: i64 = 86_400_000_000_000;
    /// 1 December 2026.
    const FIRST: i64 = 20_788;

    fn id(symbol: &str) -> InstrumentId {
        symbol.parse().unwrap()
    }

    fn trade(day: i64, side: Side, qty: Decimal, price: Decimal, who: &str) -> ChartTrade {
        ChartTrade {
            instrument: id("INFY.NS"),
            day: FIRST + day,
            at_ns: 0,
            side,
            qty,
            price,
            who: who.into(),
        }
    }

    /// The chart of INFY.NS with one candle from 90 to 110 on each of `days`.
    fn chart(days: &[i64]) -> DeskState {
        let groups = vec![WatchGroupState::new("india", vec![id("INFY.NS")])];
        let mut state = DeskState::new(groups, Currency::INR, 1_000);
        state.set_tab(DeskTab::Chart);
        let price = |p| Price::try_new(p).unwrap();
        let bar = |day: &i64| Bar {
            instrument: id("INFY.NS"),
            // 09:15 in India.
            open_ts_ns: (FIRST + day) * DAY_NS + 13_500_000_000_000,
            close_ts_ns: (FIRST + day) * DAY_NS + 36_000_000_000_000,
            open: price(dec!(95)),
            high: price(dec!(110)),
            low: price(dec!(90)),
            close: price(dec!(105)),
            volume: dec!(1000),
        };
        state.bars = days.iter().map(bar).collect();
        state
    }

    fn press(state: &mut DeskState, c: char) {
        state.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }

    /// Where `symbol` is on the screen, without the line with the legend.
    fn cells(screen: &str, symbol: char) -> Vec<(usize, usize)> {
        let lines = screen.lines().enumerate();
        let lines = lines.filter(|(_, line)| !line.contains("OHLC"));
        lines
            .flat_map(|(row, line)| {
                let found = line.chars().enumerate().filter(move |(_, c)| *c == symbol);
                found.map(move |(column, _)| (row, column))
            })
            .collect()
    }

    #[test]
    fn each_trade_is_on_its_day_and_at_its_price() {
        let mut state = chart(&[0, 1, 2, 3, 6, 7]);
        state.paper_trades = vec![
            trade(0, Side::Buy, dec!(10), dec!(92), "you"),
            trade(3, Side::Sell, dec!(4), dec!(108), "trend"),
        ];
        let screen = render_text(&state, 100, 30);
        let (buy, sell) = (cells(&screen, '▲'), cells(&screen, '▼'));
        assert_eq!((buy.len(), sell.len()), (1, 1), "{screen}");
        // Rows count from the top.
        assert!(buy[0].0 > sell[0].0 && buy[0].1 < sell[0].1, "{screen}");
        assert!(
            screen.contains("Paper: sold 4 at 108.00 on 4 Dec by trend"),
            "{screen}"
        );
        assert!(screen.contains("▲ buy ▼ sell ◆ both"), "{screen}");
        // Another share has none, and says nothing.
        state.paper_trades[0].instrument = id("TCS.NS");
        state.paper_trades.truncate(1);
        let screen = render_text(&state, 100, 30);
        assert!(cells(&screen, '▲').is_empty() && !screen.contains("Paper:"));
    }

    #[test]
    fn several_on_one_day_are_one_mark_with_a_number() {
        let buy = |n: i64| trade(1, Side::Buy, dec!(1), dec!(100) + Decimal::from(n), "you");
        let mut state = chart(&[0, 1, 2]);
        for (count, number) in [(2, "2"), (9, "9"), (10, "+")] {
            state.paper_trades = (0..count).map(buy).collect();
            let screen = render_text(&state, 80, 24);
            let at = cells(&screen, '▲');
            assert_eq!(at.len(), 1, "{screen}");
            let below = screen.lines().nth(at[0].0 + 1).unwrap();
            let below: String = below.chars().skip(at[0].1).take(1).collect();
            assert_eq!(below, number, "{screen}");
        }
        state.paper_trades = vec![buy(0), trade(1, Side::Sell, dec!(1), dec!(104), "you")];
        let screen = render_text(&state, 80, 24);
        assert_eq!(cells(&screen, '◆').len(), 1, "{screen}");
        assert!(cells(&screen, '▲').is_empty() && cells(&screen, '▼').is_empty());
    }

    #[test]
    fn what_has_no_candle_is_counted() {
        let mut state = chart(&[2, 3, 6]);
        let buy = |day| trade(day, Side::Buy, dec!(1), dec!(100), "you");
        state.paper_trades = [0, 1, 3, 4, 7, 8, 9].map(buy).to_vec();
        let screen = render_text(&state, 80, 24);
        let want =
            "Paper: bought 1 at 100.00 on 4 Dec by you · 2 older · 3 newer · 1 without a candle";
        let shown = screen.lines().find(|line| line.contains("Paper:")).unwrap();
        // The counts stay when there is no room for the name.
        assert!(
            shown.contains(&want[want.find(" · ").unwrap()..]),
            "{shown}"
        );
        assert!(render_text(&state, 100, 24).contains(want));
        state.paper_trades = vec![buy(0)];
        let screen = render_text(&state, 80, 24);
        assert!(
            screen.contains("Paper: no trade in view · 1 older"),
            "{screen}"
        );
    }

    #[test]
    fn no_mark_hides_another_in_a_narrow_window() {
        let days: Vec<i64> = (0..60).collect();
        let mut state = chart(&days);
        let side = |n: i64| if n % 2 == 0 { Side::Buy } else { Side::Sell };
        state.paper_trades = (0..60)
            .map(|n| trade(n, side(n), dec!(1), dec!(100), "you"))
            .collect();
        for width in [24, 40, 60, 80, 200] {
            let screen = render_text(&state, width, 24);
            let single = cells(&screen, '▲').len() + cells(&screen, '▼').len();
            let both = cells(&screen, '◆').len();
            let marks = state.marks().unwrap().unwrap();
            assert_eq!(marks.days.len(), 60);
            assert!(single + both > 0, "{width}\n{screen}");
            // At a price in the middle a number is below its mark, never in the place of another mark.
            if width >= 80 {
                assert_eq!(single, 60, "{width}\n{screen}");
            }
        }
        for (width, height) in [(20, 5), (30, 12), (500, 200)] {
            assert!(!render_text(&state, width, height).is_empty());
        }
    }

    #[test]
    fn imported_trades_are_apart_and_wait_for_the_splits() {
        let mut state = chart(&[0, 1, 2, 3]);
        state.paper_trades = vec![trade(1, Side::Buy, dec!(1), dec!(100), "you")];
        press(&mut state, 'a');
        assert!(state.status_line.contains("No imported trades"));
        assert!(!state.own_marks);

        // Bought at 1000 before a split of 10 for 1, sold after it.
        state.own_trades = vec![
            trade(0, Side::Buy, dec!(5), dec!(1000), "you"),
            trade(3, Side::Sell, dec!(20), dec!(104), "you"),
        ];
        assert_eq!(state.wants_splits(), None, "paper needs none");
        press(&mut state, 'a');
        assert!(!state.show_paper, "the lists stay as they are");
        assert_eq!(state.wants_splits(), Some((id("INFY.NS"), FIRST)));
        let screen = render_text(&state, 100, 30);
        assert!(screen.contains("Yours: not drawn, looking for splits"));
        assert!(cells(&screen, '▲').is_empty(), "{screen}");
        let why = Err("no answer in time".to_string());
        state.own_splits.insert(id("INFY.NS"), why);
        let screen = render_text(&state, 100, 30);
        assert!(screen.contains("not known if it was split: no answer in time"));
        assert!(cells(&screen, '▼').is_empty(), "{screen}");

        let split = |ratio| Split {
            instrument: id("INFY.NS"),
            ex_ns: (FIRST + 2) * DAY_NS + 13_500_000_000_000,
            ratio,
        };
        let ratio = SplitRatio::try_new(dec!(10), dec!(1));
        assert!(ratio.is_some());
        // The second one names no ratio.
        let splits = Ok(vec![split(ratio), split(None)]);
        state.own_splits.insert(id("INFY.NS"), splits);
        let marks = state.marks().unwrap().unwrap();
        assert_eq!(marks.days[&0].price(), Some(dec!(100)));
        assert_eq!(marks.days[&0].qty, dec!(50));
        assert_eq!(marks.days[&3].price(), Some(dec!(104)));
        let screen = render_text(&state, 100, 30);
        assert!(screen.contains("Yours: sold 20 at 104.00 on 4 Dec by you"));

        press(&mut state, 'a');
        let screen = render_text(&state, 100, 30);
        assert!(screen.contains("Paper: bought 1 at 100.00"), "{screen}");
        assert!(cells(&screen, '▼').is_empty(), "{screen}");
    }

    #[test]
    fn the_marks_can_be_switched_off() {
        let mut state = chart(&[0, 1]);
        state.paper_trades = vec![trade(1, Side::Buy, dec!(1), dec!(100), "you")];
        press(&mut state, 'm');
        let screen = render_text(&state, 80, 24);
        assert!(cells(&screen, '▲').is_empty() && !screen.contains("▲ buy"));
        assert!(screen.contains("not marked") && screen.contains("m Marks"));
        press(&mut state, 'm');
        assert_eq!(cells(&render_text(&state, 80, 24), '▲').len(), 1);
        // On another tab the key does nothing.
        state.set_tab(DeskTab::Watchlist);
        press(&mut state, 'm');
        assert!(!state.hide_marks);
    }
}
