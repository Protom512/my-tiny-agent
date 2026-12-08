//! Windows `enforced` network containment (harness-design.md 8.4).
//!
//! A dedicated local Windows user (`TinySandboxOffline`) whose outbound traffic is
//! denied by persistent Windows Filtering Platform (WFP) filters conditioned on the user
//! SID, combined with ACL scoping (lab read-only, work modifiable) and execution via
//! `CreateProcessWithLogonW`. One-time setup requires elevation; runs do not.
//!
//! Known limits (also recorded in the design doc): the sandbox user can still *read*
//! anything a normal user can read (`.env` included); traffic that bypasses the ALE
//! layers is not filtered; the Secondary Logon service must be enabled at run time.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::NetworkManagement::NetManagement::{
    NetUserAdd, NetUserDel, NetUserSetInfo, USER_INFO_1, USER_INFO_1003,
};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::Cryptography::{CryptProtectData, CryptUnprotectData, CRYPT_INTEGER_BLOB};
use windows_sys::Win32::Security::{
    GetTokenInformation, LookupAccountNameW, TokenElevation, SID_NAME_USE, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessWithLogonW, GetCurrentProcess, GetExitCodeProcess, OpenProcessToken, WaitForSingleObject,
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, INFINITE, PROCESS_INFORMATION,
    STARTUPINFOW,
};
use windows_sys::Win32::UI::Shell::{
    GetProfilesDirectoryW, ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
};

use harness_core::{Error, Result};

use crate::job::{Job, Limits};
use crate::oracle::RawRun;

/// Local account the oracle runs as when the spec demands enforced containment.
// Windows local account names are limited to 20 characters (NetUserAdd rejects
// longer names with NERR_BadUsername), so the user name stays short.
pub const SANDBOX_USER: &str = "TinySandboxOffline";
const CRED_SCHEMA_VERSION: u32 = 1;
const SANDBOX_RULE_NAME: &str = "tiny-agent-sandbox-out-block";

// NERR codes (lmerr.h) returned by the Net* APIs; not exported by windows-sys.
const NERR_USER_NOT_FOUND: u32 = 2221;
// User account flags (lmaccess.h).
const UF_SCRIPT: u32 = 0x0001;
const UF_PASSWD_CANT_CHANGE: u32 = 0x0040;
const UF_NORMAL_ACCOUNT: u32 = 0x0200;
const UF_DONT_EXPIRE_PASSWD: u32 = 0x1_0000;
const USER_PRIV_USER: u32 = 1;

/// DPAPI-protected setup result, stored under %LOCALAPPDATA%\tiny-agent-harness.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Credential {
    schema_version: u32,
    user: String,
    /// String form (S-1-5-…) of the user's SID; scopes the firewall rule.
    sid: String,
    password_hex: String,
}

// ---------------------------------------------------------------------------
// CLI entry points
// ---------------------------------------------------------------------------

/// `harness sandbox setup`: create/update the sandbox user and the WFP filters.
/// Elevates itself (UAC) when not already running as administrator.
pub fn setup_cli(rest: &[String]) -> Result<()> {
    if is_elevated() {
        let outcome = setup_elevated();
        write_result_log(rest, &outcome);
        outcome?;
        println!(
            "sandbox user {SANDBOX_USER} is ready; outbound traffic is blocked by a Windows Firewall rule scoped to the user"
        );
        Ok(())
    } else {
        let (code, report) = elevate(&["sandbox", "setup"])?;
        print_report(&report);
        std::process::exit(code);
    }
}

pub fn ensure() -> Result<()> {
    if ready() {
        return Ok(());
    }
    if is_elevated() {
        return setup_elevated();
    }
    let (code, report) = elevate(&["sandbox", "setup"])?;
    print_report(&report);
    if code != 0 {
        return Err(Error::Runner("sandbox setup failed".into()));
    }
    Ok(())
}
fn ready() -> bool {
    match status_json() {
        Ok(state) => {
            state["credentialFile"].as_bool().unwrap_or(false)
                && state["firewallRule"]["present"].as_bool().unwrap_or(false)
        }
        Err(_) => false,
    }
}
pub fn network_state() -> &'static str {
    if ready() { "enforced" } else { "unavailable" }
}

