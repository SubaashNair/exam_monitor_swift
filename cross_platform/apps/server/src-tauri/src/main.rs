// Hide the Windows console window in release builds. Without this attribute
// the packaged .exe is built for the console subsystem and pops a terminal.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use exam_monitor_core::{generate_join_code, port_for_code, ServerRuntime, ServerSnapshot};
use std::net::{TcpListener, UdpSocket};
use std::sync::Mutex;
use tauri::{AppHandle, Manager, RunEvent, State};

// Commands that lock this state are `async` so they run off the main thread:
// stop() joins workers, and server_status copies every frame each poll.
#[derive(Default)]
struct ServerState {
    runtime: Mutex<Option<ServerRuntime>>,
}

#[tauri::command(async, rename_all = "camelCase")]
fn start_server(
    app: AppHandle,
    state: State<'_, ServerState>,
    exam_name: String,
    course_name: String,
) -> Result<(), String> {
    let mut runtime = state
        .runtime
        .lock()
        .map_err(|_| String::from("server state is unavailable"))?;

    if let Some(mut existing) = runtime.take() {
        existing.stop();
    }

    // Evidence log goes under the app's per-user log dir; if it can't be
    // resolved we run without logging rather than failing to start.
    let log_base_dir = app.path().app_log_dir().ok();

    // The class code is the room's only identifier: students type it, and the
    // port is derived from it. Re-roll if that port is already in use so a
    // clash heals itself instead of surfacing an error to the teacher.
    let (join_code, port) = pick_available_code()?;

    *runtime = Some(ServerRuntime::start(
        exam_name,
        course_name,
        join_code.clone(),
        port,
        log_base_dir,
        join_code,
    ));
    Ok(())
}

/// Generate a class code whose derived port we can actually bind.
fn pick_available_code() -> Result<(String, u16), String> {
    for _ in 0..10 {
        let code = generate_join_code();
        let port = port_for_code(&code);
        // Probe-and-release: the real listener binds moments later. The race
        // window is negligible for one teacher starting one room. UDP is
        // checked too: discovery needs the same port, and without it the room
        // silently drops to beacon-only mode and answers no probes.
        let free = TcpListener::bind(("0.0.0.0", port)).is_ok()
            && UdpSocket::bind(("0.0.0.0", port)).is_ok();
        if free {
            return Ok((code, port));
        }
    }
    Err(String::from(
        "could not find a free class code, please try again",
    ))
}

#[tauri::command(async, rename_all = "camelCase")]
fn set_clear_evidence(state: State<'_, ServerState>, enabled: bool) -> Result<(), String> {
    let runtime = state
        .runtime
        .lock()
        .map_err(|_| String::from("server state is unavailable"))?;

    if let Some(runtime) = runtime.as_ref() {
        runtime.set_clear_evidence(enabled);
    }

    Ok(())
}

#[tauri::command(async, rename_all = "camelCase")]
fn dismiss_student(state: State<'_, ServerState>, student_id: u64) -> Result<(), String> {
    let runtime = state
        .runtime
        .lock()
        .map_err(|_| String::from("server state is unavailable"))?;

    if let Some(runtime) = runtime.as_ref() {
        runtime.dismiss_student(student_id);
    }

    Ok(())
}

#[tauri::command(async)]
fn stop_server(state: State<'_, ServerState>) -> Result<(), String> {
    let mut runtime = state
        .runtime
        .lock()
        .map_err(|_| String::from("server state is unavailable"))?;

    if let Some(mut existing) = runtime.take() {
        existing.stop();
    }

    Ok(())
}

/// `since_revision` is the previous snapshot's `revision`; frames unchanged
/// since then are left out (the dashboard keeps the ones it already has).
#[tauri::command(async, rename_all = "camelCase")]
fn server_status(
    state: State<'_, ServerState>,
    since_revision: Option<u64>,
) -> Result<ServerSnapshot, String> {
    let runtime = state
        .runtime
        .lock()
        .map_err(|_| String::from("server state is unavailable"))?;

    Ok(runtime
        .as_ref()
        .map(|runtime| runtime.snapshot_since(since_revision.unwrap_or(0)))
        .unwrap_or(ServerSnapshot {
            is_running: false,
            revision: 0,
            exam_name: String::new(),
            course_name: String::new(),
            room_number: String::new(),
            students: Vec::new(),
            log_dir: None,
            join_code: String::new(),
            port: 0,
            wrong_code_attempts: 0,
            unreachable_devices: 0,
        }))
}

#[tauri::command]
fn app_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

fn main() {
    tauri::Builder::default()
        .manage(ServerState::default())
        .invoke_handler(tauri::generate_handler![
            start_server,
            stop_server,
            server_status,
            dismiss_student,
            set_clear_evidence,
            app_version
        ])
        .build(tauri::generate_context!())
        .expect("failed to run Exam Guard Server")
        .run(|app, event| {
            // On quit, stop the room properly. Tauri often hard-exits without
            // running Drop, and clearing evidence while the room still runs
            // races the logger (open events.csv, frames still being written).
            // stop() disconnects students, joins the background workers, then
            // honours the clear-evidence opt-in (per-student threads are not
            // joined; clear_evidence retries briefly for their last writes).
            if let RunEvent::ExitRequested { .. } = event {
                if let Some(state) = app.try_state::<ServerState>() {
                    let running = state
                        .runtime
                        .lock()
                        .ok()
                        .and_then(|mut runtime| runtime.take());
                    if let Some(mut runtime) = running {
                        runtime.stop();
                    }
                }
            }
        });
}
