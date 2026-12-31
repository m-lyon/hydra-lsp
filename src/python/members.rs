//! The names that can continue a `_target_`.

use std::collections::{BTreeMap, HashSet};

use ruff_db::files::File;
use ty_module_resolver::{ModuleName, list_modules, resolve_module_confident};

use super::classify::module_defines_top_level;
use super::definition::{TargetString, resolved_definition};
use super::environment::{PythonConfig, resolver_environment};
use super::extract::{extract_class_info, extract_method_info};
use super::import_resolver::ImportResolver;
use super::model::DefinitionInfo;
use super::mro::{ClassKey, parent_keys};
use super::reachable::FileDefinitions;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemberKind {
    /// A module of the workspace, or a submodule.
    Module,
    InstalledModule,
    StandardModule,
    Class,
    Function,
    Method,
}

/// The modules, classes and functions that `owner`, a module or a class, has, by name. With an
/// empty `owner`, the top-level modules.
///
/// A name that a module imports counts only if the module is an `__init__.py`.
pub(crate) fn target_members(
    db: &dyn ty_python_semantic::Db,
    config: PythonConfig,
    owner: &str,
) -> BTreeMap<String, MemberKind> {
    members_of(db, config, TargetString::new(db, owner.to_string()))
}

#[salsa::tracked(returns(clone), lru = 64)]
fn members_of<'db>(
    db: &'db dyn ty_python_semantic::Db,
    config: PythonConfig,
    owner: TargetString<'db>,
) -> BTreeMap<String, MemberKind> {
    let owner = owner.value(db);
    let environment = resolver_environment(db, config);
    if owner.is_empty() {
        let modules = list_modules(db, environment).iter().map(|module| {
            let kind = match module.search_path(db) {
                Some(path) if path.is_standard_library() => MemberKind::StandardModule,
                Some(path) if path.is_site_packages() => MemberKind::InstalledModule,
                _ => MemberKind::Module,
            };
            (module.name(db).to_string(), kind)
        });
        return modules.collect();
    }
    let module =
        ModuleName::new(owner).and_then(|name| resolve_module_confident(db, environment, &name));
    let Some(module) = module else {
        return class_members(db, config, owner);
    };
    let submodules = module.all_submodules(db).iter().map(|module| {
        let name = module.name(db).components().next_back();
        (name.unwrap_or_default().to_string(), MemberKind::Module)
    });
    let mut members: BTreeMap<String, MemberKind> = submodules.collect();
    if let Some(file) = module.file(db) {
        add_definitions(db, config, file, &mut members);
    }
    members
}

fn add_definitions(
    db: &dyn ty_python_semantic::Db,
    config: PythonConfig,
    file: File,
    members: &mut BTreeMap<String, MemberKind>,
) {
    let environment = resolver_environment(db, config);
    let kind_in = |definitions: &FileDefinitions<'_>, name: &str| {
        let scope = definitions.module_scope();
        if !definitions.classes(scope, name).is_empty() {
            Some(MemberKind::Class)
        } else if !definitions.functions(scope, name).is_empty() {
            Some(MemberKind::Function)
        } else {
            None
        }
    };
    let is_stub_of_library = |file: File| file.path(db).as_vendored_path().is_some();
    let is_package = matches!(
        file.path(db).as_str().rsplit(['/', '\\']).next(),
        Some("__init__.py" | "__init__.pyi")
    );
    let resolver = ImportResolver::new(db, environment);
    let definitions = FileDefinitions::new(db, file, environment);
    for name in definitions.names(definitions.module_scope()) {
        let kind = match kind_in(&definitions, &name) {
            Some(kind) => module_defines_top_level(db, file, &name, environment).then_some(kind),
            None if is_package => resolver
                .resolve_symbol(file, &name)
                // `from typing import Any` does not make `Any` a part of the package.
                .filter(|found| is_stub_of_library(file) || !is_stub_of_library(found.file))
                .and_then(|found| {
                    let definitions = FileDefinitions::new(db, found.file, environment);
                    kind_in(&definitions, &found.name)
                }),
            None => None,
        };
        if let Some(kind) = kind {
            members.insert(name, kind);
        }
    }
}

