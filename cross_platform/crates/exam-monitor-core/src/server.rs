use crate::discovery::{
    discovery_targets, room_tag, tag_in, with_room_tag, DISCOVER_MESSAGE, SERVER_MESSAGE,
};
use crate::logging::SessionLogger;
use crate::protocol::{
    parse_identity, read_packet, write_packet, PacketType, CLIENT_CAPTURE_FAILED,
    CLIENT_NO_SCREEN_PERMISSION, DEVICE_ID_PREFIX, REJECT_WRONG_CODE,
};
use base64::{engine::general_purpose, Engine};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Drop a connection that sends nothing for this long (clients send a frame,
/// or a capture-failed keepalive, every 500ms, so this also reaps clients
/// whose laptop slept or lost Wi-Fi without a TCP reset).
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// A new connection must identify itself within this long. Clients send
/// their identity immediately, so only scanners and stuck sockets hit it,
/// and they no longer hold one of the MAX_CONNECTIONS slots for 30s.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Cap concurrent connections so a flood cannot exhaust threads/memory.
const MAX_CONNECTIONS: usize = 64;
/// How often the evidence logger saves each connected student's latest frame.
const EVIDENCE_INTERVAL: Duration = Duration::from_secs(60);

/// Process-wide frame counter. Only its monotonicity matters, so one counter
/// shared by every room is fine.
static FRAME_REVISION: AtomicU64 = AtomicU64::new(0);

/// A live socket, plus the time by which it must identify itself.
struct TrackedConnection {
    stream: TcpStream,
    /// Set until the peer registers. The accept loop shuts the socket down
    /// once this passes: a deadline checked inside the handler would never
    /// fire while a trickled packet keeps a single read blocked.
    handshake_deadline: Option<Instant>,
}

type Connections = Arc<Mutex<HashMap<u64, TrackedConnection>>>;
type Diagnostics = Arc<Mutex<RoomDiagnostics>>;

/// A device is treated as "still trying" for this long after its last probe.
const PROBE_MEMORY: Duration = Duration::from_secs(60);

/// Why a student might be missing from the grid. Without this the teacher
/// cannot tell a wrong code from a blocked firewall from an empty room —
/// all three look identical (nothing).
#[derive(Default)]
struct RoomDiagnostics {
    /// Connections dropped for presenting the wrong class code.
    wrong_code: u64,
    /// Devices that asked where the room is, and when they last asked.
    probed: HashMap<IpAddr, Instant>,
    /// Devices that got as far as a TCP connection.
    connected_peers: HashSet<IpAddr>,
}

impl RoomDiagnostics {
    /// Devices that found the room over UDP but never completed a TCP
    /// connection — the signature of a firewall or blocked port.
    fn unreachable(&self) -> usize {
        self.probed
            .iter()
            .filter(|(ip, at)| {
                at.elapsed() < PROBE_MEMORY && !self.connected_peers.contains(ip)
            })
            .count()
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct StudentSnapshot {
    pub id: u64,
    pub name: String,
    pub student_id: String,
    pub image_data_url: Option<String>,
    pub connected_at_ms: u128,
    pub last_update_ms: u128,
    /// False once the socket drops — the tile becomes a tombstone the proctor
    /// dismisses, instead of the student silently vanishing from the grid.
    pub connected: bool,
    pub disconnected_at_ms: Option<u128>,
    /// The student's OS refused screen capture, so their frames show a bare
    /// desktop. Without this flag they look perfectly monitored.
    pub capture_blocked: bool,
    /// Revision of `image_data_url`; internal bookkeeping for `snapshot_since`.
    #[serde(skip)]
    pub frame_rev: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct ServerSnapshot {
    pub is_running: bool,
    /// Frame revision this snapshot is complete up to. Passing it back as
    /// `since_revision` on the next poll skips frames the caller already has.
    pub revision: u64,
    pub exam_name: String,
    pub course_name: String,
    pub room_number: String,
    pub students: Vec<StudentSnapshot>,
    /// Folder where this session's evidence log is written, if logging is on.
    pub log_dir: Option<String>,
    /// The room's join code, shown to the teacher to read out to students.
    pub join_code: String,
    /// Port derived from the join code. Surfaced only so the dashboard can
    /// show it for students still on an older client that asks for a number.
    pub port: u16,
    /// Connections rejected for the wrong class code — tells the teacher to
    /// re-read the code rather than wonder why nobody is joining.
    pub wrong_code_attempts: u64,
    /// Devices that found the room but could not connect (firewall/blocked
    /// port). Distinguishes "blocked" from "nobody has opened the app yet".
    pub unreachable_devices: usize,
}

pub struct ServerRuntime {
    running: Arc<AtomicBool>,
    students: Arc<Mutex<Vec<StudentSnapshot>>>,
    connections: Connections,
    exam_name: String,
    course_name: String,
    room_number: String,
    join_code: String,
    port: u16,
    log_dir: Option<String>,
    session_dir: Option<PathBuf>,
    clear_on_finish: Arc<AtomicBool>,
    diagnostics: Diagnostics,
    workers: Vec<JoinHandle<()>>,
}

impl ServerRuntime {
    pub fn start(
        exam_name: String,
        course_name: String,
        room_number: String,
        port: u16,
        log_base_dir: Option<PathBuf>,
        join_code: String,
    ) -> Self {
        let running = Arc::new(AtomicBool::new(true));
        let students = Arc::new(Mutex::new(Vec::new()));
        let connections: Connections = Arc::new(Mutex::new(HashMap::new()));
        let diagnostics: Diagnostics = Arc::new(Mutex::new(RoomDiagnostics::default()));

        // Best-effort evidence logging; a failure here must not stop the exam.
        let logger = log_base_dir.and_then(|base| {
            match SessionLogger::new(&base, &room_number) {
                Ok(logger) => Some(Arc::new(logger)),
                Err(error) => {
                    eprintln!("SERVER: session logging disabled ({error})");
                    None
                }
            }
        });
        let session_dir = logger.as_ref().map(|logger| logger.dir().to_path_buf());
        let log_dir = session_dir
            .as_ref()
            .map(|dir| dir.display().to_string());

        let accept_worker = {
            let running = Arc::clone(&running);
            let students = Arc::clone(&students);
            let connections = Arc::clone(&connections);
            let logger = logger.clone();
            let join_code = join_code.clone();
            let diagnostics = Arc::clone(&diagnostics);

            thread::spawn(move || {
                run_tcp_listener(
                    port,
                    running,
                    students,
                    connections,
                    logger,
                    join_code,
                    diagnostics,
                )
            })
        };

        let broadcast_worker = {
            let running = Arc::clone(&running);
            let diagnostics = Arc::clone(&diagnostics);
            let join_code = join_code.clone();
            thread::spawn(move || run_udp_discovery(port, running, diagnostics, join_code))
        };

        let mut workers = vec![accept_worker, broadcast_worker];

        if let Some(logger) = logger {
            let running = Arc::clone(&running);
            let students = Arc::clone(&students);
            workers.push(thread::spawn(move || {
                run_evidence_logger(running, students, logger)
            }));
        }

        Self {
            running,
            students,
            connections,
            exam_name,
            course_name,
            room_number,
            join_code,
            port,
            log_dir,
            session_dir,
            clear_on_finish: Arc::new(AtomicBool::new(false)),
            diagnostics,
            workers,
        }
    }

    /// Remove a dismissed tombstone (or any student) by id.
    pub fn dismiss_student(&self, id: u64) {
        if let Ok(mut students) = self.students.lock() {
            students.retain(|student| student.id != id);
        }
    }

    /// Opt in/out of deleting this session's evidence folder when the room
    /// finishes (Stop pressed or app quit). Off by default.
    pub fn set_clear_evidence(&self, enabled: bool) {
        self.clear_on_finish.store(enabled, Ordering::SeqCst);
    }

    /// Delete this session's evidence folder if the teacher opted in. Safe to
    /// call more than once (missing dir is ignored).
    ///
    /// Retries briefly: a just-disconnected student's handler thread may still
    /// be flushing its final `events.csv` write, and on Windows an open file
    /// handle blocks directory deletion until that thread finishes.
    /// ponytail: bounded retry, not full handler-thread join-tracking.
    pub fn clear_evidence(&self) {
        if !self.clear_on_finish.load(Ordering::SeqCst) {
            return;
        }
        let Some(dir) = &self.session_dir else { return };

        for attempt in 0..10 {
            match std::fs::remove_dir_all(dir) {
                Ok(()) => {
                    eprintln!("SERVER: cleared evidence folder {}", dir.display());
                    return;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
                Err(error) if attempt == 9 => {
                    eprintln!("SERVER: failed to clear evidence: {error}");
                    return;
                }
                Err(_) => thread::sleep(Duration::from_millis(100)),
            }
        }
    }

    pub fn stop(&mut self) {
        self.running.store(false, Ordering::SeqCst);

        // Shut down every student socket so their handler threads unblock
        // and students see a clean disconnect instead of a silent orphan.
        if let Ok(connections) = self.connections.lock() {
            for connection in connections.values() {
                let _ = connection.stream.shutdown(Shutdown::Both);
            }
        }

        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }

        if let Ok(mut students) = self.students.lock() {
            students.clear();
        }

        // Honour the teacher's opt-in to wipe evidence when the room finishes.
        self.clear_evidence();
    }

    pub fn snapshot(&self) -> ServerSnapshot {
        self.snapshot_since(0)
    }

    /// Like [`snapshot`](Self::snapshot), but leaves out frames that have not
    /// changed since `since_revision` (a previous snapshot's `revision`).
    /// The dashboard polls every second, and re-sending every frame cost
    /// ~8MB/s at 64 students; a missing `image_data_url` here means "keep the
    /// frame you have", not "no frame".
    pub fn snapshot_since(&self, since_revision: u64) -> ServerSnapshot {
        // A counter, not the wall clock: a clock stepped backwards (NTP, a
        // proctor fixing the time) would otherwise hide frames and make the
        // dashboard reject every snapshot as out of date. Revisions are bumped
        // under the students lock and read under it here, so every frame at
        // or below `revision` is in this snapshot and the next poll sends the rest.
        let (revision, students) = self
            .students
            .lock()
            .map(|students| {
                let view = students
                    .iter()
                    .map(|student| student_view(student, since_revision))
                    .collect();
                (FRAME_REVISION.load(Ordering::SeqCst), view)
            })
            .unwrap_or_default();
        ServerSnapshot {
            is_running: self.running.load(Ordering::SeqCst),
            revision,
            exam_name: self.exam_name.clone(),
            course_name: self.course_name.clone(),
            room_number: self.room_number.clone(),
            students,
            log_dir: self.log_dir.clone(),
            join_code: self.join_code.clone(),
            port: self.port,
            wrong_code_attempts: self
                .diagnostics
                .lock()
                .map(|d| d.wrong_code)
                .unwrap_or(0),
            unreachable_devices: self
                .diagnostics
                .lock()
                .map(|d| d.unreachable())
                .unwrap_or(0),
        }
    }
}

/// Generate a 4-character room join code from an unambiguous alphabet
/// (no 0/O/1/I). Time-seeded — unpredictable enough to stop a bystander who
/// only overheard the room number from joining, which is all it needs to do.
pub fn generate_join_code() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1) as u64
        | 1;
    let mut code = String::with_capacity(4);
    for _ in 0..4 {
        // xorshift64 step for a cheap, dependency-free spread.
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        code.push(ALPHABET[(seed % ALPHABET.len() as u64) as usize] as char);
    }
    code
}

/// Map a class code to the port its room listens on, so students only ever
/// need the code — the port is derived, not typed.
///
/// Deterministic FNV-1a. The Swift apps duplicate this exactly; the test
/// vectors below are asserted in both languages to keep them in lockstep.
pub fn port_for_code(code: &str) -> u16 {
    let mut hash: u32 = 2_166_136_261;
    for byte in code.trim().to_uppercase().bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(16_777_619);
    }
    // 20000..=44999: above privileged ports, below the ephemeral range.
    20_000 + (hash % 25_000) as u16
}

impl Drop for ServerRuntime {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_tcp_listener(
    port: u16,
    running: Arc<AtomicBool>,
    students: Arc<Mutex<Vec<StudentSnapshot>>>,
    connections: Connections,
    logger: Option<Arc<SessionLogger>>,
    join_code: String,
    diagnostics: Diagnostics,
) {
    let join_code = Arc::new(join_code);
    let listener = match TcpListener::bind(("0.0.0.0", port)) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("SERVER: failed to bind TCP listener on {port}: {error}");
            running.store(false, Ordering::SeqCst);
            return;
        }
    };

    let _ = listener.set_nonblocking(true);
    let mut next_id = 1_u64;

    while running.load(Ordering::SeqCst) {
        reap_expired_handshakes(&connections);
        match listener.accept() {
            Ok((stream, peer_addr)) => {
                let at_capacity = connections
                    .lock()
                    .map(|map| map.len() >= MAX_CONNECTIONS)
                    .unwrap_or(true);
                if at_capacity {
                    eprintln!("SERVER: rejecting connection from {peer_addr}: at capacity");
                    continue;
                }

                let id = next_id;
                next_id += 1;
                eprintln!("SERVER: accepted TCP connection {id} from {peer_addr}");
                // Reaching TCP means this device is not firewall-blocked.
                if let Ok(mut diag) = diagnostics.lock() {
                    diag.connected_peers.insert(peer_addr.ip());
                }

                if let Err(error) = stream.set_nonblocking(false) {
                    eprintln!("SERVER: failed to set connection {id} blocking mode: {error}");
                    continue;
                }
                // Unidentified sockets get a short leash; handle_student
                // extends it to IDLE_TIMEOUT once the student registers.
                let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));

                if let (Ok(clone), Ok(mut map)) = (stream.try_clone(), connections.lock()) {
                    map.insert(
                        id,
                        TrackedConnection {
                            stream: clone,
                            handshake_deadline: Some(Instant::now() + HANDSHAKE_TIMEOUT),
                        },
                    );
                }

                let running = Arc::clone(&running);
                let students = Arc::clone(&students);
                let connections = Arc::clone(&connections);
                let logger = logger.clone();
                let join_code = Arc::clone(&join_code);
                let diagnostics = Arc::clone(&diagnostics);
                thread::spawn(move || {
                    handle_student(
                        id,
                        stream,
                        running,
                        students,
                        connections,
                        logger,
                        join_code,
                        diagnostics,
                    )
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(100));
            }
            Err(error) => {
                eprintln!("SERVER: accept failed: {error}");
                thread::sleep(Duration::from_millis(300));
            }
        }
    }
}

