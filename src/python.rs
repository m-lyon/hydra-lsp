pub(crate) mod annotation;
mod classify;
mod dataclass;
pub(crate) mod definition;
pub(crate) mod docstring;
mod env;
pub(crate) mod environment;
pub(crate) mod extract;
pub(crate) mod format;
pub(crate) mod import_resolver;
pub(crate) mod location;
pub(crate) mod members;
pub(crate) mod model;
pub(crate) mod modules;
pub(crate) mod mro;
pub(crate) mod names;
pub(crate) mod reachable;
mod resolve;
mod stub_mapping;
pub(crate) mod typeshed;

/// Helpers shared by the unit tests of the modules above.
#[cfg(test)]
pub(crate) mod test_support {
    use ruff_db::files::{File, FilePath, system_path_to_file};
    use ruff_db::system::{SystemPath, SystemPathBuf};
    use ruff_db::vendored::VendoredPathBuf;
    use ruff_python_ast::PythonVersion;
    use std::path::{Path, PathBuf};
    use ty_module_resolver::ResolverEnvironment;

    use super::environment::{PythonConfig, resolver_environment_from_parts};
    use super::model::{
        ClassInfo, DefinitionInfo, FunctionSignature, MethodInfo, ParameterInfo, ParameterKind,
        SourceRange,
    };
    use super::modules::resolve_module_by_name;
    use super::stub_mapping::definition_with_source;
    use crate::database::HydraDatabase;

    /// The `tests/workspace/<name>` fixture directory.
    pub(crate) fn fixture_dir(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("workspace")
            .join(name)
    }

    /// The `tests/workspace/simple` fixture directory.
    pub(crate) fn get_simple_test_dir() -> PathBuf {
        fixture_dir("simple")
    }

    /// The function `info` describes. Panics on anything else.
    pub(crate) fn expect_function(info: DefinitionInfo) -> FunctionSignature {
        match info {
            DefinitionInfo::Function(signature) => signature,
            other => panic!("expected a function, got {other:?}"),
        }
    }

    /// The method `info` describes. Panics on anything else.
    pub(crate) fn expect_method(info: DefinitionInfo) -> MethodInfo {
        match info {
            DefinitionInfo::Method(method) => method,
            other => panic!("expected a method, got {other:?}"),
        }
    }

    /// The class `info` describes. Panics on anything else.
    pub(crate) fn expect_class(info: DefinitionInfo) -> ClassInfo {
        match info {
            DefinitionInfo::Class(class) => class,
            other => panic!("expected a class, got {other:?}"),
        }
    }

    /// Write `contents` to `path`, creating the parent directories first.
    pub(crate) fn write_file(path: &Path, contents: &str) {
        std::fs::create_dir_all(path.parent().expect("path has a parent")).expect("create dirs");
        let previous = std::fs::metadata(path)
            .and_then(|data| data.modified())
            .ok();
        std::fs::write(path, contents).expect("write file");
        if let Some(previous) = previous {
            std::fs::File::options()
                .write(true)
                .open(path)
                .and_then(|file| file.set_modified(previous + std::time::Duration::from_secs(1)))
                .expect("set the modification time");
        }
    }

    /// Write a minimal virtual environment at `venv`: an interpreter file, a
    /// site-packages directory and a `pyvenv.cfg` naming `version`, such as
    /// `3.9.18`. Returns the site-packages directory.
    pub(crate) fn write_venv(venv: &Path, version: &str) -> PathBuf {
        let minor = version.split('.').take(2).collect::<Vec<_>>().join(".");
        let (exe, site_packages) = if cfg!(target_os = "windows") {
            (
                venv.join(r"Scripts\python.exe"),
                venv.join(r"Lib\site-packages"),
            )
        } else {
            (
                venv.join("bin/python"),
                venv.join(format!("lib/python{minor}/site-packages")),
            )
        };
        write_file(&exe, "");
        std::fs::create_dir_all(&site_packages).expect("create site-packages");
        write_file(
            &venv.join("pyvenv.cfg"),
            &format!("home = {}\nversion = {version}\n", venv.display()),
        );
        site_packages
    }

    /// Sets `path`'s mtime to `secs` after the Unix epoch.
    pub(crate) fn set_mtime(path: &Path, secs: u64) -> std::io::Result<()> {
        std::fs::File::options()
            .write(true)
            .open(path)?
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
    }

    /// `path` as a `SystemPathBuf`.
    pub(crate) fn system_path(path: &Path) -> SystemPathBuf {
        SystemPathBuf::from_path_buf(path.to_path_buf()).expect("UTF-8 path")
    }

    /// The `File` for `path`, which must be an existing file.
    pub(crate) fn system_file(db: &dyn ruff_db::Db, path: &Path) -> File {
        system_path_to_file(db, system_path(path)).expect("file exists")
    }

    /// The host path of `file`, which must be on disk.
    pub(crate) fn disk_path(db: &dyn ruff_db::Db, file: File) -> PathBuf {
        let path = file.path(db).as_system_path().expect("a file on disk");
        path.as_std_path().to_path_buf()
    }

    /// `path` canonicalized the way ty does it. On Windows this drops the
    /// `\\?\` prefix that `std::fs::canonicalize` adds.
    pub(crate) fn canonicalize(path: &Path) -> PathBuf {
        let canonical = std::fs::canonicalize(path).expect("canonicalize path");
        system_path(&canonical)
            .simplified()
            .as_std_path()
            .to_path_buf()
    }

