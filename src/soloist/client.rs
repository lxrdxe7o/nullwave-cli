use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{self, ErrorKind};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use directories::ProjectDirs;
use tungstenite::{HandshakeError, Message, WebSocket};

use crate::soloist::{SoloistCommand, SoloistEvent};

const DISCOVERY_PROBE_TIMEOUT: Duration = Duration::from_millis(150);
const WORKER_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const WORKER_POLL_INTERVAL: Duration = Duration::from_millis(50);
const INITIAL_RECONNECT_BACKOFF: Duration = Duration::from_millis(250);
const MAX_RECONNECT_BACKOFF: Duration = Duration::from_secs(5);
const DEFAULT_QUEUE_LIMIT: u32 = 80;

/// Source used to locate a Soloist WebSocket endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EndpointSource {
    Explicit(SocketAddr),
    Discovery(Option<PathBuf>),
}

/// Errors returned by [`SoloistClient`] operations.
#[derive(Debug)]
pub enum ClientError {
    Io(io::Error),
    Ws(Box<tungstenite::Error>),
    Json(serde_json::Error),
    Closed,
    InvalidEndpoint(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Ws(err) => write!(f, "WebSocket error: {err}"),
            Self::Json(err) => write!(f, "JSON parse error: {err}"),
            Self::Closed => write!(f, "WebSocket connection closed"),
            Self::InvalidEndpoint(ep) => write!(f, "invalid Soloist WebSocket endpoint: {ep}"),
        }
    }
}

impl std::error::Error for ClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Ws(err) => Some(err),
            Self::Json(err) => Some(err),
            Self::Closed | Self::InvalidEndpoint(_) => None,
        }
    }
}

impl From<io::Error> for ClientError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<serde_json::Error> for ClientError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

impl From<tungstenite::Error> for ClientError {
    fn from(err: tungstenite::Error) -> Self {
        map_ws_err(err)
    }
}

/// Returns the platform-default data directory where Soloist writes `ws.addr` and `ws.port`.
pub fn default_soloist_data_dir() -> Option<PathBuf> {
    let proj = ProjectDirs::from("", "", "soloist");
    default_soloist_data_dir_with(cfg!(target_os = "linux"), proj.as_ref(), |k| {
        std::env::var_os(k)
    })
}

fn default_soloist_data_dir_with(
    is_linux: bool,
    proj: Option<&ProjectDirs>,
    env: impl Fn(&str) -> Option<OsString>,
) -> Option<PathBuf> {
    if is_linux
        && let Some(state_dir) = env("STATE_DIRECTORY")
            .filter(|raw| !raw.is_empty() && raw.to_str().is_none_or(|s| !s.trim().is_empty()))
    {
        return Some(PathBuf::from(state_dir));
    }
    proj.map(|p| p.data_local_dir().to_path_buf())
}

/// Resolves the Soloist data directory, honoring a non-empty explicit path over the OS default.
pub fn resolve_data_dir(explicit: Option<&Path>) -> Option<PathBuf> {
    explicit
        .filter(|p| !p.as_os_str().is_empty() && p.to_str().is_none_or(|s| !s.trim().is_empty()))
        .map(PathBuf::from)
        .or_else(default_soloist_data_dir)
}

/// Reads `ws.addr` and `ws.port` from Soloist's data directory and verifies TCP reachability.
pub fn discover_ws_addr(data_dir: Option<&Path>) -> Option<SocketAddr> {
    let dir = resolve_data_dir(data_dir)?;
    let raw_addr = fs::read_to_string(dir.join("ws.addr")).ok()?;
    let raw_port = fs::read_to_string(dir.join("ws.port")).ok()?;
    let socket_addr = parse_discovery_endpoint(&raw_addr, &raw_port)?;
    TcpStream::connect_timeout(&socket_addr, DISCOVERY_PROBE_TIMEOUT).ok()?;
    Some(socket_addr)
}

