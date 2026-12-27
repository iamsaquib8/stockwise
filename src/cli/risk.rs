//! The `[risk]` limits as the settings file has them now, for programs that keep running.

use super::account;
use super::config::{ConfigError, WorkspaceConfig};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use stockwise_types::RiskLimits;
use stockwise_venues::risk::LiveRisk;

/// A looser limit counts once the file has been left alone for this long: an editor can be in the
/// middle of writing it, and half a file looks like one with fewer limits.
const SETTLED: Duration = Duration::from_secs(1);

/// Where a running program reads its limits from.
pub struct RiskSource {
    /// `--config`, made absolute.
    explicit: Option<PathBuf>,
    /// Limits given on the command line. The file can only make them stricter.
    command_line: Option<RiskLimits>,
    last: Mutex<LastRead>,
}

/// What the last good read found.
#[derive(Default)]
struct LastRead {
    /// Once this file is gone the limits are unknown, not the defaults.
    path: Option<PathBuf>,
    /// What the file says about limits, by name. The same goes for each of these.
    said: BTreeSet<String>,
    limits: Option<RiskLimits>,
    /// A text with looser limits, and since when it has been there.
    looser: Option<(String, Instant)>,
}

/// The limits of `cfg` for a program that keeps running and reads them from its file again.
pub(super) fn live(cfg: &WorkspaceConfig, explicit: Option<&Path>) -> LiveRisk {
    let source = RiskSource::new(explicit, None).starting_from(cfg.risk);
    LiveRisk::new(cfg.risk, Arc::new(move || source.current()))
}

impl RiskSource {
    /// Call this when the program loads its settings.
    pub fn new(explicit: Option<&Path>, command_line: Option<RiskLimits>) -> Self {
        let explicit = explicit.map(|p| std::path::absolute(p).unwrap_or_else(|_| p.into()));
        let path = WorkspaceConfig::path_in_use(explicit.as_deref());
        let mut last = LastRead {
            path: path.ok().flatten(),
            ..LastRead::default()
        };
        if let Some(path) = &last.path
            && let Ok((_, said, limits)) = read(path)
        {
            last.said = said;
            last.limits = Some(limits);
        }
        let source = Self {
            last: Mutex::new(last),
            explicit,
            command_line,
        };
        match command_line {
            Some(given) => source.starting_from(given),
            None => source,
        }
    }

    /// The program was started with `limits`: looser ones have to stay in the file for a moment.
    #[must_use]
    pub fn starting_from(mut self, limits: RiskLimits) -> Self {
        let last = self.last.get_mut().unwrap_or_else(|e| e.into_inner());
        last.limits = Some(last.limits.map_or(limits, |l| stricter(&l, &limits)));
        self
    }

    /// Read the limits again. After an error, only orders that reduce a position may pass.
    ///
    /// Stricter limits count at once. Looser ones wait until the file has settled.
    pub fn current(&self) -> Result<RiskLimits, String> {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        let found = WorkspaceConfig::path_in_use(self.explicit.as_deref())
            .map_err(|e| format!("the settings file cannot be found: {e}"))?;
        if let Some(last) = last.path.as_deref()
            && found.as_deref() != Some(last)
            && std::fs::symlink_metadata(last).is_err()
        {
            return Err(format!(
                "the settings file {} is gone; put it back, or restart this program to go on without it",
                name(last)
            ));
        }
        let (text, said, mut limits) = match &found {
            Some(path) => read(path).map_err(|e| {
                format!(
                    "the settings file {} cannot be used: {}",
                    name(path),
                    in_short(&e)
                )
            })?,
            None => (
                String::new(),
                BTreeSet::new(),
                WorkspaceConfig::default().risk,
            ),
        };
        if let Some(gone) = last.said.difference(&said).next() {
            return Err(format!(
                "{gone} is gone from the settings file; put it back, or restart this program to go on without it"
            ));
        }
        if let Some(given) = &self.command_line {
            limits = stricter(&limits, given);
        }
        let held = last.limits.map_or(limits, |held| stricter(&limits, &held));
        if held == limits {
            last.looser = None;
        } else if let Some(path) = &found {
            let since = match last.looser.take() {
                Some((before, since)) if before == text => since,
                _ => Instant::now(),
            };
            if settled(path, &text, since) {
                last.looser = None;
            } else {
                last.looser = Some((text, since));
                limits = held;
            }
        }
        last.path = found;
        last.said = said;
        last.limits = Some(limits);
        Ok(limits)
    }
}

