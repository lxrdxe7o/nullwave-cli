use std::io::{self, BufRead, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime};

use crate::config::{AppPaths, Config, ViewMode};
use crate::crates_store::{CrateEntry, CratesStore, EntityKind, parse_spotify_uri};
use crate::soloist::client::{
    ClientError, EndpointSource, SoloistClient, WsWorkerEvent, discover_ws_addr, spawn_ws_worker,
};
use crate::soloist::daemon::{
    ExpiryStatus, daemon_status, ensure_daemon_running, resolve_soloist_binary, stop_managed_daemon,
};
use crate::soloist::{
    PlaybackState, PlaybackStatus, PositionState, QueueEntry, RepeatMode, SoloistCommand,
    SoloistEvent,
};

const ONE_SHOT_CONNECT_TIMEOUT: Duration = Duration::from_millis(250);
const INITIAL_STATE_TIMEOUT: Duration = Duration::from_millis(300);
const UNPAIRED_GRACE_TIMEOUT: Duration = Duration::from_millis(25);
const WATCH_STOP_POLL_SLICE: Duration = Duration::from_millis(25);

/// Root CLI arguments and optional subcommand for `nullwave`.
#[derive(Debug, Clone, clap::Parser)]
#[command(
    name = "nullwave",
    version,
    about = "Lightweight Ratatui TUI & CLI for Spotify Soloist"
)]
pub struct Cli {
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,
    #[arg(long, global = true)]
    pub ws: Option<SocketAddr>,
    #[arg(long, global = true, value_enum)]
    pub view: Option<ViewMode>,
    #[arg(long, global = true)]
    pub strip: bool,
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Top-level CLI subcommands.
#[derive(Debug, Clone, PartialEq, Eq, clap::Subcommand)]
pub enum Command {
    Init,
    Play {
        target: Option<String>,
        #[arg(long)]
        spawn: bool,
    },
    Pause,
    Toggle,
    Next,
    Prev,
    Seek {
        #[arg(allow_hyphen_values = true)]
        pos: String,
    },
    Vol {
        #[arg(allow_hyphen_values = true)]
        value: String,
    },
    Shuffle {
        mode: Option<String>,
    },
    Repeat {
        mode: Option<String>,
    },
    Queue {
        target: Option<String>,
        #[arg(long, default_value_t = 10)]
        limit: u32,
        #[arg(long)]
        json: bool,
    },
    Now {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        format: Option<String>,
    },
    Watch {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        format: Option<String>,
    },
    Crate {
        #[command(subcommand)]
        action: CrateAction,
    },
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
}

/// Subcommands under `nullwave crate`.
#[derive(Debug, Clone, PartialEq, Eq, clap::Subcommand)]
pub enum CrateAction {
    Add {
        target: Option<String>,
        #[arg(long)]
        context: bool,
        #[arg(long)]
        name: Option<String>,
        #[arg(long = "tag")]
        tags: Vec<String>,
    },
    List {
        #[arg(long)]
        tag: Option<String>,
    },
    Play {
        query: String,
        #[arg(long)]
        spawn: bool,
    },
    Rm {
        query: String,
    },
}

/// Subcommands under `nullwave daemon`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::Subcommand)]
pub enum DaemonAction {
    Up,
    Down,
    Status,
    Activate,
    Deactivate,
}

/// Parses an absolute or relative seek specification into milliseconds.
pub fn parse_seek_ms(spec: &str, current_ms: u64, duration_ms: u64) -> Result<u64, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("seek position cannot be empty".to_owned());
    }

    let (sign, unsigned) = if let Some(rest) = trimmed.strip_prefix('+') {
        (Some(1i8), rest)
    } else if let Some(rest) = trimmed.strip_prefix('-') {
        (Some(-1i8), rest)
    } else {
        (None, trimmed)
    };

    let delta_ms = parse_unsigned_duration_ms(unsigned)?;
    let target = match sign {
        Some(1) => current_ms.saturating_add(delta_ms),
        Some(-1) => current_ms.saturating_sub(delta_ms),
        _ => delta_ms,
    };

    if duration_ms > 0 {
        Ok(target.min(duration_ms))
    } else {
        Ok(target)
    }
}

fn parse_unsigned_duration_ms(raw: &str) -> Result<u64, String> {
    if raw.is_empty() || raw.starts_with(['+', '-']) {
        return Err(format!("invalid duration specification: '{raw}'"));
    }

    if raw.contains(':') {
        let parts: Vec<&str> = raw.split(':').collect();
        let secs = match parts.as_slice() {
            [mm, ss] => {
                let m = parse_strict_u64(mm)?;
                let s = parse_strict_u64(ss)?;
                if s >= 60 {
                    return Err(format!("seconds must be < 60 in '{raw}'"));
                }
                m.checked_mul(60)
                    .and_then(|v| v.checked_add(s))
                    .ok_or_else(|| format!("duration overflow in '{raw}'"))?
            }
            [hh, mm, ss] => {
                let h = parse_strict_u64(hh)?;
                let m = parse_strict_u64(mm)?;
                let s = parse_strict_u64(ss)?;
                if m >= 60 || s >= 60 {
                    return Err(format!("minutes and seconds must be < 60 in '{raw}'"));
                }
                h.checked_mul(3600)
                    .and_then(|v| m.checked_mul(60).and_then(|ms| v.checked_add(ms)))
                    .and_then(|v| v.checked_add(s))
                    .ok_or_else(|| format!("duration overflow in '{raw}'"))?
            }
            _ => return Err(format!("invalid time format: '{raw}'")),
        };
        return secs
            .checked_mul(1000)
            .ok_or_else(|| format!("duration overflow in '{raw}'"));
    }

    if let Some(prefix) = strip_suffix_ascii_ci(raw, "ms") {
        return parse_strict_u64(prefix);
    }

    if let Some(prefix) = strip_suffix_ascii_ci(raw, "s") {
        let secs = parse_strict_u64(prefix)?;
        return secs
            .checked_mul(1000)
            .ok_or_else(|| format!("duration overflow in '{raw}'"));
    }

    let secs = parse_strict_u64(raw)?;
    secs.checked_mul(1000)
        .ok_or_else(|| format!("duration overflow in '{raw}'"))
}