fn parse_discovery_endpoint(raw_addr: &str, raw_port: &str) -> Option<SocketAddr> {
    let port: u16 = raw_port.trim().parse().ok()?;
    if port == 0 {
        return None;
    }

    let trimmed = raw_addr.trim();
    let bare = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    let ip: IpAddr = bare.parse().ok()?;
    let connect_ip = match ip {
        IpAddr::V4(v4) if v4.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(v6) if v6.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        other => other,
    };
    Some(SocketAddr::new(connect_ip, port))
}

/// Synchronous WebSocket client for Spotify Soloist.
pub struct SoloistClient {
    ws: WebSocket<TcpStream>,
    current_read_timeout: Option<Duration>,
}

enum ReadStep {
    Event(Box<SoloistEvent>),
    Continue,
    TimedOut,
}

impl SoloistClient {
    /// Connects to a Soloist WebSocket endpoint over plain TCP within `timeout`.
    pub fn connect(addr: SocketAddr, timeout: Duration) -> Result<Self, ClientError> {
        if addr.port() == 0 {
            return Err(ClientError::InvalidEndpoint(addr.to_string()));
        }

        let stream = TcpStream::connect_timeout(&addr, timeout)?;
        stream.set_nodelay(true)?;
        let handshake_timeout = (!timeout.is_zero()).then_some(timeout);
        stream.set_read_timeout(handshake_timeout)?;
        stream.set_write_timeout(Some(timeout.max(Duration::from_secs(2))))?;

        let (mut ws, _) =
            tungstenite::client(format!("ws://{addr}"), stream).map_err(|err| match err {
                HandshakeError::Failure(ws_err) => map_ws_err(ws_err),
                HandshakeError::Interrupted(_) => ClientError::Io(io::Error::new(
                    ErrorKind::TimedOut,
                    "WebSocket handshake timed out",
                )),
            })?;

        ws.get_mut().set_read_timeout(None)?;
        Ok(Self {
            ws,
            current_read_timeout: None,
        })
    }

    /// Serializes and sends one or more command frames to Soloist.
    pub fn send(&mut self, cmd: &SoloistCommand) -> Result<(), ClientError> {
        for frame in cmd.to_wire_frames() {
            self.ws
                .send(Message::text(frame))
                .map_err(map_ws_err)?;
        }
        Ok(())
    }

    /// Blocks until the next parsed Soloist event arrives or the connection closes.
    pub fn recv(&mut self) -> Result<SoloistEvent, ClientError> {
        self.set_read_timeout(None)?;
        loop {
            if let ReadStep::Event(ev) = read_ws_step(&mut self.ws, true)? {
                return Ok(*ev);
            }
        }
    }

    /// Waits up to `dur` for the next parsed Soloist event, returning `Ok(None)` on timeout.
    pub fn recv_timeout(&mut self, dur: Duration) -> Result<Option<SoloistEvent>, ClientError> {
        if dur.is_zero() {
            return self.recv_nonblocking();
        }

        // Apply `dur` directly on the first attempt so steady polling hits the cached timeout.
        self.set_read_timeout(Some(dur))?;
        let deadline = Instant::now() + dur;
        let mut first = true;
        loop {
            if !first {
                let Some(remaining) = deadline
                    .checked_duration_since(Instant::now())
                    .filter(|d| !d.is_zero())
                else {
                    return Ok(None);
                };
                self.set_read_timeout(Some(remaining))?;
            }
            first = false;
            match read_ws_step(&mut self.ws, true)? {
                ReadStep::Event(ev) => return Ok(Some(*ev)),
                ReadStep::Continue => {}
                ReadStep::TimedOut => return Ok(None),
            }
        }
    }

