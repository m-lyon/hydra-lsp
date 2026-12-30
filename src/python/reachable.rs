//! The definitions in one file that apply to the program's Python version and
//! platform.
//!
//! Stubs declare much of their API under `if sys.version_info` and
//! `if sys.platform` branches. ty evaluates those conditions, so a scope's
//! definitions are read through its reachability analysis rather than off the
//! AST.

use std::ops::ControlFlow;

use ruff_db::files::File;
use ruff_db::parsed::{ParsedModuleRef, parsed_module};
use ruff_python_ast::statement_visitor::{StatementVisitor, walk_stmt};
use ruff_python_ast::{self as ast, Stmt};
use ruff_text_size::{Ranged, TextRange, TextSize};
use ty_module_resolver::ResolverEnvironment;
use ty_python_core::definition::{Definition, DefinitionKind};
use ty_python_core::scope::{NodeWithScopeRef, ScopeId};
use ty_python_core::{ProgramFile, SemanticIndex, global_scope, semantic_index};
use ty_python_semantic::embed::reachable_definitions;

use super::environment::program_for_environment;

/// `file` parsed under the `PythonFile` key that ty's semantic index for
/// `environment` reads, so the two share one parse.
pub(super) fn parsed_file(
    db: &dyn ty_python_semantic::Db,
    file: File,
    environment: ResolverEnvironment<'_>,
) -> ParsedModuleRef {
    let program_file = ProgramFile::new(db, file, program_for_environment(db, environment));
    parsed_module(db, program_file.python_file(db)).load(db)
}

/// [`parsed_file`] for the environment of `config`.
pub(crate) fn parsed_file_for_config(
    db: &dyn ty_python_semantic::Db,
    config: super::environment::PythonConfig,
    file: File,
) -> ParsedModuleRef {
    parsed_file(
        db,
        file,
        super::environment::resolver_environment(db, config),
    )
}

/// A parsed file, with ty's semantic index of it.
pub(crate) struct FileDefinitions<'db> {
    db: &'db dyn ty_python_semantic::Db,
    program_file: ProgramFile<'db>,
    index: &'db SemanticIndex<'db>,
    parsed: ParsedModuleRef,
}

