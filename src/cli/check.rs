//! `hydrust check`: set up the database, check each target and report the results.
//! With `--trace-resolution`, also write how each `_target_` resolves to stderr.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use colored::Colorize;
use ruff_db::system::{SystemPath, SystemPathBuf};
use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, Range};
use tracing::{debug, error, info, warn};

use hydrust::{
    DiagnosticRule, Document, DocumentContexts, DocumentLaunches, FileContext, FileContexts,
    HydraDatabase, InstantiateDefaults, Launch, LaunchCheck, LaunchDiagnostic, NoOpenDocuments,
    Place, ProjectFile, PythonConfig, RuleSeverities, WildcardOptions, check_launch,
    document_file_contexts, is_hydra_text, label_disagreements, load_project_file, parsed_yaml,
    sort_and_deduplicate, validate_document_in_contexts, yaml_syntax_error,
};

use crate::args::CheckOptions;
use crate::output::emit;
use crate::targets::{CheckTarget, collect_targets, display_path, resolve_workspace_root};
use crate::trace::trace_target_resolution;

/// The outcome of checking one file.
pub(crate) struct FileReport {
    pub(crate) path: String,
    pub(crate) diagnostics: Vec<Diagnostic>,
    pub(crate) failure: Option<Failure>,
}

/// Why a file could not be read or parsed at all.
pub(crate) struct Failure {
    pub(crate) message: String,
    /// Stable code naming the kind of failure, for machine-readable output.
    pub(crate) code: &'static str,
}

impl FileReport {
    fn checked(path: String, diagnostics: Vec<Diagnostic>) -> Self {
        Self {
            path,
            diagnostics,
            failure: None,
        }
    }

    fn failed(path: String, message: String, code: &'static str) -> Self {
        Self {
            path,
            diagnostics: Vec::new(),
            failure: Some(Failure { message, code }),
        }
    }

    pub(crate) fn error_count(&self) -> usize {
        let parse_failure = usize::from(self.failure.is_some());
        parse_failure
            + self
                .diagnostics
                .iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .count()
    }
}

/// Where the contexts of a checked file come from.
enum ContextSource<'a> {
    /// The flags and overrides of the command line. A relative directory starts at
    /// `base`.
    CommandLine {
        launch: &'a Launch,
        base: &'a SystemPath,
    },
    /// The `run` directives of the file, the project file and the Python calls.
    Declared {
        project: Option<ProjectFile>,
        wildcards: WildcardOptions,
    },
}

/// The primary config of `hydrust check call`.
enum Primary {
    File(CheckTarget),
    /// Only `ConfigStore` has it.
    Stored(Vec<StoredLaunch>),
}

/// A launch whose primary config only `ConfigStore` has.
struct StoredLaunch {
    launch: FileContext,
    /// Where the `store` call is.
    path: SystemPathBuf,
    range: Range,
}

/// What to check.
pub(crate) enum Input {
    /// `hydrust check`: files and directories, in their declared contexts.
    Paths {
        paths: Vec<PathBuf>,
        wildcards: WildcardOptions,
    },
    /// `hydrust check call`: the primary config of a launch.
    Launch(Launch),
}

/// What every step of a check needs.
struct Checker<'a> {
    args: &'a CheckOptions,
    db: HydraDatabase,
    workspace: SystemPathBuf,
    python_config: PythonConfig,
    rule_levels: &'a RuleSeverities,
    defaults: InstantiateDefaults,
}

