//! Execute oracle and gate commands in the disposable work tree.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use harness_core::Result;

use crate::job::{Job, Limits};
use crate::spec::Network;

/// Environment that survives the allowlist. Discovery and toolchain variables only.
const BASE_ENV: &[&str] = &[
    "PATH",
    "PATHEXT",
    "SystemRoot",
    "SYSTEMROOT",
    "WINDIR",
    "TEMP",
    "TMP",
    "COMSPEC",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    // Where Windows keeps programs and their data. rustc finds the MSVC linker through these;
    // without them it took Git's coreutils `link.exe` from PATH and every link failed.
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
];

pub struct RawRun {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub duration_ms: u64,
}

/// Spawn `argv` without a shell, with an allowlisted environment, and enforce a wall-clock limit.
pub fn execute(
    argv: &[String],
    cwd: &Path,
    extra_env: &BTreeMap<String, String>,
    network: Network,
    timeout_sec: u64,
    limits: Limits,
) -> Result<RawRun> {
    if network == Network::Enforced {
        return crate::sandbox::run(argv, cwd, extra_env, timeout_sec, limits);
    }

    let (program, args) = argv
        .split_first()
        .ok_or_else(|| harness_core::Error::Runner("empty command".into()))?;

    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear();
    for name in BASE_ENV {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command.envs(extra_env);
    if network == Network::Offline {
        for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"] {
            command.env(name, "http://127.0.0.1:9");
        }
        command.env("NO_PROXY", "");
        command.env("no_proxy", "");
    }

    let started = Instant::now();
    let job = Job::create(limits)?;
    let mut child = job.spawn(&mut command)?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| harness_core::Error::Runner("stdout pipe missing".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| harness_core::Error::Runner("stderr pipe missing".into()))?;
    let stdout_reader = thread::spawn(move || read_all(stdout));
    let stderr_reader = thread::spawn(move || read_all(stderr));

    let deadline = started + Duration::from_secs(timeout_sec);
    let mut timed_out = false;
    let exit_code = loop {
        if let Some(status) = child.try_wait()? {
            break status.code();
        }
        if Instant::now() >= deadline {
            job.terminate();
            child.wait()?;
            timed_out = true;
            break None;
        }
        thread::sleep(Duration::from_millis(20));
    };

    let stdout = stdout_reader
        .join()
        .map_err(|_| harness_core::Error::Runner("stdout reader panicked".into()))??;
    let stderr = stderr_reader
        .join()
        .map_err(|_| harness_core::Error::Runner("stderr reader panicked".into()))??;

    Ok(RawRun {
        exit_code,
        timed_out,
        stdout,
        stderr,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

/// One oracle or gate run plus the result file it wrote.
pub struct EntryRun {
    pub run: RawRun,
    /// Bytes the entry wrote to `LAB_RESULT_FILE`. None when it wrote nothing.
    pub result: Option<Vec<u8>>,
}

/// Environment variable naming the file an entry writes its result JSON to (harness-design.md 8.4).
pub const RESULT_FILE_ENV: &str = "LAB_RESULT_FILE";

/// Run one entry under the result-file contract: the result is the JSON written to `LAB_RESULT_FILE`.
/// stdout and stderr are evidence only. A leftover file is removed before and after the run, so a
/// missing file always means this run wrote nothing.
pub fn run_entry(
    argv: &[String],
    env: &BTreeMap<String, String>,
    network: Network,
    timeout_sec: u64,
    cwd: &Path,
    result_file: &Path,
) -> Result<EntryRun> {
    remove_if_present(result_file)?;
    let mut env = env.clone();
    env.insert(RESULT_FILE_ENV.into(), result_file.to_string_lossy().into_owned());
    let run = execute(argv, cwd, &env, network, timeout_sec, Limits::default())?;
    let result = std::fs::read(result_file).ok();
    remove_if_present(result_file)?;
    Ok(EntryRun { run, result })
}

fn remove_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn read_all(mut source: impl Read) -> std::io::Result<Vec<u8>> {
    let mut buffer = Vec::new();
    source.read_to_end(&mut buffer)?;
    Ok(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_stdout_and_exit_code() {
        let argv = vec!["cmd".into(), "/C".into(), "echo hello".into()];
        let run = execute(&argv, Path::new("."), &BTreeMap::new(), Network::Offline, 10, Limits::default()).unwrap();
        assert_eq!(run.exit_code, Some(0));
        assert!(!run.timed_out);
        assert_eq!(run.stdout, b"hello\r\n");
    }

    #[test]
    fn base_env_carries_program_locations() {
        for name in ["ProgramData", "ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
            assert!(BASE_ENV.contains(&name), "BASE_ENV lacks {name}");
        }
    }

    #[test]
    fn kills_on_timeout() {
        let argv = vec![
            "cmd".into(),
            "/C".into(),
            "ping -n 30 127.0.0.1 > nul".into(),
        ];
        let run = execute(&argv, Path::new("."), &BTreeMap::new(), Network::Offline, 1, Limits::default()).unwrap();
        assert!(run.timed_out);
        assert_eq!(run.exit_code, None);
    }
}