    fn recv_nonblocking(&mut self) -> Result<Option<SoloistEvent>, ClientError> {
        self.ws.get_mut().set_nonblocking(true)?;
        let res = loop {
            match read_ws_step(&mut self.ws, false) {
                Ok(ReadStep::Event(ev)) => break Ok(Some(*ev)),
                Ok(ReadStep::Continue) => continue,
                Ok(ReadStep::TimedOut) => break Ok(None),
                Err(err) => break Err(err),
            }
        };
        let restore_res = self.ws.get_mut().set_nonblocking(false);
        // Re-apply tracked read timeout because switching blocking modes can reset socket options on some OSes.
        let timeout_res = self
            .ws
            .get_mut()
            .set_read_timeout(self.current_read_timeout);
        let event = res?;
        restore_res?;
        timeout_res?;
        Ok(event)
    }

    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        if self.current_read_timeout != timeout {
            self.ws.get_mut().set_read_timeout(timeout)?;
            self.current_read_timeout = timeout;
        }
        Ok(())
    }

    fn close_gracefully(&mut self) {
        let _ = self.ws.close(None);
        let _ = self.ws.flush();
    }
}

fn read_ws_step<S: io::Read + io::Write>(
    ws: &mut WebSocket<S>,
    flush_pong: bool,
) -> Result<ReadStep, ClientError> {
    match ws.read() {
        Ok(Message::Text(txt)) => {
            if txt.trim().is_empty() {
                return Ok(ReadStep::Continue);
            }
            Ok(ReadStep::Event(Box::new(SoloistEvent::from_json(
                txt.as_str(),
            )?)))
        }
        Ok(Message::Ping(_)) => {
            // Tungstenite queues the RFC 6455 Pong automatically; flush promptly when blocking.
            if flush_pong {
                match ws.flush() {
                    Ok(()) => {}
                    Err(tungstenite::Error::Io(ref err))
                        if is_would_block(err) || err.kind() == ErrorKind::Interrupted => {}
                    Err(err) => return Err(map_ws_err(err)),
                }
            }
            Ok(ReadStep::Continue)
        }
        Ok(Message::Pong(_) | Message::Binary(_) | Message::Frame(_)) => Ok(ReadStep::Continue),
        Ok(Message::Close(_)) => {
            if flush_pong {
                let _ = ws.flush();
            }
            Err(ClientError::Closed)
        }
        Err(tungstenite::Error::Io(ref err)) if err.kind() == ErrorKind::Interrupted => {
            Ok(ReadStep::Continue)
        }
        Err(tungstenite::Error::Io(ref err)) if is_would_block(err) => Ok(ReadStep::TimedOut),
        Err(err) => Err(map_ws_err(err)),
    }
}

fn is_would_block(err: &io::Error) -> bool {
    matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
}

fn map_ws_err(err: tungstenite::Error) -> ClientError {
    match err {
        tungstenite::Error::ConnectionClosed
        | tungstenite::Error::AlreadyClosed
        | tungstenite::Error::Protocol(
            tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
        ) => ClientError::Closed,
        tungstenite::Error::Io(ref io_err) if io_err.kind() == ErrorKind::UnexpectedEof => {
            ClientError::Closed
        }
        other => ClientError::Ws(Box::new(other)),
    }
}

/// Lifecycle and parsed wire events emitted by the background WebSocket worker.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum WsWorkerEvent {
    Connected(SocketAddr),
    Disconnected(String),
    Event(SoloistEvent),
}

/// Control handle for a running Soloist WebSocket worker thread.
pub struct WsWorkerHandle {
    pub cmd_tx: Sender<SoloistCommand>,
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl WsWorkerHandle {
    /// Signals the background WebSocket worker to exit promptly.
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
    }
}

