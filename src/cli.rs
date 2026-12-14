//! The `hydrust` binary: `hydrust check` and `hydrust server`.
//!
//! `check` parses Hydra YAML files and outputs diagnostics to help debug
//! issues with `_target_` resolution and parameter validation. `server` runs
//! the same analysis as a language server (`backend/server.rs`).

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::stderr;
use std::path::{Component, Path, PathBuf};
use std::process;

use anyhow::Context;
use clap::{ArgMatches, Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use colored::Colorize;
use ignore::WalkBuilder;
use ruff_db::files::{File, FilePath};
use ruff_db::system::{SystemPath, SystemPathBuf};
use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity};
use tracing::{Level, debug, error, info, warn};
use tracing_subscriber::filter::Targets;
use tracing_subscriber::prelude::*;

use hydrust::{
    ConvertMode, DiagnosticRule, DocumentContexts, DocumentInput, FileContexts, HydraDatabase,
    InstantiateDefaults, Launch, NoOpenDocuments, ProjectFile, PythonConfig, ResolveError,
    RuleLevel, RuleSeverities, document_file_contexts, is_hydra_text, is_override_argument,
    load_project_file, long_flag, parsed_yaml, render_params, validate_document_in_contexts,
};

use std::collections::HashMap;

/// Tooling for Hydra YAML configuration files
#[derive(Parser)]
#[command(name = "hydrust")]
#[command(author, version, long_about = None)]
#[command(about = "Diagnostics and language server for Hydra YAML configuration files")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check Hydra YAML configuration files for diagnostics.
    Check(Box<CheckCommand>),

    /// Run the language server, speaking LSP over stdin/stdout.
    Server(ServerCommand),
}

/// `hydrust server` — the language server.
///
/// Takes no options of its own. `ignored` is a catch-all to prevent provided arguments
/// from erroring out.
#[derive(Args)]
struct ServerCommand {
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        hide = true,
        value_name = "IGNORED"
    )]
    ignored: Vec<String>,
}

#[derive(Args)]
struct CheckCommand {
    /// Files or directories to check, and Hydra overrides. Directories are
    /// searched recursively for `.yaml` and `.yml` files, following symlinks,
    /// honouring `.gitignore` and `.ignore` files and skipping hidden files and
    /// directories. An argument that contains `=`, or starts with `+` or `~`, is
    /// an override of the launch, such as `+experiment=baseline`. With no path,
    /// the primary config of the launch is checked.
    #[arg(
        required_unless_present_any = ["config_path", "config_name", "config_dir", "main"],
        value_name = "PATH|OVERRIDE"
    )]
    arguments: Vec<String>,

    /// The directory or `pkg://` package of the primary config, as Hydra's `-cp`
    /// (also written `-cp`). A relative directory starts at the current directory.
    #[arg(long, value_name = "PATH", help_heading = "Hydra launch")]
    config_path: Option<String>,

    /// The primary config, as Hydra's `-cn` (also written `-cn`)
    #[arg(long, value_name = "NAME", help_heading = "Hydra launch")]
    config_name: Option<String>,

    /// An extra config search path directory, as Hydra's `-cd` (also written `-cd`)
    #[arg(long, value_name = "DIR", help_heading = "Hydra launch")]
    config_dir: Option<String>,

    /// Read the config path and name from the `@hydra.main` decorator of this
    /// function
    #[arg(long, value_name = "MODULE:FUNCTION", help_heading = "Hydra launch")]
    main: Option<String>,

    /// Working directory for resolving Python modules (defaults to current directory)
    #[arg(short, long)]
    workspace: Option<PathBuf>,

    /// Path to Python interpreter to use for module resolution
    #[arg(short, long)]
    python: Option<PathBuf>,

    /// Verbosity level for logging
    #[arg(short, long, value_enum, default_value = "info")]
    verbosity: Verbosity,

    /// Output format
    #[arg(
        short = 'f',
        long = "output-format",
        value_enum,
        default_value = "pretty"
    )]
    format: OutputFormat,

    /// Show detailed resolution steps for each target (written to stderr, so
    /// it does not corrupt machine-readable output on stdout)
    #[arg(long)]
    trace_resolution: bool,

    /// Report a rule as an error (can be repeated, or a comma-separated list)
    #[arg(long, value_name = "RULE", value_delimiter = ',', value_parser = rule_codes())]
    error: Vec<String>,

    /// Report a rule as a warning (can be repeated, or a comma-separated list)
    #[arg(long, value_name = "RULE", value_delimiter = ',', value_parser = rule_codes())]
    warn: Vec<String>,

    /// Report a rule as information (can be repeated, or a comma-separated list)
    #[arg(long, value_name = "RULE", value_delimiter = ',', value_parser = rule_codes())]
    info: Vec<String>,

    /// Report a rule as a hint (can be repeated, or a comma-separated list)
    #[arg(long, value_name = "RULE", value_delimiter = ',', value_parser = rule_codes())]
    hint: Vec<String>,

    /// Turn a rule off (can be repeated, or a comma-separated list)
    #[arg(long, value_name = "RULE", value_delimiter = ',', value_parser = rule_codes())]
    ignore: Vec<String>,

    /// Turn a rule off; the same as `--ignore`
    #[arg(
        long = "disable-rule",
        value_name = "RULE",
        value_delimiter = ',',
        value_parser = rule_codes()
    )]
    disable_rules: Vec<String>,

    /// Apply a default `_convert_` value. Hydra nodes with an inline `_convert_`, or a
    /// file-wide directive take precedence over this default.
    #[arg(
        long = "default-convert",
        value_name = "MODE",
        default_value = "none",
        value_parser = clap::builder::PossibleValuesParser::new(ConvertMode::variants()),
    )]
    convert: String,

    /// Apply a default `_recursive_` value. Hydra nodes with an inline `_recursive_`,
    /// or a file-wide directive take precedence over this default.
    #[arg(long = "default-recursive", value_name = "BOOL", default_value_t = true, action = clap::ArgAction::Set)]
    recursive: bool,
}

