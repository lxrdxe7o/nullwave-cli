mod common;

use std::fs;
use std::net::TcpListener;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use common::{MockSoloistServer, TempDir};
use nullwave::soloist::client::{
    ClientError, EndpointSource, SoloistClient, WsWorkerEvent, discover_ws_addr, spawn_ws_worker,
};
use nullwave::soloist::{PlaybackStatus, SoloistCommand, SoloistEvent};
use tungstenite::Message;

fn playback_state_json(title: &str) -> String {
    serde_json::json!({
        "type": "playback_state",
        "status": "playing",
        "is_active": true,
        "item": {
            "uri": "spotify:track:test",
            "entity_type": "track",
            "decorations": {
                "identity": { "name": title },
                "playback": { "duration_ms": 180_000 }
            }
        }
    })
    .to_string()
}

fn recv_until<F>(rx: &Receiver<WsWorkerEvent>, timeout: Duration, mut pred: F) -> WsWorkerEvent
where
    F: FnMut(&WsWorkerEvent) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .expect("timed out waiting for WsWorkerEvent");
        assert!(
            !remaining.is_zero(),
            "timed out waiting for expected WsWorkerEvent"
        );
        let ev = rx
            .recv_timeout(remaining)
            .expect("WsWorkerEvent channel disconnected or timed out");
        if pred(&ev) {
            return ev;
        }
    }
}

#[test]
fn stale_ws_port_file_is_ignored_by_discovery() {
    let dir = TempDir::new("stale_port");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_port = listener.local_addr().unwrap().port();
    drop(listener);

    fs::write(dir.path().join("ws.addr"), "127.0.0.1").unwrap();
    fs::write(dir.path().join("ws.port"), dead_port.to_string()).unwrap();

    assert_eq!(discover_ws_addr(Some(dir.path())), None);
}

#[test]
fn ws_worker_reconnects_after_daemon_restarts_on_new_dynamic_port() {
    let dir = TempDir::new("reconnect");
    let server1 = MockSoloistServer::start(vec![
        r#"{"type":"auth_state","logged_in":true}"#.to_owned(),
        playback_state_json("First Song"),
    ]);
    let addr1 = server1.addr();
    server1.write_discovery_files(dir.path());

    let (ev_tx, ev_rx) = mpsc::channel();
    let handle = spawn_ws_worker(
        EndpointSource::Discovery(Some(dir.path().to_path_buf())),
        ev_tx,
    );

    recv_until(
        &ev_rx,
        Duration::from_secs(3),
        |ev| matches!(ev, WsWorkerEvent::Connected(a) if *a == addr1),
    );
    recv_until(&ev_rx, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            WsWorkerEvent::Event(SoloistEvent::PlaybackState(st))
                if st.item.as_ref().is_some_and(|i| i.title() == "First Song")
        )
    });

    let cmds1 = server1.wait_for_commands(1, Duration::from_secs(2));
    assert_eq!(
        cmds1.first(),
        Some(&serde_json::json!({"type":"command","command":"get_queue","limit":80}))
    );

    // Start Mock #2 while Mock #1 still holds `addr1` so the OS guarantees a distinct port.
    let server2 = MockSoloistServer::start(vec![playback_state_json("Second Song")]);
    let addr2 = server2.addr();
    assert_ne!(addr1, addr2);

    // Simulate daemon crash/restart onto the new ephemeral port.
    server1.shutdown();
    recv_until(&ev_rx, Duration::from_secs(3), |ev| {
        matches!(ev, WsWorkerEvent::Disconnected(_))
    });

    server2.write_discovery_files(dir.path());

    recv_until(
        &ev_rx,
        Duration::from_secs(3),
        |ev| matches!(ev, WsWorkerEvent::Connected(a) if *a == addr2),
    );
    recv_until(&ev_rx, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            WsWorkerEvent::Event(SoloistEvent::PlaybackState(st))
                if st.item.as_ref().is_some_and(|i| i.title() == "Second Song")
        )
    });

    let cmds2 = server2.wait_for_commands(1, Duration::from_secs(2));
    assert_eq!(
        cmds2.first(),
        Some(&serde_json::json!({"type":"command","command":"get_queue","limit":80}))
    );

    handle.shutdown();
    drop(handle);
    server2.shutdown();
}

