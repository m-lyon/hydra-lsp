//! One config that a launch loads.

use std::sync::Arc;

use ruff_db::system::SystemPathBuf;
use tower_lsp::lsp_types::Range;

use super::error::Cause;
use crate::config::{ConfigDocument, ConfigId};
use crate::launch_code::StoredConfig;
use crate::yaml::DefaultsList;

/// One config that a launch loads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposedConfig {
    pub path: SystemPathBuf,
    pub document: ConfigDocument,
    pub stored: Option<Arc<StoredConfig>>,
    pub config_path: String,
    pub package: String,
    pub included_by: Inclusion,
    pub choice: Option<Cause>,
}

/// What makes a launch load a config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inclusion {
    Primary,
    /// A defaults-list entry of the config `config`.
    Entry {
        config: ConfigId,
        range: Range,
        entry: Range,
    },
    Override(usize),
}

impl ComposedConfig {
    /// The defaults list that Hydra reads for this config.
    pub(crate) fn defaults(&self, db: &dyn ruff_db::Db) -> Option<DefaultsList> {
        if let (Some(stored), ConfigDocument::Python(_)) = (&self.stored, self.document) {
            return stored.defaults.clone();
        }
        let parsed = self.document.parsed(db);
        parsed
            .result()
            .ok()
            .and_then(|parsed| parsed.defaults.clone())
    }
}
