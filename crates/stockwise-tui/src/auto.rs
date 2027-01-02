//! Lists that fill themselves: what is held, what is held on paper, what saved signals say and what the newest
//! saved screen chose. They can only be read, and are never written to `watchlists.json`.

use crate::app::{Account, DeskState, WatchGroupState, WatchRow};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use stockwise_bus::holidays::exchange_date;
use stockwise_engine::{Answer, EngineError, ScreenLog, SignalLog};
use stockwise_types::watchlists::MOST_SYMBOLS;
use stockwise_types::{InstrumentId, Position};

/// An older answer says too little about today.
const SIGNAL_DAYS: i64 = 7;

/// What fills a list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AutoKind {
    /// The holdings that the user typed or imported.
    Holdings,
    /// The open positions of the paper account.
    Paper,
    /// Saved answers of `signal check`.
    Signals,
    /// The newest saved `screen check`.
    Screen,
}

impl AutoKind {
    const fn name(self) -> &'static str {
        match self {
            Self::Holdings => "Holdings",
            Self::Paper => "Paper",
            Self::Signals => "Signals",
            Self::Screen => "Screen",
        }
    }

    /// Whose quantities the list shows, where that is not the choice of the user.
    pub(crate) const fn account(self) -> Option<Account> {
        match self {
            Self::Holdings => Some(Account::Holdings),
            Self::Paper => Some(Account::Paper),
            Self::Signals | Self::Screen => None,
        }
    }
}

/// What makes a group a list that fills itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Auto {
    pub(crate) kind: AutoKind,
    /// Where it is from and how old that is, for the title.
    about: String,
    /// Why each symbol is in it.
    why: BTreeMap<InstrumentId, String>,
}

/// Symbols, each with the reason why it is in the list.
type Reasons = Vec<(InstrumentId, String)>;

/// What the saved signals and the newest screen say.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Answers {
    signals: Reasons,
    /// Each active signal's instrument and epoch day, so expiry is re-evaluated as days turn.
    signal_days: Vec<(InstrumentId, i32)>,
    /// The rule and the day, and what it chose.
    screen: Option<(String, Reasons)>,
}

impl Answers {
    /// Whether any loaded signal has aged past `SIGNAL_DAYS` at `now_ns`.
    pub(crate) fn has_expired_signal(&self, now_ns: i64) -> bool {
        self.signal_days.iter().any(|(id, day)| {
            i64::from(exchange_date(id, now_ns).to_epoch_days()) - i64::from(*day) > SIGNAL_DAYS
        })
    }
}

/// File modification time and size, if the file exists.
pub(crate) type FileStamp = Option<(std::time::SystemTime, u64)>;
/// Stamps of a SQLite database file and its `-wal` sibling.
pub(crate) type DbStamp = [FileStamp; 2];
/// Stamps of `signals.db` and `screens.db`.
pub(crate) type LogsStamp = [DbStamp; 2];

/// When `path` or its SQLite WAL file last changed.
pub(crate) fn db_stamp(path: &Path) -> DbStamp {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    [path, Path::new(&wal)].map(stockwise_types::watchlists::changed_at)
}

/// The files of `signal check` and `screen check`.
#[derive(Debug, Clone)]
pub struct SavedLogs {
    /// Path to `signals.db`.
    pub signals: PathBuf,
    /// Path to `screens.db`.
    pub screens: PathBuf,
}

impl SavedLogs {
    /// Changes when one of the files (or its SQLite WAL file) does.
    pub(crate) fn stamp(&self) -> LogsStamp {
        [&self.signals, &self.screens].map(|path| db_stamp(path))
    }

