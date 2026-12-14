//! The contexts a config runs in. A context is one Hydra launch: a primary config, a search
//! path and overrides. The project file, the `run` header directive and the flags of
//! `hydrust check` state contexts; [`file_contexts`] gives the contexts of one file.
//!
//! Contexts are found on demand for one file. Nothing here lists a directory.

mod glob;
mod launch;
mod main_decorator;
mod overrides;
mod project;
mod reach;

use ruff_db::system::{SystemPath, SystemPathBuf};
use tower_lsp::lsp_types::Range;

pub use launch::{Launch, LaunchError, is_override_argument, long_flag, split_arguments};
pub use main_decorator::{HydraMain, HydraMainError, hydra_main};
pub use overrides::{Override, OverrideError, OverrideKind, expand_sweeps};
pub use project::{
    ContextBlock, PROJECT_FILE_NAMES, ProjectFile, is_project_file_name, load_project_file,
};
pub use reach::{Reach, reach};

use crate::compose::{ConfigSearchPath, OpenDocuments, ResolvedSearchPath};
use crate::python::environment::PythonConfig;
use crate::yaml::RunDirective;

pub(crate) const CONFIG_EXTENSION: &str = ".yaml";

/// One Hydra launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Context {
    /// The primary config: its path from the first root of the search path, with no
    /// `.yaml`, such as `config` or `../full/benchmark/sbc`. `None` when the launch names
    /// none.
    pub primary: Option<String>,
    /// The roots the launch declares, in Hydra's order: the config path, then the config
    /// directory. [`Context::resolve`] adds the `hydra.searchpath` of the primary config.
    pub search_path: ConfigSearchPath,
    /// The overrides, not applied. A value can be a pattern of the project file, such as
    /// `*`, when the file is not the config that the override selects.
    pub overrides: Vec<Override>,
    /// The directory that a relative root starts at.
    pub base: SystemPathBuf,
}

impl Context {
    /// The search path of this launch, with the directory of each root and with the
    /// `hydra.searchpath` roots of the primary config.
    pub fn resolve(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        open: &dyn OpenDocuments,
    ) -> ResolvedSearchPath {
        let declared = self.search_path.resolve(db, python, &self.base);
        let Some(primary) = &self.primary else {
            return declared;
        };
        let Some(file) = declared.find_config(db, open, primary) else {
            return declared;
        };
        let parsed = file.document.parsed(db);
        let Some(tree) = parsed.result().ok().and_then(|parsed| parsed.tree.as_ref()) else {
            return declared;
        };
        let mut search_path = self.search_path.clone();
        search_path.extend_from_config(tree);
        search_path.resolve(db, python, &self.base)
    }

    /// The config group of the file `path` in this launch: the group of the primary
    /// config when `path` is the primary config, else its directory from the first root
    /// that holds it. `None` when the search path does not hold the file.
    pub fn group_of(
        &self,
        db: &dyn ruff_db::Db,
        open: &dyn OpenDocuments,
        search_path: &ResolvedSearchPath,
        path: &SystemPath,
    ) -> Option<String> {
        if let Some(primary) = &self.primary
            && search_path
                .find_config(db, open, primary)
                .is_some_and(|file| *file.path == *path)
        {
            return Some(parent_group(primary).to_string());
        }
        search_path.locate(path).map(|location| location.group)
    }
}

pub(crate) fn parent_group(config_path: &str) -> &str {
    config_path.rsplit_once('/').map_or("", |(group, _)| group)
}

/// How a file takes part in the declared launches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileStatus {
    /// The file has a context of its own.
    Runnable,
    /// The file is in a declared config directory and no launch names it. Other configs
    /// source it.
    Fragment,
    /// No declaration covers the file.
    Unknown,
}

/// A `run` directive that gives no context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectiveError {
    /// The range of the directive.
    pub range: Range,
    pub message: String,
}

/// The contexts of one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileContexts {
    pub status: FileStatus,
    pub contexts: Vec<Context>,
    pub errors: Vec<DirectiveError>,
}

