use std::fs;
use std::io::{self, ErrorKind};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tungstenite::{Message, WebSocket};

static TEST_DIR_SEQ: AtomicUsize = AtomicUsize::new(0);

/// Scoped temporary directory removed when dropped.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(label: &str) -> Self {
        let id = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("nullwave_it_{label}_{}_{}", std::process::id(), id));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp test dir");
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// In-process WebSocket mock server emulating Soloist's sync wire protocol.
pub struct MockSoloistServer {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    commands: Arc<(Mutex<Vec<serde_json::Value>>, Condvar)>,
    outbound_clients: Arc<Mutex<Vec<Sender<Message>>>>,
    accept_thread: Option<JoinHandle<()>>,
    client_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl MockSoloistServer {
    /// Starts a mock server bound to `127.0.0.1:0` that emits `initial_events` on connect.
    pub fn start(initial_events: Vec<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock soloist listener");
        let addr = listener.local_addr().expect("mock listener local addr");
        listener
            .set_nonblocking(true)
            .expect("set mock listener nonblocking");

        let shutdown = Arc::new(AtomicBool::new(false));
        let commands = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
        let outbound_clients = Arc::new(Mutex::new(Vec::new()));
        let client_threads = Arc::new(Mutex::new(Vec::new()));

        let accept_thread = {
            let shutdown = Arc::clone(&shutdown);
            let commands = Arc::clone(&commands);
            let outbound_clients = Arc::clone(&outbound_clients);
            let client_threads = Arc::clone(&client_threads);
            let initial_events = Arc::new(initial_events);

            thread::spawn(move || {
                while !shutdown.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let shutdown = Arc::clone(&shutdown);
                            let commands = Arc::clone(&commands);
                            let outbound_clients = Arc::clone(&outbound_clients);
                            let initial_events = Arc::clone(&initial_events);

                            let handle = thread::spawn(move || {
                                handle_client(
                                    stream,
                                    &initial_events,
                                    &shutdown,
                                    &commands,
                                    &outbound_clients,
                                );
                            });
                            if let Ok(mut threads) = client_threads.lock() {
                                threads.push(handle);
                            }
                        }
                        Err(err) if err.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            })
        };

        Self {
            addr,
            shutdown,
            commands,
            outbound_clients,
            accept_thread: Some(accept_thread),
            client_threads,
        }
    }

    /// Returns the bound loopback socket address.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Writes `ws.addr` and `ws.port` discovery files into `data_dir`.
    pub fn write_discovery_files(&self, data_dir: &Path) {
        fs::create_dir_all(data_dir).expect("create discovery data dir");
        fs::write(data_dir.join("ws.addr"), self.addr.ip().to_string()).expect("write ws.addr");
        fs::write(data_dir.join("ws.port"), self.addr.port().to_string()).expect("write ws.port");
    }

    /// Broadcasts a raw JSON event string to all connected clients.
    pub fn push_event(&self, json: &str) {
        self.push_raw_message(Message::text(json.to_owned()));
    }

    /// Broadcasts an arbitrary WebSocket frame (text, ping, binary, etc.) to connected clients.
    #[allow(dead_code)]
    pub fn push_raw_message(&self, msg: Message) {
        let Ok(mut clients) = self.outbound_clients.lock() else {
            return;
        };
        clients.retain(|tx| tx.send(msg.clone()).is_ok());
    }

    /// Returns a snapshot of all JSON commands received so far.
    #[allow(dead_code)]
    pub fn received_commands(&self) -> Vec<serde_json::Value> {
        self.commands.0.lock().expect("commands lock").clone()
    }

    /// Waits up to `timeout` until at least `min_count` commands have been received.
    pub fn wait_for_commands(&self, min_count: usize, timeout: Duration) -> Vec<serde_json::Value> {
        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*self.commands;
        let mut guard = lock.lock().expect("commands lock");
        while guard.len() < min_count {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if remaining.is_zero() {
                break;
            }
            let (next_guard, wait_res) = cv.wait_timeout(guard, remaining).expect("condvar wait");
            guard = next_guard;
            if wait_res.timed_out() {
                break;
            }
        }
        guard.clone()
    }

    /// Stops the mock server and waits for all accept/client threads to exit.
    pub fn shutdown(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        let threads = self
            .client_threads
            .lock()
            .map(|mut guard| std::mem::take(&mut *guard))
            .unwrap_or_default();
        for handle in threads {
            let _ = handle.join();
        }
    }
}

impl Drop for MockSoloistServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn handle_client(
    stream: TcpStream,
    initial_events: &[String],
    shutdown: &AtomicBool,
    commands: &(Mutex<Vec<serde_json::Value>>, Condvar),
    outbound_clients: &Mutex<Vec<Sender<Message>>>,
) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));

    // TCP reachability probes connect and drop before sending an HTTP upgrade; ignore cleanly.
    let Ok(mut ws) = tungstenite::accept(stream) else {
        return;
    };
    if ws
        .get_mut()
        .set_read_timeout(Some(Duration::from_millis(20)))
        .is_err()
    {
        return;
    }

    for event in initial_events {
        if ws.send(Message::text(event.clone())).is_err() {
            return;
        }
    }

    let (tx, rx): (Sender<Message>, Receiver<Message>) = mpsc::channel();
    if let Ok(mut clients) = outbound_clients.lock() {
        clients.push(tx);
    }

    drive_client_loop(&mut ws, &rx, shutdown, commands);
    let _ = ws.close(None);
    let _ = ws.flush();
}

fn drive_client_loop(
    ws: &mut WebSocket<TcpStream>,
    rx: &Receiver<Message>,
    shutdown: &AtomicBool,
    commands: &(Mutex<Vec<serde_json::Value>>, Condvar),
) {
    while !shutdown.load(Ordering::Acquire) {
        while let Ok(msg) = rx.try_recv() {
            if ws.send(msg).is_err() {
                return;
            }
        }

        match ws.read() {
            Ok(Message::Text(txt)) => {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(txt.as_str()) {
                    let mut guard = commands.0.lock().expect("commands lock");
                    guard.push(val);
                    commands.1.notify_all();
                }
            }
            Ok(Message::Ping(_)) => {
                let _ = ws.flush();
            }
            Ok(Message::Close(_)) => {
                let _ = ws.flush();
                return;
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(ref err)) if is_would_block(err) => {}
            Err(_) => return,
        }
    }
}

fn is_would_block(err: &io::Error) -> bool {
    matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
}
