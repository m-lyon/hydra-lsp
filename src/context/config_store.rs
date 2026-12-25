//! The configs that the `ConfigStore` calls in the Python files of the workspace store.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use ruff_db::files::File;
use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{self as ast, Expr, Stmt};
use ruff_text_size::{Ranged, TextSize};
use tower_lsp::lsp_types::Range;

use super::inferred::{mentions, python_files};
use super::launch::strip_extension;
use super::parent_group;
use super::python_names::{Literal, PythonNames, argument, has_unpacking};
use crate::compose::{ComposedKind, ComposedNode, PythonLocation, config_node};
use crate::python::environment::PythonConfig;
use crate::python::reachable::parsed_file_for_config;
use crate::python::structured_config::PythonModule;
use crate::yaml::{ConfigNode, DefaultsList, PackageHeader, defaults_list, normalize_config_path};

/// A call that stores a config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreCall {
    pub location: PythonLocation,
    /// From the workspace root, with `/` separators.
    shown_path: String,
}

impl fmt::Display for StoreCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let line = self.location.range.start.line + 1;
        write!(f, "{}:{line}", self.shown_path)
    }
}

/// A config that a call stores.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredConfig {
    /// The group and the name, such as `db/mysql`.
    pub config_path: String,
    pub package: Option<PackageHeader>,
    pub call: StoreCall,
    /// The dataclass that the config is made of.
    pub class: Option<PythonLocation>,
    /// `None` if hydrust cannot read it.
    pub node: Option<ComposedNode>,
    /// `node` as a YAML file writes it.
    pub tree: Option<ConfigNode>,
    pub defaults: Option<DefaultsList>,
}

impl StoredConfig {
    /// Where the content of the config is: its dataclass, else the call.
    pub fn definition(&self) -> &PythonLocation {
        self.class.as_ref().unwrap_or(&self.call.location)
    }
}

/// A call whose group or name hydrust cannot read.
#[derive(Debug, Clone, PartialEq, Eq)]
struct UnreadCall {
    call: StoreCall,
    group: Option<String>,
    name: Option<String>,
}

impl UnreadCall {
    fn can_store(&self, config_path: &str) -> bool {
        let name = config_path.rsplit('/').next();
        self.group
            .as_deref()
            .is_none_or(|group| group == parent_group(config_path))
            && self.name.as_deref().is_none_or(|own| Some(own) == name)
    }
}

/// Every config that the calls of the workspace store. hydrust does not know which files a
/// program imports, so it reads each call as one that runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigStore {
    /// The calls that can give each config. Hydra uses only one of them.
    configs: BTreeMap<String, Vec<Arc<StoredConfig>>>,
    unread: Vec<UnreadCall>,
}

/// What a [`ConfigStore`] has for a config path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stored {
    Config(Arc<StoredConfig>),
    /// Several calls store the config, and hydrust does not know which one is the last.
    Several(Vec<Arc<StoredConfig>>),
    /// The call has a group or a name that hydrust cannot read, and it can store the config.
    Possible(StoreCall),
}

impl ConfigStore {
    pub(crate) fn find(&self, config_path: &str) -> Option<Stored> {
        let config_path = strip_extension(config_path);
        match self.configs.get(config_path).map(Vec::as_slice) {
            Some([config]) => Some(Stored::Config(config.clone())),
            Some(configs) => Some(Stored::Several(configs.to_vec())),
            None => self
                .unread
                .iter()
                .find(|unread| unread.can_store(config_path))
                .map(|unread| Stored::Possible(unread.call.clone())),
        }
    }

    pub(crate) fn has_group(&self, group: &str) -> bool {
        let prefix = format!("{group}/");
        !group.is_empty() && self.configs.keys().any(|path| path.starts_with(&prefix))
    }

    pub(crate) fn can_have_group(&self, group: &str) -> bool {
        self.has_group(group)
            || self.unread.iter().any(|unread| {
                unread.group.as_deref().is_none_or(|stored| {
                    stored == group
                        || stored
                            .strip_prefix(group)
                            .is_some_and(|rest| rest.starts_with('/'))
                })
            })
    }

    /// The names of the configs of `group`.
    pub(crate) fn options(&self, group: &str) -> impl Iterator<Item = &str> {
        let prefix = format!("{}/", normalize_config_path(group));
        self.configs
            .keys()
            .filter_map(move |path| path.strip_prefix(&prefix))
            .filter(|name| !name.contains('/'))
    }