impl Drop for WsWorkerHandle {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// Spawns a background thread that maintains a Soloist WS session with discovery and backoff.
pub fn spawn_ws_worker(source: EndpointSource, event_tx: Sender<WsWorkerEvent>) -> WsWorkerHandle {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let shutdown = Arc::new(AtomicBool::new(false));
    let worker_shutdown = Arc::clone(&shutdown);

    let thread = thread::spawn(move || {
        run_ws_worker(source, cmd_rx, event_tx, &worker_shutdown);
    });

    WsWorkerHandle {
        cmd_tx,
        shutdown,
        thread: Some(thread),
    }
}

fn handle_worker_disconnect(
    reason: String,
    notified_disconnected: &mut bool,
    backoff: &mut Duration,
    event_tx: &Sender<WsWorkerEvent>,
    shutdown: &AtomicBool,
) -> bool {
    if !*notified_disconnected {
        if event_tx.send(WsWorkerEvent::Disconnected(reason)).is_err() {
            return false;
        }
        *notified_disconnected = true;
    }
    sleep_with_shutdown(*backoff, shutdown);
    *backoff = (*backoff * 2).min(MAX_RECONNECT_BACKOFF);
    true
}

fn run_ws_worker(
    source: EndpointSource,
    cmd_rx: Receiver<SoloistCommand>,
    event_tx: Sender<WsWorkerEvent>,
    shutdown: &AtomicBool,
) {
    let mut backoff = INITIAL_RECONNECT_BACKOFF;
    let mut notified_disconnected = false;

    while !shutdown.load(Ordering::Acquire) {
        let endpoint = match &source {
            EndpointSource::Explicit(addr) => Some(*addr),
            EndpointSource::Discovery(dir) => discover_ws_addr(dir.as_deref()),
        };

        let Some(addr) = endpoint else {
            if !handle_worker_disconnect(
                "no reachable Soloist endpoint".to_owned(),
                &mut notified_disconnected,
                &mut backoff,
                &event_tx,
                shutdown,
            ) {
                return;
            }
            continue;
        };

        let mut client = match SoloistClient::connect(addr, WORKER_CONNECT_TIMEOUT) {
            Ok(client) => client,
            Err(err) => {
                if !handle_worker_disconnect(
                    err.to_string(),
                    &mut notified_disconnected,
                    &mut backoff,
                    &event_tx,
                    shutdown,
                ) {
                    return;
                }
                continue;
            }
        };

        backoff = INITIAL_RECONNECT_BACKOFF;
        notified_disconnected = false;
        if event_tx.send(WsWorkerEvent::Connected(addr)).is_err() {
            client.close_gracefully();
            return;
        }

        let keep_running = drive_connected_session(&mut client, &cmd_rx, &event_tx, shutdown);
        drop(client);
        if !keep_running {
            return;
        }

        if !shutdown.load(Ordering::Acquire) {
            notified_disconnected = true;
            sleep_with_shutdown(backoff, shutdown);
            backoff = (backoff * 2).min(MAX_RECONNECT_BACKOFF);
        }
    }
}

/// Returns `true` to continue reconnecting, or `false` when the worker should terminate.
fn drive_connected_session(
    client: &mut SoloistClient,
    cmd_rx: &Receiver<SoloistCommand>,
    event_tx: &Sender<WsWorkerEvent>,
    shutdown: &AtomicBool,
) -> bool {
    let mut fetched_queue = false;
    while !shutdown.load(Ordering::Acquire) {
        loop {
            match cmd_rx.try_recv() {
                Ok(cmd) => {
                    if let Err(err) = client.send(&cmd) {
                        return event_tx
                            .send(WsWorkerEvent::Disconnected(err.to_string()))
                            .is_ok();
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    client.close_gracefully();
                    return false;
                }
            }
        }

        match client.recv_timeout(WORKER_POLL_INTERVAL) {
            Ok(Some(event)) => {
                let refresh_queue = match &event {
                    SoloistEvent::TrackChanged { .. } => true,
                    SoloistEvent::AuthState { logged_in: true, .. } => {
                        fetched_queue = true;
                        true
                    }
                    SoloistEvent::AuthState {
                        logged_in: false, ..
                    } => {
                        fetched_queue = false;
                        false
                    }
                    SoloistEvent::PlaybackState(_) if !fetched_queue => {
                        fetched_queue = true;
                        true
                    }
                    _ => false,
                };
                if event_tx.send(WsWorkerEvent::Event(event)).is_err() {
                    client.close_gracefully();
                    return false;
                }
                if refresh_queue
                    && let Err(err) = client.send(&SoloistCommand::GetQueue {
                        limit: Some(DEFAULT_QUEUE_LIMIT),
                    })
                {
                    return event_tx
                        .send(WsWorkerEvent::Disconnected(err.to_string()))
                        .is_ok();
                }
            }
            Ok(None) => {}
            Err(ClientError::Json(_)) => continue,
            Err(err) => {
                if shutdown.load(Ordering::Acquire) {
                    return false;
                }
                return event_tx
                    .send(WsWorkerEvent::Disconnected(err.to_string()))
                    .is_ok();
            }
        }
    }

    client.close_gracefully();
    false
}

fn sleep_with_shutdown(duration: Duration, shutdown: &AtomicBool) {
    let deadline = Instant::now() + duration;
    while !shutdown.load(Ordering::Acquire) {
        let Some(remaining) = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
        else {
            break;
        };
        thread::sleep(remaining.min(WORKER_POLL_INTERVAL));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::tests::TempTestDir;
    use std::error::Error;
    use std::net::TcpListener;

    #[test]
    fn default_data_dir_honors_linux_state_directory_only_on_linux() {
        let custom = OsString::from("/var/lib/soloist");
        assert_eq!(
            default_soloist_data_dir_with(true, None, |k| {
                (k == "STATE_DIRECTORY").then(|| custom.clone())
            }),
            Some(PathBuf::from("/var/lib/soloist"))
        );
        assert_eq!(
            default_soloist_data_dir_with(true, None, |_| Some(OsString::from("   "))),
            None
        );
        assert_eq!(
            default_soloist_data_dir_with(false, None, |k| {
                (k == "STATE_DIRECTORY").then(|| custom.clone())
            }),
            None
        );
        let proj = ProjectDirs::from("", "", "soloist");
        assert_eq!(
            default_soloist_data_dir_with(true, proj.as_ref(), |_| Some(OsString::new())),
            proj.as_ref().map(|p| p.data_local_dir().to_path_buf())
        );
    }

    #[test]
    fn resolve_data_dir_honors_explicit_and_ignores_blank() {
        let dir = TempTestDir::new("explicit_data_dir");
        assert_eq!(
            resolve_data_dir(Some(dir.path())),
            Some(dir.path().to_path_buf())
        );
        assert_eq!(
            resolve_data_dir(Some(Path::new(""))),
            default_soloist_data_dir()
        );
        assert_eq!(
            resolve_data_dir(Some(Path::new("   "))),
            default_soloist_data_dir()
        );
        assert_eq!(resolve_data_dir(None), default_soloist_data_dir());
    }

    #[test]
    fn discover_ws_addr_maps_unspecified_and_rejects_invalid_files() {
        let dir = TempTestDir::new("discover_addr");
        assert_eq!(discover_ws_addr(Some(dir.path())), None);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        fs::write(dir.path().join("ws.addr"), " 0.0.0.0 \n").unwrap();
        fs::write(dir.path().join("ws.port"), format!(" {port} \n")).unwrap();
        assert_eq!(
            discover_ws_addr(Some(dir.path())),
            Some(SocketAddr::from(([127, 0, 0, 1], port)))
        );

        fs::write(dir.path().join("ws.port"), "0").unwrap();
        assert_eq!(discover_ws_addr(Some(dir.path())), None);

        fs::write(dir.path().join("ws.port"), "not-a-port").unwrap();
        assert_eq!(discover_ws_addr(Some(dir.path())), None);

        fs::write(dir.path().join("ws.addr"), "not-an-ip").unwrap();
        fs::write(dir.path().join("ws.port"), port.to_string()).unwrap();
        assert_eq!(discover_ws_addr(Some(dir.path())), None);

        if let Ok(v6_listener) = TcpListener::bind("[::1]:0") {
            let v6_port = v6_listener.local_addr().unwrap().port();
            fs::write(dir.path().join("ws.addr"), "[::]").unwrap();
            fs::write(dir.path().join("ws.port"), v6_port.to_string()).unwrap();
            assert_eq!(
                discover_ws_addr(Some(dir.path())),
                Some(SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], v6_port)))
            );
        }
    }

