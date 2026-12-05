#![allow(dead_code)]
#[cfg(not(target_os = "windows"))]
use std::sync::mpsc::Sender;

#[cfg(target_os = "linux")]
use notify_rust::{CloseReason, Notification, NotificationResponse, Timeout};
#[cfg(target_os = "linux")]
use std::thread;
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
use std::{thread, time::Duration};

/// Result of the idle warning notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleWarningResult {
    Continue,
    Pause,
    Ignore, // Dismissed, timed out, or closed
}

/// Result of the resume prompt notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumePromptResult {
    Resume,
    RemainPaused,
}

/// Helper to show a simple, transient notification (does not expect actions).
#[cfg(target_os = "linux")]
pub fn show_simple(summary: &str, body: &str) {
    let result = Notification::new()
        .summary(summary)
        .body(body)
        .timeout(Timeout::Milliseconds(4000))
        .show();

    if let Err(e) = result {
        tracing::error!("Failed to show simple notification: {:?}", e);
    }
}

/// Fallback used on platforms without notification support yet.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn show_simple(summary: &str, body: &str) {
    tracing::debug!(
        "Notification suppressed on this platform: {} - {}",
        summary,
        body
    );
}

/// Shows the idle detection warning notification. Blocks in a separate thread,
/// sending the outcome to `action_tx`. Returns notification ID if successful.
#[cfg(target_os = "linux")]
pub fn show_idle_warning(
    idle_time_str: String,
    timeout_seconds: u32,
    action_tx: Sender<IdleWarningResult>,
) -> Option<u32> {
    let handle = Notification::new()
        .summary("Idle Warning")
        .body(&format!(
            "You have been idle for {}. Are you still working?",
            idle_time_str
        ))
        .action("continue", "Continue Working")
        .action("pause", "Pause Timer")
        .timeout(Timeout::Milliseconds(timeout_seconds * 1000))
        .show();

    match handle {
        Ok(h) => {
            let id = h.id();
            thread::spawn(move || {
                let action_tx_clone = action_tx.clone();
                let response_res = h.wait_for_response(move |response: &NotificationResponse| {
                    let result = match response {
                        NotificationResponse::Action(key) => match key.as_str() {
                            "continue" => IdleWarningResult::Continue,
                            "pause" => IdleWarningResult::Pause,
                            _ => IdleWarningResult::Ignore,
                        },
                        NotificationResponse::Closed(CloseReason::Expired) => {
                            tracing::info!("Idle warning notification expired (timed out)");
                            IdleWarningResult::Ignore
                        }
                        _ => IdleWarningResult::Ignore,
                    };
                    if let Err(e) = action_tx_clone.send(result) {
                        tracing::error!("Failed to send idle warning result: {:?}", e);
                    }
                });

                if let Err(e) = response_res {
                    tracing::error!("Error waiting for idle warning response: {:?}", e);
                    let _ = action_tx.send(IdleWarningResult::Ignore);
                }
            });
            Some(id)
        }
        Err(e) => {
            tracing::error!("Failed to display idle warning notification: {:?}", e);
            let _ = action_tx.send(IdleWarningResult::Ignore);
            None
        }
    }
}

/// Fallback that preserves the auto-pause timeout while notifications are unsupported.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn show_idle_warning(
    _idle_time_str: String,
    timeout_seconds: u32,
    action_tx: Sender<IdleWarningResult>,
) -> Option<u32> {
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(timeout_seconds as u64));
        let _ = action_tx.send(IdleWarningResult::Ignore);
    });
    None
}

/// Shows the resume prompt notification. Blocks in a separate thread,
/// sending the outcome to `action_tx`. Returns the notification ID if successful.
#[cfg(target_os = "linux")]
pub fn show_resume_prompt(
    inactive_time_str: String,
    action_tx: Sender<ResumePromptResult>,
) -> Option<u32> {
    let handle = Notification::new()
        .summary("Resume Timer?")
        .body(&format!(
            "Activity resumed. You were inactive for {}.\nDo you want to resume the timer?",
            inactive_time_str
        ))
        .action("resume", "Resume Timer")
        .action("remain", "Remain Paused")
        .timeout(Timeout::Never)
        .show();

    match handle {
        Ok(h) => {
            let id = h.id();
            thread::spawn(move || {
                let action_tx_clone = action_tx.clone();
                let response_res = h.wait_for_response(move |response: &NotificationResponse| {
                    let result = match response {
                        NotificationResponse::Action(key) => match key.as_str() {
                            "resume" => ResumePromptResult::Resume,
                            _ => ResumePromptResult::RemainPaused,
                        },
                        _ => ResumePromptResult::RemainPaused,
                    };
                    if let Err(e) = action_tx_clone.send(result) {
                        tracing::error!("Failed to send resume prompt result: {:?}", e);
                    }
                });

                if let Err(e) = response_res {
                    tracing::error!("Error waiting for resume prompt response: {:?}", e);
                    let _ = action_tx.send(ResumePromptResult::RemainPaused);
                }
            });
            Some(id)
        }
        Err(e) => {
            tracing::error!("Failed to display resume prompt notification: {:?}", e);
            let _ = action_tx.send(ResumePromptResult::RemainPaused);
            None
        }
    }
}

/// Fallback that keeps the timer paused when resume prompts are unsupported.
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn show_resume_prompt(
    _inactive_time_str: String,
    action_tx: Sender<ResumePromptResult>,
) -> Option<u32> {
    let _ = action_tx.send(ResumePromptResult::RemainPaused);
    None
}