impl FileContexts {
    pub fn unknown() -> Self {
        Self {
            status: FileStatus::Unknown,
            contexts: Vec::new(),
            errors: Vec::new(),
        }
    }

    /// The contexts that flags of `hydrust check` state for a file.
    pub fn explicit(contexts: Vec<Context>) -> Self {
        Self {
            status: FileStatus::Runnable,
            contexts,
            errors: Vec::new(),
        }
    }

    pub fn is_runnable(&self) -> bool {
        self.status == FileStatus::Runnable
    }
}

/// The contexts the config file `path` runs in, and its status.
///
/// The `run` directives of the file state its contexts. A file with none takes them from
/// the first block of `project` that makes it runnable. `path` must be absolute.
pub fn file_contexts(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    open: &dyn OpenDocuments,
    project: Option<&ProjectFile>,
    path: &SystemPath,
    run_directives: &[RunDirective],
) -> FileContexts {
    if run_directives.is_empty() {
        return match project {
            Some(project) => project.file_contexts(db, python, path),
            None => FileContexts::unknown(),
        };
    }
    let mut contexts = Vec::new();
    let mut errors = Vec::new();
    let directory = path.parent().unwrap_or(path);
    for directive in run_directives {
        match directive_contexts(db, python, open, directory, path, &directive.text) {
            Ok(found) => contexts.extend(found),
            Err(message) => errors.push(DirectiveError {
                range: directive.range,
                message,
            }),
        }
    }
    FileContexts {
        status: if contexts.is_empty() {
            FileStatus::Unknown
        } else {
            FileStatus::Runnable
        },
        contexts,
        errors,
    }
}

fn directive_contexts(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    open: &dyn OpenDocuments,
    directory: &SystemPath,
    path: &SystemPath,
    text: &str,
) -> Result<Vec<Context>, String> {
    let invalid = |error: LaunchError| format!("Invalid 'run' directive: {error}");
    let launch = Launch::parse_line(text).map_err(invalid)?;
    let contexts = launch
        .contexts(db, python, directory, Some(path))
        .map_err(invalid)?;
    for context in &contexts {
        match reach(db, python, open, context, path) {
            Reach::Reached | Reach::Uncertain => {}
            Reach::PrimaryNotFound(primary) => {
                return Err(format!(
                    "Invalid 'run' directive: could not find the primary config `{primary}`"
                ));
            }
            Reach::NotReached => {
                return Err(
                    "Invalid 'run' directive: the launch does not reach this file".to_string(),
                );
            }
        }
    }
    Ok(contexts)
}

#[cfg(test)]
mod tests {
    use tower_lsp::lsp_types::Position;

    use super::*;
    use crate::compose::NoOpenDocuments;
    use crate::compose::test_support::Fixture;
    use crate::database::HydraDatabase;
    use crate::python::test_support::test_db;
    use crate::yaml::parse;

    fn env(fixture: &Fixture) -> (HydraDatabase, PythonConfig) {
        let db = test_db();
        let python = PythonConfig::frozen(&db, fixture.path("."), Some("/nonexistent".into()));
        (db, python)
    }

    /// The contexts of the file at `path`, read from disk, with no project file.
    fn contexts_of(fixture: &Fixture, path: &str) -> FileContexts {
        let (db, python) = env(fixture);
        let path = fixture.path(path);
        let content = std::fs::read_to_string(path.as_std_path()).unwrap();
        let parsed = parse(&content).unwrap();
        file_contexts(
            &db,
            python,
            &NoOpenDocuments,
            None,
            &path,
            &parsed.run_directives,
        )
    }

    fn messages(contexts: &FileContexts) -> Vec<&str> {
        contexts
            .errors
            .iter()
            .map(|error| error.message.as_str())
            .collect()
    }

    #[test]
    fn a_file_with_no_declaration_is_unknown() {
        let fixture = Fixture::new();
        fixture.write("conf/config.yaml", "a: 1\n");
        assert_eq!(
            contexts_of(&fixture, "conf/config.yaml"),
            FileContexts::unknown()
        );
    }

