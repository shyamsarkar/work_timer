use crate::config::Config;
use crate::database::Database;
use crate::idle::{IdleAction, IdleMonitor, IdleState, evaluate_idle_duration};
use crate::ipc::{IpcCommand, IpcResponse, IpcServerHandle, process_ipc_command};
use crate::notifications::{self, IdleWarningResult, ResumePromptResult};
use crate::timer::{Timer, TimerState};
use crate::tray::{TrayEvent, TrayHandle};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;
use tracing::{error, info};

/// Unified application events handled by the main state machine loop.
#[derive(Debug)]
pub enum AppEvent {
    Tray(TrayEvent),
    IdleTime(Duration),
    IdleWarning(IdleWarningResult),
    ResumePrompt(ResumePromptResult),
    IpcCommand {
        command: IpcCommand,
        reply_tx: Sender<IpcResponse>,
    },
    Tick,
}

/// Holds and coordinates all shared state and background threads.
pub struct AppState {
    db: Database,
    timer: Timer,
    event_tx: Sender<AppEvent>,
    event_rx: Receiver<AppEvent>,
    tray_handle: Option<TrayHandle>,
    idle_state: IdleState,
    peak_idle_duration: Duration,
    last_heartbeat_update: Option<DateTime<Utc>>,
    active_resume_prompt_id: Option<u32>,
    active_idle_warning_id: Option<u32>,
    today_elapsed_base: Duration,
    current_run_started_at: Option<DateTime<Utc>>,
    last_day: chrono::NaiveDate,
    _ipc_handle: Option<IpcServerHandle>,
}

impl AppState {
    /// Creates a new AppState instance.
    pub fn new(db: Database) -> Result<Self> {
        let timer = Timer::new(&db).context("Failed to initialize timer state")?;
        let (event_tx, event_rx) = channel();

        let mut idle_state = IdleState::Stopped;
        match timer.state() {
            TimerState::Running => {
                idle_state = IdleState::Monitoring;
            }
            TimerState::Paused => {
                idle_state = IdleState::ManualPaused;
            }
            _ => {}
        }

        // Initialize heartbeat tracker from database if there's an active session
        let mut last_heartbeat_update = None;
        if let Some(session_id) = timer.current_session_id()
            && let Ok(last_act) = db.get_session_last_activity(session_id)
        {
            last_heartbeat_update = Some(last_act);
        }

        let local_now = chrono::Local::now();
        let last_day = local_now.date_naive();
        let today_elapsed_base = db.get_today_elapsed_time().unwrap_or(Duration::ZERO);
        let current_run_started_at = if timer.state() == TimerState::Running {
            Some(Utc::now())
        } else {
            None
        };

        Ok(Self {
            db,
            timer,
            event_tx,
            event_rx,
            tray_handle: None,
            idle_state,
            peak_idle_duration: Duration::ZERO,
            last_heartbeat_update,
            active_resume_prompt_id: None,
            active_idle_warning_id: None,
            today_elapsed_base,
            current_run_started_at,
            last_day,
            _ipc_handle: None,
        })
    }

    /// Gets a sender clone for the unified event channel.
    #[allow(dead_code)]
    pub fn event_tx(&self) -> Sender<AppEvent> {
        self.event_tx.clone()
    }

    /// Calculates today's active work time dynamically from cached base and continuous running time.
    fn get_current_today_elapsed(&self, now: DateTime<Utc>) -> Duration {
        if self.timer.state() == TimerState::Running
            && let Some(run_start) = self.current_run_started_at
            && now > run_start
        {
            let run_dur = (now - run_start).to_std().unwrap_or(Duration::ZERO);
            return self.today_elapsed_base + run_dur;
        }
        self.today_elapsed_base
    }

    /// Re-syncs the today_elapsed_base against the SQLite database.
    fn refresh_today_elapsed_base(&mut self) {
        self.today_elapsed_base = self.db.get_today_elapsed_time().unwrap_or(Duration::ZERO);
        if self.timer.state() == TimerState::Running {
            self.current_run_started_at = Some(Utc::now());
        } else {
            self.current_run_started_at = None;
        }
    }