fn parse_strict_u64(raw: &str) -> Result<u64, String> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("expected non-negative integer, got '{raw}'"));
    }
    raw.parse::<u64>()
        .map_err(|_| format!("integer overflow: '{raw}'"))
}

fn strip_suffix_ascii_ci<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let split = s.len().checked_sub(suffix.len())?;
    let tail = s.get(split..)?;
    tail.eq_ignore_ascii_case(suffix).then(|| &s[..split])
}

/// Parses an absolute (`0..=100`) or relative (`+N`/`-N`) volume specification.
pub fn parse_volume(spec: &str, current: u8) -> Result<u8, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("volume cannot be empty".to_owned());
    }

    if let Some(rest) = trimmed.strip_prefix('+') {
        let delta = parse_strict_u64(rest)?;
        return Ok(current.saturating_add(delta.min(100) as u8).min(100));
    }

    if let Some(rest) = trimmed.strip_prefix('-') {
        let delta = parse_strict_u64(rest)?;
        return Ok(current.saturating_sub(delta.min(100) as u8));
    }

    let val = parse_strict_u64(trimmed)?;
    if val > 100 {
        return Err(format!(
            "volume '{trimmed}' out of range (expected 0..=100)"
        ));
    }
    Ok(val as u8)
}

/// Returns `true` when the format template references live time placeholders.
pub fn format_uses_timer(template: &str) -> bool {
    template.contains("{elapsed}") || template.contains("{remaining}")
}

/// Computes smoothly interpolated elapsed playback position in milliseconds.
fn interpolated_elapsed_ms(state: &PlaybackState, now_ms: u64) -> u64 {
    let base = state.position.position_ms;
    let raw = if state.status == PlaybackStatus::Playing
        && state.position.timestamp_ms > 0
        && now_ms >= state.position.timestamp_ms
    {
        let delta_ms = now_ms - state.position.timestamp_ms;
        let speed = if state.position.speed.is_finite() && state.position.speed >= 0.0 {
            state.position.speed
        } else {
            1.0
        };
        let advance = ((delta_ms as f64) * speed).round();
        let advance_u64 = if advance.is_finite() && advance >= 0.0 {
            advance as u64
        } else {
            0
        };
        base.saturating_add(advance_u64)
    } else {
        base
    };

    let duration = state.item.as_ref().map_or(0, |item| item.duration_ms());
    if duration > 0 { raw.min(duration) } else { raw }
}

fn format_ms(ms: u64) -> String {
    let total_secs = ms / 1000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins}:{secs:02}")
    }
}

fn playback_status_str(state: Option<&PlaybackState>) -> &'static str {
    match state {
        None => "offline",
        Some(st) => match st.status {
            PlaybackStatus::Playing => "playing",
            PlaybackStatus::Paused => "paused",
            PlaybackStatus::Idle => "idle",
        },
    }
}

fn playback_icon(state: Option<&PlaybackState>) -> &'static str {
    match state {
        None => "○",
        Some(st) => match st.status {
            PlaybackStatus::Playing => "▶",
            PlaybackStatus::Paused => "⏸",
            PlaybackStatus::Idle => "■",
        },
    }
}

/// Formats playback state using placeholder tokens (`{title}`, `{artist}`, etc.).
pub fn format_playback(state: Option<&PlaybackState>, template: &str, now_ms: u64) -> String {
    let item = state.and_then(|s| s.item.as_ref());
    let title = item.map_or("", |i| i.title());
    let artist = item.map_or_else(String::new, |i| i.artists_display());
    let album = item.and_then(|i| i.album_name()).unwrap_or("");
    let uri = item.map_or("", |i| i.uri.trim());
    let status = playback_status_str(state);
    let icon = playback_icon(state);
    let duration_ms = item.map_or(0, |i| i.duration_ms());
    let elapsed_ms = state.map_or(0, |s| interpolated_elapsed_ms(s, now_ms));
    let remaining_ms = duration_ms.saturating_sub(elapsed_ms);
    let elapsed = format_ms(elapsed_ms);
    let remaining = format_ms(remaining_ms);
    let duration = format_ms(duration_ms);
    let volume = state.map_or(0, |s| s.volume.volume).to_string();

    // Single-pass scan prevents values containing `{token}` from being expanded recursively.
    let mut out = String::with_capacity(template.len());
    let mut idx = 0;
    while idx < template.len() {
        let rest = &template[idx..];
        if let Some(pos) = rest.find('{') {
            out.push_str(&rest[..pos]);
            let tok_start = &rest[pos..];
            let matched = if tok_start.starts_with("{title}") {
                Some((7, title))
            } else if tok_start.starts_with("{artist}") {
                Some((8, artist.as_str()))
            } else if tok_start.starts_with("{album}") {
                Some((7, album))
            } else if tok_start.starts_with("{status}") {
                Some((8, status))
            } else if tok_start.starts_with("{icon}") {
                Some((6, icon))
            } else if tok_start.starts_with("{elapsed}") {
                Some((9, elapsed.as_str()))
            } else if tok_start.starts_with("{remaining}") {
                Some((11, remaining.as_str()))
            } else if tok_start.starts_with("{duration}") {
                Some((10, duration.as_str()))
            } else if tok_start.starts_with("{volume}") {
                Some((8, volume.as_str()))
            } else if tok_start.starts_with("{uri}") {
                Some((5, uri))
            } else {
                None
            };
            if let Some((len, val)) = matched {
                out.push_str(val);
                idx += pos + len;
            } else {
                out.push('{');
                idx += pos + 1;
            }
        } else {
            out.push_str(rest);
            break;
        }
    }
    out
}

