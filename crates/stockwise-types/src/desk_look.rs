//! How the desk looked when it was closed, saved in `desk.json` in the data folder. Nothing in it is about money,
//! and nothing else depends on it: without the file the desk has its usual look.

use crate::{folders, private_fs};
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

/// The name of the file in the data folder.
pub const FILE_NAME: &str = "desk.json";
/// The format this build reads and writes.
pub const FORMAT_VERSION: u32 = 1;

/// Where the look is saved. `STOCKWISE_DATA_DIR` moves it with everything else.
#[must_use]
pub fn path() -> PathBuf {
    folders::data_dir().join(FILE_NAME)
}

/// Why the look cannot be read or saved.
#[derive(Debug, thiserror::Error)]
pub enum LookError {
    /// The file could not be read or written.
    #[error("cannot {doing} {}: {source}", .path.display())]
    Io {
        doing: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    /// The file is there but is no look of a desk.
    #[error("{} is damaged: {why}", .path.display())]
    Damaged { path: PathBuf, why: String },
    /// A newer StockWise wrote it.
    #[error(
        "{} has format {found}, and this StockWise reads format {FORMAT_VERSION} at most. Update StockWise",
        .path.display()
    )]
    Newer { path: PathBuf, found: u64 },
}

/// What the desk remembers. What is missing has its usual value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeskLook {
    #[serde(default = "this_format")]
    pub format_version: u32,
    /// How much of the width the list has, in percent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list_percent: Option<u16>,
    /// How much of the height the panes below the chart have, in percent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lower_percent: Option<u16>,
    /// The pane with the focus. A name that this version does not know is the list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<String>,
    /// The pane below the chart where there is room for one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lower_pane: Option<String>,
    /// The pane with the focus has the whole screen.
    #[serde(default)]
    pub zoomed: bool,
    /// What a newer version saved. It is kept.
    #[serde(flatten)]
    pub other: serde_json::Map<String, serde_json::Value>,
}

const fn this_format() -> u32 {
    FORMAT_VERSION
}

impl Default for DeskLook {
    fn default() -> Self {
        Self {
            format_version: FORMAT_VERSION,
            list_percent: None,
            lower_percent: None,
            pane: None,
            lower_pane: None,
            zoomed: false,
            other: serde_json::Map::new(),
        }
    }
}

impl DeskLook {
    /// The look in `path`; the usual one when there is no file.
    pub fn load(path: &Path) -> Result<Self, LookError> {
        let text = match std::fs::read(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => {
                return Err(LookError::Io {
                    doing: "read",
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        let damaged = |e: serde_json::Error| LookError::Damaged {
            path: path.to_path_buf(),
            why: e.to_string(),
        };
        // The format first, so that a newer file is not called damaged.
        let value: serde_json::Value = serde_json::from_slice(&text).map_err(damaged)?;
        let found = value.get("format_version").and_then(|v| v.as_u64());
        if let Some(found) = found.filter(|found| *found > u64::from(FORMAT_VERSION)) {
            return Err(LookError::Newer {
                path: path.to_path_buf(),
                found,
            });
        }
        serde_json::from_value(value).map_err(damaged)
    }

    /// Write the look to `path`, so that a reader sees the old one or the new one.
    pub fn save(&self, path: &Path) -> Result<(), LookError> {
        let failed = |source| LookError::Io {
            doing: "write",
            path: path.to_path_buf(),
            source,
        };
        if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            private_fs::create_dir_all(dir).map_err(failed)?;
        }
        let mut text =
            serde_json::to_string_pretty(self).map_err(|e| failed(io::Error::other(e)))?;
        text.push('\n');
        private_fs::replace(path, text.as_bytes()).map_err(failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(PathBuf);

    impl Folder {
        fn new(tag: &str) -> Self {
            let name = format!("stockwise-look-{tag}-{}", std::process::id());
            let folder = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&folder);
            Self(folder)
        }

        fn file(&self) -> PathBuf {
            self.0.join(FILE_NAME)
        }

        fn with(tag: &str, text: &str) -> Self {
            let folder = Self::new(tag);
            std::fs::create_dir_all(&folder.0).unwrap();
            std::fs::write(folder.file(), text).unwrap();
            folder
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_look_comes_back_as_it_was_saved_and_leaves_no_other_file() {
        let folder = Folder::new("back");
        assert_eq!(DeskLook::load(&folder.file()).unwrap(), DeskLook::default());
        let look = DeskLook {
            list_percent: Some(45),
            lower_percent: Some(30),
            pane: Some("chart".into()),
            lower_pane: Some("book".into()),
            zoomed: true,
            ..DeskLook::default()
        };
        look.save(&folder.file()).unwrap();
        DeskLook::default().save(&folder.file()).unwrap();
        look.save(&folder.file()).unwrap();
        assert_eq!(DeskLook::load(&folder.file()).unwrap(), look);
        assert_eq!(std::fs::read_dir(&folder.0).unwrap().count(), 1);
    }

    #[test]
    fn what_a_newer_version_adds_is_kept() {
        let folder = Folder::with("adds", r#"{"zoomed": true, "theme": {"name": "x"}}"#);
        let mut look = DeskLook::load(&folder.file()).unwrap();
        assert!(look.zoomed && look.list_percent.is_none());
        look.zoomed = false;
        look.save(&folder.file()).unwrap();
        let text = std::fs::read_to_string(folder.file()).unwrap();
        assert!(text.contains("theme") && text.contains("\"x\""), "{text}");
    }

    #[test]
    fn a_damaged_file_and_a_newer_one_are_told_apart() {
        for text in [
            "",
            "{",
            "[]",
            "7",
            r#"{"zoomed": "yes"}"#,
            r#"{"list_percent": -1}"#,
        ] {
            let folder = Folder::with("bad", text);
            let why = DeskLook::load(&folder.file()).unwrap_err();
            assert!(matches!(why, LookError::Damaged { .. }), "{text}: {why}");
        }
        let folder = Folder::with("newer", r#"{"format_version": 2, "zoomed": "left"}"#);
        let why = DeskLook::load(&folder.file()).unwrap_err();
        assert!(matches!(why, LookError::Newer { found: 2, .. }), "{why}");
        assert!(why.to_string().contains("Update StockWise"));
    }
}
