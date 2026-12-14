pub mod input;
pub mod state;
pub mod theme;
pub mod views;
pub mod widgets;

use std::error::Error;
use std::io::{self, IsTerminal};
use std::net::SocketAddr;
use std::panic;
use std::path::Path;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use crossterm::cursor::Show;
use crossterm::event::{DisableBracketedPaste, EnableBracketedPaste, Event, KeyEvent};
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::{Frame, Terminal};
use ratatui_image::picker::{Picker, ProtocolType};

use crate::assets::{AssetReady, AssetRequest, spawn_asset_worker};
use crate::config::{AppPaths, ArtProtocol, Config, ViewMode};
use crate::crates_store::CratesStore;
use crate::soloist::client::{EndpointSource, WsWorkerEvent, discover_ws_addr, spawn_ws_worker};
use crate::soloist::daemon::{
    DaemonError, ExpiryStatus, configured_data_dir, ensure_daemon_running, has_live_managed_daemon,
    stop_managed_daemon,
};
use crate::soloist::{PlaybackStatus, SoloistCommand};
use input::{UiAction, handle_key};
use state::{AppState, ModalState, SessionState};

const FAST_TICK_INTERVAL: Duration = Duration::from_millis(16);
const PLAYING_TICK_INTERVAL: Duration = Duration::from_millis(80);
const QUEUE_STEP_INTERVAL: Duration = Duration::from_millis(60);
const EVENT_BATCH_LIMIT: usize = 64;

static PANIC_HOOK_ONCE: Once = Once::new();
static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Extension hook invoked after each rendered frame for v2+ post-processing effects.
pub trait PostRenderHook {
    fn apply(&mut self, elapsed: Duration, buf: &mut Buffer, area: Rect);
}

/// Default no-op [`PostRenderHook`] used in v1.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopPostRenderHook;

impl PostRenderHook for NoopPostRenderHook {
    fn apply(&mut self, _elapsed: Duration, _buf: &mut Buffer, _area: Rect) {}
}

/// Returns the adaptive event-loop wait timeout evaluated at the current instant.
pub fn compute_wait_timeout(state: &AppState) -> Option<Duration> {
    compute_wait_timeout_at(state, Instant::now())
}

/// Deterministic variant of [`compute_wait_timeout`] evaluated at `now`.
pub fn compute_wait_timeout_at(state: &AppState, now: Instant) -> Option<Duration> {
    if state.needs_fast_tick() {
        Some(FAST_TICK_INTERVAL)
    } else if state.is_playing() {
        Some(PLAYING_TICK_INTERVAL)
    } else {
        state
            .next_wake_deadline()
            .map(|deadline| deadline.saturating_duration_since(now))
    }
}

fn run_tui_tty_check(stdin_tty: bool, stdout_tty: bool) -> io::Result<()> {
    if stdin_tty && stdout_tty {
        return Ok(());
    }
    let detail = match (stdin_tty, stdout_tty) {
        (false, false) => "stdin and stdout are not TTYs",
        (false, true) => "stdin is not a TTY",
        (true, false) => "stdout is not a TTY",
        (true, true) => unreachable!(),
    };
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!("nullwave TUI requires an interactive terminal ({detail})"),
    ))
}

/// Runs the interactive `nullwave` terminal UI until the user exits or a terminal error occurs.
pub fn run_tui(
    cfg: Config,
    paths: AppPaths,
    view_override: Option<ViewMode>,
    ws_override: Option<SocketAddr>,
    force_strip: bool,
) -> Result<(), Box<dyn Error>> {
    run_tui_tty_check(io::stdin().is_terminal(), io::stdout().is_terminal())?;

    // Probe terminal image capabilities before entering alternate screen or spawning the stdin reader.
    let picker = init_picker(cfg.ui.art_protocol);

    let mut startup_toast: Option<String> = None;
    let crates = match CratesStore::load(&paths.crates_file) {
        Ok(store) => store,
        Err(err) => {
            startup_toast = Some(format!("Crates load failed: {err}"));
            CratesStore::default()
        }
    };

    let now = Instant::now();
    let mut state = AppState::new(&cfg, crates, now);
    if let Some(view) = view_override {
        state.view = view;
    }
    if let Some(msg) = startup_toast {
        state.set_toast(msg, now);
    }

    let (event_tx, event_rx) = mpsc::channel::<AppEvent>();
    let mut ws_worker = None;
    let mut cmd_tx: Option<Sender<SoloistCommand>> = None;
    let mut asset_tx: Option<Sender<AssetRequest>> = None;

    let loop_result = (|| -> Result<bool, Box<dyn Error>> {
        match ensure_daemon_running(&cfg, &paths, ws_override) {
            Ok((addr, expiry)) => {
                match expiry {
                    ExpiryStatus::ExpiringSoon { days_remaining } => {
                        state.expiry_warning =
                            Some(format!("soloist expires in {days_remaining}d"));
                    }
                    ExpiryStatus::Expired { days_overdue } => {
                        state.expiry_warning = Some(format!("soloist expired {days_overdue}d ago"));
                    }
                    ExpiryStatus::Valid { .. } | ExpiryStatus::Unknown => {}
                }
                state.managed_daemon = ws_override.is_none() && has_live_managed_daemon(&paths);

                let data_dir = configured_data_dir(&cfg);
                let ws_source = if ws_override.is_some() || discover_ws_addr(data_dir).is_none() {
                    EndpointSource::Explicit(addr)
                } else {
                    EndpointSource::Discovery(data_dir.map(Path::to_path_buf))
                };

                let (ws_out_tx, ws_out_rx) = mpsc::channel();
                spawn_bridge(
                    "nullwave-ws-bridge",
                    ws_out_rx,
                    event_tx.clone(),
                    AppEvent::Ws,
                )?;
                let worker = spawn_ws_worker(ws_source, ws_out_tx);
                cmd_tx = Some(worker.cmd_tx.clone());
                ws_worker = Some(worker);

                let (asset_out_tx, asset_out_rx) = mpsc::channel();
                spawn_bridge(
                    "nullwave-asset-bridge",
                    asset_out_rx,
                    event_tx.clone(),
                    AppEvent::Asset,
                )?;
                asset_tx = Some(spawn_asset_worker(paths.cache_dir.clone(), asset_out_tx));
            }
            Err(err) => {
                state.session = SessionState::SetupNeeded(format_daemon_setup_error(&err, &cfg));
            }
        }

        let mut guard = TerminalGuard::enter()?;
        spawn_input_thread(event_tx)?;
        let mut hook = NoopPostRenderHook;
        let mut loop_state = LoopSetup {
            picker: &picker,
            paths: &paths,
            cfg: &cfg,
            force_strip,
            cmd_tx: cmd_tx.as_ref(),
            asset_tx: asset_tx.as_ref(),
            event_rx: &event_rx,
        };
        run_event_loop(&mut guard.terminal, &mut state, &mut loop_state, &mut hook)
    })();

    drop(asset_tx);
    if let Some(worker) = ws_worker {
        worker.shutdown();
        drop(worker);
    }
    let stop_daemon_on_exit = matches!(loop_result, Ok(true));
    if stop_daemon_on_exit || (!cfg.soloist.persist_daemon && state.managed_daemon) {
        let _ = stop_managed_daemon(&paths);
    }

    loop_result.map(|_| ())
}