fn format_default_line(state: Option<&PlaybackState>, now_ms: u64, include_time: bool) -> String {
    let Some(st) = state else {
        return "○ offline".to_owned();
    };
    let Some(item) = st.item.as_ref() else {
        return match st.status {
            PlaybackStatus::Paused => "⏸ paused".to_owned(),
            _ => "■ idle".to_owned(),
        };
    };

    let icon = playback_icon(Some(st));
    let title = if item.title().is_empty() {
        item.uri.trim()
    } else {
        item.title()
    };
    let artist = item.artists_display();

    let mut line = String::new();
    line.push_str(icon);
    if !title.is_empty() {
        line.push(' ');
        line.push_str(title);
    }
    if !artist.is_empty() {
        line.push_str(" - ");
        line.push_str(&artist);
    }
    if include_time {
        let elapsed_ms = interpolated_elapsed_ms(st, now_ms);
        let duration_ms = item.duration_ms();
        line.push_str(" [");
        line.push_str(&format_ms(elapsed_ms));
        line.push('/');
        line.push_str(&format_ms(duration_ms));
        line.push(']');
    }
    line
}

fn format_status_json(
    state: Option<&PlaybackState>,
    unpaired: bool,
    custom_format: Option<&str>,
    now_ms: u64,
    interpolate: bool,
) -> String {
    let time_ms = if interpolate { now_ms } else { 0 };
    if unpaired {
        return serde_json::json!({
            "text": "⚠ unpaired",
            "tooltip": "Soloist is unpaired",
            "class": "unpaired",
            "alt": "unpaired",
            "status": "unpaired",
            "title": serde_json::Value::Null,
            "artist": serde_json::Value::Null,
            "album": serde_json::Value::Null,
            "uri": serde_json::Value::Null,
            "volume": 0,
            "is_active": false,
            "elapsed_ms": 0,
            "duration_ms": 0,
        })
        .to_string();
    }

    let Some(st) = state else {
        let text = custom_format
            .map(|tpl| format_playback(None, tpl, time_ms))
            .unwrap_or_else(|| "○ offline".to_owned());
        return serde_json::json!({
            "text": text,
            "tooltip": "Soloist is offline",
            "class": "offline",
            "alt": "offline",
            "status": "offline",
            "title": serde_json::Value::Null,
            "artist": serde_json::Value::Null,
            "album": serde_json::Value::Null,
            "uri": serde_json::Value::Null,
            "volume": 0,
            "is_active": false,
            "elapsed_ms": 0,
            "duration_ms": 0,
        })
        .to_string();
    };

    let status = playback_status_str(Some(st));
    let text = custom_format
        .map(|tpl| format_playback(Some(st), tpl, time_ms))
        .unwrap_or_else(|| format_default_line(Some(st), time_ms, false));

    let Some(item) = st.item.as_ref() else {
        return serde_json::json!({
            "text": text,
            "tooltip": format!("Soloist is {status}"),
            "class": status,
            "alt": status,
            "status": status,
            "title": serde_json::Value::Null,
            "artist": serde_json::Value::Null,
            "album": serde_json::Value::Null,
            "uri": serde_json::Value::Null,
            "volume": st.volume.volume,
            "is_active": st.is_active,
            "elapsed_ms": 0,
            "duration_ms": 0,
        })
        .to_string();
    };

    let title = item.title();
    let artist = item.artists_display();
    let album = item.album_name();
    let duration_ms = item.duration_ms();
    let elapsed_ms = if interpolate {
        interpolated_elapsed_ms(st, now_ms)
    } else {
        st.position.position_ms.min(if duration_ms > 0 {
            duration_ms
        } else {
            u64::MAX
        })
    };

    let mut tip_parts = Vec::new();
    if !title.is_empty() {
        tip_parts.push(title.to_owned());
    }
    if !artist.is_empty() {
        tip_parts.push(artist.clone());
    }
    if let Some(alb) = album {
        tip_parts.push(alb.to_owned());
    }
    tip_parts.push(format!(
        "{} / {}",
        format_ms(elapsed_ms),
        format_ms(duration_ms)
    ));

    serde_json::json!({
        "text": text,
        "tooltip": tip_parts.join("\n"),
        "class": status,
        "alt": status,
        "status": status,
        "title": (!title.is_empty()).then_some(title),
        "artist": (!artist.is_empty()).then_some(artist),
        "album": album,
        "uri": (!item.uri.trim().is_empty()).then_some(item.uri.trim()),
        "volume": st.volume.volume,
        "is_active": st.is_active,
        "elapsed_ms": elapsed_ms,
        "duration_ms": duration_ms,
    })
    .to_string()
}

