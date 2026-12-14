mod common;

use std::io::{self, Cursor, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use common::{MockSoloistServer, TempDir};
use nullwave::cli::{Command, CrateAction, DaemonAction, run_cli_with_io, run_watch_with};
use nullwave::config::{AppPaths, Config};
use nullwave::crates_store::{CratesStore, EntityKind};
use nullwave::soloist::client::EndpointSource;

fn test_paths(dir: &TempDir) -> AppPaths {
    let root = dir.path();
    AppPaths {
        config_file: root.join("config.toml"),
        crates_file: root.join("crates.toml"),
        cache_dir: root.join("cache"),
        log_file: root.join("state/soloist.log"),
        pid_file: root.join("run/soloist.pid"),
    }
}

fn test_cfg(data_dir: &TempDir) -> Config {
    let mut cfg = Config::default();
    cfg.soloist.data_dir = data_dir.path().to_string_lossy().into_owned();
    cfg
}

fn playback_state_json(
    status: &str,
    is_active: bool,
    title: &str,
    artist: &str,
    album: &str,
    track_uri: &str,
    context_uri: Option<&str>,
) -> String {
    serde_json::json!({
        "type": "playback_state",
        "status": status,
        "is_active": is_active,
        "position": { "position_ms": 40_000, "timestamp_ms": 0, "speed": 1.0 },
        "volume": { "volume": 50, "is_muted": false },
        "options": { "shuffle": false, "repeat": "off" },
        "context": context_uri.map(|uri| serde_json::json!({ "uri": uri, "type": "album" })),
        "item": {
            "uri": track_uri,
            "entity_type": "track",
            "decorations": {
                "identity": {
                    "name": title,
                    "artists": [{ "name": artist, "uri": "spotify:artist:1" }]
                },
                "parent": {
                    "entity": {
                        "uri": "spotify:album:parent",
                        "entity_type": "album",
                        "decorations": { "identity": { "name": album } }
                    }
                },
                "playback": { "duration_ms": 180_000 }
            }
        }
    })
    .to_string()
}

struct LineChannelWriter {
    buf: Vec<u8>,
    tx: mpsc::Sender<String>,
}

impl LineChannelWriter {
    fn new(tx: mpsc::Sender<String>) -> Self {
        Self {
            buf: Vec::new(),
            tx,
        }
    }
}

impl Write for LineChannelWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let line = String::from_utf8_lossy(&self.buf[..pos])
                .trim_end_matches('\r')
                .to_owned();
            self.buf.drain(..=pos);
            let _ = self.tx.send(line);
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn recv_line_matching(
    rx: &mpsc::Receiver<String>,
    timeout: Duration,
    mut pred: impl FnMut(&str) -> bool,
) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .expect("timed out waiting for watch line");
        assert!(!remaining.is_zero(), "timed out waiting for watch line");
        let line = rx
            .recv_timeout(remaining)
            .expect("watch channel closed or timed out");
        if pred(&line) {
            return line;
        }
    }
}

#[test]
fn one_shot_cli_fails_fast_when_daemon_unreachable() {
    let dir = TempDir::new("unreachable");
    let paths = test_paths(&dir);
    let cfg = test_cfg(&dir);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_addr = listener.local_addr().unwrap();
    drop(listener);

    let mut input = Cursor::new(Vec::new());
    let mut out = Vec::new();
    let mut err = Vec::new();
    let start = Instant::now();
    let code = run_cli_with_io(
        Command::Pause,
        &cfg,
        &paths,
        Some(dead_addr),
        &mut input,
        &mut out,
        &mut err,
    );
    assert_eq!(code, 1);
    assert!(
        start.elapsed() < Duration::from_millis(200),
        "expected fail-fast <200ms, took {:?}",
        start.elapsed()
    );
    assert!(!String::from_utf8_lossy(&err).trim().is_empty());

    let start2 = Instant::now();
    let mut out2 = Vec::new();
    let mut err2 = Vec::new();
    let code2 = run_cli_with_io(
        Command::Now {
            json: false,
            format: None,
        },
        &cfg,
        &paths,
        None,
        &mut input,
        &mut out2,
        &mut err2,
    );
    assert_eq!(code2, 1);
    assert!(start2.elapsed() < Duration::from_millis(200));
}

