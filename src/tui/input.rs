use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::config::{ThemeMode, ViewMode};
use crate::crates_store::{
    CrateEntry, EntityKind, LiveBookmarkMeta, build_live_crate_entry, parse_spotify_uri,
};
use crate::soloist::SoloistCommand;
use crate::tui::state::{ActivePanel, AppState, ModalState, normalize_bookmark_target};

const MAX_QUEUE_STEP_JUMP: usize = 15;
const SEEK_SMALL_MS: i64 = 5_000;
const SEEK_LARGE_MS: i64 = 30_000;
const VOLUME_STEP: i16 = 5;

/// Side-effect emitted by the pure TUI input state machine for the runner to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiAction {
    Send(SoloistCommand),
    StepQueue { count: usize },
    SaveCrate(CrateEntry),
    Quit { stop_daemon: bool },
}

/// Processes a single terminal key event against [`AppState`], returning commands or lifecycle actions.
pub fn handle_key(state: &mut AppState, key: KeyEvent, now: Instant) -> Vec<UiAction> {
    if key.kind == KeyEventKind::Release {
        return Vec::new();
    }

    let is_ctrl_c = is_ctrl_char(&key, 'c');

    match state.modal {
        ModalState::None => {
            if is_ctrl_c {
                return vec![UiAction::Quit { stop_daemon: false }];
            }
            handle_normal_key(state, key, now)
        }
        _ => {
            if is_ctrl_c || key.code == KeyCode::Esc {
                state.modal = ModalState::None;
                return Vec::new();
            }
            let modal = std::mem::take(&mut state.modal);
            handle_modal_key(state, modal, key, now)
        }
    }
}

