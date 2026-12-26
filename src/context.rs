//! The context a config runs in. A context is one Hydra launch: a primary config, a search
//! path and overrides. The project file, the `run` header directive and the flags of
//! `hydrust check call` declare the contexts, and Hydra calls in Python files state them.

pub(crate) mod config_store;
mod entry;
mod expand;
mod glob;
mod inferred;
mod installed;
mod launch;
mod main_decorator;
mod overrides;
mod project;
mod python_names;
mod reach;
mod store_object;

use ruff_db::system::{SystemPath, SystemPathBuf};
use tower_lsp::lsp_types::Range;

use config_store::{Stored, launch_store};
pub use entry::{EntryCode, EntryPoint};
pub(crate) use glob::has_wildcard;
pub use inferred::PythonCall;
use inferred::{Problem, PythonLaunch, is_within, python_launches};
pub(crate) use inferred::{can_find_primary, search_python_files};
pub use launch::{Launch, LaunchError, is_override_argument, long_flag};
pub use main_decorator::{HydraMain, HydraMainError};
pub(crate) use overrides::is_group_key;
pub use overrides::{Override, OverrideError, OverrideKind};
pub use project::{
    ContextBlock, PROJECT_FILE_NAMES, ProjectFile, is_project_file_name, load_project_file,
};
pub use reach::{Reach, reach};

use crate::compose::{
    ConfigFile, ConfigSearchPath, OpenDocuments, ResolvedSearchPath, VersionBase,
    searchpath_override,
};
use crate::python::environment::PythonConfig;
use crate::rules::DiagnosticRule;
use crate::yaml::ContextDirectives;

pub(crate) const CONFIG_EXTENSION: &str = ".yaml";

/// One Hydra launch.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Context {
    pub primary_config: Option<String>,
    pub search_path: ConfigSearchPath,
    pub overrides: Vec<Override>,
    pub base_directory: SystemPathBuf,
    /// The code that launches it.
    pub entry: EntryPoint,
    pub version_base: VersionBase,
    /// Whether a `*` or `?` in the option of an override is a pattern. The composition
    /// skips that override, because its option is not known.
    pub unexpanded_wildcards: bool,
}

impl Context {
    /// Whether the search of the installed packages can find a config that this launch uses.
    pub(crate) fn can_change(&self, db: &dyn ty_python_semantic::Db, python: PythonConfig) -> bool {
        launch_store(db, python, &self.entry).can_change()
    }

    /// Resolve the search path of this launch.
    pub fn resolve(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        open: &dyn OpenDocuments,
    ) -> ResolvedSearchPath {
        let store = launch_store(db, python, &self.entry);
        let declared = self
            .search_path
            .resolve(db, python, &self.base_directory)
            .with_version_base(self.version_base)
            .with_store(store.clone());
        let file = self.primary_file(db, open, &declared);
        let stored = match self.primary_config.as_deref() {
            Some(primary) if file.is_none() => declared.find_stored(primary),
            _ => None,
        };
        if file.is_none() && stored.is_none() {
            return declared;
        }
        let mut search_path = self.search_path.clone();
        if let Some(roots) = searchpath_override(&self.overrides) {
            search_path.extend(roots);
        } else {
            let parsed = file.map(|file| file.document.parsed(db));
            let tree = match (&parsed, &stored) {
                (Some(parsed), _) => parsed.result().ok().and_then(|parsed| parsed.tree.as_ref()),
                (None, Some(Stored::Config(stored))) => stored.tree.as_ref(),
                _ => None,
            };
            let Some(tree) = tree else {
                return declared;
            };
            search_path.extend_from_config(tree);
        }
        search_path
            .resolve(db, python, &self.base_directory)
            .with_version_base(self.version_base)
            .with_store(store)
    }

    /// Whether `other` gives the same config: it can start in other code that stores the same
    /// configs.
    fn is_same_launch(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        other: &Self,
    ) -> bool {
        let moved = Self {
            entry: self.entry.clone(),
            ..other.clone()
        };
        *self == moved
            && (self.entry == other.entry
                || launch_store(db, python, &self.entry).has_same_configs(&launch_store(
                    db,
                    python,
                    &other.entry,
                )))
    }

