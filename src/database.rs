use std::panic::AssertUnwindSafe;
use std::sync::{Arc, LazyLock, OnceLock};

use ruff_db::diagnostic::Diagnostic;
use ruff_db::files::{File, Files};
use ruff_db::system::{OsSystem, System, SystemPath};
use ruff_db::vendored::VendoredFileSystem;
use salsa::Database as _;
use ty_project::{Db as _, Project, ProjectMetadata, UvEnvironments};
use ty_python_core::ProgramFile;
use ty_python_core::program::UseDefaultStrategy;
use ty_python_semantic::dependency::DependencyMetadata;
use ty_python_semantic::lint::{LintRegistry, RuleSelection};
use ty_python_semantic::{AnalysisSettings, PythonVersionWithSource, default_lint_registry};

use crate::config::create_editor_documents;
use crate::python::environment::{PythonConfig, program, python_version_with_source};

/// The core Salsa database for hydrust.
///
/// Implements `ruff_db::Db` (which extends `salsa::Database`) to provide:
/// - File tracking and interning via `Files`
/// - File system access via `OsSystem`
/// - Source text caching (via ruff_db::source::source_text)
/// - Line index caching (via ruff_db::source::line_index)
///
/// This database serves as the foundation for incremental caching of
/// YAML parsing, Python analysis, and all LSP queries.
#[salsa::db]
#[derive(Clone)]
pub struct HydraDatabase {
    storage: salsa::Storage<Self>,
    files: Files,
    system: OsSystem,
    vendored: VendoredFileSystem,
    python_config: Option<PythonConfig>,
    /// The Python files that a rename searches. The first rename creates it.
    project: Arc<OnceLock<Project>>,
    uv: UvEnvironments,
}

impl HydraDatabase {
    /// Create a new database rooted at the given working directory.
    pub fn new(cwd: &SystemPath) -> Self {
        let db = Self {
            storage: salsa::Storage::default(),
            files: Files::default(),
            system: OsSystem::new(cwd),
            vendored: vendored_typeshed(),
            python_config: None,
            project: Arc::default(),
            uv: UvEnvironments::default(),
        };
        // Before any query, so a query that finds no open document depends on it.
        create_editor_documents(&db);
        db
    }

    /// Set the config ty's semantic queries run under. Salsa does not track
    /// this field, so set it once, before the first of those queries.
    pub fn set_python_config(&mut self, config: PythonConfig) {
        self.python_config = Some(config);
    }

    /// Search the workspace for Python files, unless the database has them. The threads of the
    /// search replace the payload of a cancellation with their own, so give it again.
    pub(crate) fn index_python_files(&self) {
        let search = AssertUnwindSafe(|| drop(self.project().files(self)));
        if let Err(payload) = std::panic::catch_unwind(search) {
            self.unwind_if_revision_cancelled();
            std::panic::resume_unwind(payload);
        }
    }

    /// Search the workspace again for Python files, before the next rename.
    pub(crate) fn reload_python_files(&mut self) {
        if let Some(project) = self.project.get().copied() {
            project.set_included_paths(self, Vec::new());
        }
    }

    fn create_project(&self) -> Project {
        let config = self.python_config.expect(NO_PYTHON_CONFIG);
        let root = config.workspace_root(self).clone();
        let metadata = ProjectMetadata::new("workspace", root);
        let options = metadata.to_merged_options();
        let Ok((program, _)) =
            options.to_program_settings(&self.system, &self.vendored, &UseDefaultStrategy);
        let Ok((settings, _)) = options.to_settings(self, &UseDefaultStrategy);
        drop(options);
        Project::builder(Box::new(metadata), Box::new(settings), program, Vec::new()).new(self)
    }
}

/// hydrust reports none of ty's lints, so none are enabled.
static RULE_SELECTION: LazyLock<RuleSelection> = LazyLock::new(RuleSelection::default);

static ANALYSIS_SETTINGS: LazyLock<AnalysisSettings> = LazyLock::new(AnalysisSettings::default);