    /// What the files say at `now_ns`, keeping `prior` for any file whose read failed.
    pub(crate) fn read_keeping(&self, now_ns: i64, prior: &Answers) -> (Answers, Option<String>) {
        let mut problems = Vec::new();
        let mut or_told = |what: &str, kept: bool, e: EngineError| {
            let msg = if kept {
                format!("Saved {what} could not be read (keeping previous): {e}")
            } else {
                format!("Saved {what} are not shown: {e}")
            };
            problems.push(msg);
        };
        let (signals, signal_days) = match signals(&self.signals, now_ns) {
            Ok(found) => found,
            Err(e) => {
                or_told("signals", !prior.signals.is_empty(), e);
                (prior.signals.clone(), prior.signal_days.clone())
            }
        };
        let screen = match screen(&self.screens) {
            Ok(found) => found,
            Err(e) => {
                or_told("screens", prior.screen.is_some(), e);
                prior.screen.clone()
            }
        };
        let problem = (!problems.is_empty()).then(|| problems.join(" · "));
        (
            Answers {
                signals,
                signal_days,
                screen,
            },
            problem,
        )
    }

    /// What the files say at `now_ns`, and why one of them could not be read.
    #[cfg(test)]
    pub(crate) fn read(&self, now_ns: i64) -> (Answers, Option<String>) {
        self.read_keeping(now_ns, &Answers::default())
    }
}

/// The newest answer of each rule about each share, unless it is OUT or too old. Settings that were changed
/// since do not make it another rule.
fn signals(path: &Path, now_ns: i64) -> Result<(Reasons, Vec<(InstrumentId, i32)>), EngineError> {
    let Some(log) = SignalLog::open_existing(path)? else {
        return Ok((Vec::new(), Vec::new()));
    };
    let mut seen: Vec<(String, InstrumentId)> = Vec::new();
    let mut found: Reasons = Vec::new();
    let mut days: Vec<(InstrumentId, i32)> = Vec::new();
    for entry in log.entries()? {
        let today = exchange_date(&entry.instrument, now_ns);
        if (today - entry.day).num_days() > SIGNAL_DAYS {
            continue;
        }
        let rule = (entry.strategy, entry.instrument);
        if seen.contains(&rule) {
            continue;
        }
        let word = match entry.answer {
            Answer::Enter => Some("ENTER"),
            Answer::Hold => Some("HOLD"),
            Answer::Exit => Some("EXIT"),
            Answer::Out | Answer::NoAnswer(_) => None,
        };
        if let Some(word) = word {
            let says = format!("{} said {word} on {}", rule.0, entry.day);
            match found.iter_mut().find(|(id, _)| *id == rule.1) {
                Some((_, why)) => *why = format!("{why}, {says}"),
                None => found.push((rule.1.clone(), says)),
            }
            days.push((rule.1.clone(), entry.day.to_epoch_days()));
        }
        seen.push(rule);
    }
    Ok((found, days))
}

fn screen(path: &Path) -> Result<Option<(String, Reasons)>, EngineError> {
    let Some(log) = ScreenLog::open_existing(path)? else {
        return Ok(None);
    };
    let Some(screen) = log.newest()? else {
        return Ok(None);
    };
    let mut rows: Vec<_> = screen.rows.iter().filter(|r| r.status.is_held()).collect();
    rows.sort_by_key(|row| (row.place.is_none(), row.place));
    let mut about = format!("{}, {}", screen.strategy, screen.day);
    if rows.len() > MOST_SYMBOLS {
        about = format!("{about}, first {MOST_SYMBOLS} of {}", rows.len());
    }
    let why = |place: Option<usize>| match place {
        Some(place) => format!("place {place} on {}", screen.day),
        None => format!("chosen on {}", screen.day),
    };
    let rows = rows.into_iter().take(MOST_SYMBOLS);
    let rows = rows.map(|row| (row.symbol.clone(), why(row.place)));
    Ok(Some((about, rows.collect())))
}

/// Which kind of group a [`GroupKey`] refers to, so same-named user watchlists never collide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GroupRole {
    User,
    Typed,
    Broker,
    Found,
    Auto(AutoKind),
}