    /// Starts the main event loop, initializing the tray interface and blocking until shutdown.
    pub fn run(&mut self, config: Config) -> Result<()> {
        info!("Starting main application event loop");

        // 1. Set up the IPC server for CLI communication
        match crate::ipc::start_server(self.event_tx.clone()) {
            Ok(handle) => {
                self._ipc_handle = Some(handle);
            }
            Err(e) => {
                error!("Failed to start IPC server: {:?}", e);
            }
        }

        // 2. Set up the system tray event channel
        let (tray_tx, tray_rx) = channel();
        let app_tx = self.event_tx.clone();

        // Spawn a thread to bridge TrayEvents into unified AppEvents
        std::thread::spawn(move || {
            while let Ok(tray_event) = tray_rx.recv() {
                if let Err(e) = app_tx.send(AppEvent::Tray(tray_event)) {
                    error!("Failed to forward tray event: {:?}", e);
                    break;
                }
            }
        });

        // Initialize and start the system tray
        let tray_handle = crate::tray::spawn(self.timer.state(), tray_tx);
        self.tray_handle = Some(tray_handle);
        self.sync_tray_ui();

        // Spawn a thread to send a Tick event every second
        let tick_tx = self.event_tx.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(1));
                if tick_tx.send(AppEvent::Tick).is_err() {
                    break; // main thread hung up
                }
            }
        });

        // 3. Set up X11 IdleMonitor if display environment is present
        let mut has_idle_monitor = false;
        let monitor = match IdleMonitor::new() {
            Ok(m) => {
                has_idle_monitor = true;
                Some(m)
            }
            Err(e) => {
                error!("X11 IdleMonitor initialization failed: {:?}", e);
                error!("Idle detection will be disabled.");
                None
            }
        };

        // Spawn the idle monitor sensor thread (checks every 5 seconds)
        if has_idle_monitor {
            let monitor = monitor.unwrap();
            let idle_tx = self.event_tx.clone();
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_secs(5));
                    match monitor.get_idle_time() {
                        Ok(idle_time) => {
                            if idle_tx.send(AppEvent::IdleTime(idle_time)).is_err() {
                                break; // main thread hung up
                            }
                        }
                        Err(e) => {
                            error!("Error querying idle time from X11: {:?}", e);
                        }
                    }
                }
            });
        }

        // Main event loop
        while let Ok(event) = self.event_rx.recv() {
            match event {
                AppEvent::Tray(tray_event) => {
                    info!("Received tray event: {:?}", tray_event);
                    match tray_event {
                        TrayEvent::Start => match self.timer.start(&self.db) {
                            Ok(()) => {
                                self.idle_state = IdleState::Monitoring;
                                self.last_heartbeat_update = Some(Utc::now());
                                self.refresh_today_elapsed_base();
                                notifications::show_simple(
                                    "Timer Started",
                                    "The work session has started.",
                                );
                            }
                            Err(e) => error!("Failed to start timer from tray: {:?}", e),
                        },
                        TrayEvent::Pause => match self.timer.pause(&self.db, false) {
                            Ok(()) => {
                                self.idle_state = IdleState::ManualPaused;
                                self.last_heartbeat_update = Some(Utc::now());
                                self.close_active_idle_warning();
                                self.refresh_today_elapsed_base();
                                notifications::show_simple(
                                    "Timer Paused",
                                    "The work session has been paused.",
                                );
                            }
                            Err(e) => error!("Failed to pause timer from tray: {:?}", e),
                        },
                        TrayEvent::Resume => match self.timer.resume(&self.db) {
                            Ok(()) => {
                                self.idle_state = IdleState::Monitoring;
                                self.last_heartbeat_update = Some(Utc::now());
                                self.close_active_resume_prompt();
                                self.refresh_today_elapsed_base();
                                notifications::show_simple(
                                    "Timer Resumed",
                                    "The work session has resumed.",
                                );
                            }
                            Err(e) => error!("Failed to resume timer from tray: {:?}", e),
                        },
                        TrayEvent::Stop => match self.timer.stop(&self.db) {
                            Ok(()) => {
                                self.idle_state = IdleState::Stopped;
                                self.last_heartbeat_update = None;
                                self.close_active_idle_warning();
                                self.close_active_resume_prompt();
                                self.refresh_today_elapsed_base();
                                notifications::show_simple(
                                    "Timer Stopped",
                                    "The work session has been stopped.",
                                );
                            }
                            Err(e) => error!("Failed to stop timer from tray: {:?}", e),
                        },
                        TrayEvent::Exit => {
                            info!("Exit requested from tray context menu");
                            if matches!(
                                self.timer.state(),
                                TimerState::Running | TimerState::Paused
                            ) {
                                let _ = self.timer.stop(&self.db);
                            }
                            if let Some(ref handle) = self.tray_handle {
                                handle.shutdown();
                            }
                            break;
                        }
                    }

                    // Update the tray UI to match the new state
                    self.sync_tray_ui();
                }

                AppEvent::IpcCommand { command, reply_tx } => {
                    info!("Received IPC command: {:?}", command);
                    let current_elapsed = self.get_current_today_elapsed(Utc::now());
                    let resp =
                        process_ipc_command(&mut self.timer, &self.db, command, current_elapsed);

                    if resp.success {
                        match command {
                            IpcCommand::Start | IpcCommand::Resume => {
                                self.idle_state = IdleState::Monitoring;
                                self.last_heartbeat_update = Some(Utc::now());
                                self.close_active_resume_prompt();
                                self.refresh_today_elapsed_base();
                                let msg = if command == IpcCommand::Start {
                                    "The work session has started."
                                } else {
                                    "The work session has resumed."
                                };
                                notifications::show_simple("Timer Active", msg);
                            }
                            IpcCommand::Pause | IpcCommand::AutoPause => {
                                self.idle_state = if command == IpcCommand::AutoPause {
                                    IdleState::AutoPaused
                                } else {
                                    IdleState::ManualPaused
                                };
                                self.last_heartbeat_update = Some(Utc::now());
                                self.close_active_idle_warning();
                                self.refresh_today_elapsed_base();
                                notifications::show_simple(
                                    "Timer Paused",
                                    "The work session has been paused.",
                                );
                            }
                            IpcCommand::Stop => {
                                self.idle_state = IdleState::Stopped;
                                self.last_heartbeat_update = None;
                                self.close_active_idle_warning();
                                self.close_active_resume_prompt();
                                self.refresh_today_elapsed_base();
                                notifications::show_simple(
                                    "Timer Stopped",
                                    "The work session has been stopped.",
                                );
                            }
                            IpcCommand::Status => {}
                        }
                        self.sync_tray_ui();
                    }

                    let _ = reply_tx.send(resp);
                }

                AppEvent::Tick => {
                    let now = Utc::now();
                    let local_now = chrono::Local::now();
                    let current_day = local_now.date_naive();

                    // Midnight day rollover
                    if current_day != self.last_day {
                        self.last_day = current_day;
                        self.refresh_today_elapsed_base();
                    }

                    if self.timer.state() == TimerState::Running {
                        let mut gap_handled = false;
                        if let Some(last_heartbeat) = self.last_heartbeat_update {
                            let gap_seconds = (now - last_heartbeat).num_seconds();
                            if gap_seconds >= 300 {
                                // 5 minutes inactivity/suspension gap threshold
                                info!(
                                    "Gap of {} seconds detected while timer is running.",
                                    gap_seconds
                                );

                                let last_act_local = last_heartbeat.with_timezone(&chrono::Local);
                                let diff_day =
                                    last_act_local.date_naive() != local_now.date_naive();

                                if diff_day && gap_seconds >= 6 * 3600 {
                                    info!(
                                        "Overnight/large gap detected. Auto-stopping session retroactively at last heartbeat {:?}",
                                        last_heartbeat
                                    );
                                    if let Err(e) =
                                        self.timer.stop_retroactive(&self.db, last_heartbeat)
                                    {
                                        error!("Failed to retroactively stop timer: {:?}", e);
                                    } else {
                                        self.idle_state = IdleState::Stopped;
                                        self.last_heartbeat_update = None;
                                        self.refresh_today_elapsed_base();
                                        notifications::show_simple(
                                            "Timer Stopped",
                                            "The session has been stopped due to inactivity.",
                                        );
                                        self.sync_tray_ui();
                                        gap_handled = true;
                                    }
                                } else {
                                    info!(
                                        "Short/same-day gap detected. Auto-pausing session retroactively at last heartbeat {:?}",
                                        last_heartbeat
                                    );
                                    if let Err(e) =
                                        self.timer.pause_retroactive(&self.db, true, last_heartbeat)
                                    {
                                        error!("Failed to retroactively pause timer: {:?}", e);
                                    } else {
                                        self.idle_state = IdleState::ResumePrompted;
                                        self.last_heartbeat_update = Some(last_heartbeat);
                                        self.refresh_today_elapsed_base();
                                        self.sync_tray_ui();

                                        let inactive_duration = (now - last_heartbeat)
                                            .to_std()
                                            .unwrap_or(Duration::ZERO);
                                        let inactive_time_str =
                                            format_duration_friendly(inactive_duration);

                                        let resume_tx = self.event_tx.clone();
                                        let (resp_tx, resp_rx) = channel();

                                        std::thread::spawn(move || {
                                            if let Ok(res) = resp_rx.recv() {
                                                let _ = resume_tx.send(AppEvent::ResumePrompt(res));
                                            }
                                        });

                                        self.active_resume_prompt_id =
                                            notifications::show_resume_prompt(
                                                inactive_time_str,
                                                resp_tx,
                                            );
                                        gap_handled = true;
                                    }
                                }
                            }
                        }

                        if !gap_handled {
                            let should_update_heartbeat = self
                                .last_heartbeat_update
                                .is_none_or(|last| (now - last).num_seconds() >= 60);

                            if should_update_heartbeat
                                && let Some(session_id) = self.timer.current_session_id()
                            {
                                if let Err(e) = self.db.update_session_heartbeat(session_id, now) {
                                    error!("Failed to update heartbeat: {:?}", e);
                                } else {
                                    self.last_heartbeat_update = Some(now);
                                }
                            }
                        }
                    }

                    // Update the tray UI every tick without expensive SQLite queries
                    self.sync_tray_ui();
                }

                AppEvent::IdleTime(duration) => {
                    let timer_state = self.timer.state();

                    // Track peak idle duration during any non-active phase
                    if timer_state == TimerState::Running && duration > self.peak_idle_duration {
                        self.peak_idle_duration = duration;
                    }

                    if timer_state == TimerState::Running || timer_state == TimerState::Paused {
                        let threshold = Duration::from_secs(config.idle_timeout_minutes * 60);
                        let (new_state, action) =
                            evaluate_idle_duration(self.idle_state, duration, threshold);
                        self.idle_state = new_state;

                        match action {
                            IdleAction::SendWarning(threshold) => {
                                info!(
                                    "User idle duration ({:?}) exceeded threshold ({:?}). Sending warning.",
                                    duration, threshold
                                );
                                let warn_tx = self.event_tx.clone();
                                let (resp_tx, resp_rx) = channel();

                                std::thread::spawn(move || {
                                    if let Ok(res) = resp_rx.recv() {
                                        let _ = warn_tx.send(AppEvent::IdleWarning(res));
                                    }
                                });

                                let idle_time_str = format_duration_friendly(threshold);
                                self.active_idle_warning_id = notifications::show_idle_warning(
                                    idle_time_str,
                                    config.auto_pause_after_notification_seconds as u32,
                                    resp_tx,
                                );
                            }
                            IdleAction::DismissWarning => {
                                info!(
                                    "Activity detected during warning period. Dismissing warning and resetting to Monitoring."
                                );
                                self.close_active_idle_warning();
                                self.peak_idle_duration = Duration::ZERO;
                            }
                            IdleAction::PromptResume => {
                                info!("Activity detected after auto-pause. Prompting to resume.");
                                let inactive_time_str =
                                    format_duration_friendly(self.peak_idle_duration);
                                self.peak_idle_duration = Duration::ZERO;

                                let resume_tx = self.event_tx.clone();
                                let (resp_tx, resp_rx) = channel();

                                std::thread::spawn(move || {
                                    if let Ok(res) = resp_rx.recv() {
                                        let _ = resume_tx.send(AppEvent::ResumePrompt(res));
                                    }
                                });

                                self.active_resume_prompt_id =
                                    notifications::show_resume_prompt(inactive_time_str, resp_tx);
                            }
                            IdleAction::None => {}
                        }
                    }
                }

                AppEvent::IdleWarning(result) => {
                    self.active_idle_warning_id = None;
                    if self.idle_state == IdleState::WarningSent {
                        info!("Idle warning result: {:?}", result);
                        match result {
                            IdleWarningResult::Continue => {
                                self.idle_state = IdleState::Monitoring;
                            }
                            IdleWarningResult::Pause => {
                                if let Ok(()) = self.timer.pause(&self.db, false) {
                                    self.idle_state = IdleState::ManualPaused;
                                    self.last_heartbeat_update = Some(Utc::now());
                                    self.refresh_today_elapsed_base();
                                    self.sync_tray_ui();
                                }
                            }
                            IdleWarningResult::Ignore => {
                                // Auto pause the timer
                                if let Ok(()) = self.timer.pause(&self.db, true) {
                                    self.idle_state = IdleState::AutoPaused;
                                    self.last_heartbeat_update = Some(Utc::now());
                                    self.refresh_today_elapsed_base();
                                    self.sync_tray_ui();
                                    notifications::show_simple(
                                        "Timer Paused Automatically",
                                        "The timer was paused due to inactivity.",
                                    );
                                }
                            }
                        }
                    }
                }

                AppEvent::ResumePrompt(result) => {
                    self.active_resume_prompt_id = None;
                    if self.idle_state == IdleState::ResumePrompted {
                        info!("Resume prompt result: {:?}", result);
                        match result {
                            ResumePromptResult::Resume => {
                                if let Ok(()) = self.timer.resume(&self.db) {
                                    self.idle_state = IdleState::Monitoring;
                                    self.last_heartbeat_update = Some(Utc::now());
                                    self.refresh_today_elapsed_base();
                                    self.sync_tray_ui();
                                    notifications::show_simple(
                                        "Timer Resumed",
                                        "The work session has resumed.",
                                    );
                                }
                            }
                            ResumePromptResult::RemainPaused => {
                                self.idle_state = IdleState::ManualPaused;
                            }
                        }
                    }
                }
            }
        }

        info!("Application event loop terminated");
        Ok(())
    }

    fn close_active_idle_warning(&mut self) {
        if let Some(id) = self.active_idle_warning_id.take() {
            notifications::close_notification(id);
        }
    }

    fn close_active_resume_prompt(&mut self) {
        if let Some(id) = self.active_resume_prompt_id.take() {
            notifications::close_notification(id);
        }
    }

    fn sync_tray_ui(&self) {
        if let Some(ref handle) = self.tray_handle {
            let new_state = self.timer.state();
            let elapsed = self.get_current_today_elapsed(Utc::now());
            handle.update_state(new_state, elapsed);
        }
    }
}

fn format_duration_friendly(d: Duration) -> String {
    let secs = d.as_secs();
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    let rem_secs = secs % 60;

    if hours > 0 {
        if mins > 0 {
            format!("{}h {}m", hours, mins)
        } else {
            format!("{}h", hours)
        }
    } else if mins > 0 {
        if rem_secs > 0 {
            format!("{}m {}s", mins, rem_secs)
        } else {
            format!("{}m", mins)
        }
    } else {
        format!("{}s", rem_secs)
    }
}