/// `harness sandbox teardown`: remove the firewall rule, the user, and the credential file.
pub fn teardown_cli(rest: &[String]) -> Result<()> {
    if !is_elevated() {
        let (code, report) = elevate(&["sandbox", "teardown"])?;
        print_report(&report);
        std::process::exit(code);
    }
    let outcome = teardown_elevated();
    write_result_log(rest, &outcome);
    outcome?;
    println!("sandbox user {SANDBOX_USER} and its firewall rule are removed");
    Ok(())
}

fn teardown_elevated() -> Result<()> {
    // Removing an absent rule is fine — teardown only guarantees the end state.
    let (code, output) = run_powershell(&format!(
        "Remove-NetFirewallRule -Name '{SANDBOX_RULE_NAME}' -ErrorAction SilentlyContinue"
    ));
    if code != 0 {
        eprintln!("harness: warning: removing the firewall rule failed: {output}");
    }

    let name = to_wide(SANDBOX_USER);
    let rc = unsafe { NetUserDel(std::ptr::null(), name.as_ptr()) };
    if rc != 0 && rc != NERR_USER_NOT_FOUND {
        return Err(Error::Runner(format!("NetUserDel failed with NERR {rc}")));
    }
    match cred_path() {
        Ok(path) => {
            let _ = std::fs::remove_file(path);
        }
        Err(error) => eprintln!("harness: warning: could not locate the credential file ({error})"),
    }
    Ok(())
}

/// `harness sandbox status`: JSON snapshot of elevation, credential, and rule state.
pub fn status_json() -> Result<serde_json::Value> {
    let credential = load_credential().ok();
    let mut value = serde_json::json!({
        "user": SANDBOX_USER,
        "elevated": is_elevated(),
        "credentialFile": credential.is_some(),
    });
    if let Some(credential) = credential {
        match rule_exists() {
            Ok(present) => {
                value["firewallRule"] = serde_json::json!({
                    "name": SANDBOX_RULE_NAME,
                    "sid": credential.sid,
                    "present": present,
                });
            }
            Err(error) => {
                value["ruleError"] = serde_json::json!(error.to_string());
            }
        }
    }
    Ok(value)
}

/// `harness sandbox exec`: run argv as the sandbox user for manual verification
/// (grants the sandbox user Modify on the work dir, no rule check). Use
/// `curl https://example.com` to see the block and `cmd /C echo ok` to see
/// normal execution.
pub fn exec(work: &Path, argv: &[String], timeout_sec: u64) -> Result<RawRun> {
    let credential = load_credential()?;
    let password = unprotect_from_hex(&credential.password_hex)?;
    // The child writes its stdout/stderr redirect files into the work dir.
    icacls_grant(work, "(OI)(CI)M")?;
    let profile = profile_dir()?;
    let env = environment_map(&profile, &BTreeMap::new());
    let block = environment_block(&env);
    let spawned = spawn_as_user(&password, argv, work, &block, timeout_sec, Limits::default())?;
    Ok(RawRun {
        exit_code: spawned.exit_code,
        timed_out: spawned.timed_out,
        stdout: spawned.stdout,
        stderr: spawned.stderr,
        duration_ms: spawned.duration_ms,
    })
}

