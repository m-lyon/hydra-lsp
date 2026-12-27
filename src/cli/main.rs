//! The `hydrust` binary.

mod args;
mod check;
mod output;
mod targets;
mod trace;

use std::ffi::OsString;
use std::io::stderr;
use std::process;

use clap::{CommandFactory, FromArgMatches};
use colored::Colorize;
use tracing::{Level, debug, error, info};
use tracing_subscriber::filter::Targets;
use tracing_subscriber::prelude::*;

use hydrust::{WildcardOptions, long_flag};

use crate::args::{CheckSubcommand, Cli, Command, Verbosity, launch, rule_levels};
use crate::check::{Input, run};

/// Whether the command line is `hydrust check call`.
fn is_check_call(arguments: &[OsString]) -> bool {
    arguments.get(1).is_some_and(|argument| argument == "check")
        && arguments.get(2).is_some_and(|argument| argument == "call")
}

/// The command line with Hydra's `-cp`, `-cn` and `-cd` of `hydrust check call` in their
/// long form. clap reads `-cp` as the short flags `-c` and `-p`.
fn with_long_hydra_flags(arguments: Vec<OsString>) -> Vec<OsString> {
    if !is_check_call(&arguments) {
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

/// The first Hydra launch flag given to `hydrust check` with paths, which belongs to
/// `hydrust check call`, and whether a `call` comes before it.
fn launch_flag_of_check(arguments: &[OsString]) -> Option<(String, bool)> {
    if arguments.get(1).is_none_or(|argument| argument != "check") || is_check_call(arguments) {
        return None;
    }
    let mut call_before = false;
    for argument in arguments
        .iter()
        .skip(2)
        .take_while(|argument| *argument != "--")
    {
        let Some(argument) = argument.to_str() else {
            continue;
        };
        call_before |= argument == "call";
        let name = argument.split_once('=').map_or(argument, |(name, _)| name);
        if long_flag(name).is_some()
            || [
                "--config-path",
                "--config-name",
                "--config-dir",
                "--main",
                "--compose",
            ]
            .contains(&name)
        {
            return Some((argument.to_string(), call_before));
        }
    }
    None
}

fn main() {
    let arguments: Vec<OsString> = std::env::args_os().collect();
    exit_on_launch_flag(&arguments);
    let matches = Cli::command().get_matches_from(with_long_hydra_flags(arguments));
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    let (args, input, option_matches) = match &cli.command {
        Command::Check(check) => {
            let check_matches = matches
                .subcommand_matches("check")
                .expect("parsed as the check subcommand");
            match &check.call {
                None => (
                    &check.options,
                    Ok(Input::Paths {
                        paths: check.paths.clone(),
                        wildcards: if check.no_expand {
                            WildcardOptions::Skip
                        } else {
                            WildcardOptions::Expand
                        },
                    }),
                    check_matches,
                ),
                Some(CheckSubcommand::Call(call)) => (
                    &call.options,
                    launch(call).map(Input::Launch),
                    check_matches
                        .subcommand_matches("call")
                        .expect("parsed as the call subcommand"),
                ),
            }
        }
        Command::Server(server) => {
            if !server.ignored.is_empty() {
                // stderr, never stdout: stdout is the LSP transport.
                eprintln!("hydrust: ignoring unrecognised arguments; starting language server");
            }
            hydrust::serve();
            return;
        }
    };

    init_tracing(args.verbosity);
    info!("hydrust starting");
    debug!("Arguments: {:?}", cli.command);

    let rule_levels = rule_levels(option_matches);

    // Run the main logic and handle errors
    match input.and_then(|input| run(args, &input, &rule_levels)) {
        Ok(exit_code) => process::exit(exit_code),
        Err(e) => {
            error!("Fatal error: {}", e);
            eprintln!("{}: {}", "Error".red().bold(), e);
            process::exit(2);
        }
    }
}

/// Exit with a usage error if `arguments` give a Hydra launch flag to `hydrust check`.
fn exit_on_launch_flag(arguments: &[OsString]) {
    match launch_flag_of_check(arguments) {
        Some((_, true)) => {
            eprintln!(
                "{}: write the options of `hydrust check call` after `call`, such as \
                 `hydrust check call --main app:main -w .`",
                "Error".red().bold()
            );
            process::exit(2);
        }
        Some((flag, false)) => {
            eprintln!(
                "{}: `hydrust check` does not take `{flag}`. To check the primary config of a \
                 Hydra launch, use `hydrust check call`. To check files in a launch, use a `run` \
                 directive or a project file",
                "Error".red().bold()
            );
            process::exit(2);
        }
        None => {}
    }
}

/// Write the log to stderr with the given verbosity.
fn init_tracing(verbosity: Verbosity) {
    // salsa logs every query ty
    // runs at info level, so it is only shown at trace.
    let level: Level = verbosity.into();
    let salsa_level = match verbosity {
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
}