/// Implements ty's semantic database traits for a database with a
/// `python_config: Option<PythonConfig>` field.
///
/// hydrust asks ty for types but does not run ty's checker, so no file is
/// checked and ty collects no diagnostics.
macro_rules! impl_semantic_db {
    ($db:ty) => {
        #[salsa::db]
        impl ty_python_core::Db for $db {
            fn should_check_file(&self, _file: File) -> bool {
                false
            }
        }

        #[salsa::db]
        impl ty_python_semantic::Db for $db {
            fn check_file(&self, _file: File) -> Vec<Diagnostic> {
                Vec::new()
            }

            fn program_file(&self, file: File) -> ProgramFile<'_> {
                let config = self.python_config.expect(NO_PYTHON_CONFIG);
                program(self, config).program_file(self, file)
            }

            fn python_version_with_source(&self, _file: File) -> &PythonVersionWithSource {
                let config = self.python_config.expect(NO_PYTHON_CONFIG);
                python_version_with_source(self, config)
            }

            fn rule_selection(&self, _file: File) -> &RuleSelection {
                &RULE_SELECTION
            }

            fn lint_registry(&self) -> &LintRegistry {
                default_lint_registry()
            }

            fn analysis_settings(&self, _file: File) -> &AnalysisSettings {
                &ANALYSIS_SETTINGS
            }

            fn dependency_metadata(&self, _file: File) -> Option<&DependencyMetadata> {
                None
            }

            fn verbose(&self) -> bool {
                false
            }

            fn is_open_file(&self, _file: File) -> bool {
                false
            }

            fn dyn_clone(&self) -> Box<dyn ty_python_semantic::Db> {
                Box::new(self.clone())
            }
        }
    };
}

const NO_PYTHON_CONFIG: &str = "set_python_config must be called before ty's semantic queries";

/// The vendored typeshed stubs, shared by every database instance.
///
/// `ty_vendored` keeps the zip archive in a `LazyLock` and `VendoredFileSystem`
/// is `Arc`-backed, so cloning it per database is a refcount bump, not a copy.
/// See [`crate::python::typeshed`] for how these stubs are addressed.
fn vendored_typeshed() -> VendoredFileSystem {
    ty_vendored::file_system().clone()
}

#[salsa::db]
impl ruff_db::Db for HydraDatabase {
    fn vendored(&self) -> &VendoredFileSystem {
        &self.vendored
    }

    fn system(&self) -> &dyn System {
        &self.system
    }

    fn files(&self) -> &Files {
        &self.files
    }
}

#[salsa::db]
impl ty_module_resolver::Db for HydraDatabase {}

impl_semantic_db!(HydraDatabase);

#[salsa::db]
impl ty_project::Db for HydraDatabase {
    fn project(&self) -> Project {
        *self.project.get_or_init(|| self.create_project())
    }

    fn uv_environments(&self) -> &UvEnvironments {
        &self.uv
    }

    fn dyn_clone(&self) -> Box<dyn ty_project::Db> {
        Box::new(self.clone())
    }
}

#[salsa::db]
impl salsa::Database for HydraDatabase {}

#[cfg(test)]
pub mod tests {
    use super::*;
    use ruff_db::system::{DbWithTestSystem, TestSystem};

    /// Test database using an in-memory filesystem.
    #[salsa::db]
    #[derive(Clone)]
    pub struct TestDb {
        storage: salsa::Storage<Self>,
        files: Files,
        system: TestSystem,
        vendored: VendoredFileSystem,
        python_config: Option<PythonConfig>,
    }

    impl Default for TestDb {
        /// Mirrors `HydraDatabase`: the vendored typeshed must be present or
        /// every `builtins.*` target would resolve differently under test than
        /// in the server.
        fn default() -> Self {
            Self {
                storage: salsa::Storage::default(),
                files: Files::default(),
                system: TestSystem::default(),
                vendored: vendored_typeshed(),
                python_config: None,
            }
        }
    }

    impl TestDb {
        pub fn new() -> Self {
            Self::default()
        }

        /// A database that records each query it executes. Read the record
        /// with [`TestDb::take_executed`].
        pub fn with_execution_log() -> (Self, ExecutionLog) {
            let log = ExecutionLog::default();
            let keys = log.0.clone();
            let storage = salsa::Storage::new(Some(Box::new(move |event: salsa::Event| {
                if let salsa::EventKind::WillExecute { database_key } = event.kind {
                    keys.lock().push(database_key);
                }
            })));
            let db = Self {
                storage,
                ..Self::default()
            };
            (db, log)
        }

        /// See [`HydraDatabase::set_python_config`].
        pub fn set_python_config(&mut self, config: PythonConfig) {
            self.python_config = Some(config);
        }

        /// The names of the queries executed since the last call, in order.
        pub fn take_executed(&self, log: &ExecutionLog) -> Vec<String> {
            let db: &dyn salsa::Database = self;
            std::mem::take(&mut *log.0.lock())
                .into_iter()
                .map(|key| {
                    db.ingredient_debug_name(key.ingredient_index())
                        .into_owned()
                })
                .collect()
        }
    }

    /// The queries a [`TestDb::with_execution_log`] database has executed.
    #[derive(Clone, Default)]
    pub struct ExecutionLog(std::sync::Arc<parking_lot::Mutex<Vec<salsa::DatabaseKeyIndex>>>);

    #[salsa::db]
    impl ruff_db::Db for TestDb {
        fn vendored(&self) -> &VendoredFileSystem {
            &self.vendored
        }