/// A group, whatever its place is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GroupKey {
    role: GroupRole,
    name: String,
}

impl WatchGroupState {
    pub(crate) fn kind(&self) -> Option<AutoKind> {
        self.auto.as_ref().map(|auto| auto.kind)
    }

    /// Its name, and for a list that fills itself where that is from.
    pub(crate) fn title(&self) -> String {
        match self.auto.as_ref().filter(|auto| !auto.about.is_empty()) {
            Some(auto) => format!("{} · {}", self.name, auto.about),
            None => self.name.clone(),
        }
    }

    /// Why `id` is in a list that fills itself.
    pub(crate) fn why(&self, id: &InstrumentId) -> Option<&str> {
        self.auto.as_ref()?.why.get(id).map(String::as_str)
    }
}

impl DeskState {
    /// Take in what the saved signals and screens say. Returns whether that is new.
    pub(crate) fn set_answers(&mut self, answers: Answers) -> bool {
        if answers == self.answers {
            return false;
        }
        self.answers = answers;
        self.sync_positions();
        true
    }

    /// What saved signals and the newest screen say about `id`, each with its day.
    pub(crate) fn said_about(&self, id: &InstrumentId) -> Vec<String> {
        let of = |rows: &Reasons| {
            rows.iter()
                .find(|(known, _)| known == id)
                .map(|(_, why)| why.clone())
        };
        let screen = self.answers.screen.as_ref();
        let screen = screen.and_then(|(_, rows)| of(rows));
        let screen = screen.map(|why| format!("In the newest screen: {why}"));
        of(&self.answers.signals)
            .into_iter()
            .chain(screen)
            .collect()
    }

    pub(crate) fn key_of(&self, index: usize) -> Option<GroupKey> {
        let group = self.groups.get(index)?;
        let role = if let Some(kind) = group.kind() {
            GroupRole::Auto(kind)
        } else if self.typed_group == Some(index) {
            GroupRole::Typed
        } else if self.broker.as_ref().is_some_and(|b| b.index == index) {
            GroupRole::Broker
        } else if self.found_group == Some(index) {
            GroupRole::Found
        } else {
            GroupRole::User
        };
        Some(GroupKey {
            role,
            name: group.name.clone(),
        })
    }

    pub(crate) fn place_of(&self, key: &GroupKey) -> Option<usize> {
        (0..self.groups.len()).find(|&index| self.key_of(index).as_ref() == Some(key))
    }

    pub(crate) fn auto_list(&self, kind: AutoKind) -> Option<usize> {
        self.groups.iter().position(|g| g.kind() == Some(kind))
    }

    /// Whose quantities the group at `index` shows.
    pub(crate) fn account_of(&self, index: usize) -> Account {
        let kind = self.groups.get(index).and_then(WatchGroupState::kind);
        kind.and_then(AutoKind::account)
            .unwrap_or_else(|| self.account())
    }

    fn auto_lists(&self) -> Vec<(AutoKind, String, Reasons)> {
        let open = |positions: &[Position]| -> Reasons {
            let open = positions.iter().filter(|p| !p.lots.is_empty());
            open.map(|p| (p.instrument.clone(), String::new()))
                .collect()
        };
        let (about, chosen) = self.answers.screen.clone().unwrap_or_default();
        let days = format!("last {SIGNAL_DAYS} days");
        vec![
            (
                AutoKind::Holdings,
                String::new(),
                open(&self.declared_positions),
            ),
            (AutoKind::Paper, String::new(), open(&self.paper_positions)),
            (AutoKind::Signals, days, self.answers.signals.clone()),
            (AutoKind::Screen, about, chosen),
        ]
    }

