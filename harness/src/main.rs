//! Harness CLI. Execution results are JSON on stdout; exit codes describe execution only.

use std::path::PathBuf;
use std::process::ExitCode;

use harness::measure::{self, Outcome};
use harness::operations;
use harness::spec::Spec;
use harness::report;
use harness_core::blob::BlobStore;

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("harness: {error}");
            ExitCode::from(1)
        }
    }
}

fn run() -> harness_core::Result<ExitCode> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("init") => init(&args[1..]),
        Some("baseline") => baseline(&args[1..]),
        Some("evaluate") => evaluate(&args[1..]),
        Some("propose") => propose(&args[1..]),
        Some("loop") => loop_command(&args[1..]),
        Some("revise") => revise(&args[1..]),
        Some("promote") => promote(&args[1..]),
        Some("close") => close(&args[1..]),
        Some("status") => status(&args[1..]),
        Some("measure") => measure_command(&args[1..]),
        Some("sandbox") => sandbox_command(&args[1..]),
        Some(other) => {
            eprintln!("harness: unknown command {other}");
            Ok(ExitCode::from(2))
        }
        None => {
            eprintln!(
                "usage: harness <init|baseline|evaluate|propose|loop|revise|promote|close|status|measure|sandbox> [options]"
            );
            Ok(ExitCode::from(2))
        }
    }
}

fn init(args: &[String]) -> harness_core::Result<ExitCode> {
    let spec = flag(args, "--spec")?;
    let lab = flag(args, "--lab")?;
    let subject = flag(args, "--subject")?;
    let opened = operations::init(
        &PathBuf::from(spec),
        &PathBuf::from(lab),
        &PathBuf::from(subject),
    )?;
    print_json(&serde_json::json!({
        "generation": opened.generation,
        "base": opened.base,
    }))?;
    Ok(ExitCode::SUCCESS)
}

fn baseline(args: &[String]) -> harness_core::Result<ExitCode> {
    let spec = flag(args, "--spec")?;
    let lab = flag(args, "--lab")?;
    let epoch = operations::baseline(&PathBuf::from(spec), &PathBuf::from(lab))?;
    print_json(&serde_json::json!({ "epoch": epoch }))?;
    Ok(ExitCode::SUCCESS)
}

fn evaluate(args: &[String]) -> harness_core::Result<ExitCode> {
    let spec = flag(args, "--spec")?;
    let lab = flag(args, "--lab")?;
    let commit = optional_flag(args, "--commit");
    let evaluation = operations::evaluate(
        &PathBuf::from(spec),
        &PathBuf::from(lab),
        commit.as_deref(),
    )?;
    print_json(&serde_json::json!({
        "candidate": evaluation.candidate,
        "verdict": evaluation.verdict,
        "reason": evaluation.reason,
        "closed": evaluation.closed,
    }))?;
    Ok(ExitCode::SUCCESS)
}

fn propose(args: &[String]) -> harness_core::Result<ExitCode> {
    let spec = flag(args, "--spec")?;
    let lab = flag(args, "--lab")?;
    let task = optional_flag(args, "--task");
    let proposal = match operations::propose(
        &PathBuf::from(spec),
        &PathBuf::from(lab),
        task.as_deref().map(PathBuf::from).as_deref(),
    ) {
        Ok(proposal) => proposal,
        // A refusal of `propose` is the whole message after `harness: `; it carries no
        // category, and the other failures print as they do for every command.
        Err(error) => {
            eprintln!("harness: {error}");
            return Ok(ExitCode::from(1));
        }
    };
    print_json(&operations::proposal_json(&proposal))?;
    Ok(ExitCode::SUCCESS)
}

/// harness-design.md 8.3 "loop": propose until there is a reason to stop. Exactly one JSON
/// object on stdout at the end; the exit status says how it stopped.
fn loop_command(args: &[String]) -> harness_core::Result<ExitCode> {
    let spec = flag(args, "--spec")?;
    let lab = flag(args, "--lab")?;
    // The options are checked before the `--task` file (harness-design.md 8.3): a `--runs`
    // or `--wait` value that is missing or not accepted is a usage error even when `--task`
    // is missing too.
    let (runs, wait) =
        match (optional_count(args, "--runs", 1), optional_count(args, "--wait", 0)) {
            (Ok(runs), Ok(wait)) => (runs, wait),
            (Err(message), _) | (_, Err(message)) => {
                eprintln!("harness: {message}");
                return Ok(ExitCode::from(2));
            }
        };
    // The task is needed before anything runs, closed generation or not.
    let task = flag(args, "--task")?;
    let outcome = match operations::loop_propose(
        &PathBuf::from(&spec),
        &PathBuf::from(&lab),
        &PathBuf::from(&task),
        runs.map(|count| count as usize),
        wait.unwrap_or(0),
    ) {
        Ok(outcome) => outcome,
        // A failure is not a stop: the loop ends at once with nothing on stdout.
        Err(error) => {
            eprintln!("harness: {error}");
            return Ok(ExitCode::from(1));
        }
    };
    let stopped = match outcome.stopped {
        harness::rules::LoopStop::Closed => "closed",
        harness::rules::LoopStop::Runs => "runs",
        harness::rules::LoopStop::Refusals => "refusals",
    };
    print_json(&serde_json::json!({
        "generation": outcome.generation,
        "stopped": stopped,
        "runs": outcome.runs,
        "results": outcome.results,
        "closed": outcome.closed,
        "status": report::report(&PathBuf::from(lab))?,
    }))?;
    Ok(match outcome.stopped {
        harness::rules::LoopStop::Refusals => ExitCode::from(2),
        _ => ExitCode::SUCCESS,
    })
}

