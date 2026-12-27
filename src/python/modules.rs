//! Resolving a module name to its file, and what a vendored stub exposes.

use ruff_db::files::{File, system_path_to_file};
use ruff_db::system::SystemPath;
use ty_module_resolver::{
    ModuleName, ResolverEnvironment, ResolverFile, SearchPath, file_to_module,
    resolve_module_confident, stub_file_to_real_module, system_module_search_paths,
};

use super::classify::module_defines_top_level;
use super::environment::{PythonConfig, resolver_environment};
use super::typeshed::{BUILTINS_MODULE, is_runtime_builtin_name, is_stubbed_pypi_package};

/// An interned dotted module name, such as `pkg.models`.
#[salsa::interned]
pub(super) struct ModuleRef {
    pub name: String,
}

/// An interned bare symbol or attribute name.
#[salsa::interned]
pub(super) struct SymbolName {
    pub value: String,
}

/// [`resolved_module_file`] for a module name given as a string.
pub(super) fn resolve_module_by_name<'db>(
    db: &'db dyn ty_module_resolver::Db,
    module: &str,
    environment: ResolverEnvironment<'db>,
) -> Option<File> {
    resolved_module_file(db, ModuleRef::new(db, module.to_string()), environment)
}

/// Whether `module` can be imported: a file, or a directory with no `__init__.py`.
pub(super) fn module_exists(
    db: &dyn ty_module_resolver::Db,
    module: &str,
    environment: ResolverEnvironment<'_>,
) -> bool {
    resolve_module_by_name(db, module, environment).is_some()
        || ModuleName::new(module)
            .and_then(|name| resolve_module_confident(db, environment, &name))
            .is_some_and(|found| found.file(db).is_none())
}

/// A module that an import can find.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImportedModule {
    /// A file of the workspace, of an editable package, or of the package `package`.
    Own(File),
    /// A file of another installed package.
    Installed(File),
    /// A module of the standard library, or a directory with no `__init__.py`.
    NotRead,
}

/// What `import module` finds. `None` if no search path has the module.
pub(crate) fn imported_module(
    db: &dyn ty_module_resolver::Db,
    config: PythonConfig,
    module: &str,
    package: Option<&str>,
) -> Option<ImportedModule> {
    let environment = resolver_environment(db, config);
    let found = resolve_module_confident(db, environment, &ModuleName::new(module)?)?;
    let is_installed = found
        .search_path(db)
        .is_some_and(|path| path.is_site_packages());
    let is_own = found
        .search_path(db)
        .is_some_and(|path| path.is_first_party() || path.is_editable())
        || is_installed && module.split('.').next() == package;
    if !is_own && !is_installed {
        return Some(ImportedModule::NotRead);
    }
    Some(match module_file_for_config(db, config, module) {
        Some(file) if is_own => ImportedModule::Own(file),
        Some(file) => ImportedModule::Installed(file),
        None => ImportedModule::NotRead,
    })
}

pub(crate) fn module_file_for_config(
    db: &dyn ty_module_resolver::Db,
    config: PythonConfig,
    module: &str,
) -> Option<File> {
    let environment = resolver_environment(db, config);
    let file = resolve_module_by_name(db, module, environment)?;
    if file.is_stub(db)
        && let Some(real) = stub_file_to_real_module(db, ResolverFile::new(db, file, environment))
            .and_then(|m| m.file(db))
    {
        return Some(real);
    }
    Some(file)
}

#[salsa::tracked(returns(copy), lru = 1024)]
pub(super) fn resolved_module_file<'db>(
    db: &'db dyn ty_module_resolver::Db,
    module: ModuleRef<'db>,
    environment: ResolverEnvironment<'db>,
) -> Option<File> {
    let module_path_str = module.name(db);
    let module_name = ModuleName::new(module_path_str)?;
    let module = resolve_module_confident(db, environment, &module_name)?;

    // Every other stdlib module resolves to its stub, which signatures come
    // from. `stub_mapping` finds the implementation for docs and navigation.
    if is_stubbed_pypi_package(module_path_str)
        && module
            .search_path(db)
            .is_some_and(SearchPath::is_standard_library)
    {
        return system_module_search_paths(db, environment)
            .find_map(|root| find_module_file(db, &root.join(module_path_str)));
    }

    module.file(db)
}

