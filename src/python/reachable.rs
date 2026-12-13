//! The definitions in one file that apply to the program's Python version and
//! platform.
//!
//! Stubs declare much of their API under `if sys.version_info` and
//! `if sys.platform` branches. ty evaluates those conditions, so a scope's
//! definitions are read through its reachability analysis rather than off the
//! AST: a method declared under `if sys.version_info >= (3, 12):` is found on
//! 3.12 and not on 3.10. A definition under a condition ty cannot decide is
//! kept. ty treats `TYPE_CHECKING` as true, so a definition reachable only
//! when it is false, such as one in the `else:` of `if TYPE_CHECKING:`, is
//! not found.

use ruff_db::files::File;
use ruff_db::parsed::{ParsedModuleRef, parsed_module};
use ruff_python_ast::statement_visitor::{StatementVisitor, walk_stmt};
use ruff_python_ast::{self as ast, Stmt};
use ruff_text_size::Ranged;
use ty_module_resolver::ResolverEnvironment;
use ty_python_core::definition::{Definition, DefinitionKind};
use ty_python_core::scope::{NodeWithScopeRef, ScopeId};
use ty_python_core::{ProgramFile, SemanticIndex, global_scope, semantic_index};
use ty_python_semantic::embed::reachable_definitions;

use super::classify::program;

/// A parsed file, with ty's semantic index of it.
pub(super) struct FileDefinitions<'db> {
    db: &'db dyn ty_python_semantic::Db,
    program_file: ProgramFile<'db>,
    index: &'db SemanticIndex<'db>,
    /// The parse ty's semantic index is built from, so its definitions point
    /// into it.
    parsed: ParsedModuleRef,
}

impl<'db> FileDefinitions<'db> {
    pub(super) fn new(
        db: &'db dyn ty_python_semantic::Db,
        file: File,
        environment: ResolverEnvironment<'db>,
    ) -> Self {
        let program_file = ProgramFile::new(db, file, program(db, environment));
        Self {
            db,
            program_file,
            index: semantic_index(db, program_file),
            parsed: parsed_module(db, program_file.python_file(db)).load(db),
        }
    }