    /// Add the calls of one file. A call replaces an earlier one of the same block only.
    fn add_file(&mut self, calls: &FileStore) {
        self.unread.extend(calls.unread.iter().cloned());
        for (path, stored) in &calls.configs {
            let known = self.configs.entry(path.clone()).or_default();
            for (_, config) in stored {
                let is_same = |other: &Arc<StoredConfig>| {
                    let package = |config: &StoredConfig| {
                        config.package.as_ref().map(|header| header.package.clone())
                    };
                    config.class.is_some()
                        && config.class == other.class
                        && config.node == other.node
                        && package(config) == package(other)
                };
                if !known.iter().any(is_same) {
                    known.push(config.clone());
                }
            }
        }
    }
}

/// The [`ConfigStore`] of the workspace of `python`.
#[salsa::tracked(returns(clone))]
pub(crate) fn workspace_store(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
) -> Arc<ConfigStore> {
    let mut store = ConfigStore::default();
    for file in python_files(db, python).iter() {
        store.add_file(&file_store(db, python, *file));
    }
    Arc::new(store)
}

/// The calls of one file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct FileStore {
    /// By config path, with the block of statements that holds each call.
    configs: BTreeMap<String, Vec<(TextSize, Arc<StoredConfig>)>>,
    unread: Vec<UnreadCall>,
}

#[salsa::tracked(returns(clone))]
fn file_store(db: &dyn ty_python_semantic::Db, python: PythonConfig, file: File) -> Arc<FileStore> {
    if !mentions(db, file, "ConfigStore") {
        return Arc::default();
    }
    let parsed = parsed_file_for_config(db, python, file);
    let Some(module) = PythonModule::new(db, python, file) else {
        return Arc::default();
    };
    let Some(path) = file.path(db).as_system_path() else {
        return Arc::default();
    };
    let shown_path = path
        .strip_prefix(python.workspace_root(db))
        .unwrap_or(path)
        .as_str()
        .replace('\\', "/");
    let mut finder = StoreFinder {
        names: PythonNames::of(parsed.suite()),
        module,
        call: |range| StoreCall {
            location: PythonLocation {
                file,
                path: path.to_path_buf(),
                range,
            },
            shown_path: shown_path.clone(),
        },
        block: TextSize::default(),
        found: FileStore::default(),
    };
    finder.visit_body(parsed.suite());
    Arc::new(finder.found)
}

struct StoreFinder<'a, 'db, C> {
    names: PythonNames<'a>,
    module: PythonModule<'db>,
    call: C,
    /// The start of the block of statements that is read.
    block: TextSize,
    found: FileStore,
}

impl<'a, C: Fn(Range) -> StoreCall> StoreFinder<'a, '_, C> {
    fn store(&mut self, call: &'a ast::ExprCall) {
        let text = |name, position| {
            let value = argument(call, name, position).filter(|_| !has_unpacking(call))?;
            self.names.literal(value)
        };
        let store_call = (self.call)(self.module.range(call.range()));
        let name = text("name", 0)
            .and_then(Literal::text)
            .map(|name| strip_extension(name).to_string());
        let group = if has_unpacking(call) {
            None
        } else if argument(call, "group", 2).is_none() {
            Some(String::new())
        } else {
            text("group", 2).map(|group| normalize_config_path(group.text().unwrap_or_default()))
        };
        let (Some(name), Some(group)) = (&name, &group) else {
            self.found.unread.push(UnreadCall {
                call: store_call,
                group,
                name,
            });
            return;
        };
        let config_path = normalize_config_path(&format!("{group}/{name}"));
        let package_argument = argument(call, "package", 3);
        let package = package_argument.and_then(|package| {
            Some(PackageHeader {
                package: self.names.literal(package)?.text()?.to_string(),
                range: self.module.range(package.range()),
            })
        });
        let is_package_known =
            package_argument.is_none_or(|package| self.names.literal(package).is_some());
        let node = argument(call, "node", 1);
        let content = node
            .filter(|_| is_package_known)
            .map(|node| self.module.value(node))
            .filter(|node| matches!(node.kind, ComposedKind::Mapping(_)));
        let tree = content.as_ref().map(config_node);
        let config = Arc::new(StoredConfig {
            config_path: config_path.clone(),
            package,
            call: store_call,
            class: node
                .and_then(|node| self.module.node_class(node))
                .map(|class| class.location.clone()),
            defaults: tree.as_ref().and_then(defaults_list),
            tree,
            node: content,
        });
        let known = self.found.configs.entry(config_path).or_default();
        known.retain(|(block, _)| *block != self.block);
        known.push((self.block, config));
    }
}

