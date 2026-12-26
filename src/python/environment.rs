//! The Python environment a workspace analyses against: the configured
//! interpreter, its site-packages, and the search roots and version that follow.

use ruff_db::files::FileRootKind;
use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_python_ast::PythonVersion;
use salsa::Durability;
use ty_module_resolver::{ResolverEnvironment, SearchPathSettings, UseDefaultStrategy};
use ty_python_core::Program;
use ty_python_core::platform::PythonPlatform;
use ty_python_semantic::PythonVersionWithSource;

use super::env::{DiscoveredEnvironment, discover_python_environment};

/// Salsa input for Python environment configuration.
///
/// In the LSP backend, this is created during `initialize()` alongside the
/// analysis database, using the workspace root from LSP init params (or the
/// server's current directory) plus any configured Python interpreter.
///
/// This input participates in the cache key for Python definition lookups, so
/// changing its values invalidates cached module-resolution results. Per-file
/// invalidation for watched Python source and `.pth` files is handled
/// separately via `ruff_db::files::File::sync_path` in the LSP backend, which
/// also bumps the parent directory when a file is created or deleted.
#[salsa::input]
pub struct PythonConfig {
    /// Workspace root directory path.
    pub workspace_root: SystemPathBuf,

    /// Configured Python interpreter path.
    pub interpreter: Option<SystemPathBuf>,

    /// Whether to read the configs that Python code stores in `ConfigStore`.
    pub reads_config_store: bool,

    /// Whether the search of the installed packages for `ConfigStore` calls still runs. A query
    /// then does not start that search, and says that its result can change.
    #[default]
    #[returns(copy)]
    pub is_searching_packages: bool,
}

impl PythonConfig {
    /// Create a config with salsa `Durability::NEVER_CHANGE` so that queries reading it
    /// never need revalidating.
    pub fn frozen(
        db: &dyn salsa::Database,
        workspace_root: SystemPathBuf,
        interpreter: Option<SystemPathBuf>,
    ) -> Self {
        Self::with_config_store(db, workspace_root, interpreter, true)
    }

    /// [`Self::frozen`], with `ConfigStore` support on or off.
    pub fn with_config_store(
        db: &dyn salsa::Database,
        workspace_root: SystemPathBuf,
        interpreter: Option<SystemPathBuf>,
        reads_config_store: bool,
    ) -> Self {
        Self::builder(workspace_root, interpreter, reads_config_store)
            .durability(Durability::NEVER_CHANGE)
            .is_searching_packages_durability(Durability::LOW)
            .new(db)
    }
}

/// Cached Python environment discovery for a `PythonConfig`.
///
/// Recomputed only when `PythonConfig`'s `workspace_root` or `interpreter`
/// change. Also registers each site-packages directory as a `SearchPath` file
/// root so library files get `Durability::HIGH`: project-file edits don't
/// invalidate library-derived memos.
#[salsa::tracked(returns(ref))]
pub(super) fn discovered_environment(
    db: &dyn ruff_db::Db,
    config: PythonConfig,
) -> DiscoveredEnvironment {
    let workspace_root = config.workspace_root(db);
    let interpreter = config.interpreter(db);
    let discovered =
        discover_python_environment(workspace_root, interpreter.as_deref()).unwrap_or_default();
    for path in discovered
        .site_packages
        .iter()
        .chain(discovered.real_stdlib.as_ref())
    {
        db.files()
            .try_add_root(db, path.as_path(), FileRootKind::SearchPath);
    }
    discovered
}

/// The module-resolution environment for a `PythonConfig`: the workspace as
/// the first-party root, the discovered site-packages and real stdlib, and the
/// interpreter's Python version.
///
/// Editable installs are not part of this value. `ty_module_resolver` reads
/// the `.pth` files lazily through salsa, so creating, editing or deleting one
/// invalidates only the resolutions that depend on it.
#[salsa::tracked(returns(copy))]
pub(crate) fn resolver_environment(
    db: &dyn ty_module_resolver::Db,
    config: PythonConfig,
) -> ResolverEnvironment<'_> {
    let discovered = discovered_environment(db, config);
    let cwd = db.system().current_directory();
    let workspace_root = SystemPath::absolute(config.workspace_root(db), cwd);
    db.files()
        .try_add_root(db, &workspace_root, FileRootKind::Project);
    resolver_environment_from_parts(
        db,
        vec![workspace_root],
        discovered.site_packages.clone(),
        discovered.real_stdlib.clone(),
        discovered.python_version.version,
    )
}