struct OptionalPath<'a>(Option<&'a PathBuf>);

impl fmt::Debug for OptionalPath<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(p) => write!(f, "\"{}\"", p.display()),
            None => write!(f, "None"),
        }
    }
}

impl fmt::Debug for CheckCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CheckCommand")
            .field("arguments", &self.arguments)
            .field("config_path", &self.config_path)
            .field("config_name", &self.config_name)
            .field("config_dir", &self.config_dir)
            .field("main", &self.main)
            .field("workspace", &OptionalPath(self.workspace.as_ref()))
            .field("python", &OptionalPath(self.python.as_ref()))
            .field("verbosity", &self.verbosity)
            .field("format", &self.format)
            .field("trace_resolution", &self.trace_resolution)
            .field("error", &self.error)
            .field("warn", &self.warn)
            .field("info", &self.info)
            .field("hint", &self.hint)
            .field("ignore", &self.ignore)
            .field("disable_rules", &self.disable_rules)
            .field("convert", &self.convert)
            .field("recursive", &self.recursive)
            .finish()
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
enum Verbosity {
    /// Only show errors
    Error,
    /// Show warnings and errors
    Warn,
    /// Show info, warnings, and errors
    Info,
    /// Show debug information
    Debug,
    /// Show all trace information
    Trace,
}