    pub(super) fn program_file(&self) -> ProgramFile<'db> {
        self.program_file
    }

    pub(super) fn parsed(&self) -> &ParsedModuleRef {
        &self.parsed
    }

    pub(super) fn module_scope(&self) -> ScopeId<'db> {
        global_scope(self.db, self.program_file)
    }

    /// The scope of `class`'s body.
    pub(super) fn class_scope(&self, class: &ast::StmtClassDef) -> ScopeId<'db> {
        self.index
            .node_scope(NodeWithScopeRef::Class(class))
            .to_scope_id(self.db, self.program_file)
    }

    /// The definitions of `name` in `scope` that may be reachable, in source
    /// order. Imports are not followed.
    pub(super) fn definitions(&self, scope: ScopeId<'db>, name: &str) -> Vec<Definition<'db>> {
        reachable_definitions(self.db, scope, name)
    }

    /// The node each of `definitions` is a definition of, where `node` picks
    /// it out of the definition's kind.
    fn nodes<'s, T>(
        &'s self,
        definitions: Vec<Definition<'db>>,
        node: impl Fn(&DefinitionKind<'db>, &'s ParsedModuleRef) -> Option<&'s T>,
    ) -> Vec<&'s T> {
        definitions
            .into_iter()
            .filter_map(|definition| node(definition.kind(self.db), &self.parsed))
            .collect()
    }

    /// The reachable `def` statements of `name` in `scope`, in source order.
    pub(super) fn functions(&self, scope: ScopeId<'db>, name: &str) -> Vec<&ast::StmtFunctionDef> {
        self.nodes(self.definitions(scope, name), |kind, parsed| match kind {
            DefinitionKind::Function(function) => Some(function.node(parsed)),
            _ => None,
        })
    }

    /// The reachable `class` statements of `name` in `scope`, in source order.
    pub(super) fn classes(&self, scope: ScopeId<'db>, name: &str) -> Vec<&ast::StmtClassDef> {
        self.nodes(self.definitions(scope, name), |kind, parsed| match kind {
            DefinitionKind::Class(class) => Some(class.node(parsed)),
            _ => None,
        })
    }

    /// The reachable imports at module level that bind `name` at runtime, in
    /// source order: not those in an `if TYPE_CHECKING:` block.
    pub(super) fn runtime_imports(&self, name: &str) -> Vec<Import<'_>> {
        self.definitions(self.module_scope(), name)
            .into_iter()
            .filter(|definition| {
                !self.index.is_in_type_checking_block(
                    definition.file_scope(self.db),
                    definition.full_range(self.db, &self.parsed).range(),
                )
            })
            .filter_map(|definition| match definition.kind(self.db) {
                DefinitionKind::Import(import) => Some(Import::Module(import.alias(&self.parsed))),
                DefinitionKind::ImportFrom(import) => Some(Import::From(
                    import.import(&self.parsed),
                    import.alias(&self.parsed),
                )),
                _ => None,
            })
            .collect()
    }

    /// The reachable `from ... import *` statements at module level that bind
    /// `name`, in source order. ty binds a name to a star import only when the
    /// imported module exports it.
    pub(super) fn star_imports(&self, name: &str) -> Vec<&ast::StmtImportFrom> {
        self.nodes(
            self.definitions(self.module_scope(), name),
            |kind, parsed| match kind {
                DefinitionKind::StarImport(star) => Some(star.import(parsed)),
                _ => None,
            },
        )
    }

    /// The first result of `find` over the file's scopes: the module's, then
    /// the class and function bodies nested in it, depth-first in source
    /// order. A body whose `class` or `def` cannot be reached for the
    /// program's version and platform is skipped.
    pub(super) fn find_in_scopes<T>(
        &self,
        mut find: impl FnMut(ScopeId<'db>) -> Option<T>,
    ) -> Option<T> {
        self.search(self.module_scope(), self.parsed.suite(), &mut find)
    }

    fn search<'s, T>(
        &'s self,
        scope: ScopeId<'db>,
        body: &'s [Stmt],
        find: &mut impl FnMut(ScopeId<'db>) -> Option<T>,
    ) -> Option<T> {
        if let Some(found) = find(scope) {
            return Some(found);
        }
        let mut nested = NestedScopes::default();
        nested.visit_body(body);
        for stmt in nested.0 {
            let (name, node, body, definition) = match stmt {
                Stmt::ClassDef(class) => (
                    &class.name,
                    NodeWithScopeRef::Class(class),
                    &class.body,
                    self.index.expect_single_definition(class),
                ),
                Stmt::FunctionDef(function) => (
                    &function.name,
                    NodeWithScopeRef::Function(function),
                    &function.body,
                    self.index.expect_single_definition(function),
                ),
                _ => continue,
            };
            if !self.definitions(scope, name).contains(&definition) {
                continue;
            }
            let nested_scope = self
                .index
                .node_scope(node)
                .to_scope_id(self.db, self.program_file);
            if let Some(found) = self.search(nested_scope, body, find) {
                return Some(found);
            }
        }
        None
    }
}

/// An import statement's alias that binds a name.
pub(super) enum Import<'a> {
    /// `import module` or `import module as name`.
    Module(&'a ast::Alias),
    /// `from module import name`, possibly with an `as` name.
    From(&'a ast::StmtImportFrom, &'a ast::Alias),
}

/// The `class` and `def` statements directly in a body, including those under
/// `if`, `try` and other compound statements, but not inside another scope.
#[derive(Default)]
struct NestedScopes<'a>(Vec<&'a Stmt>);