    /// Make the lists that fill themselves again, after the others. One without symbols is left out, unless it is
    /// on screen: a sale must not move the user to another list.
    pub(crate) fn sync_auto_lists(&mut self) {
        let other = self.split.as_ref().map(|other| other.group);
        let shown = [Some(self.active_group), other]
            .map(|index| index.and_then(|i| self.groups.get(i)?.kind()));
        let live = self.live_rows();
        let mut places = Vec::new();
        let mut groups = Vec::new();
        for group in std::mem::take(&mut self.groups) {
            places.push(group.auto.is_none().then_some(groups.len()));
            if group.auto.is_none() {
                groups.push(group);
            }
        }
        for (kind, about, symbols) in self.auto_lists() {
            if symbols.is_empty() && !shown.contains(&Some(kind)) {
                continue;
            }
            let ids = symbols.iter().map(|(id, _)| id.clone()).collect();
            let mut group = WatchGroupState::new(kind.name(), ids);
            group.take_rows(&live);
            let why = symbols.into_iter().filter(|(_, why)| !why.is_empty());
            group.auto = Some(Auto {
                kind,
                about,
                why: why.collect(),
            });
            groups.push(group);
        }
        self.groups = groups;

        let moved = |index: usize| places.get(index).copied().flatten();
        self.typed_group = self.typed_group.and_then(moved);
        self.found_group = self.found_group.and_then(moved);
        if let Some(broker) = &mut self.broker {
            broker.index = moved(broker.index).unwrap_or(broker.index);
        }
        let now = |index: usize, kind: Option<AutoKind>| match kind {
            Some(kind) => self.auto_list(kind),
            None => moved(index),
        };
        let active = now(self.active_group, shown[0]);
        let other = other.and_then(|index| now(index, shown[1]));
        self.active_group = active.unwrap_or(0);
        if let (Some(split), Some(index)) = (&mut self.split, other) {
            split.group = index;
        }
    }

    /// Each row once, with its price.
    pub(crate) fn live_rows(&self) -> BTreeMap<InstrumentId, WatchRow> {
        let mut live = BTreeMap::new();
        for row in self.rows() {
            live.entry(row.instrument.clone())
                .or_insert_with(|| row.clone());
        }
        live
    }

    /// From the holdings to the paper positions, or back. `None` when neither is on screen.
    pub(crate) fn other_account_list(&self) -> Option<AutoKind> {
        match self.groups.get(self.active_group)?.kind()? {
            AutoKind::Holdings => Some(AutoKind::Paper),
            AutoKind::Paper => Some(AutoKind::Holdings),
            AutoKind::Signals | AutoKind::Screen => None,
        }
    }
}