    #[test]
    fn client_error_formats_and_exposes_sources() {
        let io_err = ClientError::from(io::Error::new(ErrorKind::TimedOut, "timeout"));
        assert!(io_err.to_string().contains("timeout"));
        assert!(io_err.source().is_some());

        let closed = ClientError::from(tungstenite::Error::ConnectionClosed);
        assert!(matches!(closed, ClientError::Closed));
        assert!(closed.source().is_none());

        let invalid = ClientError::InvalidEndpoint("127.0.0.1:0".to_owned());
        assert!(invalid.to_string().contains("127.0.0.1:0"));
        assert!(invalid.source().is_none());

        let connect_err =
            SoloistClient::connect("127.0.0.1:0".parse().unwrap(), Duration::from_millis(50))
                .err()
                .expect("port 0 should fail");
        assert!(matches!(connect_err, ClientError::InvalidEndpoint(_)));
    }

    #[test]
    fn read_ws_step_retries_on_interrupted_and_skips_flush_when_nonblocking() {
        use std::collections::VecDeque;
        use std::io::{Read, Write};
        use tungstenite::protocol::Role;

        struct MockStream {
            chunks: VecDeque<io::Result<Vec<u8>>>,
            written: Vec<u8>,
            interrupt_flushes: usize,
        }

        impl Read for MockStream {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                match self.chunks.pop_front() {
                    Some(Ok(data)) => {
                        let n = data.len().min(buf.len());
                        buf[..n].copy_from_slice(&data[..n]);
                        Ok(n)
                    }
                    Some(Err(err)) => Err(err),
                    None => Err(io::Error::new(ErrorKind::WouldBlock, "empty")),
                }
            }
        }

