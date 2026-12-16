//! Windows Job Object isolation for the regex helper (spec Slice 5, D-7).
//!
//! The helper is created **suspended**, assigned to a Job Object carrying
//! a 128 MiB process-memory limit and kill-on-close, and only then resumed
//! — so there is no window in which it runs unbounded (the reason
//! `std::process::Command::spawn` cannot be used here: it resumes first).
//! Stdio is three anonymous pipes created here; parent ends are wrapped
//! into `std::fs::File`s. Stderr goes to `NUL`, matching the Unix
//! `Stdio::null()`.
//!
//! This module is the crate's only `unsafe_code` (module-scoped allow in
//! `text_worker.rs`); every block carries its SAFETY argument.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::windows::io::FromRawHandle;

use windows_sys::Win32::Foundation::{
    CloseHandle, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
};
use windows_sys::Win32::Storage::FileSystem::CreateFileW;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateProcessW, GetExitCodeProcess, PROCESS_INFORMATION,
    ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOW, WaitForSingleObject,
};

/// Process-memory ceiling for the helper (NFR-7; mirrors the Unix
/// `RLIMIT_AS` value in the worker binary).
pub(super) const HELPER_MEMORY_LIMIT_BYTES: usize = 128 * 1024 * 1024;

const OPEN_EXISTING: u32 = 3;
const GENERIC_WRITE: u32 = 0x4000_0000;
const FILE_SHARE_READ: u32 = 1;
const FILE_SHARE_WRITE: u32 = 2;
const INFINITE: u32 = u32::MAX;