/// Run the oracle command as the sandbox user with enforced containment.
pub fn run(
    argv: &[String],
    cwd: &Path,
    extra_env: &BTreeMap<String, String>,
    timeout_sec: u64,
    limits: Limits,
) -> Result<RawRun> {
    let credential = load_credential()?;
    let password = unprotect_from_hex(&credential.password_hex)?;
    if credential.user != SANDBOX_USER {
        return Err(Error::Schema(format!(
            "credential is for user {} but this build expects {SANDBOX_USER}",
            credential.user
        )));
    }
    match rule_exists() {
        Ok(true) => {}
        Ok(false) => {
            return Err(Error::Runner(format!(
                "firewall rule {SANDBOX_RULE_NAME} is missing; re-run `harness sandbox setup` from an elevated shell"
            )));
        }
        Err(error) => {
            eprintln!("harness: warning: could not verify the firewall rule ({error}); continuing as {SANDBOX_USER}");
        }
    }
    // The work tree is <lab>/work, so its parent is the lab root the worker may read.
    let lab_root = cwd
        .parent()
        .ok_or_else(|| Error::Runner(format!("work tree {} has no parent lab", cwd.display())))?;
    grant_acls(lab_root, cwd)?;
    let profile = profile_dir()?;
    let env = environment_map(&profile, extra_env);
    let block = environment_block(&env);
    let spawned = spawn_as_user(&password, argv, cwd, &block, timeout_sec, limits)?;
    Ok(RawRun {
        exit_code: spawned.exit_code,
        timed_out: spawned.timed_out,
        stdout: spawned.stdout,
        stderr: spawned.stderr,
        duration_ms: spawned.duration_ms,
    })
}

// ---------------------------------------------------------------------------
// Setup
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Setup
// ---------------------------------------------------------------------------

fn setup_elevated() -> Result<()> {
    let password = random_password();
    let password_wide = to_wide(&password);
    ensure_user(&password_wide)?;
    let sid = sid_string(SANDBOX_USER)?;
    add_firewall_rule(&sid)?;
    save_credential(&Credential {
        schema_version: CRED_SCHEMA_VERSION,
        user: SANDBOX_USER.into(),
        sid,
        password_hex: protect_to_hex(&password)?,
    })
}

/// Run powershell.exe with -NoProfile and capture (exit code, combined output).
fn run_powershell(script: &str) -> (i32, String) {
    use std::os::windows::process::CommandExt;
    let output = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", script])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    match output {
        Ok(output) => {
            let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&output.stderr));
            (output.status.code().unwrap_or(-1), text.trim().to_string())
        }
        Err(error) => (-1, format!("could not start powershell ({error})")),
    }
}

/// Create the persistent outbound-block rule scoped to the sandbox user's SID.
///
/// Windows Firewall rules carry a per-user SDDL condition (`-LocalUser`), which
/// blocks every outbound flow from any process running under that user —
/// children included — for as long as the rule exists. We go through the
/// NetSecurity PowerShell module because the per-user condition is not exposed
/// by the classic INetFwRule COM API, and raw WFP would need the user's
/// TOKEN_ACCESS_INFORMATION blob marshalled by hand (the engine rejects plain
/// SIDs at the ALE layers with FWP_E_TYPE_MISMATCH).
fn add_firewall_rule(sid: &str) -> Result<()> {
    let script = format!(
        "New-NetFirewallRule -Name '{SANDBOX_RULE_NAME}' -DisplayName '{SANDBOX_RULE_NAME}' \
        -Direction Outbound -Action Block -Profile Any -Enabled True \
        -LocalUser 'D:(A;;CC;;;{sid})' | Out-Null"
    );
    let (code, output) = run_powershell(&script);
    if code != 0 {
        return Err(Error::Runner(format!("New-NetFirewallRule failed: {output}")));
    }
    Ok(())
}

/// Read-only check that the block rule still exists (works without elevation).
fn rule_exists() -> Result<bool> {
    let script = format!(
        "if (Get-NetFirewallRule -Name '{SANDBOX_RULE_NAME}' -ErrorAction SilentlyContinue) \
        {{ 'present' }} else {{ 'missing'; exit 1 }}"
    );
    let (code, output) = run_powershell(&script);
    match code {
        0 => Ok(true),
        1 => Ok(false),
        _ => Err(Error::Runner(format!("could not query the firewall rule: {output}"))),
    }
}

