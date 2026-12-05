//! Slateyard CLI executable.

mod cli;
mod commands;
mod context;
mod duration;
mod error;
mod git;
mod guide;
mod output;
mod skill;

use std::ffi::OsString;
use std::io::{self, Write};
use std::process::ExitCode;

use clap::Parser;
use clap::error::ErrorKind;
use slateyard_model::ErrorCode;

use crate::cli::Cli;
use crate::commands::Outcome;
use crate::error::CliError;

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().collect();
    let cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(error) => return report_usage(&error, wants_json(&args)),
    };
    let json = cli.global.json;
    match commands::run(cli) {
        Ok(outcome) => emit(&outcome),
        Err(error) => report(&error, json),
    }
}

/// Whether `--json` was passed, for errors raised before argument parsing finished.
fn wants_json(args: &[OsString]) -> bool {
    args.iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--json")
}

fn emit(outcome: &Outcome) -> ExitCode {
    if outcome.stdout.is_empty() {
        return ExitCode::from(outcome.exit_code);
    }
    let mut stdout = io::stdout().lock();
    match writeln!(stdout, "{}", outcome.stdout).and_then(|()| stdout.flush()) {
        Ok(()) => ExitCode::from(outcome.exit_code),
        // The reader went away, for example `slateyard thread list | head -1`.
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
            ExitCode::from(outcome.exit_code)
        }
        Err(error) => {
            let failure = CliError::new(ErrorCode::Io, format!("cannot write output: {error}"));
            report(&failure, false)
        }
    }
}

/// Print a failure to stderr and return the documented exit code.
fn report(error: &CliError, json: bool) -> ExitCode {
    let text = if json {
        output::error_json(error.api())
    } else {
        output::error_text(error.api())
    };
    // If stderr itself is unwritable there is nowhere left to report that.
    let _ = writeln!(io::stderr().lock(), "{text}");
    ExitCode::from(error.api().code.exit_code())
}

fn report_usage(error: &clap::Error, json: bool) -> ExitCode {
    if matches!(
        error.kind(),
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
    ) {
        // A closed pipe while printing help is not worth reporting.
        let _ = error.print();
        return ExitCode::SUCCESS;
    }
    if json {
        let message = error.render().to_string();
        return report(&CliError::invalid(message.trim()), true);
    }
    let _ = error.print();
    ExitCode::from(ErrorCode::InvalidInput.exit_code())
}