/// Whether the runtime module `module` exposes `symbol`, according to its
/// vendored stub.
#[salsa::tracked(returns(copy))]
pub(super) fn vendored_module_exposes<'db>(
    db: &'db dyn ty_python_semantic::Db,
    module: ModuleRef<'db>,
    symbol: SymbolName<'db>,
    environment: ResolverEnvironment<'db>,
) -> bool {
    let symbol = symbol.value(db);
    if symbol.is_empty() || symbol.contains('.') || !is_runtime_builtin_name(symbol) {
        return false;
    }
    let Some(stub) = resolved_module_file(db, module, environment) else {
        return false;
    };
    if stub.path(db).as_vendored_path().is_none() {
        return false;
    }

    module_defines_top_level(db, stub, symbol, environment)
}

/// Whether `name` is a symbol the runtime `builtins` module exposes.
pub(crate) fn is_builtin_symbol<'db>(
    db: &'db dyn ty_python_semantic::Db,
    name: &str,
    environment: ResolverEnvironment<'db>,
) -> bool {
    vendored_module_exposes(
        db,
        ModuleRef::new(db, BUILTINS_MODULE.to_string()),
        SymbolName::new(db, name.to_string()),
        environment,
    )
}

/// The dotted name of the module the vendored stub `file` stands for, such as
/// `builtins` for `stdlib/builtins.pyi`. `None` for a file on disk.
///
/// Lets a caller that has only a resolved file recover which module it came
/// from, rather than assuming the target's own prefix names it.
pub(super) fn vendored_module_name(
    db: &dyn ty_module_resolver::Db,
    file: File,
    environment: ResolverEnvironment<'_>,
) -> Option<String> {
    file.path(db).as_vendored_path()?;
    module_name(db, file, environment).map(|name| name.to_string())
}

/// The dotted name that imports the file `file`.
pub(crate) fn module_name(
    db: &dyn ty_module_resolver::Db,
    file: File,
    environment: ResolverEnvironment<'_>,
) -> Option<ModuleName> {
    let module = file_to_module(db, ResolverFile::new(db, file, environment))?;
    Some(module.name(db).clone())
}

