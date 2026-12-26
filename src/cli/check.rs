//! `hydrust check`: set up the database, check each target and report the results.
//! With `--trace-resolution`, also write how each `_target_` resolves to stderr.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use anyhow::Context;
use colored::Colorize;
use ruff_db::files::{File, FilePath};
use ruff_db::system::{SystemPath, SystemPathBuf};
use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, NumberOrString, Range};
use tracing::{debug, error, info, warn};

use hydrust::{
    Document, DocumentContexts, DocumentLaunches, FileContexts, HydraDatabase, InstantiateDefaults,
    Launch, LaunchCheck, NoOpenDocuments, OpenSet, Place, ProjectFile, PythonConfig, ResolveError,
    RuleSeverities, WildcardOptions, check_launch, document_file_contexts, format_params_brief,
    is_hydra_text, label_disagreements, load_project_file, parsed_yaml, sort_and_deduplicate,
    validate_document_in_contexts,
};

use crate::args::CheckOptions;
use crate::output::emit;
use crate::targets::{CheckTarget, collect_targets, display_path, resolve_workspace_root};

/// The outcome of checking one file.
pub(crate) struct FileReport {
    pub(crate) path: String,
    pub(crate) diagnostics: Vec<Diagnostic>,
    /// Set when the file could not be read or parsed at all.
    pub(crate) failure: Option<String>,
    /// Stable code naming the kind of failure, for machine-readable output.
    pub(crate) failure_code: Option<&'static str>,
}

impl FileReport {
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
        project: Option<&'a ProjectFile>,
        wildcards: WildcardOptions,
    },
}

/// The primary config of `hydrust check call`.
enum Primary {
    File(CheckTarget),
    /// Only `ConfigStore` has it. The path and range are those of the `store` call.
    Stored {
        contexts: Vec<hydrust::Context>,
        path: SystemPathBuf,
        range: Range,
    },
}

