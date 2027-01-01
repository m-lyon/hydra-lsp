//! Completion of the groups, the configs and the options of a defaults list.

use std::collections::BTreeMap;

use ruff_db::files::directory_listing;
use ruff_db::system::{SystemPath, SystemPathBuf};
use tower_lsp::lsp_types::{CompletionItem, CompletionItemKind, Range};

use super::{item, spaced};
use crate::config::{config_name, same_path};
use crate::database::HydraDatabase;
use crate::ide::composed_calls::{DefaultsRoot, DocumentCompositions, roots_without_launch};
use crate::python::environment::PythonConfig;
use crate::yaml::document::Document;
use crate::yaml::{CompletedText, DefaultPlace, resolve_config_path, utf16_len};

/// Directories below a group are searched for configs down to this depth.
const MAX_GROUP_DEPTH: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Named {
    Config,
    Group,
}

pub(super) fn completions(
    db: &HydraDatabase,
    python_config: PythonConfig,
    doc: Document,
    launches: Option<&DocumentCompositions>,
    place: &DefaultPlace,
) -> Vec<CompletionItem> {
    let roots = match launches {
        Some(launches) => launches.defaults_roots(db, python_config),
        None => roots_without_launch(db, python_config, doc),
    };
    completions_in(db, &roots, doc.path(db), place)
}

/// The names that `place` can have in `roots`, without the config at `own_path`.
pub(super) fn completions_in(
    db: &HydraDatabase,
    roots: &[DefaultsRoot],
    own_path: Option<&SystemPath>,
    place: &DefaultPlace,
) -> Vec<CompletionItem> {
    let (text, group) = match place {
        DefaultPlace::Name { text, .. } => (text, ""),
        DefaultPlace::Option { group, text } => (text, group.as_str()),
    };
    if [group, &text.partial].iter().any(|it| it.contains("${")) {
        return Vec::new();
    }
    // The part of the path before the name that is being written.
    let written = text.partial.rfind('/').map_or(0, |slash| slash + 1);
    let directory = &text.partial[..written];
    let directory = match place {
        DefaultPlace::Name { .. } => directory.to_string(),
        DefaultPlace::Option { .. } => format!("{group}/{directory}"),
    };
    let mut names: BTreeMap<(String, bool), Named> = BTreeMap::new();
    for root in roots {
        let group = resolve_config_path(&root.group, &directory);
        for (name, named) in names_in(db, root, &group, own_path) {
            names.insert((name, named == Named::Group), named);
        }
    }
    let range = Range::new(
        tower_lsp::lsp_types::Position::new(
            text.range.start.line,
            text.range.start.character + utf16_len(&text.partial[..written]),
        ),
        text.range.end,
    );
    names
        .into_iter()
        .filter_map(|((name, _), named)| entry(place, text, range, name, named))
        .collect()
}

fn entry(
    place: &DefaultPlace,
    text: &CompletedText,
    range: Range,
    name: String,
    named: Named,
) -> Option<CompletionItem> {
    let (kind, new_text) = match (place, named) {
        (DefaultPlace::Option { .. }, Named::Config) => (CompletionItemKind::FILE, name.clone()),
        (DefaultPlace::Option { .. }, Named::Group) => return None,
        (DefaultPlace::Name { has_colon, .. }, Named::Group) => {
            let colon = if *has_colon || text.is_quoted {
                ""
            } else {
                ": "
            };
            (CompletionItemKind::FOLDER, format!("{name}{colon}"))
        }
        (
            DefaultPlace::Name {
                takes_group,
                has_colon,
                ..
            },
            Named::Config,
        ) => {
            if *takes_group || *has_colon {
                return None;
            }
            (CompletionItemKind::FILE, name.clone())
        }
    };
    Some(item(name, kind, range, spaced(text, range, &new_text)))
}

/// The configs and the groups directly in `group`, without the config at `own_path`.
fn names_in(
    db: &HydraDatabase,
    root: &DefaultsRoot,
    group: &str,
    own_path: Option<&SystemPath>,
) -> Vec<(String, Named)> {
    let loads_yml = root.search_path.version_base().loads_yml();
    let mut names = Vec::new();
    for directory in root.search_path.directories().iter().flatten() {
        let directory = SystemPath::absolute(group, directory);
        let Ok(listing) = directory_listing(db, &directory) else {
            continue;
        };
        for (file_name, _) in listing.iter() {
            if file_name.starts_with('.') {
                continue;
            }
            let path = directory.join(file_name);
            if let Some(name) = config_name(file_name, loads_yml) {
                let is_own = own_path.is_some_and(|own| same_path(own, &path));
                if !is_own && listing.entry_is_file(db, &directory, file_name) {
                    names.push((name.to_string(), Named::Config));
                }
            } else if listing.entry_is_directory(db, &directory, file_name)
                && has_config(db, &path, loads_yml, MAX_GROUP_DEPTH)
            {
                names.push((file_name.to_string(), Named::Group));
            }
        }
    }
    let store = root.search_path.store();
    let configs = store.options(group).map(|name| (name, Named::Config));
    let groups = store.groups(group).map(|name| (name, Named::Group));
    let stored = configs.chain(groups);
    names.extend(stored.map(|(name, named)| (name.to_string(), named)));
    names
}

/// Whether `directory`, or a directory in it, has a config.
fn has_config(
    db: &HydraDatabase,
    directory: &SystemPathBuf,
    loads_yml: bool,
    depth: usize,
) -> bool {
    let Ok(listing) = directory_listing(db, directory) else {
        return false;
    };
    listing
        .iter()
        .any(|(name, _)| config_name(name, loads_yml).is_some())
        || depth > 0
            && listing.iter().any(|(name, _)| {
                !name.starts_with('.')
                    && listing.entry_is_directory(db, directory, name)
                    && has_config(db, &directory.join(name), loads_yml, depth - 1)
            })
}
