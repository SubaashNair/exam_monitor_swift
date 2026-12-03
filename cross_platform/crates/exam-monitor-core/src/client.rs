use crate::capture::{capture_primary_screen_jpeg, screen_capture_permitted};
use crate::discovery::{
    discovery_targets, room_tag, tag_in, with_room_tag, DISCOVER_MESSAGE, SERVER_MESSAGE,
};
use crate::protocol::{
    identity_payload, read_packet, write_packet, PacketType, CLIENT_CAPTURE_FAILED,
    CLIENT_NO_SCREEN_PERMISSION, REJECT_WRONG_CODE,
};
use serde::Serialize;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How often a searching client re-sends its discovery probes.
const PROBE_INTERVAL: Duration = Duration::from_secs(1);
/// How long a client with a class code waits before trusting a bare `server`
/// (an older server). New servers send a coded beacon every 2s ahead of the
/// bare one, so within this window a different room has almost certainly
/// identified itself, even if one coded beacon was lost on Wi-Fi.
const BARE_SERVER_GRACE: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Serialize)]
pub struct ClientSnapshot {
    pub is_running: bool,
    pub is_connected: bool,
    pub status: String,
}

pub struct ClientRuntime {
    running: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
    status: Arc<Mutex<String>>,
    worker: Option<JoinHandle<()>>,
}

impl ClientRuntime {
    pub fn start(
        student_name: String,
        student_id: String,
        port: u16,
        server_ip: Option<IpAddr>,
        join_code: String,
    ) -> Self {
        let running = Arc::new(AtomicBool::new(true));
        let connected = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(String::from("Looking for the server...")));

        let worker = {
            let running = Arc::clone(&running);
            let connected = Arc::clone(&connected);
            let status = Arc::clone(&status);

            thread::spawn(move || {
                while running.load(Ordering::SeqCst) {
                    connected.store(false, Ordering::SeqCst);
                    set_status(&status, "Looking for the server...");

                    // A manually entered server IP skips network discovery.
                    let discovered = match server_ip {
                        Some(ip) => Some(ip),
                        None => discover_server(port, &join_code, &running),
                    };

                    match discovered {
                        Some(server_ip) => {
                            let addr = SocketAddr::new(server_ip, port);
                            set_status(&status, format!("Connecting to {addr}..."));

                            match TcpStream::connect_timeout(&addr, Duration::from_secs(4)) {
                                Ok(mut stream) => {
                                    let _ = stream.set_nodelay(true);
                                    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
                                    eprintln!("CLIENT: connected to {addr}");
                                    set_status(&status, "Connected, sending identity...");

                                    let identity =
                                        identity_payload(&join_code, &student_name, &student_id);
                                    if let Err(error) =
                                        write_packet(&mut stream, PacketType::Name, &identity)
                                    {
                                        connected.store(false, Ordering::SeqCst);
                                        set_status(
                                            &status,
                                            format!("Failed to send identity: {error}"),
                                        );
                                        eprintln!("CLIENT: failed to send identity: {error}");
                                        thread::sleep(Duration::from_secs(1));
                                        continue;
                                    }

                                    // The server answers only to refuse; a silent
                                    // socket here means we are accepted.
                                    if let Some(reason) = read_rejection(&mut stream) {
                                        if reason == REJECT_WRONG_CODE {
                                            set_status(
                                                &status,
                                                "Wrong class code — check it with your teacher, \
                                                 then press Stop and rejoin.",
                                            );
                                            eprintln!("CLIENT: rejected, wrong class code");
                                            running.store(false, Ordering::SeqCst);
                                            // Return, not break: the post-loop
                                            // "Stopped" would erase the reason.
                                            return;
                                        }
                                    }

                                    // A blocked screen would otherwise stream a
                                    // wallpaper and look perfectly monitored.
                                    // Asked only once admitted, so a wrong code
                                    // never triggers the OS permission prompt.
                                    let capture_ok = screen_capture_permitted();
                                    if capture_ok {
                                        set_status(
                                            &status,
                                            "Connected, waiting for first screen frame...",
                                        );
                                    } else {
                                        let _ = write_packet(
                                            &mut stream,
                                            PacketType::Message,
                                            CLIENT_NO_SCREEN_PERMISSION.as_bytes(),
                                        );
                                        set_status(
                                            &status,
                                            "Screen recording is blocked — allow it in System \
                                             Settings > Privacy & Security > Screen Recording, \
                                             then restart this app.",
                                        );
                                        eprintln!("CLIENT: screen capture permission denied");
                                    }

                                    let stream_result = catch_unwind(AssertUnwindSafe(|| {
                                        stream_frames(
                                            &mut stream,
                                            &running,
                                            &connected,
                                            &status,
                                            capture_ok,
                                        )
                                    }));

                                    connected.store(false, Ordering::SeqCst);

                                    if running.load(Ordering::SeqCst) {
                                        match stream_result {
                                            Ok(()) => {
                                                set_status(&status, "Disconnected from server");
                                                eprintln!("CLIENT: stream ended");
                                            }
                                            Err(_) => {
                                                set_status(
                                                    &status,
                                                    "Screen sharing worker crashed",
                                                );
                                                eprintln!("CLIENT: screen sharing worker panicked");
                                            }
                                        }
                                    }
                                }
                                Err(error) => {
                                    connected.store(false, Ordering::SeqCst);
                                    set_status(&status, format!("Connection failed: {error}"));
                                    eprintln!("CLIENT: connection to {addr} failed: {error}");
                                    thread::sleep(Duration::from_secs(1));
                                }
                            }
                        }
                        None => {
                            // Only happens on stop or socket failure; the
                            // sleep just guards against a bind-error spin.
                            thread::sleep(Duration::from_secs(1));
                        }
                    }
                }

                connected.store(false, Ordering::SeqCst);
                set_status(&status, "Stopped");
            })
        };