    /// Find the file of the primary config on `search_path`. Return `None` if this launch
    /// has no primary config, or if no root of `search_path` holds it.
    pub fn primary_file(
        &self,
        db: &dyn ruff_db::Db,
        open: &dyn OpenDocuments,
        search_path: &ResolvedSearchPath,
    ) -> Option<ConfigFile> {
        let primary = self.primary_config.as_deref()?;
        search_path.find_config(db, open, primary)
    }

    /// Find the config group of the file `path` in this launch. For the primary config,
    /// return the group of the primary config. For another file, return its directory
    /// from the first root that holds it. Return `None` if no root holds the file.
    pub fn group_of(
        &self,
        db: &dyn ruff_db::Db,
        open: &dyn OpenDocuments,
        search_path: &ResolvedSearchPath,
        path: &SystemPath,
    ) -> Option<String> {
        if let Some(primary) = &self.primary_config
            && self
                .primary_file(db, open, search_path)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WildcardOptions {
    Expand,
    Skip,
}

/// How a file takes part in the declared launches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileStatus {
    /// The file has a context of its own.
    Runnable,
    /// Other configs source the file. It has a `fragment` directive, or it is in a declared
    /// config directory and no launch names it.
    Fragment,
    /// No declaration covers the file.
    Unknown,
}

/// A `run` directive or a Python call that gives no context, or a directive that conflicts with
/// another one or with the project file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectiveError {
    pub rule: DiagnosticRule,
    /// The range of the directive. The start of the file for a Python call.
    pub range: Range,
    pub message: String,
}

/// The contexts of one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileContexts {
    pub status: FileStatus,
    pub contexts: Vec<Context>,
    pub origins: Vec<ContextOrigin>,
    pub errors: Vec<DirectiveError>,
    /// Why each Python call that names the file as its primary config, and that hydrust cannot
    /// read, gives no context.
    pub skipped_calls: Vec<String>,
    /// Whether a Python call that names the file as its primary config has an override whose
    /// text Hydra rejects.
    pub has_rejected_call: bool,
    /// Whether the search of the installed packages decides if a `run` directive is valid.
    pub can_change: bool,
}

/// Where a context of a file comes from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContextOrigin {
    /// The range of the `run` directive that declares the context.
    pub directive: Option<Range>,
    /// The overrides given by the project file, when its wildcard options were expanded.
    pub pattern: Option<Vec<Override>>,
    /// The call in a Python file that states the context, when no declaration states
    /// the same one.
    pub python_call: Option<PythonCall>,
}

impl FileContexts {
    pub fn unknown() -> Self {
        Self {
            status: FileStatus::Unknown,
            contexts: Vec::new(),
            origins: Vec::new(),
            errors: Vec::new(),
            skipped_calls: Vec::new(),
            has_rejected_call: false,
            can_change: false,
        }
    }

    /// Make a runnable file from the contexts that the flags of `hydrust check call` give.
    pub fn explicit(contexts: Vec<Context>) -> Self {
        Self {
            status: FileStatus::Runnable,
            origins: vec![ContextOrigin::default(); contexts.len()],
            contexts,
            ..Self::unknown()
        }
    }

    pub fn is_runnable(&self) -> bool {
        self.status == FileStatus::Runnable
    }
}

