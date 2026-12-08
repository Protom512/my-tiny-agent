//! Harness CLI. Execution results are JSON on stdout; exit codes describe execution only.

use std::process::ExitCode;

use harness::cli;
use harness::start;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let outcome = match args.first().map(String::as_str) {
        Some("setup") => cli::setup_command(&args[1..]),
        Some("start") => start::command(&args[1..]),
        Some("run") | Some("loop") => cli::run_command(&args[1..]),
        Some("init") => cli::init_command(&args[1..]),
        Some("baseline") => cli::baseline_command(&args[1..]),
        Some("evaluate") => cli::evaluate_command(&args[1..]),
        Some("propose") => cli::propose_command(&args[1..]),
        Some("revise") => cli::revise_command(&args[1..]),
        Some("promote") => cli::promote_command(&args[1..]),
        Some("close") => cli::close_command(&args[1..]),
        Some("status") => cli::status_command(&args[1..]),
        Some("measure") => cli::measure_command(&args[1..]),
        Some("sandbox") => cli::sandbox_command(&args[1..]),
        Some("--help") | Some("-h") | Some("help") => cli::help_command(),
        Some(other) => {
            eprintln!("harness: unknown command {other}");
            Ok(ExitCode::from(2))
        }
        None => cli::usage_command(),
    };
    match outcome {
        Ok(code) => code,
        Err(error) => {
            eprintln!("harness: {error}");
            ExitCode::FAILURE
        }
    }
}