#[test]
fn paired_idle_now_and_queue_exit_zero() {
    let dir = TempDir::new("paired_idle");
    let paths = test_paths(&dir);
    let cfg = test_cfg(&dir);

    let server = MockSoloistServer::start(vec![
        r#"{"type":"auth_state","logged_in":true}"#.to_owned(),
        r#"{"type":"playback_state","status":"idle","is_active":false,"item":null}"#.to_owned(),
    ]);

    let mut input = Cursor::new(Vec::new());
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run_cli_with_io(
        Command::Now {
            json: false,
            format: None,
        },
        &cfg,
        &paths,
        Some(server.addr()),
        &mut input,
        &mut out,
        &mut err,
    );
    assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
    assert!(
        String::from_utf8_lossy(&out)
            .to_lowercase()
            .contains("idle")
    );

    let mut json_out = Vec::new();
    let mut json_err = Vec::new();
    let code_json = run_cli_with_io(
        Command::Now {
            json: true,
            format: None,
        },
        &cfg,
        &paths,
        Some(server.addr()),
        &mut input,
        &mut json_out,
        &mut json_err,
    );
    assert_eq!(code_json, 0);
    let parsed: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&json_out).trim()).unwrap();
    assert_eq!(parsed["class"], "idle");
    assert_eq!(parsed["status"], "idle");

    let mut q_out = Vec::new();
    let mut q_err = Vec::new();
    let q_code = run_cli_with_io(
        Command::Queue {
            target: None,
            limit: 10,
            json: false,
        },
        &cfg,
        &paths,
        Some(server.addr()),
        &mut input,
        &mut q_out,
        &mut q_err,
    );
    assert_eq!(q_code, 0, "stderr: {}", String::from_utf8_lossy(&q_err));

    let mut q_json_out = Vec::new();
    let mut q_json_err = Vec::new();
    let q_json_code = run_cli_with_io(
        Command::Queue {
            target: None,
            limit: 10,
            json: true,
        },
        &cfg,
        &paths,
        Some(server.addr()),
        &mut input,
        &mut q_json_out,
        &mut q_json_err,
    );
    assert_eq!(q_json_code, 0);
    let q_parsed: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&q_json_out).trim()).unwrap();
    assert_eq!(q_parsed["upcoming"], serde_json::json!([]));

    server.shutdown();

    // Unpaired returns exit 2 and reports unpaired cleanly.
    let unpaired_server = MockSoloistServer::start(vec![
        r#"{"type":"auth_state","logged_in":false}"#.to_owned(),
    ]);
    let mut u_out = Vec::new();
    let mut u_err = Vec::new();
    let u_code = run_cli_with_io(
        Command::Now {
            json: false,
            format: None,
        },
        &cfg,
        &paths,
        Some(unpaired_server.addr()),
        &mut input,
        &mut u_out,
        &mut u_err,
    );
    assert_eq!(u_code, 2);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&u_out),
        String::from_utf8_lossy(&u_err)
    )
    .to_lowercase();
    assert!(combined.contains("unpaired"));
    unpaired_server.shutdown();
}

