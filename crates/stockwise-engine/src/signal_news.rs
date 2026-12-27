//! What to tell the user about changed signals, and who was told. It is kept in the file of the
//! signal log, so that a message that did not go out is sent later, and one that did is not sent again.

use crate::error::EngineError;
use crate::signal::Answer;
use crate::signal_log::{LogEntry, SignalLog, answer, read};
use chrono::NaiveDate;
use rusqlite::{Transaction, TransactionBehavior, params};
use stockwise_types::InstrumentId;

/// One line for each target. `told_ns` is set once the target has taken it. `claimed_ns` keeps a
/// second program from sending it at the same time.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS news (
    id            INTEGER PRIMARY KEY,
    target        TEXT NOT NULL,
    strategy      TEXT NOT NULL,
    settings      TEXT NOT NULL,
    settings_hash TEXT NOT NULL,
    instrument    TEXT NOT NULL,
    answer        TEXT NOT NULL,
    reason        TEXT,
    day           TEXT NOT NULL,
    since         TEXT,
    queued_ns     INTEGER NOT NULL,
    claimed_ns    INTEGER,
    told_ns       INTEGER,
    UNIQUE (target, settings_hash, instrument, answer, day)
);
";

/// A program that sends for longer than this was stopped, so another one may send its messages.
pub(crate) const CLAIM_NS: i64 = 3 * 60 * 1_000_000_000;

/// Something to tell about one share.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct News {
    pub strategy: String,
    pub settings: String,
    pub settings_hash: String,
    pub instrument: InstrumentId,
    /// ENTER or EXIT when the rule changed to it. HOLD or OUT when it bought or sold between two
    /// checks. NO ANSWER when nothing is known.
    pub answer: Answer,
    /// The trading day. For NO ANSWER that of the last saved signal, so that it is told once until
    /// there is an answer again.
    pub day: Option<NaiveDate>,
    /// As in [`LogEntry::since`].
    pub since: Option<NaiveDate>,
}

/// [`News`] that waits to be sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Queued {
    pub id: i64,
    /// When it was found.
    pub queued_ns: i64,
    pub news: News,
}

/// Whether the rule changed from `before`, the signal saved before, to `now` in a way to tell.
#[must_use]
pub fn is_news(before: Option<&LogEntry>, now: &LogEntry) -> bool {
    let Some(before) = before else {
        return matches!(now.answer, Answer::Enter | Answer::Exit);
    };
    let traded_since = now.since > Some(before.day);
    match now.answer {
        // One that waits for days, because too little is traded, is still the same signal.
        Answer::Enter | Answer::Exit => (&before.answer, before.since) != (&now.answer, now.since),
        // After an ENTER that was seen, the purchase is no news.
        Answer::Hold => traded_since && before.answer != Answer::Enter,
        Answer::Out => traded_since && before.answer != Answer::Exit,
        Answer::NoAnswer(_) => false,
    }
}

fn text(day: Option<NaiveDate>) -> String {
    // SQLite counts two NULL as different, and the same thing would be told twice.
    day.map_or_else(String::new, |day| day.to_string())
}