/// Find the primary config of `launch`.
fn primary_target(
    launch: &Launch,
    db: &HydraDatabase,
    python_config: PythonConfig,
    base: &SystemPath,
) -> anyhow::Result<Primary> {
    let contexts = launch
        .contexts(db, python_config, base)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let context = contexts.first().expect("a launch has a context");
    let Some(primary) = &context.primary_config else {
        anyhow::bail!(
            "No primary config: give one with -cn, or name code that gives `config_name`"
        );
    };
    let search_path = context.resolve(db, python_config, &NoOpenDocuments);
    let Some(file) = context.primary_file(db, &NoOpenDocuments, &search_path) else {
        if let Some((path, range)) = search_path.stored_at(primary) {
            return Ok(Primary::Stored {
                contexts,
                path,
                range,
            });
        }
        anyhow::bail!("Could not find the primary config `{primary}` on the config search path");
    };
    let path = file.path.as_std_path().to_path_buf();
    let bases: Vec<PathBuf> = vec![base.as_std_path().to_path_buf()];
    Ok(Primary::File(CheckTarget {
        display: display_path(&path, &bases),
        path,
        explicit: true,
    }))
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
        eprintln!(
            "{}: no YAML files found in the given path(s)",
            "warning".yellow().bold()
        );
        emit(args.format, &[])?;
        return Ok(0);
    }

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
        .map(|p| p.to_string_lossy().to_string());
    if let Some(ref py) = python_interpreter {
        info!("Python interpreter: {}", py);
    }

    let defaults = InstantiateDefaults {
        convert: args.convert.parse().expect("validated by clap"),
        recursive: args.recursive,
    };

    let db_root = workspace_root.to_str().unwrap_or(".");
    let mut db = HydraDatabase::new(ruff_db::system::SystemPath::new(db_root));
    // A one-shot check never syncs files, so every file created from here on
    // can be `NEVER_CHANGE`.
    ruff_db::Db::files(&db).freeze();
    let workspace_path = SystemPathBuf::from(workspace_root.to_string_lossy().into_owned());
    let python_config = PythonConfig::with_config_store(
        &db,
        workspace_path.clone(),
        python_interpreter.clone().map(SystemPathBuf::from),
        !args.no_config_store,
    );
    db.set_python_config(python_config);

    // Canonical, as the paths of the targets are.
    let current_directory = std::env::current_dir()?.canonicalize()?;
    let current_directory = SystemPathBuf::from_path_buf(current_directory).map_err(|path| {
        anyhow::anyhow!("The current directory is not UTF-8: {}", path.display())
    })?;
    let project;
    let mut stored = Vec::new();
    let source = match input {
        Input::Paths { wildcards, .. } => {
            project =
                load_project_file(&db, &workspace_path).map_err(|error| anyhow::anyhow!(error))?;
            ContextSource::Declared {
                project: project.as_ref(),
                wildcards: *wildcards,
            }
        }
        Input::Launch(launch) => {
            let primary = primary_target(launch, &db, python_config, &current_directory)?;
            match primary {
                Primary::File(target) => targets.push(target),
                Primary::Stored {
                    contexts,
                    path,
                    range,
                } => stored.extend(
                    contexts
                        .into_iter()
                        .map(|context| (context, path.clone(), range)),
                ),
            }
            ContextSource::CommandLine {
                launch,
                base: &current_directory,
            }
        }
    };
    info!("Checking {} file(s)", targets.len());

    let mut reports = Vec::with_capacity(targets.len());
    let mut not_hydra = 0usize;
    let mut vanished = 0usize;
    let mut files = Vec::with_capacity(targets.len());
    for target in &targets {
        match read_target(target, &db, python_config, &source) {
            Ok(file) => files.push(file),
            Err(CheckOutcome::Report(report)) => reports.push(report),
            Err(CheckOutcome::NotHydra) => not_hydra += 1,
            Err(CheckOutcome::Vanished) => vanished += 1,
        }
    }

    let mut launches =
        launch_diagnostics(&db, python_config, rule_levels, defaults, &files, &stored);
    for file in &files {
        let path = file.doc.path(&db).map(|path| path.as_str().to_string());
        let file_launches = path
            .and_then(|path| launches.remove(&path))
            .unwrap_or_default();
        match check_file(
            file,
            args,
            &db,
            python_config,
            rule_levels,
            defaults,
            &file_launches,
        ) {
            CheckOutcome::Report(report) => reports.push(report),
            CheckOutcome::NotHydra => not_hydra += 1,
            CheckOutcome::Vanished => vanished += 1,
        }
    }
    // The launches also report in files outside the given paths.
    let bases = [current_directory.as_std_path().to_path_buf()];
    let mut outside: Vec<_> = launches.into_iter().collect();
    outside.sort_by(|a, b| a.0.cmp(&b.0));
    for (path, launches) in outside {
        let mut diagnostics = launches.diagnostics;
        sort_and_deduplicate(&mut diagnostics);
        let diagnostics = rule_levels.apply(diagnostics);
        if diagnostics.is_empty() {
            continue;
        }
        reports.push(FileReport {
            path: display_path(std::path::Path::new(&path), &bases),
            diagnostics,
            failure: None,
            failure_code: None,
        });
    }

    if reports.is_empty() {
        if not_hydra > 0 {
            eprintln!(
                "{}: found {} YAML file(s), but none appear to be Hydra configs",
                "warning".yellow().bold(),
                not_hydra
            );
        }
        if vanished > 0 {
            eprintln!(
                "{}: {} file(s) disappeared before they could be checked",
                "warning".yellow().bold(),
                vanished
            );
        }
    }

    emit(args.format, &reports)?;

    // Return exit code: 0 if no errors, 1 if there are errors
    let error_count: usize = reports.iter().map(FileReport::error_count).sum();
    if error_count > 0 {
        info!("Found {} error(s)", error_count);
        Ok(1)
    } else {
        info!("No errors found");
        Ok(0)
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

/// The contexts of the file in `doc`, or `None` when `doc` has no path.
fn target_contexts(
    doc: Document,
    db: &HydraDatabase,
    python_config: PythonConfig,
    source: &ContextSource<'_>,
) -> Option<FileContexts> {
    let path = doc.path(db)?;
    match source {
        ContextSource::Declared { project, wildcards } => document_file_contexts(
            db,
            python_config,
            &NoOpenDocuments,
            *project,
            *wildcards,
            doc,
        ),
        ContextSource::CommandLine { launch, base } => {
            Some(launch.file_contexts(db, python_config, &NoOpenDocuments, base, path))
        }
    }
}

/// Read a file and find its contexts.
fn read_target<'a>(
    target: &'a CheckTarget,
    db: &HydraDatabase,
    python_config: PythonConfig,
    source: &ContextSource<'_>,
) -> Result<ReadFile<'a>, CheckOutcome> {
    let file_path = &target.path;
    debug!("Checking file: {}", target.display);

    let read_failure = |e: &dyn std::fmt::Display| {
        error!("Failed to read {}: {}", target.display, e);
        CheckOutcome::Report(FileReport {
            path: target.display.clone(),
            diagnostics: Vec::new(),
            failure: Some(format!("Failed to read file: {e}")),
            failure_code: Some("read-error"),
        })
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
    let doc = Document::new(db, content, 0, path);
    let contexts = target_contexts(doc, db, python_config, source);
    Ok(ReadFile {
        target,
        doc,
        contexts,
        is_hydra,
    })
}

