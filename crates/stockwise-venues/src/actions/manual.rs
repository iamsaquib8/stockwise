//! Keyless, offline manual overlay file (`corporate-actions-manual.toml`).

use super::{ActionQuery, ActionSource};
use crate::traits::VenueError;
use async_trait::async_trait;
use std::path::PathBuf;
use std::time::Duration;
use stockwise_engine::actions::parse_manual_toml;
use stockwise_types::UpcomingAction;

pub const ID: &str = "manual";

/// Reads user-maintained `corporate-actions-manual.toml` files without network access.
#[derive(Debug)]
pub struct ManualActionsSource {
    paths: Vec<PathBuf>,
}

impl ManualActionsSource {
    #[must_use]
    pub fn new(paths: Vec<PathBuf>) -> Self {
        Self { paths }
    }
}

#[async_trait]
impl ActionSource for ManualActionsSource {
    fn id(&self) -> &'static str {
        ID
    }

    fn market(&self) -> &'static str {
        "local"
    }

    fn cache_ttl(&self) -> Duration {
        Duration::ZERO
    }

    fn configured(&self) -> Result<(), String> {
        Ok(())
    }

    async fn fetch(&self, query: &ActionQuery) -> Result<Vec<UpcomingAction>, VenueError> {
        let mut out = Vec::new();
        for path in &self.paths {
            let text = match std::fs::read_to_string(path) {
                Ok(text) => text,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(VenueError::Http(format!(
                        "cannot read manual actions file {}: {err}",
                        path.display()
                    )));
                }
            };
            let parsed = parse_manual_toml(&text, query.now_ns)
                .map_err(|e| VenueError::Parse(e.to_string()))?;
            out.extend(parsed);
        }
        Ok(out)
    }
}