impl SignalLog {
    /// Keep `news` for each of `targets` until it is told. What was queued before stays as it is.
    pub fn queue(&self, news: &[News], targets: &[&str], now_ns: i64) -> Result<(), EngineError> {
        self.conn.execute_batch(SCHEMA)?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        for one in news {
            let reason = match &one.answer {
                Answer::NoAnswer(reason) => Some(reason),
                _ => None,
            };
            for target in targets {
                tx.execute(
                    "INSERT INTO news (target, strategy, settings, settings_hash, instrument,
                        answer, reason, day, since, queued_ns)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                     ON CONFLICT (target, settings_hash, instrument, answer, day) DO NOTHING",
                    params![
                        target,
                        one.strategy,
                        one.settings,
                        one.settings_hash,
                        one.instrument.canonical().to_string(),
                        one.answer.key(),
                        reason,
                        text(one.day),
                        one.since.map(|day| day.to_string()),
                        now_ns,
                    ],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// What `target` was not told yet, oldest first. It is this program's to send: no other one gets it
    /// until [`Self::settle`], or for some minutes when this one is stopped.
    ///
    /// `clock` is read only when no other program can claim. A time from before this one had to wait would be
    /// earlier than a claim made meanwhile.
    pub fn claim(&self, target: &str, clock: impl Fn() -> i64) -> Result<Vec<Queued>, EngineError> {
        self.conn.execute_batch(SCHEMA)?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let now_ns = clock();
        // A claim from far in the future is from before the clock was set back. One of the next minutes counts:
        // the clock can have been corrected by a little in between.
        let free = "target = ?1 AND told_ns IS NULL
                    AND (claimed_ns IS NULL OR claimed_ns NOT BETWEEN ?2 AND ?3)";
        let (from_ns, to_ns) = (
            now_ns.saturating_sub(CLAIM_NS),
            now_ns.saturating_add(CLAIM_NS),
        );
        let mut queued = Vec::new();
        {
            let mut query = tx.prepare(&format!(
                "SELECT id, strategy, settings, settings_hash, instrument, answer, reason, day, since,
                    queued_ns
                 FROM news WHERE {free} ORDER BY id"
            ))?;
            let mut rows = query.query(params![target, from_ns, to_ns])?;
            while let Some(row) = rows.next()? {
                let text = |column| row.get::<_, String>(column);
                let reason: Option<String> = row.get(6)?;
                let day = Some(text(7)?).filter(|day| !day.is_empty());
                let since: Option<String> = row.get(8)?;
                queued.push(Queued {
                    id: row.get(0)?,
                    queued_ns: row.get(9)?,
                    news: News {
                        strategy: text(1)?,
                        settings: text(2)?,
                        settings_hash: text(3)?,
                        instrument: read(&text(4)?)?,
                        answer: match reason {
                            Some(reason) => Answer::NoAnswer(reason),
                            None => answer(&text(5)?)?,
                        },
                        day: day.as_deref().map(read).transpose()?,
                        since: since.as_deref().map(read).transpose()?,
                    },
                });
            }
        }
        tx.execute(
            &format!("UPDATE news SET claimed_ns = ?4 WHERE {free}"),
            params![target, from_ns, to_ns, now_ns],
        )?;
        tx.commit()?;
        Ok(queued)
    }

    /// Say what became of claimed lines: `told_ns` is when the target took them, or `None` when it did
    /// not, and then they wait for the next start.
    pub fn settle(&self, ids: &[i64], told_ns: Option<i64>) -> Result<(), EngineError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        for id in ids {
            tx.execute(
                "UPDATE news SET told_ns = ?2, claimed_ns = NULL WHERE id = ?1",
                params![id, told_ns],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::time::Duration;

    const SECOND: i64 = 1_000_000_000;
    const NOW: i64 = 1_772_712_000 * SECOND;

    struct Folder(PathBuf);

    impl Folder {
        fn new(tag: &str) -> Self {
            let name = format!("stockwise-news-{tag}-{}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn log(&self) -> SignalLog {
            SignalLog::open(&self.0.join("signals.db")).unwrap()
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn march(day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 3, day).unwrap()
    }

    fn entry(day: u32, answer: Answer, since: Option<u32>) -> LogEntry {
        LogEntry {
            made_at_ns: NOW,
            day: march(day),
            since: since.map(march),
            instrument: "INFY.NS".parse().unwrap(),
            currency: "INR".parse().unwrap(),
            answer,
            close: dec!(100),
            official_close: true,
            source: "yahoo".into(),
            strategy: "quick".into(),
            settings: "sma_cross fast=2 slow=3".into(),
            settings_hash: "abc".into(),
            version: "0.9.0".into(),
        }
    }

    fn news(symbol: &str, day: u32, answer: Answer) -> News {
        News {
            strategy: "quick".into(),
            settings: "sma_cross fast=2 slow=3".into(),
            settings_hash: "abc".into(),
            instrument: symbol.parse().unwrap(),
            answer,
            day: Some(march(day)),
            since: Some(march(day)),
        }
    }

    #[test]
    fn a_change_is_news_and_the_same_signal_is_not() {
        use Answer::{Enter, Exit, Hold, Out};
        let e = entry;
        for (before, now, want) in [
            // The first check of a share.
            (None, e(5, Enter, Some(5)), true),
            (None, e(5, Exit, Some(3)), true),
            (None, e(5, Hold, Some(2)), false),
            (None, e(5, Out, None), false),
            // The usual course.
            (Some(e(4, Out, None)), e(5, Enter, Some(5)), true),
            (Some(e(4, Enter, Some(4))), e(5, Hold, Some(5)), false),
            (Some(e(4, Hold, Some(2))), e(5, Hold, Some(2)), false),
            (Some(e(4, Hold, Some(2))), e(5, Exit, Some(5)), true),
            (Some(e(4, Exit, Some(4))), e(5, Out, Some(5)), false),
            (Some(e(4, Out, Some(2))), e(5, Out, Some(2)), false),
            // An order that waits, and a new one after days without a check.
            (Some(e(4, Exit, Some(4))), e(5, Exit, Some(4)), false),
            (Some(e(3, Enter, Some(3))), e(9, Enter, Some(9)), true),
            // Bought or sold on a day without a check.
            (Some(e(3, Out, Some(2))), e(9, Hold, Some(5)), true),
            (Some(e(3, Hold, Some(2))), e(9, Out, Some(5)), true),
            (Some(e(3, Hold, Some(2))), e(9, Hold, Some(8)), true),
            (Some(e(3, Out, None)), e(9, Out, Some(8)), true),
            // A buy that never filled was no trade.
            (Some(e(4, Enter, Some(4))), e(5, Out, Some(2)), false),
        ] {
            let what = format!("{before:?} {now:?}");
            assert_eq!(is_news(before.as_ref(), &now), want, "{what}");
        }
    }

    #[test]
    fn what_was_told_is_never_queued_again() {
        let folder = Folder::new("once");
        let log = folder.log();
        let enter = news("INFY.NS", 5, Answer::Enter);
        let mut no_answer = news("SBIN.NS", 4, Answer::NoAnswer("no price".into()));
        (no_answer.day, no_answer.since) = (None, None);
        let both = [enter.clone(), no_answer.clone()];
        log.queue(&both, &["slack"], NOW).unwrap();
        let claimed = log.claim("slack", || NOW).unwrap();
        let told: Vec<News> = claimed.iter().map(|q| q.news.clone()).collect();
        assert_eq!(told, both);
        let ids: Vec<i64> = claimed.iter().map(|q| q.id).collect();
        log.settle(&ids, Some(NOW)).unwrap();

        // Another start of the same day, also under another name of the share and by another program.
        let mut again = both.clone();
        again[0].instrument = "NSE:INFY".parse().unwrap();
        let other = folder.log();
        other.queue(&again, &["slack"], NOW + SECOND).unwrap();
        assert_eq!(other.claim("slack", || NOW + SECOND).unwrap(), []);
        // The next change of the share is news.
        let exit = news("INFY.NS", 9, Answer::Exit);
        other
            .queue(std::slice::from_ref(&exit), &["slack"], NOW)
            .unwrap();
        assert_eq!(other.claim("slack", || NOW).unwrap()[0].news, exit);
    }

    #[test]
    fn what_did_not_go_out_waits_for_its_own_target() {
        let folder = Folder::new("failed");
        let log = folder.log();
        let enter = [news("INFY.NS", 5, Answer::Enter)];
        log.queue(&enter, &["slack", "telegram"], NOW).unwrap();
        let ids = |target: &str, ns| -> Vec<i64> {
            log.claim(target, || ns)
                .unwrap()
                .iter()
                .map(|q| q.id)
                .collect()
        };
        log.settle(&ids("slack", NOW), Some(NOW)).unwrap();
        log.settle(&ids("telegram", NOW), None).unwrap();
        assert_eq!(ids("slack", NOW + SECOND), [] as [i64; 0]);
        assert_eq!(ids("telegram", NOW + SECOND).len(), 1);
    }

    #[test]
    fn two_programs_do_not_send_the_same() {
        let folder = Folder::new("claim");
        let (one, two) = (folder.log(), folder.log());
        one.queue(&[news("INFY.NS", 5, Answer::Enter)], &["slack"], NOW)
            .unwrap();
        assert_eq!(one.claim("slack", || NOW).unwrap().len(), 1);
        assert_eq!(two.claim("slack", || NOW + SECOND).unwrap(), []);
        // The first one was stopped before it could say what became of it.
        assert_eq!(
            two.claim("slack", || NOW + CLAIM_NS + SECOND)
                .unwrap()
                .len(),
            1
        );
        // The clock was corrected by a little, and then set back by more than a claim lasts.
        assert_eq!(one.claim("slack", || NOW + SECOND).unwrap(), []);
        assert_eq!(one.claim("slack", || NOW - SECOND).unwrap().len(), 1);
    }

    #[test]
    fn a_claim_made_while_a_program_waits_for_its_turn_counts() {
        let folder = Folder::new("waits");
        let one = folder.log();
        one.queue(&[news("INFY.NS", 5, Answer::Enter)], &["slack"], NOW)
            .unwrap();
        let time = AtomicI64::new(NOW);
        // More than the clock can be off, so that only the time after the wait is right.
        let later = NOW + 2 * CLAIM_NS;
        std::thread::scope(|scope| {
            let tx = Transaction::new_unchecked(&one.conn, TransactionBehavior::Immediate).unwrap();
            let waits = scope.spawn(|| {
                let two = folder.log();
                two.claim("slack", || time.load(Ordering::SeqCst)).unwrap()
            });
            std::thread::sleep(Duration::from_millis(300));
            tx.execute("UPDATE news SET claimed_ns = ?1", [later])
                .unwrap();
            time.store(later + 1, Ordering::SeqCst);
            tx.commit().unwrap();
            assert_eq!(waits.join().unwrap(), []);
        });
    }

    #[test]
    fn the_signals_stay_as_they_are() {
        let folder = Folder::new("beside");
        let log = folder.log();
        let saved = entry(5, Answer::Enter, Some(5));
        log.add(&saved).unwrap();
        log.queue(&[news("INFY.NS", 5, Answer::Enter)], &["slack"], NOW)
            .unwrap();
        // A version that knows nothing of the new table reads the file as before.
        assert_eq!(folder.log().entries().unwrap(), [saved]);
        assert!(log.conn.execute("DELETE FROM signals", []).is_err());
    }
}
