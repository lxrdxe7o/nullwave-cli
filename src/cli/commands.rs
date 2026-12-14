use std::io::{self, BufRead, Write};
use std::net::{SocketAddr, TcpStream};
use std::ops::ControlFlow;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};

use crate::config::{AppPaths, Config};
use crate::crates_store::{CrateEntry, CratesStore, EntityKind, SpotifyUri, parse_spotify_uri};
use crate::soloist::client::{ClientError, EndpointSource, SoloistClient, discover_ws_addr};
use crate::soloist::daemon::{
    ExpiryStatus, configured_data_dir, daemon_status, ensure_daemon_running,
    resolve_soloist_binary, stop_managed_daemon,
};
use crate::soloist::{
    PlaybackState, PlaybackStatus, PositionState, QueueEntry, RepeatMode, SoloistCommand,
    SoloistEvent,
};

use super::format::{
    SeekSpec, VolumeSpec, format_default_line, format_ms, format_playback, format_status_json,
    interpolated_elapsed_ms,
};
use super::watch::run_watch_with_err;
use super::{Command, CrateAction, DaemonAction};

const ONE_SHOT_CONNECT_TIMEOUT: Duration = Duration::from_millis(250);
pub(super) const INITIAL_STATE_TIMEOUT: Duration = Duration::from_millis(300);

pub(super) fn current_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn today_utc_date() -> String {
    let days = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| (d.as_secs() / 86_400) as i64)
        .unwrap_or(0);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

// Howard Hinnant's days-to-civil formula (inverse of days_from_civil in soloist/daemon.rs).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EndpointResolution {
    Ready(EndpointSource),
    InvalidEnv(String),
}

fn resolve_endpoint_source_with(
    ws_override: Option<SocketAddr>,
    env_ws: Option<String>,
    cfg: &Config,
) -> EndpointResolution {
    if let Some(addr) = ws_override {
        return EndpointResolution::Ready(EndpointSource::Explicit(addr));
    }
    if let Some(raw) = env_ws {
        match raw.parse::<SocketAddr>() {
            Ok(addr) => return EndpointResolution::Ready(EndpointSource::Explicit(addr)),
            Err(err) => {
                return EndpointResolution::InvalidEnv(format!(
                    "invalid NULLWAVE_WS address '{raw}': {err}"
                ));
            }
        }
    }
    EndpointResolution::Ready(EndpointSource::Discovery(
        configured_data_dir(cfg).map(Path::to_path_buf),
    ))
}

fn resolve_endpoint(
    cfg: &Config,
    ws_override: Option<SocketAddr>,
    err: &mut dyn Write,
) -> Result<EndpointSource, u8> {
    match resolve_endpoint_source_with(ws_override, Config::effective_ws_override(), cfg) {
        EndpointResolution::Ready(src) => Ok(src),
        EndpointResolution::InvalidEnv(msg) => {
            let _ = writeln!(err, "{msg}");
            Err(2)
        }
    }
}

fn connect_one_shot(
    cfg: &Config,
    ws_override: Option<SocketAddr>,
    err: &mut dyn Write,
) -> Result<SoloistClient, u8> {
    let addr = match resolve_endpoint(cfg, ws_override, err)? {
        EndpointSource::Explicit(addr) => addr,
        EndpointSource::Discovery(dir) => match discover_ws_addr(dir.as_deref()) {
            Some(addr) => addr,
            None => match cfg.soloist.ws_addr.trim().parse::<SocketAddr>() {
                Ok(candidate)
                    if candidate.ip().is_loopback()
                        && candidate.port() != 0
                        && TcpStream::connect_timeout(&candidate, ONE_SHOT_CONNECT_TIMEOUT)
                            .is_ok() =>
                {
                    candidate
                }
                _ => {
                    let _ = writeln!(
                        err,
                        "soloist daemon is not reachable (start it with `nullwave daemon up` or pass --spawn)"
                    );
                    return Err(1);
                }
            },
        },
    };

    SoloistClient::connect(addr, ONE_SHOT_CONNECT_TIMEOUT).map_err(|e| {
        let _ = writeln!(err, "failed to connect to soloist at {addr}: {e}");
        1
    })
}

fn send_on_client(client: &mut SoloistClient, cmd: &SoloistCommand, err: &mut dyn Write) -> u8 {
    if let Err(e) = client.send(cmd) {
        let _ = writeln!(err, "failed to send command to soloist: {e}");
        return 1;
    }
    // Drain immediately buffered inbound frames before drop to avoid kernel TCP RST racing server read.
    while matches!(client.recv_timeout(Duration::ZERO), Ok(Some(_))) {}
    0
}

fn send_one_shot(
    cfg: &Config,
    ws_override: Option<SocketAddr>,
    cmd: &SoloistCommand,
    err: &mut dyn Write,
) -> u8 {
    match connect_one_shot(cfg, ws_override, err) {
        Ok(mut client) => send_on_client(&mut client, cmd, err),
        Err(code) => code,
    }
}

enum WaitOutcome<T> {
    Done {
        value: T,
        playback: Option<Box<PlaybackState>>,
    },
    Unpaired,
    TimedOut {
        playback: Option<Box<PlaybackState>>,
    },
}

fn read_events_until<T>(
    client: &mut SoloistClient,
    now_ms: u64,
    mut on_event: impl FnMut(SoloistEvent) -> ControlFlow<T, SoloistEvent>,
) -> Result<WaitOutcome<T>, ClientError> {
    let deadline = Instant::now() + INITIAL_STATE_TIMEOUT;
    let mut saw_logged_in: Option<bool> = None;
    let mut playback: Option<Box<PlaybackState>> = None;

    while let Some(remaining) = deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
    {
        match client.recv_timeout(remaining)? {
            Some(SoloistEvent::AuthState { logged_in }) => {
                saw_logged_in = Some(logged_in);
                if !logged_in {
                    return Ok(WaitOutcome::Unpaired);
                }
            }
            Some(ev) => match on_event(ev) {
                ControlFlow::Break(value) => return Ok(WaitOutcome::Done { value, playback }),
                ControlFlow::Continue(other) => {
                    apply_event_to_state(&mut playback, other, now_ms);
                }
            },
            None => break,
        }
    }

    if saw_logged_in == Some(false) {
        Ok(WaitOutcome::Unpaired)
    } else {
        Ok(WaitOutcome::TimedOut { playback })
    }
}

