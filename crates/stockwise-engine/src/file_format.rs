//! `format_version`, the number that strategy files and `stockwise.toml` may carry.
//!
//! A file without it is read as before. The number is looked for before the rest of the file is
//! read: a newer file can have settings that this version would call unknown, and the user has to
//! hear that StockWise is too old, not that the file is wrong.

use serde::de::{Deserializer, Error};
use serde::{Deserialize, Serialize};

/// Newest format of strategy files that this version reads.
pub const STRATEGY_FILE_FORMAT: i64 = 1;

/// Newest format of `stockwise.toml` that this version reads.
pub const SETTINGS_FILE_FORMAT: i64 = 1;

/// The `format_version` of a file, `1` to `NEWEST`. It says how to read a file, not what the file
/// says, so two of them are always equal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct FormatVersion<const NEWEST: i64>;

impl<'de, const NEWEST: i64> Deserialize<'de> for FormatVersion<NEWEST> {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        let found = i64::deserialize(from)?;
        if (1..=NEWEST).contains(&found) {
            Ok(Self)
        } else {
            Err(D::Error::custom(format!(
                "format_version is {found}, but this version of StockWise reads 1 to {NEWEST}"
            )))
        }
    }
}

/// The `format_version` of the TOML file `text`, if it is newer than `newest`.
#[must_use]
pub fn newer_format(text: &str, newest: i64) -> Option<i64> {
    #[derive(Deserialize)]
    struct Head {
        format_version: Option<i64>,
    }
    // What cannot be read here is explained by whoever reads the whole file.
    let head: Head = toml::from_str(text).ok()?;
    head.format_version.filter(|found| *found > newest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EngineError, TomlStrategySpec, parse_toml_strategy};

    const FILE: &str = "name = 'a'\nkind = 'sma_cross'\norder_qty = '1'\n";

    fn why(text: &str) -> String {
        parse_toml_strategy(text).err().unwrap().to_string()
    }

    #[test]
    fn a_file_means_the_same_with_and_without_its_number() {
        let with = TomlStrategySpec::from_toml(&format!("format_version = 1\n{FILE}")).unwrap();
        let without = TomlStrategySpec::from_toml(FILE).unwrap();
        assert_eq!(with, without);
        assert_eq!(with.signal_settings(), without.signal_settings());
        assert!(with.build().is_ok());
    }

    #[test]
    fn a_newer_file_is_refused_for_its_number_and_not_for_what_is_new_in_it() {
        for text in [
            format!("format_version = 2\n{FILE}"),
            format!("{FILE}brand_new = [1]\nformat_version = 2"),
            "format_version = 2\nkind = 'unheard_of'".to_string(),
        ] {
            let err = parse_toml_strategy(&text).err().unwrap();
            assert!(
                matches!(
                    err,
                    EngineError::NewerStrategyFile {
                        found: 2,
                        supported: 1,
                        ..
                    }
                ),
                "{err}"
            );
            assert!(err.to_string().contains("update stockwise"), "{err}");
        }
    }

    #[test]
    fn a_number_that_is_none_is_refused() {
        for wrong in ["0", "-1"] {
            let said = why(&format!("format_version = {wrong}\n{FILE}"));
            assert!(said.contains("reads 1 to 1"), "{said}");
        }
        let said = why(&format!("format_version = '1'\n{FILE}"));
        assert!(said.contains("format_version"), "{said}");
    }

    #[test]
    fn a_number_inside_a_table_is_not_the_one_of_the_file() {
        assert_eq!(newer_format("[risk]\nformat_version = 9", 1), None);
        assert_eq!(newer_format("format_version = 9\n[risk]", 1), Some(9));
        assert_eq!(newer_format("this is not toml", 1), None);
    }
}