/// Create the sandbox user or refresh its password if it already exists.
fn ensure_user(password_wide: &[u16]) -> Result<()> {
    let name = to_wide(SANDBOX_USER);
    let info = USER_INFO_1003 { usri1003_password: password_wide.as_ptr() as *mut u16 };
    let rc = unsafe {
        NetUserSetInfo(
            std::ptr::null(),
            name.as_ptr(),
            1003,
            &info as *const _ as *const u8,
            std::ptr::null_mut(),
        )
    };
    if rc == 0 {
        return Ok(());
    }
    if rc != NERR_USER_NOT_FOUND {
        return Err(Error::Runner(format!("NetUserSetInfo failed with NERR {rc}")));
    }
    let info = USER_INFO_1 {
        usri1_name: name.as_ptr() as *mut u16,
        usri1_password: password_wide.as_ptr() as *mut u16,
        usri1_password_age: 0,
        usri1_priv: USER_PRIV_USER,
        usri1_home_dir: std::ptr::null_mut(),
        usri1_comment: std::ptr::null_mut(),
        usri1_flags: UF_SCRIPT | UF_PASSWD_CANT_CHANGE | UF_NORMAL_ACCOUNT | UF_DONT_EXPIRE_PASSWD,
        usri1_script_path: std::ptr::null_mut(),
    };
    let rc = unsafe { NetUserAdd(std::ptr::null(), 1, &info as *const _ as *const u8, std::ptr::null_mut()) };
    if rc != 0 {
        return Err(Error::Runner(format!("NetUserAdd failed with NERR {rc}")));
    }
    Ok(())
}