pub(crate) fn run(
    args: &CheckOptions,
    input: &Input,
    rule_levels: &RuleSeverities,
) -> anyhow::Result<i32> {
    let paths: &[PathBuf] = match input {
        Input::Paths { paths, .. } => paths,
        Input::Launch(_) => &[],
    };
    let mut targets = collect_targets(paths)?;
    // Resolved before the empty check so that a bad `--workspace` is a usage
    // error regardless of what happens to be on disk.
    let workspace_root = resolve_workspace_root(args)?;
    if targets.is_empty() && matches!(input, Input::Paths { .. }) {
        warn_user("no YAML files found in the given path(s)");
        emit(args.format, &[])?;
        return Ok(0);
    }

    let checker = Checker::new(args, &workspace_root, rule_levels)?;
    // Canonical, as the paths of the targets are.
    let current_directory = std::env::current_dir()?.canonicalize()?;
    let current_directory = SystemPathBuf::from_path_buf(current_directory).map_err(|path| {
        anyhow::anyhow!("The current directory is not UTF-8: {}", path.display())
    })?;
    let mut stored = Vec::new();
    if let Input::Launch(launch) = input {
        match checker.primary(launch, &current_directory)? {
            Primary::File(target) => targets.push(target),
            Primary::Stored(launches) => stored = launches,
        }
    }
    let source = checker.context_source(input, &current_directory)?;
    info!("Checking {} file(s)", targets.len());

    let mut outcomes = Outcomes::default();
    let mut files = Vec::with_capacity(targets.len());
    for target in &targets {
        match checker.read_target(target, &source) {
            Ok(file) => files.push(file),
            Err(outcome) => outcomes.add(outcome),
        }
    }
    let mut launches = checker.launch_diagnostics(&files, &stored);
    for file in &files {
        let path = file.doc.path(&checker.db);
        let file_launches = path
            .and_then(|path| launches.remove(path.as_str()))
            .unwrap_or_default();
        outcomes.add(checker.check_file(file, &file_launches));
    }
    outcomes
        .reports
        .extend(checker.outside_reports(launches, &current_directory));
    outcomes.warn_if_nothing_checked();
    emit(args.format, &outcomes.reports)?;
    Ok(outcomes.exit_code())
}

fn warn_user(message: impl std::fmt::Display) {
    eprintln!("{}: {message}", "warning".yellow().bold());
}

/// The outcomes of all the files.
#[derive(Default)]
struct Outcomes {
    reports: Vec<FileReport>,
    not_hydra: usize,
    vanished: usize,
}

impl Outcomes {
    fn add(&mut self, outcome: CheckOutcome) {
        match outcome {
            CheckOutcome::Report(report) => self.reports.push(report),
            CheckOutcome::NotHydra => self.not_hydra += 1,
            CheckOutcome::Vanished => self.vanished += 1,
        }
    }

    /// 1 if there are errors, else 0.
    fn exit_code(&self) -> i32 {
        let error_count: usize = self.reports.iter().map(FileReport::error_count).sum();
        if error_count > 0 {
            info!("Found {} error(s)", error_count);
            1
        } else {
            info!("No errors found");
            0
        }
    }

    fn warn_if_nothing_checked(&self) {
        if !self.reports.is_empty() {
            return;
        }
        if self.not_hydra > 0 {
            warn_user(format_args!(
                "found {} YAML file(s), but none appear to be Hydra configs",
                self.not_hydra
            ));
        }
        if self.vanished > 0 {
            warn_user(format_args!(
                "{} file(s) disappeared before they could be checked",
                self.vanished
            ));
        }
    }
}

/// What checking a single file produced.
enum CheckOutcome {
    Report(FileReport),
    /// Discovered by walking a directory, and not a Hydra config.
    NotHydra,
    /// Discovered by walking a directory, and gone by the time it was read.
    Vanished,
}

/// A file that was read, with its contexts.
struct ReadFile<'a> {
    target: &'a CheckTarget,
    doc: Document,
    contexts: Option<FileContexts>,
    is_hydra: bool,
}

/// A place that declares a launch.
struct Declaration {
    /// `None` for a `store` call.
    doc: Option<Document>,
    path: SystemPathBuf,
    range: Range,
}

impl Declaration {
    /// `found`, which has no place in a config, at this place. `None` if the file ignores it.
    fn diagnostic(&self, db: &HydraDatabase, found: &LaunchDiagnostic) -> Option<Diagnostic> {
        match self.doc {
            Some(doc) => found.declared(db, doc, self.range),
            None => Some(Diagnostic {
                range: self.range,
                ..found.diagnostic.clone()
            }),
        }
    }
}

