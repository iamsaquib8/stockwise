//! The source that gives daily US prices when Yahoo fails.

use crate::VenueError;
use crate::feeds::massive::{self, MassiveFeed};
use crate::feeds::venue_label;
use crate::history::{self, Note, Reporter, day_of, load_saved, session_date, with_lead};
use crate::sources::{failed, plain};
use chrono::NaiveDate;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;
use stockwise_types::{Bar, InstrumentId, Price};
use stockwise_vault::{SegmentKind, Vault, series_key};

/// Why nothing that has prices of Massive in it is kept outside its folder: its terms ask for all of them
/// to be deleted when a plan ends, and there is one place to delete.
pub const NOT_KEPT: &str =
    "because it has prices of Massive, which must be deleted when your plan there ends";

/// Tells of the wait for the request limit once something is really asked for.
struct Telling<'a> {
    inner: &'a dyn Reporter,
    feed: &'a MassiveFeed,
}

impl Reporter for Telling<'_> {
    fn note(&self, note: Note<'_>) {
        if let Note::Downloading { id, .. } = note
            && !self.feed.is_known(id)
        {
            let wait = self.feed.wait();
            if wait > Duration::from_secs(1) {
                self.inner.note(Note::Waiting { id, wait });
            }
        }
        self.inner.note(note);
    }

    fn hint(&self, id: &InstrumentId, error: &VenueError) -> String {
        self.inner.hint(id, error)
    }

    fn warn(&self, text: &str) {
        self.inner.warn(text);
    }
}

/// The failure of a source behind `error`. `None` for anything else, such as a file that cannot be read.
pub(crate) fn failure(error: &anyhow::Error) -> Option<&VenueError> {
    let found = error.chain().find_map(|e| e.downcast_ref::<VenueError>());
    found.filter(|e| failed(e))
}

/// Another source answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Instead {
    /// What was asked for.
    pub symbol: String,
    /// The source that answered, for machines.
    pub source: String,
    /// The one that failed.
    pub instead_of: String,
    /// Why it failed, for a reader.
    pub reason: String,
    /// The newest day it gave.
    pub last_day: String,
    /// Its first day, when nobody asked for one and it has no older ones.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starts: Option<String>,
}

impl Instead {
    /// What to tell the person.
    #[must_use]
    pub fn text(&self) -> String {
        let symbol = self.symbol.trim_start_matches("AUTO:");
        let source = venue_label(&self.source);
        let mut out = format!(
            "{}, so the daily prices of {symbol} are from {source}, up to {}. Its days can include trades \
             outside the regular session",
            self.reason, self.last_day
        );
        if let Some(day) = &self.starts {
            out.push_str(&format!(
                ". It has two years of prices here, so they start on {day}"
            ));
        }
        out
    }
}

/// The source of daily US prices for when Yahoo fails: Massive, with the user's own key. Its prices are
/// in a vault of their own, in the folder `massive` of the vault for the usual ones, so that no series
/// has prices of both, and they can be deleted when the user's plan ends.
#[derive(Debug)]
pub struct Backup {
    root: PathBuf,
    /// Opened at the first failure. `None` without a key.
    feed: OnceLock<Option<MassiveFeed>>,
    vault: OnceLock<Vault>,
    open: fn(&Path) -> Option<MassiveFeed>,
}

impl Backup {
    /// Beside the vault at `vault_root`. The keyring is only read when Yahoo has failed.
    #[must_use]
    pub fn new(vault_root: &Path) -> Self {
        Self {
            root: vault_root.join(massive::ID),
            feed: OnceLock::new(),
            vault: OnceLock::new(),
            open: |root| MassiveFeed::open(&crate::OsKeyring, root),
        }
    }

    /// With the key in `backend`, for tests.
    #[must_use]
    pub fn with_feed(vault_root: &Path, feed: Option<MassiveFeed>) -> Self {
        Self {
            feed: OnceLock::from(feed),
            ..Self::new(vault_root)
        }
    }

    /// Try the key: the newest day of AAPL that it gives, and its close.
    pub async fn check(&self) -> Result<(NaiveDate, Price), VenueError> {
        match self.feed.get_or_init(|| (self.open)(&self.root)) {
            Some(feed) => feed.check().await,
            None => Err(VenueError::AuthMissing(massive::ID.into())),
        }
    }