/// The `ty_python_core::Program` for a `PythonConfig`. It wraps
/// [`resolver_environment`], so ty resolves modules over the same search paths and
/// parses files under the same `PythonFile` keys as hydrust does.
#[salsa::tracked(returns(copy))]
pub(crate) fn program(db: &dyn ty_python_core::Db, config: PythonConfig) -> Program<'_> {
    program_for_environment(db, resolver_environment(db, config))
}

/// The `Program` hydrust's semantic queries run in for `environment`. For the
/// session's environment it is the one [`program`] builds, so both share
/// parses and semantic indexes. Not tracked: `Program::new` is itself interned.
pub(super) fn program_for_environment<'db>(
    db: &'db dyn ty_python_core::Db,
    environment: ResolverEnvironment<'db>,
) -> Program<'db> {
    Program::new(db, PythonPlatform::default(), environment)
}

/// The directories that have the installed packages.
pub(crate) fn site_packages(db: &dyn ruff_db::Db, config: PythonConfig) -> &[SystemPathBuf] {
    &discovered_environment(db, config).site_packages
}

pub(crate) fn python_version_with_source(
    db: &dyn ruff_db::Db,
    config: PythonConfig,
) -> &PythonVersionWithSource {
    &discovered_environment(db, config).python_version
}

/// Build a resolver environment from explicit roots. Directories that do not
/// exist are skipped.
///
/// `real_stdlib` is the interpreter's stdlib directory.
pub(super) fn resolver_environment_from_parts(
    db: &dyn ty_module_resolver::Db,
    src_roots: Vec<SystemPathBuf>,
    site_packages: Vec<SystemPathBuf>,
    real_stdlib: Option<SystemPathBuf>,
    python_version: PythonVersion,
) -> ResolverEnvironment<'_> {
    let settings = SearchPathSettings {
        src_roots,
        site_packages_paths: site_packages,
        real_stdlib_path: real_stdlib,
        ..SearchPathSettings::empty()
    };
    let Ok(search_paths) =
        settings.to_search_paths(db.system(), db.vendored(), &UseDefaultStrategy);
    ResolverEnvironment::new(db, python_version, search_paths)
}