        impl Write for MockStream {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.written.extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                if self.interrupt_flushes > 0 {
                    self.interrupt_flushes -= 1;
                    return Err(io::Error::new(ErrorKind::Interrupted, "EINTR flush"));
                }
                Ok(())
            }
        }

        fn server_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
            assert!(payload.len() < 126);
            let mut out = Vec::with_capacity(2 + payload.len());
            out.push(0x80 | opcode);
            out.push(payload.len() as u8);
            out.extend_from_slice(payload);
            out
        }

        let ping = server_frame(0x9, b"hi");
        let text = server_frame(0x1, br#"{"type":"auth_state","logged_in":true}"#);
        let stream = MockStream {
            chunks: VecDeque::from([
                Err(io::Error::new(ErrorKind::Interrupted, "EINTR")),
                Ok(ping.clone()),
                Ok(text),
            ]),
            written: Vec::new(),
            interrupt_flushes: 0,
        };

        let mut ws = WebSocket::from_raw_socket(stream, Role::Client, None);
        assert!(matches!(
            read_ws_step(&mut ws, false).unwrap(),
            ReadStep::Continue
        ));
        assert!(matches!(
            read_ws_step(&mut ws, false).unwrap(),
            ReadStep::Continue
        ));
        // Non-blocking read should queue the Pong without eagerly flushing into the socket.
        assert!(ws.get_ref().written.is_empty());

        match read_ws_step(&mut ws, false).unwrap() {
            ReadStep::Event(ev) => assert_eq!(
                *ev,
                SoloistEvent::AuthState {
                    logged_in: true,
                    is_active: None,
                    device_name: None,
                }
            ),
            _ => panic!("expected AuthState event after EINTR and Ping"),
        }

        // Blocking read flushes the queued Pong and treats EINTR during flush as non-fatal.
        let blocking_stream = MockStream {
            chunks: VecDeque::from([Ok(ping)]),
            written: Vec::new(),
            interrupt_flushes: 1,
        };
        let mut blocking_ws = WebSocket::from_raw_socket(blocking_stream, Role::Client, None);
        assert!(matches!(
            read_ws_step(&mut blocking_ws, true).unwrap(),
            ReadStep::Continue
        ));
        assert!(!blocking_ws.get_ref().written.is_empty());
    }
}
