use crate::database::Database;
use anyhow::{Result, bail};
use chrono::Utc;
use serde::{Deserialize, Serialize};

/// The states of the timer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimerState {
    Idle,
    Running,
    Paused,
    Stopped,
}

/// The core timer struct managing states and transition validation.
pub struct Timer {
    state: TimerState,
    current_session_id: Option<i64>,
}

impl Timer {
    /// Instantiates a new Timer, recovering any dangling active session state from the database.
    pub fn new(db: &Database) -> Result<Self> {
        let mut state = TimerState::Idle;
        let mut current_session_id = None;

        if let Some(session) = db.get_last_session()? {
            if session.ended_at.is_none() {
                let last_activity = db.get_session_last_activity(session.id)?;
                let now = Utc::now();

                let local_now = chrono::Local::now();
                let last_act_local = last_activity.with_timezone(&chrono::Local);
                let diff_day = last_act_local.date_naive() != local_now.date_naive();
                let gap_seconds = (now - last_activity).num_seconds();

                // If gap is >= 6 hours, or is different day with >= 2 hours gap: auto-close
                if gap_seconds >= 6 * 3600 || (diff_day && gap_seconds >= 2 * 3600) {
                    tracing::info!(
                        "Dangling session {} found from different day or large gap (gap: {}s, diff_day: {}). Auto-stopping at last activity time {:?}",
                        session.id,
                        gap_seconds,
                        diff_day,
                        last_activity
                    );
                    db.log_event(session.id, "STOP", last_activity)?;
                    db.end_session(session.id, last_activity)?;
                    state = TimerState::Stopped;
                } else {
                    current_session_id = Some(session.id);
                    let last_event_type = db.get_last_event_type(session.id)?;
                    match last_event_type.as_deref() {
                        Some("PAUSE") | Some("AUTO_PAUSE") => {
                            state = TimerState::Paused;
                            tracing::info!(
                                "Recovered active session {} in PAUSED state (was already paused)",
                                session.id
                            );
                        }
                        _ => {
                            // The session was RUNNING when the app or system stopped.
                            // If gap_seconds > 120s (more than 2 missed heartbeats),
                            // do NOT count the offline downtime as active work.
                            // Retroactively auto-pause at last_activity and recover in PAUSED state.
                            if gap_seconds > 120 {
                                tracing::info!(
                                    "Recovered active session {} with inactive downtime gap of {}s (>120s). Retroactively auto-pausing at last activity time {:?}",
                                    session.id,
                                    gap_seconds,
                                    last_activity
                                );
                                db.log_event(session.id, "AUTO_PAUSE", last_activity)?;
                                state = TimerState::Paused;
                            } else {
                                state = TimerState::Running;
                                tracing::info!(
                                    "Recovered active session {} in RUNNING state (short gap: {}s <= 120s)",
                                    session.id,
                                    gap_seconds
                                );
                            }
                        }
                    }
                }
            } else {
                state = TimerState::Stopped;
                tracing::info!(
                    "Last session {} was closed. Starting in STOPPED state.",
                    session.id
                );
            }
        } else {
            tracing::info!("No existing session found. Starting in IDLE state.");
        }

        Ok(Self {
            state,
            current_session_id,
        })
    }

    /// Returns the current state of the timer.
    pub fn state(&self) -> TimerState {
        self.state
    }

    /// Returns the active session ID if any.
    pub fn current_session_id(&self) -> Option<i64> {
        self.current_session_id
    }

    /// Starts a new timer session. Valid from `Idle` or `Stopped`.
    pub fn start(&mut self, db: &Database) -> Result<()> {
        match self.state {
            TimerState::Idle | TimerState::Stopped => {
                let now = Utc::now();
                let session_id = db.create_session(now)?;
                db.log_event(session_id, "START", now)?;
                self.current_session_id = Some(session_id);
                self.state = TimerState::Running;
                tracing::info!("Timer started (session {})", session_id);
                Ok(())
            }
            _ => bail!("Cannot start timer from state: {:?}", self.state),
        }
    }

