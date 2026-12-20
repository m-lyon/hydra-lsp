//! The command line of `hydrust`: the clap definitions, and their translation into
//! the library's launch and rule severities.

use std::fmt;
use std::path::PathBuf;

use clap::{ArgMatches, Args, Parser, Subcommand, ValueEnum};
use tracing::Level;

use hydrust::{
    ConvertMode, DiagnosticRule, Launch, RuleLevel, RuleSeverities, SearchPathRoot,
    is_override_argument,
};

#[derive(Parser)]
#[command(name = "hydrust")]
#[command(author, version, long_about = None)]
#[command(about = "Diagnostics and language server for Hydra YAML configuration files")]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Subcommand)]
pub(crate) enum Command {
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
pub(crate) struct ServerCommand {
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        hide = true,
        value_name = "IGNORED"
    )]
    pub(crate) ignored: Vec<String>,
}

#[derive(Args)]
pub(crate) struct CheckCommand {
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
    pub(crate) arguments: Vec<String>,

    /// The directory or `pkg://` package of the primary config, as Hydra's `-cp`
    /// (also written `-cp`). A relative directory starts at the current directory.
    #[arg(long, value_name = "PATH", help_heading = "Hydra launch")]
    pub(crate) config_path: Option<String>,

    /// The primary config, as Hydra's `-cn` (also written `-cn`)
    #[arg(long, value_name = "NAME", help_heading = "Hydra launch")]
    pub(crate) config_name: Option<String>,

    /// An extra config search path directory, as Hydra's `-cd` (also written `-cd`)
    #[arg(long, value_name = "DIR", help_heading = "Hydra launch")]
    pub(crate) config_dir: Option<String>,

    /// Read the config path and name from the `@hydra.main` decorator of this
    /// function
    #[arg(long, value_name = "MODULE:FUNCTION", help_heading = "Hydra launch")]
    pub(crate) main: Option<String>,

    /// Working directory for resolving Python modules (defaults to current directory)
    #[arg(short, long)]
    pub(crate) workspace: Option<PathBuf>,

    /// Path to Python interpreter to use for module resolution
    #[arg(short, long)]
    pub(crate) python: Option<PathBuf>,

    /// Verbosity level for logging
    #[arg(short, long, value_enum, default_value = "info")]
    pub(crate) verbosity: Verbosity,

    /// Output format
    #[arg(
        short = 'f',
        long = "output-format",
        value_enum,
        default_value = "pretty"
    )]
    pub(crate) format: OutputFormat,

    /// Show detailed resolution steps for each target (written to stderr, so
    /// it does not corrupt machine-readable output on stdout)
    #[arg(long)]
    pub(crate) trace_resolution: bool,

    /// Report a rule as an error (can be repeated, or a comma-separated list)
    #[arg(long, value_name = "RULE", value_delimiter = ',', value_parser = rule_codes())]
    pub(crate) error: Vec<String>,

    /// Report a rule as a warning (can be repeated, or a comma-separated list)
    #[arg(long, value_name = "RULE", value_delimiter = ',', value_parser = rule_codes())]
    pub(crate) warn: Vec<String>,

    /// Report a rule as information (can be repeated, or a comma-separated list)
    #[arg(long, value_name = "RULE", value_delimiter = ',', value_parser = rule_codes())]
    pub(crate) info: Vec<String>,

    /// Report a rule as a hint (can be repeated, or a comma-separated list)
    #[arg(long, value_name = "RULE", value_delimiter = ',', value_parser = rule_codes())]
    pub(crate) hint: Vec<String>,

    /// Turn a rule off (can be repeated, or a comma-separated list)
    #[arg(long, value_name = "RULE", value_delimiter = ',', value_parser = rule_codes())]
    pub(crate) ignore: Vec<String>,

    /// Turn a rule off; the same as `--ignore`
    #[arg(
        long = "disable-rule",
        value_name = "RULE",
        value_delimiter = ',',
        value_parser = rule_codes()
    )]
    pub(crate) disable_rules: Vec<String>,

    /// Apply a default `_convert_` value. Hydra nodes with an inline `_convert_`, or a
    /// file-wide directive take precedence over this default.
    #[arg(
        long = "default-convert",
        value_name = "MODE",
        default_value = "none",
        value_parser = clap::builder::PossibleValuesParser::new(ConvertMode::variants()),
    )]
    pub(crate) convert: String,

    /// Apply a default `_recursive_` value. Hydra nodes with an inline `_recursive_`,
    /// or a file-wide directive take precedence over this default.
    #[arg(long = "default-recursive", value_name = "BOOL", default_value_t = true, action = clap::ArgAction::Set)]
    pub(crate) recursive: bool,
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
pub(crate) enum Verbosity {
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
pub(crate) enum OutputFormat {
    /// Human-readable pretty output
    Pretty,
    /// JSON output
    Json,
    /// Compact single-line per diagnostic
    Compact,
    /// GitHub Actions workflow commands, rendered as inline annotations
    Github,
}

/// The Hydra launch that the flags and overrides of the command line state, and the
/// paths to check.
pub(crate) fn launch_and_paths(args: &CheckCommand) -> anyhow::Result<(Launch, Vec<PathBuf>)> {
    let mut launch_arguments: Vec<String> = Vec::new();
    let flags = [
        ("--config-path", &args.config_path),
        ("--config-name", &args.config_name),
        ("--config-dir", &args.config_dir),
        ("--main", &args.main),
    ];
    for (flag, value) in flags {
        if let Some(value) = value {
            let value = match flag {
                "--config-path" | "--config-dir" => canonical_directory_flag(value),
                _ => value.clone(),
            };
            launch_arguments.push(flag.to_string());
            launch_arguments.push(value);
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

/// The text of a `-cp` or `-cd` flag, with a directory that exists made canonical.
fn canonical_directory_flag(text: &str) -> String {
    let SearchPathRoot::Directory(directory) = SearchPathRoot::parse(text) else {
        return text.to_string();
    };
    std::fs::canonicalize(directory.as_std_path())
        .ok()
        .filter(|path| path.is_dir())
        .and_then(|path| path.into_os_string().into_string().ok())
        .unwrap_or_else(|| text.to_string())
}

/// Accepts any rule code, and lists them all in the usage error otherwise.
fn rule_codes() -> clap::builder::PossibleValuesParser {
    clap::builder::PossibleValuesParser::new(DiagnosticRule::all_codes().iter().copied())
}

/// The level each rule is set to by `--error`, `--warn`, `--info`, `--hint`,
/// `--ignore` and `--disable-rule`. A rule given more than once takes the level
/// of the flag that comes last on the command line.
pub(crate) fn rule_levels(matches: &ArgMatches) -> RuleSeverities {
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
