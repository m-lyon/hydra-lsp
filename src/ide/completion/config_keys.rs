//! The keys that the composed config has in a mapping of a document.

use tower_lsp::lsp_types::{CompletionItemKind, Range};

use crate::config::select;
use crate::ide::composed_calls::DocumentCompositions;
use crate::ide::interpolations::package_of;
use crate::yaml::ParsedContent;

pub(super) struct ConfigKey {
    pub(super) name: String,
    is_mapping: bool,
}

impl ConfigKey {
    pub(super) fn kind(&self) -> CompletionItemKind {
        match self.is_mapping {
            true => CompletionItemKind::MODULE,
            false => CompletionItemKind::VARIABLE,
        }
    }
}

/// The keys that the mapping at `mapping` of the document `content` has in the config of each
/// launch.
pub(super) fn config_keys(
    launches: &DocumentCompositions,
    content: &ParsedContent,
    mapping: Range,
) -> Vec<ConfigKey> {
    let mut keys: Vec<ConfigKey> = Vec::new();
    let tree = content.tree.as_ref();
    let Some(path) = tree.and_then(|tree| tree.mapping_path(mapping)) else {
        return keys;
    };
    for (_, composition) in launches.compositions() {
        for id in composition.configs_at(launches.path()) {
            let package = package_of(&composition, id).map(str::to_string);
            let path: Vec<String> = package.chain(path.iter().cloned()).collect();
            let Some(merged) = select(&composition.root, &path) else {
                continue;
            };
            for entry in merged.entries() {
                if !keys.iter().any(|key| key.name == entry.key) {
                    keys.push(ConfigKey {
                        name: entry.key.clone(),
                        is_mapping: entry.value.mapping().is_some(),
                    });
                }
            }
        }
    }
    keys
}