enum InitialSnapshot {
    Playback(Box<PlaybackState>),
    PairedIdle(Box<PlaybackState>),
    Unpaired,
}

fn read_initial_snapshot(
    client: &mut SoloistClient,
    now_ms: u64,
) -> Result<InitialSnapshot, ClientError> {
    match read_events_until(client, now_ms, |ev| match ev {
        SoloistEvent::PlaybackState(st) => ControlFlow::Break(Box::new(st)),
        other => ControlFlow::Continue(other),
    })? {
        WaitOutcome::Unpaired => Ok(InitialSnapshot::Unpaired),
        WaitOutcome::Done { value, .. } => Ok(InitialSnapshot::Playback(value)),
        WaitOutcome::TimedOut { playback: Some(st) } => Ok(InitialSnapshot::Playback(st)),
        WaitOutcome::TimedOut { playback: None } => Ok(InitialSnapshot::PairedIdle(Box::default())),
    }
}

enum QueueSnapshot {
    Ready {
        previous: Vec<QueueEntry>,
        upcoming: Vec<QueueEntry>,
        current: Option<Box<PlaybackState>>,
    },
    Unpaired,
}

fn fetch_queue_snapshot(
    client: &mut SoloistClient,
    limit: u32,
    now_ms: u64,
) -> Result<QueueSnapshot, ClientError> {
    client.send(&SoloistCommand::GetQueue { limit: Some(limit) })?;
    match read_events_until(client, now_ms, |ev| match ev {
        SoloistEvent::QueueChanged { previous, upcoming } => {
            ControlFlow::Break((previous, upcoming))
        }
        other => ControlFlow::Continue(other),
    })? {
        WaitOutcome::Unpaired => Ok(QueueSnapshot::Unpaired),
        WaitOutcome::Done {
            value: (previous, upcoming),
            playback,
        } => Ok(QueueSnapshot::Ready {
            previous,
            upcoming,
            current: playback,
        }),
        WaitOutcome::TimedOut { playback } => Ok(QueueSnapshot::Ready {
            previous: Vec::new(),
            upcoming: Vec::new(),
            current: playback,
        }),
    }
}

pub(super) fn apply_event_to_state(
    slot: &mut Option<Box<PlaybackState>>,
    event: SoloistEvent,
    now_ms: u64,
) {
    match event {
        SoloistEvent::PlaybackState(st) => {
            *slot = Some(Box::new(st));
        }
        SoloistEvent::TrackChanged { item } => {
            let st = slot.get_or_insert_with(Box::default);
            st.item = item;
            if st.item.is_some() {
                st.is_active = true;
            }
            st.position = PositionState {
                position_ms: 0,
                timestamp_ms: now_ms,
                speed: st.position.speed,
            };
        }
        SoloistEvent::PlaybackChanged { status, position } => {
            let st = slot.get_or_insert_with(Box::default);
            if let Some(pos) = position {
                st.position = pos;
            } else {
                // Freeze interpolated offset when pausing or refresh anchor when resuming.
                let elapsed = interpolated_elapsed_ms(st, now_ms);
                st.position.position_ms = elapsed;
                st.position.timestamp_ms = now_ms;
            }
            st.status = status;
        }
        SoloistEvent::PositionSync(pos) => {
            let st = slot.get_or_insert_with(Box::default);
            st.position = pos;
        }
        SoloistEvent::DeviceChanged { is_active, volume } => {
            let st = slot.get_or_insert_with(Box::default);
            st.is_active = is_active;
            if let Some(vol) = volume {
                st.volume = vol;
            }
        }
        SoloistEvent::ContextChanged { context } => {
            let st = slot.get_or_insert_with(Box::default);
            st.context = context;
        }
        SoloistEvent::AuthState { .. }
        | SoloistEvent::QueueChanged { .. }
        | SoloistEvent::Unknown { .. } => {}
    }
}

/// Executes a CLI subcommand with injected I/O streams for deterministic testing.
pub fn run_cli_with_io(
    command: Command,
    cfg: &Config,
    paths: &AppPaths,
    ws_override: Option<SocketAddr>,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    match command {
        Command::Init => run_init_with(cfg, paths, input, out, err),
        Command::Play { target, spawn } => {
            run_play(target.as_deref(), spawn, cfg, paths, ws_override, err)
        }
        Command::Pause => send_one_shot(cfg, ws_override, &SoloistCommand::Pause, err),
        Command::Toggle => run_toggle(cfg, ws_override, err),
        Command::Next => send_one_shot(cfg, ws_override, &SoloistCommand::SkipNext, err),
        Command::Prev => send_one_shot(cfg, ws_override, &SoloistCommand::SkipPrev, err),
        Command::Seek { pos } => run_seek(&pos, cfg, ws_override, err),
        Command::Vol { value } => run_vol(&value, cfg, ws_override, err),
        Command::Shuffle { mode } => run_shuffle(mode.as_deref(), cfg, ws_override, err),
        Command::Repeat { mode } => run_repeat(mode.as_deref(), cfg, ws_override, err),
        Command::Queue {
            target,
            limit,
            json,
        } => run_queue(target.as_deref(), limit, json, cfg, ws_override, out, err),
        Command::Now { json, format } => {
            run_now(json, format.as_deref(), cfg, ws_override, out, err)
        }
        Command::Watch { json, format } => {
            let source = match resolve_endpoint(cfg, ws_override, err) {
                Ok(src) => src,
                Err(code) => return code,
            };
            run_watch_with_err(source, json, format.as_deref(), out, err, None)
        }
        Command::Crate { action } => run_crate(action, cfg, paths, ws_override, out, err),
        Command::Daemon { action } => run_daemon(action, cfg, paths, ws_override, out, err),
    }
}

