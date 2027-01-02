//! The saved backtests, as `tested` lists them. Only read.

use crate::cli::report::short;
use std::collections::BTreeMap;
use stockwise_engine::{TestCurves, TestEntry, TestLog, different, settings_tried};

/// What `/backtests` is asked for: the numbers of one test or of two.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct Opened {
    pub first: Option<usize>,
    pub second: Option<usize>,
}

fn number(text: &str) -> Option<usize> {
    let digits = (1..=6).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit());
    digits
        .then(|| text.parse().ok())?
        .filter(|number| *number > 0)
}

impl Opened {
    /// From what follows the `?`. `None` unless it is `n=1` or `n=1&m=2`.
    pub(super) fn parse(query: &str) -> Option<Self> {
        let (first, second) = match query.split_once('&') {
            Some((first, second)) => (first, Some(second.strip_prefix("m=")?)),
            None => (query, None),
        };
        let first = number(first.strip_prefix("n=")?)?;
        let second = match second {
            Some(second) => Some(number(second)?),
            None => None,
        };
        if second == Some(first) {
            return None;
        }
        Some(Self {
            first: Some(first),
            second,
        })
    }

    pub(super) fn address(self) -> String {
        match (self.first, self.second) {
            (None, _) => "backtests".into(),
            (Some(n), None) => format!("backtests?n={n}"),
            (Some(n), Some(m)) => format!("backtests?n={n}&m={m}"),
        }
    }
}

/// One saved test.
#[derive(Debug, Clone)]
pub(super) struct Test {
    /// What addresses call it, from 1.
    pub number: usize,
    pub entry: TestEntry,
    /// How many settings were tried on its symbols in an overlapping period, its own included.
    pub tried: usize,
}

impl Test {
    /// Its symbols in a sentence.
    pub(super) fn on(&self) -> String {
        match &self.entry.symbols[..] {
            few @ ([_] | [_, _] | [_, _, _]) => {
                let names: Vec<String> = few.iter().map(|id| short(id)).collect();
                names.join(", ")
            }
            many => format!("{} symbols", many.len()),
        }
    }

    /// Without the kind of strategy, which its name mostly says.
    pub(super) fn settings(&self) -> &str {
        let all = &self.entry.settings;
        all.split_once(' ').map_or(all, |(_, rest)| rest)
    }
}

/// The numbers of the tests: the same one for the same test as long as this page runs.
#[derive(Debug, Default)]
pub(super) struct Numbers(BTreeMap<String, usize>);

impl Numbers {
    fn of(&mut self, entry: &TestEntry) -> usize {
        let next = self.0.len() + 1;
        *self.0.entry(entry.key()).or_insert(next)
    }

    /// Whether `number` was given to a test, which may be gone since.
    pub(super) fn knows(&self, number: usize) -> bool {
        (1..=self.0.len()).contains(&number)
    }
}

/// All saved tests, the newest first.
#[derive(Debug, Default)]
pub(super) struct Shelf {
    pub tests: Vec<Test>,
    pub different: usize,
    /// Lines that are damaged or from a newer version.
    pub unreadable: usize,
    /// The tests that are open, with their curves if they have any.
    pub open: Vec<(Test, Option<TestCurves>)>,
}

/// Read the tests in `log` and the curves of those that are `opened`.
pub(super) fn read(log: &TestLog, numbers: &mut Numbers, opened: Opened) -> std::io::Result<Shelf> {
    let saved = log.read()?;
    let tried = settings_tried(&saved.entries);
    let different = different(&saved.entries.iter().collect::<Vec<_>>());
    let mut tests: Vec<Test> = (saved.entries.into_iter().zip(tried))
        .map(|(entry, tried)| Test {
            number: numbers.of(&entry),
            entry,
            tried,
        })
        .collect();
    tests.reverse();
    let open = [opened.first, opened.second].into_iter().flatten();
    let open = open.filter_map(|number| {
        let test = tests.iter().find(|test| test.number == number)?;
        Some((test.clone(), log.curves(&test.entry)))
    });
    Ok(Shelf {
        open: open.collect(),
        tests,
        different,
        unreadable: saved.unreadable,
    })
}

impl Shelf {
    /// The tests line by line. Those that `backtest --grid` made in one go are one line.
    pub(super) fn lines(&self) -> Vec<&[Test]> {
        let together = |a: &Test, b: &Test| {
            let (a, b) = (&a.entry, &b.entry);
            a.command.is_some() && a.command == b.command && a.tested_at == b.tested_at
        };
        self.tests.chunk_by(together).collect()
    }
}
