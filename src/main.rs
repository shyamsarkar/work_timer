#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use anyhow::{Context, Result};
use std::env;

mod config;
mod database;
mod idle;
mod ipc;
mod logging;
mod notifications;
mod state;
mod timer;
mod tray;

fn main() -> Result<()> {
    // Parse command line arguments
    let args: Vec<String> = env::args().collect();
    if args.len() > 1 {
        #[cfg(target_os = "windows")]
        attach_parent_console();

        let command_str = args[1].as_str();
        let command = match command_str.parse::<ipc::IpcCommand>() {
            Ok(cmd) => cmd,
            Err(_) => {
                eprintln!(
                    "Unknown command. Use: start | pause | auto-pause | resume | stop | status"
                );
                std::process::exit(1);
            }
        };

        // Forward command to authoritative running tray service via IPC
        match ipc::send_command(command) {
            Ok(resp) => {
                if !resp.success {
                    eprintln!("Error: {}", resp.message);
                    std::process::exit(1);
                }

                if command == ipc::IpcCommand::Status {
                    println!(
                        "Current State: {}",
                        resp.state.unwrap_or_else(|| "Unknown".into())
                    );
                    if let Some(session_id) = resp.active_session_id {
                        println!("Active Session ID: {}", session_id);
                    } else {
                        println!("No active session.");
                    }
                    if let Some(session) = resp.last_session {
                        println!("Last Session Details:");
                        println!("  ID:         {}", session.id);
                        println!("  Started At: {}", session.started_at);
                        if let Some(ended) = session.ended_at {
                            println!("  Ended At:   {}", ended);
                        } else {
                            println!("  Ended At:   (Active/Dangling)");
                        }
                    } else {
                        println!("No sessions recorded yet.");
                    }
                    if let Some(secs) = resp.today_elapsed_seconds {
                        let hours = secs / 3600;
                        let mins = (secs % 3600) / 60;
                        let rem_secs = secs % 60;
                        println!("Today's Time: {:02}:{:02}:{:02}", hours, mins, rem_secs);
                    }
                } else {
                    println!("{}", resp.message);
                }
                return Ok(());
            }
            Err(_) => {
                if command == ipc::IpcCommand::Status {
                    eprintln!("WorkTimer desktop/tray service is not running.");
                    if let Ok(db) = database::Database::new() {
                        if let Ok(Some(session)) = db.get_last_session() {
                            println!("Database Status (offline):");
                            println!("  Last Session ID: {}", session.id);
                            println!("  Started At:      {}", session.started_at.to_rfc3339());
                            if let Some(ended) = session.ended_at {
                                println!("  Ended At:        {}", ended.to_rfc3339());
                            } else {
                                println!("  Ended At:        (Active/Dangling)");
                            }
                        } else {
                            println!("No sessions recorded yet in database.");
                        }
                    }
                    std::process::exit(1);
                } else {
                    eprintln!(
                        "Error: WorkTimer desktop/tray service is not running. Please start WorkTimer first."
                    );
                    std::process::exit(1);
                }
            }
        }
    }

    // Default: Running in tray mode
    // 1. Initialize logging
    logging::init().context("Failed to initialize logging")?;

    tracing::info!("WorkTimer starting up");

    // 2. Load configuration and configure desktop launcher integration
    let cfg = config::load().context("Failed to load config")?;
    config::handle_desktop_integration()
        .context("Failed to configure desktop launcher integration")?;

    // 3. Open Database and run migrations
    let db = database::Database::new().context("Failed to open database")?;

    // 4. Initialize AppState and run main event loop
    let mut app_state = state::AppState::new(db).context("Failed to initialize AppState")?;

    println!("WorkTimer tray application running. Use the system tray icon or CLI to interact.");
    app_state
        .run(cfg)
        .context("Error running AppState event loop")?;

    Ok(())
}

/// Attaches CLI invocations to the parent terminal console when running under the
/// Windows GUI subsystem (`windows_subsystem = "windows"`), while preserving any
/// redirected stdout/stderr handles.
#[cfg(target_os = "windows")]
fn attach_parent_console() {
    use std::os::windows::io::IntoRawHandle;
    use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
        SetStdHandle,
    };

    fn is_null_or_invalid(handle: HANDLE) -> bool {
        handle.is_null() || handle == INVALID_HANDLE_VALUE
    }

    // SAFETY: Standard Win32 console attachment calls; return values are checked
    // and any opened CONOUT$ handle is intentionally kept open for the CLI process.
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return;
        }

        let needs_stdout = is_null_or_invalid(GetStdHandle(STD_OUTPUT_HANDLE));
        let needs_stderr = is_null_or_invalid(GetStdHandle(STD_ERROR_HANDLE));

        if (needs_stdout || needs_stderr)
            && let Ok(conout) = std::fs::OpenOptions::new().write(true).open("CONOUT$")
        {
            let handle: HANDLE = conout.into_raw_handle();
            if needs_stdout {
                let _ = SetStdHandle(STD_OUTPUT_HANDLE, handle);
            }
            if needs_stderr {
                let _ = SetStdHandle(STD_ERROR_HANDLE, handle);
            }
        }
    }
}
