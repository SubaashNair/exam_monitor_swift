// Hide the Windows console window in release builds. Without this attribute
// the packaged .exe is built for the console subsystem and pops a terminal.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use exam_monitor_core::protocol::DEVICE_ID_PREFIX;
use exam_monitor_core::{port_for_code, ClientRuntime, ClientSnapshot};
use std::net::IpAddr;
use std::sync::Mutex;
use tauri::{AppHandle, Manager, State};

/// A random id generated once per installation and reused forever.
///
/// Students are only asked for a name, and two of them can share one. This
/// gives the server something unique to match a reconnecting student on, so
/// one student never inherits another's tile or evidence.
fn device_id(app: &AppHandle) -> String {
    let Ok(dir) = app.path().app_data_dir() else {
        return String::new();
    };
    let path = dir.join("device-id");

    if let Ok(existing) = std::fs::read_to_string(&path) {
        let existing = existing.trim();
        if !existing.is_empty() {
            return format!("{DEVICE_ID_PREFIX}{existing}");
        }
    }

    // Time-seeded xorshift: unique per install without adding a uuid crate.
    let mut seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1)
        | 1;
    let mut id = String::new();
    for _ in 0..4 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        id.push_str(&format!("{:04x}", (seed & 0xffff) as u16));
    }

    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(&path, &id);
    format!("{DEVICE_ID_PREFIX}{id}")
}

// Commands that lock this state are `async` so they run off the main thread:
// stop() joins a worker that can sit in a multi-second network timeout, and
// a sync command would freeze the window for that long.
#[derive(Default)]
struct ClientState {
    runtime: Mutex<Option<ClientRuntime>>,
}

#[tauri::command(async, rename_all = "camelCase")]
fn start_client(
    app: AppHandle,
    state: State<'_, ClientState>,
    student_name: String,
    server_ip: Option<String>,
    join_code: String,
) -> Result<(), String> {
    let server_ip = parse_server_ip(server_ip.as_deref())?;
    let join_code = join_code.trim().to_uppercase();
    if join_code.is_empty() {
        return Err(String::from(
            "enter the class code shown on the teacher's screen",
        ));
    }
    // The code alone identifies the room — the port is derived from it.
    let port = port_for_code(&join_code);
    let mut runtime = state
        .runtime
        .lock()
        .map_err(|_| String::from("client state is unavailable"))?;

    if let Some(mut existing) = runtime.take() {
        existing.stop();
    }

    *runtime = Some(ClientRuntime::start(
        student_name,
        // Students are not asked for an ID; a per-install device id goes in
        // that slot so reconnects match reliably even with duplicate names.
        device_id(&app),
        port,
        server_ip,
        join_code,
    ));
    Ok(())
}

#[tauri::command]
fn app_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

fn parse_server_ip(value: Option<&str>) -> Result<Option<IpAddr>, String> {
    match value.map(str::trim) {
        None | Some("") => Ok(None),
        Some(text) => text
            .parse::<IpAddr>()
            .map(Some)
            .map_err(|_| String::from("server IP must be a valid IP address, e.g. 192.168.0.10")),
    }
}

#[tauri::command(async)]
fn stop_client(state: State<'_, ClientState>) -> Result<(), String> {
    let mut runtime = state
        .runtime
        .lock()
        .map_err(|_| String::from("client state is unavailable"))?;

    if let Some(mut existing) = runtime.take() {
        existing.stop();
    }

    Ok(())
}

#[tauri::command(async)]
fn client_status(state: State<'_, ClientState>) -> Result<ClientSnapshot, String> {
    let runtime = state
        .runtime
        .lock()
        .map_err(|_| String::from("client state is unavailable"))?;

    Ok(runtime
        .as_ref()
        .map(ClientRuntime::snapshot)
        .unwrap_or(ClientSnapshot {
            is_running: false,
            is_connected: false,
            status: String::from("Not connected"),
        }))
}

fn main() {
    tauri::Builder::default()
        .manage(ClientState::default())
        .invoke_handler(tauri::generate_handler![
            start_client,
            stop_client,
            client_status,
            app_version
        ])
        .run(tauri::generate_context!())
        .expect("failed to run Exam Guard Client");
}