/// Find the contexts that the config file `path` runs in, and its status: those of the
/// project file, those of the `run` directives of the file and those of the `compose` calls that
/// name it, together. A file with no declared context also has those of the `@hydra.main` calls
/// that name it. A file with a `fragment` directive has no contexts.
pub fn file_contexts(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    open: &dyn OpenDocuments,
    project: Option<&ProjectFile>,
    wildcards: WildcardOptions,
    path: &SystemPath,
    directives: &ContextDirectives,
) -> FileContexts {
    let conflict = |range: Range| DirectiveError {
        rule: DiagnosticRule::InvalidHydraParameter,
        range,
        message: "A file cannot have both a 'run' and a 'fragment' directive".to_string(),
    };
    let run_is_first = |fragment: Range| {
        directives
            .runs
            .first()
            .is_some_and(|run| run.range.start < fragment.start)
    };
    if let Some(fragment) = directives.fragment
        && !run_is_first(fragment)
    {
        let named = project
            .filter(|project| project.names(db, python, open, path))
            .map(|project| DirectiveError {
                rule: DiagnosticRule::ConflictingFragment,
                range: fragment,
                message: format!(
                    "A `config-name` in {} names this file, but the 'fragment' directive keeps it from running",
                    project.path.file_name().unwrap_or("the project file")
                ),
            });
        return FileContexts {
            status: FileStatus::Fragment,
            errors: named
                .into_iter()
                .chain(directives.runs.iter().map(|run| conflict(run.range)))
                .collect(),
            ..FileContexts::unknown()
        };
    }
    let mut found = match project {
        Some(project) => project.file_contexts(db, python, open, wildcards, path),
        None => FileContexts::unknown(),
    };
    let directory = path.parent().unwrap_or(path);
    for directive in &directives.runs {
        match directive_contexts(db, python, open, directory, path, &directive.text) {
            Ok(None) => found.can_change = true,
            Ok(Some(contexts)) => {
                for context in contexts {
                    match found.contexts.iter().position(|known| *known == context) {
                        Some(index) => {
                            found.origins[index]
                                .directive
                                .get_or_insert(directive.range);
                        }
                        None => {
                            found.contexts.push(context);
                            found.origins.push(ContextOrigin {
                                directive: Some(directive.range),
                                ..ContextOrigin::default()
                            });
                        }
                    }
                }
            }
            Err(message) => found.errors.push(DirectiveError {
                rule: DiagnosticRule::InvalidHydraParameter,
                range: directive.range,
                message,
            }),
        }
    }
    let mut launches = python_launches(db, python, open, path);
    if !found.contexts.is_empty() || !directives.runs.is_empty() {
        // The declaration states what the command line of the program gives. A `compose` call
        // is a launch of its own.
        launches.retain(|launch| {
            let is_declared = found.contexts.iter().any(|declared| match launch.problem {
                None => declares(db, python, declared, &launch.context),
                Some(Problem::Skipped(_)) => names_call(declared, &launch.context),
                Some(Problem::Rejected(_)) => false,
            });
            !launch.call.is_main && !is_declared
        });
    }
    add_python_launches(&mut found, launches);
    if !found.contexts.is_empty() {
        found.status = FileStatus::Runnable;
    }
    found.errors.extend(directives.fragment.map(conflict));
    found
}

/// Whether `declared` states the launch `call`.
fn declares(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    declared: &Context,
    call: &Context,
) -> bool {
    let version_base = match declared.version_base {
        VersionBase::Unknown => VersionBase::Unknown,
        _ => call.version_base,
    };
    let call = Context {
        version_base,
        ..call.clone()
    };
    declared.is_same_launch(db, python, &call)
}

/// Whether `declared` names the function of the `compose` call that `call` comes from.
fn names_call(declared: &Context, call: &Context) -> bool {
    let (declared, call) = (&declared.entry, &call.entry);
    match (&declared.code, &call.code) {
        (EntryCode::Compose(outer), EntryCode::Compose(inner)) => {
            declared.path == call.path && is_within(inner.as_deref(), outer.as_deref())
        }
        _ => false,
    }
}

fn add_python_launches(found: &mut FileContexts, launches: Vec<PythonLaunch>) {
    let rule = DiagnosticRule::InvalidRuntimeContext;
    for launch in launches {
        let call = launch.call;
        match launch.problem {
            None => {
                found.contexts.push(launch.context);
                found.origins.push(ContextOrigin {
                    python_call: Some(call),
                    ..ContextOrigin::default()
                });
            }
            Some(Problem::Skipped(reason)) => found.skipped_calls.push(format!(
                "The `compose` call at {call} is skipped, because hydrust cannot read its overrides: {reason}"
            )),
            Some(Problem::Rejected(message)) => {
                found.has_rejected_call = true;
                if !call.ignored.contains(&rule) {
                    found.errors.push(DirectiveError {
                        rule,
                        range: Range::default(),
                        message: format!("{message} (from {call})"),
                    });
                }
            }
        }
    }
}

