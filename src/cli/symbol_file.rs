//! `--file`: the symbols of a command from a text file.

use crate::cli::error::bail_invalid;
use crate::cli::symbols;
use anyhow::{Context, Result};
use chrono::NaiveDate;
use std::path::Path;
use stockwise_types::InstrumentId;

/// The first line of a list that `screen check --out` wrote begins so. The day on which its symbols were chosen
/// follows.
pub const CHOSEN_ON: &str = "# stockwise screen of ";

/// The symbols of a text file, each with its line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolFile {
    /// Name without its folders, which are private.
    name: String,
    /// Line, counted from 1, and symbol.
    entries: Vec<(usize, InstrumentId)>,
    /// The day on which a screen chose the symbols.
    chosen_on: Option<NaiveDate>,
}

impl SymbolFile {
    /// Read `path`. Every symbol that cannot be used is in the error, with its line.
    pub fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read `{}`", path.display()))?;
        let name = path.file_name().unwrap_or(path.as_os_str());
        let name = name.to_string_lossy().into_owned();
        let mut entries: Vec<(usize, InstrumentId)> = Vec::new();
        let mut mistakes = Vec::new();
        // Some editors put a byte order mark at the start.
        let text = text.trim_start_matches('\u{feff}');
        let chosen_on = text
            .strip_prefix(CHOSEN_ON)
            .and_then(|rest| rest.lines().next()?.trim().parse().ok());
        for (n, line) in (1..).zip(text.lines()) {
            let symbols = line.split('#').next().unwrap_or_default();
            for typed in symbols.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                match symbols::parse(typed) {
                    Ok(id) => match entries.iter().find(|(_, known)| *known == id) {
                        Some((first, _)) => mistakes.push(format!(
                            "line {n}: `{typed}` is there twice, first in line {first}"
                        )),
                        None => entries.push((n, id)),
                    },
                    Err(e) if typed.contains(char::is_whitespace) => {
                        mistakes.push(format!("line {n}: {e:#}; separate symbols with commas"));
                    }
                    Err(e) => mistakes.push(format!("line {n}: {e:#}")),
                }
            }
        }
        match mistakes.len() {
            0 if entries.is_empty() => bail_invalid!("there are no symbols in `{name}`"),
            0 => Ok(Self {
                name,
                entries,
                chosen_on,
            }),
            1 => bail_invalid!("`{name}` has a mistake: {}", mistakes[0]),
            count => bail_invalid!("`{name}` has {count} mistakes: {}", mistakes.join("; ")),
        }
    }

    /// [`Self::read`] for an option that may not be given.
    pub fn given(path: Option<&Path>) -> Result<Option<Self>> {
        path.map(Self::read).transpose()
    }

    /// The symbols, in the order of the file.
    pub fn ids(&self) -> Vec<InstrumentId> {
        self.entries.iter().map(|(_, id)| id.clone()).collect()
    }

    /// The symbols for a command without a report that names the file, so a note does.
    pub fn announced(&self) -> Vec<String> {
        eprintln!("note: symbols: {}", self.label());
        self.ids().iter().map(ToString::to_string).collect()
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// What is wrong with a test on these symbols that begins on `first`, when a screen chose them later.
    pub fn chosen_later(&self, first: NaiveDate) -> Option<String> {
        let day = self.chosen_on.filter(|day| first < *day)?;
        Some(format!(
            "a screen chose the symbols of `{}` on {day} by their prices until then, and this test begins before. So \
             it looks good because of how they were chosen. To test the rule itself, use its file on the whole list",
            self.name
        ))
    }

    /// Where the symbols are from, for a reader.
    pub fn label(&self) -> String {
        format!("{} from `{}`", self.entries.len(), self.name)
    }

    /// `err`, with the line of the symbol that it names.
    pub fn locate(&self, err: anyhow::Error) -> anyhow::Error {
        match self.line_in(&format!("{err:#}")) {
            Some(line) => err.context(line),
            None => err,
        }
    }

    /// [`Self::locate`] for symbols that may not be from a file.
    pub fn locate_in(file: Option<&Self>, err: anyhow::Error) -> anyhow::Error {
        match file {
            Some(file) => file.locate(err),
            None => err,
        }
    }

    /// Where the symbols that `text` names stand, such as "line 3 of `list.txt`". Nothing when they are
    /// more than two, because then it is about the list.
    pub fn line_in(&self, text: &str) -> Option<String> {
        let in_symbol = |c: char| c.is_alphanumeric() || "^&-=._:".contains(c);
        // A symbol that is offered instead is not what the text is about.
        let (before, rest) = text.split_once("(did you mean ").unwrap_or((text, ""));
        let after = rest.split_once("?)").map_or("", |(_, after)| after);
        let words: Vec<&str> = [before, after]
            .into_iter()
            .flat_map(|part| part.split(|c| !in_symbol(c)))
            .map(|word| word.trim_end_matches(['.', ':']))
            .collect();
        let named = |id: &InstrumentId| {
            let full = id.to_string();
            words
                .iter()
                .any(|word| *word == full || *word == id.symbol())
        };
        let entries = self.entries.iter().filter(|(_, id)| named(id));
        let lines: Vec<usize> = entries.map(|(line, _)| *line).collect();
        let place = match lines[..] {
            [a, b] if a != b => format!("lines {a} and {b}"),
            [line] | [line, _] => format!("line {line}"),
            _ => return None,
        };
        Some(format!("{place} of `{}`", self.name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::error::json_error;
    use anyhow::anyhow;
    use stockwise_venues::VenueError;

    fn read(tag: &str, text: &str) -> Result<SymbolFile> {
        let dir = std::env::temp_dir();
        let dir = dir.join(format!("stockwise-list-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("list.txt");
        std::fs::write(&path, text).unwrap();
        let file = SymbolFile::read(&path);
        std::fs::remove_dir_all(&dir).unwrap();
        file
    }

    fn names(file: &SymbolFile) -> Vec<String> {
        file.ids().iter().map(ToString::to_string).collect()
    }

    fn refusal(tag: &str, text: &str) -> String {
        let err = read(tag, text).unwrap_err();
        assert!(json_error(&err).contains("\"invalid_input\""), "{err:#}");
        format!("{err:#}")
    }

    #[test]
    fn a_line_holds_one_symbol_or_several_with_commas() {
        let text = "\u{feff}# My list\r\nAAPL\r\n\r\n  INFY.NS, tcs.ns ,M&M.NS,  # three of them\n#SBIN.NS\nState Bank of India\n";
        let file = read("lines", text).unwrap();
        let expected = [
            "AUTO:AAPL",
            "AUTO:INFY.NS",
            "AUTO:TCS.NS",
            "AUTO:M&M.NS",
            "AUTO:SBIN.NS",
        ];
        assert_eq!(names(&file), expected);
        assert_eq!(file.label(), "5 from `list.txt`");
    }

    #[test]
    fn the_day_of_a_screen_is_read_also_after_a_byte_order_mark() {
        let text = "\u{feff}# stockwise screen of 2026-03-06\nAAPL\n";
        let file = read("mark", text).unwrap();
        assert_eq!(names(&file), ["AUTO:AAPL"]);
        let later = file.chosen_later("2026-03-05".parse().unwrap());
        assert!(later.unwrap().contains("on 2026-03-06"));
    }

    #[test]
    fn every_mistake_is_named_with_its_line() {
        let text = "INFY.NS\nNOPE:X:Y\n\nTCS.NS\nAAPL MSFT\nNSE:INFY, TCS.NS\n";
        let why = refusal("mistakes", text);
        assert!(why.starts_with("`list.txt` has 4 mistakes: "), "{why}");
        for part in [
            "line 2: invalid symbol `NOPE:X:Y`",
            "line 5: `AAPL MSFT` is not a name StockWise knows",
            "separate symbols with commas",
            "line 6: `NSE:INFY` is there twice, first in line 1",
            "line 6: `TCS.NS` is there twice, first in line 4",
        ] {
            assert!(why.contains(part), "{part} in {why}");
        }
        let why = refusal("one", "AAPL\nAAPL");
        assert_eq!(
            why,
            "`list.txt` has a mistake: line 2: `AAPL` is there twice, first in line 1"
        );
    }

    #[test]
    fn a_file_without_symbols_or_that_cannot_be_read_is_refused() {
        for text in ["", "\u{feff}", "# AAPL\n\n", " , ,\n"] {
            assert_eq!(refusal("empty", text), "there are no symbols in `list.txt`");
        }
        let err = SymbolFile::read(Path::new("no-such-list")).unwrap_err();
        let err = format!("{err:#}");
        assert!(err.starts_with("cannot read `no-such-list`: "), "{err}");
    }

    #[test]
    fn an_error_about_one_symbol_gets_its_line_and_keeps_its_code() {
        let file = read("locate", "INFY.NS\n\nINFY.BO, BAJAJ-AUTO.NS\n").unwrap();
        let located = |text: &str| format!("{:#}", file.locate(anyhow!("{text}")));
        assert_eq!(
            located("insufficient bars for backtest on AUTO:INFY.BO: got 2"),
            "line 3 of `list.txt`: insufficient bars for backtest on AUTO:INFY.BO: got 2"
        );
        assert_eq!(
            located("no instrument called `BAJAJ-AUTO.NS` was found."),
            "line 3 of `list.txt`: no instrument called `BAJAJ-AUTO.NS` was found."
        );
        assert_eq!(
            located("INFY.NS and INFY.BO differ"),
            "lines 1 and 3 of `list.txt`: INFY.NS and INFY.BO differ"
        );
        assert_eq!(
            located("INFY.BO and BAJAJ-AUTO.NS differ"),
            "line 3 of `list.txt`: INFY.BO and BAJAJ-AUTO.NS differ"
        );
        // A match that is offered is not what is wrong.
        assert_eq!(
            located("no instrument called `INFY.BO` was found (did you mean INFY.NS (Infosys)?)"),
            "line 3 of `list.txt`: no instrument called `INFY.BO` was found (did you mean INFY.NS \
             (Infosys)?)"
        );
        for unchanged in [
            "nothing about a symbol",
            // Neither is the symbol of a line.
            "no prices for AUTO:XINFY.NS",
        ] {
            assert_eq!(located(unchanged), unchanged);
        }
        let err = anyhow::Error::new(VenueError::NotFound("gone".into())).context("INFY.NS");
        assert!(json_error(&file.locate(err)).contains("\"not_found\""));
    }
}