/// Closes a notification programmatically by sending a CloseNotification message via D-Bus.
#[cfg(target_os = "linux")]
pub fn close_notification(id: u32) {
    if let Ok(conn) = dbus::ffidisp::Connection::new_session()
        && let Ok(mut msg) = dbus::Message::new_method_call(
            "org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
            "CloseNotification",
        )
    {
        msg.append_items(&[id.into()]);
        let _ = conn.send(msg);
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn close_notification(_id: u32) {}

#[cfg(target_os = "windows")]
mod win {
    use super::{IdleWarningResult, ResumePromptResult};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::mpsc::Sender;
    use std::sync::{Arc, Mutex, OnceLock};
    use std::thread;
    use std::time::Duration;
    use tauri_winrt_notification::{
        Duration as ToastDuration, Scenario, Toast, ToastDismissalReason,
    };

    const APP_ID: &str = "WorkTimer";

    static NEXT_ID: AtomicU32 = AtomicU32::new(1);
    static TOKENS: OnceLock<Mutex<HashMap<u32, Arc<AtomicBool>>>> = OnceLock::new();

    fn token_map() -> &'static Mutex<HashMap<u32, Arc<AtomicBool>>> {
        TOKENS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn register() -> (u32, Arc<AtomicBool>) {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let token = Arc::new(AtomicBool::new(true));
        token_map().lock().unwrap().insert(id, token.clone());
        (id, token)
    }

    fn claim(token: &Arc<AtomicBool>) -> bool {
        token
            .compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    pub fn close_notification(id: u32) {
        let mut map = token_map().lock().unwrap();
        if let Some(token) = map.remove(&id) {
            token.store(false, Ordering::Relaxed);
        }
    }

    pub fn show_simple(summary: &str, body: &str) {
        if let Err(err) = Toast::new(APP_ID)
            .title(summary)
            .text1(body)
            .duration(ToastDuration::Short)
            .show()
        {
            tracing::error!("Failed to show Windows notification: {err:?}");
        }
    }

    pub fn show_idle_warning(
        idle_time_str: String,
        timeout_seconds: u32,
        action_tx: Sender<IdleWarningResult>,
    ) -> Option<u32> {
        let (id, token) = register();

        let activated_token = token.clone();
        let activated_tx = action_tx.clone();
        let dismissed_token = token.clone();
        let dismissed_tx = action_tx.clone();
        let timeout_token = token.clone();
        let timeout_tx = action_tx.clone();
        let error_tx = action_tx;

        let toast = Toast::new(APP_ID)
            .title("Idle Warning")
            .text1(&format!(
                "You have been idle for {}. Are you still working?",
                idle_time_str
            ))
            .add_button("Continue Working", "continue")
            .add_button("Pause Timer", "pause")
            .duration(ToastDuration::Long)
            .on_activated(move |action| {
                if claim(&activated_token) {
                    let result = match action.as_deref() {
                        Some("continue") => IdleWarningResult::Continue,
                        Some("pause") => IdleWarningResult::Pause,
                        _ => IdleWarningResult::Ignore,
                    };
                    let _ = activated_tx.send(result);
                }
                Ok(())
            })
            .on_dismissed(move |reason| {
                // Let the fallback timer handle expiry so the configured timeout is preserved.
                if !matches!(reason, Some(ToastDismissalReason::TimedOut))
                    && claim(&dismissed_token)
                {
                    let _ = dismissed_tx.send(IdleWarningResult::Ignore);
                }
                Ok(())
            });

        thread::spawn(move || {
            thread::sleep(Duration::from_secs(timeout_seconds as u64));
            if claim(&timeout_token) {
                let _ = timeout_tx.send(IdleWarningResult::Ignore);
            }
        });

        match toast.show() {
            Ok(()) => Some(id),
            Err(err) => {
                tracing::error!("Failed to show idle warning notification: {err:?}");
                token_map().lock().unwrap().remove(&id);
                if claim(&token) {
                    let _ = error_tx.send(IdleWarningResult::Ignore);
                }
                None
            }
        }
    }

    pub fn show_resume_prompt(
        inactive_time_str: String,
        action_tx: Sender<ResumePromptResult>,
    ) -> Option<u32> {
        let (id, token) = register();

        let activated_token = token.clone();
        let activated_tx = action_tx.clone();
        let dismissed_token = token.clone();
        let dismissed_tx = action_tx.clone();
        let error_tx = action_tx;

        let toast = Toast::new(APP_ID)
            .title("Resume Timer?")
            .text1(&format!(
                "Activity resumed. You were inactive for {}.\nDo you want to resume the timer?",
                inactive_time_str
            ))
            .add_button("Resume Timer", "resume")
            .add_button("Remain Paused", "remain")
            .scenario(Scenario::Reminder)
            .on_activated(move |action| {
                if claim(&activated_token) {
                    let result = match action.as_deref() {
                        Some("resume") => ResumePromptResult::Resume,
                        _ => ResumePromptResult::RemainPaused,
                    };
                    let _ = activated_tx.send(result);
                }
                Ok(())
            })
            .on_dismissed(move |_reason| {
                if claim(&dismissed_token) {
                    let _ = dismissed_tx.send(ResumePromptResult::RemainPaused);
                }
                Ok(())
            });

        match toast.show() {
            Ok(()) => Some(id),
            Err(err) => {
                tracing::error!("Failed to show resume prompt notification: {err:?}");
                token_map().lock().unwrap().remove(&id);
                if claim(&token) {
                    let _ = error_tx.send(ResumePromptResult::RemainPaused);
                }
                None
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub use win::{close_notification, show_idle_warning, show_resume_prompt, show_simple};