    /// The root of the filesystem the tests run on: `/`, or the current drive's
    /// root on Windows. `OsSystem` needs an absolute current directory.
    pub(crate) fn filesystem_root() -> SystemPathBuf {
        let cwd = std::env::current_dir().expect("current directory");
        system_path(cwd.ancestors().last().expect("an absolute path has a root"))
    }

    /// Build a fresh `HydraDatabase` for tests. Each call is a clean db so
    /// tests don't share salsa caches.
    pub(crate) fn test_db() -> HydraDatabase {
        HydraDatabase::new(&filesystem_root())
    }

    /// A database whose Python config has `workspace` and no interpreter.
    pub(crate) fn database(workspace: &Path) -> (HydraDatabase, PythonConfig) {
        let mut db = test_db();
        let interpreter = Some("/nonexistent/python".into());
        let config = PythonConfig::frozen(&db, system_path(workspace), interpreter);
        db.set_python_config(config);
        (db, config)
    }

    /// A parameter with no annotation or default.
    pub(crate) fn sig_param(name: &str, kind: ParameterKind) -> ParameterInfo {
        ParameterInfo {
            name: name.to_string(),
            kind,
            type_annotation: None,
            default_value: None,
        }
    }

    /// A plain signature for `name`, with no return type, docstring or overloads.
    pub(crate) fn sig_for(name: &str, parameters: Vec<ParameterInfo>) -> FunctionSignature {
        FunctionSignature {
            name: name.to_string(),
            parameters,
            return_type: None,
            docstring: None,
            is_overloaded: false,
            is_uncertain: false,
            overloads: Vec::new(),
            range: SourceRange::default(),
        }
    }

    /// `extract_definition_info` with `roots` as the first-party search roots.
    pub(crate) fn extract_definition_info(
        db: &dyn ty_python_semantic::Db,
        target: &str,
        roots: &[PathBuf],
    ) -> Result<super::model::ResolvedDefinition, super::model::ResolveError> {
        super::resolve::extract_definition_info(
            db,
            target,
            super::environment::resolver_environment_for_roots(db, roots),
        )
    }

    /// A workspace, a site-packages directory and an interpreter's stdlib
    /// directory on disk, each starting empty.
    pub(crate) struct Layout {
        _tmp: tempfile::TempDir,
        pub(crate) workspace: PathBuf,
        pub(crate) site_packages: PathBuf,
        pub(crate) stdlib: PathBuf,
    }

    /// The path of the vendored `builtins` stub.
    pub(crate) fn builtins_stub() -> FilePath {
        vendored("stdlib/builtins.pyi")
    }

    pub(crate) fn docstring(info: &DefinitionInfo) -> Option<&str> {
        match info {
            DefinitionInfo::Function(sig) => sig.docstring.as_deref(),
            DefinitionInfo::Class(class) => class.docstring.as_deref(),
            DefinitionInfo::Method(method) => method.signature.docstring.as_deref(),
        }
    }

    impl Layout {
        pub(crate) fn new() -> Self {
            let tmp = tempfile::TempDir::new().expect("tempdir");
            let root = canonicalize(tmp.path());
            let workspace = root.join("workspace");
            let site_packages = root.join("venv").join("site-packages");
            let stdlib = root.join("python").join("lib");
            std::fs::create_dir_all(&workspace).expect("create workspace");
            std::fs::create_dir_all(&site_packages).expect("create site-packages");
            std::fs::create_dir_all(&stdlib).expect("create stdlib");
            Self {
                _tmp: tmp,
                workspace,
                site_packages,
                stdlib,
            }
        }

        pub(crate) fn db(&self) -> HydraDatabase {
            HydraDatabase::new(SystemPath::from_std_path(&self.workspace).unwrap())
        }

        pub(crate) fn environment<'db>(&self, db: &'db HydraDatabase) -> ResolverEnvironment<'db> {
            resolver_environment_from_parts(
                db,
                vec![system_path(&self.workspace)],
                vec![system_path(&self.site_packages)],
                Some(system_path(&self.stdlib)),
                PythonVersion::latest_ty(),
            )
        }

        pub(crate) fn resolve(&self, module: &str) -> Option<FilePath> {
            let db = self.db();
            resolve_module_by_name(&db, module, self.environment(&db))
                .map(|file| file.path(&db).clone())
        }

        /// The definition `target` resolves to, with the path of its typing
        /// file and of its runtime source, if any.
        pub(crate) fn definition(
            &self,
            target: &str,
        ) -> (DefinitionInfo, FilePath, Option<FilePath>) {
            let db = self.db();
            let def = definition_with_source(&db, target, self.environment(&db))
                .unwrap_or_else(|err| panic!("{target} should resolve: {err}"));
            let source = def
                .source
                .as_ref()
                .map(|source| source.file.path(&db).clone());
            (def.definition_info, def.file.path(&db).clone(), source)
        }
    }

    /// The path of the file at `path` on disk.
    pub(crate) fn on_disk(path: &Path) -> FilePath {
        system_path(path).into()
    }

    /// The path of the vendored typeshed file at `path`.
    pub(crate) fn vendored(path: &str) -> FilePath {
        VendoredPathBuf::from(path).into()
    }
}
