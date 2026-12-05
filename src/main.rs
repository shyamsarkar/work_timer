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
