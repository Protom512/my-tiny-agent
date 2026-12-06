//! Execute oracle and gate commands in the disposable work tree.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use harness_core::Result;

use crate::job::{Job, Limits};
use crate::spec::{Network, OracleSpec};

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

pub fn execute_oracle(spec: &OracleSpec, cwd: &Path) -> Result<RawRun> {
    execute(
        &spec.command,
        cwd,
        &spec.env,
        spec.network,
        spec.timeout_sec,
        Limits::default(),
    )
}

fn read_all(mut source: impl Read) -> std::io::Result<Vec<u8>> {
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