/// `None` if the search of the installed packages still has to tell whether the directive is valid.
fn directive_contexts(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    open: &dyn OpenDocuments,
    directory: &SystemPath,
    path: &SystemPath,
    text: &str,
) -> Result<Option<Vec<Context>>, String> {
    let invalid = |error: LaunchError| format!("Invalid 'run' directive: {error}");
    let launch = Launch::parse_line(text).map_err(invalid)?;
    let mut contexts = launch.contexts(db, python, directory).map_err(invalid)?;
    for context in &mut contexts {
        // Hydra resolves `hydra.searchpath` from the current directory of the process, which
        // a directive does not give.
        context.base_directory = python.workspace_root(db).clone();
        match reach(db, python, open, context, path) {
            Reach::Uncertain if launch_store(db, python, &context.entry).can_change() => {
                return Ok(None);
            }
            Reach::Reached | Reach::Uncertain => {}
            Reach::PrimaryNotFound(primary) => {
                let mut message = format!(
                    "Invalid 'run' directive: could not find the primary config `{primary}`"
                );
                if let Some(hint) = context.version_base.yml_hint(&primary) {
                    message = format!("{message}. {hint}");
                }
                return Err(message);
            }
            Reach::NotReached => {
                let mut message =
                    "Invalid 'run' directive: the runtime context does not reach this file"
                        .to_string();
                if context.primary_config.is_none() {
                    message.push_str(
                        ": it has no primary config. Give `-cn`, or name code that gives `config_name`",
                    );
                }
                return Err(message);
            }
        }
    }
    Ok(Some(contexts))
}

#[cfg(test)]
mod tests {
    use tower_lsp::lsp_types::Position;

    use super::*;
    use crate::compose::test_support::Fixture;
    use crate::compose::{NoOpenDocuments, compose};
    use crate::database::HydraDatabase;
    use crate::python::test_support::test_db;
    use crate::yaml::parse;

    fn env(fixture: &Fixture) -> (HydraDatabase, PythonConfig) {
        let db = test_db();
        let python = PythonConfig::frozen(&db, fixture.path("."), Some("/nonexistent".into()));
        (db, python)
    }

    /// Read the file at `path` from disk and find its contexts, with no project file.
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
            WildcardOptions::Expand,
            &path,
            &parsed.context_directives,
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
    fn a_run_directive_with_no_config_path_does_not_use_the_file() {
        let fixture = Fixture::with_launcher();
        fixture.write(
            "conf/config.yaml",
            "# hydrust: run[--main launch:main]\na: 1\n",
        );
        fixture.write(
            "conf/named.yaml",
            "# hydrust: run[--main launch:main -cn named]\na: 1\n",
        );

        let empty = contexts_of(&fixture, "conf/config.yaml");
        assert_eq!(
            messages(&empty),
            [
                "Invalid 'run' directive: the runtime context does not reach this file: it has no primary config. Give `-cn`, or name code that gives `config_name`"
            ]
        );
        assert_eq!(empty.status, FileStatus::Unknown);

        let named = contexts_of(&fixture, "conf/named.yaml");
        assert_eq!(
            messages(&named),
            ["Invalid 'run' directive: could not find the primary config `named`"]
        );
        assert_eq!(named.status, FileStatus::Unknown);
    }

    #[test]
    fn each_run_line_is_a_context_and_paths_start_at_the_file() {
        let fixture = Fixture::with_launcher();
        fixture.write("conf/benchmark/config.yaml", "");
        fixture.write(
            "conf/full/benchmark/sbc.yaml",
            "# hydrust: run[--main launch:main -cp ../../benchmark -cn ../full/benchmark/sbc]\n# hydrust: run[--main launch:main -cp .. -cn benchmark/sbc predictor=baseline]\na: 1\n",
        );

        let found = contexts_of(&fixture, "conf/full/benchmark/sbc.yaml");

        assert_eq!(messages(&found), Vec::<&str>::new());
        assert_eq!(found.contexts.len(), 2);
        assert_eq!(
            found
                .origins
                .iter()
                .map(|origin| origin.directive)
                .collect::<Vec<_>>(),
            [
                Some(Range::new(Position::new(0, 11), Position::new(0, 80))),
                Some(Range::new(Position::new(1, 11), Position::new(1, 78))),
            ]
        );
        assert_eq!(
            found.contexts[0].primary_config.as_deref(),
            Some("../full/benchmark/sbc")
        );
        assert_eq!(
            found.contexts[0].search_path.roots(),
            [crate::compose::SearchPathRoot::Directory(
                fixture.path("conf/benchmark")
            )]
        );
        assert_eq!(
            found.contexts[1].primary_config.as_deref(),
            Some("benchmark/sbc")
        );
        assert_eq!(
            found.contexts[1].search_path.roots(),
            [crate::compose::SearchPathRoot::Directory(
                fixture.path("conf/full")
            )]
        );
        assert_eq!(
            found.contexts[1].overrides[0].to_string(),
            "predictor=baseline"
        );
    }

