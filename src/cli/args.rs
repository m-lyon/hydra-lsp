//! The command line of `hydrust`: the clap definitions, and their translation into
//! the library's launch and rule severities.

use std::ffi::OsStr;
use std::path::PathBuf;

use clap::builder::{PossibleValue, PossibleValuesParser, TypedValueParser};
use clap::error::ErrorKind;
use clap::{ArgGroup, ArgMatches, Args, Parser, Subcommand, ValueEnum};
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

#[derive(Subcommand, Debug)]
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
#[derive(Args, Debug)]
pub(crate) struct ServerCommand {
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        hide = true,
        value_name = "IGNORED"
    )]
    pub(crate) ignored: Vec<String>,
}

/// `hydrust check`: files and directories, in the contexts of their `run` directives
/// and the project file. `hydrust check call` checks one launch instead.
#[derive(Args, Debug)]
#[command(
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true,
    disable_help_subcommand = true
)]
pub(crate) struct CheckCommand {
    #[command(subcommand)]
    pub(crate) call: Option<CheckSubcommand>,

    /// Files or directories to check. Directories are searched recursively for
    /// `.yaml` and `.yml` files, following symlinks, honouring `.gitignore` and
    /// `.ignore` files and skipping hidden files and directories.
    #[arg(required = true, value_name = "PATH")]
    pub(crate) paths: Vec<PathBuf>,

    /// Do not check a file, such as the primary config, once for each config that a
    /// wildcard override of the project file matches, such as `+experiment=*`. Check it
    /// once, without that override.
    #[arg(long)]
    pub(crate) no_expand: bool,

    #[command(flatten)]
    pub(crate) options: CheckOptions,
}

#[derive(Subcommand, Debug)]
pub(crate) enum CheckSubcommand {
    /// Check the primary config of a Hydra launch, given with Hydra's command line flags.
    Call(Box<CallCommand>),
}

/// `hydrust check call`: the primary config of one Hydra launch, as Hydra's command line
/// gives it.
#[derive(Args, Debug)]
#[command(group(ArgGroup::new("entry").required(true)))]
pub(crate) struct CallCommand {
    /// Hydra overrides of the launch, such as `db=mysql` or `+experiment=baseline`
    #[arg(value_name = "OVERRIDE")]
    pub(crate) overrides: Vec<String>,

    /// Overrides the `config_path` of `@hydra.main`: the directory or `pkg://`
    /// package of the primary config. Also written `-cp`, as in Hydra. A relative
    /// directory is resolved from the current directory.
    #[arg(long, value_name = "PATH", help_heading = "Hydra launch")]
    pub(crate) config_path: Option<String>,

    /// Overrides the `config_name` of `@hydra.main`: the primary config. Also
    /// written `-cn`, as in Hydra
    #[arg(long, value_name = "NAME", help_heading = "Hydra launch")]
    pub(crate) config_name: Option<String>,

    /// Adds an additional config directory to the config search path. Also
    /// written `-cd`, as in Hydra. A relative directory is resolved from the current
    /// directory.
    #[arg(long, value_name = "DIR", help_heading = "Hydra launch")]
    pub(crate) config_dir: Option<String>,

    /// Read the config path and name from the `@hydra.main` decorator of this
    /// function
    #[arg(
        long,
        value_name = "MODULE:FUNCTION",
        help_heading = "Hydra launch",
        group = "entry"
    )]
    pub(crate) main: Option<String>,

    /// Read the config path and name from the `compose` call of this function. For a
    /// call outside a function, give only the module
    #[arg(
        long,
        value_name = "MODULE[:FUNCTION]",
        help_heading = "Hydra launch",
        group = "entry"
    )]
    pub(crate) compose: Option<String>,

    #[command(flatten)]
    pub(crate) options: CheckOptions,
}

/// The options that `hydrust check` and `hydrust check call` share.
#[derive(Args, Debug)]
pub(crate) struct CheckOptions {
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

    /// Do not read the configs that Python code stores in `ConfigStore`. This makes the
    /// check faster for a project that does not use it.
    #[arg(long)]
    pub(crate) no_config_store: bool,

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
        value_parser = PossibleValuesParser::new(ConvertMode::NAMES),
    )]
    pub(crate) convert: String,

    /// Apply a default `_recursive_` value. Hydra nodes with an inline `_recursive_`,
    /// or a file-wide directive take precedence over this default.
    #[arg(long = "default-recursive", value_name = "BOOL", default_value_t = true, action = clap::ArgAction::Set)]
    pub(crate) recursive: bool,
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

/// The Hydra launch that the flags and overrides of `hydrust check call` state.
pub(crate) fn launch(args: &CallCommand) -> anyhow::Result<Launch> {
    let mut launch_arguments: Vec<String> = Vec::new();
    let flags = [
        ("--config-path", &args.config_path),
        ("--config-name", &args.config_name),
        ("--config-dir", &args.config_dir),
        ("--main", &args.main),
        ("--compose", &args.compose),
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
    for argument in &args.overrides {
        if !is_override_argument(argument) {
            anyhow::bail!(
                "`{argument}` is not an override: `hydrust check call` checks the primary config of \
                 the launch and takes no paths. To check files, give them to `hydrust check`"
            );
        }
        launch_arguments.push(argument.clone());
    }
    Launch::parse(&launch_arguments).map_err(|error| anyhow::anyhow!("{error}"))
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
fn rule_codes() -> RuleCodeParser {
    RuleCodeParser(PossibleValuesParser::new(
        DiagnosticRule::all_codes().iter().copied(),
    ))
}

/// Names the new code in the error for a renamed rule.
#[derive(Clone)]
struct RuleCodeParser(PossibleValuesParser);

impl TypedValueParser for RuleCodeParser {
    type Value = String;

    fn parse_ref(
        &self,
        command: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &OsStr,
    ) -> Result<String, clap::Error> {
        if value == "unclear-import" {
            let new = DiagnosticRule::NotStaticallyKnown;
            let message = format!("the rule 'unclear-import' is now '{new}'\n");
            return Err(clap::Error::raw(ErrorKind::InvalidValue, message).with_cmd(command));
        }
        self.0.parse_ref(command, arg, value)
    }

    fn possible_values(&self) -> Option<Box<dyn Iterator<Item = PossibleValue> + '_>> {
        self.0.possible_values()
    }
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