#[derive(Debug)]
enum AppEvent {
    Key(KeyEvent),
    Paste(String),
    Resize,
    InputClosed(String),
    Ws(WsWorkerEvent),
    Asset(AssetReady),
}

enum EventOutcome {
    Continue,
    Quit { stop_daemon: bool },
    InputClosed(String),
}

struct LoopSetup<'a> {
    picker: &'a Picker,
    paths: &'a AppPaths,
    cfg: &'a Config,
    force_strip: bool,
    cmd_tx: Option<&'a Sender<SoloistCommand>>,
    asset_tx: Option<&'a Sender<AssetRequest>>,
    event_rx: &'a Receiver<AppEvent>,
}

struct LoopCtx<'a> {
    picker: &'a Picker,
    paths: &'a AppPaths,
    cfg: &'a Config,
    cmd_tx: Option<&'a Sender<SoloistCommand>>,
    asset_tx: Option<&'a Sender<AssetRequest>>,
    next_step_at: &'a mut Option<Instant>,
    has_connected: &'a mut bool,
    disconnect_toast_shown: &'a mut bool,
}

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
    bracketed_paste: bool,
}

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        install_panic_hook();
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(err) = crossterm::execute!(stdout, EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(err);
        }
        // Bracketed paste is best-effort because older consoles may not acknowledge it.
        let bracketed_paste = crossterm::execute!(stdout, EnableBracketedPaste).is_ok();
        let backend = CrosstermBackend::new(stdout);
        let mut terminal = match Terminal::new(backend) {
            Ok(term) => term,
            Err(err) => {
                if bracketed_paste {
                    let _ = crossterm::execute!(io::stdout(), DisableBracketedPaste);
                }
                let _ = crossterm::execute!(io::stdout(), LeaveAlternateScreen);
                let _ = disable_raw_mode();
                return Err(err);
            }
        };
        let _ = terminal.clear();
        TERMINAL_ACTIVE.store(true, Ordering::Release);
        Ok(Self {
            terminal,
            bracketed_paste,
        })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        TERMINAL_ACTIVE.store(false, Ordering::Release);
        let _ = self.terminal.show_cursor();
        if self.bracketed_paste {
            let _ = crossterm::execute!(self.terminal.backend_mut(), DisableBracketedPaste);
        }
        let _ = crossterm::execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
        let _ = disable_raw_mode();
    }
}

fn restore_terminal_best_effort() {
    let mut out = io::stdout();
    let _ = crossterm::execute!(out, Show, DisableBracketedPaste, LeaveAlternateScreen);
    let _ = disable_raw_mode();
}

fn run_panic_cleanup_if_active(active: &AtomicBool, cleanup: impl FnOnce()) {
    if active.swap(false, Ordering::AcqRel) {
        cleanup();
    }
}

fn install_panic_hook() {
    PANIC_HOOK_ONCE.call_once(|| {
        let prior = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            run_panic_cleanup_if_active(&TERMINAL_ACTIVE, restore_terminal_best_effort);
            prior(info);
        }));
    });
}

struct ProbeRawModeGuard<F: FnOnce()> {
    enabled: bool,
    disable: Option<F>,
}

fn disable_raw_mode_best_effort() {
    let _ = disable_raw_mode();
}

impl ProbeRawModeGuard<fn()> {
    fn enter() -> Self {
        Self::enter_with(enable_raw_mode, disable_raw_mode_best_effort)
    }
}

impl<F: FnOnce()> ProbeRawModeGuard<F> {
    fn enter_with(enable: impl FnOnce() -> io::Result<()>, disable: F) -> Self {
        Self {
            enabled: enable().is_ok(),
            disable: Some(disable),
        }
    }
}

impl<F: FnOnce()> Drop for ProbeRawModeGuard<F> {
    fn drop(&mut self) {
        if self.enabled
            && let Some(disable) = self.disable.take()
        {
            disable();
        }
    }
}

fn init_picker(protocol: ArtProtocol) -> Picker {
    init_picker_with(protocol, || {
        // Snapshot clean termios via crossterm so stdio probing never leaks !ICANON | !ECHO.
        let _raw = ProbeRawModeGuard::enter();
        Picker::from_query_stdio()
    })
}

fn init_picker_with<F>(protocol: ArtProtocol, query_stdio: F) -> Picker
where
    F: FnOnce() -> std::result::Result<Picker, ratatui_image::errors::Errors>,
{
    if protocol == ArtProtocol::Halfblocks {
        return Picker::halfblocks();
    }
    let mut picker = query_stdio().unwrap_or_else(|_| Picker::halfblocks());
    let forced = match protocol {
        ArtProtocol::Auto => None,
        ArtProtocol::Kitty => Some(ProtocolType::Kitty),
        ArtProtocol::Sixel => Some(ProtocolType::Sixel),
        ArtProtocol::Iterm2 => Some(ProtocolType::Iterm2),
        ArtProtocol::Halfblocks => Some(ProtocolType::Halfblocks),
    };
    if let Some(proto_type) = forced {
        picker.set_protocol_type(proto_type);
    }
    picker
}