        Self {
            running,
            connected,
            status,
            worker: Some(worker),
        }
    }

    pub fn stop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        self.connected.store(false, Ordering::SeqCst);
        set_status(&self.status, "Stopped");

        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }

    pub fn snapshot(&self) -> ClientSnapshot {
        ClientSnapshot {
            is_running: self.running.load(Ordering::SeqCst),
            is_connected: self.connected.load(Ordering::SeqCst),
            status: self
                .status
                .lock()
                .map(|value| value.clone())
                .unwrap_or_else(|_| String::from("Status unavailable")),
        }
    }
}

impl Drop for ClientRuntime {
    fn drop(&mut self) {
        self.stop();
    }
}

fn stream_frames(
    stream: &mut TcpStream,
    running: &Arc<AtomicBool>,
    connected: &Arc<AtomicBool>,
    status: &Arc<Mutex<String>>,
    capture_ok: bool,
) {
    let mut sent_frames = 0_u64;
    let mut capture_failing = false;

    while running.load(Ordering::SeqCst) {
        // 1280px keeps the teacher's zoomed view sharp; 2fps matches what
        // the dashboard actually displays (it polls at 1fps), so the wider
        // frames don't cost extra bandwidth versus the old 720px at 5fps.
        match capture_primary_screen_jpeg(60, 1280) {
            Ok(frame) => {
                if let Err(error) = write_packet(stream, PacketType::Picture, &frame) {
                    connected.store(false, Ordering::SeqCst);
                    set_status(status, format!("Disconnected from server: {error}"));
                    eprintln!("CLIENT: failed to send screen frame: {error}");
                    break;
                }

                sent_frames += 1;
                let first_frame = !connected.swap(true, Ordering::SeqCst);
                let recovered = std::mem::take(&mut capture_failing);
                // A blocked screen still yields (wallpaper) frames; keep
                // telling the student to grant permission instead.
                if capture_ok && (first_frame || recovered) {
                    set_status(status, "Screen sharing is active");
                }
                if first_frame {
                    eprintln!("CLIENT: first screen frame sent ({} bytes)", frame.len());
                } else if sent_frames % 20 == 0 {
                    eprintln!(
                        "CLIENT: sent {sent_frames} screen frames, latest {} bytes",
                        frame.len()
                    );
                }
            }
            Err(error) => {
                // The permission instruction outranks a generic failure.
                if capture_ok {
                    set_status(status, format!("Screen capture failed: {error}"));
                }
                if !capture_failing {
                    eprintln!("CLIENT: screen capture failed: {error}");
                }
                capture_failing = true;
                // Keepalive: a silent socket is reaped as idle after 30s,
                // which made the student flicker offline/online. This also
                // flags the tile so the teacher knows why it is blank.
                if let Err(error) = write_packet(
                    stream,
                    PacketType::Message,
                    CLIENT_CAPTURE_FAILED.as_bytes(),
                ) {
                    connected.store(false, Ordering::SeqCst);
                    set_status(status, format!("Disconnected from server: {error}"));
                    eprintln!("CLIENT: failed to send capture-failed keepalive: {error}");
                    break;
                }
            }
        }

        thread::sleep(Duration::from_millis(500));
    }
}