fn ensure_daemon_addr(
    cfg: &Config,
    paths: &AppPaths,
    ws_override: Option<SocketAddr>,
    err: &mut dyn Write,
) -> Result<(SocketAddr, ExpiryStatus), u8> {
    let effective_ws = match resolve_endpoint(cfg, ws_override, err)? {
        EndpointSource::Explicit(addr) => Some(addr),
        EndpointSource::Discovery(_) => None,
    };

    ensure_daemon_running(cfg, paths, effective_ws).map_err(|e| {
        let _ = writeln!(err, "{}", redact_cfg_secret(&e.to_string(), cfg));
        1
    })
}

fn resolve_target_ws(
    spawn: bool,
    cfg: &Config,
    paths: &AppPaths,
    ws_override: Option<SocketAddr>,
    err: &mut dyn Write,
) -> Result<Option<SocketAddr>, u8> {
    if !spawn {
        return Ok(ws_override);
    }
    let (addr, expiry) = ensure_daemon_addr(cfg, paths, ws_override, err)?;
    warn_if_expiring(expiry, err);
    Ok(Some(addr))
}

fn parse_uri_arg(raw: &str, err: &mut dyn Write) -> Result<SpotifyUri, u8> {
    parse_spotify_uri(raw).map_err(|e| {
        let _ = writeln!(err, "invalid Spotify URI or URL: {e}");
        2
    })
}

fn run_play(
    target: Option<&str>,
    spawn: bool,
    cfg: &Config,
    paths: &AppPaths,
    ws_override: Option<SocketAddr>,
    err: &mut dyn Write,
) -> u8 {
    let uri = match target {
        Some(raw) => match parse_uri_arg(raw, err) {
            Ok(parsed) => Some(parsed.to_string()),
            Err(code) => return code,
        },
        None => None,
    };

    let target_ws = match resolve_target_ws(spawn, cfg, paths, ws_override, err) {
        Ok(addr) => addr,
        Err(code) => return code,
    };

    send_one_shot(cfg, target_ws, &SoloistCommand::Play { uri }, err)
}

fn connect_and_read_state(
    cfg: &Config,
    ws_override: Option<SocketAddr>,
    err: &mut dyn Write,
) -> Result<(SoloistClient, Box<PlaybackState>), u8> {
    let mut client = connect_one_shot(cfg, ws_override, err)?;
    let now_ms = current_epoch_ms();
    match read_initial_snapshot(&mut client, now_ms) {
        Ok(InitialSnapshot::Playback(st)) | Ok(InitialSnapshot::PairedIdle(st)) => Ok((client, st)),
        Ok(InitialSnapshot::Unpaired) => {
            let _ = writeln!(err, "soloist is unpaired (authenticate Spotify in Soloist)");
            Err(2)
        }
        Err(e) => {
            let _ = writeln!(err, "failed to read state from soloist: {e}");
            Err(1)
        }
    }
}

fn run_toggle(cfg: &Config, ws_override: Option<SocketAddr>, err: &mut dyn Write) -> u8 {
    let (mut client, state) = match connect_and_read_state(cfg, ws_override, err) {
        Ok(pair) => pair,
        Err(code) => return code,
    };
    let cmd = match state.status {
        PlaybackStatus::Playing => SoloistCommand::Pause,
        PlaybackStatus::Paused | PlaybackStatus::Idle => SoloistCommand::Play { uri: None },
    };
    send_on_client(&mut client, &cmd, err)
}

fn run_seek(pos: &str, cfg: &Config, ws_override: Option<SocketAddr>, err: &mut dyn Write) -> u8 {
    let spec = match SeekSpec::parse(pos) {
        Ok(spec) => spec,
        Err(msg) => {
            let _ = writeln!(err, "{msg}");
            return 2;
        }
    };

    match spec {
        SeekSpec::Absolute(_) => send_one_shot(
            cfg,
            ws_override,
            &SoloistCommand::Seek {
                position_ms: spec.resolve(0, 0),
            },
            err,
        ),
        SeekSpec::Forward(_) | SeekSpec::Backward(_) => {
            let (mut client, state) = match connect_and_read_state(cfg, ws_override, err) {
                Ok(pair) => pair,
                Err(code) => return code,
            };
            let current_ms = interpolated_elapsed_ms(&state, current_epoch_ms());
            let duration_ms = state.item.as_ref().map_or(0, |item| item.duration_ms());
            let position_ms = spec.resolve(current_ms, duration_ms);
            send_on_client(&mut client, &SoloistCommand::Seek { position_ms }, err)
        }
    }
}

fn run_vol(value: &str, cfg: &Config, ws_override: Option<SocketAddr>, err: &mut dyn Write) -> u8 {
    let spec = match VolumeSpec::parse(value) {
        Ok(spec) => spec,
        Err(msg) => {
            let _ = writeln!(err, "{msg}");
            return 2;
        }
    };

    match spec {
        VolumeSpec::Absolute(_) => send_one_shot(
            cfg,
            ws_override,
            &SoloistCommand::SetVolume {
                volume: spec.resolve(0),
            },
            err,
        ),
        VolumeSpec::Up(_) | VolumeSpec::Down(_) => {
            let (mut client, state) = match connect_and_read_state(cfg, ws_override, err) {
                Ok(pair) => pair,
                Err(code) => return code,
            };
            let volume = spec.resolve(state.volume.volume);
            send_on_client(&mut client, &SoloistCommand::SetVolume { volume }, err)
        }
    }
}

enum ShuffleArg {
    Toggle,
    Explicit(bool),
}

