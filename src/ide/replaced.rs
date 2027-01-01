//! The values that an entry of a config replaces.

use std::sync::Arc;

use tower_lsp::lsp_types::Range;

use crate::compose::Composition;
use crate::config::{ComposedNode, ConfigId, select};
use crate::database::HydraDatabase;
use crate::ide::composed_calls::{ConfigPlace, DocumentCompositions, by_result, without_repeats};
use crate::ide::interpolations::{entry_block, inline, package_of};
use crate::ide::launches::place_link;
use crate::python::environment::PythonConfig;
use crate::yaml::ParsedContent;

/// A line shows this many characters of a value.
const SHOWN_CHARACTERS: usize = 100;

/// A mapping of a document in one launch.
pub(super) struct LaunchMapping {
    label: String,
    pub(super) composition: Arc<Composition>,
    /// Where it is in the composed config.
    pub(super) path: Vec<String>,
    /// The document in the composition.
    config: ConfigId,
}

/// The mapping at `mapping` of the document `content` in each launch. A launch can load the
/// document at two packages.
pub(super) fn launch_mappings(
    launches: &DocumentCompositions,
    content: &ParsedContent,
    mapping: Range,
) -> Vec<LaunchMapping> {
    let tree = content.tree.as_ref();
    let Some(path) = tree.and_then(|tree| tree.mapping_path(mapping)) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for (launch, composition) in launches.compositions() {
        let ids: Vec<ConfigId> = composition.configs_at(launches.path()).collect();
        for id in &ids {
            let package = package_of(&composition, *id).map(str::to_string);
            let path: Vec<String> = package.chain(path.iter().cloned()).collect();
            let label = match ids.len() > 1 && !path.is_empty() {
                true => format!("`{launch}` at `{}`", path.join(".")),
                false => format!("`{launch}`"),
            };
            found.push(LaunchMapping {
                label,
                config: *id,
                composition: composition.clone(),
                path,
            });
        }
    }
    found
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReplacedValue {
    value: String,
    place: Option<ConfigPlace>,
}

/// An entry of a document that replaces a value in a launch.
pub(super) struct Replacement {
    /// The path of the key in the composed config, or only the key if the launches disagree.
    key: String,
    written: ComposedNode,
    /// What it replaces in each launch.
    replaced: Vec<(String, Option<ReplacedValue>)>,
}

impl Replacement {
    /// What the entry `key` of the mapping at `mapping` replaces. `None` if it replaces nothing in
    /// every launch.
    pub(super) fn of(
        db: &HydraDatabase,
        python: PythonConfig,
        launches: &DocumentCompositions,
        content: &ParsedContent,
        mapping: Range,
        key: &str,
    ) -> Option<Self> {
        let written = content.tree.as_ref()?.mapping_at(mapping)?.get(key)?;
        let written = ComposedNode::from_config(written, ConfigId(0));
        if written.is_missing() {
            return None;
        }
        let mut paths: Vec<Vec<String>> = Vec::new();
        let mut replaced = Vec::new();
        for found in launch_mappings(launches, content, mapping) {
            let root = found.composition.root_before(db, python, found.config);
            let before = select(&root, &found.path).and_then(ComposedNode::mapping);
            let before = before.and_then(|before| before.entry(key));
            // Two mappings merge.
            let before = before
                .filter(|before| written.mapping().is_none() || before.value.mapping().is_none());
            let value = before.map(|before| {
                let place = found.composition.location(before.key_source);
                ReplacedValue {
                    value: inline(&before.value),
                    place: place.map(|(path, range)| (path.to_path_buf(), range)),
                }
            });
            replaced.push((found.label, value));
            if !paths.contains(&found.path) {
                paths.push(found.path);
            }
        }
        if replaced.iter().all(|(_, value)| value.is_none()) {
            return None;
        }
        let mut parents = match paths.as_slice() {
            [path] => path.clone(),
            _ => Vec::new(),
        };
        parents.push(key.to_string());
        Some(Self {
            key: parents.join("."),
            written,
            replaced,
        })
    }

    pub(super) fn places(self) -> Vec<ConfigPlace> {
        let values = self.replaced.into_iter();
        without_repeats(values.filter_map(|(_, value)| value?.place).collect())
    }

    /// The value of the entry as Markdown.
    pub(super) fn written(&self) -> String {
        entry_block(&self.key, &self.written)
    }

    /// The values that the entry replaces as Markdown, with the launches named if they disagree.
    pub(super) fn lines(&self, db: &HydraDatabase, python: PythonConfig) -> String {
        let lines = by_result(self.replaced.clone()).into_iter();
        let lines = lines.map(|(launches, value)| {
            let text = match value {
                Some(ReplacedValue { value, place }) => {
                    let from = place.map(|(path, range)| {
                        let link = place_link(db, python, &path, Some(range.start.line));
                        format!(" from {link}")
                    });
                    format!("`{}`{}", shortened(&value), from.unwrap_or_default())
                }
                None => "nothing".to_string(),
            };
            match launches {
                Some(launches) => format!("- {launches}: replaces {text}"),
                None => format!("Replaces {text}"),
            }
        });
        lines.collect::<Vec<_>>().join("\n")
    }
}

fn shortened(value: &str) -> String {
    match value.char_indices().nth(SHOWN_CHARACTERS) {
        Some((end, _)) => format!("{}...", &value[..end]),
        None => value.to_string(),
    }
}