fn spawn_input_thread(event_tx: Sender<AppEvent>) -> io::Result<()> {
    thread::Builder::new()
        .name("nullwave-input".into())
        .spawn(move || {
            run_input_reader(crossterm::event::read, &event_tx);
        })?;
    Ok(())
}

fn run_input_reader<F>(mut read_event: F, event_tx: &Sender<AppEvent>)
where
    F: FnMut() -> io::Result<Event>,
{
    loop {
        match read_event() {
            Ok(Event::Key(key)) => {
                if event_tx.send(AppEvent::Key(key)).is_err() {
                    break;
                }
            }
            Ok(Event::Paste(text)) => {
                if event_tx.send(AppEvent::Paste(text)).is_err() {
                    break;
                }
            }
            Ok(Event::Resize(_, _)) => {
                if event_tx.send(AppEvent::Resize).is_err() {
                    break;
                }
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                let _ = event_tx.send(AppEvent::InputClosed(err.to_string()));
                break;
            }
        }
    }
}

fn spawn_bridge<T: Send + 'static>(
    name: &str,
    rx: Receiver<T>,
    tx: Sender<AppEvent>,
    map: fn(T) -> AppEvent,
) -> io::Result<()> {
    thread::Builder::new().name(name.into()).spawn(move || {
        while let Ok(item) = rx.recv() {
            if tx.send(map(item)).is_err() {
                break;
            }
        }
    })?;
    Ok(())
}

fn run_event_loop<B: Backend>(
    terminal: &mut Terminal<B>,
    state: &mut AppState,
    setup: &mut LoopSetup<'_>,
    hook: &mut impl PostRenderHook,
) -> Result<bool, Box<dyn Error>>
where
    B::Error: Error + 'static,
{
    let mut last_frame_at = Instant::now();
    let mut next_step_at: Option<Instant> = None;
    let mut has_connected = false;
    let mut disconnect_toast_shown = false;

    loop {
        let now = Instant::now();
        advance_queue_steps(state, &mut next_step_at, setup.cmd_tx, now);
        let frame_elapsed = now.saturating_duration_since(last_frame_at);
        last_frame_at = now;

        terminal.draw(|frame| {
            render_frame(frame, state, now, setup.force_strip, frame_elapsed, hook);
        })?;

        let wait_now = Instant::now();
        let timeout = effective_wait_timeout(state, next_step_at, wait_now);
        let first = match timeout {
            Some(dur) if dur.is_zero() => match setup.event_rx.try_recv() {
                Ok(ev) => Some(ev),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => return Ok(false),
            },
            Some(dur) => match setup.event_rx.recv_timeout(dur) {
                Ok(ev) => Some(ev),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return Ok(false),
            },
            None => match setup.event_rx.recv() {
                Ok(ev) => Some(ev),
                Err(_) => return Ok(false),
            },
        };

        if let Some(first_ev) = first {
            let batch_now = Instant::now();
            let mut ctx = LoopCtx {
                picker: setup.picker,
                paths: setup.paths,
                cfg: setup.cfg,
                cmd_tx: setup.cmd_tx,
                asset_tx: setup.asset_tx,
                next_step_at: &mut next_step_at,
                has_connected: &mut has_connected,
                disconnect_toast_shown: &mut disconnect_toast_shown,
            };
            match process_app_event(first_ev, state, &mut ctx, batch_now) {
                EventOutcome::Continue => {}
                EventOutcome::Quit { stop_daemon } => return Ok(stop_daemon),
                EventOutcome::InputClosed(reason) => {
                    return Err(io::Error::other(format!("terminal input closed: {reason}")).into());
                }
            }
            for _ in 0..EVENT_BATCH_LIMIT {
                match setup.event_rx.try_recv() {
                    Ok(queued) => match process_app_event(queued, state, &mut ctx, batch_now) {
                        EventOutcome::Continue => {}
                        EventOutcome::Quit { stop_daemon } => return Ok(stop_daemon),
                        EventOutcome::InputClosed(reason) => {
                            return Err(io::Error::other(format!(
                                "terminal input closed: {reason}"
                            ))
                            .into());
                        }
                    },
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return Ok(false),
                }
            }
        }
    }
}

fn render_frame(
    frame: &mut Frame,
    state: &mut AppState,
    now: Instant,
    force_strip: bool,
    elapsed: Duration,
    hook: &mut impl PostRenderHook,
) {
    let area = frame.area();
    state.tick(now);
    views::render_app(frame, state, now, force_strip);
    hook.apply(elapsed, frame.buffer_mut(), area);
}

