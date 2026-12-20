//! `hydrust check`: set up the database, check each target and report the results.
//! With `--trace-resolution`, also write how each `_target_` resolves to stderr.

use std::fs;
use std::path::PathBuf;

use anyhow::Context;
use colored::Colorize;
use ruff_db::files::{File, FilePath};
use ruff_db::system::{SystemPath, SystemPathBuf};
use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity};
use tracing::{debug, error, info, warn};

use hydrust::{
    Document, DocumentContexts, FileContexts, HydraDatabase, InstantiateDefaults, Launch,
    NoOpenDocuments, ProjectFile, PythonConfig, ResolveError, RuleSeverities,
    document_file_contexts, format_params_brief, is_hydra_text, load_project_file, parsed_yaml,
    validate_document_in_contexts,
};

use crate::args::{CheckCommand, launch_and_paths};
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
        /// Whether `-cn` or `--main` names the primary config.
        names_primary: bool,
    },
    /// The `run` directives of the file, else the project file.
    Declared(Option<&'a ProjectFile>),
}

/// The primary config of `launch`, as the one file to check.
fn primary_target(
    launch: &Launch,
    db: &HydraDatabase,
    python_config: PythonConfig,
    base: &SystemPath,
) -> anyhow::Result<CheckTarget> {
    let contexts = launch
        .contexts(db, python_config, base, None)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let context = contexts.first().expect("a launch has a context");
    let Some(primary) = &context.primary_config else {
        anyhow::bail!("No path to check: give a path, or a primary config with -cn or --main");
    };
    let search_path = context.resolve(db, python_config, &NoOpenDocuments);
    let Some(file) = context.primary_file(db, &NoOpenDocuments, &search_path) else {
        anyhow::bail!("Could not find the primary config `{primary}` on the config search path");
    };
    let path = file.path.as_std_path().to_path_buf();
    let bases: Vec<PathBuf> = vec![base.as_std_path().to_path_buf()];
    Ok(CheckTarget {
        display: display_path(&path, &bases),
        path,
        explicit: true,
    })
}

pub(crate) fn run(args: &CheckCommand, rule_levels: &RuleSeverities) -> anyhow::Result<i32> {
    let (launch, paths) = launch_and_paths(args)?;
    if paths.is_empty() && launch.config_name.is_none() && launch.main.is_none() {
        anyhow::bail!("No path to check: give a path, or a primary config with -cn or --main");
    }
    let mut targets = collect_targets(&paths)?;
    // Resolved before the empty check so that a bad `--workspace` is a usage
    // error regardless of what happens to be on disk.
    let workspace_root = resolve_workspace_root(args)?;
    if targets.is_empty() && !paths.is_empty() {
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
    let python_config = PythonConfig::frozen(
        &db,
        workspace_path.clone(),
        python_interpreter.clone().map(SystemPathBuf::from),
    );
    db.set_python_config(python_config);

    // Canonical, as the paths of the targets are.
    let current_directory = std::env::current_dir()?.canonicalize()?;
    let current_directory = SystemPathBuf::from_path_buf(current_directory).map_err(|path| {
        anyhow::anyhow!("The current directory is not UTF-8: {}", path.display())
    })?;
    let project;
    let source = if launch.is_empty() {
        project =
            load_project_file(&db, &workspace_path).map_err(|error| anyhow::anyhow!(error))?;
        ContextSource::Declared(project.as_ref())
    } else {
        // Read `--main` once, so that a function that cannot be read is a usage error.
        let contexts = launch
            .contexts(&db, python_config, &current_directory, None)
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        ContextSource::CommandLine {
            launch: &launch,
            base: &current_directory,
            names_primary: contexts
                .iter()
                .any(|context| context.primary_config.is_some()),
        }
    };
    if paths.is_empty() {
        targets.push(primary_target(
            &launch,
            &db,
            python_config,
            &current_directory,
        )?);
    }
    info!("Checking {} file(s)", targets.len());

    let mut reports = Vec::with_capacity(targets.len());
    let mut not_hydra = 0usize;
    let mut vanished = 0usize;
    for target in &targets {
        match check_target(
            target,
            args,
            &db,
            python_config,
            rule_levels,
            defaults,
            &source,
        ) {
            CheckOutcome::Report(report) => reports.push(report),
            CheckOutcome::NotHydra => not_hydra += 1,
            CheckOutcome::Vanished => vanished += 1,
        }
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

/// The contexts of the file in `doc`, or `None` when `doc` has no path.
fn target_contexts(
    doc: Document,
    db: &HydraDatabase,
    python_config: PythonConfig,
    source: &ContextSource<'_>,
) -> Option<FileContexts> {
    let path = doc.path(db)?;
    match source {
        ContextSource::Declared(project) => {
            document_file_contexts(db, python_config, &NoOpenDocuments, *project, doc)
        }
        ContextSource::CommandLine { launch, base, .. } => {
            Some(launch.file_contexts(db, python_config, &NoOpenDocuments, base, path))
        }
    }
}

/// Check a single file.
fn check_target(
    target: &CheckTarget,
    args: &CheckCommand,
    db: &HydraDatabase,
    python_config: PythonConfig,
    rule_levels: &RuleSeverities,
    defaults: InstantiateDefaults,
    source: &ContextSource<'_>,
) -> CheckOutcome {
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
                return CheckOutcome::Vanished;
            }
            return read_failure(&e);
        }
    };
    let content = match String::from_utf8(bytes) {
        Ok(content) => content,
        Err(e) => {
            if !target.explicit && !is_hydra_text(&String::from_utf8_lossy(e.as_bytes())) {
                debug!("Skipping non-Hydra file: {}", target.display);
                return CheckOutcome::NotHydra;
            }
            return read_failure(&e);
        }
    };
    debug!("File content length: {} bytes", content.len());

    let is_hydra = is_hydra_text(&content);
    let path = SystemPathBuf::from_path_buf(file_path.clone()).ok();
    let doc = Document::new(db, content, 0, path);
    let contexts = target_contexts(doc, db, python_config, source);
    let self_primary = !target.explicit
        && matches!(
            source,
            ContextSource::CommandLine {
                names_primary: false,
                ..
            }
        );
    let reached = !self_primary && contexts.as_ref().is_some_and(FileContexts::is_runnable);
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
    if matches!(source, ContextSource::CommandLine { .. })
        && !contexts.as_ref().is_some_and(FileContexts::is_runnable)
    {
        warn!(
            "{} is not on the config search path of the launch; checking it alone",
            target.display
        );
    }

    debug!("Parsing and validating YAML content...");
    let document = contexts.as_ref().map(|contexts| DocumentContexts {
        contexts,
        open: &NoOpenDocuments,
    });
    let validated = validate_document_in_contexts(
        db,
        doc,
        rule_levels,
        defaults,
        python_config,
        document.as_ref(),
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