impl<'db> FileDefinitions<'db> {
    pub(crate) fn new(
        db: &'db dyn ty_python_semantic::Db,
        file: File,
        environment: ResolverEnvironment<'db>,
    ) -> Self {
        let program_file = ProgramFile::new(db, file, program_for_environment(db, environment));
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

    pub(crate) fn parsed(&self) -> &ParsedModuleRef {
        &self.parsed
    }

    pub(crate) fn module_scope(&self) -> ScopeId<'db> {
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
    pub(crate) fn definitions(&self, scope: ScopeId<'db>, name: &str) -> Vec<Definition<'db>> {
        reachable_definitions(self.db, scope, name)
    }

    /// The ranges of `name` where a statement may give it a value in `scope`. A star import does
    /// not have the name, and neither has `from .name import other`.
    pub(super) fn name_ranges(&self, scope: ScopeId<'db>, name: &str) -> Vec<TextRange> {
        let definitions = self.definitions(scope, name).into_iter();
        let ranges = definitions.filter_map(|definition| match definition.kind(self.db) {
            DefinitionKind::StarImport(_) | DefinitionKind::ImportFromSubmodule(_) => None,
            DefinitionKind::Import(import) => Some(bound_name(import.alias(&self.parsed))),
            DefinitionKind::ImportFrom(import) => Some(bound_name(import.alias(&self.parsed))),
            kind => Some(kind.target_range(&self.parsed)),
        });
        ranges.collect()
    }

    /// The names that `scope` binds, also those that are not reachable.
    pub(super) fn names(&self, scope: ScopeId<'db>) -> Vec<String> {
        let table = self.index.place_table(scope.file_scope_id(self.db));
        table
            .symbols()
            .filter(|symbol| symbol.is_bound())
            .map(|symbol| symbol.name().to_string())
            .collect()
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

    /// The reachable `def` statements of `name` in `scope`, in source order, without a plain one
    /// that a later statement replaces. The parts of an overload set or a property have decorators.
    pub(super) fn functions(&self, scope: ScopeId<'db>, name: &str) -> Vec<&ast::StmtFunctionDef> {
        let definitions = self.definitions(scope, name);
        let functions = self.nodes(definitions, |kind, parsed| match kind {
            DefinitionKind::Function(function) => Some(function.node(parsed)),
            _ => None,
        });
        self.without_replaced(scope, name, functions, |it| it.decorator_list.is_empty())
    }

    /// The reachable `class` statements of `name` in `scope`, in source order, without one that a
    /// later statement replaces.
    pub(crate) fn classes(&self, scope: ScopeId<'db>, name: &str) -> Vec<&ast::StmtClassDef> {
        let definitions = self.definitions(scope, name);
        let classes = self.nodes(definitions, |kind, parsed| match kind {
            DefinitionKind::Class(class) => Some(class.node(parsed)),
            _ => None,
        });
        self.without_replaced(scope, name, classes, |_| true)
    }

    /// Whether `name` can have the value of one of several statements at the end of `scope`, such as
    /// one in each branch of an `if` with a test that ty cannot evaluate.
    pub(crate) fn is_uncertain(&self, scope: ScopeId<'db>, name: &str) -> bool {
        self.last_definitions(scope, name).len() > 1
    }

    /// The reachable definitions that can give `name` its value at the end of `scope`.
    fn last_definitions(&self, scope: ScopeId<'db>, name: &str) -> Vec<Definition<'db>> {
        let file_scope = scope.file_scope_id(self.db);
        let Some(symbol) = self.index.place_table(file_scope).symbol_id(name) else {
            return Vec::new();
        };
        let bindings = self
            .index
            .use_def_map(file_scope)
            .end_of_scope_symbol_bindings(symbol);
        let last: Vec<_> = bindings
            .filter_map(|binding| binding.binding.definition())
            .collect();
        let mut definitions = self.definitions(scope, name);
        definitions.retain(|definition| last.contains(definition));
        definitions
    }

    /// `statements`, without those that `can_replace` accepts and that do not give `name` its value
    /// at the end of `scope`. All of them if none does, as after `name = decorate(name)`.
    fn without_replaced<'s, T: Ranged>(
        &self,
        scope: ScopeId<'db>,
        name: &str,
        statements: Vec<&'s T>,
        can_replace: impl Fn(&T) -> bool,
    ) -> Vec<&'s T> {
        if statements.len() < 2 {
            return statements;
        }
        let last = self.last_definitions(scope, name).into_iter();
        let last: Vec<TextRange> = last
            .map(|definition| definition.full_range(self.db, &self.parsed).range())
            .collect();
        let is_last = |statement: &T| last.contains(&statement.range());
        if !statements.iter().any(|it| is_last(it)) {
            return statements;
        }
        let kept = statements.into_iter();
        kept.filter(|it| is_last(it) || !can_replace(it)).collect()
    }

    /// Whether the module scope may bind `name` at all: by a definition, an
    /// assignment or an import.
    pub(super) fn binds(&self, name: &str) -> bool {
        !self.definitions(self.module_scope(), name).is_empty()
    }

    /// Whether a `def` or `class` statement at module level may define
    /// `name`.
    pub(super) fn defines_class_or_function(&self, name: &str) -> bool {
        self.definitions(self.module_scope(), name)
            .iter()
            .any(|definition| {
                matches!(
                    definition.kind(self.db),
                    DefinitionKind::Function(_) | DefinitionKind::Class(_)
                )
            })
    }

    /// The reachable imports at module level that bind `name`, in source order,
    /// including those in an `if TYPE_CHECKING:` block.
    pub(super) fn imports(&self, name: &str) -> Vec<Import<'_>> {
        self.definitions(self.module_scope(), name)
            .into_iter()
            .filter_map(|definition| self.import(definition))
            .collect()
    }

    /// The reachable imports at module level that bind `name` at runtime, in
    /// source order: not those in an `if TYPE_CHECKING:` block. ty does not
    /// see a guard spelled through an alias, such as `if TC:` after
    /// `from typing import TYPE_CHECKING as TC`, so callers filter those.
    pub(super) fn runtime_imports(&self, name: &str) -> Vec<Import<'_>> {
        self.definitions(self.module_scope(), name)
            .into_iter()
            .filter(|definition| {
                !self.index.is_in_type_checking_block(
                    definition.file_scope(self.db),
                    definition.full_range(self.db, &self.parsed).range(),
                )
            })
            .filter_map(|definition| self.import(definition))
            .collect()
    }

    /// The ranges of the imports at module level that can give `name` its value at the end of the
    /// module: of an alias, or of a whole star import.
    pub(super) fn last_imports(&self, name: &str) -> Vec<TextRange> {
        let last = self.last_definitions(self.module_scope(), name).into_iter();
        last.filter_map(|definition| match definition.kind(self.db) {
            DefinitionKind::StarImport(star) => Some(star.import(&self.parsed).range()),
            _ => Some(self.import(definition)?.alias().range()),
        })
        .collect()
    }