#[test]
fn crate_add_offline_url_uses_placeholder_preserves_existing_title_and_no_arg_snapshots_playing_track()
 {
    let dir = TempDir::new("crates_cli");
    let paths = test_paths(&dir);
    let cfg = test_cfg(&dir);
    let mut input = Cursor::new(Vec::new());

    // 1. Offline URL without --name uses placeholder name.
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run_cli_with_io(
        Command::Crate {
            action: CrateAction::Add {
                target: Some(
                    "https://open.spotify.com/album/1234567890abcdef?si=tracking".to_owned(),
                ),
                context: false,
                name: None,
                tags: vec!["ambient".to_owned()],
            },
        },
        &cfg,
        &paths,
        None,
        &mut input,
        &mut out,
        &mut err,
    );
    assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
    let store = CratesStore::load(&paths.crates_file).unwrap();
    assert_eq!(store.entries().len(), 1);
    assert_eq!(store.entries()[0].uri, "spotify:album:1234567890abcdef");
    assert_eq!(store.entries()[0].name, "album:12345678");
    assert_eq!(store.entries()[0].tags, vec!["ambient"]);
    assert_eq!(store.entries()[0].added_at.len(), 10);

    // 2. Rename via --name, then re-add URL without --name to confirm existing title is preserved.
    let code_rename = run_cli_with_io(
        Command::Crate {
            action: CrateAction::Add {
                target: Some("spotify:album:1234567890abcdef".to_owned()),
                context: false,
                name: Some("Curated Ambient".to_owned()),
                tags: vec![],
            },
        },
        &cfg,
        &paths,
        None,
        &mut input,
        &mut Vec::new(),
        &mut Vec::new(),
    );
    assert_eq!(code_rename, 0);

    let code_readd = run_cli_with_io(
        Command::Crate {
            action: CrateAction::Add {
                target: Some("https://open.spotify.com/album/1234567890abcdef".to_owned()),
                context: false,
                name: None,
                tags: vec!["vinyl".to_owned()],
            },
        },
        &cfg,
        &paths,
        None,
        &mut input,
        &mut Vec::new(),
        &mut Vec::new(),
    );
    assert_eq!(code_readd, 0);
    let store = CratesStore::load(&paths.crates_file).unwrap();
    assert_eq!(store.entries()[0].name, "Curated Ambient");
    assert_eq!(store.entries()[0].tags, vec!["ambient", "vinyl"]);

    // 3. Invalid URL exits 2.
    let bad_code = run_cli_with_io(
        Command::Crate {
            action: CrateAction::Add {
                target: Some("https://example.com/album/123".to_owned()),
                context: false,
                name: None,
                tags: vec![],
            },
        },
        &cfg,
        &paths,
        None,
        &mut input,
        &mut Vec::new(),
        &mut Vec::new(),
    );
    assert_eq!(bad_code, 2);

    // 4. Snapshot live track (and context) from running Soloist.
    let server = MockSoloistServer::start(vec![
        r#"{"type":"auth_state","logged_in":true}"#.to_owned(),
        playback_state_json(
            "playing",
            true,
            "Midnight City",
            "M83",
            "Hurry Up, We're Dreaming",
            "spotify:track:6GyFP1nfCDB8lbD2bG0Hq9",
            Some("spotify:album:6R32F4V2863F2vS8eP0W8h"),
        ),
    ]);

    let snap_track = run_cli_with_io(
        Command::Crate {
            action: CrateAction::Add {
                target: None,
                context: false,
                name: None,
                tags: vec!["synth".to_owned()],
            },
        },
        &cfg,
        &paths,
        Some(server.addr()),
        &mut input,
        &mut Vec::new(),
        &mut Vec::new(),
    );
    assert_eq!(snap_track, 0);

    let snap_ctx = run_cli_with_io(
        Command::Crate {
            action: CrateAction::Add {
                target: None,
                context: true,
                name: None,
                tags: vec![],
            },
        },
        &cfg,
        &paths,
        Some(server.addr()),
        &mut input,
        &mut Vec::new(),
        &mut Vec::new(),
    );
    assert_eq!(snap_ctx, 0);

    let store = CratesStore::load(&paths.crates_file).unwrap();
    assert_eq!(store.entries().len(), 3);
    assert_eq!(store.entries()[1].name, "Midnight City");
    assert_eq!(store.entries()[1].subtitle, "M83");
    assert_eq!(store.entries()[1].kind, EntityKind::Track);
    assert_eq!(
        store.entries()[1].uri,
        "spotify:track:6GyFP1nfCDB8lbD2bG0Hq9"
    );
    assert_eq!(store.entries()[2].name, "Hurry Up, We're Dreaming");
    assert_eq!(store.entries()[2].kind, EntityKind::Album);
    assert_eq!(
        store.entries()[2].uri,
        "spotify:album:6R32F4V2863F2vS8eP0W8h"
    );

    // 5. Play and Rm via CrateAction.
    let play_code = run_cli_with_io(
        Command::Crate {
            action: CrateAction::Play {
                query: "Midnight".to_owned(),
                spawn: false,
            },
        },
        &cfg,
        &paths,
        Some(server.addr()),
        &mut input,
        &mut Vec::new(),
        &mut Vec::new(),
    );
    assert_eq!(play_code, 0);
    let cmds = server.wait_for_commands(1, Duration::from_secs(2));
    assert_eq!(
        cmds.last(),
        Some(&serde_json::json!({
            "type": "command",
            "command": "play",
            "uri": "spotify:track:6GyFP1nfCDB8lbD2bG0Hq9"
        }))
    );

    let rm_code = run_cli_with_io(
        Command::Crate {
            action: CrateAction::Rm {
                query: "Midnight".to_owned(),
            },
        },
        &cfg,
        &paths,
        None,
        &mut input,
        &mut Vec::new(),
        &mut Vec::new(),
    );
    assert_eq!(rm_code, 0);
    assert_eq!(
        CratesStore::load(&paths.crates_file)
            .unwrap()
            .entries()
            .len(),
        2
    );

    server.shutdown();
}