    #[test]
    fn an_empty_run_is_the_launch_of_the_file_itself() {
        let fixture = Fixture::new();
        fixture.write("conf/config.yaml", "# hydrust: run[]\na: 1\n");

        let found = contexts_of(&fixture, "conf/config.yaml");

        assert_eq!(found.status, FileStatus::Runnable);
        assert_eq!(messages(&found), Vec::<&str>::new());
        assert_eq!(found.contexts.len(), 1);
        assert_eq!(found.contexts[0].primary.as_deref(), Some("config"));
        assert_eq!(
            found.contexts[0].search_path.roots(),
            [crate::compose::SearchPathRoot::Directory(
                fixture.path("conf")
            )]
        );
        assert!(found.contexts[0].overrides.is_empty());
    }

    #[test]
    fn each_run_line_is_a_context_and_paths_start_at_the_file() {
        let fixture = Fixture::new();
        fixture.write("conf/benchmark/config.yaml", "");
        fixture.write(
            "conf/full/benchmark/sbc.yaml",
            "# hydrust: run[-cp ../../benchmark -cn ../full/benchmark/sbc]\n# hydrust: run[predictor=baseline]\na: 1\n",
        );

        let found = contexts_of(&fixture, "conf/full/benchmark/sbc.yaml");

        assert_eq!(messages(&found), Vec::<&str>::new());
        assert_eq!(found.contexts.len(), 2);
        assert_eq!(
            found.contexts[0].primary.as_deref(),
            Some("../full/benchmark/sbc")
        );
        assert_eq!(
            found.contexts[0].search_path.roots(),
            [crate::compose::SearchPathRoot::Directory(
                fixture.path("conf/benchmark")
            )]
        );
        assert_eq!(found.contexts[1].primary.as_deref(), Some("sbc"));
        assert_eq!(
            found.contexts[1].overrides[0].to_string(),
            "predictor=baseline"
        );
    }

    #[test]
    fn a_run_directive_replaces_the_project_file() {
        let fixture = Fixture::new();
        fixture.write(
            "hydrust.toml",
            "[[context]]\nconfig-path = \"conf\"\nconfig-name = \"*\"\noverrides = [\"db=mysql\"]\n",
        );
        fixture.write("conf/plain.yaml", "a: 1\n");
        fixture.write("conf/config.yaml", "# hydrust: run[db=postgres]\na: 1\n");
        let (db, python) = env(&fixture);
        let project = load_project_file(&db, &fixture.path(".")).unwrap().unwrap();
        let contexts = |path: &str| {
            let path = fixture.path(path);
            let content = std::fs::read_to_string(path.as_std_path()).unwrap();
            file_contexts(
                &db,
                python,
                &NoOpenDocuments,
                Some(&project),
                &path,
                &parse(&content).unwrap().run_directives,
            )
        };

        let from_project = contexts("conf/plain.yaml");
        assert_eq!(from_project.contexts.len(), 1);
        assert_eq!(
            from_project.contexts[0].overrides[0].to_string(),
            "db=mysql"
        );

        let from_header = contexts("conf/config.yaml");
        assert_eq!(from_header.contexts.len(), 1);
        assert_eq!(
            from_header.contexts[0].overrides[0].to_string(),
            "db=postgres"
        );
    }