/// Try to find a module file given a base package path
/// Returns the first existing file in priority order: __init__.pyi, __init__.py, module.pyi, module.py
///
/// Existence checks go through salsa's `system_path_to_file` rather than
/// `Path::exists`. It interns each probed candidate as a `File` *even when it
/// does not exist* and records a dependency on that file's existence, so a
/// later create or delete of the path, synced with `File::sync_path`,
/// invalidates the calling query.
pub(super) fn find_module_file(db: &dyn ruff_db::Db, package_path: &SystemPath) -> Option<File> {
    [
        package_path.join("__init__.pyi"),
        package_path.join("__init__.py"),
        package_path.with_extension("pyi"),
        package_path.with_extension("py"),
    ]
    .into_iter()
    .find_map(|candidate| system_path_to_file(db, candidate).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruff_db::files::FilePath;
    use std::path::PathBuf;

    use crate::database::tests::TestDb;
    use crate::python::environment::resolver_environment_for_roots;
    use crate::python::test_support::{
        Layout, builtins_stub, get_simple_test_dir, on_disk, test_db, vendored, write_file,
    };

    /// Resolve `module` against `search_paths` on a fresh database.
    fn resolve_on(
        db: &dyn ty_module_resolver::Db,
        search_paths: &[PathBuf],
        module: &str,
    ) -> Option<FilePath> {
        resolve_module_by_name(db, module, resolver_environment_for_roots(db, search_paths))
            .map(|file| file.path(db).clone())
    }

    #[test]
    fn test_resolve_module_invalidation_on_file_create() {
        use ruff_db::files::File;
        use std::fs;
        use tempfile::TempDir;

        let tmp = TempDir::new().expect("tempdir");
        let workspace = tmp.path();

        let mut db = test_db();
        let search_paths = vec![workspace.to_path_buf()];

        // First lookup: the module file does not exist yet.
        let result1 = { resolve_on(&db, &search_paths, "new_module") };
        assert!(
            result1.is_none(),
            "module should not resolve before creation"
        );

        // Create the module file on disk and notify salsa, as the LSP does on a
        // did_change_watched_files CREATE event.
        // Sync the same (lexical, un-canonicalized) path the resolver probes
        // and that the LSP passes to `File::sync_path`.
        let py_file = workspace.join("new_module.py");
        fs::write(&py_file, "class NewClass:\n    pass\n").expect("write module");
        File::sync_path(&mut db, SystemPath::from_std_path(&py_file).unwrap());

        // Second lookup: the create must now be observed.
        let result2 = { resolve_on(&db, &search_paths, "new_module") };
        assert!(
            result2
                .as_ref()
                .and_then(FilePath::as_system_path)
                .is_some_and(|p| p.ends_with("new_module.py")),
            "module must resolve after creation + sync_path, got {result2:?}"
        );
    }

    /// The module name reaching this query is the `_target_` string a user
    /// typed into their YAML, so segments such as `..` or an absolute path must
    /// not make it probe files outside the search roots.
    #[test]
    fn test_resolve_module_cached_cannot_escape_the_search_roots() {
        use ruff_db::system::DbWithWritableSystem;

        // Fixed in-memory paths: a real temp directory can carry a dot in its
        // prefix, which would split the absolute name below into parts and
        // quietly make this test prove nothing.
        let mut db = TestDb::new();
        db.write_file("/root/__init__.py", "class Thing:\n    pass\n")
            .expect("write root init");
        db.write_file("/root/inside.py", "class Thing:\n    pass\n")
            .expect("write inside");
        db.write_file("/outside.py", "class Thing:\n    pass\n")
            .expect("write outside");
        db.write_file("/root/pkg/sub.py", "class Thing:\n    pass\n")
            .expect("write sub");

        let search_paths = vec![PathBuf::from("/root")];
        let resolve = |module: &str| resolve_on(&db, &search_paths, module);

        // Positive control: a guard that rejected everything would fail here.
        assert_eq!(
            resolve("inside"),
            Some(FilePath::system("/root/inside.py")),
            "a plain module name must still resolve"
        );

        // `/outside.py` exists, so this fails without the guard.
        assert_eq!(
            resolve("/outside"),
            None,
            "an absolute name must not replace the search root"
        );

        // `_target_: ".Thing"` splits to an empty module name, and
        // `/root/__init__.py` exists, so this fails without the dot-only guard.
        assert_eq!(
            resolve(""),
            None,
            "an empty name must not resolve to the search root itself"
        );
        assert_eq!(resolve("."), None, "nor must a dot-only name");

        // A leading or doubled dot leaves an empty part, which must not be
        // skipped: without the guard `..inside` would reach `/root/inside.py`
        // and `pkg..sub` would reach `/root/pkg/sub.py`, both of which exist.
        assert_eq!(
            resolve("..inside"),
            None,
            "a leading-dot name must not resolve as if the dots were absent"
        );
        // Positive control for the doubled-dot case: the file it would reach
        // must really be reachable under its correct name.
        assert_eq!(
            resolve("pkg.sub"),
            Some(FilePath::system("/root/pkg/sub.py")),
            "the nested module must resolve under its correct name"
        );
        assert_eq!(
            resolve("pkg..sub"),
            None,
            "nor must a name with a doubled dot"
        );
    }

    #[test]
    fn test_builtins_resolves_to_the_vendored_stub() {
        let db = TestDb::new();
        assert_eq!(
            resolve_on(&db, &[PathBuf::from("/root")], "builtins"),
            Some(builtins_stub()),
        );
    }

    #[test]
    fn test_stdlib_modules_resolve_to_their_vendored_stubs() {
        let db = TestDb::new();
        assert_eq!(
            resolve_on(&db, &[PathBuf::from("/root")], "datetime"),
            Some(vendored("stdlib/datetime.pyi")),
        );
    }

    /// `builtins` is compiled into the interpreter, so Python never imports a
    /// `builtins.py` from the search path, and neither does resolution.
    #[test]
    fn test_workspace_builtins_does_not_shadow_the_vendored_stub() {
        use ruff_db::system::DbWithWritableSystem;

        let mut db = TestDb::new();
        db.write_file("/root/builtins.py", "def len(obj):\n    pass\n")
            .expect("write shadowing builtins");

        assert_eq!(
            resolve_on(&db, &[PathBuf::from("/root")], "builtins"),
            Some(builtins_stub()),
        );
    }

    #[test]
    fn test_is_builtin_symbol() {
        let db = TestDb::new();
        let environment = resolver_environment_for_roots(&db, &[]);
        let check = |name: &str| is_builtin_symbol(&db, name, environment);

        assert!(check("len"), "a builtin function");
        assert!(check("dict"), "a builtin class");
        assert!(!check("not_a_builtin"));
        assert!(!check("count"), "a method of `list`, not a builtin");
        assert!(!check(""));
        assert!(!check("builtins.len"), "a dotted name is not a bare name");
    }

    #[test]
    fn test_workspace_module_shadows_site_packages() {
        let layout = Layout::new();
        write_file(&layout.workspace.join("shared.py"), "");
        write_file(&layout.site_packages.join("shared.py"), "");

        assert_eq!(
            layout.resolve("shared"),
            Some(on_disk(&layout.workspace.join("shared.py")))
        );
    }

    /// The workspace is ahead of the stdlib on `sys.path`, so a first-party
    /// module named like a stdlib module is what Python imports.
    #[test]
    fn test_workspace_module_shadows_a_stdlib_name() {
        let layout = Layout::new();
        write_file(&layout.workspace.join("json.py"), "");

        assert_eq!(
            layout.resolve("json"),
            Some(on_disk(&layout.workspace.join("json.py")))
        );
    }

    /// The stdlib is ahead of site-packages on `sys.path`, so Python imports
    /// the stdlib `enum`, not the copy in site-packages.
    #[test]
    fn test_site_packages_module_named_like_the_stdlib() {
        let layout = Layout::new();
        write_file(&layout.site_packages.join("enum.py"), "");

        assert_eq!(layout.resolve("enum"), Some(vendored("stdlib/enum.pyi")));
    }

    /// ty always answers `typing_extensions` from its stdlib stubs, but Hydra
    /// imports the installed copy.
    #[test]
    fn test_site_packages_typing_extensions() {
        let layout = Layout::new();
        write_file(&layout.site_packages.join("typing_extensions.py"), "");

        assert_eq!(
            layout.resolve("typing_extensions"),
            Some(on_disk(&layout.site_packages.join("typing_extensions.py")))
        );
    }

    /// Without an installed copy Hydra cannot import `typing_extensions`, even
    /// though the stdlib stubs include it.
    #[test]
    fn test_missing_typing_extensions_is_unresolved() {
        let layout = Layout::new();
        assert_eq!(layout.resolve("typing_extensions"), None);
    }

    #[test]
    fn test_builtins_without_a_shadow_is_the_vendored_stub() {
        let layout = Layout::new();
        assert_eq!(layout.resolve("builtins"), Some(builtins_stub()));
    }

    /// A stdlib module with a source still resolves to its stub, which
    /// signatures come from.
    #[test]
    fn test_stdlib_module_with_source_resolves_to_its_stub() {
        let layout = Layout::new();
        write_file(&layout.stdlib.join("collections").join("__init__.py"), "");

        assert_eq!(
            layout.resolve("collections"),
            Some(vendored("stdlib/collections/__init__.pyi"))
        );
    }

    /// A module compiled into the interpreter has no source to find, but every
    /// interpreter of that version can import it.
    #[test]
    fn test_compiled_in_stdlib_module_resolves_without_source() {
        let layout = Layout::new();
        assert_eq!(
            layout.resolve("itertools"),
            Some(vendored("stdlib/itertools.pyi"))
        );
    }

    #[test]
    fn test_editable_install_resolves_after_site_packages() {
        let layout = Layout::new();
        let editable = layout.site_packages.parent().unwrap().join("editable_src");
        write_file(&editable.join("editable_pkg").join("__init__.py"), "");
        write_file(&layout.site_packages.join("shadowed.py"), "");
        write_file(&editable.join("shadowed.py"), "");
        write_file(
            &layout.site_packages.join("_editable.pth"),
            &format!("{}\n", editable.display()),
        );

        assert_eq!(
            layout.resolve("editable_pkg"),
            Some(on_disk(&editable.join("editable_pkg").join("__init__.py")))
        );
        assert_eq!(
            layout.resolve("shadowed"),
            Some(on_disk(&layout.site_packages.join("shadowed.py")))
        );
    }

    #[test]
    fn test_namespace_package_spanning_two_roots() {
        let layout = Layout::new();
        write_file(&layout.workspace.join("ns").join("first.py"), "");
        write_file(&layout.site_packages.join("ns").join("second.py"), "");

        assert_eq!(
            layout.resolve("ns.first"),
            Some(on_disk(&layout.workspace.join("ns").join("first.py")))
        );
        assert_eq!(
            layout.resolve("ns.second"),
            Some(on_disk(&layout.site_packages.join("ns").join("second.py")))
        );
        // A namespace package has no file of its own to point at.
        assert_eq!(layout.resolve("ns"), None);
    }

    /// A regular package anywhere on the path hides the namespace portions of
    /// the same name, so Python never looks inside the workspace `pkg/` here.
    #[test]
    fn test_regular_package_in_a_later_root_and_namespace_portion_earlier() {
        let layout = Layout::new();
        write_file(&layout.workspace.join("pkg").join("sub.py"), "");
        write_file(&layout.site_packages.join("pkg").join("__init__.py"), "");

        assert_eq!(
            layout.resolve("pkg"),
            Some(on_disk(
                &layout.site_packages.join("pkg").join("__init__.py")
            ))
        );
        assert_eq!(layout.resolve("pkg.sub"), None);
    }

    /// A PEP 561 `<name>-stubs` package is preferred over `<name>` itself, as
    /// a `.pyi` is over the `.py` beside it.
    #[test]
    fn test_stub_only_package() {
        let layout = Layout::new();
        write_file(&layout.site_packages.join("acme").join("__init__.py"), "");
        write_file(
            &layout.site_packages.join("acme-stubs").join("__init__.pyi"),
            "",
        );

        assert_eq!(
            layout.resolve("acme"),
            Some(on_disk(
                &layout.site_packages.join("acme-stubs").join("__init__.pyi")
            ))
        );
    }

    #[test]
    fn test_package_shadows_module_of_the_same_name() {
        let layout = Layout::new();
        write_file(&layout.workspace.join("thing.py"), "");
        write_file(&layout.workspace.join("thing").join("__init__.py"), "");

        assert_eq!(
            layout.resolve("thing"),
            Some(on_disk(&layout.workspace.join("thing").join("__init__.py")))
        );
    }

    #[test]
    fn test_stub_next_to_source_is_preferred() {
        let layout = Layout::new();
        write_file(&layout.workspace.join("typed.py"), "");
        write_file(&layout.workspace.join("typed.pyi"), "");

        assert_eq!(
            layout.resolve("typed"),
            Some(on_disk(&layout.workspace.join("typed.pyi")))
        );
    }

    #[test]
    fn test_resolve_module_simple() {
        let examples_dir = get_simple_test_dir();
        let db = test_db();
        let search_paths = vec![examples_dir.clone(), PathBuf::from(".")];
        let result = resolve_on(&db, &search_paths, "my_module");
        assert!(result.is_some());
        assert!(
            result
                .unwrap()
                .as_system_path()
                .unwrap()
                .ends_with("my_module.py")
        );
    }

    #[test]
    fn test_resolve_module_package() {
        let examples_dir = get_simple_test_dir();
        let db = test_db();
        let search_paths = vec![examples_dir.clone(), PathBuf::from(".")];
        let result = resolve_on(&db, &search_paths, "test_package");
        assert!(result.is_some());
        assert!(
            result
                .unwrap()
                .as_system_path()
                .unwrap()
                .ends_with("__init__.py")
        );
    }

    #[test]
    fn test_resolve_module_submodule() {
        let examples_dir = get_simple_test_dir();
        let db = test_db();
        let search_paths = vec![examples_dir.clone(), PathBuf::from(".")];
        let result = resolve_on(&db, &search_paths, "test_package.submodule");
        assert!(result.is_some());
        assert!(
            result
                .unwrap()
                .as_system_path()
                .unwrap()
                .ends_with("submodule.py")
        );
    }

    #[test]
    fn test_resolve_module_nonexistent() {
        let examples_dir = get_simple_test_dir();
        let db = test_db();
        let search_paths = vec![examples_dir.clone(), PathBuf::from(".")];
        let result = resolve_on(&db, &search_paths, "nonexistent_module");
        assert!(result.is_none());
    }
}
