//! Bars of all sizes come from the saved minutes and days, also after a split and without a connection.

use async_trait::async_trait;
use rust_decimal::Decimal;
use std::path::PathBuf;
use std::sync::Mutex;
use stockwise_types::{Bar, InstrumentId, Price, Tick};
use stockwise_vault::{SegmentKind, Vault};
use stockwise_venues::frames;
use stockwise_venues::history::{DAY_NS, Note, Reporter};
use stockwise_venues::{MarketFeed, TimeFrame, VenueError};

const HOUR_NS: i64 = DAY_NS / 24;
/// Monday, 6 January 2025. The 20th was a holiday in New York.
const MONDAY: i64 = 20_094;

/// Has these bars, unless it is down, and notes what it was asked for.
struct Venue {
    bars: Vec<Bar>,
    down: bool,
    asked: Mutex<Vec<(String, i64)>>,
}

impl Venue {
    fn new(bars: Vec<Bar>) -> Self {
        Self {
            bars,
            down: false,
            asked: Mutex::default(),
        }
    }
}

#[async_trait]
impl MarketFeed for Venue {
    fn id(&self) -> &str {
        "test"
    }

    async fn fetch_quote(&self, _: &InstrumentId) -> Result<Tick, VenueError> {
        unreachable!()
    }

    async fn fetch_bars(
        &self,
        _: &InstrumentId,
        _: &str,
        _: usize,
    ) -> Result<Vec<Bar>, VenueError> {
        unreachable!()
    }

    async fn fetch_bars_between(
        &self,
        _: &InstrumentId,
        resolution: &str,
        from_ns: i64,
        to_ns: i64,
    ) -> Result<Vec<Bar>, VenueError> {
        self.asked
            .lock()
            .unwrap()
            .push((resolution.into(), from_ns));
        if self.down {
            return Err(VenueError::Disconnected("test".into()));
        }
        let asked = |b: &&Bar| (from_ns..=to_ns).contains(&b.open_ts_ns);
        Ok(self.bars.iter().filter(asked).cloned().collect())
    }
}

struct Silent;

impl Reporter for Silent {
    fn note(&self, _: Note<'_>) {}
}

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> (Self, Vault) {
        let dir =
            std::env::temp_dir().join(format!("stockwise-sizes-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let vault = Vault::open(&dir).unwrap();
        (Self(dir), vault)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn ko() -> InstrumentId {
    "KO".parse().unwrap()
}

/// The sessions of four weeks, without the holiday, at `times` their price.
fn days(times: i64) -> Vec<Bar> {
    let price = |v: i64| Price::try_new(Decimal::from(v * times)).unwrap();
    let days = (0..26).filter(|d| d % 7 < 5 && *d != 14);
    days.map(|d| Bar {
        instrument: ko(),
        open_ts_ns: (MONDAY + d) * DAY_NS + HOUR_NS * 29 / 2,
        close_ts_ns: (MONDAY + d) * DAY_NS + 21 * HOUR_NS - 1,
        open: price(100 + d),
        high: price(103 + d),
        low: price(99 + d),
        close: price(102 + d),
        volume: Decimal::ONE_HUNDRED,
    })
    .collect()
}

async fn weeks(venue: &Venue, vault: &Vault, from: Option<i64>, to: i64) -> Vec<Bar> {
    let to = Some((MONDAY + to + 1) * DAY_NS - 1);
    let from = from.map(|day| (MONDAY + day) * DAY_NS);
    let id = ko();
    let loaded = frames::load(venue, vault, &id, TimeFrame::W1, (from, to), 0, &Silent);
    loaded.await.unwrap()
}

/// The day of each open, counted from the first Monday, and the close.
fn shown(bars: &[Bar]) -> Vec<(i64, i64)> {
    let close = |b: &Bar| i64::try_from(b.close.as_decimal().mantissa()).unwrap();
    let day = |b: &Bar| b.open_ts_ns / DAY_NS - MONDAY;
    bars.iter().map(|b| (day(b), close(b))).collect()
}

#[tokio::test]
async fn a_week_that_begins_with_a_holiday_is_whole() {
    let (_dir, vault) = Dir::new("holiday");
    let venue = Venue::new(days(1));
    // From the Tuesday after the holiday, and from the Monday itself.
    for from in [15, 14] {
        let bars = weeks(&venue, &vault, Some(from), 25).await;
        assert_eq!(shown(&bars), [(15, 120), (21, 127)], "{from}");
    }
    // From a Wednesday: its week is there to get a strategy ready, and opened before.
    let bars = weeks(&venue, &vault, Some(9), 18).await;
    assert_eq!(shown(&bars), [(7, 113), (15, 120)]);
}

#[tokio::test]
async fn a_split_changes_the_weeks_with_the_days_they_come_from() {
    let (_dir, vault) = Dir::new("split");
    let before = weeks(&Venue::new(days(10)), &vault, Some(0), 11).await;
    assert_eq!(shown(&before), [(0, 1060), (7, 1130)]);
    // Ten new shares for one: the venue restates all prices.
    let after = weeks(&Venue::new(days(1)), &vault, Some(0), 18).await;
    assert_eq!(shown(&after), [(0, 106), (7, 113), (15, 120)]);
}

#[tokio::test]
async fn saved_days_that_end_in_the_middle_of_a_week_make_no_week_without_a_connection() {
    let (_dir, vault) = Dir::new("offline");
    // Until a Wednesday.
    let mut venue = Venue::new(days(1));
    assert_eq!(weeks(&venue, &vault, Some(0), 9).await.len(), 1);
    venue.down = true;
    assert_eq!(shown(&weeks(&venue, &vault, Some(0), 25).await), [(0, 106)]);
    venue.down = false;
    let all = weeks(&venue, &vault, Some(0), 25).await;
    assert_eq!(shown(&all), [(0, 106), (7, 113), (15, 120), (21, 127)]);
}

#[tokio::test]
async fn hours_ask_for_all_the_minutes_that_a_source_keeps() {
    let (_dir, vault) = Dir::new("minutes");
    let venue = Venue::new(Vec::new());
    let now = stockwise_venues::history::now_ns();
    let id = ko();
    let hours = frames::load(&venue, &vault, &id, TimeFrame::H1, (None, None), 0, &Silent);
    assert_eq!(hours.await.unwrap(), []);
    let asked = venue.asked.lock().unwrap().clone();
    let first = asked
        .iter()
        .filter(|(size, _)| size == "1m")
        .map(|(_, from)| *from);
    let days = (now - first.min().unwrap()) / DAY_NS;
    assert!((28..=30).contains(&days), "{days}");
    assert_eq!(
        vault.read_bars(&ko(), SegmentKind::Bars1m, 0, now).unwrap(),
        []
    );
}