/// The text of the settings file, the names of the limits it sets, and all limits.
fn read(path: &Path) -> Result<(String, BTreeSet<String>, RiskLimits), ConfigError> {
    read_for(path, account::current().name.as_deref())
}

/// [`read`] for the paper account `account`.
fn read_for(
    path: &Path,
    account: Option<&str>,
) -> Result<(String, BTreeSet<String>, RiskLimits), ConfigError> {
    let text = std::fs::read_to_string(path)?;
    let limits = WorkspaceConfig::load_from_str(&text)?
        .in_account(account)
        .risk;
    let said = said_in(&toml::from_str(&text)?, account);
    Ok((text, said, limits))
}

/// The names of the limits that the settings set for `account`.
fn said_in(settings: &toml::Table, account: Option<&str>) -> BTreeSet<String> {
    let mut said = BTreeSet::new();
    let mut read = |table: Option<&toml::Value>, name: &str| {
        if let Some(risk) = table.and_then(toml::Value::as_table) {
            said.insert(name.to_string());
            said.extend(risk.keys().map(|key| format!("`{key}` in {name}")));
        }
    };
    read(settings.get("risk"), "[risk]");
    if let Some(account) = account {
        let own = settings.get("accounts").and_then(|all| all.get(account));
        read(
            own.and_then(|own| own.get("risk")),
            &format!("[accounts.{account}.risk]"),
        );
    }
    said
}

/// Whether nobody has written to the file for a moment and it still says `text`, seen `since`.
fn settled(path: &Path, text: &str, since: Instant) -> bool {
    let quiet = || {
        let modified = std::fs::metadata(path).and_then(|m| m.modified());
        match modified.map(|at| at.elapsed()) {
            Ok(Ok(age)) => age >= SETTLED,
            // The file's date is in the future, or there is none.
            _ => since.elapsed() >= SETTLED,
        }
    };
    quiet() && std::fs::read_to_string(path).is_ok_and(|again| again == text) && quiet()
}

/// The file's name without its folders, which can name the user: AI apps read these messages.
fn name(path: &Path) -> std::path::Display<'_> {
    Path::new(path.file_name().unwrap_or_default()).display()
}

/// The message without the lines of the file that the parser quotes.
fn in_short(error: &ConfigError) -> String {
    match error {
        ConfigError::Toml(e) => {
            let full = e.to_string();
            let place = full.lines().next().unwrap_or_default();
            format!("{place}: {}", e.message())
        }
        other => other.to_string(),
    }
}