fn parse_shuffle_arg(mode: Option<&str>) -> Result<ShuffleArg, String> {
    let Some(raw) = mode.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(ShuffleArg::Toggle);
    };
    if raw.eq_ignore_ascii_case("on") || raw.eq_ignore_ascii_case("true") || raw == "1" {
        Ok(ShuffleArg::Explicit(true))
    } else if raw.eq_ignore_ascii_case("off") || raw.eq_ignore_ascii_case("false") || raw == "0" {
        Ok(ShuffleArg::Explicit(false))
    } else if raw.eq_ignore_ascii_case("toggle") {
        Ok(ShuffleArg::Toggle)
    } else {
        Err(format!(
            "invalid shuffle mode '{raw}' (expected on, off, or toggle)"
        ))
    }
}

fn run_shuffle(
    mode: Option<&str>,
    cfg: &Config,
    ws_override: Option<SocketAddr>,
    err: &mut dyn Write,
) -> u8 {
    let parsed = match parse_shuffle_arg(mode) {
        Ok(m) => m,
        Err(msg) => {
            let _ = writeln!(err, "{msg}");
            return 2;
        }
    };

    match parsed {
        ShuffleArg::Explicit(enabled) => send_one_shot(
            cfg,
            ws_override,
            &SoloistCommand::SetShuffle { enabled },
            err,
        ),
        ShuffleArg::Toggle => {
            let (mut client, state) = match connect_and_read_state(cfg, ws_override, err) {
                Ok(pair) => pair,
                Err(code) => return code,
            };
            let enabled = !state.options.shuffle;
            send_on_client(&mut client, &SoloistCommand::SetShuffle { enabled }, err)
        }
    }
}

enum RepeatArg {
    Cycle,
    Explicit(RepeatMode),
}

fn parse_repeat_arg(mode: Option<&str>) -> Result<RepeatArg, String> {
    let Some(raw) = mode.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(RepeatArg::Cycle);
    };
    if raw.eq_ignore_ascii_case("off") || raw.eq_ignore_ascii_case("none") {
        Ok(RepeatArg::Explicit(RepeatMode::Off))
    } else if raw.eq_ignore_ascii_case("context") || raw.eq_ignore_ascii_case("all") {
        Ok(RepeatArg::Explicit(RepeatMode::Context))
    } else if raw.eq_ignore_ascii_case("track") || raw.eq_ignore_ascii_case("one") {
        Ok(RepeatArg::Explicit(RepeatMode::Track))
    } else if raw.eq_ignore_ascii_case("cycle") || raw.eq_ignore_ascii_case("next") {
        Ok(RepeatArg::Cycle)
    } else {
        Err(format!(
            "invalid repeat mode '{raw}' (expected off, context, track, or cycle)"
        ))
    }
}

fn run_repeat(
    mode: Option<&str>,
    cfg: &Config,
    ws_override: Option<SocketAddr>,
    err: &mut dyn Write,
) -> u8 {
    let parsed = match parse_repeat_arg(mode) {
        Ok(m) => m,
        Err(msg) => {
            let _ = writeln!(err, "{msg}");
            return 2;
        }
    };

    match parsed {
        RepeatArg::Explicit(mode) => {
            send_one_shot(cfg, ws_override, &SoloistCommand::SetRepeat { mode }, err)
        }
        RepeatArg::Cycle => {
            let (mut client, state) = match connect_and_read_state(cfg, ws_override, err) {
                Ok(pair) => pair,
                Err(code) => return code,
            };
            let mode = state.options.repeat.next();
            send_on_client(&mut client, &SoloistCommand::SetRepeat { mode }, err)
        }
    }
}

fn run_queue(
    target: Option<&str>,
    limit: u32,
    json: bool,
    cfg: &Config,
    ws_override: Option<SocketAddr>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    if let Some(raw) = target {
        let uri = match parse_uri_arg(raw, err) {
            Ok(parsed) => parsed.to_string(),
            Err(code) => return code,
        };
        let code = send_one_shot(
            cfg,
            ws_override,
            &SoloistCommand::AddToQueue { uri: uri.clone() },
            err,
        );
        if code == 0 {
            if json {
                let _ = writeln!(out, "{}", serde_json::json!({ "queued": uri }));
            } else {
                let _ = writeln!(out, "Queued {uri}");
            }
        }
        return code;
    }

    let mut client = match connect_one_shot(cfg, ws_override, err) {
        Ok(c) => c,
        Err(code) => return code,
    };
    let now_ms = current_epoch_ms();
    match fetch_queue_snapshot(&mut client, limit, now_ms) {
        Ok(QueueSnapshot::Unpaired) => {
            if json {
                let _ = writeln!(
                    out,
                    "{}",
                    serde_json::json!({ "status": "unpaired", "previous": [], "upcoming": [] })
                );
            } else {
                let _ = writeln!(err, "unpaired");
            }
            2
        }
        Ok(QueueSnapshot::Ready {
            previous,
            upcoming,
            current,
        }) => {
            let max_items = limit as usize;
            let upcoming_slice: Vec<&QueueEntry> = upcoming.iter().take(max_items).collect();
            if json {
                let current_json = current
                    .as_ref()
                    .and_then(|st| st.item.as_ref())
                    .map(|item| {
                        serde_json::json!({
                            "title": item.title(),
                            "artist": item.artists_display(),
                            "uri": item.uri,
                            "duration_ms": item.duration_ms(),
                        })
                    });
                let serialize_entry = |entry: &QueueEntry| {
                    serde_json::json!({
                        "uid": entry.uid,
                        "source": entry.source,
                        "title": entry.item.title(),
                        "artist": entry.item.artists_display(),
                        "uri": entry.item.uri,
                        "duration_ms": entry.item.duration_ms(),
                    })
                };
                let up_json: Vec<_> = upcoming_slice.iter().map(|e| serialize_entry(e)).collect();
                let prev_json: Vec<_> = previous.iter().map(serialize_entry).collect();
                let _ = writeln!(
                    out,
                    "{}",
                    serde_json::json!({
                        "current": current_json,
                        "upcoming": up_json,
                        "previous": prev_json,
                    })
                );
            } else if upcoming_slice.is_empty() {
                let _ = writeln!(out, "Queue is empty.");
            } else {
                for (idx, entry) in upcoming_slice.iter().enumerate() {
                    let title = if entry.item.title().is_empty() {
                        entry.item.uri.trim()
                    } else {
                        entry.item.title()
                    };
                    let artist = entry.item.artists_display();
                    let dur = format_ms(entry.item.duration_ms());
                    if artist.is_empty() {
                        let _ = writeln!(out, "{}. {} [{}]", idx + 1, title, dur);
                    } else {
                        let _ = writeln!(out, "{}. {} - {} [{}]", idx + 1, title, artist, dur);
                    }
                }
            }
            0
        }
        Err(e) => {
            let _ = writeln!(err, "failed to fetch queue from soloist: {e}");
            1
        }
    }
}

