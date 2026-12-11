//! Mapping a definition in a stub to the runtime implementation it stands for.
//!
//! Signatures come from the stub, as a type checker reads them. Go-to-definition
//! and, when the stub has none, the docstring come from the implementation, as
//! in ty's own hover and go-to-definition. That covers a typeshed stub and the
//! interpreter's stdlib source behind it, a `.pyi` beside its `.py`, and a
//! `<name>-stubs` package and the package it stubs.
//!
//! The mapping itself is ty's [`map_stub_definition`]. It needs the stub's
//! definition as a ty [`Definition`], so this finds the statement hydrust
//! extracted and asks ty's semantic index for its definition.

use ruff_db::files::File;
use ruff_db::parsed::{ParsedModuleRef, parsed_module};
use ruff_db::source::{line_index, source_text};
use ruff_python_ast::visitor::source_order::{self, SourceOrderVisitor, TraversalSignal};
use ruff_python_ast::{self as ast, AnyNodeRef};
use ruff_source_file::{OneIndexed, PositionEncoding, SourceLocation};
use ruff_text_size::{Ranged, TextSize};
use ty_module_resolver::{ResolverEnvironment, ResolverFile, stub_file_to_real_module};
use ty_python_core::{ProgramFile, semantic_index};
use ty_python_semantic::{ResolvedDefinition as TyDefinition, map_stub_definition};

use super::model::{ResolvedDefinition, SourceDefinition};

use super::modules::SymbolName;

use super::classify::{classify_definition, classify_signature, program};
use super::extract::{extract_class_info, extract_method_info, source_range};
use super::model::{DefinitionInfo, MethodInfo, ResolveError, SourcePosition};
use super::mro::{ClassKey, class_defining_method};
use super::resolve::extract_definition_info;

/// [`extract_definition_info`], with the definition's runtime implementation
/// when it was found in a stub.
pub(crate) fn definition_with_source<'db>(
    db: &'db dyn ty_python_semantic::Db,
    target: &str,
    environment: ResolverEnvironment<'db>,
) -> Result<ResolvedDefinition, ResolveError> {
    let mut definition = extract_definition_info(db, target, environment)?;
    classify_definition(db, &mut definition, environment);
    if let Some((source, docstring)) = implementation(db, &definition, environment) {
        if let Some(docstring) = docstring {
            match &mut definition.definition_info {
                // The implementation's own docstring wins over one the stub
                // class only inherits from a base.
                DefinitionInfo::Class(class)
                    if extract_class_info(
                        db,
                        definition.file,
                        &class.name,
                        environment.python_version(db),
                    )
                    .is_some_and(|own| own.docstring.is_none()) =>
                {
                    class.docstring = Some(docstring);
                }
                info => info.fill_missing_docstring(docstring),
            }
        }
        definition.source = Some(source);
    }
    Ok(definition)
}

type Implementation = (SourceDefinition, Option<String>);

/// Where `definition`'s implementation is, and its docstring, if any. `None`
/// when `definition` is not in a stub or nothing on disk implements it, as for
/// a module compiled into the interpreter such as `builtins`.
fn implementation(
    db: &dyn ty_python_semantic::Db,
    definition: &ResolvedDefinition,
    environment: ResolverEnvironment<'_>,
) -> Option<Implementation> {
    let stub = definition.file;
    if !stub.is_stub(db) {
        return None;
    }
    let start = definition.definition_info.range().start;
    map_definition_at(db, stub, start, environment).or_else(|| match &definition.definition_info {
        DefinitionInfo::Method(method) => inherited_implementation(db, stub, method, environment),
        _ => None,
    })
}

/// The implementation of a method the stub declares on its class but the
/// implementation inherits from a base.
fn inherited_implementation(
    db: &dyn ty_python_semantic::Db,
    stub: File,
    method: &MethodInfo,
    environment: ResolverEnvironment<'_>,
) -> Option<Implementation> {
    let python_version = environment.python_version(db);
    let class = extract_class_info(db, stub, &method.class_name, python_version)?;
    let (class_source, _) = map_definition_at(db, stub, class.range.start, environment)?;
    let defining = class_defining_method(
        db,
        ClassKey::new(db, class_source.file, method.class_name.as_str()),
        SymbolName::new(db, method.method_name.clone()),
        environment,
    )?;
    let file = defining.file(db);
    let mut found = extract_method_info(
        db,
        file,
        defining.class(db).as_str(),
        &method.method_name,
        python_version,
    )?;
    classify_signature(db, program(db, environment), &mut found.signature);
    // A base imported from a module with a stub resolves to that stub.
    if file.is_stub(db) {
        return map_definition_at(db, file, found.signature.range.start, environment);
    }
    let source = SourceDefinition {
        file,
        ranges: vec![found.signature.range],
    };
    Some((source, found.signature.docstring))
}

