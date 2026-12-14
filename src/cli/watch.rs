use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use crate::soloist::client::{EndpointSource, WsWorkerEvent, spawn_ws_worker};
use crate::soloist::{PlaybackState, PlaybackStatus, SoloistEvent};

use super::commands::{INITIAL_STATE_TIMEOUT, apply_event_to_state, current_epoch_ms};
use super::format::{
    format_default_line, format_playback, format_status_json, format_uses_timer,
    interpolated_elapsed_ms,
};

const WATCH_STOP_POLL_SLICE: Duration = Duration::from_millis(25);

enum WatchConnection {
    Unknown,
    Offline,
    Connected {
        unpaired: bool,
        playback: Option<Box<PlaybackState>>,
        connected_at: Instant,
    },
}

struct WatchRenderOpts<'a> {
    json: bool,
    format: Option<&'a str>,
    interpolate: bool,
}

impl WatchConnection {
    fn render(&self, opts: &WatchRenderOpts<'_>, now_ms: u64) -> Option<String> {
        match self {
            Self::Unknown => None,
            Self::Offline => Some(render_watch_payload(None, false, opts, now_ms)),
            Self::Connected { unpaired: true, .. } => {
                Some(render_watch_payload(None, true, opts, now_ms))
            }
            Self::Connected {
                unpaired: false,
                playback: Some(st),
                ..
            } => Some(render_watch_payload(Some(st.as_ref()), false, opts, now_ms)),
            Self::Connected {
                unpaired: false,
                playback: None,
                connected_at,
            } => {
                if connected_at.elapsed() < INITIAL_STATE_TIMEOUT {
                    return None;
                }
                let idle = PlaybackState::default();
                Some(render_watch_payload(Some(&idle), false, opts, now_ms))
            }
        }
    }

    fn next_wait(&self, needs_timer: bool) -> Option<Duration> {
        let is_playing = matches!(
            self,
            Self::Connected {
                unpaired: false,
                playback: Some(st),
                ..
            } if st.status == PlaybackStatus::Playing
        );
        let pending_initial = match self {
            Self::Connected {
                unpaired: false,
                playback: None,
                connected_at,
            } => INITIAL_STATE_TIMEOUT.checked_sub(connected_at.elapsed()),
            _ => None,
        };
        let timer_wait =
            (needs_timer && is_playing).then(|| next_timer_tick(self, current_epoch_ms()));

        match (pending_initial, timer_wait) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    fn apply_event(&mut self, ev: SoloistEvent, now_ms: u64) {
        let Self::Connected {
            unpaired,
            playback,
            connected_at,
        } = self
        else {
            return;
        };

        match ev {
            SoloistEvent::AuthState { logged_in, .. } => {
                let was_unpaired = *unpaired;
                *unpaired = !logged_in;
                if !logged_in {
                    *playback = None;
                } else if was_unpaired {
                    // Reset grace window so unpaired -> paired doesn't flash idle before PlaybackState arrives.
                    *connected_at = Instant::now();
                }
            }
            SoloistEvent::PlaybackState(st) => {
                if !*unpaired || st.is_active || st.item.is_some() {
                    *unpaired = false;
                    *playback = Some(Box::new(st));
                }
            }
            other => {
                if !*unpaired {
                    apply_event_to_state(playback, other, now_ms);
                }
            }
        }
    }

    fn materialize_idle_if_expired(&mut self) {
        if let Self::Connected {
            unpaired: false,
            playback,
            connected_at,
        } = self
            && playback.is_none()
            && connected_at.elapsed() >= INITIAL_STATE_TIMEOUT
        {
            // Materialize idle state once the initial-snapshot grace window expires.
            *playback = Some(Box::default());
        }
    }
}

fn render_watch_payload(
    state: Option<&PlaybackState>,
    unpaired: bool,
    opts: &WatchRenderOpts<'_>,
    now_ms: u64,
) -> String {
    if opts.json {
        format_status_json(state, unpaired, opts.format, now_ms, opts.interpolate)
    } else if unpaired {
        "unpaired".to_owned()
    } else if let Some(tpl) = opts.format {
        format_playback(state, tpl, now_ms)
    } else {
        format_default_line(state, now_ms, false)
    }
}

enum EmitStatus {
    Continue,
    StopClean,
    Error,
}

fn emit_if_changed(
    conn: &WatchConnection,
    last_line: &mut Option<String>,
    opts: &WatchRenderOpts<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
    now_ms: u64,
) -> EmitStatus {
    let Some(line) = conn.render(opts, now_ms) else {
        return EmitStatus::Continue;
    };
    if last_line.as_deref() == Some(line.as_str()) {
        return EmitStatus::Continue;
    }
    if let Err(e) = writeln!(out, "{line}").and_then(|()| out.flush()) {
        if e.kind() == io::ErrorKind::BrokenPipe {
            return EmitStatus::StopClean;
        }
        let _ = writeln!(err, "watch output error: {e}");
        return EmitStatus::Error;
    }
    *last_line = Some(line);
    EmitStatus::Continue
}

/// Resilient status-bar stream loop with injected writer and optional stop signal.
pub fn run_watch_with(
    source: EndpointSource,
    json: bool,
    format: Option<&str>,
    out: &mut dyn Write,
    stop: Option<&AtomicBool>,
) -> u8 {
    let mut stderr = io::stderr();
    run_watch_with_err(source, json, format, out, &mut stderr, stop)
}

pub(super) fn run_watch_with_err(
    source: EndpointSource,
    json: bool,
    format: Option<&str>,
    out: &mut dyn Write,
    err: &mut dyn Write,
    stop: Option<&AtomicBool>,
) -> u8 {
    let needs_timer = format.is_some_and(format_uses_timer);
    let render_opts = WatchRenderOpts {
        json,
        format,
        interpolate: needs_timer,
    };
    let (ev_tx, ev_rx) = mpsc::channel();
    let worker = spawn_ws_worker(source, ev_tx);

    let mut conn = WatchConnection::Unknown;
    let mut last_line: Option<String> = None;
    let mut exit_code = 0u8;

    loop {
        if stop.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            break;
        }

        let effective_wait = conn.next_wait(needs_timer);
        let recv_result = match (effective_wait, stop) {
            (Some(wait), Some(_)) => ev_rx.recv_timeout(wait.min(WATCH_STOP_POLL_SLICE)),
            (Some(wait), None) => ev_rx.recv_timeout(wait),
            (None, Some(_)) => ev_rx.recv_timeout(WATCH_STOP_POLL_SLICE),
            // Zero-wakeup blocking when timer is inactive in production.
            (None, None) => ev_rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };

        let now_ms = current_epoch_ms();
        let should_emit = match recv_result {
            Ok(WsWorkerEvent::Disconnected(_)) => {
                conn = WatchConnection::Offline;
                true
            }
            Ok(WsWorkerEvent::Connected(_)) => {
                conn = WatchConnection::Connected {
                    unpaired: false,
                    playback: None,
                    connected_at: Instant::now(),
                };
                false
            }
            Ok(WsWorkerEvent::Event(ev)) => {
                conn.apply_event(ev, now_ms);
                true
            }
            Err(RecvTimeoutError::Timeout) => {
                conn.materialize_idle_if_expired();
                true
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };

        if should_emit {
            match emit_if_changed(&conn, &mut last_line, &render_opts, out, err, now_ms) {
                EmitStatus::Continue => {}
                EmitStatus::StopClean => break,
                EmitStatus::Error => {
                    exit_code = 1;
                    break;
                }
            }
        }
    }

    worker.shutdown();
    exit_code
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
