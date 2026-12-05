//! Slateyard daemon executable.

use std::process::ExitCode;

fn main() -> ExitCode {
    let _args: usize = std::env::args_os().len();
    ExitCode::SUCCESS
}