fn handle_normal_key(state: &mut AppState, key: KeyEvent, now: Instant) -> Vec<UiAction> {
    if is_disallowed_command_key(&key) {
        return Vec::new();
    }

    match key.code {
        KeyCode::Char(' ') => {
            let cmd = if state.is_playing() {
                SoloistCommand::Pause
            } else {
                SoloistCommand::Play { uri: None }
            };
            vec![UiAction::Send(cmd)]
        }
        KeyCode::Char('n') | KeyCode::Char('>') => {
            vec![UiAction::Send(SoloistCommand::SkipNext)]
        }
        KeyCode::Char('N') | KeyCode::Char('<') => {
            vec![UiAction::Send(SoloistCommand::SkipPrev)]
        }
        KeyCode::Char('h') | KeyCode::Char('[') => vec![seek_by(state, -SEEK_SMALL_MS, now)],
        KeyCode::Char('l') | KeyCode::Char(']') => vec![seek_by(state, SEEK_SMALL_MS, now)],
        KeyCode::Char('H') => vec![seek_by(state, -SEEK_LARGE_MS, now)],
        KeyCode::Char('L') => vec![seek_by(state, SEEK_LARGE_MS, now)],
        KeyCode::Char('-') | KeyCode::Char('_') => vec![adjust_volume(state, -VOLUME_STEP)],
        KeyCode::Char('+') | KeyCode::Char('=') => vec![adjust_volume(state, VOLUME_STEP)],
        KeyCode::Char('s') => vec![UiAction::Send(SoloistCommand::SetShuffle {
            enabled: !state.options.shuffle,
        })],
        KeyCode::Char('r') => vec![UiAction::Send(SoloistCommand::SetRepeat {
            mode: state.options.repeat.next(),
        })],
        KeyCode::Char('v') => {
            state.view = match state.view {
                ViewMode::Signal => ViewMode::Deck,
                ViewMode::Deck => ViewMode::Sleeve,
                ViewMode::Sleeve | ViewMode::Strip => ViewMode::Signal,
            };
            state.start_view_fade(now);
            Vec::new()
        }
        KeyCode::Char('t') => {
            state.theme_mode = match state.theme_mode {
                ThemeMode::Adaptive => ThemeMode::Ansi,
                ThemeMode::Ansi => ThemeMode::Mono,
                ThemeMode::Mono => ThemeMode::Adaptive,
            };
            Vec::new()
        }
        KeyCode::Char('1') => switch_panel(state, ActivePanel::Queue),
        KeyCode::Char('2') => switch_panel(state, ActivePanel::History),
        KeyCode::Char('3') => switch_panel(state, ActivePanel::Crates),
        KeyCode::Tab => {
            let next = match state.panel {
                ActivePanel::Queue => ActivePanel::History,
                ActivePanel::History => ActivePanel::Crates,
                ActivePanel::Crates => ActivePanel::Queue,
            };
            switch_panel(state, next)
        }
        KeyCode::BackTab => {
            let prev = match state.panel {
                ActivePanel::Queue => ActivePanel::Crates,
                ActivePanel::History => ActivePanel::Queue,
                ActivePanel::Crates => ActivePanel::History,
            };
            switch_panel(state, prev)
        }
        KeyCode::Char('j') | KeyCode::Down => {
            let len = state.active_list_len();
            if len == 0 {
                state.selected_index = 0;
            } else {
                state.selected_index = state.selected_index.saturating_add(1).min(len - 1);
            }
            Vec::new()
        }
        KeyCode::Char('k') | KeyCode::Up => {
            state.selected_index = state.selected_index.saturating_sub(1);
            state.clamp_selection();
            Vec::new()
        }
        KeyCode::Enter => match state.panel {
            ActivePanel::Queue => {
                if state.upcoming.is_empty() {
                    return Vec::new();
                }
                let idx = state.selected_index.min(state.upcoming.len() - 1);
                if idx < MAX_QUEUE_STEP_JUMP {
                    vec![UiAction::StepQueue { count: idx + 1 }]
                } else {
                    state.set_toast(
                        "Queue jump limited to 15 tracks — press P to play standalone",
                        now,
                    );
                    Vec::new()
                }
            }
            ActivePanel::History | ActivePanel::Crates => play_selected(state),
        },
        KeyCode::Char('P') => play_selected(state),
        KeyCode::Char('a') => {
            if let Some(uri) = selected_panel_uri(state) {
                queue_track_uri(&uri, state, now)
            } else {
                Vec::new()
            }
        }
        KeyCode::Char('A') => vec![UiAction::Send(SoloistCommand::Activate)],
        KeyCode::Char('D') => vec![UiAction::Send(SoloistCommand::Deactivate)],
        KeyCode::Char('/') => {
            state.modal = ModalState::QuickPalette {
                query: String::new(),
                selected: 0,
            };
            Vec::new()
        }
        KeyCode::Char('b') => {
            let (has_track, has_context) = state.bookmark_targets();
            if !has_track && !has_context {
                state.set_toast("Nothing playing to bookmark", now);
            } else {
                state.modal = ModalState::Bookmark {
                    kind_context: !has_track,
                    tags_input: String::new(),
                };
            }
            Vec::new()
        }
        KeyCode::Char('p') => {
            state.modal = ModalState::Paste {
                input: String::new(),
                error: None,
            };
            Vec::new()
        }
        KeyCode::Char('?') => {
            state.modal = ModalState::Help;
            Vec::new()
        }
        KeyCode::Char('q') => vec![UiAction::Quit { stop_daemon: false }],
        KeyCode::Char('Q') => {
            if state.managed_daemon {
                state.modal = ModalState::QuitConfirm;
            } else {
                state.set_toast("Soloist is externally managed — press q to quit", now);
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}

fn handle_modal_key(
    state: &mut AppState,
    modal: ModalState,
    key: KeyEvent,
    now: Instant,
) -> Vec<UiAction> {
    match modal {
        ModalState::None => Vec::new(),
        ModalState::Help => {
            if is_disallowed_command_key(&key)
                || !matches!(
                    key.code,
                    KeyCode::Char('?') | KeyCode::Char('q') | KeyCode::Enter
                )
            {
                state.modal = ModalState::Help;
            }
            Vec::new()
        }
        ModalState::QuitConfirm => {
            if is_disallowed_command_key(&key) {
                state.modal = ModalState::QuitConfirm;
                return Vec::new();
            }
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter | KeyCode::Char('Q') => {
                    vec![UiAction::Quit { stop_daemon: true }]
                }
                KeyCode::Char('q') => vec![UiAction::Quit { stop_daemon: false }],
                KeyCode::Char('n') | KeyCode::Char('N') => Vec::new(),
                _ => {
                    state.modal = ModalState::QuitConfirm;
                    Vec::new()
                }
            }
        }
        ModalState::Paste {
            mut input,
            mut error,
        } => {
            if is_ctrl_char(&key, 'a') {
                match parse_spotify_uri(&input) {
                    Ok(parsed) if parsed.kind == EntityKind::Track => {
                        state.set_toast("Added to queue", now);
                        return vec![UiAction::Send(SoloistCommand::AddToQueue {
                            uri: parsed.to_string(),
                        })];
                    }
                    Ok(_) => {
                        error = Some("Only tracks can be queued".to_owned());
                    }
                    Err(err) => {
                        error = Some(err.to_string());
                    }
                }
                state.modal = ModalState::Paste { input, error };
                return Vec::new();
            }

            match key.code {
                KeyCode::Enter => match parse_spotify_uri(&input) {
                    Ok(parsed) => {
                        return vec![UiAction::Send(SoloistCommand::Play {
                            uri: Some(parsed.to_string()),
                        })];
                    }
                    Err(err) => {
                        error = Some(err.to_string());
                    }
                },
                KeyCode::Backspace => {
                    input.pop();
                    error = None;
                }
                KeyCode::Char(ch) if is_plain_text_char(&key, ch) => {
                    input.push(ch);
                    error = None;
                }
                _ => {}
            }
            state.modal = ModalState::Paste { input, error };
            Vec::new()
        }
        ModalState::Bookmark {
            mut kind_context,
            mut tags_input,
        } => {
            let (has_track, has_context) = state.bookmark_targets();
            kind_context = normalize_bookmark_target(has_track, has_context, kind_context);

            match key.code {
                KeyCode::Tab | KeyCode::BackTab | KeyCode::Up | KeyCode::Down => {
                    if has_track && has_context {
                        kind_context = !kind_context;
                    }
                }
                KeyCode::Enter => {
                    if let Some(entry) = build_bookmark_entry(state, kind_context, &tags_input) {
                        state.set_toast("Saved to crates", now);
                        return vec![UiAction::SaveCrate(entry)];
                    }
                    state.set_toast("Nothing playing to bookmark", now);
                    return Vec::new();
                }
                KeyCode::Backspace => {
                    tags_input.pop();
                }
                KeyCode::Char(ch) if is_plain_text_char(&key, ch) => {
                    tags_input.push(ch);
                }
                _ => {}
            }
            state.modal = ModalState::Bookmark {
                kind_context,
                tags_input,
            };
            Vec::new()
        }
        ModalState::QuickPalette {
            mut query,
            mut selected,
        } => {
            if key.code == KeyCode::Down || is_ctrl_char(&key, 'n') {
                let len = state.palette_items(&query).len();
                if len == 0 {
                    selected = 0;
                } else {
                    selected = selected.saturating_add(1).min(len - 1);
                }
                state.modal = ModalState::QuickPalette { query, selected };
                return Vec::new();
            }
            if key.code == KeyCode::Up || is_ctrl_char(&key, 'p') {
                let len = state.palette_items(&query).len();
                selected = selected.min(len.saturating_sub(1)).saturating_sub(1);
                state.modal = ModalState::QuickPalette { query, selected };
                return Vec::new();
            }
            if is_ctrl_char(&key, 'a') {
                let items = state.palette_items(&query);
                let actions = if !items.is_empty() {
                    let idx = selected.min(items.len().saturating_sub(1));
                    queue_track_uri(&items[idx].uri, state, now)
                } else if !query.trim().is_empty() {
                    if let Ok(parsed) = parse_spotify_uri(&query) {
                        if parsed.kind == EntityKind::Track {
                            state.set_toast("Added to queue", now);
                            vec![UiAction::Send(SoloistCommand::AddToQueue {
                                uri: parsed.to_string(),
                            })]
                        } else {
                            state.set_toast("Only tracks can be added to queue", now);
                            Vec::new()
                        }
                    } else {
                        state.set_toast("Invalid Spotify URI", now);
                        Vec::new()
                    }
                } else {
                    Vec::new()
                };
                if actions.is_empty() {
                    state.modal = ModalState::QuickPalette { query, selected };
                }
                return actions;
            }

            match key.code {
                KeyCode::Enter => {
                    let items = state.palette_items(&query);
                    if !items.is_empty() {
                        let idx = selected.min(items.len().saturating_sub(1));
                        return vec![UiAction::Send(SoloistCommand::Play {
                            uri: Some(items[idx].uri.clone()),
                        })];
                    }
                    if let Ok(parsed) = parse_spotify_uri(&query) {
                        return vec![UiAction::Send(SoloistCommand::Play {
                            uri: Some(parsed.to_string()),
                        })];
                    }
                }
                KeyCode::Backspace => {
                    query.pop();
                    selected = 0;
                }
                KeyCode::Char(ch) if is_plain_text_char(&key, ch) => {
                    query.push(ch);
                    selected = 0;
                }
                _ => {}
            }
            state.modal = ModalState::QuickPalette { query, selected };
            Vec::new()
        }
    }
}

fn has_disallowed_chord_modifiers(mods: KeyModifiers) -> bool {
    let ctrl_only = mods.contains(KeyModifiers::CONTROL) && !mods.contains(KeyModifiers::ALT);
    let alt_only = mods.contains(KeyModifiers::ALT) && !mods.contains(KeyModifiers::CONTROL);
    ctrl_only || alt_only || mods.contains(KeyModifiers::SUPER)
}

fn is_disallowed_command_key(key: &KeyEvent) -> bool {
    if has_disallowed_chord_modifiers(key.modifiers) {
        return true;
    }
    // Allow Windows AltGr (CONTROL | ALT) only for ASCII punctuation like '[' or ']'.
    let alt_gr = key
        .modifiers
        .contains(KeyModifiers::CONTROL | KeyModifiers::ALT);
    alt_gr && !matches!(key.code, KeyCode::Char(ch) if ch.is_ascii_punctuation())
}

fn is_plain_text_char(key: &KeyEvent, ch: char) -> bool {
    !ch.is_control() && !has_disallowed_chord_modifiers(key.modifiers)
}

fn is_ctrl_char(key: &KeyEvent, target: char) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
        && !key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SUPER)
        && matches!(key.code, KeyCode::Char(ch) if ch.eq_ignore_ascii_case(&target))
}

