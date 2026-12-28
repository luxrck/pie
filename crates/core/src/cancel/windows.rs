//! Windows 上管道工具无控制台。先挂起、加入 Job 再运行，避免漏掉启动初期派生的进程。
use std::{
    io,
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    ptr::null,
};
use windows_sys::Win32::{
    Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0},
    System::{
        Diagnostics::ToolHelp::*,
        JobObjects::*,
        SystemServices::{JOB_OBJECT_QUERY, JOB_OBJECT_TERMINATE},
        Threading::*,
    },
};

fn name(kind: &str, pid: u32) -> Vec<u16> {
    format!(r"Local\Pie.{kind}.{pid}")
        .encode_utf16()
        .chain([0])
        .collect()
}

// Only for newly acquired kernel handles (never pseudo-handles or borrowed handles).
unsafe fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

pub(crate) struct Job(OwnedHandle);

impl Job {
    fn start(process: HANDLE, pid: u32, agent: bool) -> io::Result<Self> {
        let job_name = name("Job", pid);
        // SAFETY: the process is suspended and held by the caller. No handles are inheritable.
        unsafe {
            let job = owned(CreateJobObjectW(null(), job_name.as_ptr()))?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            // Agents may outlive their parent. Tools and interpreters belong to the caller.
            let job = Self(job);
            if !agent {
                job.kill_on_close(true)?;
            }
            if AssignProcessToJobObject(job.0.as_raw_handle(), process) == 0 {
                return Err(io::Error::last_os_error());
            }
            resume(pid)?;
            Ok(job)
        }
    }

    pub(crate) fn kill_on_close(&self, enabled: bool) -> io::Result<()> {
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        if enabled {
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        }
        // SAFETY: the limits buffer matches the information class and lives through the call.
        if unsafe {
            SetInformationJobObject(
                self.0.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(crate) fn terminate(&self) -> io::Result<()> {
        if unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

// std/Tokio expose the process handle but not the initial thread handle on stable Rust.
// Before the first resume the new child has only its primary thread.
fn resume(pid: u32) -> io::Result<()> {
    unsafe {
        let snapshot = owned(CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0))?;
        let mut entry = THREADENTRY32::default();
        entry.dwSize = size_of_val(&entry) as u32;
        let mut ok = Thread32First(snapshot.as_raw_handle(), &mut entry);
        while ok != 0 {
            if entry.th32OwnerProcessID == pid {
                let thread = owned(OpenThread(
                    THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION,
                    0,
                    entry.th32ThreadID,
                ))?;
                if GetProcessIdOfThread(thread.as_raw_handle()) != pid {
                    return Err(io::ErrorKind::NotFound.into());
                }
                if ResumeThread(thread.as_raw_handle()) == u32::MAX {
                    return Err(io::Error::last_os_error());
                }
                return Ok(());
            }
            ok = Thread32Next(snapshot.as_raw_handle(), &mut entry);
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "找不到挂起的子进程线程",
        ))
    }
}

pub(crate) fn spawn(
    cmd: &mut tokio::process::Command,
    agent: bool,
) -> io::Result<(tokio::process::Child, Job)> {
    cmd.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
    let mut child = cmd.spawn()?;
    let result = match (child.raw_handle(), child.id()) {
        (Some(handle), Some(pid)) => Job::start(handle, pid, agent),
        _ => Err(io::ErrorKind::NotFound.into()),
    };
    match result {
        Ok(job) => Ok((child, job)),
        Err(e) => {
            let _ = child.start_kill();
            Err(e)
        }
    }
}

pub(crate) fn spawn_sync(
    cmd: &mut std::process::Command,
) -> io::Result<(std::process::Child, Job)> {
    cmd.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
    let mut child = cmd.spawn()?;
    match Job::start(child.as_raw_handle(), child.id(), false) {
        Ok(job) => Ok((child, job)),
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(e)
        }
    }
}

pub(super) fn signal(pid: u32, sig: i32) -> io::Result<()> {
    unsafe {
        match sig {
            super::SIGKILL => Job(owned(OpenJobObjectW(
                JOB_OBJECT_TERMINATE,
                0,
                name("Job", pid).as_ptr(),
            ))?)
            .terminate(),
            super::SIGINT => {
                let event = owned(OpenEventW(
                    EVENT_MODIFY_STATE,
                    0,
                    name("Interrupt", pid).as_ptr(),
                ))?;
                if SetEvent(event.as_raw_handle()) == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            }
            _ => Err(io::ErrorKind::Unsupported.into()),
        }
    }
}

/// 子 agent 没有共享控制台。用自动复位事件单独取消回合，不向整个控制台广播 Ctrl-C。
pub fn listen_for_interrupt(cancel: super::Cancel) -> io::Result<()> {
    let pid = std::process::id();
    let event = unsafe { owned(CreateEventW(null(), 0, 0, name("Interrupt", pid).as_ptr()))? };
    // Keep the job addressable from the ledger even if the launching Pie has exited.
    let job = unsafe {
        owned(OpenJobObjectW(
            JOB_OBJECT_QUERY,
            0,
            name("Job", pid).as_ptr(),
        ))
    }
    .ok();
    std::thread::Builder::new()
        .name("pie-interrupt".into())
        .spawn(move || {
            let _job = job;
            while unsafe { WaitForSingleObject(event.as_raw_handle(), INFINITE) } == WAIT_OBJECT_0 {
                cancel.cancel();
            }
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_job_probe_terminates_synchronously() {
        let mut cmd = std::process::Command::new("powershell.exe");
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Start-Sleep 15",
        ]);
        let (mut child, job) = spawn_sync(&mut cmd).unwrap();
        assert!(child.try_wait().unwrap().is_none());
        job.terminate().unwrap();
        assert_eq!(
            unsafe { WaitForSingleObject(child.as_raw_handle(), 2000) },
            WAIT_OBJECT_0
        );
        assert!(!child.wait().unwrap().success());
    }
}