        fn system(&self) -> &dyn System {
            &self.system
        }

        fn files(&self) -> &Files {
            &self.files
        }
    }

    impl DbWithTestSystem for TestDb {
        fn test_system(&self) -> &TestSystem {
            &self.system
        }

        fn test_system_mut(&mut self) -> &mut TestSystem {
            &mut self.system
        }
    }

    #[salsa::db]
    impl ty_module_resolver::Db for TestDb {}

    impl_semantic_db!(TestDb);

    #[salsa::db]
    impl salsa::Database for TestDb {}

    /// The types ty infers for the values of `file`'s top-level assignments.
    fn assigned_types(db: &dyn ty_python_semantic::Db, file: File) -> Vec<String> {
        use ty_python_semantic::{HasType, ProgramEnvironment, SemanticModel};

        let program_file = db.program_file(file);
        let module = ruff_db::parsed::parsed_module(db, program_file.python_file(db)).load(db);
        let model = SemanticModel::new(db, program_file);
        let environment = ProgramEnvironment::from_program(model.program());
        module
            .suite()
            .iter()
            .filter_map(|statement| statement.as_assign_stmt())
            .map(|assignment| {
                let ty = assignment.value.inferred_type(&model).expect("a type");
                ty.display(db, &environment).to_string()
            })
            .collect()
    }

    #[test]
    fn test_ty_infers_types_across_workspace_and_stdlib() {
        use crate::python::test_support::{canonicalize, system_path, test_db, write_file};

        let tmp = tempfile::TempDir::new().expect("tempdir");
        let workspace = canonicalize(tmp.path());
        write_file(&workspace.join("pkg/models.py"), "class Model: ...\n");
        let main = workspace.join("main.py");
        write_file(
            &main,
            "import os\nfrom pkg.models import Model\nmodel = Model()\nsep = os.sep\n",
        );

        let mut db = test_db();
        let config = PythonConfig::frozen(
            &db,
            system_path(&workspace),
            Some("/nonexistent/python".into()),
        );
        db.set_python_config(config);

        let file = ruff_db::files::system_path_to_file(&db, system_path(&main)).unwrap();
        assert_eq!(assigned_types(&db, file), ["Model", "LiteralString"]);
    }

    #[test]
    fn test_testdb_infers_types() {
        use ruff_db::system::DbWithWritableSystem;

        // Discovery runs on the real filesystem, which needs an absolute root.
        let workspace = crate::python::test_support::filesystem_root().join("workspace");
        let main = workspace.join("main.py");

        let mut db = TestDb::new();
        db.write_file(&main, "value = len(\"ab\")\n")
            .expect("write file");
        let config = PythonConfig::frozen(&db, workspace, Some("/nonexistent/python".into()));
        db.set_python_config(config);

        let file = ruff_db::files::system_path_to_file(&db, &main).unwrap();
        assert_eq!(assigned_types(&db, file), ["Literal[2]"]);
    }

    #[test]
    fn test_hydra_database_creation() {
        use ruff_db::Db;
        let db = crate::python::test_support::test_db();
        // Verify the database is functional
        let _files = db.files();
    }

    #[test]
    fn test_hydra_database_memory_usage_after_queries() {
        use crate::yaml::document::{Document, is_hydra_file, parsed_yaml};

        let mut db = TestDb::new();
        let doc = Document::new(
            &db,
            "# @hydra\nmodel:\n  _target_: my.Mod\n".to_string(),
            1,
            None,
        );
        // Run some queries to populate the memo table
        let _ = is_hydra_file(&db, doc);
        let _ = parsed_yaml(&db, doc);

        // memory_usage should reflect the cached queries
        let db_ref: &mut dyn salsa::Database = &mut db;
        let info = db_ref.memory_usage();
        let total_memos: usize = info.queries.values().map(|q| q.count()).sum();
        assert!(total_memos > 0, "should have cached query memos");
    }

    #[test]
    fn test_testdb_new() {
        let db = TestDb::new();
        // Verify basic salsa operations work
        let doc = crate::yaml::document::Document::new(&db, "test".to_string(), 0, None);
        assert_eq!(doc.text(&db), "test");
    }

    #[test]
    fn test_hydra_database_clone() {
        use crate::yaml::document::{Document, is_hydra_file};

        let db = crate::python::test_support::test_db();
        let doc = Document::new(&db, "# @hydra\n_target_: a.B\n".to_string(), 1, None);
        let _ = is_hydra_file(&db, doc);

        // Clone should work (used for snapshot-based concurrency)
        let db2 = db.clone();
        // Snapshot should see the same cached result
        let result = is_hydra_file(&db2, doc);
        assert!(result);
    }
}