fn switch_panel(state: &mut AppState, panel: ActivePanel) -> Vec<UiAction> {
    state.panel = panel;
    state.clamp_selection();
    Vec::new()
}

fn selected_panel_uri(state: &AppState) -> Option<String> {
    let raw = match state.panel {
        ActivePanel::Queue => state
            .upcoming
            .get(state.selected_index)
            .map(|e| e.item.uri.as_str()),
        ActivePanel::History => state
            .previous
            .get(state.selected_index)
            .map(|e| e.item.uri.as_str()),
        ActivePanel::Crates => state
            .crates
            .entries()
            .get(state.selected_index)
            .map(|e| e.uri.as_str()),
    }?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(parse_spotify_uri(trimmed).map_or_else(|_| trimmed.to_owned(), |u| u.to_string()))
}

fn play_selected(state: &AppState) -> Vec<UiAction> {
    let Some(uri) = selected_panel_uri(state) else {
        return Vec::new();
    };
    vec![UiAction::Send(SoloistCommand::Play { uri: Some(uri) })]
}

fn queue_track_uri(raw_uri: &str, state: &mut AppState, now: Instant) -> Vec<UiAction> {
    if let Ok(parsed) = parse_spotify_uri(raw_uri)
        && parsed.kind == EntityKind::Track
    {
        state.set_toast("Added to queue", now);
        vec![UiAction::Send(SoloistCommand::AddToQueue {
            uri: parsed.to_string(),
        })]
    } else {
        state.set_toast("Only tracks can be added to queue", now);
        Vec::new()
    }
}

fn seek_by(state: &AppState, delta_ms: i64, now: Instant) -> UiAction {
    let cur = state.current_position_ms(now);
    let target = if delta_ms >= 0 {
        cur.saturating_add(delta_ms as u64)
    } else {
        cur.saturating_sub(delta_ms.unsigned_abs())
    };
    let duration = state.current_item.as_ref().map_or(0, |i| i.duration_ms());
    let position_ms = if duration > 0 {
        target.min(duration)
    } else {
        target
    };
    UiAction::Send(SoloistCommand::Seek { position_ms })
}

