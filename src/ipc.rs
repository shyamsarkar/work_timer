use crate::database::Database;
use crate::state::AppEvent;
use crate::timer::Timer;
use anyhow::{Context, Result, bail};
#[cfg(not(target_os = "windows"))]
use interprocess::local_socket::GenericFilePath;
#[cfg(target_os = "windows")]
use interprocess::local_socket::GenericNamespaced;
use interprocess::local_socket::ListenerOptions;
use interprocess::local_socket::Name;
use interprocess::local_socket::prelude::*;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::mpsc::{Sender, channel};
use std::thread;
use std::time::Duration;

/// IPC commands that can be sent from the CLI to the running tray service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcCommand {
    Start,
    Pause,
    AutoPause,
    Resume,
    Stop,
    Status,
}

impl FromStr for IpcCommand {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "start" => Ok(IpcCommand::Start),
            "pause" => Ok(IpcCommand::Pause),
            "auto-pause" => Ok(IpcCommand::AutoPause),
            "resume" => Ok(IpcCommand::Resume),
            "stop" => Ok(IpcCommand::Stop),
            "status" => Ok(IpcCommand::Status),
            other => bail!("Unknown command '{}'", other),
        }
    }
}

impl fmt::Display for IpcCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IpcCommand::Start => write!(f, "start"),
            IpcCommand::Pause => write!(f, "pause"),
            IpcCommand::AutoPause => write!(f, "auto-pause"),
            IpcCommand::Resume => write!(f, "resume"),
            IpcCommand::Stop => write!(f, "stop"),
            IpcCommand::Status => write!(f, "status"),
        }
    }
}

/// Summary of a session returned in IPC status responses.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: i64,
    pub started_at: String,
    pub ended_at: Option<String>,
}

/// Structured response returned by the tray service over IPC.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IpcResponse {
    pub success: bool,
    pub message: String,
    pub state: Option<String>,
    pub active_session_id: Option<i64>,
    pub last_session: Option<SessionSummary>,
    pub today_elapsed_seconds: Option<u64>,
}

/// Resolves the filesystem path used for the IPC endpoint on Unix-like systems.
#[cfg(not(target_os = "windows"))]
pub fn socket_path() -> Result<PathBuf> {
    let dir = dirs::runtime_dir()
        .or_else(|| dirs::data_dir().map(|d| d.join("worktimer")))
        .or_else(|| dirs::home_dir().map(|h| h.join(".local").join("share").join("worktimer")))
        .context("Could not determine runtime/data directory for IPC socket")?;

    if !dir.exists() {
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("Failed to create socket directory at {:?}", dir))?;
    }

    Ok(dir.join("worktimer.sock"))
}

/// Returns the platform-local socket name used by the CLI and tray service.
fn ipc_name() -> Result<Name<'static>> {
    #[cfg(not(target_os = "windows"))]
    {
        Ok(socket_path()?.to_fs_name::<GenericFilePath>()?)
    }

    #[cfg(target_os = "windows")]
    {
        Ok("worktimer".to_string().to_ns_name::<GenericNamespaced>()?)
    }
}

#[cfg(not(target_os = "windows"))]
fn cleanup_path() -> Result<Option<PathBuf>> {
    Ok(Some(socket_path()?))
}

#[cfg(target_os = "windows")]
fn cleanup_path() -> Result<Option<PathBuf>> {
    Ok(None)
}

/// Sends an IPC command to the running WorkTimer service and returns the response.
pub fn send_command(cmd: IpcCommand) -> Result<IpcResponse> {
    let name = ipc_name()?;
    let mut stream =
        LocalSocketStream::connect(name).context("Failed to connect to WorkTimer service")?;

    stream
        .set_send_timeout(Some(Duration::from_secs(5)))
        .context("Failed to set IPC send timeout")?;
    stream
        .set_recv_timeout(Some(Duration::from_secs(5)))
        .context("Failed to set IPC receive timeout")?;

    let cmd_str = format!("{}\n", cmd);
    stream
        .write_all(cmd_str.as_bytes())
        .context("Failed to write command to IPC socket")?;

    let mut resp_str = String::new();
    stream
        .read_to_string(&mut resp_str)
        .context("Failed to read response from IPC socket")?;

    let response: IpcResponse = toml::from_str(&resp_str)
        .with_context(|| format!("Failed to parse response TOML from service: {:?}", resp_str))?;

    Ok(response)
}