/// What the launches give the file `path`.
fn launches_of<'a>(
    by_path: &'a mut HashMap<String, DocumentLaunches>,
    path: &SystemPath,
) -> &'a mut DocumentLaunches {
    by_path.entry(path.as_str().to_string()).or_default()
}

impl<'a> Checker<'a> {
    fn new(
        args: &'a CheckOptions,
        workspace_root: &Path,
        rule_levels: &'a RuleSeverities,
    ) -> anyhow::Result<Self> {
        info!("Workspace root: {}", workspace_root.display());

        // Environment discovery resolves relative paths against the workspace
        // root, which is not the current directory when a single file is checked.
        // Not canonicalized: a venv's interpreter is a symlink to the base Python.
        let python_interpreter = args
            .python
            .as_ref()
            .map(std::path::absolute)
            .transpose()
            .context("Failed to resolve --python path")?
            .map(|path| path.to_string_lossy().to_string());
        if let Some(python) = &python_interpreter {
            info!("Python interpreter: {}", python);
        }

        let db_root = workspace_root.to_str().unwrap_or(".");
        let mut db = HydraDatabase::new(SystemPath::new(db_root));
        // A one-shot check never syncs files, so every file created from here on
        // can be `NEVER_CHANGE`.
        ruff_db::Db::files(&db).freeze();
        let workspace = SystemPathBuf::from(workspace_root.to_string_lossy().into_owned());
        let python_config = PythonConfig::with_config_store(
            &db,
            workspace.clone(),
            python_interpreter.map(SystemPathBuf::from),
            !args.no_config_store,
        );
        db.set_python_config(python_config);
        Ok(Self {
            args,
            db,
            workspace,
            python_config,
            rule_levels,
            defaults: InstantiateDefaults {
                convert: args.convert.parse().expect("validated by clap"),
                recursive: args.recursive,
            },
        })
    }

