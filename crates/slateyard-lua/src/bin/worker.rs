//! `slateyard-lua-worker`: confined subprocess that runs one Lua script.
//!
//! The supervisor sends one [`WorkerInit`](slateyard_lua::WorkerInit) line on stdin, answers
//! snapshot queries on stdin, and reads the final plan from stdout. The worker confines
//! itself before reading any script source.

use std::process::ExitCode;

fn main() -> ExitCode {
    slateyard_lua::worker::worker_main()
}