/// The class methods, static methods and nested classes of the class that `target` names, without
/// those of a class that Python can define in another way.
fn class_members(
    db: &dyn ty_python_semantic::Db,
    config: PythonConfig,
    target: &str,
) -> BTreeMap<String, MemberKind> {
    let environment = resolver_environment(db, config);
    let mut members = BTreeMap::new();
    let resolved = resolved_definition(db, config, TargetString::new(db, target.to_string()));
    let Ok(definition) = resolved.get() else {
        return members;
    };
    let DefinitionInfo::Class(class) = &definition.definition_info else {
        return members;
    };
    if class.is_uncertain {
        return members;
    }
    let mut shadowed = HashSet::new();
    let mut visited = HashSet::new();
    let mut classes = vec![ClassKey::new(db, definition.file, class.name.clone())];
    while let Some(class) = classes.pop() {
        if !visited.insert(class) {
            continue;
        }
        let (file, class_name) = (class.file(db), class.class(db));
        let definitions = FileDefinitions::new(db, file, environment);
        let Some(info) = extract_class_info(db, file, class_name, environment) else {
            let found = ImportResolver::new(db, environment).resolve_symbol(file, class_name);
            let found = found.filter(|found| !found.is_uncertain);
            classes.extend(found.map(|found| ClassKey::new(db, found.file, found.name)));
            continue;
        };
        if info.is_uncertain {
            continue;
        }
        let names = definitions.find_for_name(class_name, |scope| {
            let class = definitions.classes(scope, class_name).into_iter().next()?;
            let scope = definitions.class_scope(class);
            let names = definitions.names(scope).into_iter();
            Some(
                names
                    .map(|name| {
                        let is_class = !definitions.classes(scope, &name).is_empty();
                        (name, is_class)
                    })
                    .collect::<Vec<_>>(),
            )
        });
        for (name, is_class) in names.into_iter().flatten() {
            if !shadowed.insert(name.clone()) {
                continue;
            }
            let is_callable = || {
                extract_method_info(db, file, class_name, &name, environment)
                    .is_some_and(|method| method.is_classmethod || method.is_staticmethod)
            };
            if is_class {
                members.insert(name, MemberKind::Class);
            } else if is_callable() {
                members.insert(name, MemberKind::Method);
            }
        }
        let parents: Vec<_> = parent_keys(db, file, &info.base_classes, environment)
            .flatten()
            .filter(|parent| !parent.is_uncertain)
            .map(|parent| parent.key)
            .collect();
        classes.extend(parents.into_iter().rev());
    }
    members
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::python::test_support::{database, write_file};

    #[test]
    fn a_target_continues_with_the_names_that_it_can_use() {
        let tmp = tempfile::TempDir::new().unwrap();
        for (path, text) in [
            (
                "lib/__init__.py",
                "import os\nfrom typing import Any\nfrom .layers import Linear, helper as build\nfrom .layers import missing\nVERSION = 1\n",
            ),
            (
                "lib/layers.py",
                "from os.path import join\nfrom lib.base import Base\nLIMIT = 1\n\nclass Linear(Base):\n    size = 1\n    class Config: ...\n    @classmethod\n    def make(cls): ...\n    def forward(self): ...\n    def hidden(self): ...\n\ndef helper(): ...\n",
            ),
            (
                "lib/base.py",
                "class Base:\n    @staticmethod\n    def load(): ...\n    @classmethod\n    def hidden(cls): ...\n",
            ),
            (
                "lib/branches.py",
                "import sys\nfrom lib.base import Base\nif len(sys.argv) > 1:\n    class C:\n        @classmethod\n        def first(cls): ...\nelse:\n    class C: ...\nclass Child(C, Base): ...\n",
            ),
            ("lib/data/plain.py", ""),
        ] {
            write_file(&tmp.path().join(path), text);
        }
        let (db, config) = database(tmp.path());
        let shown = |owner: &str| {
            let members = target_members(&db, config, owner).into_iter();
            let members: Vec<String> = members
                .map(|(name, kind)| format!("{name} {kind:?}"))
                .collect();
            members.join(", ")
        };
        assert_eq!(
            shown("lib"),
            "Linear Class, base Module, branches Module, build Function, data Module, layers Module"
        );
        assert_eq!(shown("lib.layers"), "Linear Class, helper Function");
        assert_eq!(shown("lib.data"), "plain Module");
        for class in ["lib.Linear", "lib.layers.Linear"] {
            assert_eq!(shown(class), "Config Class, load Method, make Method");
        }
        assert_eq!(shown("lib.branches.C"), "");
        assert_eq!(shown("lib.branches.Child"), "hidden Method, load Method");
        assert_eq!(shown("lib.layers.helper"), "");
        assert_eq!(shown("nothing"), "");
        let top = target_members(&db, config, "");
        assert_eq!(top.get("lib"), Some(&MemberKind::Module));
        assert_eq!(top.get("collections"), Some(&MemberKind::StandardModule));
    }
}
