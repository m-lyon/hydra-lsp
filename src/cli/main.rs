//! The `hydrust` binary: `hydrust check` and `hydrust server`.
//!
//! `check` parses Hydra YAML files and outputs diagnostics to help debug
//! issues with `_target_` resolution and parameter validation. `server` runs
//! the same analysis as a language server (`backend/server.rs`).

mod args;
mod check;
mod output;
mod targets;

use std::ffi::OsString;
use std::io::stderr;
use std::process;

use clap::{CommandFactory, FromArgMatches};
use colored::Colorize;
use tracing::{Level, debug, error, info};
use tracing_subscriber::filter::Targets;
use tracing_subscriber::prelude::*;

use hydrust::long_flag;

use crate::args::{Cli, Command, Verbosity, rule_levels};
use crate::check::run;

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