    /// Pauses the running timer session. Valid from `Running`.
    pub fn pause(&mut self, db: &Database, is_auto: bool) -> Result<()> {
        match self.state {
            TimerState::Running => {
                let session_id = self.current_session_id.ok_or_else(|| {
                    anyhow::anyhow!(
                        "Internal Error: Current session ID is missing in Running state"
                    )
                })?;
                let now = Utc::now();
                let event = if is_auto { "AUTO_PAUSE" } else { "PAUSE" };
                db.log_event(session_id, event, now)?;
                self.state = TimerState::Paused;
                tracing::info!("Timer paused ({}, session {})", event, session_id);
                Ok(())
            }
            _ => bail!("Cannot pause timer from state: {:?}", self.state),
        }
    }

    /// Resumes a paused timer session. Valid from `Paused`.
    pub fn resume(&mut self, db: &Database) -> Result<()> {
        match self.state {
            TimerState::Paused => {
                let session_id = self.current_session_id.ok_or_else(|| {
                    anyhow::anyhow!("Internal Error: Current session ID is missing in Paused state")
                })?;
                let now = Utc::now();
                db.log_event(session_id, "RESUME", now)?;
                self.state = TimerState::Running;
                tracing::info!("Timer resumed (session {})", session_id);
                Ok(())
            }
            _ => bail!("Cannot resume timer from state: {:?}", self.state),
        }
    }

    /// Stops the timer session. Valid from `Running` or `Paused`.
    pub fn stop(&mut self, db: &Database) -> Result<()> {
        match self.state {
            TimerState::Running | TimerState::Paused => {
                let session_id = self.current_session_id.ok_or_else(|| {
                    anyhow::anyhow!(
                        "Internal Error: Current session ID is missing in {:?} state",
                        self.state
                    )
                })?;
                let now = Utc::now();
                db.log_event(session_id, "STOP", now)?;
                db.end_session(session_id, now)?;
                self.current_session_id = None;
                self.state = TimerState::Stopped;
                tracing::info!("Timer stopped (session {})", session_id);
                Ok(())
            }
            _ => bail!("Cannot stop timer from state: {:?}", self.state),
        }
    }