fn run_now(
    json: bool,
    format: Option<&str>,
    cfg: &Config,
    ws_override: Option<SocketAddr>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    let mut client = match connect_one_shot(cfg, ws_override, err) {
        Ok(c) => c,
        Err(code) => return code,
    };
    let now_ms = current_epoch_ms();
    match read_initial_snapshot(&mut client, now_ms) {
        Ok(InitialSnapshot::Unpaired) => {
            if json {
                let _ = writeln!(
                    out,
                    "{}",
                    format_status_json(None, true, format, now_ms, true)
                );
            } else {
                let _ = writeln!(out, "unpaired");
            }
            2
        }
        Ok(InitialSnapshot::Playback(st)) | Ok(InitialSnapshot::PairedIdle(st)) => {
            let line = if json {
                format_status_json(Some(&st), false, format, now_ms, true)
            } else if let Some(tpl) = format {
                format_playback(Some(&st), tpl, now_ms)
            } else {
                format_default_line(Some(&st), now_ms, true)
            };
            let _ = writeln!(out, "{line}");
            0
        }
        Err(e) => {
            let _ = writeln!(err, "failed to read playback state from soloist: {e}");
            1
        }
    }
}

fn load_crates(paths: &AppPaths, err: &mut dyn Write) -> Result<CratesStore, u8> {
    CratesStore::load(&paths.crates_file).map_err(|e| {
        let _ = writeln!(err, "failed to load crates store: {e}");
        1
    })
}

struct CrateAddOpts {
    target: Option<String>,
    context: bool,
    name: Option<String>,
    tags: Vec<String>,
}

fn run_crate(
    action: CrateAction,
    cfg: &Config,
    paths: &AppPaths,
    ws_override: Option<SocketAddr>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    match action {
        CrateAction::Add {
            target,
            context,
            name,
            tags,
        } => run_crate_add(
            CrateAddOpts {
                target,
                context,
                name,
                tags,
            },
            cfg,
            paths,
            ws_override,
            out,
            err,
        ),
        CrateAction::List { tag } => run_crate_list(tag.as_deref(), paths, out, err),
        CrateAction::Play { query, spawn } => {
            run_crate_play(&query, spawn, cfg, paths, ws_override, err)
        }
        CrateAction::Rm { query } => run_crate_rm(&query, paths, out, err),
    }
}

fn resolve_crate_entry_name(
    store: &CratesStore,
    canonical: &str,
    explicit: Option<&str>,
    fallback: impl FnOnce() -> String,
) -> String {
    if let Some(name) = explicit {
        return name.trim().to_owned();
    }
    let already_exists = store.entries().iter().any(|existing| {
        parse_spotify_uri(&existing.uri)
            .map_or_else(|_| existing.uri.trim().to_owned(), |u| u.to_string())
            == canonical
    });
    if already_exists {
        String::new()
    } else {
        fallback()
    }
}

fn resolve_crate_entry_from_live(
    opts: CrateAddOpts,
    store: &CratesStore,
    cfg: &Config,
    ws_override: Option<SocketAddr>,
    err: &mut dyn Write,
) -> Result<CrateEntry, u8> {
    let (_client, state) = connect_and_read_state(cfg, ws_override, err)?;
    let (raw_uri, invalid_label) = if opts.context {
        let Some(ctx) = state.context.as_ref().filter(|c| !c.uri.trim().is_empty()) else {
            let _ = writeln!(err, "no active playback context to bookmark");
            return Err(2);
        };
        (ctx.uri.as_str(), "invalid playback context URI")
    } else {
        let Some(item) = state.item.as_ref().filter(|i| !i.uri.trim().is_empty()) else {
            let _ = writeln!(err, "nothing is currently playing to bookmark");
            return Err(2);
        };
        (item.uri.as_str(), "invalid playing item URI")
    };

    let parsed = parse_spotify_uri(raw_uri).map_err(|e| {
        let _ = writeln!(err, "{invalid_label} '{raw_uri}': {e}");
        2
    })?;
    let canonical = parsed.to_string();
    let entry_name = resolve_crate_entry_name(store, &canonical, opts.name.as_deref(), || {
        if opts.context {
            match parsed.kind {
                EntityKind::Album | EntityKind::Show => state
                    .item
                    .as_ref()
                    .and_then(|item| item.album_name())
                    .map(str::to_owned)
                    .unwrap_or_else(|| parsed.placeholder_name()),
                _ => parsed.placeholder_name(),
            }
        } else {
            state
                .item
                .as_ref()
                .map(|item| item.title())
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| parsed.placeholder_name())
        }
    });
    let subtitle = if opts.context && parsed.kind != EntityKind::Album {
        String::new()
    } else {
        state
            .item
            .as_ref()
            .map(|item| item.artists_display())
            .unwrap_or_default()
    };

    Ok(CrateEntry {
        name: entry_name,
        subtitle,
        kind: parsed.kind,
        uri: canonical,
        tags: opts.tags,
        added_at: today_utc_date(),
    })
}