impl<'a> StatementVisitor<'a> for NestedScopes<'a> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        match stmt {
            Stmt::ClassDef(_) | Stmt::FunctionDef(_) => self.0.push(stmt),
            _ => walk_stmt(self, stmt),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ruff_python_ast::PythonVersion;
    use tempfile::TempDir;

    use crate::python::environment::resolver_environment_from_parts;
    use crate::python::extract::{ClassAttribute, extract_class_attribute};
    use crate::python::model::{DefinitionInfo, FunctionSignature};
    use crate::python::resolve::extract_definition_info;
    use crate::python::test_support::{system_file, system_path, test_db, write_file};

    /// What `target` resolves to on `version`, with `roots` as the first-party
    /// search roots.
    fn resolve(target: &str, roots: &[PathBuf], version: PythonVersion) -> DefinitionInfo {
        let db = test_db();
        let environment = resolver_environment_from_parts(
            &db,
            roots.iter().map(|root| system_path(root)).collect(),
            Vec::new(),
            None,
            version,
        );
        extract_definition_info(&db, target, environment)
            .unwrap_or_else(|err| panic!("{target} should resolve on {version}: {err:?}"))
            .definition_info
    }

    fn parameter_names(signature: &FunctionSignature) -> Vec<&str> {
        signature
            .parameters
            .iter()
            .map(|parameter| parameter.name.as_str())
            .collect()
    }

    /// `exists` is declared under `if sys.version_info >= (3, 12):` / `else:`
    /// in `Path`'s body.
    #[test]
    fn test_method_follows_the_python_version() {
        let exists = |version| match resolve("pathlib.Path.exists", &[], version) {
            DefinitionInfo::Method(method) => method.signature,
            other => panic!("expected a method, got {other:?}"),
        };
        assert_eq!(parameter_names(&exists(PythonVersion::PY310)), ["self"]);
        assert_eq!(
            parameter_names(&exists(PythonVersion::PY313)),
            ["self", "follow_symlinks"]
        );
    }

    /// Every `Popen.__init__` overload is under a version branch: 3.11 adds
    /// `process_group`.
    #[test]
    fn test_constructor_overloads_under_a_version_branch() {
        let init = |version| match resolve("subprocess.Popen", &[], version) {
            DefinitionInfo::Class(class) => {
                class.init_signature.expect("Popen should have an __init__")
            }
            other => panic!("expected a class, got {other:?}"),
        };
        for (version, has_process_group) in
            [(PythonVersion::PY310, false), (PythonVersion::PY313, true)]
        {
            let init = init(version);
            assert!(init.is_overloaded, "{version}");
            assert!(!init.overloads.is_empty(), "{version}");
            for overload in &init.overloads {
                let names = parameter_names(overload);
                assert!(names.contains(&"pipesize"), "{version}");
                assert_eq!(
                    names.contains(&"process_group"),
                    has_process_group,
                    "{version}"
                );
            }
        }
    }

    const BRANCHES: &str = "\
import sys

if sys.version_info >= (3, 12):
    def f(new): ...
    class Holder:
        inner = int
else:
    def f(old): ...
    class Holder:
        inner = str

if FLAG:
    def g(flagged): ...

class Model:
    if sys.version_info >= (3, 12):
        def method(self, new): ...
        value = int
    else:
        def method(self, old): ...
        value = str