fn revise(args: &[String]) -> harness_core::Result<ExitCode> {
    let spec = flag(args, "--spec")?;
    let lab = flag(args, "--lab")?;
    let commit = optional_flag(args, "--commit");
    let revises = optional_flag(args, "--revises");
    let evaluation = operations::revise(
        &PathBuf::from(spec),
        &PathBuf::from(lab),
        commit.as_deref(),
        revises.as_deref(),
    )?;
    print_json(&serde_json::json!({
        "candidate": evaluation.candidate,
        "verdict": evaluation.verdict,
        "reason": evaluation.reason,
        "closed": evaluation.closed,
    }))?;
    Ok(ExitCode::SUCCESS)
}

fn promote(args: &[String]) -> harness_core::Result<ExitCode> {
    let spec = flag(args, "--spec")?;
    let lab = flag(args, "--lab")?;
    let subject = flag(args, "--subject")?;
    let commit = operations::promote(
        &PathBuf::from(spec),
        &PathBuf::from(lab),
        &PathBuf::from(subject),
        has(args, "--approve"),
    )?;
    print_json(&serde_json::json!({ "subjectCommit": commit }))?;
    Ok(ExitCode::SUCCESS)
}

fn close(args: &[String]) -> harness_core::Result<ExitCode> {
    let lab = flag(args, "--lab")?;
    let closed = operations::close_generation(&PathBuf::from(lab))?;
    print_json(&serde_json::json!({
        "generation": closed.generation,
        "reason": closed.reason,
        "archive": closed.archive,
    }))?;
    Ok(ExitCode::SUCCESS)
}

fn status(args: &[String]) -> harness_core::Result<ExitCode> {
    let lab = flag(args, "--lab")?;
    print_json(&report::report(&PathBuf::from(lab))?)?;
    Ok(ExitCode::SUCCESS)
}

fn measure_command(args: &[String]) -> harness_core::Result<ExitCode> {
    let spec_path = flag(args, "--spec")?;
    let work = flag(args, "--work")?;
    let lab = flag(args, "--lab")?;

    let (spec, spec_hash) = Spec::load(&PathBuf::from(&spec_path))?;
    let blobs = BlobStore::new(PathBuf::from(&lab).join("blobs"));

    let envelope = match measure::measure(&spec, &PathBuf::from(&work), &blobs)? {
        Outcome::Measured(measurement) => serde_json::json!({
            "outcome": "measured",
            "specHash": spec_hash,
            "metrics": measurement.result.metrics,
            "gate": measurement.result.gate,
            "timing": measurement.result.timing,
            "evidence": {
                "oracleStdout": measurement.evidence.oracle_stdout,
                "oracleStderr": measurement.evidence.oracle_stderr,
                "gateStdout": measurement.evidence.gate_stdout,
                "gateStderr": measurement.evidence.gate_stderr,
                "durationMs": measurement.evidence.duration_ms
            }
        }),
        Outcome::Crash { reason, evidence } => serde_json::json!({
            "outcome": "crash",
            "specHash": spec_hash,
            "reason": reason,
            "evidence": {
                "oracleStdout": evidence.oracle_stdout,
                "oracleStderr": evidence.oracle_stderr,
                "gateStdout": evidence.gate_stdout,
                "gateStderr": evidence.gate_stderr,
                "durationMs": evidence.duration_ms
            }
        }),
        Outcome::Invalid { reason, evidence } => serde_json::json!({
            "outcome": "invalid",
            "specHash": spec_hash,
            "reason": reason,
            "evidence": {
                "oracleStdout": evidence.oracle_stdout,
                "oracleStderr": evidence.oracle_stderr,
                "gateStdout": evidence.gate_stdout,
                "gateStderr": evidence.gate_stderr,
                "durationMs": evidence.duration_ms
            }
        }),
    };

    print_json(&envelope)?;
    Ok(match envelope["outcome"].as_str() {
        Some("measured") => ExitCode::SUCCESS,
        Some("crash") => ExitCode::from(3),
        _ => ExitCode::from(4),
    })
}