/// Processes an IPC command against the timer and database.
/// This pure logic function allows testing command handling independently of OS sockets.
pub fn process_ipc_command(
    timer: &mut Timer,
    db: &Database,
    command: IpcCommand,
    current_today_elapsed: Duration,
) -> IpcResponse {
    let (success, message) = match command {
        IpcCommand::Start => match timer.start(db) {
            Ok(()) => (true, format!("State transitioned: {:?}", timer.state())),
            Err(e) => (false, format!("Failed to start timer: {}", e)),
        },
        IpcCommand::Pause => match timer.pause(db, false) {
            Ok(()) => (true, format!("State transitioned: {:?}", timer.state())),
            Err(e) => (false, format!("Failed to pause timer: {}", e)),
        },
        IpcCommand::AutoPause => match timer.pause(db, true) {
            Ok(()) => (true, format!("State transitioned: {:?}", timer.state())),
            Err(e) => (false, format!("Failed to auto-pause timer: {}", e)),
        },
        IpcCommand::Resume => match timer.resume(db) {
            Ok(()) => (true, format!("State transitioned: {:?}", timer.state())),
            Err(e) => (false, format!("Failed to resume timer: {}", e)),
        },
        IpcCommand::Stop => match timer.stop(db) {
            Ok(()) => (true, format!("State transitioned: {:?}", timer.state())),
            Err(e) => (false, format!("Failed to stop timer: {}", e)),
        },
        IpcCommand::Status => (true, "Status query successful".into()),
    };

    let last_session = db
        .get_last_session()
        .ok()
        .flatten()
        .map(|s| SessionSummary {
            id: s.id,
            started_at: s.started_at.to_rfc3339(),
            ended_at: s.ended_at.map(|e| e.to_rfc3339()),
        });

    IpcResponse {
        success,
        message,
        state: Some(format!("{:?}", timer.state())),
        active_session_id: timer.current_session_id(),
        last_session,
        today_elapsed_seconds: Some(current_today_elapsed.as_secs()),
    }
}

/// Handle to the running IPC server, ensuring cleanup of the socket file on drop.
pub struct IpcServerHandle {
    path: Option<PathBuf>,
}

impl Drop for IpcServerHandle {
    fn drop(&mut self) {
        if let Some(path) = self.path.take()
            && path.exists()
        {
            let _ = std::fs::remove_file(&path);
            tracing::info!("Removed IPC socket at {:?}", path);
        }
    }
}

/// Starts the IPC server on the platform local socket, forwarding commands to the AppState event loop.
pub fn start_server(app_tx: Sender<AppEvent>) -> Result<IpcServerHandle> {
    if LocalSocketStream::connect(ipc_name()?).is_ok() {
        bail!("Another instance of WorkTimer is already running.");
    }

    let listener = ListenerOptions::new()
        .name(ipc_name()?)
        .try_overwrite(true)
        .create_sync()
        .context("Failed to bind IPC local socket")?;

    let handle_path = cleanup_path()?;
    thread::spawn(move || {
        tracing::info!("IPC server listening");
        for stream_res in listener {
            match stream_res {
                Ok(stream) => {
                    let tx = app_tx.clone();
                    thread::spawn(move || {
                        handle_client(stream, tx);
                    });
                }
                Err(e) => {
                    tracing::debug!("IPC listener incoming error or shutdown: {:?}", e);
                    break;
                }
            }
        }
    });

    Ok(IpcServerHandle { path: handle_path })
}