impl WatchGroupState {
    /// Keep the prices of `live`.
    pub(crate) fn take_rows(&mut self, live: &BTreeMap<InstrumentId, WatchRow>) {
        for row in &mut self.rows {
            if let Some(known) = live.get(&row.instrument) {
                *row = known.clone();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::SortOrder;
    use crate::render_text;
    use ratatui::crossterm::event::{KeyCode, KeyEvent};
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;
    use stockwise_engine::screen_log::ListKind;
    use stockwise_engine::{LogEntry, SavedRow, SavedScreen, Status};
    use stockwise_types::watchlists::Watchlist;
    use stockwise_types::{Currency, Lot, Price, Qty, SessionState, Tick};

    /// Saturday, 2 January 2027, 12:00 UTC.
    const NOW: i64 = 1_798_891_200 * 1_000_000_000;

    fn id(symbol: &str) -> InstrumentId {
        symbol.parse().unwrap()
    }

    fn held(symbol: &str, qty: Decimal, cost: Decimal) -> Position {
        let mut position = Position::new(id(symbol), Currency::USD, Decimal::ONE);
        position.lots.push(Lot {
            qty: Qty::new(qty),
            unit_cost: Price::try_new(cost).unwrap(),
            fee: Decimal::ZERO,
            opened_ts_ns: 0,
        });
        position
    }

    fn desk() -> DeskState {
        let core = WatchGroupState::new("core", vec![id("AAA"), id("BBB")]);
        let mut state = DeskState::new(vec![core], Currency::USD, 1_000);
        state.sort = SortOrder::Custom;
        state.now_ns = NOW;
        state
    }

    fn names(state: &DeskState) -> Vec<&str> {
        state.groups.iter().map(|g| g.name.as_str()).collect()
    }

    fn quote(state: &mut DeskState, symbol: &str, last: Decimal) {
        state.apply_quote(&Tick {
            instrument: id(symbol),
            ts_ns: NOW,
            last: Price::try_new(last).unwrap(),
            size: Qty::ZERO,
            bid: None,
            ask: None,
            session: SessionState::Regular,
        });
    }

    fn press(state: &mut DeskState, keys: &str) {
        for key in keys.chars() {
            state.handle_key(KeyEvent::from(KeyCode::Char(key)));
        }
    }

    fn shown(state: &DeskState) -> Vec<(&str, Decimal, Option<Decimal>)> {
        let rows = state.sorted_rows().into_iter();
        rows.map(|r| (r.instrument.symbol(), r.qty, r.unrealized_pnl))
            .collect()
    }

    fn folder(name: &str) -> SavedLogs {
        let dir =
            std::env::temp_dir().join(format!("stockwise-auto-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        SavedLogs {
            signals: dir.join("signals.db"),
            screens: dir.join("screens.db"),
        }
    }

    fn said(rule: &str, settings: &str, symbol: &str, day: &str, answer: Answer) -> LogEntry {
        LogEntry {
            made_at_ns: 1,
            day: day.parse().unwrap(),
            since: None,
            instrument: id(symbol).canonical(),
            currency: Currency::USD,
            answer,
            close: dec!(10),
            official_close: true,
            source: "yahoo".into(),
            strategy: rule.into(),
            settings: settings.into(),
            settings_hash: settings.into(),
            version: "0.9.0".into(),
        }
    }

    fn screened(day: &str, rows: &[(&str, Status, Option<usize>)]) -> SavedScreen {
        let row = |(symbol, status, place): &(&str, Status, Option<usize>)| SavedRow {
            symbol: id(symbol),
            kind: "listed".into(),
            status: *status,
            place: *place,
            rank: None,
            why: String::new(),
            day: None,
            close: None,
            official_close: None,
            days_to_sell: None,
            extension_atr: None,
            source: "yahoo".into(),
            change: None,
            figures: Vec::new(),
            parts: Vec::new(),
            extension_atr: None,
        };
        SavedScreen {
            format: 1,
            day: day.parse().unwrap(),
            made_at_ns: 1,
            list: "my-list.txt".into(),
            list_kind: ListKind::File,
            currency: Currency::USD,
            strategy: "growth".into(),
            settings: "k".into(),
            settings_hash: "k".into(),
            version: "0.9.0".into(),
            amount: None,
            top: None,
            keep: None,
            rows: rows.iter().map(row).collect(),
        }
    }

    #[test]
    fn holdings_and_paper_stand_side_by_side_each_with_its_own_numbers() {
        let mut state = desk();
        state.declared_positions = vec![held("AAA", dec!(15), dec!(150))];
        state.paper_positions = vec![
            held("AAA", dec!(20), dec!(180)),
            held("CCC", dec!(5), dec!(90)),
        ];
        state.sync_positions();
        assert_eq!(names(&state), ["core", "Holdings", "Paper"]);
        quote(&mut state, "AAA", dec!(200));
        quote(&mut state, "CCC", dec!(100));

        state.active_group = 1;
        press(&mut state, "W");
        assert_eq!(shown(&state), [("AAA", dec!(15), Some(dec!(750)))]);
        assert_eq!(state.holder(), "Holdings");
        assert_eq!(state.totals().by_currency[0].value, dec!(3000));
        let screen = render_text(&state, 160, 30);
        assert!(
            screen.contains("+750.00") && screen.contains("+400.00"),
            "{screen}"
        );

        press(&mut state, "L");
        assert_eq!(
            shown(&state),
            [
                ("AAA", dec!(20), Some(dec!(400))),
                ("CCC", dec!(5), Some(dec!(50)))
            ]
        );
        assert_eq!(state.holder(), "Paper");
        assert_eq!(state.totals().by_currency[0].value, dec!(4500));
    }

    #[test]
    fn a_goes_from_the_holdings_to_the_paper_positions_and_back() {
        let mut state = desk();
        state.declared_positions = vec![held("AAA", dec!(15), dec!(150))];
        state.sync_positions();
        state.active_group = 1;
        press(&mut state, "a");
        assert_eq!((state.active_group, state.show_paper), (1, false));
        assert!(state.status_line.contains("No open paper positions"));

        state.paper_positions = vec![held("AAA", dec!(20), dec!(180))];
        state.sync_positions();
        press(&mut state, "a");
        assert_eq!((state.holder(), state.show_paper), ("Paper", true));
        press(&mut state, "a");
        assert_eq!((state.holder(), state.show_paper), ("Holdings", false));
    }

    #[test]
    fn a_list_that_becomes_empty_stays_while_it_is_on_screen() {
        let mut state = desk();
        state.paper_positions = vec![held("AAA", dec!(1), dec!(1))];
        state.sync_positions();
        state.active_group = 1;
        state.paper_positions.clear();
        state.sync_positions();
        assert_eq!(names(&state), ["core", "Paper"]);
        let screen = render_text(&state, 100, 24);
        assert!(screen.contains("Paper (nothing now)"), "{screen}");
        state.active_group = 0;
        state.sync_positions();
        assert_eq!(names(&state), ["core"]);
    }

    #[test]
    fn a_list_that_comes_or_goes_moves_nobody_and_keeps_prices() {
        let mut state = desk();
        state.add_broker_group("OpenAlgo", vec![(id("BBB"), dec!(3))]);
        state.paper_positions = vec![held("AAA", dec!(1), dec!(1))];
        quote(&mut state, "AAA", dec!(200));
        state.sync_positions();
        press(&mut state, "W");
        state.looked_up(
            &id("DDD"),
            Ok(Tick {
                instrument: id("DDD"),
                ts_ns: NOW,
                last: Price::try_new(dec!(7)).unwrap(),
                size: Qty::ZERO,
                bid: None,
                ask: None,
                session: SessionState::Regular,
            }),
        );
        state.declared_positions = vec![held("DDD", dec!(1), dec!(1))];
        state.sync_positions();
        assert_eq!(
            names(&state),
            ["core", "OpenAlgo", "Looked up", "Holdings", "Paper"]
        );
        assert_eq!(state.active_group_state().unwrap().name, "core");
        let other = state.split.as_ref().unwrap().group;
        assert_eq!(state.groups[other].name, "OpenAlgo");
        for (group, price) in [(3, dec!(7)), (4, dec!(200))] {
            let last = state.groups[group].rows[0].last.unwrap();
            assert_eq!(last.as_decimal(), price);
        }
        // A user's own list of the same name is another one.
        state.active_group = 4;
        state.apply_watchlists(vec![Watchlist::new("Paper", vec![id("BBB")])]);
        assert_eq!(names(&state)[state.active_group], "Paper");
        assert_eq!(state.holder(), "Paper");
        assert_eq!(state.selected_instrument(), Some(id("AAA")));
    }

    #[test]
    fn they_can_only_be_read() {
        let mut state = desk();
        state.paper_positions = vec![held("CCC", dec!(1), dec!(1))];
        state.sync_positions();
        state.active_group = 1;
        for keys in ["wr", "wd", "wx", "w>"] {
            press(&mut state, keys);
            assert_eq!(state.watchlist_prompt, None, "{keys}");
            assert!(!state.status_line.is_empty(), "{keys}");
        }
        press(&mut state, "wa");
        let prompt = state.watchlist_prompt.as_ref().unwrap().label();
        assert!(prompt.contains("`core`: CCC"), "{prompt}");
    }

    #[test]
    fn signals_are_the_newest_answers_that_are_not_old_or_out() {
        let logs = folder("signals");
        assert_eq!(logs.read(NOW), (Answers::default(), None), "no file yet");
        let log = SignalLog::open(&logs.signals).unwrap();
        for entry in [
            said("cross", "a", "AAA", "2026-12-30", Answer::Enter),
            said("cross", "a", "AAA", "2026-12-31", Answer::Hold),
            said("trend", "b", "AAA", "2026-12-31", Answer::Exit),
            said("cross", "a", "BBB", "2026-12-30", Answer::Hold),
            said("cross", "changed", "BBB", "2026-12-31", Answer::Out),
            said("cross", "a", "CCC", "2026-12-01", Answer::Hold),
            said("cross", "a", "DDD.NS", "2026-12-31", Answer::Enter),
        ] {
            log.add(&entry).unwrap();
        }
        let (answers, problem) = logs.read(NOW);
        assert_eq!(problem, None);
        let mut state = desk();
        assert!(state.set_answers(answers.clone()));
        assert!(!state.set_answers(answers), "nothing new");
        state.active_group = state.auto_list(AutoKind::Signals).unwrap();
        let ids: Vec<_> = state
            .sorted_rows()
            .iter()
            .map(|r| r.instrument.symbol())
            .collect();
        assert_eq!(ids, ["DDD.NS", "AAA"]);
        press(&mut state, "j");
        let screen = render_text(&state, 160, 24);
        for text in [
            "Signals · last 7 days",
            "cross said HOLD on 2026-12-31",
            "trend said EXIT on 2026-12-31",
        ] {
            assert!(screen.contains(text), "{text}:\n{screen}");
        }
        let _ = std::fs::remove_dir_all(logs.signals.parent().unwrap());
    }

    #[test]
    fn the_screen_is_what_the_newest_one_chose_in_its_order() {
        let logs = folder("screens");
        let log = ScreenLog::open(&logs.screens).unwrap();
        log.add(&screened("2026-12-30", &[("BBB", Status::Chosen, Some(1))]))
            .unwrap();
        log.add(&screened(
            "2026-12-31",
            &[
                ("BBB", Status::Stays, Some(2)),
                ("CCC", Status::Out, None),
                ("AAA", Status::Chosen, Some(1)),
            ],
        ))
        .unwrap();
        let mut state = desk();
        state.set_answers(logs.read(NOW).0);
        state.active_group = state.auto_list(AutoKind::Screen).unwrap();
        assert_eq!(
            shown(&state).iter().map(|r| r.0).collect::<Vec<_>>(),
            ["AAA", "BBB"]
        );
        let screen = render_text(&state, 120, 24);
        assert!(screen.contains("Screen · growth, 2026-12-31"), "{screen}");
        assert!(screen.contains("place 1 on 2026-12-31"), "{screen}");
        let _ = std::fs::remove_dir_all(logs.screens.parent().unwrap());
    }

    #[test]
    fn a_damaged_file_is_told_and_hides_only_its_own_list() {
        let logs = folder("damaged");
        let log = ScreenLog::open(&logs.screens).unwrap();
        log.add(&screened("2026-12-31", &[("BBB", Status::Chosen, Some(1))]))
            .unwrap();
        std::fs::write(&logs.signals, "this is no database, only text in a file").unwrap();
        let (answers, problem) = logs.read(NOW);
        assert!(answers.signals.is_empty() && answers.screen.is_some());
        assert!(problem.unwrap().contains("Saved signals are not shown"));
        let _ = std::fs::remove_dir_all(logs.signals.parent().unwrap());
    }

    #[test]
    fn two_damaged_files_preserve_both_error_messages() {
        let logs = folder("both-damaged");
        std::fs::create_dir_all(logs.signals.parent().unwrap()).unwrap();
        std::fs::write(&logs.signals, "not a sqlite database").unwrap();
        std::fs::write(&logs.screens, "also not a sqlite database").unwrap();
        let (answers, problem) = logs.read(NOW);
        assert!(answers.signals.is_empty() && answers.screen.is_none());
        let problem = problem.unwrap();
        assert!(
            problem.contains("Saved signals are not shown")
                && problem.contains("Saved screens are not shown"),
            "{problem}"
        );
        let _ = std::fs::remove_dir_all(logs.signals.parent().unwrap());
    }

    #[test]
    fn group_key_isolates_broker_and_looked_up_from_same_named_watchlists() {
        let mut state = desk();
        state.add_broker_group("OpenAlgo", vec![(id("BBB"), dec!(3))]);
        state.looked_up(
            &id("DDD"),
            Ok(Tick {
                instrument: id("DDD"),
                ts_ns: NOW,
                last: Price::try_new(dec!(7)).unwrap(),
                size: Qty::ZERO,
                bid: None,
                ask: None,
                session: SessionState::Regular,
            }),
        );
        state.declared_positions = vec![held("AAA", dec!(1), dec!(1))];
        state.sync_positions();

        let broker_idx = state.broker.as_ref().unwrap().index;
        let found_idx = state.found_group.unwrap();
        let broker_key = state.key_of(broker_idx).unwrap();
        let found_key = state.key_of(found_idx).unwrap();

        state.apply_watchlists(vec![
            Watchlist::new("OpenAlgo", vec![id("EEE")]),
            Watchlist::new("Looked up", vec![id("FFF")]),
            Watchlist::new("Holdings", vec![id("GGG")]),
        ]);

        assert_eq!(
            state.place_of(&broker_key),
            state.broker.as_ref().map(|b| b.index)
        );
        assert_eq!(state.place_of(&found_key), state.found_group);
        assert_ne!(state.place_of(&broker_key), Some(0));
        assert_ne!(state.place_of(&found_key), Some(1));
        assert_eq!(state.groups[0].name, "OpenAlgo");
        assert_eq!(state.groups[1].name, "Looked up");
        assert_eq!(state.groups[2].name, "Holdings");
        assert_ne!(state.key_of(0), Some(broker_key));
        assert_ne!(state.key_of(1), Some(found_key));
        assert_ne!(
            state.key_of(2),
            state.key_of(state.auto_list(AutoKind::Holdings).unwrap())
        );
    }

    #[test]
    fn pressing_a_in_split_mode_keeps_both_panes_on_distinct_lists() {
        let mut state = desk();
        state.declared_positions = vec![held("AAA", dec!(15), dec!(150))];
        state.paper_positions = vec![
            held("AAA", dec!(20), dec!(180)),
            held("CCC", dec!(5), dec!(90)),
        ];
        state.sync_positions();

        state.active_group = state.auto_list(AutoKind::Holdings).unwrap();
        press(&mut state, "W");
        assert_eq!(state.active_group_state().unwrap().name, "Holdings");
        assert_eq!(
            state.groups[state.split.as_ref().unwrap().group].name,
            "Paper"
        );

        press(&mut state, "a");
        assert_eq!(state.active_group_state().unwrap().name, "Paper");
        assert_eq!(
            state.groups[state.split.as_ref().unwrap().group].name,
            "Holdings"
        );
        assert_ne!(state.active_group, state.split.as_ref().unwrap().group);
        assert!(state.split.as_ref().unwrap().on_left);

        press(&mut state, "a");
        assert_eq!(state.active_group_state().unwrap().name, "Holdings");
        assert_eq!(
            state.groups[state.split.as_ref().unwrap().group].name,
            "Paper"
        );
        assert_ne!(state.active_group, state.split.as_ref().unwrap().group);
        assert!(!state.split.as_ref().unwrap().on_left);
    }
}