    /// Where the prices of `instead` are saved: here, or in `usual` when nothing took over.
    pub fn vault_of<'a>(&'a self, usual: &'a Vault, instead: bool) -> &'a Vault {
        self.vault.get().filter(|_| instead).unwrap_or(usual)
    }

    /// The daily bars of `id` for `range`, after `lead_ns` of earlier ones as far as there are any, all
    /// from this source. `None` when it cannot help: without a key silently, else a note says why.
    /// `saved` are the older bars of the usual source, which failed with `error`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn load(
        &self,
        error: &VenueError,
        saved: &[Bar],
        id: &InstrumentId,
        kind: SegmentKind,
        range: (Option<i64>, Option<i64>),
        lead_ns: i64,
        report: &dyn Reporter,
    ) -> Option<Vec<Bar>> {
        if kind != SegmentKind::Bars1d || massive::ticker(id).is_none() {
            return None;
        }
        let feed = self.feed.get_or_init(|| (self.open)(&self.root)).as_ref()?;
        match self.series(feed, saved, id, range, lead_ns, report).await {
            Ok(bars) => {
                let first = bars.first().map(|b| session_date(id, b.open_ts_ns));
                let instead = Instead {
                    symbol: id.to_string(),
                    source: massive::ID.into(),
                    instead_of: "yahoo".into(),
                    reason: plain(venue_label("yahoo"), error),
                    last_day: bars.last().map(|b| session_date(id, b.open_ts_ns))?,
                    starts: first.filter(|_| range.0.is_none() && saved.is_empty()),
                };
                report.note(Note::Instead {
                    id,
                    instead: &instead,
                });
                Some(bars)
            }
            Err(why) => {
                report.note(Note::NotInstead { id, why: &why });
                None
            }
        }
    }

    async fn series(
        &self,
        feed: &MassiveFeed,
        saved: &[Bar],
        id: &InstrumentId,
        (from, to): (Option<i64>, Option<i64>),
        lead_ns: i64,
        report: &dyn Reporter,
    ) -> Result<Vec<Bar>, String> {
        const KIND: SegmentKind = SegmentKind::Bars1d;
        let oldest = massive::oldest_ns(history::now_ns());
        // Never quietly a shorter period than the usual source would have given.
        let wanted = from.or_else(|| saved.first().map(|b| b.open_ts_ns));
        if wanted.is_some_and(|wanted| wanted < oldest) || to.is_some_and(|to| to < oldest) {
            return Err(format!(
                "Massive's free plan has the last two years only; `--from {}` or a later day would use it",
                day_of(oldest)
            ));
        }
        let from_ns = wanted.unwrap_or(oldest);
        let lead_ns = lead_ns.min(from_ns - oldest);
        let vault = match self.vault.get() {
            Some(vault) => vault,
            None => {
                let opened = Vault::open(&self.root).map_err(|e| format!("{e:#}"))?;
                self.vault.get_or_init(|| opened)
            }
        };
        let report = &Telling {
            inner: report,
            feed,
        };
        let words = |e: &anyhow::Error| match failure(e) {
            // Written here, about the key and the plan.
            Some(VenueError::Rejected { reason, .. }) => reason.clone(),
            Some(e) => plain(venue_label(massive::ID), e),
            None => format!("{e:#}"),
        };
        let (bars, failed) = load_saved(feed, vault, id, KIND, Some(from_ns), to, report)
            .await
            .map_err(|e| words(&e))?;
        if let Some(e) = failed {
            return Err(words(&e));
        }
        let Some(last) = bars.last() else {
            return Err("Massive has no daily prices of it for that time".into());
        };
        let day = |b: &Bar| series_key(KIND, b.open_ts_ns);
        if saved.last().is_some_and(|saved| day(saved) > day(last)) {
            return Err("the prices of Massive are older than the saved ones".into());
        }
        with_lead(feed, vault, id, KIND, (from, to), lead_ns, bars, report)
            .await
            .map_err(|e| words(&e))
    }
}
