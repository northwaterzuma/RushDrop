//! Cross-platform process-tree wrapper ensuring child processes (`yt-dlp`, `ffmpeg`, `deno`)
//! are terminated cleanly as a tree on pause/cancel/exit (`<= 500ms`).

use std::io;
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildWaitOutcome {
    Exited(ExitStatus),
    Cancelled,
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::io;
    use std::mem::{size_of, zeroed};
    use std::os::windows::io::AsRawHandle;
    use std::process::{Child, Command};
    use std::ptr;

    type Handle = *mut c_void;
    type Bool = i32;

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

    #[repr(C)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(job_attributes: *const c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(
            job: Handle,
            info_class: u32,
            info: *const c_void,
            info_length: u32,
        ) -> Bool;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> Bool;
        fn TerminateJobObject(job: Handle, exit_code: u32) -> Bool;
        fn CloseHandle(object: Handle) -> Bool;
    }

    pub struct JobHandle {
        raw: Handle,
    }

    // Win32 Job HANDLE is safe to send/terminate across threads when protected by &mut / ownership.
    unsafe impl Send for JobHandle {}

    impl JobHandle {
        fn create_kill_on_close() -> Option<Self> {
            unsafe {
                let job = CreateJobObjectW(ptr::null(), ptr::null());
                if job.is_null() {
                    return None;
                }
                let mut info: JobObjectExtendedLimitInformation = zeroed();
                info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    job,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    (&raw const info).cast::<c_void>(),
                    size_of::<JobObjectExtendedLimitInformation>() as u32,
                );
                if ok == 0 {
                    CloseHandle(job);
                    return None;
                }
                Some(Self { raw: job })
            }
        }

        fn assign(&self, child: &Child) {
            unsafe {
                let _ = AssignProcessToJobObject(self.raw, child.as_raw_handle());
            }
        }

        pub fn terminate(&self) {
            unsafe {
                let _ = TerminateJobObject(self.raw, 1);
            }
        }
    }

    impl Drop for JobHandle {
        fn drop(&mut self) {
            if !self.raw.is_null() {
                unsafe {
                    CloseHandle(self.raw);
                }
                self.raw = ptr::null_mut();
            }
        }
    }

    pub fn spawn_managed(cmd: &mut Command) -> io::Result<(Child, Option<JobHandle>)> {
        let job = JobHandle::create_kill_on_close();
        let child = cmd.spawn()?;
        if let Some(ref j) = job {
            j.assign(&child);
        }
        Ok((child, job))
    }

    pub fn kill_managed(child: &mut Child, job: &mut Option<JobHandle>) {
        if let Some(j) = job.take() {
            j.terminate();
            drop(j);
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(unix)]
mod platform {
    use std::io;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};

    const SIGKILL: i32 = 9;

    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }

    pub struct JobHandle {
        pgid: i32,
    }

    pub fn spawn_managed(cmd: &mut Command) -> io::Result<(Child, Option<JobHandle>)> {
        cmd.process_group(0);
        let child = cmd.spawn()?;
        let pgid = child.id() as i32;
        Ok((child, Some(JobHandle { pgid })))
    }

    pub fn kill_managed(child: &mut Child, job: &mut Option<JobHandle>) {
        if let Some(j) = job.take() {
            if j.pgid > 0 {
                unsafe {
                    let _ = kill(-j.pgid, SIGKILL);
                }
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

pub struct ManagedChild {
    child: Child,
    job: Option<platform::JobHandle>,
}

impl ManagedChild {
    pub fn spawn(cmd: &mut Command) -> io::Result<Self> {
        let (child, job) = platform::spawn_managed(cmd)?;
        Ok(Self { child, job })
    }

    pub fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    /// Terminates the entire spawned process tree and reaps the root child handle.
    pub fn kill_tree(&mut self) {
        platform::kill_managed(&mut self.child, &mut self.job);
    }

    /// Polls child completion every 25ms, killing the process tree immediately when `cancelled` is set.
    pub fn wait_with_cancel(&mut self, cancelled: &AtomicBool) -> io::Result<ChildWaitOutcome> {
        loop {
            if cancelled.load(Ordering::Acquire) {
                self.kill_tree();
                return Ok(ChildWaitOutcome::Cancelled);
            }
            if let Some(status) = self.child.try_wait()? {
                return Ok(ChildWaitOutcome::Exited(status));
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
}