fn run_crate_add(
    opts: CrateAddOpts,
    cfg: &Config,
    paths: &AppPaths,
    ws_override: Option<SocketAddr>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    if let Some(explicit_name) = opts.name.as_deref()
        && explicit_name.trim().is_empty()
    {
        let _ = writeln!(err, "crate name cannot be empty");
        return 2;
    }

    let mut store = match load_crates(paths, err) {
        Ok(s) => s,
        Err(code) => return code,
    };

    let entry = if let Some(raw) = opts.target.as_deref() {
        let parsed = match parse_uri_arg(raw, err) {
            Ok(u) => u,
            Err(code) => return code,
        };
        let canonical = parsed.to_string();
        let entry_name = resolve_crate_entry_name(&store, &canonical, opts.name.as_deref(), || {
            parsed.placeholder_name()
        });
        CrateEntry {
            name: entry_name,
            subtitle: String::new(),
            kind: parsed.kind,
            uri: canonical,
            tags: opts.tags,
            added_at: today_utc_date(),
        }
    } else {
        match resolve_crate_entry_from_live(opts, &store, cfg, ws_override, err) {
            Ok(entry) => entry,
            Err(code) => return code,
        }
    };

    let uri_display = entry.uri.clone();
    let inserted = store.add(entry);
    if let Err(e) = store.save(&paths.crates_file) {
        let _ = writeln!(err, "failed to save crates store: {e}");
        return 1;
    }

    if inserted {
        let _ = writeln!(out, "Added {uri_display} to crates");
    } else {
        let _ = writeln!(out, "Updated {uri_display} in crates");
    }
    0
}

fn run_crate_list(
    tag: Option<&str>,
    paths: &AppPaths,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    let store = match load_crates(paths, err) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let indices = store.search("", tag);
    if indices.is_empty() {
        let _ = writeln!(out, "No crates found.");
        return 0;
    }
    for idx in indices {
        let entry = &store.entries()[idx];
        let mut line = format!("{} ({})", entry.name, entry.kind);
        if !entry.subtitle.is_empty() {
            line.push_str(" - ");
            line.push_str(&entry.subtitle);
        }
        if !entry.tags.is_empty() {
            line.push_str(" [");
            line.push_str(&entry.tags.join(", "));
            line.push(']');
        }
        line.push(' ');
        line.push_str(&entry.uri);
        let _ = writeln!(out, "{line}");
    }
    0
}

fn run_crate_play(
    query: &str,
    spawn: bool,
    cfg: &Config,
    paths: &AppPaths,
    ws_override: Option<SocketAddr>,
    err: &mut dyn Write,
) -> u8 {
    if query.trim().is_empty() {
        let _ = writeln!(err, "crate play query cannot be empty");
        return 2;
    }
    let store = match load_crates(paths, err) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let Some(&idx) = store.search(query, None).first() else {
        let _ = writeln!(err, "no crate matching '{query}'");
        return 2;
    };
    let uri = store.entries()[idx].uri.clone();
    let target_ws = match resolve_target_ws(spawn, cfg, paths, ws_override, err) {
        Ok(addr) => addr,
        Err(code) => return code,
    };
    send_one_shot(
        cfg,
        target_ws,
        &SoloistCommand::Play { uri: Some(uri) },
        err,
    )
}

fn run_crate_rm(query: &str, paths: &AppPaths, out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    let mut store = match load_crates(paths, err) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let Some(removed) = store.remove_matching(query) else {
        let _ = writeln!(err, "no crate matching '{query}'");
        return 2;
    };
    if let Err(e) = store.save(&paths.crates_file) {
        let _ = writeln!(err, "failed to save crates store: {e}");
        return 1;
    }
    let _ = writeln!(out, "Removed {} ({})", removed.name, removed.uri);
    0
}

fn run_daemon(
    action: DaemonAction,
    cfg: &Config,
    paths: &AppPaths,
    ws_override: Option<SocketAddr>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    match action {
        DaemonAction::Up => match ensure_daemon_addr(cfg, paths, ws_override, err) {
            Ok((addr, expiry)) => {
                let _ = writeln!(out, "Soloist listening at {addr}");
                warn_if_expiring(expiry, err);
                0
            }
            Err(code) => code,
        },
        DaemonAction::Down => match stop_managed_daemon(paths) {
            Ok(true) => {
                let _ = writeln!(out, "Stopped managed soloist daemon.");
                0
            }
            Ok(false) => {
                let _ = writeln!(out, "No managed soloist daemon running.");
                0
            }
            Err(e) => {
                let _ = writeln!(err, "{e}");
                1
            }
        },
        DaemonAction::Status => {
            let st = daemon_status(cfg, paths);
            let _ = writeln!(out, "Running: {}", if st.running { "yes" } else { "no" });
            let _ = writeln!(
                out,
                "WebSocket: {}",
                st.ws_addr
                    .map_or_else(|| "none".to_owned(), |a| a.to_string())
            );
            let _ = writeln!(
                out,
                "Managed PID: {}",
                st.managed_pid
                    .map_or_else(|| "none".to_owned(), |p| p.to_string())
            );
            let _ = writeln!(out, "Binary expiry: {}", format_expiry_status(st.expiry));
            0
        }
        DaemonAction::Activate => send_one_shot(cfg, ws_override, &SoloistCommand::Activate, err),
        DaemonAction::Deactivate => {
            send_one_shot(cfg, ws_override, &SoloistCommand::Deactivate, err)
        }
    }
}

fn format_expiry_status(expiry: ExpiryStatus) -> String {
    match expiry {
        ExpiryStatus::Valid { days_remaining } => format!("valid ({days_remaining}d remaining)"),
        ExpiryStatus::ExpiringSoon { days_remaining } => {
            format!("expiring soon ({days_remaining}d remaining)")
        }
        ExpiryStatus::Expired { days_overdue } => {
            format!("expired ({days_overdue}d overdue)")
        }
        ExpiryStatus::Unknown => "unknown".to_owned(),
    }
}

