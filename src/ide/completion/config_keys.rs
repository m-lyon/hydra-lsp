//! The keys that the composed config has in a mapping of a document.

use tower_lsp::lsp_types::{CompletionItemKind, Range};

use crate::config::select;
use crate::database::HydraDatabase;
use crate::ide::composed_calls::DocumentCompositions;
use crate::ide::interpolations::{inline, package_of};
use crate::python::environment::PythonConfig;
use crate::yaml::ParsedContent;

pub(super) struct ConfigKey {
    pub(super) name: String,
    is_mapping: bool,
    /// The values that an entry in the mapping replaces, one for each different launch.
    replaced: Vec<String>,
}

impl ConfigKey {
    pub(super) fn kind(&self) -> CompletionItemKind {
        match self.is_mapping {
            true => CompletionItemKind::MODULE,
            false => CompletionItemKind::VARIABLE,
        }
    }

    pub(super) fn detail(&self) -> Option<String> {
        (!self.replaced.is_empty()).then(|| format!("replaces {}", self.replaced.join(" or ")))
    }

    /// [`Self::detail`] as Markdown.
    pub(super) fn replaces(&self) -> Option<String> {
        let values: Vec<String> = self.replaced.iter().map(|it| format!("`{it}`")).collect();
        (!values.is_empty()).then(|| format!("Replaces {}", values.join(" or ")))
    }
}

/// The keys that the mapping at `mapping` of the document `content` has in the config of each
/// launch.
pub(super) fn config_keys(
    db: &HydraDatabase,
    python: PythonConfig,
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
            let before = composition.root_before(db, python, id);
            let before = select(&before, &path);
            for entry in merged.entries() {
                let index = keys.iter().position(|key| key.name == entry.key);
                let index = index.unwrap_or_else(|| {
                    keys.push(ConfigKey {
                        name: entry.key.clone(),
                        is_mapping: entry.value.mapping().is_some(),
                        replaced: Vec::new(),
                    });
                    keys.len() - 1
                });
                // A mapping merges, so it replaces nothing.
                let replaced = before.and_then(|before| before.get(&entry.key));
                let replaced = replaced
                    .filter(|value| value.mapping().is_none())
                    .map(inline);
                let known = &mut keys[index].replaced;
                known.extend(replaced.filter(|value| !known.contains(value)));
            }
        }
    }
    keys
}