/// A resolver environment whose first-party roots are `roots`, in order, with
/// no site-packages. Relative roots are taken against the database's current
/// directory.
#[cfg(test)]
pub(super) fn resolver_environment_for_roots<'db>(
    db: &'db dyn ty_module_resolver::Db,
    roots: &[std::path::PathBuf],
) -> ResolverEnvironment<'db> {
    let cwd = db.system().current_directory();
    let src_roots = roots
        .iter()
        .map(|root| SystemPath::from_std_path(root).expect("search root is UTF-8"))
        .map(|root| SystemPath::absolute(root, cwd))
        .collect();
    resolver_environment_from_parts(db, src_roots, Vec::new(), None, PythonVersion::latest_ty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruff_db::Db;
    use salsa::Setter;
    use std::path::{Path, PathBuf};
    use ty_module_resolver::{ModuleName, resolve_module_confident};

    use crate::database::HydraDatabase;
    use crate::database::tests::TestDb;
    use crate::python::test_support::{
        canonicalize, get_simple_test_dir, set_mtime, system_path, test_db, write_file, write_venv,
    };

    /// The editable roots the `.pth` files in `site_packages` list.
    fn editables(db: &HydraDatabase, site_packages: &Path) -> Vec<PathBuf> {
        let environment = resolver_environment_from_parts(
            db,
            Vec::new(),
            vec![SystemPathBuf::from_path_buf(site_packages.to_path_buf()).unwrap()],
            None,
            PythonVersion::latest_ty(),
        );
        ty_module_resolver::editable_search_paths(db, environment)
            .map(|path| path.as_std_path().to_path_buf())
            .collect()
    }

    #[test]
    fn test_discovered_environment_cache_hit() {
        let db = test_db();
        let examples = get_simple_test_dir();
        let config = PythonConfig::frozen(&db, system_path(&examples), None);
        let result1 = discovered_environment(&db, config);
        let result2 = discovered_environment(&db, config);
        // Pointer equality: salsa returns the same value on a cache hit.
        assert!(std::ptr::eq(result1 as *const _, result2 as *const _));
    }

    #[test]
    fn test_discovered_environment_invalidation_on_interpreter_change() {
        let mut db = test_db();
        let examples = get_simple_test_dir();
        // Mutable on purpose: production configs are frozen, but the queries
        // must still recompute if a config ever changes.
        let config = PythonConfig::new(&db, system_path(&examples), None, true);
        let _ = discovered_environment(&db, config);

        // Changing the interpreter invalidates the memo: a nonexistent
        // interpreter fails discovery, so the result is empty.
        config
            .set_interpreter(&mut db)
            .to(Some(SystemPathBuf::from("/nonexistent/python")));
        assert_eq!(
            discovered_environment(&db, config),
            &DiscoveredEnvironment::default()
        );
    }

    #[test]
    fn test_resolver_environment_puts_the_workspace_root_first() {
        let db = test_db();
        let examples = get_simple_test_dir();
        let config = PythonConfig::frozen(&db, system_path(&examples), None);
        let environment = resolver_environment(&db, config);
        let first = ty_module_resolver::system_module_search_paths(&db, environment).next();
        assert_eq!(
            first.map(SystemPath::as_std_path),
            Some(examples.as_path()),
            "workspace root should be the first search path"
        );
    }

    /// Without a discoverable version the parser falls back to the latest one.
    #[test]
    fn test_resolver_environment_defaults_to_the_latest_version() {
        let db = test_db();
        let config = PythonConfig::frozen(
            &db,
            system_path(&get_simple_test_dir()),
            Some(SystemPathBuf::from("/nonexistent/python")),
        );
        assert_eq!(
            resolver_environment(&db, config).python_version(&db),
            PythonVersion::latest_ty()
        );
        assert_eq!(
            python_version_with_source(&db, config).source,
            ty_python_semantic::PythonVersionSource::Default
        );
    }

    #[test]
    fn test_resolver_environment_uses_the_venv_version() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let venv = canonicalize(tmp.path());
        write_venv(&venv, "3.9.18");

        let db = test_db();
        let venv = system_path(&venv);
        let config = PythonConfig::frozen(&db, venv.clone(), Some(venv));
        assert_eq!(
            resolver_environment(&db, config).python_version(&db),
            PythonVersion::PY39
        );
    }

    /// ty must parse under the version hydrust parses under, or each file is
    /// parsed twice, under two `PythonFile` keys.
    #[test]
    fn test_program_uses_the_resolver_environment() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let venv = canonicalize(tmp.path());
        write_venv(&venv, "3.9.18");
        let module = venv.join("module.py");
        write_file(&module, "x = 1\n");

        let mut db = test_db();
        let venv = system_path(&venv);
        let config = PythonConfig::frozen(&db, venv.clone(), Some(venv));
        db.set_python_config(config);

        let environment = resolver_environment(&db, config);
        assert_eq!(program(&db, config).resolver_environment(&db), environment);
        let file = ruff_db::files::system_path_to_file(&db, system_path(&module)).unwrap();
        assert_eq!(
            ty_python_semantic::Db::program_file(&db, file).python_file(&db),
            ruff_db::PythonFile::new(&db, file, environment.python_version(&db))
        );

        let version = ty_python_semantic::Db::python_version_with_source(&db, file);
        assert_eq!(version.version, PythonVersion::PY39);
        assert!(
            matches!(
                version.source,
                ty_python_semantic::PythonVersionSource::PyvenvCfgFile(_)
            ),
            "the version should come from pyvenv.cfg, got {version:?}"
        );
    }

    #[test]
    fn test_python_config_fields() {
        let db = TestDb::new();
        let config = PythonConfig::frozen(&db, SystemPathBuf::from("/workspace"), None);
        assert_eq!(
            config.workspace_root(&db).as_path(),
            SystemPath::new("/workspace")
        );
        assert_eq!(config.interpreter(&db).as_deref(), None);
    }

    #[test]
    #[should_panic]
    fn test_frozen_python_config_rejects_setters() {
        let mut db = TestDb::new();
        let config = PythonConfig::frozen(&db, SystemPathBuf::from("/workspace"), None);
        config
            .set_interpreter(&mut db)
            .to(Some(SystemPathBuf::from("/usr/bin/python3")));
    }

    #[test]
    fn test_cached_definition_info_invalidation_on_pth_file_sync() {
        use ruff_db::files::File;
        use std::fs;
        use tempfile::TempDir;

        let tmp = TempDir::new().expect("tempdir");
        let tmp_path = canonicalize(tmp.path());
        let site_packages = tmp_path.join("site-packages");
        let editable_src = tmp_path.join("src");
        fs::create_dir_all(&site_packages).expect("create site-packages dir");
        fs::create_dir_all(&editable_src).expect("create editable src dir");

        let pth_file = site_packages.join("editable_package.pth");
        fs::write(&pth_file, "../src\n").expect("write initial pth");
        set_mtime(&pth_file, 1_000_000).expect("set initial pth mtime");

        let mut db = test_db();
        let result1 = editables(&db, &site_packages);
        assert_eq!(result1.len(), 1);
        assert_eq!(canonicalize(&result1[0]), canonicalize(&editable_src),);

        fs::write(&pth_file, "../missing\n").expect("write updated pth");
        set_mtime(&pth_file, 2_000_000).expect("set updated pth mtime");

        let sys_path = SystemPath::from_std_path(&pth_file).unwrap();
        File::sync_path(&mut db, sys_path);

        let result2 = editables(&db, &site_packages);
        assert!(result2.is_empty());
    }

    #[test]
    fn test_site_packages_pth_root_invalidation_on_file_create() {
        use ruff_db::files::File;
        use std::fs;
        use tempfile::TempDir;

        let tmp = TempDir::new().expect("tempdir");
        let tmp_path = canonicalize(tmp.path());
        let site_packages = tmp_path.join("site-packages");
        let editable_src = tmp_path.join("src");
        fs::create_dir_all(&site_packages).expect("create site-packages dir");
        fs::create_dir_all(&editable_src).expect("create editable src dir");

        let mut db = test_db();
        let site_packages_sys = SystemPath::from_std_path(&site_packages).unwrap();

        // Register the site-packages directory as a `FileRoot`, exactly as
        // `discovered_environment` does in production.
        db.files()
            .try_add_root(&db, site_packages_sys, FileRootKind::SearchPath);

        let result1 = editables(&db, &site_packages);
        assert!(result1.is_empty());

        // Create a `.pth` file and sync it, exactly as
        // `did_change_watched_files` does on a `.pth` CREATE event. Syncing a
        // new file bumps its parent directory, which the scan depends on.
        let pth_file = site_packages.join("editable_package.pth");
        fs::write(&pth_file, "../src\n").expect("write pth");
        File::sync_path(&mut db, SystemPath::from_std_path(&pth_file).unwrap());

        let result2 = editables(&db, &site_packages);
        assert_eq!(result2.len(), 1);
        assert_eq!(canonicalize(&result2[0]), canonicalize(&editable_src),);
    }

    /// An editable install of the workspace itself must not turn workspace
    /// files into a high-durability `SearchPath` root: `resolver_environment`
    /// registers the workspace as a `Project` root first, so ty skips it.
    #[test]
    fn test_editable_self_install_keeps_the_workspace_a_project_root() {
        use std::fs;
        use tempfile::TempDir;

        let tmp = TempDir::new().expect("tempdir");
        let tmp_path = canonicalize(tmp.path());
        let workspace = tmp_path.join("workspace");
        let src = workspace.join("src");
        let site_packages = tmp_path.join("site-packages");
        fs::create_dir_all(src.join("pkg")).expect("create workspace src");
        fs::create_dir_all(&site_packages).expect("create site-packages dir");
        fs::write(src.join("pkg").join("__init__.py"), "").expect("write module");
        fs::write(
            site_packages.join("_workspace.pth"),
            format!("{}\n", src.display()),
        )
        .expect("write pth");

        let db = test_db();
        let config = PythonConfig::frozen(&db, system_path(&workspace), None);
        let _ = resolver_environment(&db, config);

        // A lookup that misses the static paths makes ty compute the dynamic
        // ones, which is where it registers roots for editable installs.
        let workspace_sys = SystemPathBuf::from_path_buf(workspace.clone()).unwrap();
        let site_packages_sys = SystemPathBuf::from_path_buf(site_packages.clone()).unwrap();
        let environment = resolver_environment_from_parts(
            &db,
            vec![workspace_sys],
            vec![site_packages_sys],
            None,
            PythonVersion::latest_ty(),
        );
        let missing = ModuleName::new("hydra_lsp_no_such_module").unwrap();
        assert!(resolve_module_confident(&db, environment, &missing).is_none());

        let module = SystemPathBuf::from_path_buf(src.join("pkg").join("__init__.py")).unwrap();
        let root = db
            .files()
            .root(&db, &module)
            .expect("workspace file has a root");
        assert_eq!(root.kind_at_time_of_creation(&db), FileRootKind::Project);
    }
}