fn adjust_volume(state: &AppState, delta: i16) -> UiAction {
    let current = i16::from(state.volume.volume.min(100));
    let volume = (current + delta).clamp(0, 100) as u8;
    UiAction::Send(SoloistCommand::SetVolume { volume })
}

fn parse_tags_input(raw: &str) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    for part in raw.split([',', ' ', '\t']) {
        let clean = part.trim();
        if clean.is_empty() {
            continue;
        }
        if !tags.iter().any(|t| t.eq_ignore_ascii_case(clean)) {
            tags.push(clean.to_owned());
        }
    }
    tags
}

fn build_bookmark_entry(
    state: &AppState,
    kind_context: bool,
    tags_input: &str,
) -> Option<CrateEntry> {
    let raw_uri = if kind_context {
        state
            .context
            .as_ref()
            .map(|c| c.uri.as_str())
            .filter(|u| !u.trim().is_empty())
    } else {
        state
            .current_item
            .as_ref()
            .map(|i| i.uri.as_str())
            .filter(|u| !u.trim().is_empty())
    }?;

    let artists = state
        .current_item
        .as_ref()
        .map(|item| item.artists_display())
        .unwrap_or_default();
    let explicit_name = if kind_context {
        state.context.as_ref().and_then(|c| c.name())
    } else {
        None
    };
    build_live_crate_entry(
        &state.crates,
        LiveBookmarkMeta {
            raw_uri,
            is_context: kind_context,
            explicit_name,
            item_title: state.current_item.as_ref().map(|item| item.title()),
            item_album: state
                .current_item
                .as_ref()
                .and_then(|item| item.album_name()),
            item_artists: &artists,
            tags: parse_tags_input(tags_input),
        },
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, ThemeMode, ViewMode};
    use crate::crates_store::{CrateEntry, CratesStore, EntityKind};
    use crate::soloist::{
        ArtistInfo, Decorations, EntityEnvelope, EntityRef, IdentityDecorations, PlaybackContext,
        PlaybackDecorations, PlaybackOptions, PlaybackState, PlaybackStatus, PositionState,
        QueueEntry, QueueSource, RepeatMode, SoloistEvent, VolumeState,
    };
    use crate::tui::state::{ActivePanel, ModalState};
    use crossterm::event::{KeyCode, KeyEventKind, KeyEventState, KeyModifiers};
    use std::time::Duration;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn ctrl(ch: char) -> KeyEvent {
        KeyEvent {
            code: KeyCode::Char(ch),
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn release(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Release,
            state: KeyEventState::NONE,
        }
    }

    fn make_entry(uri: &str, name: &str, artist: &str, album: Option<&str>) -> EntityEnvelope {
        let parent = album.map(|alb| {
            Box::new(EntityRef {
                entity: EntityEnvelope {
                    decorations: Decorations {
                        identity: IdentityDecorations {
                            name: alb.to_owned(),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                    ..Default::default()
                },
            })
        });
        EntityEnvelope {
            uri: uri.to_owned(),
            entity_type: "track".to_owned(),
            decorations: Decorations {
                identity: IdentityDecorations {
                    name: name.to_owned(),
                    artists: vec![ArtistInfo {
                        name: artist.to_owned(),
                        uri: String::new(),
                    }],
                },
                parent,
                playback: PlaybackDecorations {
                    duration_ms: 180_000,
                },
                ..Default::default()
            },
        }
    }

    #[test]
    fn queue_enter_steps_via_bounded_skip_next_and_p_plays_standalone() {
        let t0 = Instant::now();
        let mut state = AppState::new(&Config::default(), CratesStore::default(), t0);

        state.upcoming = (0..20)
            .map(|i| QueueEntry {
                uid: format!("u{i}"),
                source: QueueSource::Queue,
                item: make_entry(
                    &format!("spotify:track:{i:022}"),
                    &format!("Track {i}"),
                    "Artist",
                    None,
                ),
            })
            .collect();

        assert_eq!(state.panel, ActivePanel::Queue);
        assert_eq!(state.selected_index, 0);

        // Navigate down twice to index 2 and press Enter => StepQueue { count: 3 }.
        handle_key(&mut state, key(KeyCode::Char('j')), t0);
        handle_key(&mut state, key(KeyCode::Down), t0);
        assert_eq!(state.selected_index, 2);
        assert_eq!(
            handle_key(&mut state, key(KeyCode::Enter), t0),
            vec![UiAction::StepQueue { count: 3 }]
        );

        // Move to index 18 (>= 15) => Enter shows toast and emits nothing.
        state.selected_index = 18;
        assert!(handle_key(&mut state, key(KeyCode::Enter), t0).is_empty());
        assert!(
            state
                .toast
                .as_ref()
                .is_some_and(|t| t.text.contains("limited to 15"))
        );

        // Shift+P plays index 18 standalone.
        assert_eq!(
            handle_key(&mut state, key(KeyCode::Char('P')), t0),
            vec![UiAction::Send(SoloistCommand::Play {
                uri: Some(format!("spotify:track:{:022}", 18)),
            })]
        );

        // View cycles Signal -> Deck -> Sleeve -> Signal.
        assert_eq!(state.view, ViewMode::Signal);
        handle_key(&mut state, key(KeyCode::Char('v')), t0);
        assert_eq!(state.view, ViewMode::Deck);
        assert!(state.needs_fast_tick());
        handle_key(&mut state, key(KeyCode::Char('v')), t0);
        assert_eq!(state.view, ViewMode::Sleeve);
        handle_key(&mut state, key(KeyCode::Char('v')), t0);
        assert_eq!(state.view, ViewMode::Signal);

        // Activate / Deactivate device transfer keys.
        assert_eq!(
            handle_key(&mut state, key(KeyCode::Char('A')), t0),
            vec![UiAction::Send(SoloistCommand::Activate)]
        );
        assert_eq!(
            handle_key(&mut state, key(KeyCode::Char('D')), t0),
            vec![UiAction::Send(SoloistCommand::Deactivate)]
        );
    }

    #[test]
    fn modals_paste_bookmark_palette_help_and_quit_confirm_flows() {
        let t0 = Instant::now();
        let mut crates = CratesStore::default();
        crates.add(CrateEntry {
            name: "Late Night".into(),
            subtitle: "M83".into(),
            kind: EntityKind::Album,
            uri: "spotify:album:6R0ynY7ELXiVWq321y0634".into(),
            tags: vec!["ambient".into()],
            added_at: "2026-12-14".into(),
        });

        let mut state = AppState::new(&Config::default(), crates, t0);
        state.managed_daemon = true;
        state.current_item = Some(make_entry(
            "spotify:track:6GyFP1nfCDB8lbD2bG0Hq9",
            "Midnight City",
            "M83",
            Some("Hurry Up, We're Dreaming"),
        ));
        state.context = Some(PlaybackContext {
            uri: "spotify:album:1111111111111111111111".into(),
            kind: "album".into(),
            decorations: Default::default(),
        });

        // KeyEventKind::Release must always be ignored.
        assert!(handle_key(&mut state, release(KeyCode::Char(' ')), t0).is_empty());
        assert!(handle_key(&mut state, release(KeyCode::Char('q')), t0).is_empty());

        // Paste modal: invalid URI sets inline error, typing clears it, Ctrl+A queues track, Enter plays.
        handle_key(&mut state, key(KeyCode::Char('p')), t0);
        assert!(matches!(state.modal, ModalState::Paste { .. }));
        for ch in "not-a-uri".chars() {
            handle_key(&mut state, key(KeyCode::Char(ch)), t0);
        }
        assert!(handle_key(&mut state, key(KeyCode::Enter), t0).is_empty());
        assert!(matches!(
            &state.modal,
            ModalState::Paste { error: Some(_), .. }
        ));
        // Editing clears error.
        handle_key(&mut state, key(KeyCode::Backspace), t0);
        assert!(matches!(
            &state.modal,
            ModalState::Paste { error: None, .. }
        ));
        // Ctrl+C cancels modal without quitting app.
        assert!(handle_key(&mut state, ctrl('c'), t0).is_empty());
        assert_eq!(state.modal, ModalState::None);

        // Paste valid track URL and queue with Ctrl+A.
        handle_key(&mut state, key(KeyCode::Char('p')), t0);
        for ch in "https://open.spotify.com/track/4ziqqoW1o3P5EhNqK6CPb1?si=xyz".chars() {
            handle_key(&mut state, key(KeyCode::Char(ch)), t0);
        }
        assert_eq!(
            handle_key(&mut state, ctrl('a'), t0),
            vec![UiAction::Send(SoloistCommand::AddToQueue {
                uri: "spotify:track:4ziqqoW1o3P5EhNqK6CPb1".to_owned(),
            })]
        );
        assert_eq!(state.modal, ModalState::None);

        // Paste album URL and Ctrl+A rejects queueing non-track.
        handle_key(&mut state, key(KeyCode::Char('p')), t0);
        for ch in "spotify:album:6R0ynY7ELXiVWq321y0634".chars() {
            handle_key(&mut state, key(KeyCode::Char(ch)), t0);
        }
        assert!(handle_key(&mut state, ctrl('a'), t0).is_empty());
        assert!(matches!(
            &state.modal,
            ModalState::Paste {
                error: Some(err),
                ..
            } if err.contains("Only tracks")
        ));
        assert_eq!(
            handle_key(&mut state, key(KeyCode::Enter), t0),
            vec![UiAction::Send(SoloistCommand::Play {
                uri: Some("spotify:album:6R0ynY7ELXiVWq321y0634".to_owned()),
            })]
        );
        assert_eq!(state.modal, ModalState::None);

        // Bookmark modal: defaults to track, toggles to context via Tab, parses tags, emits SaveCrate.
        handle_key(&mut state, key(KeyCode::Char('b')), t0);
        assert_eq!(
            state.modal,
            ModalState::Bookmark {
                kind_context: false,
                tags_input: String::new(),
            }
        );
        handle_key(&mut state, key(KeyCode::Tab), t0);
        assert_eq!(
            state.modal,
            ModalState::Bookmark {
                kind_context: true,
                tags_input: String::new(),
            }
        );
        for ch in "synth, night SYNth".chars() {
            handle_key(&mut state, key(KeyCode::Char(ch)), t0);
        }
        let saved = handle_key(&mut state, key(KeyCode::Enter), t0);
        assert_eq!(state.modal, ModalState::None);
        assert_eq!(saved.len(), 1);
        match &saved[0] {
            UiAction::SaveCrate(entry) => {
                assert_eq!(entry.kind, EntityKind::Album);
                assert_eq!(entry.name, "Hurry Up, We're Dreaming");
                assert_eq!(entry.subtitle, "M83");
                assert_eq!(entry.uri, "spotify:album:1111111111111111111111");
                assert_eq!(entry.tags, vec!["synth".to_string(), "night".to_string()]);
                assert_eq!(entry.added_at.len(), 10);
            }
            other => panic!("expected SaveCrate, got {other:?}"),
        }

        // Playlist context must scope to placeholder name without stealing album title/artist.
        state.context = Some(PlaybackContext {
            uri: "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M".into(),
            kind: "playlist".into(),
            decorations: Default::default(),
        });
        handle_key(&mut state, key(KeyCode::Char('b')), t0);
        handle_key(&mut state, key(KeyCode::Tab), t0);
        let saved_pl = handle_key(&mut state, key(KeyCode::Enter), t0);
        match &saved_pl[0] {
            UiAction::SaveCrate(entry) => {
                assert_eq!(entry.kind, EntityKind::Playlist);
                assert_eq!(entry.name, "playlist:37i9dQZF");
                assert_eq!(entry.subtitle, "");
            }
            other => panic!("expected SaveCrate, got {other:?}"),
        }

        // QuickPalette modal: navigation via Ctrl+N/Ctrl+P, Ctrl+A rejects non-track while keeping modal open,
        // Enter plays selected Crate, and pasted URI queues on Ctrl+A when results are empty.
        state.upcoming.push(QueueEntry {
            uid: "q1".into(),
            source: QueueSource::Queue,
            item: make_entry(
                "spotify:track:7777777777777777777777",
                "Late Track",
                "Artist",
                None,
            ),
        });
        handle_key(&mut state, key(KeyCode::Char('/')), t0);
        assert!(matches!(state.modal, ModalState::QuickPalette { .. }));
        for ch in "late".chars() {
            handle_key(&mut state, key(KeyCode::Char(ch)), t0);
        }
        // Index 0 is album crate; Ctrl+A keeps modal open and shows non-track toast.
        assert!(handle_key(&mut state, ctrl('a'), t0).is_empty());
        assert!(matches!(
            state.modal,
            ModalState::QuickPalette { selected: 0, .. }
        ));
        assert!(
            state
                .toast
                .as_ref()
                .is_some_and(|t| t.text.contains("Only tracks"))
        );
        // Ctrl+N advances to index 1 (track), Ctrl+P returns to index 0 (album), Enter plays album.
        handle_key(&mut state, ctrl('n'), t0);
        assert!(matches!(
            state.modal,
            ModalState::QuickPalette { selected: 1, .. }
        ));
        handle_key(&mut state, ctrl('p'), t0);
        assert!(matches!(
            state.modal,
            ModalState::QuickPalette { selected: 0, .. }
        ));
        assert_eq!(
            handle_key(&mut state, key(KeyCode::Enter), t0),
            vec![UiAction::Send(SoloistCommand::Play {
                uri: Some("spotify:album:6R0ynY7ELXiVWq321y0634".to_owned()),
            })]
        );
        assert_eq!(state.modal, ModalState::None);

        handle_key(&mut state, key(KeyCode::Char('/')), t0);
        for ch in "spotify:track:4ziqqoW1o3P5EhNqK6CPb1".chars() {
            handle_key(&mut state, key(KeyCode::Char(ch)), t0);
        }
        assert_eq!(
            handle_key(&mut state, ctrl('a'), t0),
            vec![UiAction::Send(SoloistCommand::AddToQueue {
                uri: "spotify:track:4ziqqoW1o3P5EhNqK6CPb1".to_owned(),
            })]
        );
        assert_eq!(state.modal, ModalState::None);

        // Pressing 'b' when neither track nor context is active displays informative toast.
        let prev_item = state.current_item.take();
        let prev_ctx = state.context.take();
        handle_key(&mut state, key(KeyCode::Char('b')), t0);
        assert_eq!(state.modal, ModalState::None);
        assert!(
            state
                .toast
                .as_ref()
                .is_some_and(|t| t.text.contains("Nothing playing"))
        );
        state.current_item = prev_item;
        state.context = prev_ctx;

        // Help modal opens on ? and closes on Esc.
        handle_key(&mut state, key(KeyCode::Char('?')), t0);
        assert_eq!(state.modal, ModalState::Help);
        handle_key(&mut state, key(KeyCode::Esc), t0);
        assert_eq!(state.modal, ModalState::None);

        // QuitConfirm modal: Q opens when managed_daemon == true, y confirms stop_daemon: true, q keeps daemon.
        assert!(handle_key(&mut state, key(KeyCode::Char('Q')), t0).is_empty());
        assert_eq!(state.modal, ModalState::QuitConfirm);
        handle_key(&mut state, key(KeyCode::Char('n')), t0);
        assert_eq!(state.modal, ModalState::None);
        handle_key(&mut state, key(KeyCode::Char('Q')), t0);
        assert_eq!(
            handle_key(&mut state, key(KeyCode::Char('q')), t0),
            vec![UiAction::Quit { stop_daemon: false }]
        );
        handle_key(&mut state, key(KeyCode::Char('Q')), t0);
        assert_eq!(
            handle_key(&mut state, key(KeyCode::Char('y')), t0),
            vec![UiAction::Quit { stop_daemon: true }]
        );

        // Externally managed daemon refuses QuitConfirm and sets informative toast.
        state.modal = ModalState::None;
        state.managed_daemon = false;
        assert!(handle_key(&mut state, key(KeyCode::Char('Q')), t0).is_empty());
        assert_eq!(state.modal, ModalState::None);
        assert!(
            state
                .toast
                .as_ref()
                .is_some_and(|t| t.text.contains("externally managed"))
        );
    }

    #[test]
    fn normal_mode_transport_seek_volume_panels_and_options() {
        let t0 = Instant::now();
        let mut crates = CratesStore::default();
        crates.add(CrateEntry {
            name: "Album Crate".into(),
            subtitle: "Artist".into(),
            kind: EntityKind::Album,
            uri: "spotify:album:6R0ynY7ELXiVWq321y0634".into(),
            tags: vec![],
            added_at: "2026-12-14".into(),
        });
        let mut state = AppState::new(&Config::default(), crates, t0);
        state.apply_soloist_event(
            SoloistEvent::PlaybackState(PlaybackState {
                status: PlaybackStatus::Playing,
                is_active: true,
                item: Some(make_entry(
                    "spotify:track:1111111111111111111111",
                    "Song",
                    "Artist",
                    None,
                )),
                position: PositionState {
                    position_ms: 20_000,
                    timestamp_ms: 0,
                    speed: 1.0,
                },
                volume: VolumeState {
                    volume: 98,
                    is_muted: false,
                },
                options: PlaybackOptions {
                    shuffle: false,
                    repeat: RepeatMode::Off,
                    playback_speed: 1.0,
                },
                ..Default::default()
            }),
            t0,
        );

        assert_eq!(
            handle_key(&mut state, key(KeyCode::Char(' ')), t0),
            vec![UiAction::Send(SoloistCommand::Pause)]
        );
        assert_eq!(
            handle_key(
                &mut state,
                key(KeyCode::Char('l')),
                t0 + Duration::from_secs(5)
            ),
            vec![UiAction::Send(SoloistCommand::Seek {
                position_ms: 30_000
            })]
        );
        assert_eq!(
            handle_key(&mut state, key(KeyCode::Char('H')), t0),
            vec![UiAction::Send(SoloistCommand::Seek { position_ms: 0 })]
        );
        assert_eq!(
            handle_key(&mut state, key(KeyCode::Char('+')), t0),
            vec![UiAction::Send(SoloistCommand::SetVolume { volume: 100 })]
        );
        assert_eq!(
            handle_key(&mut state, key(KeyCode::Char('-')), t0),
            vec![UiAction::Send(SoloistCommand::SetVolume { volume: 93 })]
        );
        assert_eq!(
            handle_key(&mut state, key(KeyCode::Char('s')), t0),
            vec![UiAction::Send(SoloistCommand::SetShuffle { enabled: true })]
        );
        assert_eq!(
            handle_key(&mut state, key(KeyCode::Char('r')), t0),
            vec![UiAction::Send(SoloistCommand::SetRepeat {
                mode: RepeatMode::Context
            })]
        );

        // Theme cycling: Adaptive -> Ansi -> Mono -> Adaptive.
        handle_key(&mut state, key(KeyCode::Char('t')), t0);
        assert_eq!(state.theme_mode, ThemeMode::Ansi);
        handle_key(&mut state, key(KeyCode::Char('t')), t0);
        assert_eq!(state.theme_mode, ThemeMode::Mono);
        handle_key(&mut state, key(KeyCode::Char('t')), t0);
        assert_eq!(state.theme_mode, ThemeMode::Adaptive);

        // Switching to Crates (panel 3) with album selected refuses 'a' add-to-queue.
        handle_key(&mut state, key(KeyCode::Char('3')), t0);
        assert_eq!(state.panel, ActivePanel::Crates);
        assert!(handle_key(&mut state, key(KeyCode::Char('a')), t0).is_empty());
        assert!(
            state
                .toast
                .as_ref()
                .is_some_and(|t| t.text.contains("Only tracks"))
        );

        // Tab cycles Crates -> Queue -> History -> Crates.
        handle_key(&mut state, key(KeyCode::Tab), t0);
        assert_eq!(state.panel, ActivePanel::Queue);
        handle_key(&mut state, key(KeyCode::Tab), t0);
        assert_eq!(state.panel, ActivePanel::History);

        // Normal mode Ctrl+C and q emit Quit { stop_daemon: false }.
        assert_eq!(
            handle_key(&mut state, ctrl('c'), t0),
            vec![UiAction::Quit { stop_daemon: false }]
        );
        assert_eq!(
            handle_key(&mut state, key(KeyCode::Char('q')), t0),
            vec![UiAction::Quit { stop_daemon: false }]
        );
    }

    #[test]
    fn quick_palette_clamps_on_queue_shrink_and_altgr_and_bookmark_normalization() {
        let t0 = Instant::now();
        let mut state = AppState::new(&Config::default(), CratesStore::default(), t0);
        state.managed_daemon = true;
        state.current_item = Some(make_entry(
            "spotify:track:6GyFP1nfCDB8lbD2bG0Hq9",
            "Midnight City",
            "M83",
            None,
        ));
        state.position = PositionState {
            position_ms: 20_000,
            timestamp_ms: 0,
            speed: 1.0,
        };
        state.upcoming = (0..5)
            .map(|i| QueueEntry {
                uid: format!("u{i}"),
                source: QueueSource::Queue,
                item: make_entry(
                    &format!("spotify:track:{i:022}"),
                    &format!("Song {i}"),
                    "Artist",
                    None,
                ),
            })
            .collect();

        // 1. QuickPalette with stale out-of-range selected=4 still acts cleanly on Enter/Ctrl+A after shrink.
        state.modal = ModalState::QuickPalette {
            query: String::new(),
            selected: 4,
        };
        let shrunk: Vec<QueueEntry> = state.upcoming.iter().take(2).cloned().collect();
        state.apply_soloist_event(
            SoloistEvent::QueueChanged {
                previous: Vec::new(),
                upcoming: shrunk,
            },
            t0,
        );
        assert_eq!(
            handle_key(&mut state, ctrl('a'), t0),
            vec![UiAction::Send(SoloistCommand::AddToQueue {
                uri: format!("spotify:track:{:022}", 1),
            })]
        );
        assert_eq!(state.modal, ModalState::None);

        // Even if selected was manually out-of-bounds, Enter still selects clamped last item.
        state.modal = ModalState::QuickPalette {
            query: String::new(),
            selected: 99,
        };
        assert_eq!(
            handle_key(&mut state, key(KeyCode::Enter), t0),
            vec![UiAction::Send(SoloistCommand::Play {
                uri: Some(format!("spotify:track:{:022}", 1)),
            })]
        );

        // QuickPalette Ctrl+A with no hits and invalid query sets "Invalid Spotify URI" toast.
        state.modal = ModalState::QuickPalette {
            query: "not-a-spotify-uri".to_owned(),
            selected: 0,
        };
        assert!(handle_key(&mut state, ctrl('a'), t0).is_empty());
        assert!(
            state
                .toast
                .as_ref()
                .is_some_and(|t| t.text == "Invalid Spotify URI")
        );
        state.modal = ModalState::None;

        // 2. Windows AltGr (CONTROL | ALT) works for punctuation in normal mode and modal text,
        //    while AltGr+letter, ctrl-only, alt-only, SUPER, and control chars are rejected.
        let alt_gr = KeyModifiers::CONTROL | KeyModifiers::ALT;
        let alt_gr_key = |ch: char| KeyEvent {
            code: KeyCode::Char(ch),
            modifiers: alt_gr,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        };
        let mod_key = |ch: char, modifiers: KeyModifiers| KeyEvent {
            code: KeyCode::Char(ch),
            modifiers,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        };

        // AltGr+[ seeks -5s in Normal mode; AltGr+q and AltGr+c do NOT quit.
        assert_eq!(
            handle_key(&mut state, alt_gr_key('['), t0),
            vec![UiAction::Send(SoloistCommand::Seek {
                position_ms: 15_000
            })]
        );
        assert!(handle_key(&mut state, alt_gr_key('q'), t0).is_empty());
        assert!(handle_key(&mut state, alt_gr_key('c'), t0).is_empty());
        assert!(handle_key(&mut state, mod_key('q', KeyModifiers::ALT), t0).is_empty());
        assert!(handle_key(&mut state, mod_key('q', KeyModifiers::SUPER), t0).is_empty());

        // Help/QuitConfirm ignore modified chords (Alt+y, Ctrl+y, Super+y, AltGr+q).
        state.modal = ModalState::QuitConfirm;
        assert!(handle_key(&mut state, mod_key('y', KeyModifiers::ALT), t0).is_empty());
        assert_eq!(state.modal, ModalState::QuitConfirm);
        assert!(handle_key(&mut state, mod_key('y', KeyModifiers::CONTROL), t0).is_empty());
        assert!(handle_key(&mut state, mod_key('y', KeyModifiers::SUPER), t0).is_empty());
        assert!(handle_key(&mut state, alt_gr_key('q'), t0).is_empty());
        assert_eq!(state.modal, ModalState::QuitConfirm);
        state.modal = ModalState::None;

        // Modal text accepts AltGr '@' / '[', rejects ctrl_only / alt_only / SUPER / control chars.
        handle_key(&mut state, key(KeyCode::Char('p')), t0);
        handle_key(&mut state, alt_gr_key('@'), t0);
        handle_key(&mut state, alt_gr_key('['), t0);
        handle_key(&mut state, mod_key('x', KeyModifiers::ALT), t0);
        handle_key(&mut state, mod_key('x', KeyModifiers::SUPER), t0);
        handle_key(&mut state, key(KeyCode::Char('\n')), t0);
        handle_key(&mut state, key(KeyCode::Char('\x1b')), t0);
        assert_eq!(
            state.modal,
            ModalState::Paste {
                input: "@[".to_owned(),
                error: None,
            }
        );
        state.modal = ModalState::None;

        // 3. Bookmark stale target normalization: context disappears while modal is open -> saves track.
        state.modal = ModalState::Bookmark {
            kind_context: true,
            tags_input: "focus".to_owned(),
        };
        state.context = None;
        let saved = handle_key(&mut state, key(KeyCode::Enter), t0);
        assert_eq!(state.modal, ModalState::None);
        match &saved[0] {
            UiAction::SaveCrate(entry) => {
                assert_eq!(entry.kind, EntityKind::Track);
                assert_eq!(entry.uri, "spotify:track:6GyFP1nfCDB8lbD2bG0Hq9");
                assert_eq!(entry.name, "Midnight City");
            }
            other => panic!("expected SaveCrate, got {other:?}"),
        }

        // 4. Unbookmarkable track URI (spotify:local:...) with valid context opens Bookmark on context;
        //    both unbookmarkable refuses to open Bookmark and shows toast.
        state.modal = ModalState::None;
        state.toast = None;
        state.current_item = Some(make_entry(
            "spotify:local:Artist:Album:Song:123",
            "Local Track",
            "Artist",
            None,
        ));
        state.context = Some(PlaybackContext {
            uri: "spotify:album:1111111111111111111111".into(),
            kind: "album".into(),
            decorations: Default::default(),
        });
        handle_key(&mut state, key(KeyCode::Char('b')), t0);
        assert_eq!(
            state.modal,
            ModalState::Bookmark {
                kind_context: true,
                tags_input: String::new(),
            }
        );

        state.modal = ModalState::None;
        state.context = Some(PlaybackContext {
            uri: String::new(),
            kind: "playlist".into(),
            decorations: Default::default(),
        });
        handle_key(&mut state, key(KeyCode::Char('b')), t0);
        assert_eq!(state.modal, ModalState::None);
        assert!(
            state
                .toast
                .as_ref()
                .is_some_and(|t| t.text.contains("Nothing playing"))
        );
    }
}
