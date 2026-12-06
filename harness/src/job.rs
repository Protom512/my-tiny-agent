//! Windows Job Object: cap the oracle's process tree and kill it as one unit.
//!
//! The child is created suspended, assigned to the job, then resumed. Assigning after an
//! unsuspended start would let early grandchildren escape the job.

use std::os::windows::io::AsRawHandle;
use std::process::{Child, Command};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicAccountingInformation,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
    TerminateJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
    JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_JOB_TIME, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_LIMIT_PROCESS_MEMORY,
};
use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtResumeProcess(process_handle: HANDLE) -> i32;
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub process_memory_bytes: usize,
    pub job_memory_bytes: usize,
    /// Processes alive at once. Zero leaves the count unlimited: a worker job runs `cargo build`,
    /// whose process tree is not the harness's to size.
    pub active_processes: u32,
    /// Total CPU time for the whole job. Zero means no CPU-time limit.
    pub cpu_seconds: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            process_memory_bytes: 2 * 1024 * 1024 * 1024,
            job_memory_bytes: 4 * 1024 * 1024 * 1024,
            active_processes: 16,
            cpu_seconds: 0,
        }
    }
}

pub struct Job {
    handle: isize,
}

impl Job {
    pub fn create(limits: Limits) -> std::io::Result<Self> {
        // CreateJobObjectW needs the Security feature for the attributes pointer type only.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let job = Self { handle: handle as isize };

        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_PROCESS_MEMORY
            | JOB_OBJECT_LIMIT_JOB_MEMORY
            | if limits.active_processes > 0 {
                JOB_OBJECT_LIMIT_ACTIVE_PROCESS
            } else {
                0
            }
            | if limits.cpu_seconds > 0 {
                JOB_OBJECT_LIMIT_JOB_TIME
            } else {
                0
            };
        info.BasicLimitInformation.ActiveProcessLimit = limits.active_processes;
        info.BasicLimitInformation.PerJobUserTimeLimit =
            (limits.cpu_seconds as i64) * 10_000_000;
        info.ProcessMemoryLimit = limits.process_memory_bytes;
        info.JobMemoryLimit = limits.job_memory_bytes;

        let ok = unsafe {
            SetInformationJobObject(
                job.handle(),
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(job)
    }

    /// Spawn suspended, assign to this job, then resume. The caller must read pipes after resume.
    pub fn spawn(&self, command: &mut Command) -> std::io::Result<Child> {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_SUSPENDED);
        let child = command.spawn()?;
        let process = child.as_raw_handle() as HANDLE;
        let assigned = unsafe { AssignProcessToJobObject(self.handle(), process) };
        if assigned == 0 {
            let error = std::io::Error::last_os_error();
            let _ = unsafe { TerminateJobObject(self.handle(), 1) };
            return Err(error);
        }
        let status = unsafe { NtResumeProcess(process) };
        if status < 0 {
            let _ = unsafe { TerminateJobObject(self.handle(), 1) };
            return Err(std::io::Error::other(format!(
                "NtResumeProcess failed with status {status:#x}"
            )));
        }
        Ok(child)
    }

    /// Adopt a process created outside `Command::spawn` (e.g. by the sandbox's
    /// `CreateProcessWithLogonW` path): assign it to this job, then resume it.
    pub(crate) fn adopt(&self, process: HANDLE) -> std::io::Result<()> {
        if unsafe { AssignProcessToJobObject(self.handle(), process) } == 0 {
            let error = std::io::Error::last_os_error();
            let _ = unsafe { TerminateJobObject(self.handle(), 1) };
            return Err(error);
        }
        let status = unsafe { NtResumeProcess(process) };
        if status < 0 {
            let _ = unsafe { TerminateJobObject(self.handle(), 1) };
            return Err(std::io::Error::other(format!(
                "NtResumeProcess failed with status {status:#x}"
            )));
        }
        Ok(())
    }

    pub fn terminate(&self) {
        unsafe {
            TerminateJobObject(self.handle(), 1);
        }
    }

    /// Wait until no process is left in the job. Termination is asynchronous: a grandchild can
    /// outlive `child.wait()` by a few milliseconds and still hold a file the caller wants gone.
    /// False when processes remain after `limit`, or cannot be counted.
    pub fn wait_empty(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        loop {
            if self.active_processes() == Some(0) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn active_processes(&self) -> Option<u32> {
        let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            QueryInformationJobObject(
                self.handle(),
                JobObjectBasicAccountingInformation,
                &mut info as *mut _ as *mut std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        };
        (ok != 0).then_some(info.ActiveProcesses)
    }

    fn handle(&self) -> HANDLE {
        self.handle as HANDLE
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // KILL_ON_JOB_CLOSE makes this the final cleanup for any surviving descendant.
        unsafe {
            CloseHandle(self.handle());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::time::Duration;

    fn cmd(script: &str) -> Command {
        let mut command = Command::new("cmd");
        command.args(["/C", script]);
        command
    }

    #[test]
    fn runs_suspended_child_to_completion() {
        let job = Job::create(Limits::default()).unwrap();
        let mut command = cmd("echo hi");
        command.stdout(std::process::Stdio::piped());
        let mut child = job.spawn(&mut command).unwrap();
        let mut output = String::new();
        child.stdout.take().unwrap().read_to_string(&mut output).unwrap();
        let status = child.wait().unwrap();
        assert!(status.success());
        assert_eq!(output, "hi\r\n");
        assert!(job.wait_empty(Duration::from_secs(10)));
    }

    #[test]
    fn zero_active_processes_leaves_the_count_unlimited() {
        let limits = Limits { active_processes: 0, ..Limits::default() };
        let job = Job::create(limits).unwrap();
        let mut command = cmd("echo hi");
        command.stdout(std::process::Stdio::piped());
        let mut child = job.spawn(&mut command).unwrap();
        let mut output = String::new();
        child.stdout.take().unwrap().read_to_string(&mut output).unwrap();
        let status = child.wait().unwrap();
        assert!(status.success());
        assert_eq!(output, "hi\r\n");
    }

    #[test]
    fn terminate_kills_the_tree() {
        let job = Job::create(Limits::default()).unwrap();
        let mut command = cmd("ping -n 60 127.0.0.1 > nul");
        let mut child = job.spawn(&mut command).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        job.terminate();
        let status = child.wait().unwrap();
        assert!(!status.success());
        assert!(job.wait_empty(Duration::from_secs(10)));
    }
}