/// Compose each launch of the files and place its diagnostics in the files, by path.
fn launch_diagnostics(
    db: &HydraDatabase,
    python_config: PythonConfig,
    rule_levels: &RuleSeverities,
    defaults: InstantiateDefaults,
    files: &[ReadFile<'_>],
    stored: &[(hydrust::Context, SystemPathBuf, Range)],
) -> HashMap<String, DocumentLaunches> {
    let mut checks = Vec::new();
    let mut declared: Vec<Vec<(Option<Document>, SystemPathBuf, Range)>> = Vec::new();
    for (context, path, range) in stored {
        checks.push(check_launch(
            db,
            python_config,
            context,
            None,
            defaults,
            rule_levels,
        ));
        declared.push(vec![(None, path.clone(), *range)]);
    }
    for file in files {
        let Some(contexts) = file.contexts.as_ref().filter(|c| c.is_runnable()) else {
            continue;
        };
        for (context, origin) in contexts.contexts.iter().zip(&contexts.origins) {
            let Some(path) = file.doc.path(db) else {
                continue;
            };
            let directive = origin.directive.unwrap_or_default();
            let declaration = (Some(file.doc), path.to_path_buf(), directive);
            if let Some(index) = checks.iter().position(|check: &LaunchCheck| {
                check.context == *context && check.python_call == origin.python_call
            }) {
                declared[index].push(declaration);
                continue;
            }
            checks.push(check_launch(
                db,
                python_config,
                context,
                Some(origin),
                defaults,
                rule_levels,
            ));
            declared.push(vec![declaration]);
        }
    }
    label_disagreements(&mut checks);

    let mut by_path: HashMap<String, DocumentLaunches> = HashMap::new();
    for (check, declarations) in checks.iter().zip(declared) {
        for config in &check.composition.configs {
            let launches = by_path.entry(config.path.as_str().to_string()).or_default();
            launches.loaded = true;
            launches.is_composed |= check.composition.is_composed();
            launches.rejected |= !check.composition.errors.is_empty();
            launches
                .composed
                .extend(check.composed_targets(&config.path));
        }
        for (_, path, _) in &declarations {
            let launches = by_path.entry(path.as_str().to_string()).or_default();
            launches.rejected |= !check.composition.errors.is_empty();
        }
        for found in &check.diagnostics {
            if let Place::File { path, .. } = &found.place {
                let launches = by_path.entry(path.as_str().to_string()).or_default();
                launches.diagnostics.push(found.diagnostic.clone());
                continue;
            }
            for (doc, path, declared_at) in &declarations {
                let header = doc
                    .and_then(|doc| {
                        let parsed = parsed_yaml(db, doc);
                        let parsed = parsed.result().ok()?;
                        Some(parsed.file_suppressions.clone())
                    })
                    .unwrap_or_default();
                if header.iter().any(|rule| {
                    found.diagnostic.code == Some(NumberOrString::String(rule.as_code().into()))
                }) {
                    continue;
                }
                let mut diagnostic = found.diagnostic.clone();
                diagnostic.range = *declared_at;
                let launches = by_path.entry(path.as_str().to_string()).or_default();
                launches.diagnostics.push(diagnostic);
            }
        }
    }
    by_path
}

/// Check a file that was read, with what the known launches give it.
fn check_file(
    file: &ReadFile<'_>,
    args: &CheckOptions,
    db: &HydraDatabase,
    python_config: PythonConfig,
    rule_levels: &RuleSeverities,
    defaults: InstantiateDefaults,
    launches: &DocumentLaunches,
) -> CheckOutcome {
    let ReadFile {
        target,
        doc,
        contexts,
        is_hydra,
    } = file;
    let doc = *doc;
    let reached = launches.loaded
        || contexts
            .as_ref()
            .is_some_and(|contexts| contexts.is_runnable() || contexts.has_rejected_call);
    if !is_hydra && !reached {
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
    let open = OpenSet::default();
    let document = contexts.as_ref().map(|contexts| DocumentContexts {
        contexts,
        open: &open,
    });
    let validated = validate_document_in_contexts(
        db,
        doc,
        rule_levels,
        defaults,
        python_config,
        document.as_ref(),
        launches,
    );
    let diagnostics = match validated {
        Ok(diagnostics) => diagnostics,
        Err(e) => {
            error!("Failed to parse YAML: {}", e);
            return CheckOutcome::Report(FileReport {
                path: target.display.clone(),
                diagnostics: Vec::new(),
                failure: Some(format!("Failed to parse YAML: {e}")),
                failure_code: Some("parse-error"),
            });
        }
    };

    // If trace_resolution is enabled, show detailed info for each target. The
    // parse is a salsa cache hit here: `validate_document` already did it.
    if args.trace_resolution
        && let Ok(parsed_content) = parsed_yaml(db, doc).result()
    {
        eprintln!(
            "\n{} {}",
            "=== Target Resolution Trace ===".cyan().bold(),
            target.display
        );
        for (i, hydra_object) in parsed_content.hydra_objects.iter().enumerate() {
            trace_target_resolution(i, hydra_object, db, python_config);
        }
        eprintln!();
    }

    CheckOutcome::Report(FileReport {
        path: target.display.clone(),
        diagnostics,
        failure: None,
        failure_code: None,
    })
}

/// Write to stderr how the `index`-th `_target_` of a file resolves, for
/// `--trace-resolution`.
fn trace_target_resolution(
    index: usize,
    hydra_object: &hydrust::HydraObject,
    db: &HydraDatabase,
    python_config: PythonConfig,
) {
    eprintln!(
        "\n{} [{}] {} (line {})",
        "Target".blue().bold(),
        index + 1,
        hydra_object.target.value.yellow(),
        hydra_object.target.line + 1
    );

    let target = hydrust::TargetString::new(db, hydra_object.target.value.clone());
    let cached = hydrust::resolved_definition(db, python_config, target);
    match cached.get() {
        Ok(def) => {
            eprintln!("  {} {}", "Module:".dimmed(), def.module_name);
            eprintln!("  {} {}", "Symbol:".dimmed(), def.symbol_name);
            let display_path = |file: File| match file.path(db) {
                // A vendored typeshed stub has no path on disk.
                FilePath::Vendored(path) => format!("<typeshed>/{}", path.as_str()),
                path => path.to_string(),
            };
            eprintln!(
                "  {} {}",
                "Definition found:".green(),
                display_path(def.file)
            );
            if let Some(source) = &def.source {
                eprintln!("  {} {}", "Source:".dimmed(), display_path(source.file));
            }

            let def_info = &def.definition_info;
            let implicit_param = def_info.implicit_param();
            match def_info {
                hydrust::DefinitionInfo::Function(sig) => {
                    eprintln!("  {} Function", "Type:".dimmed());
                    eprintln!(
                        "  {} {}",
                        "Signature:".dimmed(),
                        format_params_brief(sig, implicit_param)
                    );
                }
                hydrust::DefinitionInfo::Class(class_info) => {
                    eprintln!("  {} Class", "Type:".dimmed());
                    if let Some(ref init_sig) = class_info.init_signature {
                        eprintln!(
                            "  {} {}",
                            format!("{}:", init_sig.name).dimmed(),
                            format_params_brief(init_sig, implicit_param)
                        );
                    } else {
                        eprintln!("  {} (no __init__ found)", "__init__:".dimmed());
                    }
                }
                hydrust::DefinitionInfo::Method(method_info) => {
                    let method_type = if method_info.is_classmethod {
                        "classmethod"
                    } else if method_info.is_staticmethod {
                        "staticmethod"
                    } else {
                        "method"
                    };
                    eprintln!(
                        "  {} {} ({})",
                        "Type:".dimmed(),
                        method_type,
                        method_info.class_name
                    );
                    eprintln!(
                        "  {} {}",
                        "Signature:".dimmed(),
                        format_params_brief(&method_info.signature, implicit_param)
                    );
                }
            }
        }
        Err(err) => match err {
            ResolveError::InvalidFormat(_) | ResolveError::UnresolvedModule(_) => {
                eprintln!("  {} {}", "Error:".red(), err)
            }
            ResolveError::UnresolvedSymbol { .. } => {
                eprintln!("  {} {}", "Warning:".yellow(), err)
            }
        },
    }

    // Show parameters
    if !hydra_object.parameters.is_empty() {
        eprintln!(
            "  {} {} parameters",
            "Parameters:".dimmed(),
            hydra_object.parameters.len()
        );
        for param in &hydra_object.parameters {
            let name = param.key().unwrap_or("<positional>");
            eprintln!("    - {} (line {})", name.cyan(), param.line + 1);
        }
    }
}