/// What a searching client heard.
#[derive(Debug, PartialEq)]
enum Heard {
    /// A server announcing the room tag of the code we are looking for.
    OurRoom,
    /// A server announcing another room that maps to the same port.
    OtherRoom,
    /// A bare `server`: an older server, or a new one's beacon for older clients.
    BareServer,
    /// Anything else, e.g. the echo of our own probe.
    Noise,
}

fn classify(datagram: &[u8], code: &str) -> Heard {
    if datagram == SERVER_MESSAGE {
        return Heard::BareServer;
    }
    match tag_in(datagram, SERVER_MESSAGE) {
        Some(theirs) if code.trim().is_empty() || theirs == room_tag(code).as_bytes() => {
            Heard::OurRoom
        }
        Some(_) => Heard::OtherRoom,
        None => Heard::Noise,
    }
}

fn discover_server(port: u16, code: &str, running: &Arc<AtomicBool>) -> Option<IpAddr> {
    // Bind to the room port so we can hear the server's broadcast beacons.
    // Fall back to an ephemeral port (probe replies still reach us there)
    // when the room port is taken, e.g. by a server on the same machine.
    let socket = match UdpSocket::bind(("0.0.0.0", port)) {
        Ok(socket) => socket,
        Err(error) => {
            eprintln!("CLIENT: UDP bind on port {port} failed ({error}), using ephemeral port");
            match UdpSocket::bind(("0.0.0.0", 0)) {
                Ok(socket) => socket,
                Err(error) => {
                    eprintln!("CLIENT: failed to bind UDP discovery socket: {error}");
                    return None;
                }
            }
        }
    };

    if let Err(error) = socket.set_broadcast(true) {
        eprintln!("CLIENT: failed to enable UDP broadcast: {error}");
    }
    if let Err(error) = socket.set_read_timeout(Some(Duration::from_secs(1))) {
        eprintln!("CLIENT: failed to set UDP read timeout: {error}");
    }

    // Probing loopback over UDP (rather than just opening a TCP socket to it)
    // means only a real Exam Guard server answers. A plain TCP connect would
    // accept *any* unrelated local service that happened to hold this port.
    let mut targets = discovery_targets(port);
    targets.push(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    let mut probe_error_logged = false;
    let mut buffer = [0_u8; 64];
    let mut last_probe: Option<Instant> = None;
    // Only a coded probe: a bare one would make every room on this port
    // answer, which is exactly the mix-up the code is there to prevent.
    let probe = if code.trim().is_empty() {
        DISCOVER_MESSAGE.to_vec()
    } else {
        with_room_tag(DISCOVER_MESSAGE, code)
    };
    // Machines that announced a different code. Their bare beacons (sent for
    // older clients) must not be mistaken for an older server of ours.
    // ponytail: keyed by IP; two rooms on one machine would need IP+port.
    let mut other_rooms = std::collections::HashSet::new();
    let search_started = Instant::now();
    let trust_bare = |other_rooms: &std::collections::HashSet<IpAddr>, ip: IpAddr| {
        code.trim().is_empty()
            || (search_started.elapsed() >= BARE_SERVER_GRACE && !other_rooms.contains(&ip))
    };

    // Probe roughly once per second until the server appears or the client
    // stops. Giving up and sleeping between search rounds (the old design)
    // left deaf gaps where a freshly started room went unnoticed for up to
    // 8 seconds; continuous listening caps connect latency at ~1 second.
    //
    // Probes are sent on a timer, never per received datagram: bound to the
    // room port, this socket hears echoes of its own probes (loopback and
    // looped-back broadcast). Re-probing on each echo made it spin a CPU core
    // and fill its receive buffer with echoes, burying the server's beacons.
    while running.load(Ordering::SeqCst) {
        let probe_due = last_probe.is_none_or(|at| at.elapsed() >= PROBE_INTERVAL);
        if probe_due {
            for target in &targets {
                if let Err(error) = socket.send_to(&probe, target) {
                    if !probe_error_logged {
                        eprintln!("CLIENT: discovery probe to {target} failed: {error}");
                        probe_error_logged = true;
                    }
                }
            }
            last_probe = Some(Instant::now());
        }

        match socket.recv_from(&mut buffer) {
            Ok((count, source)) => match classify(&buffer[..count], code) {
                Heard::OurRoom => {
                    eprintln!("CLIENT: discovered server at {source}");
                    return Some(source.ip());
                }
                Heard::BareServer if trust_bare(&other_rooms, source.ip()) => {
                    eprintln!("CLIENT: discovered older server at {source}");
                    return Some(source.ip());
                }
                Heard::OtherRoom => {
                    if other_rooms.insert(source.ip()) {
                        eprintln!("CLIENT: ignoring another room at {source}");
                    }
                }
                Heard::BareServer | Heard::Noise => {}
            },
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    || error.kind() == io::ErrorKind::TimedOut => {}
            // Windows surfaces ICMP port-unreachable replies to earlier
            // probes as ConnectionReset on the next recv; keep listening.
            Err(error) => {
                if !probe_error_logged {
                    eprintln!("CLIENT: discovery receive failed: {error}");
                    probe_error_logged = true;
                }
                thread::sleep(Duration::from_millis(300));
            }
        }
    }

    None
}

/// Look for a short refusal from the server. Returns `None` on the normal
/// path (the server stays silent), so an accepted client only pauses briefly.
fn read_rejection(stream: &mut TcpStream) -> Option<String> {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));
    let packet = read_packet(stream).ok();
    let _ = stream.set_read_timeout(None);

    packet.and_then(|packet| match packet.packet_type {
        PacketType::Message => Some(String::from_utf8_lossy(&packet.payload).to_string()),
        _ => None,
    })
}