    #[test]
    fn a_run_directive_adds_to_the_contexts_of_the_project_file() {
        let fixture = Fixture::with_launcher();
        fixture.write(
            "hydrust.toml",
            "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"*\"\noverrides = [\"db=mysql\"]\n",
        );
        fixture.write("conf/plain.yaml", "a: 1\n");
        fixture.write(
            "conf/config.yaml",
            "# hydrust: run[--main launch:main -cp . -cn config db=postgres]\na: 1\n",
        );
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
                WildcardOptions::Skip,
                &path,
                &parse(&content).unwrap().context_directives,
            )
        };

        let from_project = contexts("conf/plain.yaml");
        assert_eq!(from_project.contexts.len(), 1);
        assert_eq!(
            from_project.contexts[0].overrides[0].to_string(),
            "db=mysql"
        );

        let both = contexts("conf/config.yaml");
        assert_eq!(both.status, FileStatus::Runnable);
        let overrides: Vec<String> = both
            .contexts
            .iter()
            .map(|context| context.overrides[0].to_string())
            .collect();
        assert_eq!(overrides, ["db=mysql", "db=postgres"]);
        assert_eq!(both.origins[0], ContextOrigin::default());
        assert_eq!(
            both.origins[1].directive.map(|range| range.start),
            Some(Position::new(0, 11))
        );
    }

    #[test]
    fn a_fragment_directive_wins_over_the_project_file() {
        let fixture = Fixture::with_launcher();
        fixture.write(
            "hydrust.toml",
            "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"*\"\n",
        );
        fixture.write("conf/base.yaml", "# hydrust: fragment\na: 1\n");
        fixture.write("other/base.yaml", "# hydrust: fragment\na: 1\n");
        let (db, python) = env(&fixture);
        let project = load_project_file(&db, &fixture.path(".")).unwrap().unwrap();
        for path in ["conf/base.yaml", "other/base.yaml"] {
            let path = fixture.path(path);
            let content = std::fs::read_to_string(path.as_std_path()).unwrap();
            let found = file_contexts(
                &db,
                python,
                &NoOpenDocuments,
                Some(&project),
                WildcardOptions::Skip,
                &path,
                &parse(&content).unwrap().context_directives,
            );
            assert_eq!(
                found,
                FileContexts {
                    status: FileStatus::Fragment,
                    ..FileContexts::unknown()
                },
                "{path}"
            );
        }
    }

    #[test]
    fn the_second_of_a_run_and_a_fragment_directive_is_an_error() {
        let fixture = Fixture::with_launcher();
        let run = "# hydrust: run[--main launch:main -cp . -cn config]\n";
        let fragment = "# hydrust: fragment\n";
        let same_line = "# hydrust: fragment, run[--main launch:main -cp . -cn config]\n";
        let cases = [
            (format!("{run}{fragment}"), FileStatus::Runnable, vec![1]),
            (
                format!("{run}{fragment}{run}"),
                FileStatus::Runnable,
                vec![1],
            ),
            (
                format!("{fragment}{run}{run}"),
                FileStatus::Fragment,
                vec![1, 2],
            ),
            (same_line.to_string(), FileStatus::Fragment, vec![0]),
        ];
        for (header, status, error_lines) in cases {
            fixture.write("conf/config.yaml", &format!("{header}a: 1\n"));

            let found = contexts_of(&fixture, "conf/config.yaml");

            assert_eq!(found.status, status, "{header}");
            assert_eq!(
                found.contexts.is_empty(),
                status == FileStatus::Fragment,
                "{header}"
            );
            let lines: Vec<u32> = found
                .errors
                .iter()
                .map(|error| error.range.start.line)
                .collect();
            assert_eq!(lines, error_lines, "{header}");
            for message in messages(&found) {
                assert_eq!(
                    message,
                    "A file cannot have both a 'run' and a 'fragment' directive"
                );
            }
        }
    }

    #[test]
    fn the_launch_must_reach_the_file() {
        let fixture = Fixture::with_launcher();
        fixture.write("conf/config.yaml", "defaults:\n  - db: mysql\n");
        fixture.write(
            "conf/db/mysql.yaml",
            "# hydrust: run[--main launch:main -cp .. -cn config]\nport: 1\n",
        );
        fixture.write(
            "conf/db/postgres.yaml",
            "# hydrust: run[--main launch:main -cp .. -cn config]\n# hydrust: run[--main launch:main -cp .. -cn config db=postgres]\nport: 2\n",
        );
        fixture.write(
            "conf/db/lost.yaml",
            "# hydrust: run[--main launch:main -cp .. -cn missing]\n",
        );

        let reached = contexts_of(&fixture, "conf/db/mysql.yaml");
        assert_eq!(messages(&reached), Vec::<&str>::new());
        assert_eq!(reached.contexts.len(), 1);

        let by_override = contexts_of(&fixture, "conf/db/postgres.yaml");
        assert_eq!(
            messages(&by_override),
            ["Invalid 'run' directive: the runtime context does not reach this file"]
        );
        assert_eq!(
            by_override.errors[0].range,
            Range::new(Position::new(0, 11), Position::new(0, 52))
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

    /// Hydra keeps a `.yml` name only below `version_base="1.2"`. The `version_base` of
    /// `--main` decides it. With no `--main` it is unknown, and `.yml` is accepted.
    #[test]
    fn a_yml_name_follows_the_version_base_of_the_main_decorator() {
        let reached = Vec::<String>::new();
        let not_found = |primary: &str| {
            vec![format!(
                "Invalid 'run' directive: could not find the primary config `{primary}`. Hydra adds `.yaml` to a `.yml` name from `version_base=\"1.2\"`: rename the file to `.yaml`"
            )]
        };
        let not_reached = vec![
            "Invalid 'run' directive: the runtime context does not reach this file".to_string(),
        ];
        let cases = [
            ("", reached.clone(), reached.clone()),
            ("version_base='1.1', ", reached.clone(), reached.clone()),
            (
                "version_base='1.2', ",
                not_found("config.yml"),
                not_reached.clone(),
            ),
            (
                "version_base='1.3', ",
                not_found("config.yml"),
                not_reached.clone(),
            ),
            (
                "version_base=None, ",
                not_found("config.yml"),
                not_reached.clone(),
            ),
            ("version_base=VERSION, ", reached.clone(), reached.clone()),
        ];
        for (argument, by_primary, by_override) in cases {
            let fixture = Fixture::with_launcher();
            fixture.write(
                "app.py",
                &format!("import hydra\n\n@hydra.main({argument}config_path='conf')\ndef main(cfg): ...\n"),
            );
            fixture.write("conf/config.yml", "defaults:\n  - model: resnet.yml\n");
            fixture.write("conf/base.yaml", "a: 1\n");
            fixture.write(
                "conf/model/resnet.yml",
                "# hydrust: run[--main app:main -cn config.yml]\ndepth: 50\n",
            );
            fixture.write(
                "conf/model/vit.yml",
                "# hydrust: run[--main app:main -cn base model=vit.yml]\ndepth: 12\n",
            );
            let messages_of = |path: &str| -> Vec<String> {
                messages(&contexts_of(&fixture, path))
                    .into_iter()
                    .map(str::to_string)
                    .collect()
            };
            assert_eq!(
                messages_of("conf/model/resnet.yml"),
                by_primary,
                "{argument}"
            );
            assert_eq!(messages_of("conf/model/vit.yml"), by_override, "{argument}");
        }

        // With no `--main`, the version_base is unknown.
        let fixture = Fixture::with_launcher();
        fixture.write("conf/config.yml", "defaults:\n  - model: resnet.yml\n");
        fixture.write(
            "conf/model/resnet.yml",
            "# hydrust: run[--main launch:main -cp .. -cn config.yml]\ndepth: 50\n",
        );
        assert_eq!(
            messages(&contexts_of(&fixture, "conf/model/resnet.yml")),
            Vec::<&str>::new()
        );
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
                "Invalid 'run' directive: unknown flag `--multirun`: expected -cp, -cn, -cd, --main, --compose or an override",
                "Invalid 'run' directive: `config_name` of the `@hydra.main` decorator of `main` is not a string literal",
                "Invalid 'run' directive: the module `app` has no top-level function `other`",
            ]
        );
        assert!(found.contexts.is_empty());
    }

    #[test]
    fn a_run_directive_must_name_the_code_that_launches_it() {
        let fixture = Fixture::with_launcher();
        fixture.write(
            "test_app.py",
            "from hydra import compose\n\ndef test():\n    compose(name())\n",
        );
        fixture.write(
            "conf/config.yaml",
            "# hydrust: run[-cp . -cn config]\n# hydrust: run[--main launch:main --compose test_app:test -cp . -cn config]\n# hydrust: run[--compose test_app:test -cp . -cn config]\na: 1\n",
        );

        let found = contexts_of(&fixture, "conf/config.yaml");

        assert_eq!(
            messages(&found),
            [
                "Invalid 'run' directive: give the code that launches it, with `--main module:function` or `--compose module:function`",
                "Invalid 'run' directive: give only one of `--main` and `--compose`",
            ]
        );
        assert_eq!(found.contexts.len(), 1);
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
        assert_eq!(found.contexts[0].primary_config.as_deref(), Some("config"));
        assert_eq!(
            found.contexts[0].search_path.roots(),
            [crate::compose::SearchPathRoot::Directory(
                fixture.path("app/conf")
            )]
        );
    }

    #[test]
    fn the_primary_file_is_found_on_the_search_path() {
        let fixture = Fixture::with_launcher();
        fixture.write("conf/config.yaml", "a: 1\n");
        let (db, python) = env(&fixture);
        let primary_file = |text: &str| {
            let context = Launch::parse_line(&format!("--main launch:main {text}"))
                .unwrap()
                .contexts(&db, python, &fixture.path("."))
                .unwrap()
                .remove(0);
            let search_path = context.resolve(&db, python, &NoOpenDocuments);
            context
                .primary_file(&db, &NoOpenDocuments, &search_path)
                .map(|file| file.path.as_std_path().to_path_buf())
        };

        assert_eq!(
            primary_file("-cp conf -cn config"),
            Some(fixture.path("conf/config.yaml").as_std_path().to_path_buf())
        );
        assert_eq!(primary_file("-cp conf -cn absent"), None);
        assert_eq!(primary_file("-cd conf"), None);
    }

    #[test]
    fn the_resolved_search_path_has_the_roots_of_the_primary_config() {
        let fixture = Fixture::with_launcher();
        fixture.write(
            "conf/config.yaml",
            "# hydrust: run[--main launch:main -cp . -cn config]\nhydra:\n  searchpath:\n    - file://shared\n",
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

    /// A `run` directive and `hydrust check call` state one launch: a `*` is not a pattern.
    #[test]
    fn a_wildcard_of_a_directive_or_of_the_command_line_is_not_a_pattern() {
        let fixture = Fixture::with_launcher();
        fixture.write(
            "conf/config.yaml",
            "# hydrust: run[--main launch:main -cp . -cn config +experiment=*]\ndefaults:\n  - db: mysql\n",
        );
        let (db, python) = env(&fixture);
        let path = fixture.path("conf/config.yaml");
        let parsed = parse(&std::fs::read_to_string(path.as_std_path()).unwrap()).unwrap();

        let directive = file_contexts(
            &db,
            python,
            &NoOpenDocuments,
            None,
            WildcardOptions::Expand,
            &path,
            &parsed.context_directives,
        );
        let command_line =
            Launch::parse_line("--main launch:main -cp conf -cn config +experiment=*")
                .unwrap()
                .file_contexts(&db, python, &NoOpenDocuments, &fixture.path("."), &path);

        for found in [directive, command_line] {
            assert_eq!(found.contexts.len(), 1);
            assert_eq!(found.contexts[0].overrides[0].to_string(), "+experiment=*");
            assert!(!found.contexts[0].unexpanded_wildcards);
            let composition = compose(&db, python, &found.contexts[0]);
            assert_eq!(composition.errors, []);
            assert!(!composition.is_complete());
        }
    }
}
