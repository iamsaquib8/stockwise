//! Where StockWise saves things. No other place in the workspace chooses a folder.
//!
//! Without a setting these are the usual folders of the operating system. With `STOCKWISE_DATA_DIR`
//! or `--data-dir` everything goes into that one folder, and nothing falls back to the usual ones.

use crate::private_fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The environment variable that names one folder for everything. Not `STOCKWISE_HOME`: until 0.8.2
/// that was a folder with other files in it.
pub const VARIABLE: &str = "STOCKWISE_DATA_DIR";

/// The option that does the same.
pub const OPTION: &str = "--data-dir";

/// Who named the folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetBy {
    Option,
    Variable,
}

impl SetBy {
    /// As the user typed it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Option => OPTION,
            Self::Variable => VARIABLE,
        }
    }
}

/// Why the folder that was named cannot be used.
#[derive(Debug, thiserror::Error)]
pub enum FolderError {
    /// It would be another folder in each place a command runs in, or is empty by mistake.
    #[error(
        "{} needs the full path of a folder, such as /home/you/stockwise-test, got `{}`",
        .set_by.name(), .path.display()
    )]
    NotAFullPath { set_by: SetBy, path: PathBuf },
    /// Nothing can be saved there.
    #[error("cannot save anything in {}, the folder that {} names", .path.display(), .set_by.name())]
    NotWritable {
        set_by: SetBy,
        path: PathBuf,
        source: io::Error,
    },
}

static CHOSEN: OnceLock<Option<(SetBy, PathBuf)>> = OnceLock::new();

/// The one folder for everything, if there is a setting. As it was given: see [`choose`].
#[must_use]
pub fn chosen() -> Option<(SetBy, &'static Path)> {
    let chosen = CHOSEN.get_or_init(|| from_variable(std::env::var_os(VARIABLE)));
    chosen.as_ref().map(|(by, path)| (*by, path.as_path()))
}

/// An empty value counts: it is most often a script that names a variable of its own wrongly.
fn from_variable(value: Option<std::ffi::OsString>) -> Option<(SetBy, PathBuf)> {
    value.map(|value| (SetBy::Variable, value.into()))
}

/// Settle for this process where things are saved, before anything asks. `option` comes before the
/// environment. A folder that was named is created if needed, and has to be writable. Returns
/// whether it is new.
pub fn choose(option: Option<&Path>) -> Result<bool, FolderError> {
    if let Some(path) = option {
        let _ = CHOSEN.set(Some((SetBy::Option, path.to_path_buf())));
    }
    chosen().map_or(Ok(false), |(set_by, path)| prepare(set_by, path))
}

fn prepare(set_by: SetBy, path: &Path) -> Result<bool, FolderError> {
    let owned = || path.to_path_buf();
    if !path.is_absolute() {
        return Err(FolderError::NotAFullPath {
            set_by,
            path: owned(),
        });
    }
    let is_new = !path.exists();
    let probe = path.join(format!(".write-check-{}", std::process::id()));
    private_fs::create_dir_all(path)
        .and_then(|()| private_fs::write(&probe, b""))
        .and_then(|()| std::fs::remove_file(&probe))
        .map_err(|source| FolderError::NotWritable {
            set_by,
            path: owned(),
            source,
        })?;
    Ok(is_new)
}

/// The paper account, saved prices, broker lists, runs and reports.
#[must_use]
pub fn data_dir() -> PathBuf {
    one_or(|| {
        dirs::data_local_dir()
            .map(|dir| dir.join("stockwise"))
            .or_else(|| dirs::home_dir().map(|home| home.join(".stockwise")))
            .or_else(|| Some(PathBuf::from(".stockwise")))
    })
    .unwrap_or_default()
}

/// The settings file, and what the user imported.
#[must_use]
pub fn settings_dir() -> Option<PathBuf> {
    one_or(|| dirs::config_dir().map(|dir| dir.join("stockwise")))
}

/// What can be deleted at any time.
#[must_use]
pub fn cache_dir() -> Option<PathBuf> {
    match chosen() {
        Some((_, folder)) => Some(folder.join("cache")),
        None => dirs::cache_dir().map(|dir| dir.join("stockwise")),
    }
}

/// The home folder of the user, for the files of other programs. StockWise saves nothing of its own
/// there, so the setting does not change it.
#[must_use]
pub fn user_home() -> Option<PathBuf> {
    dirs::home_dir()
}

fn one_or(usual: impl FnOnce() -> Option<PathBuf>) -> Option<PathBuf> {
    match chosen() {
        Some((_, folder)) => Some(folder.to_path_buf()),
        None => usual(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_full_path_names_a_folder() {
        for bad in ["", "data", "./data", "~/data"] {
            let err = prepare(SetBy::Variable, Path::new(bad)).unwrap_err();
            let text = err.to_string();
            assert!(matches!(err, FolderError::NotAFullPath { .. }), "{text}");
            assert!(text.starts_with("STOCKWISE_DATA_DIR needs"), "{text}");
            assert!(!Path::new("data").exists());
        }
    }

    #[test]
    fn an_empty_variable_is_not_the_same_as_none() {
        assert_eq!(from_variable(None), None);
        let empty = from_variable(Some("".into()));
        assert_eq!(empty, Some((SetBy::Variable, PathBuf::new())));
    }

    #[test]
    fn a_new_folder_is_made_once_and_nothing_is_left_in_it() {
        let name = format!("stockwise-folders-{}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&folder);
        let inner = folder.join("a/b");
        assert!(prepare(SetBy::Option, &inner).unwrap());
        assert!(!prepare(SetBy::Option, &inner).unwrap());
        assert_eq!(std::fs::read_dir(&inner).unwrap().count(), 0);
        // A file is in the way.
        std::fs::write(folder.join("file"), "x").unwrap();
        let err = prepare(SetBy::Option, &folder.join("file")).unwrap_err();
        assert!(matches!(err, FolderError::NotWritable { .. }), "{err}");
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