    fn import(&self, definition: Definition<'db>) -> Option<Import<'_>> {
        match definition.kind(self.db) {
            DefinitionKind::Import(import) => Some(Import::Module(import.alias(&self.parsed))),
            DefinitionKind::ImportFrom(import) => Some(Import::From(
                import.import(&self.parsed),
                import.alias(&self.parsed),
            )),
            _ => None,
        }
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

    /// The first result of `find` over the scopes that may define `name`.
    /// When the module scope binds `name`, that is the only scope searched,
    /// so a method or nested class of the same name does not stand in for
    /// it. Otherwise the search goes on into nested bodies, as
    /// [`Self::find_in_scopes`] does.
    pub(crate) fn find_for_name<T>(
        &self,
        name: &str,
        mut find: impl FnMut(ScopeId<'db>) -> Option<T>,
    ) -> Option<T> {
        if self.binds(name) {
            find(self.module_scope())
        } else {
            self.find_in_scopes(find)
        }
    }

    /// The first reachable `class` statement of `name`.
    pub(super) fn class_statement(&self, name: &str) -> Option<&ast::StmtClassDef> {
        self.class_statements(name).into_iter().next()
    }

    /// The `class` statements that can give `name` its value: one, or one for each branch.
    pub(super) fn class_statements(&self, name: &str) -> Vec<&ast::StmtClassDef> {
        let found = self.find_for_name(name, |scope| {
            let classes = self.classes(scope, name);
            (!classes.is_empty()).then_some(classes)
        });
        found.unwrap_or_default()
    }

    /// See [`Self::is_uncertain`].
    pub(super) fn is_class_uncertain(&self, name: &str) -> bool {
        let find = |scope| (!self.classes(scope, name).is_empty()).then_some(scope);
        let scope = self.find_for_name(name, find);
        scope.is_some_and(|scope| self.is_uncertain(scope, name))
    }

    /// The number of reachable `class` statements named `name` in all the
    /// file's scopes.
    pub(super) fn count_classes(&self, name: &str) -> usize {
        let mut count = 0;
        let _: ControlFlow<()> =
            self.search(self.module_scope(), self.parsed.suite(), &mut |scope| {
                count += self.classes(scope, name).len();
                ControlFlow::Continue(())
            });
        count
    }

    /// The first result of `find` over the file's scopes: the module's, then
    /// the class and function bodies nested in it, depth-first in source
    /// order. A body whose `class` or `def` cannot be reached for the
    /// program's version and platform is skipped.
    fn find_in_scopes<T>(&self, mut find: impl FnMut(ScopeId<'db>) -> Option<T>) -> Option<T> {
        match self.search(self.module_scope(), self.parsed.suite(), &mut |scope| {
            find(scope).map_or(ControlFlow::Continue(()), ControlFlow::Break)
        }) {
            ControlFlow::Break(found) => Some(found),
            ControlFlow::Continue(()) => None,
        }
    }

    /// Visit `scope`, then the reachable scopes nested in `body`, in the
    /// order [`Self::find_in_scopes`] describes, until `visit` breaks.
    fn search<'s, T>(
        &'s self,
        scope: ScopeId<'db>,
        body: &'s [Stmt],
        visit: &mut impl FnMut(ScopeId<'db>) -> ControlFlow<T>,
    ) -> ControlFlow<T> {
        visit(scope)?;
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
            self.search(nested_scope, body, visit)?;
        }
        ControlFlow::Continue(())
    }
}

/// The name that `alias` binds, without the rest of a dotted module.
fn bound_name(alias: &ast::Alias) -> TextRange {
    let bound = alias.asname.as_ref().unwrap_or(&alias.name);
    let name = bound.as_str();
    let length = name.split('.').next().unwrap_or(name).len();
    TextRange::at(
        bound.start(),
        TextSize::try_from(length).unwrap_or_default(),
    )
}

/// An import statement's alias that binds a name.
pub(super) enum Import<'a> {
    /// `import module` or `import module as name`.
    Module(&'a ast::Alias),
    /// `from module import name`, possibly with an `as` name.
    From(&'a ast::StmtImportFrom, &'a ast::Alias),
}

impl<'a> Import<'a> {
    pub(super) fn alias(&self) -> &'a ast::Alias {
        match self {
            Import::Module(alias) | Import::From(_, alias) => alias,
        }
    }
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
    use crate::python::test_support::{
        expect_class, expect_function, expect_method, system_file, system_path, test_db, write_file,
    };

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
        let exists =
            |version| expect_method(resolve("pathlib.Path.exists", &[], version)).signature;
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
        let init = |version| {
            expect_class(resolve("subprocess.Popen", &[], version))
                .init_signature
                .expect("Popen should have an __init__")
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
            let function = expect_function(resolve("branches.f", &roots, version));
            assert_eq!(parameter_names(&function), [expected], "{version}");
            let method = expect_method(resolve("branches.Model.method", &roots, version));
            assert_eq!(
                parameter_names(&method.signature),
                ["self", expected],
                "{version}"
            );
        }
    }

    /// A definition under a condition ty cannot decide may exist, so it is
    /// found.
    #[test]
    fn test_definition_under_an_undecided_condition_is_found() {
        let (_dir, root) = branches();
        let function = expect_function(resolve("branches.g", &[root], PythonVersion::PY313));
        assert_eq!(parameter_names(&function), ["flagged"]);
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
            let function = expect_function(resolve("compat.helper", &roots, version));
            assert_eq!(parameter_names(&function), [expected], "{version}");
        }
    }

