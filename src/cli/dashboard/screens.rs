//! Saved screens from `screens.db`, read-only for the dashboard.

use std::path::Path;
use stockwise_engine::{Change, SavedScreen, ScreenLog, Status};

/// What `/screens?s=<id>` asks for. `id` is the stable saved-screen row ID; `None` follows the latest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct ScreenAsk {
    pub id: Option<i64>,
}

impl ScreenAsk {
    /// From what follows the `?`. `None` unless every part is known and given once.
    pub(super) fn parse(query: &str) -> Option<Self> {
        let mut id = None;
        for part in query.split('&') {
            let (name, value) = part.split_once('=')?;
            match name {
                "s" => {
                    let short = (1..=18).contains(&value.len());
                    let digits = value.bytes().all(|b| b.is_ascii_digit());
                    let n: i64 = (short && digits).then(|| value.parse().ok())??;
                    if n <= 0 || id.replace(n).is_some() {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        Some(Self { id })
    }

    pub(super) fn address(self) -> String {
        match self.id {
            None => "screens".into(),
            Some(id) => format!("screens?s={id}"),
        }
    }
}

/// What reading `screens.db` produced.
#[derive(Debug, Clone)]
pub(super) enum SavedScreens {
    Missing,
    Empty,
    Ready(Vec<(i64, SavedScreen)>),
    Error(String),
}

/// Counts for one saved screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct Summary {
    pub total: usize,
    pub chosen: usize,
    pub stays: usize,
    pub no_room: usize,
    pub out: usize,
    pub no_answer: usize,
    pub does_not_apply: usize,
    pub not_known: usize,
    pub new_count: usize,
    pub gone_count: usize,
}

impl Summary {
    pub(super) fn held(self) -> usize {
        self.chosen + self.stays
    }

    pub(super) fn passed(self) -> usize {
        self.chosen + self.stays + self.no_room
    }
}

/// Read all saved screens without ever creating `screens.db`.
pub(super) fn load(path: &Path) -> SavedScreens {
    match ScreenLog::open_existing(path) {
        Ok(None) => SavedScreens::Missing,
        Ok(Some(log)) => match log.screens_with_id() {
            Ok(list) if list.is_empty() => SavedScreens::Empty,
            Ok(list) => SavedScreens::Ready(list),
            Err(err) => SavedScreens::Error(err.to_string()),
        },
        Err(err) => SavedScreens::Error(err.to_string()),
    }
}

pub(super) fn summarize(screen: &SavedScreen) -> Summary {
    let mut s = Summary {
        total: screen.rows.len(),
        ..Summary::default()
    };
    for row in &screen.rows {
        match row.status {
            Status::Chosen => s.chosen += 1,
            Status::Stays => s.stays += 1,
            Status::NoRoom => s.no_room += 1,
            Status::Out => s.out += 1,
            Status::NoAnswer => s.no_answer += 1,
            Status::DoesNotApply => s.does_not_apply += 1,
            Status::NotKnown => s.not_known += 1,
        }
        match row.change {
            Some(Change::New) => s.new_count += 1,
            Some(Change::Gone) => s.gone_count += 1,
            None => {}
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;
    use rust_decimal_macros::dec;
    use stockwise_engine::{ListKind, SavedRow};
    use stockwise_types::Currency;

    fn sample_screen() -> SavedScreen {
        SavedScreen {
            format: 1,
            day: NaiveDate::from_ymd_opt(2027, 1, 2).unwrap(),
            made_at_ns: 1,
            list: "my-list.txt".into(),
            list_kind: ListKind::File,
            currency: Currency::USD,
            strategy: "growth".into(),
            settings: "k".into(),
            settings_hash: "abc".into(),
            version: "0.9.0".into(),
            amount: Some(dec!(10000)),
            top: Some(2),
            keep: Some(4),
            rows: vec![
                SavedRow {
                    symbol: "AAPL".parse().unwrap(),
                    kind: "listed".into(),
                    status: Status::Chosen,
                    place: Some(1),
                    rank: Some(0.5),
                    why: "passed".into(),
                    day: Some(NaiveDate::from_ymd_opt(2027, 1, 2).unwrap()),
                    close: Some(dec!(190)),
                    official_close: Some(true),
                    days_to_sell: Some(0.1),
                    extension_atr: None,
                    source: "yahoo".into(),
                    change: Some(Change::New),
                    figures: Vec::new(),
                    parts: Vec::new(),
                },
                SavedRow {
                    symbol: "MSFT".parse().unwrap(),
                    kind: "listed".into(),
                    status: Status::Out,
                    place: None,
                    rank: None,
                    why: "below sma(200)".into(),
                    day: Some(NaiveDate::from_ymd_opt(2027, 1, 2).unwrap()),
                    close: Some(dec!(300)),
                    official_close: Some(true),
                    days_to_sell: None,
                    extension_atr: None,
                    source: "yahoo".into(),
                    change: Some(Change::Gone),
                    figures: Vec::new(),
                    parts: Vec::new(),
                },
                SavedRow {
                    symbol: "SPY".parse().unwrap(),
                    kind: "listed".into(),
                    status: Status::DoesNotApply,
                    place: None,
                    rank: None,
                    why: "fund has no revenue".into(),
                    day: Some(NaiveDate::from_ymd_opt(2027, 1, 2).unwrap()),
                    close: Some(dec!(500)),
                    official_close: Some(true),
                    days_to_sell: None,
                    extension_atr: None,
                    source: "yahoo".into(),
                    change: None,
                    figures: Vec::new(),
                    parts: Vec::new(),
                },
            ],
        }
    }

    #[test]
    fn screen_ask_parses_only_positive_single_s_param() {
        assert_eq!(ScreenAsk::parse("s=1"), Some(ScreenAsk { id: Some(1) }));
        assert_eq!(ScreenAsk::parse("s=12"), Some(ScreenAsk { id: Some(12) }));
        assert_eq!(ScreenAsk::parse("s=0"), None);
        assert_eq!(ScreenAsk::parse("s=abc"), None);
        assert_eq!(ScreenAsk::parse("s=1&s=2"), None);
        assert_eq!(ScreenAsk::parse("foo=1"), None);
        assert_eq!(ScreenAsk { id: None }.address(), "screens");
        assert_eq!(ScreenAsk { id: Some(3) }.address(), "screens?s=3");
    }

    #[test]
    fn load_returns_missing_without_creating_db_and_reads_saved_screens() {
        let dir =
            std::env::temp_dir().join(format!("stockwise-dash-screens-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = dir.join("screens.db");
        assert!(matches!(load(&db), SavedScreens::Missing));
        assert!(!db.exists());

        let log = ScreenLog::open(&db).unwrap();
        assert!(matches!(load(&db), SavedScreens::Empty));
        let s = sample_screen();
        log.add(&s).unwrap();
        match load(&db) {
            SavedScreens::Ready(list) => {
                assert_eq!(list.len(), 1);
                assert!(list[0].0 > 0);
                let sum = summarize(&list[0].1);
                assert_eq!(
                    (
                        sum.total,
                        sum.held(),
                        sum.passed(),
                        sum.out,
                        sum.does_not_apply,
                        sum.new_count,
                        sum.gone_count
                    ),
                    (3, 1, 1, 1, 1, 1, 1)
                );
            }
            other => panic!("expected Ready, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