fn warn_if_expiring(expiry: ExpiryStatus, err: &mut dyn Write) {
    match expiry {
        ExpiryStatus::ExpiringSoon { days_remaining } => {
            let _ = writeln!(
                err,
                "Warning: soloist binary expires in {days_remaining} day(s)."
            );
        }
        ExpiryStatus::Expired { days_overdue } => {
            let _ = writeln!(
                err,
                "Warning: soloist binary expired {days_overdue} day(s) ago."
            );
        }
        ExpiryStatus::Valid { .. } | ExpiryStatus::Unknown => {}
    }
}

fn redact_cfg_secret(msg: &str, cfg: &Config) -> String {
    let mut out = msg.to_owned();
    for secret in [
        cfg.effective_api_key(),
        Some(cfg.soloist.api_key.trim().to_owned()).filter(|s| !s.is_empty()),
    ]
    .into_iter()
    .flatten()
    {
        if out.contains(&secret) {
            out = out.replace(&secret, "<redacted>");
        }
    }
    out
}

struct RawModeGuard;

impl RawModeGuard {
    fn enter() -> io::Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

fn read_line_checked(input: &mut dyn BufRead) -> io::Result<Option<String>> {
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    Ok(Some(line))
}

fn read_secret_from_bufread(
    input: &mut dyn BufRead,
    _out: &mut dyn Write,
) -> io::Result<Option<String>> {
    read_line_checked(input)
}

fn read_secret_from_events(
    mut next_event: impl FnMut() -> io::Result<Event>,
    out: &mut dyn Write,
) -> io::Result<Option<String>> {
    let mut secret = String::new();
    loop {
        let ev = match next_event() {
            Ok(ev) => ev,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let Event::Key(key) = ev else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        match key.code {
            KeyCode::Enter if key.kind == KeyEventKind::Press => return Ok(Some(secret)),
            KeyCode::Esc if key.kind == KeyEventKind::Press => return Ok(None),
            KeyCode::Char('c')
                if key.kind == KeyEventKind::Press
                    && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                return Ok(None);
            }
            KeyCode::Char('d')
                if key.kind == KeyEventKind::Press
                    && key.modifiers.contains(KeyModifiers::CONTROL)
                    && secret.is_empty() =>
            {
                return Ok(None);
            }
            KeyCode::Backspace => {
                if secret.pop().is_some() {
                    let _ = out.write_all(b"\x08 \x08");
                    let _ = out.flush();
                }
            }
            KeyCode::Char(ch) => {
                let ctrl_only = key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT);
                let alt_only = key.modifiers.contains(KeyModifiers::ALT)
                    && !key.modifiers.contains(KeyModifiers::CONTROL);
                if !ctrl_only && !alt_only {
                    secret.push(ch);
                    let _ = out.write_all(b"*");
                    let _ = out.flush();
                }
            }
            _ => {}
        }
    }
}

fn read_secret_tty(_input: &mut dyn BufRead, out: &mut dyn Write) -> io::Result<Option<String>> {
    let guard = RawModeGuard::enter()?;
    let res = read_secret_from_events(crossterm::event::read, out);
    drop(guard);
    let _ = writeln!(out);
    let _ = out.flush();
    res
}

fn run_init_inner<F>(
    cfg: &Config,
    paths: &AppPaths,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
    mut prompt_secret: F,
) -> u8
where
    F: FnMut(&mut dyn BufRead, &mut dyn Write) -> io::Result<Option<String>>,
{
    let mut next_cfg = cfg.clone();
    let default_dev = if next_cfg.soloist.device_name.trim().is_empty() {
        "nullwave"
    } else {
        next_cfg.soloist.device_name.trim()
    };

    let _ = write!(out, "Device name [{default_dev}]: ");
    let _ = out.flush();
    let dev_line = match read_line_checked(input) {
        Ok(Some(line)) => line,
        Ok(None) => {
            let _ = writeln!(err, "Setup aborted.");
            return 1;
        }
        Err(e) => {
            let _ = writeln!(err, "failed to read device name: {e}");
            return 1;
        }
    };
    let dev_trimmed = dev_line.trim();
    next_cfg.soloist.device_name = if dev_trimmed.is_empty() {
        default_dev.to_owned()
    } else {
        dev_trimmed.to_owned()
    };

    let _ = writeln!(
        out,
        "Note: SOLOIST_API_KEY in the environment overrides any key stored in config.toml."
    );
    let _ = write!(
        out,
        "Soloist API key (optional, leave blank to skip or keep existing): "
    );
    let _ = out.flush();
    let key_line = match prompt_secret(input, out) {
        Ok(Some(line)) => line,
        Ok(None) => {
            let _ = writeln!(err, "Setup aborted.");
            return 1;
        }
        Err(e) => {
            let _ = writeln!(err, "failed to read API key: {e}");
            return 1;
        }
    };
    let key_trimmed = key_line.trim();
    if !key_trimmed.is_empty() {
        next_cfg.soloist.api_key = key_trimmed.to_owned();
    }

    match resolve_soloist_binary(&next_cfg.soloist.binary) {
        Some(bin) => {
            let _ = writeln!(out, "Detected soloist binary: {}", bin.display());
        }
        None => {
            let _ = writeln!(
                err,
                "Warning: 'soloist' binary was not found in config or PATH."
            );
        }
    }

    if let Err(e) = next_cfg.save(&paths.config_file) {
        let _ = writeln!(err, "failed to save config: {e}");
        return 1;
    }

    let key_status = if next_cfg.soloist.api_key.trim().is_empty() {
        "unset (use SOLOIST_API_KEY env var)"
    } else {
        "configured (stored in 0600 config.toml)"
    };
    let _ = writeln!(
        out,
        "Saved {} (device='{}', api_key={key_status})",
        paths.config_file.display(),
        next_cfg.soloist.device_name
    );
    0
}

pub(super) fn run_init_tty(
    cfg: &Config,
    paths: &AppPaths,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    run_init_inner(cfg, paths, input, out, err, read_secret_tty)
}