/// [`map_stub_definition`] for the `def` or `class` statement at `start` in
/// the stub `stub`.
fn map_definition_at(
    db: &dyn ty_python_semantic::Db,
    stub: File,
    start: SourcePosition,
    environment: ResolverEnvironment<'_>,
) -> Option<Implementation> {
    // Checked first so a stub with no implementation, such as `builtins.pyi`,
    // is never given a semantic index.
    stub_file_to_real_module(db, ResolverFile::new(db, stub, environment))?;

    // The same program `environment::program` builds for the session, so this
    // shares its parses and semantic indexes.
    let program_file = ProgramFile::new(db, stub, program(db, environment));
    let parsed = parsed_module(db, program_file.python_file(db)).load(db);
    let start = text_offset(db, stub, start);
    let stub_definition = match definition_statement_at(&parsed, start)? {
        DefinitionStatement::Function(function) => {
            semantic_index(db, program_file).expect_single_definition(function)
        }
        DefinitionStatement::Class(class) => {
            semantic_index(db, program_file).expect_single_definition(class)
        }
    };

    let implementations =
        map_stub_definition(db, &TyDefinition::Definition(stub_definition), None)?;
    let file = implementations.first()?.focus_range(db).file();
    let mut ranges = Vec::new();
    let mut docstring = None;
    for implementation in implementations
        .iter()
        .filter(|implementation| implementation.focus_range(db).file() == file)
    {
        if let Some(definition) = implementation.definition() {
            let parsed = parsed_module(db, definition.python_file(db)).load(db);
            ranges.push(source_range(
                definition.full_range(db, &parsed).range(),
                source_text(db, file).as_str(),
            ));
        }
        docstring = docstring
            .or_else(|| implementation.docstring(db))
            .or_else(|| implementation.implementation_docstring(db));
    }
    if ranges.is_empty() {
        return None;
    }
    Some((SourceDefinition { file, ranges }, docstring))
}

/// The byte offset of `position`, a zero-based line and UTF-16 column, in
/// `file`.
pub(super) fn text_offset(db: &dyn ruff_db::Db, file: File, position: SourcePosition) -> TextSize {
    let location = SourceLocation {
        line: OneIndexed::from_zero_indexed(position.line as usize),
        character_offset: OneIndexed::from_zero_indexed(position.column as usize),
    };
    line_index(db, file).offset(
        location,
        source_text(db, file).as_str(),
        PositionEncoding::Utf16,
    )
}