fn sandbox_command(args: &[String]) -> harness_core::Result<ExitCode> {
    match args.first().map(String::as_str) {
        Some("setup") => harness::sandbox::setup_cli(&args[1..])?,
        Some("teardown") => harness::sandbox::teardown_cli(&args[1..])?,
        Some("status") => print_json(&harness::sandbox::status_json()?)?,
        Some("exec") => {
            let mut rest = args[1..].to_vec();
            let mut argv: Vec<String> = Vec::new();
            if let Some(position) = rest.iter().position(|arg| arg == "--") {
                argv = rest.split_off(position + 1);
                rest.truncate(position);
            }
            let mut work = None;
            let mut timeout_sec = 30u64;
            let mut index = 0;
            while index < rest.len() {
                match rest[index].as_str() {
                    "--work" => {
                        work = Some(PathBuf::from(flag_option(&rest, &mut index)?));
                    }
                    "--timeout" => {
                        timeout_sec = flag_option(&rest, &mut index)?.parse().map_err(|_| {
                            harness_core::Error::Runner("--timeout needs a number of seconds".into())
                        })?;
                    }
                    other => {
                        return Err(harness_core::Error::Runner(format!(
                            "unknown sandbox exec option {other}"
                        )));
                    }
                }
            }
            let work = work.ok_or_else(|| {
                harness_core::Error::Runner("sandbox exec needs --work <dir>".into())
            })?;
            if argv.is_empty() {
                return Err(harness_core::Error::Runner(
                    "sandbox exec needs `-- <argv>`".into(),
                ));
            }
            let run = harness::sandbox::exec(&work, &argv, timeout_sec)?;
            print_json(&serde_json::json!({
                "exitCode": run.exit_code,
                "timedOut": run.timed_out,
                "durationMs": run.duration_ms,
                "stdout": String::from_utf8_lossy(&run.stdout),
                "stderr": String::from_utf8_lossy(&run.stderr),
            }))?;
        }
        _ => {
            eprintln!("usage: harness sandbox <setup|teardown|status|exec>");
            return Ok(ExitCode::from(2));
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn flag_option(args: &[String], index: &mut usize) -> harness_core::Result<String> {
    let name = &args[*index];
    *index += 1;
    let value = args
        .get(*index)
        .cloned()
        .ok_or_else(|| harness_core::Error::Runner(format!("missing value for {name}")));
    *index += 1;
    value
}

fn print_json(value: &impl serde::Serialize) -> harness_core::Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn flag(args: &[String], name: &str) -> harness_core::Result<String> {
    optional_flag(args, name).ok_or_else(|| harness_core::Error::Runner(format!("missing {name}")))
}

fn optional_flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == name)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

fn has(args: &[String], name: &str) -> bool {
    args.iter().any(|arg| arg == name)
}

/// A whole-number option (`--runs` at least 1, `--wait` at least 0 seconds). A value the
/// option does not accept — including no value at all — is a usage error: the message
/// names the option. An option that is absent means no limit, so `None`.
fn optional_count(
    args: &[String],
    name: &str,
    minimum: u64,
) -> Result<Option<u64>, String> {
    // `optional_flag` reads an option without a value as absent; look the position up to
    // tell the two apart, because only an absent option is no limit.
    let index = match args.iter().position(|arg| arg == name) {
        Some(index) => index,
        None => return Ok(None),
    };
    let count = args
        .get(index + 1)
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|&count| count >= minimum);
    match count {
        Some(count) => Ok(Some(count)),
        None => Err(format!("{name} needs a whole number of {minimum} or more")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| arg.to_string()).collect()
    }

    /// `--runs` or `--wait` given without a value is a usage error naming the option
    /// (exit 2), not a missing option.
    #[test]
    fn loop_usage_error_for_an_option_without_a_value() {
        for (option, minimum) in [("--runs", 1u64), ("--wait", 0)] {
            let message = optional_count(&args(&[option]), option, minimum).unwrap_err();
            assert!(message.contains(option), "{message}");
        }

        // At the command the loop stops at once with exit 2, nothing on stdout.
        for option in ["--runs", "--wait"] {
            let code = loop_command(&args(&[
                "--spec", "s.json", "--lab", "lab", "--task", "t.md", option,
            ]))
            .unwrap();
            assert_eq!(code, ExitCode::from(2));
        }
    }

    /// The options are checked before `--task`: an invalid value is a usage error even when
    /// `--task` is missing too, and a missing `--task` alone is still a failure naming it.
    #[test]
    fn loop_checks_its_options_before_the_task() {
        // `--runs 0` without `--task`: the wrong value is the usage error.
        let code =
            loop_command(&args(&["--spec", "s.json", "--lab", "lab", "--runs", "0"]))
                .unwrap();
        assert_eq!(code, ExitCode::from(2));

        // Without `--task` but with the options accepted: a failure naming `--task`.
        let error = loop_command(&args(&["--spec", "s.json", "--lab", "lab"]))
            .unwrap_err()
            .to_string();
        assert!(error.contains("--task"), "{error}");
    }
}