    /// Where the files of `input` get their contexts. A relative directory of a launch starts
    /// at `base`.
    fn context_source<'i>(
        &self,
        input: &'i Input,
        base: &'i SystemPath,
    ) -> anyhow::Result<ContextSource<'i>> {
        Ok(match input {
            Input::Paths { wildcards, .. } => ContextSource::Declared {
                project: load_project_file(&self.db, &self.workspace)
                    .map_err(|error| anyhow::anyhow!(error))?,
                wildcards: *wildcards,
            },
            Input::Launch(launch) => ContextSource::CommandLine { launch, base },
        })
    }

    /// Find the primary config of `launch`.
    fn primary(&self, launch: &Launch, base: &SystemPath) -> anyhow::Result<Primary> {
        let contexts = launch
            .contexts(&self.db, self.python_config, base)
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let context = contexts.first().expect("a launch has a context");
        let Some(primary) = &context.primary_config else {
            anyhow::bail!(
                "No primary config: give one with -cn, or name code that gives `config_name`"
            );
        };
        let search_path = context.resolve(&self.db, self.python_config, &NoOpenDocuments);
        let Some(file) = context.primary_file(&self.db, &NoOpenDocuments, &search_path) else {
            if let Some((path, range)) = search_path.stored_at(primary) {
                let launches = FileContexts::explicit(contexts).contexts.into_iter();
                let stored = launches.map(|launch| StoredLaunch {
                    launch,
                    path: path.clone(),
                    range,
                });
                return Ok(Primary::Stored(stored.collect()));
            }
            anyhow::bail!(
                "Could not find the primary config `{primary}` on the config search path"
            );
        };
        let path = file.path.as_std_path().to_path_buf();
        let bases: Vec<PathBuf> = vec![base.as_std_path().to_path_buf()];
        Ok(Primary::File(CheckTarget {
            display: display_path(&path, &bases),
            path,
            explicit: true,
        }))
    }

    /// The contexts of the file in `doc`, or `None` when `doc` has no path.
    fn target_contexts(&self, doc: Document, source: &ContextSource<'_>) -> Option<FileContexts> {
        let path = doc.path(&self.db)?;
        match source {
            ContextSource::Declared { project, wildcards } => document_file_contexts(
                &self.db,
                self.python_config,
                &NoOpenDocuments,
                project.as_ref(),
                *wildcards,
                doc,
            ),
            ContextSource::CommandLine { launch, base } => Some(launch.file_contexts(
                &self.db,
                self.python_config,
                &NoOpenDocuments,
                base,
                path,
            )),
        }
    }

    /// Read a file and find its contexts.
    fn read_target<'t>(
        &self,
        target: &'t CheckTarget,
        source: &ContextSource<'_>,
    ) -> Result<ReadFile<'t>, CheckOutcome> {
        let file_path = &target.path;
        debug!("Checking file: {}", target.display);

        let read_failure = |e: &dyn std::fmt::Display| {
            error!("Failed to read {}: {}", target.display, e);
            let failure = format!("Failed to read file: {e}");
            CheckOutcome::Report(FileReport::failed(
                target.display.clone(),
                failure,
                "read-error",
            ))
        };

        let bytes = match fs::read(file_path) {
            Ok(bytes) => bytes,
            Err(e) => {
                if !target.explicit && e.kind() == std::io::ErrorKind::NotFound {
                    warn!("Skipping {}: {e}", target.display);
                    return Err(CheckOutcome::Vanished);
                }
                return Err(read_failure(&e));
            }
        };
        let content = match String::from_utf8(bytes) {
            Ok(content) => content,
            Err(e) => {
                if !target.explicit && !is_hydra_text(&String::from_utf8_lossy(e.as_bytes())) {
                    debug!("Skipping non-Hydra file: {}", target.display);
                    return Err(CheckOutcome::NotHydra);
                }
                return Err(read_failure(&e));
            }
        };
        debug!("File content length: {} bytes", content.len());

        let is_hydra = is_hydra_text(&content);
        let path = SystemPathBuf::from_path_buf(file_path.clone()).ok();
        let doc = Document::new(&self.db, content, 0, path);
        let contexts = self.target_contexts(doc, source);
        Ok(ReadFile {
            target,
            doc,
            contexts,
            is_hydra,
        })
    }

    /// Compose each launch of the files, with the places that declare it.
    fn check_launches(
        &self,
        files: &[ReadFile<'_>],
        stored: &[StoredLaunch],
    ) -> Vec<(LaunchCheck, Vec<Declaration>)> {
        let check = |launch| {
            check_launch(
                &self.db,
                self.python_config,
                launch,
                self.defaults,
                self.rule_levels,
            )
        };
        let mut checks: Vec<LaunchCheck> = Vec::new();
        let mut declarations = Vec::new();
        for StoredLaunch {
            launch,
            path,
            range,
        } in stored
        {
            checks.push(check(launch));
            declarations.push(vec![Declaration {
                doc: None,
                path: path.clone(),
                range: *range,
            }]);
        }
        for file in files {
            let Some(contexts) = file.contexts.as_ref().filter(|c| c.is_runnable()) else {
                continue;
            };
            let Some(path) = file.doc.path(&self.db) else {
                continue;
            };
            for launch in &contexts.contexts {
                let declaration = Declaration {
                    doc: Some(file.doc),
                    path: path.to_path_buf(),
                    range: launch.origin.directive.unwrap_or_default(),
                };
                let known = checks.iter().position(|check| {
                    check.context == launch.context
                        && check.python_call == launch.origin.python_call
                });
                match known {
                    Some(index) => declarations[index].push(declaration),
                    None => {
                        checks.push(check(launch));
                        declarations.push(vec![declaration]);
                    }
                }
            }
        }
        label_disagreements(&mut checks);
        checks.into_iter().zip(declarations).collect()
    }

    /// Compose each launch of the files and place its diagnostics in the files, by path.
    fn launch_diagnostics(
        &self,
        files: &[ReadFile<'_>],
        stored: &[StoredLaunch],
    ) -> HashMap<String, DocumentLaunches> {
        let mut by_path: HashMap<String, DocumentLaunches> = HashMap::new();
        for (check, declarations) in self.check_launches(files, stored) {
            for config in &check.composition.configs {
                launches_of(&mut by_path, &config.path).add_launch(&check, &config.path);
            }
            for declaration in &declarations {
                launches_of(&mut by_path, &declaration.path).rejected |= check.is_rejected();
            }
            for found in &check.diagnostics {
                if let Place::File { path, .. } = &found.place {
                    let launches = launches_of(&mut by_path, path);
                    launches.diagnostics.push(found.diagnostic.clone());
                    continue;
                }
                for declaration in &declarations {
                    let launches = launches_of(&mut by_path, &declaration.path);
                    let diagnostic = declaration.diagnostic(&self.db, found);
                    launches.diagnostics.extend(diagnostic);
                }
            }
        }
        by_path
    }

    /// Check a file that was read, with what the known launches give it.
    fn check_file(&self, file: &ReadFile<'_>, launches: &DocumentLaunches) -> CheckOutcome {
        let ReadFile {
            target,
            doc,
            contexts,
            is_hydra,
        } = file;
        let doc = *doc;
        if !is_hydra && !launches.reach(contexts.as_ref()) {
            if !target.explicit {
                debug!("Skipping non-Hydra file: {}", target.display);
                return CheckOutcome::NotHydra;
            }
            warn!("File does not appear to be a Hydra configuration file");
            eprintln!(
                "{}: {} does not contain Hydra markers (# @hydra, # @package) or _target_ keys",
                "Warning".yellow().bold(),
                target.display
            );
        }

        debug!("Parsing and validating YAML content...");
        let document = contexts.as_ref().map(|contexts| DocumentContexts {
            contexts,
            open: &NoOpenDocuments,
        });
        let validated = validate_document_in_contexts(
            &self.db,
            doc,
            self.rule_levels,
            self.defaults,
            self.python_config,
            document.as_ref(),
            launches,
        );
        let diagnostics = match validated {
            Ok(diagnostics) => diagnostics,
            // A parse error is a failure, unless its rule has another level.
            Err(e) if !self.is_parse_error_a_failure() => {
                self.rule_levels.apply(vec![yaml_syntax_error(&e)])
            }
            Err(e) => {
                error!("Failed to parse YAML: {}", e);
                let failure = format!("Failed to parse YAML: {e}");
                return CheckOutcome::Report(FileReport::failed(
                    target.display.clone(),
                    failure,
                    "parse-error",
                ));
            }
        };

        // If trace_resolution is enabled, show detailed info for each target. The
        // parse is a salsa cache hit here: `validate_document_in_contexts` already did it.
        if self.args.trace_resolution
            && let Ok(parsed_content) = parsed_yaml(&self.db, doc).result()
        {
            eprintln!(
                "\n{} {}",
                "=== Target Resolution Trace ===".cyan().bold(),
                target.display
            );
            for (i, hydra_object) in parsed_content.hydra_objects.iter().enumerate() {
                trace_target_resolution(&self.db, self.python_config, i, hydra_object);
            }
            eprintln!();
        }

        CheckOutcome::Report(FileReport::checked(target.display.clone(), diagnostics))
    }

    /// Whether a file that does not parse is a failure, and not a diagnostic or nothing. The
    /// level of `yaml-syntax-error` can change this.
    fn is_parse_error_a_failure(&self) -> bool {
        let severity = self.rule_levels.severity(DiagnosticRule::YamlSyntaxError);
        severity == Some(DiagnosticSeverity::ERROR)
    }

    /// The reports of the files outside the given paths, in which the launches also report.
    fn outside_reports(
        &self,
        launches: HashMap<String, DocumentLaunches>,
        current_directory: &SystemPath,
    ) -> Vec<FileReport> {
        let bases = [current_directory.as_std_path().to_path_buf()];
        let mut outside: Vec<_> = launches.into_iter().collect();
        outside.sort_by(|a, b| a.0.cmp(&b.0));
        outside
            .into_iter()
            .filter_map(|(path, launches)| {
                let mut diagnostics = launches.diagnostics;
                sort_and_deduplicate(&mut diagnostics);
                let diagnostics = self.rule_levels.apply(diagnostics);
                (!diagnostics.is_empty()).then(|| {
                    FileReport::checked(display_path(Path::new(&path), &bases), diagnostics)
                })
            })
            .collect()
    }
}