fn stricter(a: &RiskLimits, b: &RiskLimits) -> RiskLimits {
    RiskLimits {
        max_order_notional: a.max_order_notional.min(b.max_order_notional),
        max_position_weight_pct: a.max_position_weight_pct.min(b.max_position_weight_pct),
        max_daily_loss: a.max_daily_loss.min(b.max_daily_loss),
        kill_switch_armed: a.kill_switch_armed || b.kill_switch_armed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    /// So that a limit of an account which is gone from the file is missed as one under `[risk]` is.
    #[test]
    fn the_limits_of_an_account_are_read_with_the_common_ones() {
        let file =
            std::env::temp_dir().join(format!("stockwise-risk-own-{}.toml", std::process::id()));
        let text =
            "[risk]\nmax_daily_loss = \"900\"\n[accounts.a.risk]\nmax_order_notional = \"70\"\n";
        std::fs::write(&file, text).unwrap();
        let (_, said, limits) = read_for(&file, None).unwrap();
        assert_eq!(said.len(), 2, "{said:?}");
        assert_eq!(limits.max_daily_loss, dec!(900));
        assert_ne!(limits.max_order_notional, dec!(70));
        let (_, said, limits) = read_for(&file, Some("a")).unwrap();
        assert!(
            said.contains("`max_order_notional` in [accounts.a.risk]"),
            "{said:?}"
        );
        assert!(said.contains("`max_daily_loss` in [risk]"), "{said:?}");
        assert_eq!(limits.max_daily_loss, dec!(900));
        assert_eq!(limits.max_order_notional, dec!(70));
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn a_change_of_the_file_counts_at_once_and_a_broken_file_is_an_error() {
        let dir = std::env::temp_dir().join(format!("stockwise-risk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("stockwise.toml");
        let write = |text: &str| std::fs::write(&file, text).unwrap();
        write("[risk]\nmax_order_notional = \"500\"\n");
        let given = RiskLimits {
            max_order_notional: dec!(1000),
            max_position_weight_pct: dec!(10),
            ..WorkspaceConfig::default().risk
        };
        let source = RiskSource::new(Some(&file), Some(given));
        let limits = source.current().unwrap();
        assert_eq!(limits.max_order_notional, dec!(500));
        assert_eq!(limits.max_position_weight_pct, dec!(10));
        assert!(!limits.kill_switch_armed);

        write("[risk]\nmax_order_notional = \"9000\"\nkill_switch_armed = true\n");
        let limits = source.current().unwrap();
        assert_eq!(limits.max_order_notional, dec!(500), "just written");
        assert!(limits.kill_switch_armed, "stricter counts at once");
        let earlier = std::time::SystemTime::now() - 2 * SETTLED;
        let opened = std::fs::File::options().write(true).open(&file).unwrap();
        opened.set_modified(earlier).unwrap();
        let limits = source.current().unwrap();
        assert_eq!(limits.max_order_notional, dec!(1000));

        write("note = \"private text\"\n[risk\n");
        let err = source.current().unwrap_err();
        assert!(
            err.contains("stockwise.toml") && err.contains("line "),
            "{err}"
        );
        assert!(!err.contains("private text"), "{err}");
        let folder = dir.to_str().unwrap();
        assert!(!err.contains(folder), "AI apps read this: {err}");
        std::fs::remove_file(&file).unwrap();
        let err = source.current().unwrap_err();
        assert!(err.contains("stockwise.toml cannot be used"), "{err}");
        assert!(!err.contains(folder), "AI apps read this: {err}");
        write("");
        let err = source.current().unwrap_err();
        assert!(err.starts_with("[risk] is gone from"), "{err}");
        write("[risk]\nmax_order_notional = \"9000\"\n");
        let err = source.current().unwrap_err();
        assert!(
            err.starts_with("`kill_switch_armed` in [risk] is gone"),
            "{err}"
        );
        write("[risk]\nmax_order_notional = \"9\"\nkill_switch_armed = false\n");
        let limits = source.current().unwrap();
        assert_eq!(limits.max_order_notional, dec!(9));
        assert!(limits.kill_switch_armed, "not off yet");
        // A date in the future does not hold it for ever.
        let later = std::time::SystemTime::now() + 3600 * SETTLED;
        let opened = std::fs::File::options().write(true).open(&file).unwrap();
        opened.set_modified(later).unwrap();
        assert!(source.current().unwrap().kill_switch_armed);
        std::thread::sleep(SETTLED);
        assert!(!source.current().unwrap().kill_switch_armed);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_that_is_being_written_never_loosens_the_limits() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = std::env::temp_dir().join(format!("stockwise-race-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("stockwise.toml");
        let filler: String = (0..200).map(|i| format!("# note {i}\n")).collect();
        let text = format!(
            "refresh_ms = 1000\n{filler}[risk]\nmax_order_notional = \"5\"\nkill_switch_armed = true\n"
        );
        std::fs::write(&file, &text).unwrap();
        let source = RiskSource::new(Some(&file), None);
        let stop = AtomicBool::new(false);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    std::fs::write(&file, &text).unwrap();
                    std::thread::sleep(Duration::from_micros(200));
                }
            });
            let looser = (0..5000).filter(|_| {
                let limits = source.current();
                limits.is_ok_and(|l| !l.kill_switch_armed || l.max_order_notional != dec!(5))
            });
            let looser = looser.count();
            stop.store(true, Ordering::Relaxed);
            assert_eq!(looser, 0);
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