/// What to answer a discovery datagram with, if anything.
///
/// A bare `discover` comes from an older client and gets a bare `server`. A
/// tagged probe is answered only when it carries this room's tag, so students
/// of another room that hashed to the same port never lock onto this one. A
/// room without a code (tests, legacy) echoes any tag back.
fn probe_reply(datagram: &[u8], join_code: &str) -> Option<Vec<u8>> {
    if datagram == DISCOVER_MESSAGE {
        return Some(SERVER_MESSAGE.to_vec());
    }
    let asked = tag_in(datagram, DISCOVER_MESSAGE)?;
    if join_code.is_empty() {
        let mut reply = SERVER_MESSAGE.to_vec();
        reply.push(b':');
        reply.extend_from_slice(asked);
        return Some(reply);
    }
    (asked == room_tag(join_code).as_bytes()).then(|| with_room_tag(SERVER_MESSAGE, join_code))
}

fn run_udp_discovery(
    port: u16,
    running: Arc<AtomicBool>,
    diagnostics: Diagnostics,
    join_code: String,
) {
    // Bind to the room port so client "discover" probes reach us. Fall back to
    // an ephemeral port (beacon-only mode) if the room port is taken.
    let socket = match UdpSocket::bind(("0.0.0.0", port)) {
        Ok(socket) => socket,
        Err(error) => {
            eprintln!(
                "SERVER: failed to bind UDP discovery socket on port {port}: {error}; \
                 falling back to beacon-only discovery"
            );
            match UdpSocket::bind(("0.0.0.0", 0)) {
                Ok(socket) => socket,
                Err(error) => {
                    eprintln!("SERVER: failed to bind UDP beacon socket: {error}");
                    return;
                }
            }
        }
    };

    if let Err(error) = socket.set_broadcast(true) {
        eprintln!("SERVER: failed to enable UDP broadcast: {error}");
    }
    if let Err(error) = socket.set_read_timeout(Some(Duration::from_millis(500))) {
        eprintln!("SERVER: failed to set UDP read timeout: {error}");
    }

    let mut targets = discovery_targets(port);
    // Beacon to loopback as well. A broadcast is not reliably delivered back
    // to a socket on the same host, so without this a client that grabbed the
    // room port before us (server and client on one machine) never hears us.
    targets.push(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    eprintln!("SERVER: announcing room {port} to {targets:?}");

    // The coded beacon goes first so a new client learns which room this is
    // before it hears the bare beacon that older clients still need.
    let mut beacons = Vec::with_capacity(2);
    if !join_code.is_empty() {
        beacons.push(with_room_tag(SERVER_MESSAGE, &join_code));
    }
    beacons.push(SERVER_MESSAGE.to_vec());

    let mut buffer = [0_u8; 64];
    let mut last_beacon: Option<Instant> = None;
    let mut beacon_error_logged = false;

    while running.load(Ordering::SeqCst) {
        let beacon_due = last_beacon
            .map(|at| at.elapsed() >= Duration::from_secs(2))
            .unwrap_or(true);

        if beacon_due {
            for beacon in &beacons {
                for target in &targets {
                    if let Err(error) = socket.send_to(beacon, target) {
                        if !beacon_error_logged {
                            eprintln!("SERVER: beacon to {target} failed: {error}");
                            beacon_error_logged = true;
                        }
                    }
                }
            }
            last_beacon = Some(Instant::now());
        }

        match socket.recv_from(&mut buffer) {
            Ok((count, source)) => {
                let Some(reply) = probe_reply(&buffer[..count], &join_code) else {
                    // Our own beacon echo, or a probe for another room.
                    continue;
                };
                eprintln!("SERVER: discovery probe from {source}");
                // Remember who is looking; if they never reach TCP, something
                // between us is blocking the connection.
                if let Ok(mut diag) = diagnostics.lock() {
                    diag.probed.insert(source.ip(), Instant::now());
                }
                if let Err(error) = socket.send_to(&reply, source) {
                    eprintln!("SERVER: failed to answer probe from {source}: {error}");
                }
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || error.kind() == std::io::ErrorKind::TimedOut => {}
            Err(error) => {
                eprintln!("SERVER: UDP discovery receive failed: {error}");
                thread::sleep(Duration::from_millis(300));
            }
        }
    }
}

fn handle_student(
    id: u64,
    mut stream: TcpStream,
    running: Arc<AtomicBool>,
    students: Arc<Mutex<Vec<StudentSnapshot>>>,
    connections: Connections,
    logger: Option<Arc<SessionLogger>>,
    join_code: Arc<String>,
    diagnostics: Diagnostics,
) {
    // When a room has a join code, a connection must present it before it can
    // register — this is what stops a bystander who only knows the room number
    // from appearing as a (possibly spoofed) student.
    let require_code = !join_code.is_empty();
    let mut is_registered = false;
    let mut received_frames = 0_u64;
    let mut identity = (String::from("Unknown"), String::new());
    // A denied permission is sticky: macOS still hands over (wallpaper-only)
    // frames, so a frame proves nothing. A capture *failure* sends no frames
    // at all, so the next real frame does prove it recovered.
    let mut permission_blocked = false;
    let mut capture_failing = false;

    while running.load(Ordering::SeqCst) {
        let packet = match read_packet(&mut stream) {
            Ok(packet) => packet,
            Err(error) => {
                if is_registered {
                    eprintln!("SERVER: student connection {id} closed: {error}");
                } else {
                    eprintln!("SERVER: unregistered connection {id} closed: {error}");
                }
                break;
            }
        };

        match packet.packet_type {
            PacketType::Name => {
                let (code, name, student_id) = parse_identity(&packet.payload);
                if require_code && code != *join_code {
                    eprintln!("SERVER: rejecting connection {id}: wrong join code");
                    if let Ok(mut diag) = diagnostics.lock() {
                        diag.wrong_code = diag.wrong_code.saturating_add(1);
                    }
                    // Tell the student *why* before hanging up, so they see
                    // "wrong class code" instead of a generic socket error.
                    let _ = write_packet(
                        &mut stream,
                        PacketType::Message,
                        REJECT_WRONG_CODE.as_bytes(),
                    );
                    break;
                }
                // A reconnecting student replaces their own tombstone rather
                // than showing twice. Clients need not send a student ID, so
                // fall back to the name as the identity key.
                let identity_key = identity_key(&name, &student_id);
                if !identity_key.is_empty() {
                    drop_tombstones(&students, &identity_key, id);
                }
                identity = (name.clone(), student_id.clone());
                upsert_student(&students, &running, id, |student| {
                    // Keep the "Unknown" seed rather than blanking the tile if
                    // a client sends no name at all.
                    if !name.is_empty() {
                        student.name = name;
                    }
                    student.student_id = student_id;
                    student.last_update_ms = now_ms();
                });
                if !is_registered {
                    let _ = stream.set_read_timeout(Some(IDLE_TIMEOUT));
                    mark_registered(&connections, id);
                    if let Some(logger) = &logger {
                        logger.event("connect", &identity.0, &identity.1);
                    }
                }
                is_registered = true;
                eprintln!("SERVER: registered student connection {id}");
            }
            PacketType::Picture => {
                if !is_registered {
                    // A framed room requires the join code first; an unverified
                    // frame-before-identity connection is dropped.
                    if require_code {
                        eprintln!("SERVER: rejecting connection {id}: frame before join code");
                        break;
                    }
                    upsert_student(&students, &running, id, |student| {
                        student.last_update_ms = now_ms();
                    });
                    let _ = stream.set_read_timeout(Some(IDLE_TIMEOUT));
                    mark_registered(&connections, id);
                    is_registered = true;
                    eprintln!("SERVER: connection {id} sent a frame before identity");
                }

                received_frames += 1;
                let encoded = general_purpose::STANDARD.encode(packet.payload);
                let image_data_url = format!("data:image/jpeg;base64,{encoded}");
                let capture_recovered = std::mem::take(&mut capture_failing) && !permission_blocked;
                update_student(&students, id, |student| {
                    student.image_data_url = Some(image_data_url);
                    student.frame_rev = FRAME_REVISION.fetch_add(1, Ordering::SeqCst) + 1;
                    student.last_update_ms = now_ms();
                    if capture_recovered {
                        student.capture_blocked = false;
                    }
                });

                if received_frames == 1 || received_frames % 20 == 0 {
                    eprintln!("SERVER: received {received_frames} frame(s) from connection {id}");
                }
            }
            PacketType::Message => {
                let payload = packet.payload.as_slice();
                if payload == CLIENT_NO_SCREEN_PERMISSION.as_bytes() {
                    eprintln!("SERVER: connection {id} reports blocked screen capture");
                    permission_blocked = true;
                    update_student(&students, id, |student| {
                        student.capture_blocked = true;
                    });
                } else if payload == CLIENT_CAPTURE_FAILED.as_bytes()
                    && is_registered
                    && !capture_failing
                {
                    // Repeats every half second as a keepalive; flag it once.
                    eprintln!("SERVER: connection {id} reports screen capture failing");
                    capture_failing = true;
                    update_student(&students, id, |student| {
                        student.capture_blocked = true;
                    });
                }
            }
        }
    }

    if is_registered {
        // Keep the tile as a tombstone so a dropped student is visible to the
        // proctor instead of silently vanishing.
        update_student(&students, id, |student| {
            student.connected = false;
            student.disconnected_at_ms = Some(now_ms());
        });
        if let Some(logger) = &logger {
            logger.event("disconnect", &identity.0, &identity.1);
        }
    } else if let Ok(mut students) = students.lock() {
        // Never-registered connection (scanner / failed handshake): just drop it.
        students.retain(|student| student.id != id);
    }
    // Deregister so the fd is released and stop() doesn't touch dead sockets.
    if let Ok(mut connections) = connections.lock() {
        connections.remove(&id);
    }
}

/// How a student is recognised across reconnects: their ID when they send one,
/// otherwise their name. Clients are not required to collect a student ID.
fn identity_key(name: &str, student_id: &str) -> String {
    if student_id.is_empty() {
        name.trim().to_string()
    } else {
        student_id.to_string()
    }
}

/// Filename-friendly label: a real student ID if the client sent one, else
/// the student's name. Generated device ids are for matching, not reading.
fn evidence_label(name: &str, student_id: &str) -> String {
    if student_id.is_empty() || student_id.starts_with(DEVICE_ID_PREFIX) {
        name.trim().to_string()
    } else {
        student_id.to_string()
    }
}

/// Filename label for one student's evidence frames. Prefers a stable,
/// human-meaningful name (a generated device id dedups well but reads
/// terribly), suffixed with the connection id because names are not unique
/// and every student in a burst is saved in the same second.
fn evidence_file_label(student: &StudentSnapshot) -> String {
    match evidence_label(&student.name, &student.student_id) {
        label if !label.is_empty() => format!("{label}_{}", student.id),
        _ => format!("id{}", student.id),
    }
}

/// Remove offline tombstones matching `key` other than the live connection
/// `keep_id`, so a reconnecting student collapses back to a single tile.
fn drop_tombstones(students: &Arc<Mutex<Vec<StudentSnapshot>>>, key: &str, keep_id: u64) {
    if let Ok(mut students) = students.lock() {
        students.retain(|student| {
            student.id == keep_id
                || student.connected
                || identity_key(&student.name, &student.student_id) != key
        });
    }
}

/// Shut down sockets that missed their handshake deadline. Runs on the accept
/// loop (every ~100ms), outside any handler read, so a peer trickling bytes
/// cannot keep a slot by never letting a read return. The handler then sees
/// the read fail and cleans up as usual.
fn reap_expired_handshakes(connections: &Connections) {
    let now = Instant::now();
    if let Ok(mut map) = connections.lock() {
        for (id, connection) in map.iter_mut() {
            if connection
                .handshake_deadline
                .is_some_and(|deadline| now >= deadline)
            {
                eprintln!("SERVER: dropping connection {id}: no identity in time");
                let _ = connection.stream.shutdown(Shutdown::Both);
                connection.handshake_deadline = None;
            }
        }
    }
}

/// The peer identified itself: lift its handshake deadline.
fn mark_registered(connections: &Connections, id: u64) {
    if let Ok(mut map) = connections.lock() {
        if let Some(connection) = map.get_mut(&id) {
            connection.handshake_deadline = None;
        }
    }
}

fn update_student(
    students: &Arc<Mutex<Vec<StudentSnapshot>>>,
    id: u64,
    update: impl FnOnce(&mut StudentSnapshot),
) {
    if let Ok(mut students) = students.lock() {
        if let Some(student) = students.iter_mut().find(|student| student.id == id) {
            update(student);
        }
    }
}

/// A copy of `student` for the dashboard, carrying the frame only if it
/// changed after `since_revision` (cloning a frame is the expensive part).
fn student_view(student: &StudentSnapshot, since_revision: u64) -> StudentSnapshot {
    let frame_is_new = student.frame_rev > since_revision;
    StudentSnapshot {
        id: student.id,
        name: student.name.clone(),
        student_id: student.student_id.clone(),
        image_data_url: student
            .image_data_url
            .as_ref()
            .filter(|_| frame_is_new)
            .cloned(),
        connected_at_ms: student.connected_at_ms,
        last_update_ms: student.last_update_ms,
        connected: student.connected,
        disconnected_at_ms: student.disconnected_at_ms,
        capture_blocked: student.capture_blocked,
        frame_rev: student.frame_rev,
    }
}

fn upsert_student(
    students: &Arc<Mutex<Vec<StudentSnapshot>>>,
    running: &AtomicBool,
    id: u64,
    update: impl FnOnce(&mut StudentSnapshot),
) {
    if let Ok(mut students) = students.lock() {
        let is_new = students.iter().all(|student| student.id != id);
        // stop() flips `running` before clearing the list, so checking it
        // under the lock stops a late handler from re-adding a ghost tile.
        if is_new && !running.load(Ordering::SeqCst) {
            return;
        }
        if is_new {
            let now = now_ms();
            students.push(StudentSnapshot {
                id,
                name: String::from("Unknown"),
                student_id: String::new(),
                image_data_url: None,
                connected_at_ms: now,
                last_update_ms: now,
                connected: true,
                disconnected_at_ms: None,
                capture_blocked: false,
                frame_rev: 0,
            });
        }

        if let Some(student) = students.iter_mut().find(|student| student.id == id) {
            update(student);
        }
    }
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

/// Periodically snapshot each connected student's latest frame to disk so the
/// proctor has evidence after the exam. Polls the shutdown flag frequently so
/// stop() returns quickly.
fn run_evidence_logger(
    running: Arc<AtomicBool>,
    students: Arc<Mutex<Vec<StudentSnapshot>>>,
    logger: Arc<SessionLogger>,
) {
    let mut last_save: Option<Instant> = None;

    while running.load(Ordering::SeqCst) {
        let due = last_save
            .map(|at| at.elapsed() >= EVIDENCE_INTERVAL)
            .unwrap_or(true);

        if due {
            let frames: Vec<(String, String)> = students
                .lock()
                .map(|students| {
                    students
                        .iter()
                        .filter(|student| student.connected)
                        .filter_map(|student| {
                            student
                                .image_data_url
                                .clone()
                                .map(|data_url| (evidence_file_label(student), data_url))
                        })
                        .collect()
                })
                .unwrap_or_default();

            for (label, data_url) in frames {
                if let Some(jpeg) = decode_data_url(&data_url) {
                    logger.save_frame(&label, &jpeg);
                }
            }
            last_save = Some(Instant::now());
        }

        thread::sleep(Duration::from_millis(500));
    }
}

/// Strip the `data:image/jpeg;base64,` prefix and decode back to JPEG bytes.
fn decode_data_url(data_url: &str) -> Option<Vec<u8>> {
    let base64 = data_url.split(',').nth(1)?;
    general_purpose::STANDARD.decode(base64).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{identity_payload, write_packet};
    use std::net::TcpStream;

    #[test]
    fn port_for_code_is_deterministic_and_in_range() {
        for code in ["N7KU", "MATH", "AAAA", "ZZ99", "7GK4"] {
            let port = port_for_code(code);
            assert_eq!(port, port_for_code(code), "must be stable");
            assert!((20_000..=44_999).contains(&port), "{code} -> {port} out of range");
        }
    }

    #[test]
    fn port_for_code_ignores_case_and_padding() {
        assert_eq!(port_for_code("math"), port_for_code("MATH"));
        assert_eq!(port_for_code("  MATH \n"), port_for_code("MATH"));
    }

    #[test]
    fn port_for_code_separates_distinct_codes() {
        let codes = ["N7KU", "MATH", "AAAA", "ZZ99", "7GK4", "ABCD"];
        let mut ports: Vec<u16> = codes.iter().map(|c| port_for_code(c)).collect();
        ports.sort_unstable();
        ports.dedup();
        assert_eq!(ports.len(), codes.len(), "codes collided on a port");
    }

    /// Cross-language contract: the Swift apps derive ports with the same
    /// algorithm and assert these exact numbers. Changing them breaks
    /// Swift<->Tauri interoperability, so treat a failure here as a protocol
    /// change, not a test to update.
    #[test]
    fn port_vectors_match_the_swift_implementation() {
        assert_eq!(port_for_code("N7KU"), 38_242);
        assert_eq!(port_for_code("MATH"), 34_703);
        assert_eq!(port_for_code("AAAA"), 37_697);
    }

    /// End-to-end shape of the v0.2.0 flow: the server binds the port derived
    /// from its class code, and a client that knows only the code derives the
    /// same port and registers. This also covers an older client that types
    /// the port and code by hand — on the wire the two are identical.
    #[test]
    fn class_code_alone_reaches_the_room() {
        let code = "TEST";
        let port = port_for_code(code);
        let runtime = ServerRuntime::start(
            String::from("Exam"),
            String::from("Course"),
            String::from(code),
            port,
            None,
            String::from(code),
        );

        thread::sleep(Duration::from_millis(200));

        // The client side knows only the code.
        let mut stream = TcpStream::connect(("127.0.0.1", port_for_code(code))).unwrap();
        write_packet(
            &mut stream,
            PacketType::Name,
            &identity_payload(code, "Ada", "STU-1"),
        )
        .unwrap();
        thread::sleep(Duration::from_millis(200));

        let snapshot = runtime.snapshot();
        assert_eq!(snapshot.port, port, "snapshot must expose the derived port");
        assert_eq!(snapshot.join_code, code);
        assert_eq!(snapshot.students.len(), 1, "client should have registered");
        assert_eq!(snapshot.students[0].name, "Ada");
    }

    #[test]
    fn identity_key_falls_back_to_name_without_a_student_id() {
        assert_eq!(identity_key("Ada", "STU-1"), "STU-1");
        assert_eq!(identity_key("Ada", ""), "Ada");
        assert_eq!(identity_key("  Ada  ", ""), "Ada");
        assert_eq!(identity_key("", ""), "");
    }

    /// Students are no longer asked for an ID, so reconnect dedup has to work
    /// off the name alone — otherwise a dropped student who rejoins shows up
    /// twice (live tile + their own tombstone).
    #[test]
    fn reconnect_without_student_id_replaces_tombstone() {
        let port = 42_366;
        let runtime = ServerRuntime::start(
            String::from("Exam"),
            String::from("Course"),
            port.to_string(),
            port,
            None,
            String::new(),
        );

        thread::sleep(Duration::from_millis(200));

        // Join with a name but no student ID, then drop.
        let mut first = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write_packet(&mut first, PacketType::Name, &identity_payload("", "Ada", "")).unwrap();
        thread::sleep(Duration::from_millis(150));
        drop(first);
        thread::sleep(Duration::from_millis(300));
        assert_eq!(runtime.snapshot().students.len(), 1, "tombstone expected");

        // Same student rejoins — should collapse back to one live tile.
        let mut second = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write_packet(&mut second, PacketType::Name, &identity_payload("", "Ada", "")).unwrap();
        thread::sleep(Duration::from_millis(200));

        let students = runtime.snapshot().students;
        assert_eq!(students.len(), 1, "reconnect must not duplicate the tile");
        assert!(students[0].connected);
        assert_eq!(students[0].name, "Ada");
    }

    #[test]
    fn empty_name_does_not_blank_the_tile() {
        let port = 42_368;
        let runtime = ServerRuntime::start(
            String::from("Exam"),
            String::from("Course"),
            port.to_string(),
            port,
            None,
            String::new(),
        );

        thread::sleep(Duration::from_millis(200));

        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write_packet(&mut stream, PacketType::Name, &identity_payload("", "", "")).unwrap();
        thread::sleep(Duration::from_millis(200));

        let students = runtime.snapshot().students;
        assert_eq!(students.len(), 1);
        assert_eq!(students[0].name, "Unknown", "must not render a blank tile");
    }

    /// A mistyped code used to produce a silent connect/disconnect loop with
    /// no explanation for the student and no signal at all for the teacher.
    #[test]
    fn wrong_code_is_explained_to_the_student_and_counted_for_the_teacher() {
        let port = 42_370;
        let runtime = ServerRuntime::start(
            String::from("Exam"),
            String::from("Course"),
            port.to_string(),
            port,
            None,
            String::from("7GK4"),
        );

        thread::sleep(Duration::from_millis(200));

        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write_packet(
            &mut stream,
            PacketType::Name,
            &identity_payload("XXXX", "Mallory", ""),
        )
        .unwrap();

        // The student's client can read the reason instead of guessing from a
        // broken pipe.
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let packet = read_packet(&mut stream).expect("server should explain the refusal");
        assert_eq!(packet.packet_type, PacketType::Message);
        assert_eq!(packet.payload, REJECT_WRONG_CODE.as_bytes());

        // And the teacher can see that someone is trying with a bad code.
        thread::sleep(Duration::from_millis(150));
        let snapshot = runtime.snapshot();
        assert!(snapshot.students.is_empty(), "must not register");
        assert_eq!(snapshot.wrong_code_attempts, 1);
    }

    #[test]
    fn evidence_label_prefers_a_readable_name_over_a_device_id() {
        assert_eq!(evidence_label("Ada", "STU-1"), "STU-1");
        assert_eq!(evidence_label("Ada", "dev:abc123"), "Ada");
        assert_eq!(evidence_label("Ada", ""), "Ada");
        // ...but dedup still keys on the device id, which is the whole point.
        assert_eq!(identity_key("Ada", "dev:abc123"), "dev:abc123");
    }

    /// Every frame of one evidence burst lands in the same second, so two
    /// students sharing a name used to write the same file and one student's
    /// evidence was silently overwritten.
    #[test]
    fn same_named_students_get_distinct_evidence_files() {
        let student = |id, student_id: &str| StudentSnapshot {
            id,
            name: String::from("Ada"),
            student_id: String::from(student_id),
            image_data_url: None,
            connected_at_ms: 0,
            last_update_ms: 0,
            connected: true,
            disconnected_at_ms: None,
            capture_blocked: false,
            frame_rev: 0,
        };
        let first = evidence_file_label(&student(1, "dev:aaaa"));
        let second = evidence_file_label(&student(2, "dev:bbbb"));
        assert_ne!(first, second, "evidence files would overwrite each other");
        assert!(
            first.starts_with("Ada"),
            "label should stay readable: {first}"
        );
    }

    /// A client whose capture keeps failing sends a keepalive instead of a
    /// frame. The tile should say why it is blank, and recover once frames
    /// flow again.
    #[test]
    fn capture_failure_flags_the_tile_until_frames_resume() {
        let port = 42_374;
        let runtime = ServerRuntime::start(
            String::from("Exam"),
            String::from("Course"),
            port.to_string(),
            port,
            None,
            String::new(),
        );
        thread::sleep(Duration::from_millis(200));

        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write_packet(
            &mut stream,
            PacketType::Name,
            &identity_payload("", "Ada", "S-1"),
        )
        .unwrap();
        write_packet(
            &mut stream,
            PacketType::Message,
            CLIENT_CAPTURE_FAILED.as_bytes(),
        )
        .unwrap();
        thread::sleep(Duration::from_millis(200));
        let students = runtime.snapshot().students;
        assert!(students[0].connected);
        assert!(
            students[0].capture_blocked,
            "failing capture must be flagged"
        );

        write_packet(&mut stream, PacketType::Picture, b"frame").unwrap();
        thread::sleep(Duration::from_millis(200));
        assert!(
            !runtime.snapshot().students[0].capture_blocked,
            "flag should clear once frames resume"
        );
    }

    /// Older clients send a bare probe and must still get a bare answer;
    /// tagged probes are answered only for this room.
    #[test]
    fn probe_reply_keeps_old_clients_and_ignores_other_rooms() {
        let ours = with_room_tag(DISCOVER_MESSAGE, "7GK4");
        let theirs = with_room_tag(DISCOVER_MESSAGE, "BBBB");
        assert_eq!(
            probe_reply(DISCOVER_MESSAGE, "7GK4").as_deref(),
            Some(SERVER_MESSAGE)
        );
        assert_eq!(
            probe_reply(&ours, "7GK4"),
            Some(with_room_tag(SERVER_MESSAGE, "7GK4"))
        );
        assert_eq!(probe_reply(&theirs, "7GK4"), None);
        assert_eq!(
            probe_reply(&with_room_tag(SERVER_MESSAGE, "7GK4"), "7GK4"),
            None,
            "own beacon echo"
        );
        assert_eq!(
            probe_reply(&theirs, ""),
            Some(with_room_tag(SERVER_MESSAGE, "BBBB")),
            "a room without a code answers anyone"
        );
    }

    /// A connection that never identifies itself (port scanner, stuck
    /// client) must not hold one of the 64 slots for the full idle timeout.
    #[test]
    fn silent_connection_is_dropped_before_the_idle_timeout() {
        let port = 42_380;
        let runtime = ServerRuntime::start(
            String::from("Exam"),
            String::from("Course"),
            port.to_string(),
            port,
            None,
            String::from("7GK4"),
        );
        thread::sleep(Duration::from_millis(200));

        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(IDLE_TIMEOUT)).unwrap();
        let started = Instant::now();
        let mut buffer = [0_u8; 8];
        use std::io::Read;
        let result = stream.read(&mut buffer);
        let held_for = started.elapsed();
        drop(runtime);

        assert!(
            matches!(result, Ok(0) | Err(_)),
            "socket still open: {result:?}"
        );
        assert!(
            held_for < HANDSHAKE_TIMEOUT + Duration::from_secs(2),
            "silent connection held a slot for {held_for:?}"
        );
    }

    /// The handshake limit is a deadline, not a per-read timeout: trickling
    /// non-identity packets must not keep an unregistered connection (and
    /// its slot) alive.
    #[test]
    fn trickling_messages_cannot_extend_the_handshake() {
        let port = 42_388;
        let runtime = ServerRuntime::start(
            String::from("Exam"),
            String::from("Course"),
            port.to_string(),
            port,
            None,
            String::from("7GK4"),
        );
        thread::sleep(Duration::from_millis(200));

        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let started = Instant::now();
        let mut closed_after = None;
        while started.elapsed() < HANDSHAKE_TIMEOUT * 3 {
            if write_packet(&mut stream, PacketType::Message, b"keepalive").is_err() {
                closed_after = Some(started.elapsed());
                break;
            }
            thread::sleep(Duration::from_millis(500));
        }
        drop(runtime);

        let closed_after = closed_after.expect("unregistered connection was never dropped");
        assert!(
            closed_after < HANDSHAKE_TIMEOUT + Duration::from_secs(3),
            "trickled packets held the slot for {closed_after:?}"
        );
    }

    /// A peer that declares a large packet and trickles its bytes keeps a
    /// single read alive indefinitely, so the deadline must be enforced from
    /// outside the read, not checked after it returns.
    #[test]
    fn trickled_payload_cannot_extend_the_handshake() {
        use std::io::Write;
        let port = 42_390;
        let runtime = ServerRuntime::start(
            String::from("Exam"),
            String::from("Course"),
            port.to_string(),
            port,
            None,
            String::from("7GK4"),
        );
        thread::sleep(Duration::from_millis(200));

        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        // Header for a 1000-byte Message, then one payload byte at a time.
        let mut header = b"HE".to_vec();
        header.extend_from_slice(&1_u16.to_be_bytes());
        header.extend_from_slice(&1_000_u32.to_be_bytes());
        stream.write_all(&header).unwrap();

        let started = Instant::now();
        let mut closed_after = None;
        while started.elapsed() < HANDSHAKE_TIMEOUT * 3 {
            if stream
                .write_all(b"x")
                .and_then(|()| stream.flush())
                .is_err()
            {
                closed_after = Some(started.elapsed());
                break;
            }
            thread::sleep(Duration::from_millis(500));
        }
        drop(runtime);

        let closed_after = closed_after.expect("trickled payload kept the connection open");
        assert!(
            closed_after < HANDSHAKE_TIMEOUT + Duration::from_secs(3),
            "trickled payload held the slot for {closed_after:?}"
        );
    }

    /// A handler that reads an identity just as the room stops must not
    /// re-add the student after stop() cleared the list.
    #[test]
    fn upsert_after_stop_does_not_resurrect_a_student() {
        let students = Arc::new(Mutex::new(Vec::new()));
        let running = AtomicBool::new(false);
        upsert_student(&students, &running, 1, |_| {});
        assert!(students.lock().map(|s| s.is_empty()).unwrap_or(false));
    }

    /// The dashboard polls every second; re-sending every unchanged frame
    /// cost ~8MB/s at 64 students. Only new frames should travel.
    #[test]
    fn snapshot_since_sends_only_frames_that_changed() {
        let port = 42_382;
        let runtime = ServerRuntime::start(
            String::from("Exam"),
            String::from("Course"),
            port.to_string(),
            port,
            None,
            String::new(),
        );
        thread::sleep(Duration::from_millis(200));

        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write_packet(
            &mut stream,
            PacketType::Name,
            &identity_payload("", "Ada", "S-1"),
        )
        .unwrap();
        write_packet(&mut stream, PacketType::Picture, b"frame-1").unwrap();
        thread::sleep(Duration::from_millis(200));

        let first = runtime.snapshot_since(0);
        assert!(first.students[0].image_data_url.is_some());

        let unchanged = runtime.snapshot_since(first.revision);
        assert_eq!(unchanged.students.len(), 1, "student must still be listed");
        assert!(
            unchanged.students[0].image_data_url.is_none(),
            "an unchanged frame must not be re-sent"
        );

        write_packet(&mut stream, PacketType::Picture, b"frame-2").unwrap();
        thread::sleep(Duration::from_millis(200));
        let changed = runtime.snapshot_since(unchanged.revision);
        assert!(changed.students[0].image_data_url.is_some());
    }

    #[test]
    fn stop_disconnects_connected_students() {
        let port = 42_355;
        let mut runtime = ServerRuntime::start(
            String::from("Exam"),
            String::from("Course"),
            port.to_string(),
            port,
            None,
            String::new(),
        );

        thread::sleep(Duration::from_millis(200));

        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write_packet(
            &mut stream,
            PacketType::Name,
            &identity_payload("", "Probe Student", "PROBE-2"),
        )
        .unwrap();
        thread::sleep(Duration::from_millis(200));

        runtime.stop();

        // The server must have shut our socket down: a read now returns
        // EOF/error instead of blocking on an orphaned connection.
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut buffer = [0_u8; 8];
        use std::io::Read;
        let result = stream.read(&mut buffer);
        assert!(matches!(result, Ok(0) | Err(_)), "socket still open: {result:?}");
    }

    #[test]
    fn disconnected_student_becomes_tombstone_then_dismissable() {
        let port = 42_358;
        let runtime = ServerRuntime::start(
            String::from("Exam"),
            String::from("Course"),
            port.to_string(),
            port,
            None,
            String::new(),
        );

        thread::sleep(Duration::from_millis(200));

        // Register, then drop the connection.
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write_packet(
            &mut stream,
            PacketType::Name,
            &identity_payload("", "Ada", "STU-1"),
        )
        .unwrap();
        thread::sleep(Duration::from_millis(150));
        drop(stream);
        thread::sleep(Duration::from_millis(300));

        // Student is kept as an offline tombstone, not removed.
        let snapshot = runtime.snapshot();
        assert_eq!(snapshot.students.len(), 1, "tombstone should remain");
        let tombstone = &snapshot.students[0];
        assert!(!tombstone.connected);
        assert!(tombstone.disconnected_at_ms.is_some());
        let tombstone_id = tombstone.id;

        // Dismissing removes it.
        runtime.dismiss_student(tombstone_id);
        assert!(runtime.snapshot().students.is_empty(), "dismiss should clear tombstone");
    }

    #[test]
    fn reconnect_replaces_own_tombstone() {
        let port = 42_360;
        let runtime = ServerRuntime::start(
            String::from("Exam"),
            String::from("Course"),
            port.to_string(),
            port,
            None,
            String::new(),
        );

        thread::sleep(Duration::from_millis(200));

        // First connection registers and drops.
        let mut first = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write_packet(&mut first, PacketType::Name, &identity_payload("", "Ada", "STU-9")).unwrap();
        thread::sleep(Duration::from_millis(150));
        drop(first);
        thread::sleep(Duration::from_millis(300));
        assert_eq!(runtime.snapshot().students.len(), 1);

        // Same student reconnects — should collapse to one live tile.
        let mut second = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write_packet(&mut second, PacketType::Name, &identity_payload("", "Ada", "STU-9")).unwrap();
        thread::sleep(Duration::from_millis(200));

        let snapshot = runtime.snapshot();
        assert_eq!(snapshot.students.len(), 1, "reconnect should not duplicate");
        assert!(snapshot.students[0].connected, "surviving tile should be live");
    }

    #[test]
    fn server_answers_udp_discovery_probe() {
        let port = 42_351;
        let mut runtime = ServerRuntime::start(
            String::from("Exam"),
            String::from("Course"),
            port.to_string(),
            port,
            None,
            String::new(),
        );

        thread::sleep(Duration::from_millis(200));

        let probe = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        probe
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        probe
            .send_to(DISCOVER_MESSAGE, ("127.0.0.1", port))
            .unwrap();

        let mut buffer = [0_u8; 64];
        let (count, source) = probe.recv_from(&mut buffer).unwrap();
        runtime.stop();

        assert_eq!(&buffer[..count], SERVER_MESSAGE);
        assert_eq!(source.port(), port);
    }

    #[test]
    fn server_keeps_registered_picture_connection_open() {
        let port = 42_349;
        let mut runtime = ServerRuntime::start(
            String::from("Exam"),
            String::from("Course"),
            port.to_string(),
            port,
            None,
            String::new(),
        );

        thread::sleep(Duration::from_millis(200));

        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write_packet(
            &mut stream,
            PacketType::Name,
            &identity_payload("", "Probe Student", "PROBE-1"),
        )
        .unwrap();

        for _ in 0..4 {
            write_packet(&mut stream, PacketType::Picture, b"picture-payload").unwrap();
            thread::sleep(Duration::from_millis(50));
        }

        let snapshot = runtime.snapshot();
        runtime.stop();

        assert_eq!(snapshot.students.len(), 1);
        assert_eq!(snapshot.students[0].name, "Probe Student");
        assert!(snapshot.students[0].image_data_url.is_some());
    }

    #[test]
    fn wrong_join_code_is_rejected_but_correct_one_registers() {
        let port = 42_362;
        let runtime = ServerRuntime::start(
            String::from("Exam"),
            String::from("Course"),
            port.to_string(),
            port,
            None,
            String::from("7GK4"),
        );

        thread::sleep(Duration::from_millis(200));

        // Wrong code: connection is dropped, never registered.
        let mut bad = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write_packet(&mut bad, PacketType::Name, &identity_payload("XXXX", "Mallory", "M-1")).unwrap();
        thread::sleep(Duration::from_millis(200));
        assert!(
            runtime.snapshot().students.is_empty(),
            "wrong code must not register"
        );

        // Correct code: registers normally.
        let mut good = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write_packet(&mut good, PacketType::Name, &identity_payload("7GK4", "Ada", "STU-1")).unwrap();
        thread::sleep(Duration::from_millis(200));
        let students = runtime.snapshot().students;
        assert_eq!(students.len(), 1);
        assert_eq!(students[0].name, "Ada");
    }

    #[test]
    fn clear_evidence_removes_session_folder_only_when_opted_in() {
        let base = std::env::temp_dir().join(format!("examguard_test_{}", now_ms()));
        std::fs::create_dir_all(&base).unwrap();

        // Off by default: folder survives stop().
        let mut kept = ServerRuntime::start(
            String::from("Exam"),
            String::from("Course"),
            String::from("42363"),
            42_363,
            Some(base.clone()),
            String::new(),
        );
        let kept_dir = kept.snapshot().log_dir.map(std::path::PathBuf::from).unwrap();
        assert!(kept_dir.exists());
        kept.stop();
        assert!(kept_dir.exists(), "must keep evidence when not opted in");

        // Opted in: folder deleted on stop().
        let mut cleared = ServerRuntime::start(
            String::from("Exam"),
            String::from("Course"),
            String::from("42364"),
            42_364,
            Some(base.clone()),
            String::new(),
        );
        let cleared_dir = cleared.snapshot().log_dir.map(std::path::PathBuf::from).unwrap();
        cleared.set_clear_evidence(true);
        cleared.stop();
        assert!(!cleared_dir.exists(), "must delete evidence when opted in");

        let _ = std::fs::remove_dir_all(&base);
    }
}