/// The sandbox user's SID in string form (S-1-5-...). Fails when the user does
/// not exist yet, which surfaces as a clear setup error.
fn sid_string(name: &str) -> Result<String> {
    let name_wide = to_wide(name);
    let mut domain = [0u16; 256];
    let mut domain_size = domain.len() as u32;
    let mut use_type: SID_NAME_USE = 0;
    let mut sid_size = 0u32;
    // Two-call pattern: the first call only reports the needed SID size.
    let _ = unsafe {
        LookupAccountNameW(
            std::ptr::null(),
            name_wide.as_ptr(),
            std::ptr::null_mut(),
            &mut sid_size,
            domain.as_mut_ptr(),
            &mut domain_size,
            &mut use_type,
        )
    };
    if sid_size == 0 {
        return Err(Error::Runner(format!("local user {name} does not exist (LookupAccountNameW failed)")));
    }
    let mut sid = vec![0u8; sid_size as usize];
    let ok = unsafe {
        LookupAccountNameW(
            std::ptr::null(),
            name_wide.as_ptr(),
            sid.as_mut_ptr() as *mut std::ffi::c_void,
            &mut sid_size,
            domain.as_mut_ptr(),
            &mut domain_size,
            &mut use_type,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut string_ptr: *mut u16 = std::ptr::null_mut();
    let converted = unsafe { ConvertSidToStringSidW(sid.as_ptr() as *mut std::ffi::c_void, &mut string_ptr) };
    if converted == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let length = unsafe {
        let mut length = 0usize;
        while *string_ptr.add(length) != 0 {
            length += 1;
        }
        length
    };
    let string = unsafe { std::slice::from_raw_parts(string_ptr, length) };
    let string = String::from_utf16_lossy(string);
    unsafe { LocalFree(string_ptr as _) };
    Ok(string)
}

// ---------------------------------------------------------------------------
// Execution as the sandbox user
// ---------------------------------------------------------------------------

struct SpawnedRun {
    exit_code: Option<i32>,
    timed_out: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    duration_ms: u64,
}

fn spawn_as_user(
    password: &str,
    argv: &[String],
    cwd: &Path,
    env_block: &[u16],
    timeout_sec: u64,
    limits: Limits,
) -> Result<SpawnedRun> {
    if argv.is_empty() {
        return Err(Error::Runner("empty command".into()));
    }
    let started = Instant::now();
    // CreateProcessWithLogonW goes through the Secondary Logon service, which
    // cannot use the caller's stdio handles (STARTF_USESTDHANDLES fails with
    // ERROR_INVALID_HANDLE / ERROR_ACCESS_DENIED). Redirect through files from
    // inside the child with `cmd /C` instead, then read those files back.
    let stdout_path = cwd.join(".harness-stdout");
    let stderr_path = cwd.join(".harness-stderr");
    let cmdline = cmd_redirect_command_line(argv, &stdout_path, &stderr_path);
    let mut cmdline_wide = to_wide(&cmdline);
    let cwd_wide = to_wide(&cwd.to_string_lossy());

    let user = to_wide(SANDBOX_USER);
    let domain = to_wide(".");
    let password_wide = to_wide(password);

    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut process: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // dwLogonFlags 0: interactive logon without a profile load.
    let created = unsafe {
        CreateProcessWithLogonW(
            user.as_ptr(),
            domain.as_ptr(),
            password_wide.as_ptr(),
            0,
            std::ptr::null(),
            cmdline_wide.as_mut_ptr(),
            CREATE_SUSPENDED | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            env_block.as_ptr() as *const std::ffi::c_void,
            cwd_wide.as_ptr(),
            &startup,
            &mut process,
        )
    };
    if created == 0 {
        let error = std::io::Error::last_os_error();
        let _ = std::fs::remove_file(&stdout_path);
        let _ = std::fs::remove_file(&stderr_path);
        return Err(error.into());
    }

    // Cap and kill the whole tree exactly like the direct path does.
    let job = Job::create(limits)?;
    if let Err(error) = job.adopt(process.hProcess) {
        unsafe {
            CloseHandle(process.hProcess);
            CloseHandle(process.hThread);
        }
        let _ = std::fs::remove_file(&stdout_path);
        let _ = std::fs::remove_file(&stderr_path);
        return Err(error.into());
    }

    let deadline = started + Duration::from_secs(timeout_sec);
    let mut timed_out = false;
    loop {
        let wait = unsafe { WaitForSingleObject(process.hProcess, 100) };
        if wait == WAIT_OBJECT_0 {
            break;
        }
        if Instant::now() >= deadline {
            job.terminate();
            // Give the tree a moment to die before reporting.
            let _ = unsafe { WaitForSingleObject(process.hProcess, 5000) };
            timed_out = true;
            break;
        }
    }
    let mut code = 0u32;
    unsafe { GetExitCodeProcess(process.hProcess, &mut code) };
    unsafe {
        CloseHandle(process.hProcess);
        CloseHandle(process.hThread);
    }

    let stdout = read_or_empty(&stdout_path);
    let stderr = read_or_empty(&stderr_path);
    let _ = std::fs::remove_file(&stdout_path);
    let _ = std::fs::remove_file(&stderr_path);
    Ok(SpawnedRun {
        exit_code: if timed_out { None } else { Some(code as i32) },
        timed_out,
        stdout,
        stderr,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

fn read_or_empty(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_default()
}

/// Build `cmd.exe /D /Q /C call <argv...> > stdout 2> stderr`.
///
/// cmd expands `%VAR%` even inside double quotes, so percent signs in argv are
/// a known limitation; the oracle's argv is harness-defined, so this is fine.
fn cmd_redirect_command_line(argv: &[String], stdout: &Path, stderr: &Path) -> String {
    let mut line = String::from("cmd.exe /D /Q /C call ");
    line.push_str(&quote_arg(&argv[0]));
    for arg in &argv[1..] {
        line.push(' ');
        line.push_str(&quote_arg(arg));
    }
    line.push_str(" > \"");
    line.push_str(&stdout.display().to_string());
    line.push_str("\" 2> \"");
    line.push_str(&stderr.display().to_string());
    line.push('"');
    line
}

fn quote_arg(arg: &str) -> String {
    let needs_quotes =
        arg.is_empty() || arg.chars().any(|c| matches!(c, ' ' | '\t' | '"' | '&' | '|' | '<' | '>' | '^'));
    if !needs_quotes {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for c in arg.chars() {
        if c == '\\' {
            backslashes += 1;
            continue;
        }
        if c == '"' {
            out.push_str(&"\\".repeat(backslashes * 2 + 1));
            out.push('"');
        } else {
            out.push_str(&"\\".repeat(backslashes));
            out.push(c);
        }
        backslashes = 0;
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

fn grant_acls(lab_root: &Path, work: &Path) -> Result<()> {
    icacls_grant(lab_root, "(OI)(CI)RX")?;
    icacls_grant(work, "(OI)(CI)M")?;
    Ok(())
}

fn icacls_grant(path: &Path, permission: &str) -> Result<()> {
    let grant = format!("{SANDBOX_USER}:{permission}");
    let output = std::process::Command::new("icacls")
        .arg(path)
        .args(["/grant", &grant, "/T", "/C", "/Q"])
        .output()
        .map_err(|error| {
            Error::Runner(format!(
                "icacls could not be started ({error}); enforced network needs icacls on PATH"
            ))
        })?;
    if !output.status.success() {
        return Err(Error::Runner(format!(
            "icacls /grant on {} failed: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Environment
// ---------------------------------------------------------------------------

fn profile_dir() -> Result<PathBuf> {
    // GetProfilesDirectoryW survives redirected profile roots (e.g. D:\Users).
    let mut size = 0u32;
    let _ = unsafe { GetProfilesDirectoryW(std::ptr::null_mut(), &mut size) };
    if size == 0 {
        return Ok(PathBuf::from("C:\\Users").join(SANDBOX_USER));
    }
    let mut buffer = vec![0u16; size as usize];
    let ok = unsafe { GetProfilesDirectoryW(buffer.as_mut_ptr(), &mut size) };
    if ok == 0 {
        return Ok(PathBuf::from("C:\\Users").join(SANDBOX_USER));
    }
    let root = String::from_utf16_lossy(&buffer[..(size as usize - 1)]);
    Ok(PathBuf::from(root).join(SANDBOX_USER))
}

/// Toolchain variables plus sandbox-user profile paths, plus the offline proxy
/// poisoning (belt) under the OS-level deny (braces).
fn environment_map(profile: &Path, extra_env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for name in ["PATH", "PATHEXT", "SystemRoot", "SYSTEMROOT", "WINDIR", "COMSPEC"] {
        if let Some(value) = std::env::var_os(name) {
            env.insert(name.to_string(), value.to_string_lossy().into_owned());
        }
    }
    env.insert("USERPROFILE".into(), profile.to_string_lossy().into_owned());
    if let Some(home_drive) = profile.ancestors().last() {
        env.insert("HOMEDRIVE".into(), home_drive.to_string_lossy().into_owned());
    }
    env.insert("HOMEPATH".into(), format!("\\Users\\{SANDBOX_USER}"));
    let local = profile.join("AppData").join("Local");
    env.insert("APPDATA".into(), profile.join("AppData").join("Roaming").to_string_lossy().into_owned());
    env.insert("LOCALAPPDATA".into(), local.to_string_lossy().into_owned());
    let temp = local.join("Temp");
    env.insert("TEMP".into(), temp.to_string_lossy().into_owned());
    env.insert("TMP".into(), temp.to_string_lossy().into_owned());
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"] {
        env.insert(name.into(), "http://127.0.0.1:9".into());
    }
    env.insert("NO_PROXY".into(), String::new());
    env.insert("no_proxy".into(), String::new());
    env.extend(extra_env.iter().map(|(name, value)| (name.clone(), value.clone())));
    env
}

fn environment_block(env: &BTreeMap<String, String>) -> Vec<u16> {
    let mut block = Vec::new();
    for (name, value) in env {
        block.extend(name.encode_utf16());
        block.push('=' as u16);
        block.extend(value.encode_utf16());
        block.push(0);
    }
    block.push(0);
    block
}

// ---------------------------------------------------------------------------
// Credential storage (DPAPI)
// ---------------------------------------------------------------------------

fn cred_path() -> Result<PathBuf> {
    let base =
        std::env::var_os("LOCALAPPDATA").ok_or_else(|| Error::Runner("LOCALAPPDATA is not set".into()))?;
    Ok(PathBuf::from(base).join("tiny-agent-harness").join("sandbox.json"))
}

fn load_credential() -> Result<Credential> {
    let path = cred_path()?;
    let bytes = std::fs::read(&path).map_err(|error| {
        Error::Runner(format!(
            "enforced network needs the sandbox set up first: run `harness sandbox setup` ({error})"
        ))
    })?;
    let credential: Credential = serde_json::from_slice(&bytes)?;
    if credential.schema_version != CRED_SCHEMA_VERSION {
        return Err(Error::Schema(format!(
            "unsupported sandbox credential schemaVersion {}",
            credential.schema_version
        )));
    }
    Ok(credential)
}

fn save_credential(credential: &Credential) -> Result<()> {
    let path = cred_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, serde_json::to_vec_pretty(credential)?)?;
    Ok(())
}

fn random_password() -> String {
    // 24 characters = 96 bits from two UUIDs; mixed case so Windows password
    // complexity policies (where enabled) accept it.
    let first = uuid::Uuid::new_v4().simple().to_string();
    let second = uuid::Uuid::new_v4().simple().to_string();
    let hex = first.chars().chain(second.chars());
    let mut password = String::with_capacity(24);
    for (index, character) in hex.enumerate() {
        if password.len() >= 24 {
            break;
        }
        if index % 3 == 0 {
            password.extend(character.to_uppercase());
        } else {
            password.push(character);
        }
    }
    password
}

fn protect_to_hex(secret: &str) -> Result<String> {
    let secret_wide = to_wide(secret);
    // cbData excludes the NUL terminator so the decrypted secret round-trips exactly.
    let mut input = CRYPT_INTEGER_BLOB {
        cbData: ((secret_wide.len() - 1) * 2) as u32,
        pbData: secret_wide.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
    let ok = unsafe {
        CryptProtectData(
            &mut input,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            &mut output,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let bytes = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec();
    unsafe { LocalFree(output.pbData as _) };
    Ok(hex_encode(&bytes))
}

fn unprotect_from_hex(hex: &str) -> Result<String> {
    let bytes = hex_decode(hex)?;
    let mut input = CRYPT_INTEGER_BLOB { cbData: bytes.len() as u32, pbData: bytes.as_ptr() as *mut u8 };
    let mut output = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
    let ok = unsafe {
        CryptUnprotectData(
            &mut input,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            &mut output,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut wide =
        unsafe { std::slice::from_raw_parts(output.pbData as *const u16, output.cbData as usize / 2) }
            .to_vec();
    unsafe { LocalFree(output.pbData as _) };
    while wide.last() == Some(&0) {
        wide.pop();
    }
    Ok(String::from_utf16_lossy(&wide))
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn to_wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn hex_decode(hex: &str) -> Result<Vec<u8>> {
    if hex.len() % 2 != 0 {
        return Err(Error::Schema("odd-length hex".into()));
    }
    (0..hex.len() / 2)
        .map(|index| {
            u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16)
                .map_err(|_| Error::Schema(format!("bad hex at offset {}", index * 2)))
        })
        .collect()
}

/// Launch an elevated copy of this binary (`runas`) and wait for it to exit.
fn elevate(args: &[&str]) -> Result<(i32, String)> {
    let exe = std::env::current_exe()
        .map_err(|error| Error::Runner(format!("could not resolve the current executable ({error})")))?;
    // The elevated child runs in its own console that closes on exit, so its
    // stdout is lost. Have it write the outcome to a temp file instead.
    let result_log =
        std::env::temp_dir().join(format!("tiny-agent-sandbox-result-{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&result_log);
    let parameters = format!("{} --result-log \"{}\"", args.join(" "), result_log.display());
    let exe_wide = to_wide(&exe.to_string_lossy());
    let verb = to_wide("runas");
    let parameters_wide = to_wide(&parameters);
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = verb.as_ptr();
    info.lpFile = exe_wide.as_ptr();
    info.lpParameters = parameters_wide.as_ptr();
    info.nShow = 1; // SW_SHOWNORMAL; the elevated child shows its own console.
    let ok = unsafe { ShellExecuteExW(&mut info) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    if info.hProcess.is_null() {
        return Err(Error::Runner("elevation was cancelled or no process handle was returned".into()));
    }
    unsafe { WaitForSingleObject(info.hProcess, INFINITE) };
    let mut code = 0u32;
    unsafe { GetExitCodeProcess(info.hProcess, &mut code) };
    unsafe { CloseHandle(info.hProcess) };
    let report = std::fs::read_to_string(&result_log).unwrap_or_default();
    let _ = std::fs::remove_file(&result_log);
    Ok((code as i32, report))
}

/// Write the outcome of an elevated run to the log the non-elevated parent reads.
fn write_result_log(rest: &[String], outcome: &Result<()>) {
    let Some(position) = rest.iter().position(|arg| arg == "--result-log") else {
        return;
    };
    let Some(path) = rest.get(position + 1) else {
        return;
    };
    let text = match outcome {
        Ok(()) => "ok".to_string(),
        Err(error) => format!("error: {error}"),
    };
    let _ = std::fs::write(path, text);
}

fn print_report(report: &str) {
    if report.is_empty() {
        return;
    }
    if let Some(error) = report.strip_prefix("error: ") {
        eprintln!("harness: {error}");
    } else {
        println!("{report}");
    }
}

fn is_elevated() -> bool {
    let mut token: HANDLE = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return false;
    }
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut returned = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            &mut elevation as *mut _ as *mut std::ffi::c_void,
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    };
    unsafe { CloseHandle(token) };
    ok != 0 && elevation.TokenIsElevated != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_is_alphanumeric_and_24_chars() {
        let password = random_password();
        assert_eq!(password.len(), 24);
        assert!(password.chars().all(|c| c.is_ascii_alphanumeric()));
    }

    #[test]
    fn dpapi_roundtrip() {
        let secret = "hunter2 password いろは";
        let protected = protect_to_hex(secret).unwrap();
        assert_eq!(unprotect_from_hex(&protected).unwrap(), secret);
    }

    #[test]
    fn cmd_redirect_wrapper_quotes_arguments_with_spaces() {
        let argv = vec!["cmd".to_string(), "/C".to_string(), "echo hello world".to_string()];
        let line =
            cmd_redirect_command_line(&argv, Path::new("C:\\work\\out.txt"), Path::new("C:\\work\\err.txt"));
        assert_eq!(
            line,
            "cmd.exe /D /Q /C call cmd /C \"echo hello world\" > \"C:\\work\\out.txt\" 2> \"C:\\work\\err.txt\""
        );
    }

    #[test]
    fn environment_block_is_double_nul_terminated() {
        let mut env = BTreeMap::new();
        env.insert("A".to_string(), "b".to_string());
        let block = environment_block(&env);
        let text: String = block.iter().map(|c| char::from_u32(*c as u32).unwrap()).collect();
        assert_eq!(text, "A=b\0\0");
    }

    #[test]
    fn hex_roundtrip() {
        let bytes = vec![0u8, 255u8, 16u8];
        assert_eq!(hex_decode(&hex_encode(&bytes)).unwrap(), bytes);
        assert!(hex_decode("abc").is_err());
        assert!(hex_decode("zz").is_err());
    }
}
