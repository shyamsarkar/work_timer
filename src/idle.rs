use anyhow::Result;
use std::time::Duration;

#[cfg(target_os = "linux")]
use anyhow::Context;
#[cfg(target_os = "windows")]
use std::{mem::size_of, ptr::addr_of_mut};
#[cfg(target_os = "windows")]
use windows_sys::Win32::System::SystemInformation::GetTickCount;
#[cfg(target_os = "windows")]
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
#[cfg(target_os = "linux")]
use x11rb::connection::Connection;
#[cfg(target_os = "linux")]
use x11rb::protocol::screensaver::ConnectionExt;
#[cfg(target_os = "linux")]
use x11rb::rust_connection::RustConnection;

/// The internal state of our idle detection state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleState {
    Monitoring,
    WarningSent,
    AutoPaused,
    ResumePrompted,
    ManualPaused,
    Stopped,
}

/// Platform-specific monitor for the user's idle duration.
#[cfg(target_os = "linux")]
pub struct IdleMonitor {
    conn: RustConnection,
    root: u32,
}

#[cfg(target_os = "linux")]
impl IdleMonitor {
    /// Creates a new connection to the X11 server and initializes the root window.
    pub fn new() -> Result<Self> {
        let (conn, screen_num) = x11rb::connect(None)
            .context("Failed to connect to X11 server. Ensure you are running under X11/XFCE.")?;
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        Ok(Self { conn, root })
    }

    /// Queries the MIT-SCREEN-SAVER extension to return the idle duration.
    pub fn get_idle_time(&self) -> Result<Duration> {
        let reply = self
            .conn
            .screensaver_query_info(self.root)
            .context("Failed to query screensaver extension. Is MIT-SCREEN-SAVER loaded?")?
            .reply()
            .context("Failed to receive screensaver query reply")?;

        Ok(Duration::from_millis(reply.ms_since_user_input as u64))
    }
}

/// Queries `GetLastInputInfo` to determine the user's idle time in milliseconds.
#[cfg(target_os = "windows")]
pub struct IdleMonitor {
    _private: (),
}

#[cfg(target_os = "windows")]
impl IdleMonitor {
    pub fn new() -> Result<Self> {
        Ok(Self { _private: () })
    }

    pub fn get_idle_time(&self) -> Result<Duration> {
        let now = unsafe { GetTickCount() };
        let mut last_input_info = LASTINPUTINFO {
            cbSize: size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };

        if unsafe { GetLastInputInfo(addr_of_mut!(last_input_info)) } == 0 {
            anyhow::bail!("GetLastInputInfo failed");
        }

        Ok(Duration::from_millis(u64::from(
            now.wrapping_sub(last_input_info.dwTime),
        )))
    }
}

/// Placeholder monitor used until platform idle detection is implemented.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub struct IdleMonitor;

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
impl IdleMonitor {
    pub fn new() -> Result<Self> {
        anyhow::bail!("Idle detection is not implemented for this platform yet")
    }

    pub fn get_idle_time(&self) -> Result<Duration> {
        anyhow::bail!("Idle detection is not implemented for this platform yet")
    }
}

/// Action to be taken by the coordinator following an idle duration evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleAction {
    None,
    SendWarning(Duration),
    DismissWarning,
    PromptResume,
}

/// Evaluates user activity duration against the current idle state and configured threshold.
/// Pure function that can be tested independently of the platform monitor.
pub fn evaluate_idle_duration(
    current_state: IdleState,
    duration: Duration,
    threshold: Duration,
) -> (IdleState, IdleAction) {
    match current_state {
        IdleState::Monitoring => {
            if duration >= threshold {
                (IdleState::WarningSent, IdleAction::SendWarning(threshold))
            } else {
                (IdleState::Monitoring, IdleAction::None)
            }
        }
        IdleState::WarningSent => {
            if duration < Duration::from_secs(5) {
                // Activity resumed during warning: dismiss warning and reset to monitoring
                (IdleState::Monitoring, IdleAction::DismissWarning)
            } else {
                (IdleState::WarningSent, IdleAction::None)
            }
        }
        IdleState::AutoPaused => {
            if duration < Duration::from_secs(5) {
                // Activity resumed after auto-pause: prompt user to resume
                (IdleState::ResumePrompted, IdleAction::PromptResume)
            } else {
                (IdleState::AutoPaused, IdleAction::None)
            }
        }
        _ => (current_state, IdleAction::None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_idle_monitoring_below_threshold() {
        let threshold = Duration::from_secs(300);
        let (state, action) =
            evaluate_idle_duration(IdleState::Monitoring, Duration::from_secs(120), threshold);
        assert_eq!(state, IdleState::Monitoring);
        assert_eq!(action, IdleAction::None);
    }

    #[test]
    fn test_idle_monitoring_exceeds_threshold_triggers_warning() {
        let threshold = Duration::from_secs(300);
        let (state, action) =
            evaluate_idle_duration(IdleState::Monitoring, Duration::from_secs(305), threshold);
        assert_eq!(state, IdleState::WarningSent);
        assert_eq!(action, IdleAction::SendWarning(threshold));
    }

    #[test]
    fn test_idle_warning_dismissed_when_activity_resumes() {
        let threshold = Duration::from_secs(300);
        // User moves mouse: idle duration drops to 2 seconds (< 5s)
        let (state, action) =
            evaluate_idle_duration(IdleState::WarningSent, Duration::from_secs(2), threshold);
        assert_eq!(state, IdleState::Monitoring);
        assert_eq!(action, IdleAction::DismissWarning);
    }

    #[test]
    fn test_idle_warning_remains_active_if_still_idle() {
        let threshold = Duration::from_secs(300);
        let (state, action) =
            evaluate_idle_duration(IdleState::WarningSent, Duration::from_secs(315), threshold);
        assert_eq!(state, IdleState::WarningSent);
        assert_eq!(action, IdleAction::None);
    }

    #[test]
    fn test_idle_auto_paused_prompts_resume_on_activity() {
        let threshold = Duration::from_secs(300);
        let (state, action) =
            evaluate_idle_duration(IdleState::AutoPaused, Duration::from_secs(1), threshold);
        assert_eq!(state, IdleState::ResumePrompted);
        assert_eq!(action, IdleAction::PromptResume);
    }
}