    #[test]
    fn test_type_checking_import_in_a_version_branch_is_followed() {
        let dir = TempDir::new().expect("tempdir");
        write_file(
            &dir.path().join("lazy/__init__.py"),
            "import sys\nfrom typing import TYPE_CHECKING\n\
             if TYPE_CHECKING:\n    \
                 if sys.version_info >= (3, 12):\n        from ._new import helper\n    \
                 else:\n        from ._old import helper\n\
             else:\n    sys.modules[__name__] = make_lazy_module()\n",
        );
        write_file(&dir.path().join("lazy/_new.py"), "def helper(new): ...\n");
        write_file(&dir.path().join("lazy/_old.py"), "def helper(old): ...\n");
        let roots = [dir.path().to_path_buf()];
        for (version, expected) in [(PythonVersion::PY311, "old"), (PythonVersion::PY312, "new")] {
            let function = expect_function(resolve("lazy.helper", &roots, version));
            assert_eq!(parameter_names(&function), [expected], "{version}");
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
        expect_class(resolve(
            "spkg.Thing",
            &[dir.path().to_path_buf()],
            PythonVersion::PY313,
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
        let method = expect_method(resolve(
            "nested.Outer.Inner.method",
            &[dir.path().to_path_buf()],
            PythonVersion::PY311,
        ));
        assert_eq!(parameter_names(&method.signature), ["self", "old"]);
    }

    /// A module-level definition wins over a method of the same name.
    #[test]
    fn test_module_level_definition_wins_over_a_nested_one() {
        let dir = TempDir::new().expect("tempdir");
        write_file(&dir.path().join("nested.py"), NESTED);
        let function = expect_function(resolve(
            "nested.method",
            &[dir.path().to_path_buf()],
            PythonVersion::PY313,
        ));
        assert_eq!(parameter_names(&function), ["top"]);
    }

    /// A name the module binds, by an import or as a class, is not looked up
    /// in nested bodies, so a method of the same name does not stand in for
    /// it.
    #[test]
    fn test_module_level_binding_hides_nested_definitions() {
        let dir = TempDir::new().expect("tempdir");
        write_file(
            &dir.path().join("shim.py"),
            "from real import helper\n\
             \n\
             class Thing: ...\n\
             \n\
             class Holder:\n    \
                 def helper(self): ...\n    \
                 def Thing(self): ...\n",
        );
        write_file(&dir.path().join("real.py"), "def helper(real): ...\n");
        let roots = [dir.path().to_path_buf()];
        let function = expect_function(resolve("shim.helper", &roots, PythonVersion::PY313));
        assert_eq!(parameter_names(&function), ["real"]);
        expect_class(resolve("shim.Thing", &roots, PythonVersion::PY313));
    }

    /// Python uses the last of two plain definitions. The first of two branches is
    /// uncertain.
    #[test]
    fn test_a_later_definition_replaces_an_earlier_one() {
        let dir = TempDir::new().expect("tempdir");
        write_file(
            &dir.path().join("again.py"),
            "def function(old): ...\n\
             def function(new): ...\n\
             class Holder:\n    \
                 def method(self, old): ...\n\
             class Holder:\n    \
                 def method(self, older): ...\n    \
                 def method(self, new): ...\n\
             if FAST:\n    \
                 def branch(first): ...\n\
             else:\n    \
                 def branch(second): ...\n\
             def wrapped(inner): ...\n\
             wrapped = decorate(wrapped)\n",
        );
        let roots = [dir.path().to_path_buf()];
        let resolve = |target: &str| resolve(target, &roots, PythonVersion::PY313);
        for (name, parameter, is_uncertain) in [
            ("function", "new", false),
            ("branch", "first", true),
            ("wrapped", "inner", false),
        ] {
            let function = expect_function(resolve(&format!("again.{name}")));
            assert_eq!(parameter_names(&function), [parameter]);
            assert_eq!(function.is_uncertain, is_uncertain, "{name}");
        }
        let method = expect_method(resolve("again.Holder.method"));
        assert_eq!(parameter_names(&method.signature), ["self", "new"]);
    }
}
