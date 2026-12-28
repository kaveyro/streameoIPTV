//! Keeps the computer awake for scheduled recordings, and wakes it up.
//!
//! Windows only: elsewhere a recording needs a computer that stays on.

/// Restarts the countdown to standby. Called on every scheduler tick (at
/// most 30 s apart) while something records or is due soon. The display may
/// still turn off.
pub fn stay_awake() {
    #[cfg(target_os = "windows")]
    unsafe {
        use windows_sys::Win32::System::Power::{ES_SYSTEM_REQUIRED, SetThreadExecutionState};
        // Without ES_CONTINUOUS it belongs to no thread: the scheduler moves
        // between the runtime's worker threads.
        SetThreadExecutionState(ES_SYSTEM_REQUIRED);
    }
}

/// Wakes the computer from standby at `timestamp` (unix seconds), replacing
/// the previous time; `None` cancels it. Needs "Allow wake timers" in the
/// power plan, which is the default on mains power.
pub fn wake_at(timestamp: Option<i64>) {
    #[cfg(target_os = "windows")]
    unsafe {
        use std::sync::{LazyLock, Mutex};
        use windows_sys::Win32::System::Threading::{
            CancelWaitableTimer, CreateWaitableTimerW, SetWaitableTimer,
        };
        /// 1601 to 1970, in seconds.
        const FILETIME_EPOCH: i64 = 11_644_473_600;
        static TIMER: LazyLock<isize> = LazyLock::new(|| unsafe {
            CreateWaitableTimerW(std::ptr::null(), 0, std::ptr::null()) as isize
        });
        static CURRENT: Mutex<Option<i64>> = Mutex::new(None);
        let Ok(mut current) = CURRENT.lock() else {
            return;
        };
        if *current == timestamp || *TIMER == 0 {
            return;
        }
        *current = timestamp;
        let timer = *TIMER as *mut _;
        match timestamp {
            Some(timestamp) => {
                // Positive: an absolute time (negative ones are relative).
                let due = (timestamp + FILETIME_EPOCH) * 10_000_000;
                SetWaitableTimer(timer, &due, 0, None, std::ptr::null(), 1);
            }
            None => {
                CancelWaitableTimer(timer);
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = timestamp;
}