fn set_status(status: &Arc<Mutex<String>>, value: impl Into<String>) {
    if let Ok(mut current) = status.lock() {
        *current = value.into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::ServerRuntime;

    /// The everyday ordering: the teacher starts the room, then a student
    /// opens the client. Here the server owns the room port, so it answers
    /// the client's probe directly and discovery should be near-instant.
    #[test]
    fn discovery_finds_a_room_that_is_already_running() {
        let port = 42_372;
        let mut runtime = ServerRuntime::start(
            String::from("Exam"),
            String::from("Course"),
            port.to_string(),
            port,
            None,
            String::new(),
        );
        thread::sleep(Duration::from_millis(300));

        let running = Arc::new(AtomicBool::new(true));
        let started = std::time::Instant::now();
        let found = discover_server(port, "", &running);
        let elapsed = started.elapsed();

        runtime.stop();
        running.store(false, Ordering::SeqCst);

        assert!(found.is_some(), "a running room must be discoverable");
        assert!(
            elapsed < Duration::from_secs(3),
            "discovery took {elapsed:?}; students should not wait this long"
        );
    }

    #[test]
    fn classify_tells_rooms_apart_and_still_accepts_older_servers() {
        let ours = with_room_tag(SERVER_MESSAGE, "7GK4");
        assert_eq!(classify(&ours, "7gk4"), Heard::OurRoom);
        assert_eq!(
            classify(&with_room_tag(SERVER_MESSAGE, "BBBB"), "7GK4"),
            Heard::OtherRoom
        );
        assert_eq!(classify(SERVER_MESSAGE, "7GK4"), Heard::BareServer);
        assert_eq!(
            classify(&with_room_tag(DISCOVER_MESSAGE, "7GK4"), "7GK4"),
            Heard::Noise
        );
        assert_eq!(classify(&ours, ""), Heard::OurRoom);
    }

    /// An older server only ever says a bare `server`. It must still be
    /// found, but not before newer rooms have had time to identify
    /// themselves (so a lost coded beacon can't send a student to the
    /// wrong room).
    #[test]
    fn older_server_is_trusted_only_after_a_grace_period() {
        let port = 42_386;
        // Bound like a real server (wildcard), so the client must fall back to
        // an ephemeral port on every OS. A loopback-only bind lets Windows
        // route the reply to 127.0.0.1:port back into this same socket.
        let legacy = UdpSocket::bind(("0.0.0.0", port)).unwrap();
        legacy
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let responder = {
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                let mut buffer = [0_u8; 64];
                while !stop.load(Ordering::SeqCst) {
                    // Like an older server: any probe gets a bare `server`.
                    if let Ok((count, source)) = legacy.recv_from(&mut buffer) {
                        if buffer[..count].starts_with(DISCOVER_MESSAGE) {
                            let _ = legacy.send_to(SERVER_MESSAGE, source);
                        }
                    }
                }
            })
        };

        let running = Arc::new(AtomicBool::new(true));
        {
            let running = Arc::clone(&running);
            thread::spawn(move || {
                thread::sleep(Duration::from_secs(10));
                running.store(false, Ordering::SeqCst);
            });
        }
        let started = std::time::Instant::now();
        let found = discover_server(port, "AAAA", &running);
        let elapsed = started.elapsed();
        stop.store(true, Ordering::SeqCst);
        let _ = responder.join();

        assert!(found.is_some(), "an older server must still be found");
        assert!(
            elapsed >= BARE_SERVER_GRACE,
            "trusted a bare beacon after only {elapsed:?}"
        );
    }

    /// Two rooms whose codes hash to the same port: a student of room BBBB
    /// must not lock onto room AAAA (and then be told their correct code is
    /// wrong), while AAAA's own students still find it.
    #[test]
    fn discovery_ignores_a_different_room_on_the_same_port() {
        let port = 42_384;
        let mut runtime = ServerRuntime::start(
            String::from("Exam"),
            String::from("Course"),
            port.to_string(),
            port,
            None,
            String::from("AAAA"),
        );
        thread::sleep(Duration::from_millis(300));

        let search = |code: &'static str| {
            let running = Arc::new(AtomicBool::new(true));
            let watchdog = Arc::clone(&running);
            thread::spawn(move || {
                thread::sleep(Duration::from_secs(3));
                watchdog.store(false, Ordering::SeqCst);
            });
            discover_server(port, code, &running)
        };
        let other_room = search("BBBB");
        let own_room = search("AAAA");
        runtime.stop();

        assert!(other_room.is_none(), "BBBB student locked onto room AAAA");
        assert!(own_room.is_some(), "AAAA student could not find its room");
    }

    /// The wrong-code explanation used to be overwritten by "Stopped" the
    /// moment the worker exited, so the student never saw why.
    #[test]
    fn wrong_code_message_survives_the_worker_exiting() {
        let port = 42_376;
        let mut server = ServerRuntime::start(
            String::from("Exam"),
            String::from("Course"),
            port.to_string(),
            port,
            None,
            String::from("7GK4"),
        );
        thread::sleep(Duration::from_millis(200));

        let mut client = ClientRuntime::start(
            String::from("Ada"),
            String::new(),
            port,
            Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            String::from("XXXX"),
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while client.snapshot().is_running && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(100));
        }
        // Let the worker finish whatever it does after leaving its loop.
        thread::sleep(Duration::from_millis(200));
        let status = client.snapshot().status;

        client.stop();
        server.stop();
        assert!(
            status.contains("Wrong class code"),
            "student must be told the code is wrong, saw: {status}"
        );
    }

    #[test]
    fn discovery_finds_server_started_after_search_began() {
        let port = 42_357;
        let running = Arc::new(AtomicBool::new(true));

        // Watchdog so a regression fails the test instead of hanging it.
        {
            let running = Arc::clone(&running);
            thread::spawn(move || {
                thread::sleep(Duration::from_secs(10));
                running.store(false, Ordering::SeqCst);
            });
        }

        let searcher = {
            let running = Arc::clone(&running);
            thread::spawn(move || discover_server(port, "", &running))
        };

        // The student is already searching; the teacher starts the room late.
        thread::sleep(Duration::from_millis(1_500));
        let mut runtime = ServerRuntime::start(
            String::from("Exam"),
            String::from("Course"),
            port.to_string(),
            port,
            None,
            String::new(),
        );
        let server_started = std::time::Instant::now();

        let found = searcher.join().unwrap();
        let latency = server_started.elapsed();
        runtime.stop();
        running.store(false, Ordering::SeqCst);

        assert!(found.is_some(), "discovery never noticed the late-started server");
        // Beacons go out every 2s. A searcher that floods its own socket
        // with echoed probes buries (or drops) them and takes far longer.
        assert!(
            latency < Duration::from_secs(5),
            "late-started room took {latency:?} to discover"
        );
    }
}
