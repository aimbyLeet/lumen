//! Priorities for streaming. With every core busy at normal priority the
//! host's threads woke milliseconds late: the paced sender left a fraction of
//! its pace and the picture went black (2026-12-04). The streaming process
//! uses little CPU (about 1 % of a core), so placing it above the user's
//! programs takes nothing from them that they would notice.

use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, HIGH_PRIORITY_CLASS,
    PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE,
    ProcessPowerThrottling, SetPriorityClass, SetProcessInformation, SetThreadPriority,
    THREAD_PRIORITY_TIME_CRITICAL,
};

/// The streaming process: the high priority class, and no power throttling
/// (EcoQoS: Windows 11 may slow a process without a visible window and
/// coarsen its timers). What failed, as text (nothing: `Ok`).
pub fn streaming_process() -> Result<(), String> {
    let mut failed = Vec::new();
    // SAFETY: the pseudo handle of this process.
    if let Err(e) = unsafe { SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS) } {
        failed.push(format!("priority class: {e}"));
    }
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
            | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        // Both controlled, both off.
        StateMask: 0,
    };
    // SAFETY: `state` outlives the call; its size is passed with it.
    if let Err(e) = unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            std::ptr::from_ref(&state).cast(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    } {
        failed.push(format!("power throttling: {e}"));
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(failed.join("; "))
    }
}

/// The calling thread to time-critical priority: for a thread that mostly
/// sleeps and must wake on time (the paced sender).
pub fn time_critical_thread() -> bool {
    // SAFETY: the pseudo handle of this thread.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) }.is_ok()
}

#[cfg(test)]
mod tests {
    #[test]
    fn windows_takes_both() {
        assert_eq!(super::streaming_process(), Ok(()));
        assert!(super::time_critical_thread());
    }
}