    /// Retroactively stops the timer session at the given timestamp.
    pub fn stop_retroactive(
        &mut self,
        db: &Database,
        ended_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<()> {
        match self.state {
            TimerState::Running | TimerState::Paused => {
                let session_id = self.current_session_id.ok_or_else(|| {
                    anyhow::anyhow!(
                        "Internal Error: Current session ID is missing in {:?} state",
                        self.state
                    )
                })?;
                db.log_event(session_id, "STOP", ended_at)?;
                db.end_session(session_id, ended_at)?;
                self.current_session_id = None;
                self.state = TimerState::Stopped;
                tracing::info!(
                    "Timer stopped retroactively at {:?} (session {})",
                    ended_at,
                    session_id
                );
                Ok(())
            }
            _ => bail!("Cannot stop timer from state: {:?}", self.state),
        }
    }

    /// Retroactively pauses the running timer session at the given timestamp.
    pub fn pause_retroactive(
        &mut self,
        db: &Database,
        is_auto: bool,
        paused_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<()> {
        match self.state {
            TimerState::Running => {
                let session_id = self.current_session_id.ok_or_else(|| {
                    anyhow::anyhow!(
                        "Internal Error: Current session ID is missing in Running state"
                    )
                })?;
                let event = if is_auto { "AUTO_PAUSE" } else { "PAUSE" };
                db.log_event(session_id, event, paused_at)?;
                self.state = TimerState::Paused;
                tracing::info!(
                    "Timer paused retroactively at {:?} ({}, session {})",
                    paused_at,
                    event,
                    session_id
                );
                Ok(())
            }
            _ => bail!("Cannot pause timer from state: {:?}", self.state),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_timer_transitions_and_db() -> Result<()> {
        let db = Database::in_memory()?;
        let mut timer = Timer::new(&db)?;

        // 1. Initial state
        assert_eq!(timer.state(), TimerState::Idle);
        assert_eq!(timer.current_session_id(), None);

        // 2. Start
        timer.start(&db)?;
        assert_eq!(timer.state(), TimerState::Running);
        let session_id = timer.current_session_id().unwrap();

        // Check DB has an active session
        let last_session = db.get_last_session()?.unwrap();
        assert_eq!(last_session.id, session_id);
        assert!(last_session.ended_at.is_none());
        assert_eq!(db.get_last_event_type(session_id)?.unwrap(), "START");

        // 3. Pause
        timer.pause(&db, false)?;
        assert_eq!(timer.state(), TimerState::Paused);
        assert_eq!(db.get_last_event_type(session_id)?.unwrap(), "PAUSE");

        // 4. Resume
        timer.resume(&db)?;
        assert_eq!(timer.state(), TimerState::Running);
        assert_eq!(db.get_last_event_type(session_id)?.unwrap(), "RESUME");

        // 5. Stop
        timer.stop(&db)?;
        assert_eq!(timer.state(), TimerState::Stopped);
        assert_eq!(timer.current_session_id(), None);

        // Check DB session is ended
        let last_session = db.get_last_session()?.unwrap();
        assert!(last_session.ended_at.is_some());
        assert_eq!(db.get_last_event_type(session_id)?.unwrap(), "STOP");

        Ok(())
    }

    #[test]
    fn test_invalid_transitions() -> Result<()> {
        let db = Database::in_memory()?;
        let mut timer = Timer::new(&db)?;

        // Cannot pause from Idle
        assert!(timer.pause(&db, false).is_err());
        // Cannot resume from Idle
        assert!(timer.resume(&db).is_err());
        // Cannot stop from Idle
        assert!(timer.stop(&db).is_err());

        timer.start(&db)?;
        // Cannot start again while running
        assert!(timer.start(&db).is_err());
        // Cannot resume while running
        assert!(timer.resume(&db).is_err());

        timer.pause(&db, false)?;
        // Cannot pause again while paused
        assert!(timer.pause(&db, false).is_err());
        // Cannot start while paused
        assert!(timer.start(&db).is_err());

        Ok(())
    }

    #[test]
    fn test_state_recovery() -> Result<()> {
        let db = Database::in_memory()?;

        // Start and pause a session
        {
            let mut timer = Timer::new(&db)?;
            timer.start(&db)?;
            timer.pause(&db, true)?; // Auto pause
        }

        // Recover state - should be Paused
        {
            let timer = Timer::new(&db)?;
            assert_eq!(timer.state(), TimerState::Paused);
            assert!(timer.current_session_id().is_some());
        }

        // Resume and leave running (e.g. application closed unexpectedly)
        {
            let mut timer = Timer::new(&db)?;
            timer.resume(&db)?;
        }

        // Recover state - should be Running
        {
            let timer = Timer::new(&db)?;
            assert_eq!(timer.state(), TimerState::Running);
        }

        // Stop session
        {
            let mut timer = Timer::new(&db)?;
            timer.stop(&db)?;
        }

        // Recover state - should be Stopped
        {
            let timer = Timer::new(&db)?;
            assert_eq!(timer.state(), TimerState::Stopped);
            assert!(timer.current_session_id().is_none());
        }

        Ok(())
    }

    #[test]
    fn test_state_recovery_dangling_gap() -> Result<()> {
        let db = Database::in_memory()?;

        // Start a session and update heartbeat to 7 hours ago
        let session_id = db.create_session(Utc::now() - chrono::Duration::try_hours(7).unwrap())?;
        db.log_event(
            session_id,
            "START",
            Utc::now() - chrono::Duration::try_hours(7).unwrap(),
        )?;
        db.update_session_heartbeat(
            session_id,
            Utc::now() - chrono::Duration::try_hours(7).unwrap(),
        )?;

        // Instantiate timer - should auto-stop the dangling session at the heartbeat time
        let timer = Timer::new(&db)?;
        assert_eq!(timer.state(), TimerState::Stopped);
        assert!(timer.current_session_id().is_none());

        // Check database
        let last_session = db.get_last_session()?.unwrap();
        assert!(last_session.ended_at.is_some());
        assert_eq!(db.get_last_event_type(session_id)?.unwrap(), "STOP");

        Ok(())
    }

    #[test]
    fn test_recovery_short_gap_stays_running() -> Result<()> {
        let db = Database::in_memory()?;

        // Start session 60s ago with heartbeat 60s ago (<= 120s)
        let past = Utc::now() - chrono::Duration::try_seconds(60).unwrap();
        let session_id = db.create_session(past)?;
        db.log_event(session_id, "START", past)?;
        db.update_session_heartbeat(session_id, past)?;

        let timer = Timer::new(&db)?;
        assert_eq!(timer.state(), TimerState::Running);
        assert_eq!(timer.current_session_id(), Some(session_id));
        // No new events should have been added
        assert_eq!(db.get_last_event_type(session_id)?.unwrap(), "START");

        Ok(())
    }

    #[test]
    fn test_recovery_moderate_gap_auto_pauses() -> Result<()> {
        let db = Database::in_memory()?;

        // Start session 2 hours ago, last heartbeat 1 hour ago (3600s gap, > 120s and < 6h)
        let start_time = Utc::now() - chrono::Duration::try_hours(2).unwrap();
        let heartbeat_time = Utc::now() - chrono::Duration::try_hours(1).unwrap();

        let session_id = db.create_session(start_time)?;
        db.log_event(session_id, "START", start_time)?;
        db.update_session_heartbeat(session_id, heartbeat_time)?;

        // Timer recovers: should retroactively pause at heartbeat_time and state should be Paused
        let timer = Timer::new(&db)?;
        assert_eq!(timer.state(), TimerState::Paused);
        assert_eq!(timer.current_session_id(), Some(session_id));

        // Verify AUTO_PAUSE event was recorded at heartbeat_time
        assert_eq!(db.get_last_event_type(session_id)?.unwrap(), "AUTO_PAUSE");

        // Verify elapsed active time is approximately 1 hour (from 2h ago to 1h ago), NOT 2 hours!
        let elapsed = db.get_session_elapsed_time(session_id)?;
        let expected = std::time::Duration::from_secs(3600);
        let diff = elapsed.abs_diff(expected);
        assert!(diff < std::time::Duration::from_secs(2));

        Ok(())
    }

    #[test]
    fn test_recovery_clean_pause_retains_paused() -> Result<()> {
        let db = Database::in_memory()?;

        // Session was explicitly paused 1 hour ago
        let start_time = Utc::now() - chrono::Duration::try_hours(2).unwrap();
        let pause_time = Utc::now() - chrono::Duration::try_hours(1).unwrap();

        let session_id = db.create_session(start_time)?;
        db.log_event(session_id, "START", start_time)?;
        db.log_event(session_id, "PAUSE", pause_time)?;
        db.update_session_heartbeat(session_id, pause_time)?;

        // Timer recovers: should remain Paused without adding duplicate pause events
        let timer = Timer::new(&db)?;
        assert_eq!(timer.state(), TimerState::Paused);
        assert_eq!(timer.current_session_id(), Some(session_id));
        assert_eq!(db.get_last_event_type(session_id)?.unwrap(), "PAUSE");

        Ok(())
    }

    #[test]
    fn test_recovery_clean_stop_retains_stopped() -> Result<()> {
        let db = Database::in_memory()?;

        let start_time = Utc::now() - chrono::Duration::try_hours(2).unwrap();
        let stop_time = Utc::now() - chrono::Duration::try_hours(1).unwrap();

        let session_id = db.create_session(start_time)?;
        db.log_event(session_id, "START", start_time)?;
        db.log_event(session_id, "STOP", stop_time)?;
        db.end_session(session_id, stop_time)?;

        let timer = Timer::new(&db)?;
        assert_eq!(timer.state(), TimerState::Stopped);
        assert_eq!(timer.current_session_id(), None);

        Ok(())
    }
}