fn effective_wait_timeout(
    state: &AppState,
    next_step_at: Option<Instant>,
    now: Instant,
) -> Option<Duration> {
    let base = compute_wait_timeout_at(state, now);
    let step_wait = (state.pending_queue_steps > 0)
        .then_some(next_step_at)
        .flatten()
        .map(|due| due.saturating_duration_since(now));
    match (base, step_wait) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn advance_queue_steps(
    state: &mut AppState,
    next_step_at: &mut Option<Instant>,
    cmd_tx: Option<&Sender<SoloistCommand>>,
    now: Instant,
) {
    let Some(due) = *next_step_at else {
        state.pending_queue_steps = 0;
        return;
    };
    if state.pending_queue_steps == 0 {
        *next_step_at = None;
        return;
    }
    if now < due {
        return;
    }
    let Some(tx) = cmd_tx else {
        state.pending_queue_steps = 0;
        *next_step_at = None;
        return;
    };
    if tx.send(SoloistCommand::SkipNext).is_ok() {
        state.pending_queue_steps -= 1;
        *next_step_at = (state.pending_queue_steps > 0).then_some(now + QUEUE_STEP_INTERVAL);
    } else {
        state.pending_queue_steps = 0;
        *next_step_at = None;
    }
}

fn process_app_event(
    ev: AppEvent,
    state: &mut AppState,
    ctx: &mut LoopCtx<'_>,
    now: Instant,
) -> EventOutcome {
    match ev {
        AppEvent::Key(key) => {
            let actions = handle_key(state, key, now);
            return match apply_ui_actions(
                actions,
                state,
                ctx.paths,
                ctx.cmd_tx,
                ctx.next_step_at,
                now,
            ) {
                Some(stop_daemon) => EventOutcome::Quit { stop_daemon },
                None => EventOutcome::Continue,
            };
        }
        AppEvent::Paste(text) => handle_paste(state, &text, now),
        AppEvent::Resize => {}
        AppEvent::InputClosed(reason) => return EventOutcome::InputClosed(reason),
        AppEvent::Ws(WsWorkerEvent::Connected(_)) => {
            *ctx.has_connected = true;
            state.session = SessionState::Connecting;
            if *ctx.disconnect_toast_shown {
                if state
                    .toast
                    .as_ref()
                    .is_some_and(|t| t.text.starts_with("Soloist disconnected:"))
                {
                    state.toast = None;
                }
                *ctx.disconnect_toast_shown = false;
            }
        }
        AppEvent::Ws(WsWorkerEvent::Disconnected(reason)) => {
            state.position.position_ms = state.current_position_ms(now);
            state.position_synced_at = now;
            state.status = PlaybackStatus::Idle;
            state.is_active = false;
            state.session = SessionState::Connecting;
            state.pending_queue_steps = 0;
            *ctx.next_step_at = None;
            if *ctx.has_connected {
                let clean = redact_secret_msg(&reason, ctx.cfg);
                state.set_toast(format!("Soloist disconnected: {clean}"), now);
                *ctx.disconnect_toast_shown = true;
            }
        }
        AppEvent::Ws(WsWorkerEvent::Event(ev)) => {
            if let Some(req) = state.apply_soloist_event(ev, now)
                && let Some(tx) = ctx.asset_tx
            {
                let _ = tx.send(req);
            }
        }
        AppEvent::Asset(mut ready) => {
            let matches_current = state.current_item.as_ref().is_some_and(|item| {
                !item.uri.trim().is_empty() && item.uri.trim() == ready.uri.trim()
            });
            if matches_current {
                let img = std::mem::take(&mut ready.image);
                let proto = ctx.picker.new_resize_protocol(img);
                state.apply_art_ready(ready, Some(proto), now);
            }
        }
    }
    EventOutcome::Continue
}

fn apply_ui_actions(
    actions: Vec<UiAction>,
    state: &mut AppState,
    paths: &AppPaths,
    cmd_tx: Option<&Sender<SoloistCommand>>,
    next_step_at: &mut Option<Instant>,
    now: Instant,
) -> Option<bool> {
    for action in actions {
        match action {
            UiAction::Send(cmd) => {
                if let Some(tx) = cmd_tx {
                    let _ = tx.send(cmd);
                }
            }
            UiAction::StepQueue { count } => {
                if count > 0
                    && let Some(tx) = cmd_tx
                    && tx.send(SoloistCommand::SkipNext).is_ok()
                {
                    state.pending_queue_steps = count - 1;
                    *next_step_at =
                        (state.pending_queue_steps > 0).then_some(now + QUEUE_STEP_INTERVAL);
                } else {
                    state.pending_queue_steps = 0;
                    *next_step_at = None;
                }
            }
            UiAction::SaveCrate(entry) => {
                state.crates.add(entry);
                state.clamp_selection();
                if let Err(err) = state.crates.save(&paths.crates_file) {
                    state.set_toast(format!("Failed to save crates: {err}"), now);
                }
            }
            UiAction::Quit { stop_daemon } => return Some(stop_daemon),
        }
    }
    None
}

pub(crate) fn handle_paste(state: &mut AppState, text: &str, _now: Instant) {
    let cleaned: String = text.chars().filter(|ch| !ch.is_control()).collect();
    if cleaned.is_empty() {
        return;
    }
    match &mut state.modal {
        ModalState::Paste { input, error } => {
            input.push_str(&cleaned);
            *error = None;
        }
        ModalState::Bookmark { tags_input, .. } => {
            tags_input.push_str(&cleaned);
        }
        ModalState::QuickPalette { query, selected } => {
            query.push_str(&cleaned);
            *selected = 0;
        }
        ModalState::None | ModalState::Help | ModalState::QuitConfirm => {}
    }
}

fn redact_secret_msg(msg: &str, cfg: &Config) -> String {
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

fn format_daemon_setup_error(err: &DaemonError, cfg: &Config) -> String {
    match err {
        DaemonError::BinaryMissing => "soloist binary not found in config or PATH".to_owned(),
        DaemonError::ApiKeyMissing => {
            "SOLOIST_API_KEY missing (run `nullwave init` or export SOLOIST_API_KEY)".to_owned()
        }
        DaemonError::Expired(days) => {
            format!("soloist binary expired ({days}d past 90-day build limit)")
        }
        DaemonError::NonLoopbackBind(addr) => {
            format!("non-loopback soloist.ws_addr '{addr}' rejected; use loopback or --ws")
        }
        DaemonError::SpawnFailed(_) | DaemonError::ConnectTimeout(_) | DaemonError::Io(_) => {
            redact_secret_msg(&err.to_string(), cfg)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use image::{DynamicImage, RgbImage};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui_image::picker::{Picker, ProtocolType};

    use crate::assets::AssetReady;
    use crate::assets::palette::Rgb;
    use crate::config::{AppPaths, ArtProtocol, Config};
    use crate::crates_store::{CrateEntry, CratesStore, EntityKind};
    use crate::soloist::client::WsWorkerEvent;
    use crate::soloist::{
        Decorations, EntityEnvelope, IdentityDecorations, PlaybackState, PlaybackStatus,
        SoloistCommand, SoloistEvent,
    };
    use crate::tui::input::UiAction;
    use crate::tui::state::{AppState, ModalState, SessionState};

    static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

    struct ScopedDir(PathBuf);

    impl ScopedDir {
        fn new(label: &str) -> Self {
            let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "nullwave_tui_ut_{label}_{}_{}",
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
                log_file: self.0.join("soloist.log"),
                pid_file: self.0.join("soloist.pid"),
            }
        }
    }

    impl Drop for ScopedDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn adaptive_frame_pacing_blocks_indefinitely_when_paused_and_settled() {
        let now = Instant::now();
        let mut st = AppState::new(&Config::default(), CratesStore::default(), now);
        assert_eq!(compute_wait_timeout(&st), None); // idle/connecting -> 0 wakeups/sec

        let playing = SoloistEvent::from_json(
            r#"{"type":"playback_state","status":"playing","is_active":true}"#,
        )
        .unwrap();
        st.apply_soloist_event(playing, now);
        assert_eq!(compute_wait_timeout(&st), Some(Duration::from_millis(80)));

        st.morph.transition_to(
            Rgb {
                r: 120,
                g: 180,
                b: 200,
            },
            Duration::from_millis(200),
            now,
        );
        assert_eq!(compute_wait_timeout(&st), Some(Duration::from_millis(16)));

        let paused_change =
            SoloistEvent::from_json(r#"{"type":"playback_changed","status":"paused"}"#).unwrap();
        st.apply_soloist_event(paused_change, now + Duration::from_millis(250));
        st.morph.sample(now + Duration::from_millis(250));
        assert_eq!(compute_wait_timeout(&st), None); // settled + paused -> 0 wakeups/sec

        let paused_state = SoloistEvent::from_json(
            r#"{"type":"playback_state","status":"paused","is_active":true}"#,
        )
        .unwrap();
        st.apply_soloist_event(paused_state, now + Duration::from_millis(250));
        // Empty item triggers a 200ms clear_art morph back to DEFAULT_ACCENT; once settled it returns None.
        st.morph.sample(now + Duration::from_millis(500));
        assert_eq!(compute_wait_timeout(&st), None);

        st.start_view_fade(now + Duration::from_millis(300));
        assert_eq!(
            compute_wait_timeout_at(&st, now + Duration::from_millis(300)),
            Some(Duration::from_millis(16))
        );
        st.tick(now + Duration::from_millis(500));
        assert_eq!(
            compute_wait_timeout_at(&st, now + Duration::from_millis(500)),
            None
        );
    }

    #[test]
    fn toast_deadline_wakeup_schedules_once_and_clears_after_tick() {
        let t0 = Instant::now();
        let mut st = AppState::new(&Config::default(), CratesStore::default(), t0);
        assert_eq!(compute_wait_timeout_at(&st, t0), None);

        st.set_toast("Saved to crates", t0);
        let mid = t0 + Duration::from_millis(1200);
        assert_eq!(
            compute_wait_timeout_at(&st, mid),
            Some(Duration::from_millis(1800))
        );

        let after_expiry = t0 + Duration::from_secs(3);
        assert_eq!(
            compute_wait_timeout_at(&st, after_expiry),
            Some(Duration::ZERO)
        );
        st.tick(after_expiry);
        assert!(st.toast.is_none());
        assert_eq!(compute_wait_timeout_at(&st, after_expiry), None);
    }

    #[test]
    fn handle_paste_appends_sanitized_single_line_text_to_modals_only() {
        let now = Instant::now();
        let mut st = AppState::new(&Config::default(), CratesStore::default(), now);

        // Normal mode ignores paste.
        handle_paste(&mut st, "spotify:track:123\n", now);
        assert_eq!(st.modal, ModalState::None);

        // Paste modal strips newlines/control chars and clears prior error.
        st.modal = ModalState::Paste {
            input: "https://".into(),
            error: Some("bad uri".into()),
        };
        handle_paste(&mut st, "open.spotify.com/track/abc\r\n\x1b[A", now);
        assert_eq!(
            st.modal,
            ModalState::Paste {
                input: "https://open.spotify.com/track/abc[A".into(),
                error: None,
            }
        );

        // Bookmark modal strips newlines/tabs/control chars into tags_input.
        st.modal = ModalState::Bookmark {
            kind_context: false,
            tags_input: "chill ".into(),
        };
        handle_paste(&mut st, "ambient\t\nlate-night\r", now);
        assert_eq!(
            st.modal,
            ModalState::Bookmark {
                kind_context: false,
                tags_input: "chill ambientlate-night".into(),
            }
        );

        // QuickPalette appends sanitized query and resets selected index to 0.
        st.modal = ModalState::QuickPalette {
            query: "m".into(),
            selected: 4,
        };
        handle_paste(&mut st, "83\r\n", now);
        assert_eq!(
            st.modal,
            ModalState::QuickPalette {
                query: "m83".into(),
                selected: 0,
            }
        );

        // Help and QuitConfirm ignore paste.
        st.modal = ModalState::Help;
        handle_paste(&mut st, "ignored", now);
        assert_eq!(st.modal, ModalState::Help);

        st.modal = ModalState::QuitConfirm;
        handle_paste(&mut st, "y", now);
        assert_eq!(st.modal, ModalState::QuitConfirm);
    }

    #[test]
    fn ui_actions_step_queue_with_pacing_and_persist_crates() {
        let dir = ScopedDir::new("ui_actions");
        let paths = dir.paths();
        let t0 = Instant::now();
        let mut st = AppState::new(&Config::default(), CratesStore::default(), t0);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let mut next_step_at = None;

        // StepQueue { count: 3 } sends 1 immediate SkipNext and schedules 2 remaining steps.
        let quit = apply_ui_actions(
            vec![UiAction::StepQueue { count: 3 }],
            &mut st,
            &paths,
            Some(&cmd_tx),
            &mut next_step_at,
            t0,
        );
        assert_eq!(quit, None);
        assert_eq!(cmd_rx.try_recv().unwrap(), SoloistCommand::SkipNext);
        assert!(cmd_rx.try_recv().is_err());
        assert_eq!(st.pending_queue_steps, 2);
        assert_eq!(next_step_at, Some(t0 + Duration::from_millis(60)));
        assert_eq!(
            effective_wait_timeout(&st, next_step_at, t0 + Duration::from_millis(55)),
            Some(Duration::from_millis(5))
        );

        // Tick before deadline does not fire early.
        advance_queue_steps(
            &mut st,
            &mut next_step_at,
            Some(&cmd_tx),
            t0 + Duration::from_millis(30),
        );
        assert!(cmd_rx.try_recv().is_err());
        assert_eq!(st.pending_queue_steps, 2);

        // Step 2 fires at +60ms.
        let t1 = t0 + Duration::from_millis(60);
        advance_queue_steps(&mut st, &mut next_step_at, Some(&cmd_tx), t1);
        assert_eq!(cmd_rx.try_recv().unwrap(), SoloistCommand::SkipNext);
        assert_eq!(st.pending_queue_steps, 1);
        assert_eq!(next_step_at, Some(t1 + Duration::from_millis(60)));

        // Step 3 fires at +120ms and clears pending state.
        let t2 = t1 + Duration::from_millis(60);
        advance_queue_steps(&mut st, &mut next_step_at, Some(&cmd_tx), t2);
        assert_eq!(cmd_rx.try_recv().unwrap(), SoloistCommand::SkipNext);
        assert_eq!(st.pending_queue_steps, 0);
        assert_eq!(next_step_at, None);

        // SaveCrate adds entry and persists to crates.toml.
        let entry = CrateEntry {
            name: "Midnight City".into(),
            subtitle: "M83".into(),
            kind: EntityKind::Track,
            uri: "spotify:track:6GyFP1nfCDB8lbD2bG0Hq9".into(),
            tags: vec!["synth".into()],
            added_at: "2026-12-14".into(),
        };
        assert_eq!(
            apply_ui_actions(
                vec![UiAction::SaveCrate(entry)],
                &mut st,
                &paths,
                Some(&cmd_tx),
                &mut next_step_at,
                t2,
            ),
            None
        );
        let reloaded = CratesStore::load(&paths.crates_file).unwrap();
        assert_eq!(reloaded.entries().len(), 1);
        assert_eq!(reloaded.entries()[0].name, "Midnight City");

        // Quit propagates stop_daemon flag.
        assert_eq!(
            apply_ui_actions(
                vec![UiAction::Quit { stop_daemon: true }],
                &mut st,
                &paths,
                Some(&cmd_tx),
                &mut next_step_at,
                t2,
            ),
            Some(true)
        );
    }

    #[test]
    fn post_render_hook_runs_after_render_app_on_test_backend() {
        struct MarkerHook {
            calls: usize,
            last_elapsed: Duration,
            last_area: Rect,
        }

        impl PostRenderHook for MarkerHook {
            fn apply(&mut self, elapsed: Duration, buf: &mut Buffer, area: Rect) {
                self.calls += 1;
                self.last_elapsed = elapsed;
                self.last_area = area;
                if let Some(cell) = buf.cell_mut((area.x, area.y)) {
                    cell.set_symbol("✦");
                }
            }
        }

        let now = Instant::now();
        let mut st = AppState::new(&Config::default(), CratesStore::default(), now);
        st.set_toast("Hello", now);
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut hook = MarkerHook {
            calls: 0,
            last_elapsed: Duration::ZERO,
            last_area: Rect::ZERO,
        };
        let elapsed = Duration::from_millis(16);

        term.draw(|f| {
            render_frame(
                f,
                &mut st,
                now + Duration::from_secs(4),
                false,
                elapsed,
                &mut hook,
            );
        })
        .unwrap();

        assert_eq!(hook.calls, 1);
        assert_eq!(hook.last_elapsed, elapsed);
        assert_eq!(hook.last_area, Rect::new(0, 0, 80, 24));
        assert_eq!(term.backend().buffer()[(0, 0)].symbol(), "✦");
        // render_frame ticked state past toast expiry before drawing.
        assert!(st.toast.is_none());

        let mut noop = NoopPostRenderHook;
        term.draw(|f| render_frame(f, &mut st, now, false, elapsed, &mut noop))
            .unwrap();
    }

    #[test]
    fn init_picker_respects_configured_protocol_and_falls_back_cleanly() {
        let mut probed = false;
        let hb = init_picker_with(ArtProtocol::Halfblocks, || {
            probed = true;
            Ok(Picker::halfblocks())
        });
        assert!(!probed, "Halfblocks must not probe terminal stdio");
        assert_eq!(hb.protocol_type(), ProtocolType::Halfblocks);

        let kitty = init_picker_with(ArtProtocol::Kitty, || Ok(Picker::halfblocks()));
        assert_eq!(kitty.protocol_type(), ProtocolType::Kitty);

        let sixel = init_picker_with(ArtProtocol::Sixel, || {
            Err(ratatui_image::errors::Errors::NoCap)
        });
        assert_eq!(sixel.protocol_type(), ProtocolType::Sixel);

        let iterm2 = init_picker_with(ArtProtocol::Iterm2, || {
            Err(ratatui_image::errors::Errors::NoStdinResponse)
        });
        assert_eq!(iterm2.protocol_type(), ProtocolType::Iterm2);

        let auto_fallback = init_picker_with(ArtProtocol::Auto, || {
            Err(ratatui_image::errors::Errors::NoStdinResponse)
        });
        assert_eq!(auto_fallback.protocol_type(), ProtocolType::Halfblocks);
    }

    #[test]
    fn ws_disconnect_and_stale_asset_events_are_handled_safely() {
        let dir = ScopedDir::new("ws_events");
        let paths = dir.paths();
        let mut cfg = Config::default();
        cfg.soloist.api_key = "secret-token-xyz".into();
        let t0 = Instant::now();
        let mut st = AppState::new(&cfg, CratesStore::default(), t0);
        let picker = Picker::halfblocks();
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (asset_tx, asset_rx) = mpsc::channel();
        let mut next_step_at = Some(t0 + Duration::from_millis(60));
        st.pending_queue_steps = 2;
        let mut has_connected = false;
        let mut disconnect_toast_shown = false;

        // Disconnecting before initial connection sets Connecting without disconnect toast.
        {
            let mut ctx = LoopCtx {
                picker: &picker,
                paths: &paths,
                cfg: &cfg,
                cmd_tx: Some(&cmd_tx),
                asset_tx: Some(&asset_tx),
                next_step_at: &mut next_step_at,
                has_connected: &mut has_connected,
                disconnect_toast_shown: &mut disconnect_toast_shown,
            };
            process_app_event(
                AppEvent::Ws(WsWorkerEvent::Disconnected("initial dial failed".into())),
                &mut st,
                &mut ctx,
                t0,
            );
        }
        assert!(st.toast.is_none());
        assert_eq!(st.pending_queue_steps, 0);
        assert_eq!(next_step_at, None);

        // Connected -> PlaybackState -> Disconnected shows redacted toast and freezes playback.
        let addr = "127.0.0.1:4242".parse().unwrap();
        let playback = SoloistEvent::PlaybackState(PlaybackState {
            status: PlaybackStatus::Playing,
            is_active: true,
            item: Some(EntityEnvelope {
                uri: "spotify:track:current".into(),
                entity_type: "track".into(),
                decorations: Decorations {
                    identity: IdentityDecorations {
                        name: "Song".into(),
                        artists: vec![],
                    },
                    ..Default::default()
                },
            }),
            ..Default::default()
        });

        {
            let mut ctx = LoopCtx {
                picker: &picker,
                paths: &paths,
                cfg: &cfg,
                cmd_tx: Some(&cmd_tx),
                asset_tx: Some(&asset_tx),
                next_step_at: &mut next_step_at,
                has_connected: &mut has_connected,
                disconnect_toast_shown: &mut disconnect_toast_shown,
            };
            process_app_event(
                AppEvent::Ws(WsWorkerEvent::Connected(addr)),
                &mut st,
                &mut ctx,
                t0,
            );
            process_app_event(
                AppEvent::Ws(WsWorkerEvent::Event(playback)),
                &mut st,
                &mut ctx,
                t0,
            );
            assert_eq!(st.session, SessionState::Active);

            // Stale AssetReady for old track must be ignored without installing art.
            let stale_img =
                DynamicImage::ImageRgb8(RgbImage::from_pixel(4, 4, image::Rgb([10, 20, 30])));
            process_app_event(
                AppEvent::Asset(AssetReady {
                    uri: "spotify:track:stale".into(),
                    image: stale_img,
                    accent: Rgb {
                        r: 10,
                        g: 20,
                        b: 30,
                    },
                }),
                &mut st,
                &mut ctx,
                t0,
            );
            assert!(st.art_protocol.is_none());

            // Disconnect after prior connection sets redacted toast and freezes playback.
            process_app_event(
                AppEvent::Ws(WsWorkerEvent::Disconnected(
                    "socket error secret-token-xyz".into(),
                )),
                &mut st,
                &mut ctx,
                t0,
            );
            assert!(!st.is_playing());
            assert_eq!(st.session, SessionState::Connecting);
            let toast_txt = st.toast.as_ref().unwrap().text.clone();
            assert!(toast_txt.contains("Soloist disconnected"));
            assert!(!toast_txt.contains("secret-token-xyz"));

            // Reconnecting clears the disconnect toast.
            process_app_event(
                AppEvent::Ws(WsWorkerEvent::Connected(addr)),
                &mut st,
                &mut ctx,
                t0,
            );
            assert!(st.toast.is_none());
        }
        assert!(asset_rx.try_recv().is_err());
    }

    #[test]
    fn matching_asset_ready_installs_art_and_save_crate_failure_sets_toast() {
        let dir = ScopedDir::new("art_and_crate_err");
        let mut paths = dir.paths();
        // Make crates_file a directory so saving fails reliably across OSes.
        fs::create_dir_all(&paths.crates_file).unwrap();

        let t0 = Instant::now();
        let mut st = AppState::new(&Config::default(), CratesStore::default(), t0);
        let picker = Picker::halfblocks();
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (asset_tx, _asset_rx) = mpsc::channel();
        let mut next_step_at = None;
        let mut has_connected = true;
        let mut disconnect_toast_shown = false;

        let playback = SoloistEvent::PlaybackState(PlaybackState {
            status: PlaybackStatus::Paused,
            is_active: true,
            item: Some(EntityEnvelope {
                uri: "spotify:track:current".into(),
                entity_type: "track".into(),
                decorations: Decorations {
                    identity: IdentityDecorations {
                        name: "Song".into(),
                        artists: vec![],
                    },
                    ..Default::default()
                },
            }),
            ..Default::default()
        });

        let mut ctx = LoopCtx {
            picker: &picker,
            paths: &paths,
            cfg: &Config::default(),
            cmd_tx: Some(&cmd_tx),
            asset_tx: Some(&asset_tx),
            next_step_at: &mut next_step_at,
            has_connected: &mut has_connected,
            disconnect_toast_shown: &mut disconnect_toast_shown,
        };
        process_app_event(
            AppEvent::Ws(WsWorkerEvent::Event(playback)),
            &mut st,
            &mut ctx,
            t0,
        );

        let img = DynamicImage::ImageRgb8(RgbImage::from_pixel(4, 4, image::Rgb([40, 180, 210])));
        process_app_event(
            AppEvent::Asset(AssetReady {
                uri: "spotify:track:current".into(),
                image: img,
                accent: Rgb {
                    r: 40,
                    g: 180,
                    b: 210,
                },
            }),
            &mut st,
            &mut ctx,
            t0,
        );
        assert!(st.art_protocol.is_some());
        assert_eq!(st.art_uri.as_deref(), Some("spotify:track:current"));
        assert!(st.morph.is_active());

        let entry = CrateEntry {
            name: "Song".into(),
            subtitle: String::new(),
            kind: EntityKind::Track,
            uri: "spotify:track:current".into(),
            tags: vec![],
            added_at: "2026-12-14".into(),
        };
        apply_ui_actions(
            vec![UiAction::SaveCrate(entry)],
            &mut st,
            &paths,
            Some(&cmd_tx),
            &mut next_step_at,
            t0,
        );
        assert!(
            st.toast
                .as_ref()
                .is_some_and(|t| t.text.contains("Failed to save crates"))
        );

        // Fix crates_file path so Drop cleans up cleanly (temp dir handles it either way).
        paths.crates_file = dir.paths().crates_file.with_extension("alt");
    }

    #[test]
    fn event_loop_processes_batch_and_exits_on_quit_key() {
        use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};

        struct CountHook(usize);
        impl PostRenderHook for CountHook {
            fn apply(&mut self, _elapsed: Duration, _buf: &mut Buffer, _area: Rect) {
                self.0 += 1;
            }
        }

        let dir = ScopedDir::new("event_loop");
        let paths = dir.paths();
        let cfg = Config::default();
        let picker = Picker::halfblocks();
        let mut st = AppState::new(&cfg, CratesStore::default(), Instant::now());
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (asset_tx, _asset_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();

        ev_tx.send(AppEvent::Resize).unwrap();
        ev_tx
            .send(AppEvent::Key(KeyEvent {
                code: KeyCode::Char(' '),
                modifiers: KeyModifiers::NONE,
                kind: KeyEventKind::Press,
                state: KeyEventState::NONE,
            }))
            .unwrap();
        ev_tx
            .send(AppEvent::Key(KeyEvent {
                code: KeyCode::Char('q'),
                modifiers: KeyModifiers::NONE,
                kind: KeyEventKind::Press,
                state: KeyEventState::NONE,
            }))
            .unwrap();

        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut setup = LoopSetup {
            picker: &picker,
            paths: &paths,
            cfg: &cfg,
            force_strip: false,
            cmd_tx: Some(&cmd_tx),
            asset_tx: Some(&asset_tx),
            event_rx: &ev_rx,
        };
        let mut hook = CountHook(0);

        let stop_daemon = run_event_loop(&mut term, &mut st, &mut setup, &mut hook).unwrap();
        assert!(!stop_daemon);
        assert_eq!(hook.0, 1);
        assert_eq!(
            cmd_rx.try_recv().unwrap(),
            SoloistCommand::Play { uri: None }
        );
    }

    #[test]
    fn non_tty_check_fails_fast_when_stdin_or_stdout_is_not_tty() {
        assert!(run_tui_tty_check(true, true).is_ok());

        for (stdin_tty, stdout_tty) in [(false, true), (true, false), (false, false)] {
            let err = run_tui_tty_check(stdin_tty, stdout_tty).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::Unsupported);
            assert!(err.to_string().contains("TTY"));
        }

        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            let dir = ScopedDir::new("non_tty_run_tui");
            let err = run_tui(Config::default(), dir.paths(), None, None, false).unwrap_err();
            assert!(err.to_string().contains("TTY"));
        }
    }

    #[test]
    fn probe_raw_mode_guard_restores_on_ok_err_and_skips_when_enable_fails() {
        use std::cell::Cell;

        let disabled = Cell::new(0usize);
        {
            let _guard =
                ProbeRawModeGuard::enter_with(|| Ok(()), || disabled.set(disabled.get() + 1));
            assert_eq!(disabled.get(), 0);
        }
        assert_eq!(disabled.get(), 1);

        let disabled_on_err = Cell::new(0usize);
        {
            let _guard = ProbeRawModeGuard::enter_with(
                || Err(io::Error::other("not a tty")),
                || disabled_on_err.set(disabled_on_err.get() + 1),
            );
        }
        assert_eq!(disabled_on_err.get(), 0);
    }

    #[test]
    fn panic_hook_cleanup_runs_only_when_terminal_active_and_clears_flag() {
        let active = AtomicBool::new(false);
        let mut cleanups = 0usize;
        run_panic_cleanup_if_active(&active, || cleanups += 1);
        assert_eq!(cleanups, 0);

        active.store(true, Ordering::Release);
        run_panic_cleanup_if_active(&active, || cleanups += 1);
        assert_eq!(cleanups, 1);
        assert!(!active.load(Ordering::Acquire));

        // Second panic does not re-run restoration.
        run_panic_cleanup_if_active(&active, || cleanups += 1);
        assert_eq!(cleanups, 1);
    }

    #[test]
    fn input_reader_emits_input_closed_on_fatal_error_and_loop_exits_without_hanging() {
        use crossterm::event::{
            Event, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers,
        };
        use std::collections::VecDeque;

        let mut events = VecDeque::from([
            Err(io::Error::new(io::ErrorKind::Interrupted, "EINTR")),
            Ok(Event::Key(KeyEvent {
                code: KeyCode::Char(' '),
                modifiers: KeyModifiers::NONE,
                kind: KeyEventKind::Press,
                state: KeyEventState::NONE,
            })),
            Err(io::Error::new(io::ErrorKind::UnexpectedEof, "stdin closed")),
        ]);
        let (tx, rx) = mpsc::channel();
        // Keep an extra sender clone alive to prove InputClosed exits even if ws-bridge stays open.
        let _keep_alive = tx.clone();

        run_input_reader(|| events.pop_front().expect("unexpected extra read"), &tx);

        let dir = ScopedDir::new("input_closed");
        let paths = dir.paths();
        let cfg = Config::default();
        let picker = Picker::halfblocks();
        let mut st = AppState::new(&cfg, CratesStore::default(), Instant::now());
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (asset_tx, _asset_rx) = mpsc::channel();
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut setup = LoopSetup {
            picker: &picker,
            paths: &paths,
            cfg: &cfg,
            force_strip: false,
            cmd_tx: Some(&cmd_tx),
            asset_tx: Some(&asset_tx),
            event_rx: &rx,
        };
        let mut hook = NoopPostRenderHook;

        let err = run_event_loop(&mut term, &mut st, &mut setup, &mut hook).unwrap_err();
        assert!(err.to_string().contains("stdin closed"));
        assert_eq!(
            cmd_rx.try_recv().unwrap(),
            SoloistCommand::Play { uri: None }
        );
    }
}