impl<'a, C: Fn(Range) -> StoreCall> Visitor<'a> for StoreFinder<'a, '_, C> {
    fn visit_body(&mut self, body: &'a [Stmt]) {
        let around = self.block;
        if let Some(first) = body.first() {
            self.block = first.start();
        }
        visitor::walk_body(self, body);
        self.block = around;
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        visitor::walk_expr(self, expr);
        if let Expr::Call(call) = expr
            && self.names.is_store_call(&call.func)
        {
            self.store(call);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compose::test_support::Fixture;
    use crate::python::test_support::test_db;

    /// Each stored config as `path @package line,line`, and each call that is not read as
    /// `? line`.
    fn stored(files: &[(&str, &str)]) -> Vec<String> {
        let fixture = Fixture::new();
        for (path, source) in files {
            fixture.write(path, source);
        }
        let db = test_db();
        let python = PythonConfig::frozen(&db, fixture.path("."), Some("/nonexistent".into()));
        let store = workspace_store(&db, python);
        let configs = store.configs.iter().map(|(path, configs)| {
            let package = configs[0].package.as_ref();
            let package = package.map_or(String::new(), |header| format!(" @{}", header.package));
            let calls: Vec<String> = configs.iter().map(|c| c.call.to_string()).collect();
            format!("{path}{package} {}", calls.join(" "))
        });
        let unread = store
            .unread
            .iter()
            .map(|unread| format!("? {}", unread.call));
        configs.chain(unread).collect()
    }

    const IMPORT: &str = "from hydra.core.config_store import ConfigStore\n";

    fn from_source(source: &str) -> Vec<String> {
        stored(&[("a.py", &format!("{IMPORT}{source}"))])
    }

    #[test]
    fn a_store_call_is_found_through_the_names_of_the_store() {
        for source in [
            "ConfigStore.instance().store(name='x', node={})\n",
            "ConfigStore.instance().store('x.yaml', {})\n",
            "ConfigStore().store('x', {})\n",
            "cs = ConfigStore.instance(); cs.store('x', {})\n",
            "def add(cs: ConfigStore): cs.store('x', {})\n",
        ] {
            assert_eq!(from_source(source), ["x a.py:2"], "{source}");
        }
        assert_eq!(
            stored(&[(
                "a.py",
                "import hydra.core.config_store as c\nc.ConfigStore.instance().store('x', {})\n"
            )]),
            ["x a.py:2"]
        );
        // Another object with a method `store`.
        assert_eq!(from_source("db = connect()\ndb.store('x', {})\n"), [""; 0]);
    }

    #[test]
    fn the_group_and_the_package_are_read() {
        assert_eq!(
            from_source(
                "cs = ConfigStore.instance()\nG = 'db/engine'\ncs.store('x', {}, G, 'a.b')\ncs.store(name='x', node={}, group='db', package='_global_')\n"
            ),
            ["db/engine/x @a.b a.py:4", "db/x @_global_ a.py:5"]
        );
    }

    #[test]
    fn a_name_that_code_builds_is_not_read() {
        assert_eq!(
            from_source(
                "cs = ConfigStore.instance()\nfor i in range(2):\n    cs.store(f'x{i}', {})\ncs.store(**options)\ncs.store('y', {}, group=group())\n"
            ),
            ["? a.py:4", "? a.py:5", "? a.py:6"]
        );
    }

    #[test]
    fn the_last_call_of_a_block_replaces_the_earlier_ones() {
        assert_eq!(
            from_source(
                "cs = ConfigStore.instance()\ncs.store('x', {})\ncs.store('x', {'a': 1})\n"
            ),
            ["x a.py:4"]
        );
        assert_eq!(
            from_source(
                "cs = ConfigStore.instance()\nif fast:\n    cs.store('x', {})\nelse:\n    cs.store('x', {'a': 1})\n"
            ),
            ["x a.py:4 a.py:6"]
        );
    }

    #[test]
    fn two_files_that_store_the_same_dataclass_agree() {
        let schema = "from dataclasses import dataclass\n\n@dataclass\nclass A:\n    n: int = 1\n";
        let call = |node: &str| {
            format!("{IMPORT}from schema import A\nConfigStore.instance().store('x', {node})\n")
        };
        assert_eq!(
            stored(&[
                ("a.py", &call("A")),
                ("b.py", &call("A")),
                ("schema.py", schema)
            ]),
            ["x a.py:3"]
        );
        assert_eq!(
            stored(&[
                ("a.py", &call("A")),
                ("b.py", &call("A(n=2)")),
                ("schema.py", schema)
            ]),
            ["x a.py:3 b.py:3"]
        );
    }
}