";

    fn branches() -> (TempDir, PathBuf) {
        let dir = TempDir::new().expect("tempdir");
        write_file(&dir.path().join("branches.py"), BRANCHES);
        let root = dir.path().to_path_buf();
        (dir, root)
    }

    #[test]
    fn test_module_function_and_method_follow_the_python_version() {
        let (_dir, root) = branches();
        let roots = [root];
        for (version, expected) in [(PythonVersion::PY311, "old"), (PythonVersion::PY312, "new")] {
            match resolve("branches.f", &roots, version) {
                DefinitionInfo::Function(signature) => {
                    assert_eq!(parameter_names(&signature), [expected], "{version}");
                }
                other => panic!("expected a function, got {other:?}"),
            }
            match resolve("branches.Model.method", &roots, version) {
                DefinitionInfo::Method(method) => {
                    assert_eq!(
                        parameter_names(&method.signature),
                        ["self", expected],
                        "{version}"
                    );
                }
                other => panic!("expected a method, got {other:?}"),
            }
        }
    }

    /// A definition under a condition ty cannot decide may exist, so it is
    /// found.
    #[test]
    fn test_definition_under_an_undecided_condition_is_found() {
        let (_dir, root) = branches();
        match resolve("branches.g", &[root], PythonVersion::PY313) {
            DefinitionInfo::Function(signature) => {
                assert_eq!(parameter_names(&signature), ["flagged"]);
            }
            other => panic!("expected a function, got {other:?}"),
        }
    }

    #[test]
    fn test_class_attribute_follows_the_python_version() {
        let (_dir, root) = branches();
        for (version, expected) in [(PythonVersion::PY311, "str"), (PythonVersion::PY312, "int")] {
            let db = test_db();
            let environment = resolver_environment_from_parts(
                &db,
                vec![system_path(&root)],
                Vec::new(),
                None,
                version,
            );
            let file = system_file(&db, &root.join("branches.py"));
            for class in ["Model", "Holder"] {
                let attribute = if class == "Model" { "value" } else { "inner" };
                match extract_class_attribute(&db, file, class, attribute, environment) {
                    ClassAttribute::Found(info) => {
                        assert_eq!(info.value, expected, "{class} on {version}");
                    }
                    _ => panic!("{class}.{attribute} should be found on {version}"),
                }
            }
        }
    }

    /// A compatibility shim imports a name on newer versions and defines it on
    /// older ones.
    #[test]
    fn test_import_in_a_version_branch_is_followed() {
        let dir = TempDir::new().expect("tempdir");
        write_file(
            &dir.path().join("compat.py"),
            "import sys\n\
             if sys.version_info >= (3, 12):\n    from real import helper\n\
             else:\n    def helper(old): ...\n",
        );
        write_file(&dir.path().join("real.py"), "def helper(new): ...\n");
        let roots = [dir.path().to_path_buf()];
        for (version, expected) in [(PythonVersion::PY311, "old"), (PythonVersion::PY312, "new")] {
            match resolve("compat.helper", &roots, version) {
                DefinitionInfo::Function(signature) => {
                    assert_eq!(parameter_names(&signature), [expected], "{version}");
                }
                other => panic!("expected a function, got {other:?}"),
            }
        }
    }

    /// In a stub, `from x import Y` does not re-export `Y`, so ty binds no name
    /// to a star import of it. Hydra imports the module, where it exists.
    #[test]
    fn test_star_import_of_a_stub_import_is_followed() {
        let dir = TempDir::new().expect("tempdir");
        write_file(
            &dir.path().join("spkg/__init__.pyi"),
            "from .impl import *\n",
        );
        write_file(
            &dir.path().join("spkg/impl.pyi"),
            "from spkg._core import Thing\n",
        );
        write_file(&dir.path().join("spkg/_core.pyi"), "class Thing: ...\n");
        assert!(matches!(
            resolve(
                "spkg.Thing",
                &[dir.path().to_path_buf()],
                PythonVersion::PY313
            ),
            DefinitionInfo::Class(_)
        ));
    }

    const NESTED: &str = "\
import sys

class Outer:
    if sys.version_info >= (3, 12):
        class Inner:
            def method(self, new): ...
    else:
        class Inner:
            def method(self, old): ...

class Model:
    def method(self, nested): ...

def method(top): ...
";

    /// Of a nested class declared in both branches, only the one for the
    /// version applies, so the bare name is not ambiguous.
    #[test]
    fn test_nested_class_in_a_version_branch() {
        let dir = TempDir::new().expect("tempdir");
        write_file(&dir.path().join("nested.py"), NESTED);
        match resolve(
            "nested.Outer.Inner.method",
            &[dir.path().to_path_buf()],
            PythonVersion::PY311,
        ) {
            DefinitionInfo::Method(method) => {
                assert_eq!(parameter_names(&method.signature), ["self", "old"]);
            }
            other => panic!("expected a method, got {other:?}"),
        }
    }

    /// A module-level definition wins over a method of the same name.
    #[test]
    fn test_module_level_definition_wins_over_a_nested_one() {
        let dir = TempDir::new().expect("tempdir");
        write_file(&dir.path().join("nested.py"), NESTED);
        match resolve(
            "nested.method",
            &[dir.path().to_path_buf()],
            PythonVersion::PY313,
        ) {
            DefinitionInfo::Function(signature) => {
                assert_eq!(parameter_names(&signature), ["top"]);
            }
            other => panic!("expected a function, got {other:?}"),
        }
    }
}