#[test]
fn ws_worker_sends_get_queue_on_track_changed_and_for_commands() {
    let server =
        MockSoloistServer::start(vec![r#"{"type":"auth_state","logged_in":true}"#.to_owned()]);
    let addr = server.addr();

    let (ev_tx, ev_rx) = mpsc::channel();
    let handle = spawn_ws_worker(EndpointSource::Explicit(addr), ev_tx);

    recv_until(
        &ev_rx,
        Duration::from_secs(3),
        |ev| matches!(ev, WsWorkerEvent::Connected(a) if *a == addr),
    );
    let initial = server.wait_for_commands(1, Duration::from_secs(2));
    assert_eq!(initial.len(), 1);
    assert_eq!(
        initial[0],
        serde_json::json!({"type":"command","command":"get_queue","limit":80})
    );

    handle.cmd_tx.send(SoloistCommand::Pause).unwrap();
    handle
        .cmd_tx
        .send(SoloistCommand::SetVolume { volume: 42 })
        .unwrap();

    let after_cmds = server.wait_for_commands(3, Duration::from_secs(2));
    assert_eq!(
        after_cmds[1],
        serde_json::json!({"type":"command","command":"pause"})
    );
    assert_eq!(
        after_cmds[2],
        serde_json::json!({"type":"command","command":"set_volume","volume":42})
    );

    server.push_event(r#"{"type":"track_changed","item":{"uri":"spotify:track:new","entity_type":"track","decorations":{"identity":{"name":"Next"}}}}"#);
    recv_until(&ev_rx, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            WsWorkerEvent::Event(SoloistEvent::TrackChanged { item: Some(i) }) if i.title() == "Next"
        )
    });

    let after_track = server.wait_for_commands(4, Duration::from_secs(2));
    assert_eq!(
        after_track[3],
        serde_json::json!({"type":"command","command":"get_queue","limit":80})
    );

    handle.shutdown();
    drop(handle);
    server.shutdown();
}

#[test]
fn soloist_client_handles_timeouts_pings_non_text_and_close() {
    let server = MockSoloistServer::start(Vec::new());
    let mut client = SoloistClient::connect(server.addr(), Duration::from_secs(2)).unwrap();

    assert_eq!(
        client.recv_timeout(Duration::from_millis(30)).unwrap(),
        None
    );
    assert_eq!(client.recv_timeout(Duration::ZERO).unwrap(), None);

    server.push_raw_message(Message::Ping(vec![1, 2, 3].into()));
    server.push_raw_message(Message::Pong(vec![4, 5].into()));
    server.push_raw_message(Message::binary(vec![0xff, 0x00]));
    server.push_raw_message(Message::text("   "));
    server.push_event(r#"{"type":"playback_changed","status":"paused"}"#);

    let event = client.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(
        event,
        Some(SoloistEvent::PlaybackChanged {
            status: PlaybackStatus::Paused,
            position: None,
        })
    );

    server.push_event(r#"{"type":"auth_state","logged_in":true}"#);
    assert_eq!(
        client.recv().unwrap(),
        SoloistEvent::AuthState {
            logged_in: true,
            is_active: None,
            device_name: None,
        }
    );

    client.send(&SoloistCommand::Activate).unwrap();
    let cmds = server.wait_for_commands(1, Duration::from_secs(2));
    assert_eq!(
        cmds,
        vec![serde_json::json!({"type":"command","command":"activate"})]
    );

    server.shutdown();
    let err = client.recv_timeout(Duration::from_secs(2)).unwrap_err();
    assert!(matches!(err, ClientError::Closed));
}