    #[test]
    fn the_launch_must_reach_the_file() {
        let fixture = Fixture::new();
        fixture.write("conf/config.yaml", "defaults:\n  - db: mysql\n");
        fixture.write(
            "conf/db/mysql.yaml",
            "# hydrust: run[-cp .. -cn config]\nport: 1\n",
        );
        fixture.write(
            "conf/db/postgres.yaml",
            "# hydrust: run[-cp .. -cn config]\n# hydrust: run[-cp .. -cn config db=postgres]\nport: 2\n",
        );
        fixture.write("conf/db/lost.yaml", "# hydrust: run[-cp .. -cn missing]\n");

        let reached = contexts_of(&fixture, "conf/db/mysql.yaml");
        assert_eq!(messages(&reached), Vec::<&str>::new());
        assert_eq!(reached.contexts.len(), 1);

        let by_override = contexts_of(&fixture, "conf/db/postgres.yaml");
        assert_eq!(
            messages(&by_override),
            ["Invalid 'run' directive: the launch does not reach this file"]
        );
        assert_eq!(
            by_override.errors[0].range,
            Range::new(Position::new(0, 11), Position::new(0, 33))
        );
        assert_eq!(by_override.contexts.len(), 1);
        assert_eq!(by_override.status, FileStatus::Runnable);

        let lost = contexts_of(&fixture, "conf/db/lost.yaml");
        assert_eq!(
            messages(&lost),
            ["Invalid 'run' directive: could not find the primary config `missing`"]
        );
        assert_eq!(lost.status, FileStatus::Unknown);
    }

    #[test]
    fn a_launch_that_cannot_be_read_is_an_error_on_the_directive() {
        let fixture = Fixture::new();
        fixture.write(
            "app.py",
            "import hydra\n\n@hydra.main(config_name=NAME)\ndef main(cfg): ...\n",
        );
        fixture.write(
            "conf/config.yaml",
            "# hydrust: run[--multirun]\n# hydrust: run[--main app:main]\n# hydrust: run[--main app:other]\na: 1\n",
        );

        let found = contexts_of(&fixture, "conf/config.yaml");

        assert_eq!(
            messages(&found),
            [
                "Invalid 'run' directive: unknown flag `--multirun`: expected -cp, -cn, -cd, --main or an override",
                "Invalid 'run' directive: `config_name` of the `@hydra.main` decorator of `main` is not a string literal",
                "Invalid 'run' directive: the module `app` has no top-level function `other`",
            ]
        );
        assert!(found.contexts.is_empty());
    }

    #[test]
    fn main_supplies_the_config_path_and_name_of_a_run_directive() {
        let fixture = Fixture::new();
        fixture.write(
            "app/cli.py",
            "import hydra\n\n@hydra.main(config_path='conf', config_name='config')\ndef main(cfg): ...\n",
        );
        fixture.write("app/__init__.py", "");
        fixture.write("app/conf/config.yaml", "defaults:\n  - db: mysql\n");
        fixture.write(
            "app/conf/db/mysql.yaml",
            "# hydrust: run[--main app.cli:main]\n",
        );

        let found = contexts_of(&fixture, "app/conf/db/mysql.yaml");

        assert_eq!(messages(&found), Vec::<&str>::new());
        assert_eq!(found.contexts[0].primary.as_deref(), Some("config"));
        assert_eq!(
            found.contexts[0].search_path.roots(),
            [crate::compose::SearchPathRoot::Directory(
                fixture.path("app/conf")
            )]
        );
    }

    #[test]
    fn the_resolved_search_path_has_the_roots_of_the_primary_config() {
        let fixture = Fixture::new();
        fixture.write(
            "conf/config.yaml",
            "# hydrust: run[]\nhydra:\n  searchpath:\n    - file://../shared\n",
        );
        fixture.write("shared/db/mysql.yaml", "");
        let (db, python) = env(&fixture);
        let found = contexts_of(&fixture, "conf/config.yaml");
        let context = &found.contexts[0];

        let resolved = context.resolve(&db, python, &NoOpenDocuments);

        assert_eq!(
            resolved.directories(),
            [Some(fixture.path("conf")), Some(fixture.path("shared"))]
        );
        assert_eq!(
            context.group_of(
                &db,
                &NoOpenDocuments,
                &resolved,
                &fixture.path("conf/config.yaml")
            ),
            Some(String::new())
        );
        assert_eq!(
            context.group_of(
                &db,
                &NoOpenDocuments,
                &resolved,
                &fixture.path("shared/db/mysql.yaml")
            ),
            Some("db".to_string())
        );
        assert_eq!(
            context.group_of(
                &db,
                &NoOpenDocuments,
                &resolved,
                &fixture.path("other/x.yaml")
            ),
            None
        );
    }
}