/// Interactive setup wizard with injected I/O streams.
pub fn run_init_with(
    cfg: &Config,
    paths: &AppPaths,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    run_init_inner(cfg, paths, input, out, err, read_secret_from_bufread)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEvent, KeyEventState};
    use std::fs;
    use std::io::Cursor;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

    struct ScopedDir(PathBuf);

    impl ScopedDir {
        fn new(label: &str) -> Self {
            let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "nullwave_cli_ut_{label}_{}_{}",
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn paths(&self) -> AppPaths {
            AppPaths {
                config_file: self.0.join("config.toml"),
                crates_file: self.0.join("crates.toml"),
                cache_dir: self.0.join("cache"),
                log_file: self.0.join("state/soloist.log"),
                pid_file: self.0.join("run/soloist.pid"),
            }
        }
    }

    impl Drop for ScopedDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn key_event(code: KeyCode, modifiers: KeyModifiers, kind: KeyEventKind) -> Event {
        Event::Key(KeyEvent {
            code,
            modifiers,
            kind,
            state: KeyEventState::NONE,
        })
    }

    #[test]
    fn init_saves_0600_config_without_echoing_api_key() {
        let dir = ScopedDir::new("init");
        let paths = dir.paths();
        let secret = "super-secret-soloist-api-key-98765";
        let mut input = Cursor::new(format!("desk-speaker\n{secret}\n").into_bytes());
        let mut out = Vec::new();
        let mut err = Vec::new();

        let code = run_init_with(&Config::default(), &paths, &mut input, &mut out, &mut err);
        assert_eq!(code, 0);

        let saved = Config::load(&paths.config_file).unwrap();
        assert_eq!(saved.soloist.device_name, "desk-speaker");
        assert_eq!(saved.soloist.api_key, secret);

        let stdout_str = String::from_utf8_lossy(&out);
        let stderr_str = String::from_utf8_lossy(&err);
        assert!(stdout_str.contains("SOLOIST_API_KEY"));
        assert!(!stdout_str.contains(secret));
        assert!(!stderr_str.contains(secret));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&paths.config_file)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn init_eof_cancels_without_creating_config_file() {
        let dir = ScopedDir::new("init_eof");
        let paths = dir.paths();

        let mut eof_dev = Cursor::new(Vec::new());
        let mut err = Vec::new();
        assert_eq!(
            run_init_with(
                &Config::default(),
                &paths,
                &mut eof_dev,
                &mut Vec::new(),
                &mut err
            ),
            1
        );
        assert!(!paths.config_file.exists());

        let mut eof_key = Cursor::new(b"living-room\n".to_vec());
        assert_eq!(
            run_init_with(
                &Config::default(),
                &paths,
                &mut eof_key,
                &mut Vec::new(),
                &mut err
            ),
            1
        );
        assert!(!paths.config_file.exists());
    }

    #[test]
    fn read_secret_from_events_masks_input_handles_backspace_release_and_abort() {
        let mut events = vec![
            Event::FocusGained,
            key_event(KeyCode::Char('a'), KeyModifiers::NONE, KeyEventKind::Press),
            key_event(
                KeyCode::Char('a'),
                KeyModifiers::NONE,
                KeyEventKind::Release,
            ),
            key_event(KeyCode::Char('b'), KeyModifiers::NONE, KeyEventKind::Press),
            key_event(KeyCode::Backspace, KeyModifiers::NONE, KeyEventKind::Press),
            key_event(KeyCode::Char('Z'), KeyModifiers::SHIFT, KeyEventKind::Press),
            key_event(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Press),
        ]
        .into_iter();
        let mut out = Vec::new();
        let res = read_secret_from_events(|| Ok(events.next().unwrap()), &mut out).unwrap();
        assert_eq!(res.as_deref(), Some("aZ"));
        let echoed = String::from_utf8_lossy(&out);
        assert!(!echoed.contains('a'));
        assert!(!echoed.contains('b'));
        assert!(!echoed.contains('Z'));
        assert_eq!(echoed, "**\x08 \x08*");

        let mut ctrl_c = vec![
            key_event(KeyCode::Char('x'), KeyModifiers::NONE, KeyEventKind::Press),
            key_event(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
                KeyEventKind::Press,
            ),
        ]
        .into_iter();
        let mut out_c = Vec::new();
        assert_eq!(
            read_secret_from_events(|| Ok(ctrl_c.next().unwrap()), &mut out_c).unwrap(),
            None
        );
        assert!(!String::from_utf8_lossy(&out_c).contains('x'));

        let mut esc = vec![key_event(
            KeyCode::Esc,
            KeyModifiers::NONE,
            KeyEventKind::Press,
        )]
        .into_iter();
        assert_eq!(
            read_secret_from_events(|| Ok(esc.next().unwrap()), &mut Vec::new()).unwrap(),
            None
        );
    }

    #[test]
    fn redact_cfg_secret_masks_config_and_effective_keys() {
        let mut cfg = Config::default();
        cfg.soloist.api_key = "cfg-secret-key".to_owned();
        let redacted = redact_cfg_secret("spawn failed with key=cfg-secret-key", &cfg);
        assert_eq!(redacted, "spawn failed with key=<redacted>");
        assert!(!redacted.contains("cfg-secret-key"));
        assert_eq!(
            redact_cfg_secret("unrelated message", &cfg),
            "unrelated message"
        );
    }

    #[test]
    fn civil_date_and_invalid_ws_env_resolution() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        assert_eq!(civil_from_days(20_682), (2026, 8, 17));

        let cfg = Config::default();
        assert!(matches!(
            resolve_endpoint_source_with(None, Some("not-an-addr".to_owned()), &cfg),
            EndpointResolution::InvalidEnv(_)
        ));
        let explicit: SocketAddr = "127.0.0.1:9111".parse().unwrap();
        assert_eq!(
            resolve_endpoint_source_with(Some(explicit), Some("not-an-addr".to_owned()), &cfg),
            EndpointResolution::Ready(EndpointSource::Explicit(explicit))
        );
    }
}