enum DefinitionStatement<'a> {
    Function(&'a ast::StmtFunctionDef),
    Class(&'a ast::StmtClassDef),
}

/// The `def` or `class` statement starting at `start`, at any depth: stubs
/// nest definitions in classes and in `if sys.version_info` branches.
fn definition_statement_at(
    parsed: &ParsedModuleRef,
    start: TextSize,
) -> Option<DefinitionStatement<'_>> {
    struct Finder<'a> {
        start: TextSize,
        found: Option<DefinitionStatement<'a>>,
    }

    impl<'a> SourceOrderVisitor<'a> for Finder<'a> {
        fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
            if self.found.is_some() || !node.range().contains_inclusive(self.start) {
                return TraversalSignal::Skip;
            }
            if node.start() == self.start {
                match node {
                    AnyNodeRef::StmtFunctionDef(function) => {
                        self.found = Some(DefinitionStatement::Function(function));
                    }
                    AnyNodeRef::StmtClassDef(class) => {
                        self.found = Some(DefinitionStatement::Class(class));
                    }
                    _ => {}
                }
            }
            TraversalSignal::Traverse
        }
    }

    let mut finder = Finder { start, found: None };
    source_order::walk_body(&mut finder, parsed.suite());
    finder.found
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::python::test_support::{
        Layout, builtins_stub, docstring, on_disk, vendored, write_file,
    };

    /// Every stdlib module resolves from its stub, even when the interpreter's
    /// stdlib has no source to offer, as when it was not found.
    #[test]
    fn test_stdlib_module_without_source_resolves_to_its_stub() {
        let layout = Layout::new();
        assert_eq!(
            layout.resolve("collections"),
            Some(vendored("stdlib/collections/__init__.pyi"))
        );
        let (_, _, source) = layout.definition("collections.OrderedDict");
        assert_eq!(source, None);
    }

    #[test]
    fn test_stdlib_definition_takes_location_from_source_and_keeps_stub_docstring() {
        let layout = Layout::new();
        let source = layout.stdlib.join("collections").join("__init__.py");
        write_file(
            &source,
            "class OrderedDict(dict):\n    'From the source.'\n",
        );

        let (info, typing, source_path) = layout.definition("collections.OrderedDict");
        assert_eq!(typing, vendored("stdlib/collections/__init__.pyi"));
        assert_eq!(source_path, Some(on_disk(&source)));
        assert_eq!(
            docstring(&info),
            Some("Dictionary that remembers insertion order")
        );
    }

    /// The stub hides private names, but with a source to confirm it a private
    /// stdlib name is one Hydra can import.
    #[test]
    fn test_private_stdlib_name_with_source_resolves() {
        let layout = Layout::new();
        write_file(
            &layout.stdlib.join("collections").join("__init__.py"),
            "class _OrderedDictKeysView:\n    pass\n",
        );

        let (_, _, source) = layout.definition("collections._OrderedDictKeysView");
        assert!(source.is_some());
    }

    /// The runtime module can re-export the definition, as `pathlib` does from
    /// `pathlib._local` from Python 3.13. ty resolves that import against the
    /// stubs, and with no `pathlib/_local.pyi` there it stops at the import,
    /// as ty's own go-to-definition does.
    #[test]
    fn test_stdlib_source_stops_at_a_runtime_only_reexport() {
        let layout = Layout::new();
        let pathlib = layout.stdlib.join("pathlib");
        write_file(&pathlib.join("__init__.py"), "from ._local import Path\n");
        write_file(
            &pathlib.join("_local.py"),
            "class Path:\n    'PurePath subclass that can make system calls.'\n",
        );

        let (_, _, source) = layout.definition("pathlib.Path");
        assert_eq!(source, Some(on_disk(&pathlib.join("__init__.py"))));
    }

    #[test]
    fn test_stub_method_takes_docs_from_source() {
        let layout = Layout::new();
        let source = layout.workspace.join("typed.py");
        write_file(
            &source,
            "class Path:\n    @classmethod\n    def home(cls):\n        'Return the home directory.'\n",
        );
        write_file(
            &layout.workspace.join("typed.pyi"),
            "class Path:\n    @classmethod\n    def home(cls) -> Path: ...\n",
        );

        let (info, _, source_path) = layout.definition("typed.Path.home");
        assert_eq!(source_path, Some(on_disk(&source)));
        assert_eq!(docstring(&info), Some("Return the home directory."));
    }

    /// The source's own docstring wins over one the stub class only inherits.
    #[test]
    fn test_source_docstring_wins_over_inherited_stub_docstring() {
        let layout = Layout::new();
        write_file(
            &layout.workspace.join("typed.py"),
            "class Base:\n    pass\nclass Child(Base):\n    'From the source.'\n",
        );
        write_file(
            &layout.workspace.join("typed.pyi"),
            "class Base:\n    'Base doc'\nclass Child(Base): ...\n",
        );

        let (info, _, source) = layout.definition("typed.Child");
        assert!(source.is_some());
        assert_eq!(docstring(&info), Some("From the source."));
    }

    /// A stub's own docstring wins over the source's, as in ty's hover.
    #[test]
    fn test_stub_docstring_wins_over_source() {
        let layout = Layout::new();
        write_file(
            &layout.workspace.join("typed.py"),
            "def f(x):\n    'From the source.'\n",
        );
        write_file(
            &layout.workspace.join("typed.pyi"),
            "def f(x: int) -> int:\n    'From the stub.'\n",
        );

        let (info, _, source) = layout.definition("typed.f");
        assert!(source.is_some());
        assert_eq!(docstring(&info), Some("From the stub."));
    }

    /// `os.path` is `ntpath` or `posixpath` at run time, and its stub
    /// re-exports the host platform's one.
    #[test]
    fn test_os_path_function_resolves_through_the_platform_module() {
        let layout = Layout::new();
        let (_, typing, _) = layout.definition("os.path.join");
        let expected = if cfg!(windows) {
            "stdlib/ntpath.pyi"
        } else {
            "stdlib/posixpath.pyi"
        };
        assert_eq!(typing, vendored(expected));
    }

    /// A method the class inherits resolves to the base that defines it.
    #[test]
    fn test_inherited_method_resolves_to_the_defining_base() {
        let layout = Layout::new();
        let source = layout.workspace.join("typed.py");
        write_file(
            &source,
            "class Base:\n    def run(self):\n        'Run it.'\n\nclass Child(Base):\n    pass\n",
        );
        write_file(
            &layout.workspace.join("typed.pyi"),
            "class Base:\n    def run(self) -> None: ...\n\nclass Child(Base): ...\n",
        );

        let (info, _, source_path) = layout.definition("typed.Child.run");
        let DefinitionInfo::Method(method) = &info else {
            panic!("run is a method");
        };
        assert_eq!(method.class_name, "Base");
        assert_eq!(source_path, Some(on_disk(&source)));
        assert_eq!(docstring(&info), Some("Run it."));
    }

    /// The stub declares the method on the class, while the implementation
    /// inherits it from a base.
    #[test]
    fn test_method_the_implementation_inherits_maps_to_the_base() {
        let layout = Layout::new();
        let source = layout.workspace.join("typed.py");
        write_file(
            &source,
            "class Base:\n    def run(self):\n        'Run it.'\n\nclass Child(Base):\n    pass\n",
        );
        write_file(
            &layout.workspace.join("typed.pyi"),
            "class Base: ...\n\nclass Child(Base):\n    def run(self) -> None: ...\n",
        );

        let db = layout.db();
        let def = definition_with_source(&db, "typed.Child.run", layout.environment(&db))
            .expect("typed.Child.run should resolve");
        let source_def = def.source.expect("the implementation is found");
        assert_eq!(source_def.file.path(&db), &on_disk(&source));
        assert_eq!(
            source_def.ranges[0].start.line, 1,
            "the range is `Base.run`"
        );
        assert_eq!(docstring(&def.definition_info), Some("Run it."));
    }

    /// A stub-only module has no source, so its definition keeps the stub.
    #[test]
    fn test_compiled_in_definition_has_no_source() {
        let layout = Layout::new();
        let (_, typing, source) = layout.definition("builtins.len");
        assert_eq!(typing, builtins_stub());
        assert_eq!(source, None);
    }

    /// Types come from a `<name>-stubs` package, docstrings and navigation from
    /// the package it stubs.
    #[test]
    fn test_stub_package_definition_takes_docs_from_the_package() {
        let layout = Layout::new();
        let package = layout.site_packages.join("acme").join("__init__.py");
        write_file(&package, "def run(x):\n    'Run it.'\n");
        let stub = layout.site_packages.join("acme-stubs").join("__init__.pyi");
        write_file(&stub, "def run(x: int) -> None: ...\n");

        let (info, typing, source) = layout.definition("acme.run");
        assert_eq!(typing, on_disk(&stub));
        assert_eq!(source, Some(on_disk(&package)));
        let DefinitionInfo::Function(sig) = info else {
            panic!("run is a function");
        };
        assert_eq!(sig.docstring.as_deref(), Some("Run it."));
        assert_eq!(
            sig.parameters[0].type_annotation.as_deref(),
            Some("int"),
            "the signature comes from the stub"
        );
    }

    #[test]
    fn test_stub_next_to_source_takes_docs_from_source() {
        let layout = Layout::new();
        let source = layout.workspace.join("typed.py");
        write_file(&source, "def f(x):\n    'Documented.'\n");
        write_file(
            &layout.workspace.join("typed.pyi"),
            "def f(x: int) -> int: ...\n",
        );

        let (info, _, source_path) = layout.definition("typed.f");
        assert_eq!(source_path, Some(on_disk(&source)));
        assert_eq!(docstring(&info), Some("Documented."));
    }

    /// A stub whose source keeps its own docstring keeps that one.
    #[test]
    fn test_stub_docstring_is_kept_without_one_in_source() {
        let layout = Layout::new();
        write_file(&layout.workspace.join("typed.py"), "def f(x):\n    pass\n");
        write_file(
            &layout.workspace.join("typed.pyi"),
            "def f(x: int) -> int:\n    'From the stub.'\n",
        );

        let (info, _, _) = layout.definition("typed.f");
        assert_eq!(docstring(&info), Some("From the stub."));
    }
}