/// RAII owner for a Job Object handle. Closing the last job handle with
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` terminates any remaining member
/// processes — the struct living as long as the child is what makes the
/// kill-on-parent-death guarantee real.
struct JobHandle(HANDLE);

impl Drop for JobHandle {
    fn drop(&mut self) {
        // SAFETY: constructed only from a successful CreateJobObjectW.
        unsafe {
            _ = CloseHandle(self.0);
        }
    }
}

/// RAII owner for a process handle.
struct ProcessHandle(HANDLE);

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        // SAFETY: constructed only from a successful CreateProcessW.
        unsafe {
            _ = CloseHandle(self.0);
        }
    }
}

/// A spawned helper process on Windows: its handle plus the owning job.
pub(super) struct WinChild {
    process: ProcessHandle,
    job: JobHandle,
    pid: u32,
}

impl WinChild {
    /// Terminate the whole job (the helper is its only member by
    /// construction). Mirrors Unix `Child::kill` semantics for the caller.
    pub(super) fn kill(&mut self) {
        // SAFETY: both handles are live and owned by `self`.
        unsafe {
            _ = TerminateJobObject(self.job.0, 1);
        }
    }

    /// Wait for the process to exit (any exit code is success here; the
    /// caller interprets protocol state, not the code).
    pub(super) fn wait(&mut self) -> io::Result<()> {
        // SAFETY: `self.process` is a live, owned process handle.
        let result = unsafe { WaitForSingleObject(self.process.0, INFINITE) };
        if result == 0 {
            // WAIT_OBJECT_0; anything else on an infinite wait is an error.
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub(super) fn pid(&self) -> u32 {
        self.pid
    }

    /// Non-blocking exit poll (`WaitForSingleObject` with timeout 0).
    pub(super) fn has_exited(&self) -> bool {
        // SAFETY: live owned process handle; timeout 0 = poll only.
        let result = unsafe { WaitForSingleObject(self.process.0, 0) };
        result == 0 // WAIT_OBJECT_0
    }

    /// Exit code once waited; `None` while still running / on query failure.
    #[allow(dead_code)]
    pub(super) fn exit_code(&self) -> Option<u32> {
        let mut code: u32 = 0;
        // SAFETY: handle is live; `code` is a writable u32 outliving the call.
        let ok = unsafe { GetExitCodeProcess(self.process.0, &mut code) };
        (ok != 0).then_some(code)
    }
}

fn wide_zero_terminated(value: &OsStr) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    let mut wide: Vec<u16> = value.encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains an embedded NUL",
        ));
    }
    wide.push(0);
    Ok(wide)
}

fn set_inheritable(handle: HANDLE) -> io::Result<()> {
    // SAFETY: `handle` is a live pipe handle owned by the caller.
    let ok = unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) };
    if ok != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn clear_inheritable(handle: HANDLE) {
    // SAFETY: `handle` is a live pipe handle owned by the caller. Failure
    // here only risks inheriting a parent end into a future grandchild;
    // the helper spawns nothing, and spawn failure is reported on the
    // inherit-errors path above for the child ends that matter.
    unsafe {
        _ = SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
    }
}

/// Close a raw handle exactly once (spawn-failure cleanup path).
fn close_raw(handle: HANDLE) {
    if handle != INVALID_HANDLE_VALUE && !handle.is_null() {
        // SAFETY: caller guarantees `handle` is owned and not yet closed.
        unsafe {
            _ = CloseHandle(handle);
        }
    }
}

/// Spawn `program` (with `args`) suspended inside a limiting Job Object,
/// resume it, and return (stdin writer, stdout reader, child).
///
/// Failure at any step terminates/closes everything already created and
/// returns the Win32 error — a partially-spawned helper is never leaked
/// or left running unbounded.
pub(super) fn spawn_in_job(
    program: &OsStr,
    args: &[std::ffi::OsString],
) -> io::Result<(File, File, WinChild)> {
    // --- Job Object with limits, before any process exists. ---
    // SAFETY: null attributes/name are valid per CreateJobObjectW contract.
    let job_raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job_raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let job = JobHandle(job_raw);
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION =
        // SAFETY: the struct is plain-old-data; zeroed is a valid value
        // (all fields overwritten or ignored per the contract).
        unsafe { std::mem::zeroed() };
    limits.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_PROCESS_MEMORY | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    limits.ProcessMemoryLimit = HELPER_MEMORY_LIMIT_BYTES;
    // SAFETY: `limits` is fully initialized above and outlives the call;
    // its size is the contract-required byte count for this class.
    let ok = unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            std::ptr::addr_of!(limits).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }

    // --- Pipes: stdin (parent writes), stdout (parent reads). ---
    let mut stdin_read: HANDLE = INVALID_HANDLE_VALUE;
    let mut stdin_write: HANDLE = INVALID_HANDLE_VALUE;
    let mut stdout_read: HANDLE = INVALID_HANDLE_VALUE;
    let mut stdout_write: HANDLE = INVALID_HANDLE_VALUE;
    // SAFETY: all four out-params point at writable HANDLE locals.
    let pipes_ok = unsafe {
        CreatePipe(&mut stdin_read, &mut stdin_write, std::ptr::null(), 0) != 0
            && CreatePipe(&mut stdout_read, &mut stdout_write, std::ptr::null(), 0) != 0
    };
    if !pipes_ok {
        let error = io::Error::last_os_error();
        close_raw(stdin_read);
        close_raw(stdin_write);
        close_raw(stdout_read);
        close_raw(stdout_write);
        return Err(error);
    }
    // Child ends inheritable; parent ends explicitly not (helper spawns
    // nothing, but a leaked parent end would break EOF semantics).
    if let Err(error) = set_inheritable(stdin_read).and_then(|()| set_inheritable(stdout_write)) {
        close_raw(stdin_read);
        close_raw(stdin_write);
        close_raw(stdout_read);
        close_raw(stdout_write);
        return Err(error);
    }
    clear_inheritable(stdin_write);
    clear_inheritable(stdout_read);

    // --- NUL stderr. ---
    let nul_name = wide_zero_terminated(OsStr::new("NUL"))?;
    // SAFETY: `nul_name` is NUL-terminated and outlives the call.
    let nul_handle = unsafe {
        CreateFileW(
            nul_name.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if nul_handle == INVALID_HANDLE_VALUE {
        let error = io::Error::last_os_error();
        close_raw(stdin_read);
        close_raw(stdin_write);
        close_raw(stdout_read);
        close_raw(stdout_write);
        return Err(error);
    }

    // --- Command line: quoted program + quoted args (no args in practice;
    // quoting is still done properly for paths with spaces). ---
    fn quote(value: &OsStr) -> io::Result<String> {
        let text = value.to_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "non-Unicode helper path")
        })?;
        // Standard Windows quoting for the common cases (the helper path
        // and its (absence of) args contain no embedded quotes in every
        // supported invocation; refuse rather than misquote).
        if text.contains('"') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "helper path/argument contains a quote",
            ));
        }
        Ok(format!("\"{text}\""))
    }
    let mut command_line = quote(program)?;
    for arg in args {
        command_line.push(' ');
        command_line.push_str(&quote(arg)?);
    }
    let mut wide_command: Vec<u16> = command_line.encode_utf16().collect();
    wide_command.push(0);

    let mut startup: STARTUPINFOW =
        // SAFETY: plain-old-data struct; zeroed is valid, fields set below.
        unsafe { std::mem::zeroed() };
    startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    startup.dwFlags = STARTF_USESTDHANDLES;
    startup.hStdInput = stdin_read;
    startup.hStdOutput = stdout_write;
    startup.hStdError = nul_handle;
    let mut process_info: PROCESS_INFORMATION =
        // SAFETY: plain-old-data struct; zeroed then filled by the call.
        unsafe { std::mem::zeroed() };
    // SAFETY: `wide_command` is NUL-terminated and outlives the call;
    // startup/process_info point at live stack values; handle inheritance
    // is required for the stdio pipes (child ends marked inheritable).
    let created = unsafe {
        CreateProcessW(
            std::ptr::null(),
            wide_command.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1, // bInheritHandles
            CREATE_SUSPENDED | CREATE_NO_WINDOW,
            std::ptr::null(),
            std::ptr::null(),
            &startup,
            &mut process_info,
        )
    };
    if created == 0 {
        let error = io::Error::last_os_error();
        close_raw(stdin_read);
        close_raw(stdin_write);
        close_raw(stdout_read);
        close_raw(stdout_write);
        close_raw(nul_handle);
        return Err(error);
    }
    let thread_handle = process_info.hThread;
    let process_handle = ProcessHandle(process_info.hProcess);
    let pid = process_info.dwProcessId;

    // From here on, any failure must terminate the suspended-or-running
    // child and close the job: dropping `job` alone would kill it via
    // KILL_ON_JOB_CLOSE, but explicit TerminateProcess before that keeps
    // the failure path independent of close ordering.
    let fail = |error: io::Error| {
        // SAFETY: live owned handles.
        unsafe {
            _ = windows_sys::Win32::System::Threading::TerminateProcess(process_handle.0, 1);
        }
        error
    };
    // SAFETY: both handles live and owned.
    let assigned = unsafe { AssignProcessToJobObject(job.0, process_handle.0) };
    if assigned == 0 {
        let error = fail(io::Error::last_os_error());
        // SAFETY: thread handle owned from CreateProcessW, closed once here.
        unsafe {
            _ = CloseHandle(thread_handle);
        }
        close_raw(stdin_read);
        close_raw(stdin_write);
        close_raw(stdout_read);
        close_raw(stdout_write);
        close_raw(nul_handle);
        return Err(error);
    }
    // SAFETY: thread handle live and owned.
    let resumed = unsafe { ResumeThread(thread_handle) };
    // SAFETY: thread handle owned from CreateProcessW, closed once here.
    unsafe {
        _ = CloseHandle(thread_handle);
    }
    if resumed == u32::MAX {
        let error = fail(io::Error::last_os_error());
        close_raw(stdin_read);
        close_raw(stdin_write);
        close_raw(stdout_read);
        close_raw(stdout_write);
        close_raw(nul_handle);
        return Err(error);
    }

    // Parent no longer needs the child ends or the NUL handle.
    close_raw(stdin_read);
    close_raw(stdout_write);
    close_raw(nul_handle);

    // SAFETY: parent pipe ends are live owned handles, each wrapped once.
    let stdin_file = unsafe { File::from_raw_handle(stdin_write) };
    // SAFETY: see above.
    let stdout_file = unsafe { File::from_raw_handle(stdout_read) };
    Ok((
        stdin_file,
        stdout_file,
        WinChild {
            process: process_handle,
            job,
            pid,
        },
    ))
}

/// Whether `pid` currently resolves to a live process object (test
/// support for the job kill/reap assertion; lives here because the
/// crate otherwise denies `unsafe`).
#[cfg(test)]
pub(super) fn pid_resolves(pid: u32) -> bool {
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    // SAFETY: pid comes from our own just-spawned child; the returned
    // handle is closed immediately on every path.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        false
    } else {
        // SAFETY: live handle from OpenProcess above.
        unsafe {
            _ = CloseHandle(handle);
        }
        true
    }
}
