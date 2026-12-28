//! Ties mpv and ffmpeg to this process.
//!
//! On a normal exit they are stopped one by one (see [`crate::quit`]). When
//! the app crashes, is killed or the installer of an update ends it, nobody
//! does: an ffmpeg left behind keeps the provider's only connection busy, and
//! a leftover mpv keeps its file locked, so the update cannot replace it.
//! Windows ends everything in a job once the job's last handle closes, which
//! happens however this process ends.

/// Lets the process with this handle end together with the app.
#[cfg(target_os = "windows")]
pub fn guard(process: std::os::windows::io::RawHandle) {
    use std::sync::LazyLock;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };

    // Never closed: the system does that when the app ends.
    static JOB: LazyLock<Option<isize>> = LazyLock::new(|| unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return None;
        }
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let set = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            std::ptr::addr_of!(limits).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        (set != 0).then_some(job as isize)
    });

    let assigned = JOB.is_some_and(|job| unsafe {
        AssignProcessToJobObject(job as *mut _, process as *mut _) != 0
    });
    if !assigned {
        crate::log::log(format!(
            "could not tie a child process to the app: {}",
            std::io::Error::last_os_error()
        ));
    }
}

/// [`guard`] for a process started with the standard library.
pub fn guard_std(child: &std::process::Child) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::io::AsRawHandle;
        guard(child.as_raw_handle());
    }
    #[cfg(not(target_os = "windows"))]
    let _ = child;
}

/// [`guard`] for a process started with tokio.
pub fn guard_tokio(child: &tokio::process::Child) {
    #[cfg(target_os = "windows")]
    if let Some(handle) = child.raw_handle() {
        guard(handle);
    }
    #[cfg(not(target_os = "windows"))]
    let _ = child;
}

#[cfg(all(test, target_os = "windows"))]
mod test_children {
    #[test]
    fn test_a_guarded_process_is_in_our_job() {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::IsProcessInJob;
        let mut child = std::process::Command::new("cmd")
            .args(["/c", "pause"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        super::guard_std(&child);
        let mut inside = 0;
        unsafe {
            IsProcessInJob(
                child.as_raw_handle() as *mut _,
                std::ptr::null_mut(),
                &mut inside,
            )
        };
        let _ = child.kill();
        let _ = child.wait();
        assert_ne!(inside, 0);
    }
}