fn current_epoch_ms() -> u64 {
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

fn configured_data_dir(cfg: &Config) -> Option<&Path> {
    let trimmed = cfg.soloist.data_dir.trim();
    (!trimmed.is_empty()).then(|| Path::new(trimmed))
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

fn connect_one_shot(
    cfg: &Config,
    ws_override: Option<SocketAddr>,
    err: &mut dyn Write,
) -> Result<SoloistClient, u8> {
    let source =
        match resolve_endpoint_source_with(ws_override, Config::effective_ws_override(), cfg) {
            EndpointResolution::Ready(src) => src,
            EndpointResolution::InvalidEnv(msg) => {
                let _ = writeln!(err, "{msg}");
                return Err(2);
            }
        };

    let addr = match source {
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

fn send_one_shot(
    cfg: &Config,
    ws_override: Option<SocketAddr>,
    cmd: &SoloistCommand,
    err: &mut dyn Write,
) -> u8 {
    let mut client = match connect_one_shot(cfg, ws_override, err) {
        Ok(c) => c,
        Err(code) => return code,
    };
    if let Err(e) = client.send(cmd) {
        let _ = writeln!(err, "failed to send command to soloist: {e}");
        return 1;
    }
    // Drain immediately buffered inbound frames before drop to avoid kernel TCP RST racing server read.
    while matches!(client.recv_timeout(Duration::ZERO), Ok(Some(_))) {}
    0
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
    let deadline = Instant::now() + INITIAL_STATE_TIMEOUT;
    let mut saw_logged_in: Option<bool> = None;
    let mut partial: Option<Box<PlaybackState>> = None;

    loop {
        let Some(remaining) = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
        else {
            break;
        };

        match client.recv_timeout(remaining)? {
            Some(SoloistEvent::PlaybackState(st)) => {
                return Ok(InitialSnapshot::Playback(Box::new(st)));
            }
            Some(SoloistEvent::AuthState { logged_in }) => {
                saw_logged_in = Some(logged_in);
                if !logged_in {
                    if let Ok(Some(SoloistEvent::PlaybackState(st))) =
                        client.recv_timeout(UNPAIRED_GRACE_TIMEOUT)
                    {
                        return Ok(InitialSnapshot::Playback(Box::new(st)));
                    }
                    return Ok(InitialSnapshot::Unpaired);
                }
            }
            Some(other) => {
                apply_event_to_state(&mut partial, other, now_ms);
            }
            None => break,
        }
    }

    if saw_logged_in == Some(false) {
        Ok(InitialSnapshot::Unpaired)
    } else if let Some(st) = partial {
        Ok(InitialSnapshot::Playback(st))
    } else {
        Ok(InitialSnapshot::PairedIdle(Box::default()))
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
    let deadline = Instant::now() + INITIAL_STATE_TIMEOUT;
    let mut saw_logged_in: Option<bool> = None;
    let mut playback: Option<Box<PlaybackState>> = None;

    loop {
        let Some(remaining) = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
        else {
            break;
        };

        match client.recv_timeout(remaining)? {
            Some(SoloistEvent::QueueChanged { previous, upcoming }) => {
                return Ok(QueueSnapshot::Ready {
                    previous,
                    upcoming,
                    current: playback,
                });
            }
            Some(SoloistEvent::AuthState { logged_in }) => {
                saw_logged_in = Some(logged_in);
                if !logged_in {
                    if let Ok(Some(SoloistEvent::QueueChanged { previous, upcoming })) =
                        client.recv_timeout(UNPAIRED_GRACE_TIMEOUT)
                    {
                        return Ok(QueueSnapshot::Ready {
                            previous,
                            upcoming,
                            current: playback,
                        });
                    }
                    return Ok(QueueSnapshot::Unpaired);
                }
            }
            Some(other) => {
                apply_event_to_state(&mut playback, other, now_ms);
            }
            None => break,
        }
    }

    if saw_logged_in == Some(false) {
        Ok(QueueSnapshot::Unpaired)
    } else {
        Ok(QueueSnapshot::Ready {
            previous: Vec::new(),
            upcoming: Vec::new(),
            current: playback,
        })
    }
}

fn apply_event_to_state(slot: &mut Option<Box<PlaybackState>>, event: SoloistEvent, now_ms: u64) {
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

/// Executes a CLI subcommand using standard process I/O streams.
pub fn run_cli(
    command: Command,
    cfg: &Config,
    paths: &AppPaths,
    ws_override: Option<SocketAddr>,
) -> u8 {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let stderr = io::stderr();
    let mut in_lock = stdin.lock();
    let mut out_lock = stdout.lock();
    let mut err_lock = stderr.lock();
    run_cli_with_io(
        command,
        cfg,
        paths,
        ws_override,
        &mut in_lock,
        &mut out_lock,
        &mut err_lock,
    )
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
            let source = match resolve_endpoint_source_with(
                ws_override,
                Config::effective_ws_override(),
                cfg,
            ) {
                EndpointResolution::Ready(src) => src,
                EndpointResolution::InvalidEnv(msg) => {
                    let _ = writeln!(err, "{msg}");
                    return 2;
                }
            };
            run_watch_with(source, json, format.as_deref(), out, None)
        }
        Command::Crate { action } => run_crate(action, cfg, paths, ws_override, out, err),
        Command::Daemon { action } => run_daemon(action, cfg, paths, ws_override, out, err),
    }
}

fn ensure_addr_when_spawning(
    cfg: &Config,
    paths: &AppPaths,
    ws_override: Option<SocketAddr>,
    err: &mut dyn Write,
) -> Result<Option<SocketAddr>, u8> {
    let effective_ws =
        match resolve_endpoint_source_with(ws_override, Config::effective_ws_override(), cfg) {
            EndpointResolution::Ready(EndpointSource::Explicit(addr)) => Some(addr),
            EndpointResolution::Ready(EndpointSource::Discovery(_)) => None,
            EndpointResolution::InvalidEnv(msg) => {
                let _ = writeln!(err, "{msg}");
                return Err(2);
            }
        };

    match ensure_daemon_running(cfg, paths, effective_ws) {
        Ok((addr, expiry)) => {
            warn_if_expiring(expiry, err);
            Ok(Some(addr))
        }
        Err(e) => {
            let _ = writeln!(err, "{}", redact_cfg_secret(&e.to_string(), cfg));
            Err(1)
        }
    }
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
        Some(raw) => match parse_spotify_uri(raw) {
            Ok(parsed) => Some(parsed.to_string()),
            Err(e) => {
                let _ = writeln!(err, "invalid Spotify URI or URL: {e}");
                return 2;
            }
        },
        None => None,
    };

    let target_ws = if spawn {
        match ensure_addr_when_spawning(cfg, paths, ws_override, err) {
            Ok(addr) => addr,
            Err(code) => return code,
        }
    } else {
        ws_override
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

fn send_on_client(client: &mut SoloistClient, cmd: &SoloistCommand, err: &mut dyn Write) -> u8 {
    if let Err(e) = client.send(cmd) {
        let _ = writeln!(err, "failed to send command to soloist: {e}");
        return 1;
    }
    while matches!(client.recv_timeout(Duration::ZERO), Ok(Some(_))) {}
    0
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
    let trimmed = pos.trim();
    if let Err(msg) = parse_seek_ms(trimmed, 0, 0) {
        let _ = writeln!(err, "{msg}");
        return 2;
    }

    if trimmed.starts_with(['+', '-']) {
        let (mut client, state) = match connect_and_read_state(cfg, ws_override, err) {
            Ok(pair) => pair,
            Err(code) => return code,
        };
        let now_ms = current_epoch_ms();
        let current_ms = interpolated_elapsed_ms(&state, now_ms);
        let duration_ms = state.item.as_ref().map_or(0, |item| item.duration_ms());
        let target_ms = match parse_seek_ms(trimmed, current_ms, duration_ms) {
            Ok(ms) => ms,
            Err(msg) => {
                let _ = writeln!(err, "{msg}");
                return 2;
            }
        };
        send_on_client(
            &mut client,
            &SoloistCommand::Seek {
                position_ms: target_ms,
            },
            err,
        )
    } else {
        let position_ms = match parse_seek_ms(trimmed, 0, 0) {
            Ok(ms) => ms,
            Err(msg) => {
                let _ = writeln!(err, "{msg}");
                return 2;
            }
        };
        send_one_shot(cfg, ws_override, &SoloistCommand::Seek { position_ms }, err)
    }
}

fn run_vol(value: &str, cfg: &Config, ws_override: Option<SocketAddr>, err: &mut dyn Write) -> u8 {
    let trimmed = value.trim();
    if let Err(msg) = parse_volume(trimmed, 0) {
        let _ = writeln!(err, "{msg}");
        return 2;
    }

    if trimmed.starts_with(['+', '-']) {
        let (mut client, state) = match connect_and_read_state(cfg, ws_override, err) {
            Ok(pair) => pair,
            Err(code) => return code,
        };
        let volume = match parse_volume(trimmed, state.volume.volume) {
            Ok(v) => v,
            Err(msg) => {
                let _ = writeln!(err, "{msg}");
                return 2;
            }
        };
        send_on_client(&mut client, &SoloistCommand::SetVolume { volume }, err)
    } else {
        let volume = match parse_volume(trimmed, 0) {
            Ok(v) => v,
            Err(msg) => {
                let _ = writeln!(err, "{msg}");
                return 2;
            }
        };
        send_one_shot(cfg, ws_override, &SoloistCommand::SetVolume { volume }, err)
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
        let uri = match parse_spotify_uri(raw) {
            Ok(parsed) => parsed.to_string(),
            Err(e) => {
                let _ = writeln!(err, "invalid Spotify URI or URL: {e}");
                return 2;
            }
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

enum WatchConnection {
    Unknown,
    Offline,
    Connected {
        unpaired: bool,
        playback: Option<Box<PlaybackState>>,
        connected_at: Instant,
    },
}

fn render_watch_payload(
    state: Option<&PlaybackState>,
    unpaired: bool,
    json: bool,
    format: Option<&str>,
    now_ms: u64,
) -> String {
    if json {
        format_status_json(state, unpaired, format, now_ms, false)
    } else if unpaired {
        "unpaired".to_owned()
    } else if let Some(tpl) = format {
        format_playback(state, tpl, now_ms)
    } else {
        format_default_line(state, now_ms, false)
    }
}

/// Resilient status-bar stream loop with injected writer and optional stop signal.
pub fn run_watch_with(
    source: EndpointSource,
    json: bool,
    format: Option<&str>,
    out: &mut dyn Write,
    stop: Option<&AtomicBool>,
) -> u8 {
    let needs_timer = !json && format.is_some_and(format_uses_timer);
    let (ev_tx, ev_rx) = mpsc::channel();
    let worker = spawn_ws_worker(source, ev_tx);

    let mut conn = WatchConnection::Unknown;
    let mut last_line: Option<String> = None;

    let render_line = |conn: &WatchConnection, now_ms: u64| -> Option<String> {
        match conn {
            WatchConnection::Unknown => None,
            WatchConnection::Offline => {
                Some(render_watch_payload(None, false, json, format, now_ms))
            }
            WatchConnection::Connected { unpaired: true, .. } => {
                Some(render_watch_payload(None, true, json, format, now_ms))
            }
            WatchConnection::Connected {
                unpaired: false,
                playback: Some(st),
                ..
            } => Some(render_watch_payload(
                Some(st.as_ref()),
                false,
                json,
                format,
                now_ms,
            )),
            WatchConnection::Connected {
                unpaired: false,
                playback: None,
                connected_at,
            } => {
                if connected_at.elapsed() < INITIAL_STATE_TIMEOUT {
                    return None;
                }
                let idle = PlaybackState::default();
                Some(render_watch_payload(
                    Some(&idle),
                    false,
                    json,
                    format,
                    now_ms,
                ))
            }
        }
    };

    let emit_if_changed = |conn: &WatchConnection,
                           last_line: &mut Option<String>,
                           out: &mut dyn Write,
                           now_ms: u64|
     -> bool {
        let Some(line) = render_line(conn, now_ms) else {
            return true;
        };
        if last_line.as_deref() == Some(line.as_str()) {
            return true;
        }
        if writeln!(out, "{line}").is_err() || out.flush().is_err() {
            return false;
        }
        *last_line = Some(line);
        true
    };

    loop {
        if stop.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            break;
        }

        let is_playing = matches!(
            &conn,
            WatchConnection::Connected {
                unpaired: false,
                playback: Some(st),
                ..
            } if st.status == PlaybackStatus::Playing
        );
        let pending_initial = match &conn {
            WatchConnection::Connected {
                unpaired: false,
                playback: None,
                connected_at,
            } => INITIAL_STATE_TIMEOUT.checked_sub(connected_at.elapsed()),
            _ => None,
        };

        let timer_wait = if needs_timer && is_playing {
            Some(next_timer_tick(&conn, current_epoch_ms()))
        } else {
            None
        };

        let effective_wait = match (pending_initial, timer_wait) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        let recv_result = match (effective_wait, stop) {
            (Some(wait), Some(_)) => ev_rx.recv_timeout(wait.min(WATCH_STOP_POLL_SLICE)),
            (Some(wait), None) => ev_rx.recv_timeout(wait),
            (None, Some(_)) => ev_rx.recv_timeout(WATCH_STOP_POLL_SLICE),
            // Zero-wakeup blocking when timer is inactive in production.
            (None, None) => ev_rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };

        match recv_result {
            Ok(WsWorkerEvent::Disconnected(_)) => {
                conn = WatchConnection::Offline;
                if !emit_if_changed(&conn, &mut last_line, out, current_epoch_ms()) {
                    break;
                }
            }
            Ok(WsWorkerEvent::Connected(_)) => {
                conn = WatchConnection::Connected {
                    unpaired: false,
                    playback: None,
                    connected_at: Instant::now(),
                };
            }
            Ok(WsWorkerEvent::Event(ev)) => {
                let now_ms = current_epoch_ms();
                if let WatchConnection::Connected {
                    unpaired, playback, ..
                } = &mut conn
                {
                    match ev {
                        SoloistEvent::AuthState { logged_in } => {
                            *unpaired = !logged_in;
                            if !logged_in {
                                *playback = None;
                            }
                        }
                        SoloistEvent::PlaybackState(st) => {
                            *unpaired = false;
                            *playback = Some(Box::new(st));
                        }
                        other => apply_event_to_state(playback, other, now_ms),
                    }
                }
                if !emit_if_changed(&conn, &mut last_line, out, now_ms) {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if let WatchConnection::Connected {
                    unpaired: false,
                    playback,
                    connected_at,
                } = &mut conn
                    && playback.is_none()
                    && connected_at.elapsed() >= INITIAL_STATE_TIMEOUT
                {
                    // Materialize idle state once the initial-snapshot grace window expires.
                    *playback = Some(Box::default());
                }
                if !emit_if_changed(&conn, &mut last_line, out, current_epoch_ms()) {
                    break;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    worker.shutdown();
    0
}

fn next_timer_tick(conn: &WatchConnection, now_ms: u64) -> Duration {
    if let WatchConnection::Connected {
        playback: Some(st), ..
    } = conn
    {
        let elapsed_ms = interpolated_elapsed_ms(st, now_ms);
        let speed = if st.position.speed.is_finite() && st.position.speed > 0.0 {
            st.position.speed
        } else {
            1.0
        };
        let ms_into_sec = elapsed_ms % 1000;
        let rem_track_ms = 1000 - ms_into_sec;
        let wall_ms = ((rem_track_ms as f64) / speed).ceil() as u64;
        Duration::from_millis(wall_ms.clamp(50, 1000))
    } else {
        Duration::from_secs(1)
    }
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
            target.as_deref(),
            context,
            name.as_deref(),
            tags,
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

#[allow(clippy::too_many_arguments)]
fn run_crate_add(
    target: Option<&str>,
    context: bool,
    name: Option<&str>,
    tags: Vec<String>,
    cfg: &Config,
    paths: &AppPaths,
    ws_override: Option<SocketAddr>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    if let Some(explicit_name) = name
        && explicit_name.trim().is_empty()
    {
        let _ = writeln!(err, "crate name cannot be empty");
        return 2;
    }

    let mut store = match CratesStore::load(&paths.crates_file) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(err, "failed to load crates store: {e}");
            return 1;
        }
    };

    let has_canonical_uri = |canonical: &str| {
        store.entries().iter().any(|existing| {
            parse_spotify_uri(&existing.uri)
                .map_or_else(|_| existing.uri.trim().to_owned(), |u| u.to_string())
                == canonical
        })
    };

    let entry = if let Some(raw) = target {
        let parsed = match parse_spotify_uri(raw) {
            Ok(u) => u,
            Err(e) => {
                let _ = writeln!(err, "invalid Spotify URI or URL: {e}");
                return 2;
            }
        };
        let canonical = parsed.to_string();
        let already_exists = has_canonical_uri(&canonical);
        let entry_name = match name {
            Some(n) => n.trim().to_owned(),
            None if already_exists => String::new(),
            None => parsed.placeholder_name(),
        };
        CrateEntry {
            name: entry_name,
            subtitle: String::new(),
            kind: parsed.kind,
            uri: canonical,
            tags,
            added_at: today_utc_date(),
        }
    } else {
        let (_client, state) = match connect_and_read_state(cfg, ws_override, err) {
            Ok(pair) => pair,
            Err(code) => return code,
        };
        if context {
            let Some(ctx) = state.context.as_ref().filter(|c| !c.uri.trim().is_empty()) else {
                let _ = writeln!(err, "no active playback context to bookmark");
                return 2;
            };
            let parsed = match parse_spotify_uri(&ctx.uri) {
                Ok(u) => u,
                Err(e) => {
                    let _ = writeln!(err, "invalid playback context URI '{}': {e}", ctx.uri);
                    return 2;
                }
            };
            let canonical = parsed.to_string();
            let entry_name = match name {
                Some(n) => n.trim().to_owned(),
                None if has_canonical_uri(&canonical) => String::new(),
                None => state
                    .item
                    .as_ref()
                    .and_then(|item| item.album_name())
                    .map(str::to_owned)
                    .unwrap_or_else(|| parsed.placeholder_name()),
            };
            let subtitle = if parsed.kind == EntityKind::Album {
                state
                    .item
                    .as_ref()
                    .map(|item| item.artists_display())
                    .unwrap_or_default()
            } else {
                String::new()
            };
            CrateEntry {
                name: entry_name,
                subtitle,
                kind: parsed.kind,
                uri: canonical,
                tags,
                added_at: today_utc_date(),
            }
        } else {
            let Some(item) = state.item.as_ref().filter(|i| !i.uri.trim().is_empty()) else {
                let _ = writeln!(err, "nothing is currently playing to bookmark");
                return 2;
            };
            let parsed = match parse_spotify_uri(&item.uri) {
                Ok(u) => u,
                Err(e) => {
                    let _ = writeln!(err, "invalid playing item URI '{}': {e}", item.uri);
                    return 2;
                }
            };
            let canonical = parsed.to_string();
            let entry_name = match name {
                Some(n) => n.trim().to_owned(),
                None if has_canonical_uri(&canonical) => String::new(),
                None if !item.title().is_empty() => item.title().to_owned(),
                None => parsed.placeholder_name(),
            };
            CrateEntry {
                name: entry_name,
                subtitle: item.artists_display(),
                kind: parsed.kind,
                uri: canonical,
                tags,
                added_at: today_utc_date(),
            }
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
    let store = match CratesStore::load(&paths.crates_file) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(err, "failed to load crates store: {e}");
            return 1;
        }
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
    let store = match CratesStore::load(&paths.crates_file) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(err, "failed to load crates store: {e}");
            return 1;
        }
    };
    let Some(&idx) = store.search(query, None).first() else {
        let _ = writeln!(err, "no crate matching '{query}'");
        return 2;
    };
    let uri = store.entries()[idx].uri.clone();
    let target_ws = if spawn {
        match ensure_addr_when_spawning(cfg, paths, ws_override, err) {
            Ok(addr) => addr,
            Err(code) => return code,
        }
    } else {
        ws_override
    };
    send_one_shot(
        cfg,
        target_ws,
        &SoloistCommand::Play { uri: Some(uri) },
        err,
    )
}

fn run_crate_rm(query: &str, paths: &AppPaths, out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    let mut store = match CratesStore::load(&paths.crates_file) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(err, "failed to load crates store: {e}");
            return 1;
        }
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
        DaemonAction::Up => {
            let effective_ws = match resolve_endpoint_source_with(
                ws_override,
                Config::effective_ws_override(),
                cfg,
            ) {
                EndpointResolution::Ready(EndpointSource::Explicit(addr)) => Some(addr),
                EndpointResolution::Ready(EndpointSource::Discovery(_)) => None,
                EndpointResolution::InvalidEnv(msg) => {
                    let _ = writeln!(err, "{msg}");
                    return 2;
                }
            };
            match ensure_daemon_running(cfg, paths, effective_ws) {
                Ok((addr, expiry)) => {
                    let _ = writeln!(out, "Soloist listening at {addr}");
                    warn_if_expiring(expiry, err);
                    0
                }
                Err(e) => {
                    let _ = writeln!(err, "{}", redact_cfg_secret(&e.to_string(), cfg));
                    1
                }
            }
        }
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

/// Interactive setup wizard with injected I/O streams.
pub fn run_init_with(
    cfg: &Config,
    paths: &AppPaths,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    let mut next_cfg = cfg.clone();
    let default_dev = if next_cfg.soloist.device_name.trim().is_empty() {
        "nullwave"
    } else {
        next_cfg.soloist.device_name.trim()
    };

    let _ = write!(out, "Device name [{default_dev}]: ");
    let _ = out.flush();
    let mut dev_line = String::new();
    if let Err(e) = input.read_line(&mut dev_line) {
        let _ = writeln!(err, "failed to read device name: {e}");
        return 1;
    }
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
    let mut key_line = String::new();
    if let Err(e) = input.read_line(&mut key_line) {
        let _ = writeln!(err, "failed to read API key: {e}");
        return 1;
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::soloist::{
        ArtistInfo, CoverImage, Decorations, EntityEnvelope, EntityRef, IdentityDecorations,
        PlaybackDecorations, PlaybackStatus, PositionState, VisualIdentity, VolumeState,
    };
    use clap::Parser;
    use std::fs;
    use std::io::Cursor;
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

    #[test]
    fn parses_absolute_and_relative_seek_and_volume() {
        assert_eq!(parse_seek_ms("1:30", 0, 200_000), Ok(90_000));
        assert_eq!(parse_seek_ms("01:02:03", 0, 5_000_000), Ok(3_723_000));
        assert_eq!(parse_seek_ms("90s", 0, 200_000), Ok(90_000));
        assert_eq!(parse_seek_ms("90000ms", 0, 200_000), Ok(90_000));
        assert_eq!(parse_seek_ms("90", 0, 200_000), Ok(90_000));

        assert_eq!(parse_seek_ms("+10s", 40_000, 180_000), Ok(50_000));
        assert_eq!(parse_seek_ms("+10s", 175_000, 180_000), Ok(180_000));
        assert_eq!(parse_seek_ms("-15s", 10_000, 180_000), Ok(0));
        assert_eq!(parse_seek_ms("+5000ms", 10_000, 0), Ok(15_000));
        assert_eq!(parse_seek_ms("-5000ms", 2_000, 0), Ok(0));

        assert!(parse_seek_ms("", 0, 0).is_err());
        assert!(parse_seek_ms("1:65", 0, 0).is_err());
        assert!(parse_seek_ms("abc", 0, 0).is_err());
        assert!(parse_seek_ms("+-5s", 0, 0).is_err());

        assert_eq!(parse_volume("65", 20), Ok(65));
        assert_eq!(parse_volume("+5", 65), Ok(70));
        assert_eq!(parse_volume("-5", 65), Ok(60));
        assert_eq!(parse_volume("+20", 90), Ok(100));
        assert_eq!(parse_volume("-20", 10), Ok(0));

        assert!(parse_volume("101", 50).is_err());
        assert!(parse_volume("abc", 50).is_err());
        assert!(parse_volume("", 50).is_err());
    }

    #[test]
    fn formats_active_idle_and_offline_status_lines() {
        let active = PlaybackState {
            status: PlaybackStatus::Playing,
            is_active: true,
            position: PositionState {
                position_ms: 60_000,
                timestamp_ms: 1_000_000,
                speed: 1.5,
            },
            volume: VolumeState {
                volume: 72,
                is_muted: false,
            },
            item: Some(EntityEnvelope {
                uri: "spotify:track:abc".to_owned(),
                entity_type: "track".to_owned(),
                decorations: Decorations {
                    identity: IdentityDecorations {
                        name: "Title {artist}".to_owned(),
                        artists: vec![ArtistInfo {
                            name: "Artist One".to_owned(),
                            uri: String::new(),
                        }],
                    },
                    visual_identity: VisualIdentity {
                        cover: vec![CoverImage {
                            url: "https://cdn.example/cover.jpg".to_owned(),
                            size: "default".to_owned(),
                        }],
                    },
                    parent: Some(Box::new(EntityRef {
                        entity: EntityEnvelope {
                            decorations: Decorations {
                                identity: IdentityDecorations {
                                    name: "Album Name".to_owned(),
                                    ..Default::default()
                                },
                                ..Default::default()
                            },
                            ..Default::default()
                        },
                    })),
                    playback: PlaybackDecorations {
                        duration_ms: 180_000,
                    },
                    ..Default::default()
                },
            }),
            ..Default::default()
        };

        // 10_000 ms after timestamp_ms at 1.5x speed => 60_000 + 15_000 = 75_000 ms (1:15), remaining = 105_000 ms (1:45).
        let rendered = format_playback(
            Some(&active),
            "{icon} {status} | {title} | {artist} | {album} | {elapsed}/{remaining}/{duration} | {volume}% | {uri}",
            1_010_000,
        );
        assert!(rendered.contains("playing"));
        assert!(rendered.contains("Title {artist} | Artist One | Album Name"));
        assert!(rendered.contains("1:15/1:45/3:00"));
        assert!(rendered.contains("72%"));
        assert!(rendered.contains("spotify:track:abc"));

        let idle = PlaybackState::default();
        let idle_line = format_playback(Some(&idle), "{status}:{title}:{elapsed}", 1_010_000);
        assert_eq!(idle_line, "idle::0:00");

        let offline_line = format_playback(None, "{status}:{title}:{elapsed}", 1_010_000);
        assert_eq!(offline_line, "offline::0:00");

        let waybar_active: serde_json::Value = serde_json::from_str(&format_status_json(
            Some(&active),
            false,
            None,
            1_010_000,
            true,
        ))
        .unwrap();
        assert_eq!(waybar_active["class"], "playing");
        assert_eq!(waybar_active["alt"], "playing");
        assert_eq!(waybar_active["elapsed_ms"], 75_000);
        assert!(
            waybar_active["text"]
                .as_str()
                .unwrap()
                .contains("Title {artist}")
        );

        let waybar_offline: serde_json::Value =
            serde_json::from_str(&format_status_json(None, false, None, 1_010_000, false)).unwrap();
        assert_eq!(waybar_offline["class"], "offline");

        assert!(format_uses_timer("{title} {elapsed}"));
        assert!(format_uses_timer("{remaining}"));
        assert!(!format_uses_timer("{icon} {title} - {artist}"));
    }

    #[test]
    fn clap_parses_negative_seek_and_volume_and_crate_flags() {
        let seek_cli = Cli::try_parse_from(["nullwave", "seek", "-15s"]).unwrap();
        assert_eq!(
            seek_cli.command,
            Some(Command::Seek {
                pos: "-15s".to_owned()
            })
        );

        let vol_cli = Cli::try_parse_from(["nullwave", "vol", "-5"]).unwrap();
        assert_eq!(
            vol_cli.command,
            Some(Command::Vol {
                value: "-5".to_owned()
            })
        );

        let crate_cli = Cli::try_parse_from([
            "nullwave",
            "--ws",
            "127.0.0.1:4242",
            "--view",
            "deck",
            "--strip",
            "crate",
            "add",
            "spotify:album:1234567890",
            "--context",
            "--name",
            "Late Night",
            "--tag",
            "chill",
            "--tag",
            "vinyl",
        ])
        .unwrap();
        assert_eq!(crate_cli.ws, Some("127.0.0.1:4242".parse().unwrap()));
        assert_eq!(crate_cli.view, Some(ViewMode::Deck));
        assert!(crate_cli.strip);
        assert_eq!(
            crate_cli.command,
            Some(Command::Crate {
                action: CrateAction::Add {
                    target: Some("spotify:album:1234567890".to_owned()),
                    context: true,
                    name: Some("Late Night".to_owned()),
                    tags: vec!["chill".to_owned(), "vinyl".to_owned()],
                }
            })
        );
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