#[test]
fn watch_emits_offline_then_recovers_across_dynamic_port_restart() {
    let dir = TempDir::new("watch_reconnect");
    let data_dir = dir.path().to_path_buf();
    let (line_tx, line_rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_worker = Arc::clone(&stop);

    let handle = thread::spawn(move || {
        let mut writer = LineChannelWriter::new(line_tx);
        run_watch_with(
            EndpointSource::Discovery(Some(data_dir)),
            false,
            None,
            &mut writer,
            Some(&stop_worker),
        )
    });

    // 1. Offline emitted immediately when no daemon exists yet.
    let first = recv_line_matching(&line_rx, Duration::from_secs(2), |l| {
        l.to_lowercase().contains("offline")
    });
    assert!(first.to_lowercase().contains("offline"));

    // 2. First daemon starts and writes ws.addr / ws.port.
    let server1 = MockSoloistServer::start(vec![
        r#"{"type":"auth_state","logged_in":true}"#.to_owned(),
        playback_state_json(
            "playing",
            true,
            "First Song",
            "Artist A",
            "Album A",
            "spotify:track:first",
            None,
        ),
    ]);
    server1.write_discovery_files(dir.path());
    let line2 = recv_line_matching(&line_rx, Duration::from_secs(3), |l| {
        l.contains("First Song")
    });
    assert!(line2.contains("Artist A"));

    // 3. Start second server while first holds old port so dynamic port strictly changes.
    let server2 = MockSoloistServer::start(vec![
        r#"{"type":"auth_state","logged_in":true}"#.to_owned(),
        playback_state_json(
            "playing",
            true,
            "Second Song",
            "Artist B",
            "Album B",
            "spotify:track:second",
            None,
        ),
    ]);
    assert_ne!(server1.addr(), server2.addr());

    server1.shutdown();
    recv_line_matching(&line_rx, Duration::from_secs(3), |l| {
        l.to_lowercase().contains("offline")
    });

    server2.write_discovery_files(dir.path());
    let line4 = recv_line_matching(&line_rx, Duration::from_secs(3), |l| {
        l.contains("Second Song")
    });
    assert!(line4.contains("Artist B"));

    // 4. Duplicate state produces no duplicate line; discrete PlaybackChanged + TrackChanged emit cleanly.
    server2.push_event(&playback_state_json(
        "playing",
        true,
        "Second Song",
        "Artist B",
        "Album B",
        "spotify:track:second",
        None,
    ));
    assert!(line_rx.recv_timeout(Duration::from_millis(80)).is_err());

    server2.push_event(r#"{"type":"playback_changed","status":"paused"}"#);
    let paused_line = recv_line_matching(&line_rx, Duration::from_secs(2), |l| {
        l.contains("⏸") && l.contains("Second Song")
    });
    assert!(paused_line.contains("Second Song"));

    server2.push_event(
        r#"{"type":"track_changed","item":{"uri":"spotify:track:third","entity_type":"track","decorations":{"identity":{"name":"Third Song","artists":[{"name":"Artist C"}]}}}}"#,
    );
    let third_line = recv_line_matching(&line_rx, Duration::from_secs(2), |l| {
        l.contains("Third Song")
    });
    assert!(third_line.contains("Artist C"));

    stop.store(true, Ordering::Release);
    assert_eq!(handle.join().unwrap(), 0);
    server2.shutdown();
}

#[test]
fn watch_json_mode_and_timer_format_and_queue_list_and_daemon_status() {
    let dir = TempDir::new("watch_json_queue");
    let paths = test_paths(&dir);
    let mut cfg = test_cfg(&dir);
    cfg.soloist.api_key = "secret-must-never-appear".to_owned();

    // 1. Watch in Waybar JSON mode emits structured JSON and deduplicates identical consecutive states.
    let server = MockSoloistServer::start(vec![
        r#"{"type":"auth_state","logged_in":true}"#.to_owned(),
        playback_state_json(
            "playing",
            true,
            "Waybar Track",
            "Waybar Artist",
            "Waybar Album",
            "spotify:track:wb1",
            None,
        ),
    ]);
    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_w = Arc::clone(&stop);
    let addr = server.addr();
    let watch_thread = thread::spawn(move || {
        let mut writer = LineChannelWriter::new(tx);
        run_watch_with(
            EndpointSource::Explicit(addr),
            true,
            None,
            &mut writer,
            Some(&stop_w),
        )
    });

    let json_line = recv_line_matching(&rx, Duration::from_secs(2), |l| l.contains("Waybar Track"));
    let parsed: serde_json::Value = serde_json::from_str(&json_line).unwrap();
    assert_eq!(parsed["class"], "playing");
    assert_eq!(parsed["alt"], "playing");
    assert!(parsed["text"].as_str().unwrap().contains("Waybar Track"));
    assert!(parsed["tooltip"].as_str().unwrap().contains("Waybar Album"));

    // Identical position_sync in --json mode without timer deduplicates cleanly.
    server
        .push_event(r#"{"type":"position_sync","position_ms":40000,"timestamp_ms":0,"speed":1.0}"#);
    assert!(rx.recv_timeout(Duration::from_millis(80)).is_err());

    stop.store(true, Ordering::Release);
    assert_eq!(watch_thread.join().unwrap(), 0);

    // 1b. Watch with {elapsed} format while Playing ticks onto the next second cleanly.
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let timer_server = MockSoloistServer::start(vec![
        r#"{"type":"auth_state","logged_in":true}"#.to_owned(),
        serde_json::json!({
            "type": "playback_state",
            "status": "playing",
            "is_active": true,
            "position": { "position_ms": 0, "timestamp_ms": now_ms.saturating_sub(800), "speed": 1.0 },
            "item": {
                "uri": "spotify:track:timer1",
                "entity_type": "track",
                "decorations": {
                    "identity": { "name": "Timer Song" },
                    "playback": { "duration_ms": 180_000 }
                }
            }
        })
        .to_string(),
    ]);
    let (t_tx, t_rx) = mpsc::channel();
    let t_stop = Arc::new(AtomicBool::new(false));
    let t_stop_w = Arc::clone(&t_stop);
    let t_addr = timer_server.addr();
    let timer_thread = thread::spawn(move || {
        let mut writer = LineChannelWriter::new(t_tx);
        run_watch_with(
            EndpointSource::Explicit(t_addr),
            false,
            Some("{title} {elapsed}"),
            &mut writer,
            Some(&t_stop_w),
        )
    });
    recv_line_matching(&t_rx, Duration::from_secs(2), |l| l == "Timer Song 0:00");
    recv_line_matching(&t_rx, Duration::from_secs(2), |l| l == "Timer Song 0:01");
    t_stop.store(true, Ordering::Release);
    assert_eq!(timer_thread.join().unwrap(), 0);
    timer_server.shutdown();

    // 2. Queue listing with entries respects --limit and --json.
    let q_server = MockSoloistServer::start(vec![
        r#"{"type":"auth_state","logged_in":true}"#.to_owned(),
        serde_json::json!({
            "type": "queue_changed",
            "previous": [],
            "upcoming": [
                {
                    "uid": "u1",
                    "source": "queue",
                    "item": {
                        "uri": "spotify:track:q1",
                        "entity_type": "track",
                        "decorations": {
                            "identity": { "name": "Queued One", "artists": [{ "name": "Art 1" }] },
                            "playback": { "duration_ms": 120_000 }
                        }
                    }
                },
                {
                    "uid": "u2",
                    "source": "context",
                    "item": {
                        "uri": "spotify:track:q2",
                        "entity_type": "track",
                        "decorations": {
                            "identity": { "name": "Queued Two", "artists": [{ "name": "Art 2" }] },
                            "playback": { "duration_ms": 90_000 }
                        }
                    }
                }
            ]
        })
        .to_string(),
    ]);

    let mut input = Cursor::new(Vec::new());
    let mut q_out = Vec::new();
    let mut q_err = Vec::new();
    let q_code = run_cli_with_io(
        Command::Queue {
            target: None,
            limit: 1,
            json: false,
        },
        &cfg,
        &paths,
        Some(q_server.addr()),
        &mut input,
        &mut q_out,
        &mut q_err,
    );
    assert_eq!(q_code, 0);
    let q_text = String::from_utf8_lossy(&q_out);
    assert!(q_text.contains("Queued One"));
    assert!(!q_text.contains("Queued Two"));

    // 3. Daemon status & down never expose API key.
    let mut st_out = Vec::new();
    let mut st_err = Vec::new();
    let st_code = run_cli_with_io(
        Command::Daemon {
            action: DaemonAction::Status,
        },
        &cfg,
        &paths,
        None,
        &mut input,
        &mut st_out,
        &mut st_err,
    );
    assert_eq!(st_code, 0);
    let st_str = String::from_utf8_lossy(&st_out);
    assert!(st_str.contains("Running:"));
    assert!(st_str.contains("Binary expiry:"));
    assert!(!st_str.contains(&cfg.soloist.api_key));
    assert!(!String::from_utf8_lossy(&st_err).contains(&cfg.soloist.api_key));

    let down_code = run_cli_with_io(
        Command::Daemon {
            action: DaemonAction::Down,
        },
        &cfg,
        &paths,
        None,
        &mut input,
        &mut Vec::new(),
        &mut Vec::new(),
    );
    assert_eq!(down_code, 0);

    // 4. Invalid user inputs return exit 2 without touching WS.
    for bad_cmd in [
        Command::Seek {
            pos: "bogus".to_owned(),
        },
        Command::Vol {
            value: "150".to_owned(),
        },
        Command::Shuffle {
            mode: Some("maybe".to_owned()),
        },
        Command::Repeat {
            mode: Some("forever".to_owned()),
        },
        Command::Play {
            target: Some("not-a-uri".to_owned()),
            spawn: false,
        },
    ] {
        let code = run_cli_with_io(
            bad_cmd,
            &cfg,
            &paths,
            Some(server.addr()),
            &mut input,
            &mut Vec::new(),
            &mut Vec::new(),
        );
        assert_eq!(code, 2);
    }

    q_server.shutdown();
    server.shutdown();
}

#[test]
fn play_toggle_seek_vol_shuffle_repeat_and_daemon_activate_send_expected_ws_commands() {
    let dir = TempDir::new("commands");
    let paths = test_paths(&dir);
    let cfg = test_cfg(&dir);
    let server = MockSoloistServer::start(vec![
        r#"{"type":"auth_state","logged_in":true}"#.to_owned(),
        playback_state_json(
            "playing",
            true,
            "Track",
            "Artist",
            "Album",
            "spotify:track:1",
            None,
        ),
    ]);

    let cmds_to_run = [
        Command::Play {
            target: Some("https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC".to_owned()),
            spawn: false,
        },
        Command::Toggle,
        Command::Seek {
            pos: "-15s".to_owned(),
        },
        Command::Vol {
            value: "-5".to_owned(),
        },
        Command::Shuffle { mode: None },
        Command::Repeat { mode: None },
        Command::Next,
        Command::Prev,
        Command::Queue {
            target: Some("spotify:track:4uLU6hMCjMI75M1A2tKUQC".to_owned()),
            limit: 10,
            json: false,
        },
        Command::Daemon {
            action: DaemonAction::Activate,
        },
        Command::Daemon {
            action: DaemonAction::Deactivate,
        },
    ];

    let mut input = Cursor::new(Vec::new());
    for cmd in cmds_to_run {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_cli_with_io(
            cmd,
            &cfg,
            &paths,
            Some(server.addr()),
            &mut input,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
    }

    let received = server.wait_for_commands(11, Duration::from_secs(2));
    assert_eq!(
        received,
        vec![
            serde_json::json!({"type":"command","command":"play","uri":"spotify:track:4uLU6hMCjMI75M1A2tKUQC"}),
            serde_json::json!({"type":"command","command":"pause"}),
            serde_json::json!({"type":"command","command":"seek","position_ms":25_000}),
            serde_json::json!({"type":"command","command":"set_volume","volume":45}),
            serde_json::json!({"type":"command","command":"set_shuffle","enabled":true}),
            serde_json::json!({"type":"command","command":"set_repeat","mode":"context"}),
            serde_json::json!({"type":"command","command":"skip_next"}),
            serde_json::json!({"type":"command","command":"skip_prev"}),
            serde_json::json!({"type":"command","command":"add_to_queue","uri":"spotify:track:4uLU6hMCjMI75M1A2tKUQC"}),
            serde_json::json!({"type":"command","command":"activate"}),
            serde_json::json!({"type":"command","command":"deactivate"}),
        ]
    );

    server.shutdown();
}

#[test]
fn crate_add_context_playlist_uses_placeholder_not_album_name() {
    let dir = TempDir::new("crate_playlist_ctx");
    let paths = test_paths(&dir);
    let cfg = test_cfg(&dir);
    let mut input = Cursor::new(Vec::new());

    let server = MockSoloistServer::start(vec![
        r#"{"type":"auth_state","logged_in":true}"#.to_owned(),
        serde_json::json!({
            "type": "playback_state",
            "status": "playing",
            "is_active": true,
            "context": { "uri": "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M", "type": "playlist" },
            "item": {
                "uri": "spotify:track:6GyFP1nfCDB8lbD2bG0Hq9",
                "entity_type": "track",
                "decorations": {
                    "identity": {
                        "name": "Midnight City",
                        "artists": [{ "name": "M83", "uri": "spotify:artist:1" }]
                    },
                    "parent": {
                        "entity": {
                            "uri": "spotify:album:parent",
                            "entity_type": "album",
                            "decorations": { "identity": { "name": "Hurry Up, We're Dreaming" } }
                        }
                    },
                    "playback": { "duration_ms": 180_000 }
                }
            }
        })
        .to_string(),
    ]);

    let code = run_cli_with_io(
        Command::Crate {
            action: CrateAction::Add {
                target: None,
                context: true,
                name: None,
                tags: vec!["mix".to_owned()],
            },
        },
        &cfg,
        &paths,
        Some(server.addr()),
        &mut input,
        &mut Vec::new(),
        &mut Vec::new(),
    );
    assert_eq!(code, 0);

    let store = CratesStore::load(&paths.crates_file).unwrap();
    assert_eq!(store.entries().len(), 1);
    assert_eq!(store.entries()[0].kind, EntityKind::Playlist);
    assert_eq!(
        store.entries()[0].uri,
        "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M"
    );
    assert_eq!(store.entries()[0].name, "playlist:37i9dQZF");
    assert_eq!(store.entries()[0].subtitle, "");
    assert_eq!(store.entries()[0].tags, vec!["mix"]);

    // Re-adding with --name updates title, and subsequent --context without --name preserves it.
    assert_eq!(
        run_cli_with_io(
            Command::Crate {
                action: CrateAction::Add {
                    target: None,
                    context: true,
                    name: Some("Focus Mix".to_owned()),
                    tags: vec![],
                },
            },
            &cfg,
            &paths,
            Some(server.addr()),
            &mut input,
            &mut Vec::new(),
            &mut Vec::new(),
        ),
        0
    );
    assert_eq!(
        run_cli_with_io(
            Command::Crate {
                action: CrateAction::Add {
                    target: None,
                    context: true,
                    name: None,
                    tags: vec!["deep".to_owned()],
                },
            },
            &cfg,
            &paths,
            Some(server.addr()),
            &mut input,
            &mut Vec::new(),
            &mut Vec::new(),
        ),
        0
    );
    let store = CratesStore::load(&paths.crates_file).unwrap();
    assert_eq!(store.entries()[0].name, "Focus Mix");
    assert_eq!(store.entries()[0].tags, vec!["mix", "deep"]);

    server.shutdown();
}

#[test]
fn unpaired_auth_state_with_trailing_idle_events_returns_2_promptly_and_stays_unpaired_in_watch() {
    let dir = TempDir::new("unpaired_trailing_idle");
    let paths = test_paths(&dir);
    let cfg = test_cfg(&dir);
    let mut input = Cursor::new(Vec::new());

    let server = MockSoloistServer::start(vec![
        r#"{"type":"auth_state","logged_in":false}"#.to_owned(),
        r#"{"type":"playback_state","status":"idle","is_active":false,"item":null}"#.to_owned(),
        r#"{"type":"queue_changed","previous":[],"upcoming":[]}"#.to_owned(),
    ]);

    let start_now = Instant::now();
    let mut now_out = Vec::new();
    let now_code = run_cli_with_io(
        Command::Now {
            json: false,
            format: None,
        },
        &cfg,
        &paths,
        Some(server.addr()),
        &mut input,
        &mut now_out,
        &mut Vec::new(),
    );
    assert_eq!(now_code, 2);
    assert!(
        start_now.elapsed() < Duration::from_millis(15),
        "expected prompt unpaired exit <15ms, took {:?}",
        start_now.elapsed()
    );
    assert!(
        String::from_utf8_lossy(&now_out)
            .to_lowercase()
            .contains("unpaired")
    );

    let start_q = Instant::now();
    let q_code = run_cli_with_io(
        Command::Queue {
            target: None,
            limit: 10,
            json: false,
        },
        &cfg,
        &paths,
        Some(server.addr()),
        &mut input,
        &mut Vec::new(),
        &mut Vec::new(),
    );
    assert_eq!(q_code, 2);
    assert!(
        start_q.elapsed() < Duration::from_millis(15),
        "expected prompt unpaired queue exit <15ms, took {:?}",
        start_q.elapsed()
    );

    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_w = Arc::clone(&stop);
    let addr = server.addr();
    let watch_thread = thread::spawn(move || {
        let mut writer = LineChannelWriter::new(tx);
        run_watch_with(
            EndpointSource::Explicit(addr),
            false,
            None,
            &mut writer,
            Some(&stop_w),
        )
    });

    let line = recv_line_matching(&rx, Duration::from_secs(2), |l| l.contains("unpaired"));
    assert_eq!(line, "unpaired");
    assert!(
        rx.recv_timeout(Duration::from_millis(100)).is_err(),
        "watch must stay unpaired instead of flipping to idle on trailing idle playback_state"
    );

    server.push_event(r#"{"type":"auth_state","logged_in":true}"#);
    server.push_event(&playback_state_json(
        "playing",
        true,
        "Recovered Track",
        "Recovered Artist",
        "Recovered Album",
        "spotify:track:rec",
        None,
    ));
    let recovered = recv_line_matching(&rx, Duration::from_secs(2), |l| {
        l.contains("Recovered Track")
    });
    assert!(recovered.contains("Recovered Artist"));

    stop.store(true, Ordering::Release);
    assert_eq!(watch_thread.join().unwrap(), 0);
    server.shutdown();
}