fn handle_client(mut stream: LocalSocketStream, app_tx: Sender<AppEvent>) {
    let _ = stream.set_recv_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_send_timeout(Some(Duration::from_secs(5)));

    let line = {
        let mut reader = BufReader::new(&stream);
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() {
            return;
        }
        line
    };

    let cmd = match line.trim().parse::<IpcCommand>() {
        Ok(c) => c,
        Err(e) => {
            let resp = IpcResponse {
                success: false,
                message: format!("Invalid command: {}", e),
                state: None,
                active_session_id: None,
                last_session: None,
                today_elapsed_seconds: None,
            };
            if let Ok(toml_bytes) = toml::to_string(&resp) {
                let _ = stream.write_all(toml_bytes.as_bytes());
            }
            return;
        }
    };

    let (reply_tx, reply_rx) = channel();
    if app_tx
        .send(AppEvent::IpcCommand {
            command: cmd,
            reply_tx,
        })
        .is_err()
    {
        return;
    }

    if let Ok(resp) = reply_rx.recv_timeout(Duration::from_secs(5))
        && let Ok(toml_bytes) = toml::to_string(&resp)
    {
        let _ = stream.write_all(toml_bytes.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timer::TimerState;

    #[test]
    fn test_ipc_command_parsing() {
        assert_eq!("start".parse::<IpcCommand>().unwrap(), IpcCommand::Start);
        assert_eq!("pause".parse::<IpcCommand>().unwrap(), IpcCommand::Pause);
        assert_eq!(
            "auto-pause".parse::<IpcCommand>().unwrap(),
            IpcCommand::AutoPause
        );
        assert_eq!("resume".parse::<IpcCommand>().unwrap(), IpcCommand::Resume);
        assert_eq!("stop".parse::<IpcCommand>().unwrap(), IpcCommand::Stop);
        assert_eq!("status".parse::<IpcCommand>().unwrap(), IpcCommand::Status);

        assert!("invalid".parse::<IpcCommand>().is_err());
        assert!("".parse::<IpcCommand>().is_err());
    }

    #[test]
    fn test_ipc_command_processing_lifecycle() -> Result<()> {
        let db = Database::in_memory()?;
        let mut timer = Timer::new(&db)?;

        // 1. Initial status query
        let resp = process_ipc_command(&mut timer, &db, IpcCommand::Status, Duration::ZERO);
        assert!(resp.success);
        assert_eq!(resp.state.as_deref(), Some("Idle"));
        assert_eq!(resp.active_session_id, None);

        // 2. Start
        let resp = process_ipc_command(&mut timer, &db, IpcCommand::Start, Duration::ZERO);
        assert!(resp.success);
        assert_eq!(timer.state(), TimerState::Running);
        assert_eq!(resp.state.as_deref(), Some("Running"));
        assert!(resp.active_session_id.is_some());

        // 3. Invalid transition (start while running)
        let resp = process_ipc_command(&mut timer, &db, IpcCommand::Start, Duration::ZERO);
        assert!(!resp.success);
        assert!(resp.message.contains("Cannot start"));

        // 4. Pause
        let resp = process_ipc_command(&mut timer, &db, IpcCommand::Pause, Duration::from_secs(60));
        assert!(resp.success);
        assert_eq!(timer.state(), TimerState::Paused);
        assert_eq!(resp.state.as_deref(), Some("Paused"));

        // 5. Resume
        let resp =
            process_ipc_command(&mut timer, &db, IpcCommand::Resume, Duration::from_secs(60));
        assert!(resp.success);
        assert_eq!(timer.state(), TimerState::Running);
        assert_eq!(resp.state.as_deref(), Some("Running"));

        // 6. Stop
        let resp = process_ipc_command(&mut timer, &db, IpcCommand::Stop, Duration::from_secs(120));
        assert!(resp.success);
        assert_eq!(timer.state(), TimerState::Stopped);
        assert_eq!(resp.state.as_deref(), Some("Stopped"));
        assert_eq!(resp.active_session_id, None);
        assert!(resp.last_session.is_some());

        Ok(())
    }

    #[test]
    fn test_ipc_response_serialization() {
        let resp = IpcResponse {
            success: true,
            message: "State transitioned: Running".into(),
            state: Some("Running".into()),
            active_session_id: Some(42),
            last_session: Some(SessionSummary {
                id: 42,
                started_at: "2026-09-27T10:00:00Z".into(),
                ended_at: None,
            }),
            today_elapsed_seconds: Some(3600),
        };

        let serialized = toml::to_string(&resp).unwrap();
        let deserialized: IpcResponse = toml::from_str(&serialized).unwrap();
        assert_eq!(resp, deserialized);
    }
}
