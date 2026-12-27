//! Taking some series of a vault along into a copy of the user's data.

use crate::catalog::{Catalog, sqlite_err};
use crate::vault::resolve_segment_path;
use crate::{SegmentKind, SegmentMeta, Vault, VaultError};
use rusqlite::params;
use std::io::{ErrorKind, Write};
use std::path::Path;
use stockwise_types::{InstrumentId, private_fs};

/// What [`copy_segments`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CopiedPrices {
    /// The files that are in the copy.
    pub copied: Vec<SegmentMeta>,
    /// Files that are missing or damaged in the copy, with the reason. Another program can have replaced one
    /// since the catalog was copied, so it is worth another try.
    pub failed: Vec<(SegmentMeta, String)>,
}

impl Catalog {
    /// Forget everything about the series that `keep` does not name.
    fn keep_only(
        &self,
        keep: &impl Fn(&InstrumentId, SegmentKind) -> bool,
    ) -> Result<(), VaultError> {
        let fail = |err| sqlite_err("leave out series".to_string(), err);
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction().map_err(fail)?;
        for table in ["segments", "coverage", "dividends", "merged_names"] {
            let series: Vec<(String, String, String)> = {
                let sql = format!("SELECT DISTINCT venue, symbol, kind FROM {table}");
                let mut query = tx.prepare(&sql).map_err(fail)?;
                let rows = query.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)));
                rows.map_err(fail)?
                    .collect::<Result<_, _>>()
                    .map_err(fail)?
            };
            for (venue, symbol, kind) in series {
                // The coverage of dividends has the name of the series before a colon.
                let of = kind.split(':').next().unwrap_or(&kind).parse();
                let id = InstrumentId::try_new(&venue, &symbol);
                if matches!((id, of), (Ok(id), Ok(of)) if keep(&id, of)) {
                    continue;
                }
                let sql =
                    format!("DELETE FROM {table} WHERE venue = ?1 AND symbol = ?2 AND kind = ?3");
                tx.execute(&sql, params![venue, symbol, kind])
                    .map_err(fail)?;
            }
        }
        tx.commit().map_err(fail)
    }
}

/// Copy the files of the series that `keep` names from the vault at `from` to the one at `to`, where a copy of
/// the catalog is already, and check them. The other series are taken out of that catalog. Nothing is locked,
/// written or removed in `from`.
pub fn copy_segments(
    from: &Path,
    to: &Path,
    keep: impl Fn(&InstrumentId, SegmentKind) -> bool,
) -> Result<CopiedPrices, VaultError> {
    let catalog = Catalog::open_with_root(&to.join("catalog.db"), Some(from))?;
    catalog.keep_only(&keep)?;
    let segments = catalog.list_segments(None)?;
    drop(catalog);
    for segment in &segments {
        let (source, target) = (
            resolve_segment_path(from, &segment.rel_path)?,
            resolve_segment_path(to, &segment.rel_path)?,
        );
        let copied = (|| {
            let bytes = std::fs::read(&source)?;
            if let Some(folder) = target.parent() {
                private_fs::create_dir_all(folder)?;
            }
            let mut file = private_fs::create_new(&target)?;
            file.write_all(&bytes)?;
            file.sync_all()
        })();
        match copied {
            // Said below, when the copy is checked.
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                return Err(VaultError::Io {
                    context: format!("copy {}", source.display()),
                    message: err.to_string(),
                });
            }
            Ok(()) => {}
        }
    }
    let mut done = CopiedPrices::default();
    for checked in Vault::open(to)?.verify_all(None)? {
        match checked.error {
            None => done.copied.push(checked.segment),
            Some(why) => done.failed.push((checked.segment, why)),
        }
    }
    Ok(done)
}