impl From<Verbosity> for Level {
    fn from(v: Verbosity) -> Self {
        match v {
            Verbosity::Error => Level::ERROR,
            Verbosity::Warn => Level::WARN,
            Verbosity::Info => Level::INFO,
            Verbosity::Debug => Level::DEBUG,
            Verbosity::Trace => Level::TRACE,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
    /// Human-readable pretty output
    Pretty,
    /// JSON output
    Json,
    /// Compact single-line per diagnostic
    Compact,
    /// GitHub Actions workflow commands, rendered as inline annotations
    Github,
}

/// A file selected for checking, plus whether it was explicitly selected, or
/// discovered by walking a directory.
struct CheckTarget {
    /// Absolute, canonicalized path, used to read the file.
    path: PathBuf,
    /// Path as reported to the user: relative to the current directory where possible.
    display: String,
    explicit: bool,
}

/// The outcome of checking one file.
struct FileReport {
    path: String,
    diagnostics: Vec<Diagnostic>,
    /// Set when the file could not be read or parsed at all.
    failure: Option<String>,
    /// Stable code naming the kind of failure, for machine-readable output.
    failure_code: Option<&'static str>,
}

impl FileReport {
    fn error_count(&self) -> usize {
        let parse_failure = usize::from(self.failure.is_some());
        parse_failure
            + self
                .diagnostics
                .iter()
                .filter(|d| d.severity == Some(DiagnosticSeverity::ERROR))
                .count()
    }
}

/// The command line with Hydra's `-cp`, `-cn` and `-cd` of `hydrust check` in their long
/// form. clap reads `-cp` as the short flags `-c` and `-p`.
fn with_long_hydra_flags(arguments: impl Iterator<Item = OsString>) -> Vec<OsString> {
    let arguments: Vec<OsString> = arguments.collect();
    if arguments.get(1).and_then(|command| command.to_str()) != Some("check") {
        return arguments;
    }
    let mut options_ended = false;
    arguments
        .into_iter()
        .map(|argument| {
            options_ended |= argument == "--";
            match argument.to_str().and_then(long_flag) {
                Some(long) if !options_ended => OsString::from(long),
                _ => argument,
            }
        })
        .collect()
}

fn main() {
    let matches = Cli::command().get_matches_from(with_long_hydra_flags(std::env::args_os()));
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    let args = match &cli.command {
        Command::Check(args) => args,
        Command::Server(server) => {
            if !server.ignored.is_empty() {
                // stderr, never stdout: stdout is the LSP transport.
                eprintln!("hydrust: ignoring unrecognised arguments; starting language server");
            }
            hydrust::serve();
            return;
        }
    };

    // Initialize tracing with the specified verbosity. salsa logs every query ty
    // runs at info level, so it is only shown at trace.
    let level: Level = args.verbosity.into();
    let salsa_level = match args.verbosity {
        Verbosity::Trace => Level::TRACE,
        _ => level.min(Level::WARN),
    };
    let filter = Targets::new()
        .with_default(level)
        .with_target("salsa", salsa_level);
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(stderr)
                .with_ansi(true),
        )
        .with(filter)
        .init();

    info!("hydrust starting");
    debug!("Arguments: {:?}", args);

    let check_matches = matches
        .subcommand_matches("check")
        .expect("parsed as the check subcommand");
    let rule_levels = rule_levels(check_matches);

    // Run the main logic and handle errors
    match run(args, &rule_levels) {
        Ok(exit_code) => process::exit(exit_code),
        Err(e) => {
            error!("Fatal error: {}", e);
            eprintln!("{}: {}", "Error".red().bold(), e);
            process::exit(2);
        }
    }
}

/// The Hydra launch that the flags and overrides of the command line state, and the
/// paths to check.
fn launch_and_paths(args: &CheckCommand) -> anyhow::Result<(Launch, Vec<PathBuf>)> {
    let mut launch_arguments: Vec<String> = Vec::new();
    let flags = [
        ("--config-path", &args.config_path),
        ("--config-name", &args.config_name),
        ("--config-dir", &args.config_dir),
        ("--main", &args.main),
    ];
    for (flag, value) in flags {
        if let Some(value) = value {
            launch_arguments.push(flag.to_string());
            launch_arguments.push(value.clone());
        }
    }
    let mut paths = Vec::new();
    for argument in &args.arguments {
        if is_override_argument(argument) {
            launch_arguments.push(argument.clone());
        } else {
            paths.push(PathBuf::from(argument));
        }
    }
    let launch = Launch::parse(&launch_arguments).map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok((launch, paths))
}

/// Where the contexts of a checked file come from.
enum ContextSource<'a> {
    /// The flags and overrides of the command line. A relative directory starts at
    /// `base`.
    CommandLine {
        launch: &'a Launch,
        base: &'a SystemPath,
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
    let Some(primary) = &context.primary else {
        anyhow::bail!("No path to check: give a path, or a primary config with -cn or --main");
    };
    let search_path = context.resolve(db, python_config, &NoOpenDocuments);
    let Some(file) = search_path.find_config(db, &NoOpenDocuments, primary) else {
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

fn run(args: &CheckCommand, rule_levels: &RuleSeverities) -> anyhow::Result<i32> {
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
        launch
            .contexts(&db, python_config, &current_directory, None)
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        ContextSource::CommandLine {
            launch: &launch,
            base: &current_directory,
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

fn emit(format: OutputFormat, reports: &[FileReport]) -> anyhow::Result<()> {
    match format {
        OutputFormat::Pretty => output_pretty(reports),
        OutputFormat::Json => output_json(reports)?,
        OutputFormat::Compact => output_compact(reports),
        OutputFormat::Github => output_github(reports),
    }
    Ok(())
}

/// Expand the command-line paths into the set of files to check.
///
/// Files are taken as given; directories are walked recursively for `.yaml` and
/// `.yml` files, respecting `.gitignore`. Duplicates are dropped, so overlapping
/// arguments (`config.yaml conf/`) check each file once.
fn collect_targets(paths: &[PathBuf]) -> anyhow::Result<Vec<CheckTarget>> {
    let mut targets: Vec<CheckTarget> = Vec::new();
    let mut seen: HashMap<PathBuf, usize> = HashMap::new();
    // Both the logical and the canonical cwd are kept as display bases: an
    // absolute argument is left as the user typed it, so it only strips against
    // whichever form it was spelled with. They differ whenever the cwd is
    // reached through a symlink, and always on Windows, where `canonicalize`
    // returns the verbatim `\\?\C:\...` form.
    let cwd_bases: Vec<PathBuf> = match std::env::current_dir() {
        Ok(dir) => {
            let canonical = dir.canonicalize().ok().filter(|c| *c != dir);
            std::iter::once(dir).chain(canonical).collect()
        }
        Err(_) => Vec::new(),
    };
    let cwd = cwd_bases.first().map(PathBuf::as_path);

    for path in paths {
        if !path.exists() {
            anyhow::bail!("Path not found: {}", path.display());
        }

        if path.is_file() {
            let canonical = path
                .canonicalize()
                .with_context(|| format!("Failed to resolve path: {}", path.display()))?;
            // An explicit mention always wins, whichever order the arguments
            // arrive in: a file already picked up by a directory walk is
            // promoted rather than dropped as a duplicate.
            match seen.get(&canonical) {
                Some(&index) => targets[index].explicit = true,
                None => {
                    seen.insert(canonical.clone(), targets.len());
                    targets.push(CheckTarget {
                        display: display_name(path, &canonical, cwd, &cwd_bases),
                        path: canonical,
                        explicit: true,
                    });
                }
            }
            continue;
        }

        if !path.is_dir() {
            anyhow::bail!("Not a regular file or directory: {}", path.display());
        }

        // `require_git(false)` so that `.gitignore` is honoured whether or not
        // the tree happens to be a git checkout; otherwise which files get
        // checked would depend on the presence of `.git`. `git_global(false)`,
        // `git_exclude(false)` and `parents(false)` so that nothing that is
        // not committed inside the walk root - the developer's personal global
        // excludes, the clone-local `.git/info/exclude`, or a stray
        // `~/.gitignore` - can make a local run disagree with CI. Sorted so that output is
        // reproducible across runs and platforms.
        let walk = WalkBuilder::new(path)
            .require_git(false)
            .git_global(false)
            .git_exclude(false)
            .parents(false)
            .follow_links(true)
            .sort_by_file_path(|a, b| a.cmp(b))
            .build();
        for entry in walk {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    warn!("Skipping unreadable entry under {}: {e}", path.display());
                    continue;
                }
            };
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                continue;
            }
            if !is_yaml_file(entry.path()) {
                continue;
            }
            let canonical = match entry.path().canonicalize() {
                Ok(canonical) => canonical,
                Err(e) => {
                    warn!("Skipping {}: {e}", entry.path().display());
                    continue;
                }
            };
            if let std::collections::hash_map::Entry::Vacant(slot) = seen.entry(canonical.clone()) {
                slot.insert(targets.len());
                targets.push(CheckTarget {
                    display: display_name(entry.path(), &canonical, cwd, &cwd_bases),
                    path: canonical,
                    explicit: false,
                });
            }
        }
    }

    Ok(targets)
}

/// The name to report `path` under: its lexical form, unless dropping a `..`
/// that followed a symlink made that name a different file from the one that
/// is actually read, in which case the canonical path is used instead.
fn display_name(
    path: &Path,
    canonical: &Path,
    cwd: Option<&Path>,
    cwd_bases: &[PathBuf],
) -> String {
    let lexical = lexical_absolute(path, cwd);
    let name = if lexical.canonicalize().is_ok_and(|c| c == canonical) {
        lexical
    } else {
        canonical.to_path_buf()
    };
    display_path(&name, cwd_bases)
}

/// Make `path` absolute against `base` and drop `.`/`..` components without
/// resolving symlinks.
fn lexical_absolute(path: &Path, base: Option<&Path>) -> PathBuf {
    let joined = match base {
        Some(base) if path.is_relative() => base.join(path),
        _ => path.to_path_buf(),
    };

    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Render `path` relative to `base` when it sits underneath it, otherwise as
/// the absolute path.
///
/// Separators are always `/`, including on Windows: GitHub only attaches an
/// annotation when `file=` is a `/`-separated path relative to the repository
/// root, so a `\`-separated path is dropped without explanation. The replacement is
/// skipped where `\` is a legal character in a file name.
fn display_path(path: &Path, bases: &[PathBuf]) -> String {
    let rendered = bases
        .iter()
        .find_map(|base| path.strip_prefix(base).ok())
        .unwrap_or(path)
        .display()
        .to_string();

    if std::path::MAIN_SEPARATOR == '\\' {
        rendered.replace('\\', "/")
    } else {
        rendered
    }
}

fn is_yaml_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("yaml") || ext.eq_ignore_ascii_case("yml"))
}

/// Pick the root used for Python module resolution: `--workspace` if given,
/// otherwise the current directory.
fn resolve_workspace_root(args: &CheckCommand) -> anyhow::Result<PathBuf> {
    if let Some(ref ws) = args.workspace {
        return ws
            .canonicalize()
            .with_context(|| format!("Workspace not found: {}", ws.display()));
    }

    Ok(std::env::current_dir()?.canonicalize()?)
}

/// Accepts any rule code, and lists them all in the usage error otherwise.
fn rule_codes() -> clap::builder::PossibleValuesParser {
    clap::builder::PossibleValuesParser::new(DiagnosticRule::all_codes().iter().copied())
}

/// The level each rule is set to by `--error`, `--warn`, `--info`, `--hint`,
/// `--ignore` and `--disable-rule`. A rule given more than once takes the level
/// of the flag that comes last on the command line.
fn rule_levels(matches: &ArgMatches) -> RuleSeverities {
    let flags = [
        ("error", RuleLevel::Error),
        ("warn", RuleLevel::Warning),
        ("info", RuleLevel::Information),
        ("hint", RuleLevel::Hint),
        ("ignore", RuleLevel::Off),
        ("disable_rules", RuleLevel::Off),
    ];
    let mut assignments = Vec::new();
    for (id, level) in flags {
        if let (Some(codes), Some(indices)) =
            (matches.get_many::<String>(id), matches.indices_of(id))
        {
            assignments.extend(indices.zip(codes).map(|(index, code)| (index, code, level)));
        }
    }
    assignments.sort_by_key(|(index, ..)| *index);

    let mut levels = RuleSeverities::default();
    for (_, code, level) in assignments {
        levels.set(
            DiagnosticRule::from_code(code).expect("validated by clap"),
            level,
        );
    }
    levels
}

/// What checking a single file produced.
enum CheckOutcome {
    Report(FileReport),
    /// Discovered by walking a directory, and not a Hydra config.
    NotHydra,
    /// Discovered by walking a directory, and gone by the time it was read.
    Vanished,
}

/// The contexts of the file at `path`, whose text is in `input`.
fn target_contexts(
    target: &CheckTarget,
    path: &SystemPath,
    input: DocumentInput,
    db: &HydraDatabase,
    python_config: PythonConfig,
    source: &ContextSource<'_>,
) -> FileContexts {
    match source {
        ContextSource::Declared(project) => {
            document_file_contexts(db, python_config, &NoOpenDocuments, *project, path, input)
        }
        ContextSource::CommandLine { launch, base } => {
            let contexts: Vec<_> = launch
                .contexts(db, python_config, base, Some(path))
                .unwrap_or_default()
                .into_iter()
                .filter(|context| {
                    let search_path = context.resolve(db, python_config, &NoOpenDocuments);
                    context
                        .group_of(db, &NoOpenDocuments, &search_path, path)
                        .is_some()
                })
                .collect();
            if contexts.is_empty() {
                warn!(
                    "{} is not on the config search path of the launch; checking it alone",
                    target.display
                );
                return FileContexts::unknown();
            }
            FileContexts::explicit(contexts)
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
    let input = DocumentInput::new(db, content, 0);
    let path = SystemPathBuf::from_path_buf(file_path.clone()).ok();
    let contexts = path
        .as_deref()
        .map(|path| target_contexts(target, path, input, db, python_config, source));
    // A file that a context reaches counts as a Hydra file.
    if !is_hydra && !contexts.as_ref().is_some_and(FileContexts::is_runnable) {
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
    let document = path
        .as_deref()
        .zip(contexts.as_ref())
        .map(|(path, contexts)| DocumentContexts {
            path,
            contexts,
            open: &NoOpenDocuments,
        });
    let validated = validate_document_in_contexts(
        db,
        input,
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
        && let Ok(parsed_content) = parsed_yaml(db, input).result()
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
                        format_signature_brief(sig, implicit_param)
                    );
                }
                hydrust::DefinitionInfo::Class(class_info) => {
                    eprintln!("  {} Class", "Type:".dimmed());
                    if let Some(ref init_sig) = class_info.init_signature {
                        eprintln!(
                            "  {} {}",
                            format!("{}:", init_sig.name).dimmed(),
                            format_signature_brief(init_sig, implicit_param)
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
                        format_signature_brief(&method_info.signature, implicit_param)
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

fn format_signature_brief(
    sig: &hydrust::FunctionSignature,
    implicit_param: Option<&str>,
) -> String {
    let filtered: Vec<&hydrust::ParameterInfo> = sig
        .parameters
        .iter()
        .filter(|p| Some(p.name.as_str()) != implicit_param)
        .collect();
    let params = render_params(&filtered, |p| p.label(hydrust::DefaultStyle::Ellipsis));
    format!("({})", params.join(", "))
}

fn severity_label(diagnostic: &Diagnostic) -> &'static str {
    match diagnostic.severity {
        Some(DiagnosticSeverity::ERROR) => "error",
        Some(DiagnosticSeverity::WARNING) => "warning",
        Some(DiagnosticSeverity::INFORMATION) => "info",
        Some(DiagnosticSeverity::HINT) => "hint",
        _ => "unknown",
    }
}

/// The JSON severity is a stable contract, kept separate from `severity_label`
/// (which spells `INFORMATION` as `info` for the compact output).
fn json_severity_label(diagnostic: &Diagnostic) -> &'static str {
    match diagnostic.severity {
        Some(DiagnosticSeverity::ERROR) => "error",
        Some(DiagnosticSeverity::WARNING) => "warning",
        Some(DiagnosticSeverity::INFORMATION) => "information",
        Some(DiagnosticSeverity::HINT) => "hint",
        _ => "unknown",
    }
}

fn diagnostic_code(diagnostic: &Diagnostic) -> String {
    match &diagnostic.code {
        Some(tower_lsp::lsp_types::NumberOrString::String(s)) => s.clone(),
        Some(tower_lsp::lsp_types::NumberOrString::Number(n)) => n.to_string(),
        None => String::new(),
    }
}

/// Totals across every checked file, used by the summary lines.
struct Totals {
    files: usize,
    failures: usize,
    errors: usize,
    warnings: usize,
    other: usize,
}

impl Totals {
    fn from_reports(reports: &[FileReport]) -> Self {
        let mut totals = Totals {
            files: reports.len(),
            failures: 0,
            errors: 0,
            warnings: 0,
            other: 0,
        };
        for report in reports {
            if report.failure.is_some() {
                totals.failures += 1;
            }
            for diag in &report.diagnostics {
                match diag.severity {
                    Some(DiagnosticSeverity::ERROR) => totals.errors += 1,
                    Some(DiagnosticSeverity::WARNING) => totals.warnings += 1,
                    _ => totals.other += 1,
                }
            }
        }
        totals
    }

    fn is_clean(&self) -> bool {
        self.failures == 0 && self.errors == 0 && self.warnings == 0 && self.other == 0
    }
}

fn output_pretty(reports: &[FileReport]) {
    for report in reports {
        if let Some(ref failure) = report.failure {
            println!("\n{} {}", "Diagnostics for".bold(), report.path.underline());
            println!("{}", "─".repeat(60));
            println!("\n  {} {}", "ERROR".red().bold(), failure);
            continue;
        }

        if report.diagnostics.is_empty() {
            println!("\n{} {} - no issues found", "✓".green().bold(), report.path);
            continue;
        }

        println!("\n{} {}", "Diagnostics for".bold(), report.path.underline());
        println!("{}", "─".repeat(60));

        for diag in &report.diagnostics {
            let severity_str = match diag.severity {
                Some(DiagnosticSeverity::ERROR) => "ERROR".red().bold(),
                Some(DiagnosticSeverity::WARNING) => "WARNING".yellow().bold(),
                Some(DiagnosticSeverity::INFORMATION) => "INFO".blue().bold(),
                Some(DiagnosticSeverity::HINT) => "HINT".dimmed().bold(),
                _ => "UNKNOWN".dimmed().bold(),
            };

            let code = diagnostic_code(diag);
            let code_str = if code.is_empty() {
                String::new()
            } else {
                format!("[{}]", code)
            };

            println!(
                "\n  {} {} at line {}:{}",
                severity_str,
                code_str.dimmed(),
                diag.range.start.line + 1,
                diag.range.start.character + 1
            );
            println!("  {}", diag.message);
        }
    }

    // Summary
    let totals = Totals::from_reports(reports);

    let mut parts = Vec::new();
    if totals.errors > 0 {
        parts.push(format!(
            "{} error(s)",
            totals.errors.to_string().red().bold()
        ));
    }
    if totals.warnings > 0 {
        parts.push(format!(
            "{} warning(s)",
            totals.warnings.to_string().yellow().bold()
        ));
    }
    if totals.other > 0 {
        parts.push(format!("{} other(s)", totals.other.to_string().blue()));
    }
    if totals.failures > 0 {
        parts.push(format!(
            "{} file(s) that could not be checked",
            totals.failures.to_string().red().bold()
        ));
    }
    if totals.is_clean() {
        parts.push(format!("{}", "No issues".green()));
    }

    println!("\n{}", "─".repeat(60));
    println!(
        "{}{} across {} file(s)",
        "Summary: ".bold(),
        parts.join(", "),
        totals.files
    );
}

/// Inclusive 1-based end line and column: the LSP end is exclusive 0-based, so
/// the last covered column is `end.character`. A single-line range is widened
/// to cover at least its start column; columns on different lines are not
/// comparable. A multi-line range ending at column 0 of a line really ends at
/// the end of the previous line, whose length is not known here, so the column
/// is omitted.
fn inclusive_end(diag: &Diagnostic) -> (u32, Option<u32>) {
    let range = diag.range;
    if range.start.line == range.end.line {
        (
            range.end.line + 1,
            Some(range.end.character.max(range.start.character + 1)),
        )
    } else if range.end.character == 0 {
        (range.end.line, None)
    } else {
        (range.end.line + 1, Some(range.end.character))
    }
}

fn output_json(reports: &[FileReport]) -> anyhow::Result<()> {
    let totals = Totals::from_reports(reports);
    let output = serde_json::json!({
        "files": reports.iter().map(|report| {
            serde_json::json!({
                "file": report.path.to_string(),
                "error": report.failure,
                "error_code": report.failure_code,
                "diagnostics": report.diagnostics.iter().map(|d| {
                    let (end_line, end_column) = inclusive_end(d);
                    serde_json::json!({
                        "severity": json_severity_label(d),
                        "code": diagnostic_code(d),
                        "line": d.range.start.line + 1,
                        "column": d.range.start.character + 1,
                        "end_line": end_line,
                        "end_column": end_column,
                        "message": d.message.clone(),
                    })
                }).collect::<Vec<_>>(),
            })
        }).collect::<Vec<_>>(),
        "summary": {
            "files": totals.files,
            "failed_files": totals.failures,
            "total": totals.errors + totals.warnings + totals.other,
            "errors": totals.errors,
            "warnings": totals.warnings,
            "other": totals.other,
        }
    });

    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

fn output_compact(reports: &[FileReport]) {
    for report in reports {
        if let Some(ref failure) = report.failure {
            println!(
                "{}:1:1: error: [{}] {}",
                report.path,
                report.failure_code.unwrap_or("check-error"),
                failure.replace('\n', " ")
            );
            continue;
        }

        for diag in &report.diagnostics {
            println!(
                "{}:{}:{}: {}: [{}] {}",
                report.path,
                diag.range.start.line + 1,
                diag.range.start.character + 1,
                severity_label(diag),
                diagnostic_code(diag),
                diag.message.replace('\n', " ")
            );
        }
    }

    let totals = Totals::from_reports(reports);
    if totals.is_clean() {
        println!("OK - no issues found across {} file(s)", totals.files);
    }
}

/// Escape a value for the body of a GitHub Actions workflow command.
///
/// See <https://docs.github.com/actions/reference/workflow-commands-for-github-actions>.
fn escape_workflow_data(value: &str) -> String {
    value
        .replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

/// Escape a value used as a workflow command property, which additionally may
/// not contain the `:` and `,` separators.
fn escape_workflow_property(value: &str) -> String {
    escape_workflow_data(value)
        .replace(':', "%3A")
        .replace(',', "%2C")
}

fn output_github(reports: &[FileReport]) {
    // GitHub silently drops an annotation whose `file=` is not relative to the
    // repository root, so say so once rather than exiting 1 with nothing shown.
    if reports.iter().any(|r| Path::new(&r.path).is_absolute()) {
        eprintln!(
            "{}: some paths are outside the current directory; GitHub will not \
             attach their annotations. Run hydrust from the repository root.",
            "warning".yellow().bold()
        );
    }

    for report in reports {
        let file = escape_workflow_property(&report.path);

        if let Some(ref failure) = report.failure {
            println!(
                "::error file={},line=1,col=1,title=hydrust::{}",
                file,
                escape_workflow_data(failure)
            );
            continue;
        }

        for diag in &report.diagnostics {
            // GitHub only renders error, warning and notice.
            let level = match diag.severity {
                Some(DiagnosticSeverity::ERROR) => "error",
                Some(DiagnosticSeverity::WARNING) => "warning",
                _ => "notice",
            };

            let code = diagnostic_code(diag);
            let title = if code.is_empty() {
                "hydrust".to_string()
            } else {
                format!("hydrust({})", escape_workflow_property(&code))
            };

            let (end_line, end_column) = inclusive_end(diag);
            let end_column = end_column
                .map(|column| format!(",endColumn={column}"))
                .unwrap_or_default();
            println!(
                "::{} file={},line={},col={},endLine={}{},title={}::{}",
                level,
                file,
                diag.range.start.line + 1,
                diag.range.start.character + 1,
                end_line,
                end_column,
                title,
                escape_workflow_data(&diag.message)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp::lsp_types::{Position, Range};

    fn diag(start: (u32, u32), end: (u32, u32)) -> Diagnostic {
        Diagnostic {
            range: Range::new(Position::new(start.0, start.1), Position::new(end.0, end.1)),
            ..Default::default()
        }
    }

    #[test]
    fn inclusive_end_single_line() {
        assert_eq!(inclusive_end(&diag((0, 4), (0, 9))), (1, Some(9)));
        assert_eq!(inclusive_end(&diag((0, 4), (0, 4))), (1, Some(5)));
    }

    #[test]
    fn inclusive_end_multi_line_ignores_start_column() {
        assert_eq!(inclusive_end(&diag((0, 10), (2, 3))), (3, Some(3)));
    }

    #[test]
    fn inclusive_end_multi_line_at_column_zero_is_previous_line() {
        assert_eq!(inclusive_end(&diag((0, 10), (2, 0))), (2, None));
    }
}
