use std::collections::HashSet;
use std::time::{Duration, Instant};

use ratatui_image::protocol::StatefulProtocol;

use crate::assets::palette::{ColorMorph, DEFAULT_ACCENT};
use crate::assets::{AssetReady, AssetRequest};
use crate::config::{Config, ThemeMode, ViewMode};
use crate::crates_store::{CratesStore, parse_spotify_uri};
use crate::soloist::{
    EntityEnvelope, PlaybackContext, PlaybackOptions, PlaybackStatus, PositionState, QueueEntry,
    SoloistEvent, VolumeState,
};

const ART_MORPH_DURATION: Duration = Duration::from_millis(200);
const TOAST_DURATION: Duration = Duration::from_secs(3);
const VIEW_FADE_DURATION: Duration = Duration::from_millis(160);

/// Soloist connection and playback lifecycle state for the TUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionState {
    Connecting,
    Unpaired,
    PairedIdle,
    Active,
    SetupNeeded(String),
}

/// Interactive list panel currently focused in Deck or Sleeve view.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ActivePanel {
    #[default]
    Queue,
    History,
    Crates,
}

/// Active overlay modal blocking normal-mode keybindings.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum ModalState {
    #[default]
    None,
    QuickPalette {
        query: String,
        selected: usize,
    },
    Bookmark {
        kind_context: bool,
        tags_input: String,
    },
    Paste {
        input: String,
        error: Option<String>,
    },
    Help,
    QuitConfirm,
}

/// Ephemeral status notification displayed by the TUI chrome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastMessage {
    pub text: String,
    pub expires_at: Instant,
}

/// Unified search hit across Crates, Queue, and History for Quick Palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteItem {
    pub title: String,
    pub subtitle: String,
    pub kind: &'static str,
    pub uri: String,
}

/// Complete mutable TUI state driven by Soloist events, art completions, and key input.
pub struct AppState {
    pub view: ViewMode,
    pub theme_mode: ThemeMode,
    pub transparent: bool,
    pub device_name: String,
    pub persist_daemon: bool,
    pub managed_daemon: bool,
    pub session: SessionState,
    pub status: PlaybackStatus,
    pub is_active: bool,
    pub current_item: Option<EntityEnvelope>,
    pub context: Option<PlaybackContext>,
    pub position: PositionState,
    pub position_synced_at: Instant,
    pub volume: VolumeState,
    pub options: PlaybackOptions,
    pub available_actions: Vec<String>,
    pub previous: Vec<QueueEntry>,
    pub upcoming: Vec<QueueEntry>,
    pub panel: ActivePanel,
    pub selected_index: usize,
    pub crates: CratesStore,
    pub morph: ColorMorph,
    pub art_protocol: Option<StatefulProtocol>,
    pub art_uri: Option<String>,
    pub expiry_warning: Option<String>,
    pub toast: Option<ToastMessage>,
    pub modal: ModalState,
    pub pending_queue_steps: usize,
    pub started_at: Instant,
    pub view_fade_active: bool,
    view_fade_until: Option<Instant>,
}

impl AppState {
    /// Initializes TUI state from loaded config, local crates, and initial timestamp.
    pub fn new(cfg: &Config, crates: CratesStore, now: Instant) -> Self {
        Self {
            view: cfg.ui.default_view,
            theme_mode: cfg.ui.theme,
            transparent: cfg.ui.transparent,
            device_name: cfg.soloist.device_name.clone(),
            persist_daemon: cfg.soloist.persist_daemon,
            managed_daemon: false,
            session: SessionState::Connecting,
            status: PlaybackStatus::Idle,
            is_active: false,
            current_item: None,
            context: None,
            position: PositionState::default(),
            position_synced_at: now,
            volume: VolumeState::default(),
            options: PlaybackOptions::default(),
            available_actions: Vec::new(),
            previous: Vec::new(),
            upcoming: Vec::new(),
            panel: ActivePanel::Queue,
            selected_index: 0,
            crates,
            morph: ColorMorph::new(DEFAULT_ACCENT),
            art_protocol: None,
            art_uri: None,
            expiry_warning: None,
            toast: None,
            modal: ModalState::None,
            pending_queue_steps: 0,
            started_at: now,
            view_fade_active: false,
            view_fade_until: None,
        }
    }

    /// Starts the brief view-switch transition indicator used to drive fast ticks.
    pub fn start_view_fade(&mut self, now: Instant) {
        self.view_fade_active = true;
        self.view_fade_until = Some(now + VIEW_FADE_DURATION);
    }

    /// Interpolates elapsed playback position in milliseconds clamped to track duration.
    pub fn current_position_ms(&self, now: Instant) -> u64 {
        let base = self.position.position_ms;
        let raw = if self.status == PlaybackStatus::Playing {
            let elapsed_ms = now
                .saturating_duration_since(self.position_synced_at)
                .as_secs_f64()
                * 1000.0;
            let speed = if self.position.speed.is_finite() && self.position.speed >= 0.0 {
                self.position.speed
            } else {
                1.0
            };
            let advance = (elapsed_ms * speed).round();
            let advance_u64 = if advance.is_finite() && advance >= 0.0 {
                advance as u64
            } else {
                0
            };
            base.saturating_add(advance_u64)
        } else {
            base
        };

        let duration = self.current_item.as_ref().map_or(0, |i| i.duration_ms());
        if duration > 0 { raw.min(duration) } else { raw }
    }

    /// Applies an inbound Soloist event and returns an [`AssetRequest`] when artwork must be fetched.
    pub fn apply_soloist_event(&mut self, ev: SoloistEvent, now: Instant) -> Option<AssetRequest> {
        match ev {
            SoloistEvent::AuthState {
                logged_in,
                is_active,
                device_name,
            } => {
                if let Some(name) = device_name.filter(|s| !s.trim().is_empty()) {
                    self.device_name = name;
                }
                if !logged_in {
                    self.session = SessionState::Unpaired;
                    self.status = PlaybackStatus::Idle;
                    self.is_active = false;
                    self.current_item = None;
                    self.context = None;
                    self.position = PositionState::default();
                    self.position_synced_at = now;
                    self.available_actions.clear();
                    self.previous.clear();
                    self.upcoming.clear();
                    self.pending_queue_steps = 0;
                    self.clamp_selection();
                    self.clamp_quick_palette();
                    self.normalize_bookmark_modal();
                    self.clear_art(now);
                } else {
                    if let Some(active) = is_active {
                        self.is_active = active;
                    }
                    if matches!(
                        self.session,
                        SessionState::Connecting
                            | SessionState::Unpaired
                            | SessionState::SetupNeeded(_)
                    ) {
                        self.session = if self.is_active {
                            SessionState::Active
                        } else {
                            SessionState::PairedIdle
                        };
                    }
                }
                None
            }
            SoloistEvent::PlaybackState(st) => {
                if self.session == SessionState::Unpaired && !st.is_active && st.item.is_none() {
                    return None;
                }
                if self.session == SessionState::Unpaired {
                    self.session = SessionState::PairedIdle;
                }
                let prev_uri = self.current_uri_owned();
                let prev_cover = self.current_cover_owned();
                self.status = st.status;
                self.is_active = st.is_active;
                self.current_item = st.item;
                self.context = st.context;
                self.position = st.position;
                self.position_synced_at = now;
                self.volume = st.volume;
                self.options = st.options;
                self.available_actions = st.available_actions;
                self.freeze_inactive_playback(now);
                self.refresh_session_from_playback();
                self.normalize_bookmark_modal();
                self.refresh_art_after_item_change(prev_uri.as_deref(), prev_cover.as_deref(), now)
            }
            SoloistEvent::TrackChanged { item } => {
                if self.session == SessionState::Unpaired {
                    return None;
                }
                let prev_uri = self.current_uri_owned();
                let prev_cover = self.current_cover_owned();
                if item.is_some() {
                    self.is_active = true;
                    let speed = if self.position.speed > 0.01 {
                        self.position.speed
                    } else if self.status == PlaybackStatus::Playing {
                        if self.options.playback_speed > 0.01 {
                            self.options.playback_speed
                        } else {
                            1.0
                        }
                    } else {
                        0.0
                    };
                    self.position = PositionState {
                        position_ms: 0,
                        timestamp_ms: 0,
                        speed,
                    };
                } else {
                    self.position.position_ms = self.current_position_ms(now);
                    self.status = PlaybackStatus::Idle;
                    self.is_active = false;
                }
                self.current_item = item;
                self.position_synced_at = now;
                self.refresh_session_from_playback();
                self.normalize_bookmark_modal();
                self.refresh_art_after_item_change(prev_uri.as_deref(), prev_cover.as_deref(), now)
            }
            SoloistEvent::PlaybackChanged { status, position } => {
                if self.session == SessionState::Unpaired {
                    return None;
                }
                if let Some(pos) = position {
                    self.position = pos;
                    self.position_synced_at = now;
                } else {
                    // Freeze interpolated offset before toggling Playing -> Paused.
                    self.position.position_ms = self.current_position_ms(now);
                    self.position_synced_at = now;
                    if status == PlaybackStatus::Playing && self.position.speed <= 0.01 {
                        self.position.speed = if self.options.playback_speed > 0.01 {
                            self.options.playback_speed
                        } else {
                            1.0
                        };
                    } else if matches!(status, PlaybackStatus::Paused | PlaybackStatus::Idle) {
                        self.position.speed = 0.0;
                    }
                }
                if status == PlaybackStatus::Playing {
                    self.is_active = true;
                }
                self.status = status;
                self.refresh_session_from_playback();
                None
            }
            SoloistEvent::PositionSync(pos) => {
                if self.session == SessionState::Unpaired {
                    return None;
                }
                self.position = pos;
                self.position_synced_at = now;
                None
            }
            SoloistEvent::DeviceChanged {
                is_active,
                volume,
                device_name,
            } => {
                if let Some(name) = device_name.filter(|s| !s.trim().is_empty()) {
                    self.device_name = name;
                }
                if self.session == SessionState::Unpaired {
                    return None;
                }
                self.is_active = is_active;
                if let Some(vol) = volume {
                    self.volume = vol;
                }
                self.freeze_inactive_playback(now);
                self.refresh_session_from_playback();
                None
            }
            SoloistEvent::ContextChanged { context } => {
                if self.session == SessionState::Unpaired {
                    return None;
                }
                self.context = context;
                self.normalize_bookmark_modal();
                None
            }
            SoloistEvent::VolumeChanged(vol) => {
                if self.session == SessionState::Unpaired {
                    return None;
                }
                self.volume = vol;
                None
            }
            SoloistEvent::OptionsChanged(opts) => {
                if self.session == SessionState::Unpaired {
                    return None;
                }
                self.options = opts;
                None
            }
            SoloistEvent::QueueChanged { previous, upcoming } => {
                if self.session == SessionState::Unpaired {
                    return None;
                }
                self.previous = previous;
                self.upcoming = upcoming;
                self.clamp_selection();
                self.clamp_quick_palette();
                None
            }
            SoloistEvent::Error { message } => {
                if !message.trim().is_empty() {
                    self.set_toast(format!("Soloist: {message}"), now);
                }
                None
            }
            SoloistEvent::CommandResult { .. } | SoloistEvent::Unknown { .. } => None,
        }
    }

    /// Installs decoded album artwork and kicks off a 200 ms accent transition if still current.
    pub fn apply_art_ready(
        &mut self,
        art: AssetReady,
        protocol: Option<StatefulProtocol>,
        now: Instant,
    ) -> bool {
        let matches_current = self
            .current_item
            .as_ref()
            .is_some_and(|item| !item.uri.trim().is_empty() && item.uri.trim() == art.uri.trim());
        if !matches_current {
            return false;
        }
        self.art_protocol = protocol;
        self.art_uri = Some(art.uri);
        self.morph
            .transition_to(art.accent, ART_MORPH_DURATION, now);
        true
    }

    /// Returns `true` when active animations or stepped queue skips need high-cadence ticks.
    pub fn needs_fast_tick(&self) -> bool {
        self.morph.is_active() || self.pending_queue_steps > 0 || self.view_fade_active
    }

    /// Returns the earliest deadline for expiring an active toast or view-switch fade.
    pub fn next_wake_deadline(&self) -> Option<Instant> {
        let toast_at = self.toast.as_ref().map(|t| t.expires_at);
        let fade_at = self
            .view_fade_active
            .then_some(self.view_fade_until)
            .flatten();
        match (toast_at, fade_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// Advances active color morphing and expires completed toasts or view fades.
    pub fn tick(&mut self, now: Instant) {
        self.morph.sample(now);
        if self.toast.as_ref().is_some_and(|t| now >= t.expires_at) {
            self.toast = None;
        }
        if self.view_fade_active && self.view_fade_until.is_some_and(|until| now >= until) {
            self.view_fade_active = false;
            self.view_fade_until = None;
        }
    }

    /// Returns `true` when Soloist reports active playing status.
    pub fn is_playing(&self) -> bool {
        self.status == PlaybackStatus::Playing
    }

    /// Displays an ephemeral status toast for a short duration.
    pub fn set_toast(&mut self, msg: impl Into<String>, now: Instant) {
        self.toast = Some(ToastMessage {
            text: msg.into(),
            expires_at: now + TOAST_DURATION,
        });
    }

    /// Returns the number of rows in the currently focused panel.
    pub fn active_list_len(&self) -> usize {
        match self.panel {
            ActivePanel::Queue => self.upcoming.len(),
            ActivePanel::History => self.previous.len(),
            ActivePanel::Crates => self.crates.entries().len(),
        }
    }

    /// Clamps `selected_index` within the bounds of the focused panel.
    pub fn clamp_selection(&mut self) {
        let len = self.active_list_len();
        if len == 0 {
            self.selected_index = 0;
        } else if self.selected_index >= len {
            self.selected_index = len - 1;
        }
    }

    /// Returns `(has_bookmarkable_track, has_bookmarkable_context)` gated on `parse_spotify_uri`.
    pub(crate) fn bookmark_targets(&self) -> (bool, bool) {
        let has_track = self
            .current_item
            .as_ref()
            .is_some_and(|i| parse_spotify_uri(&i.uri).is_ok());
        let has_context = self
            .context
            .as_ref()
            .is_some_and(|c| parse_spotify_uri(&c.uri).is_ok());
        (has_track, has_context)
    }

    /// Normalizes `ModalState::Bookmark` target selection against live playback targets.
    pub(crate) fn normalize_bookmark_modal(&mut self) {
        let (has_track, has_context) = self.bookmark_targets();
        if let ModalState::Bookmark { kind_context, .. } = &mut self.modal {
            *kind_context = normalize_bookmark_target(has_track, has_context, *kind_context);
        }
    }

    /// Searches Crates, Queue, and History without duplicate URIs.
    pub fn palette_items(&self, query: &str) -> Vec<PaletteItem> {
        let trimmed = query.trim();
        let mut seen = HashSet::new();
        let mut out = Vec::new();

        for idx in self.crates.search(trimmed, None) {
            let entry = &self.crates.entries()[idx];
            let Some(key) = canonical_uri_key(&entry.uri) else {
                continue;
            };
            if seen.insert(key.clone()) {
                let subtitle = if entry.subtitle.is_empty() {
                    entry.kind.to_string()
                } else {
                    entry.subtitle.clone()
                };
                out.push(PaletteItem {
                    title: entry.name.clone(),
                    subtitle,
                    kind: "crate",
                    uri: key,
                });
            }
        }

        let needle: Vec<char> = trimmed.chars().flat_map(char::to_lowercase).collect();
        let mut stream_hits: Vec<(i64, usize, PaletteItem)> = Vec::new();
        let stream_entries = self
            .upcoming
            .iter()
            .map(|e| ("queue", e))
            .chain(self.previous.iter().map(|e| ("history", e)));

        for (seq, (kind, entry)) in stream_entries.enumerate() {
            let Some(key) = canonical_uri_key(&entry.item.uri) else {
                continue;
            };
            if !seen.insert(key.clone()) {
                continue;
            }
            let title = item_display_title(&entry.item);
            let subtitle = entry.item.artists_display();
            let score = if needle.is_empty() {
                0
            } else if let Some(s) = score_stream_item(&needle, &title, &subtitle, &key) {
                s
            } else {
                continue;
            };
            stream_hits.push((
                score,
                seq,
                PaletteItem {
                    title,
                    subtitle,
                    kind,
                    uri: key,
                },
            ));
        }

        if !needle.is_empty() {
            stream_hits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        }
        out.extend(stream_hits.into_iter().map(|(_, _, item)| item));
        out
    }

    fn current_uri_owned(&self) -> Option<String> {
        self.current_item.as_ref().map(|i| i.uri.trim().to_owned())
    }

    fn current_cover_owned(&self) -> Option<String> {
        self.current_item
            .as_ref()
            .and_then(|i| i.best_cover_url().map(str::to_owned))
    }

    fn freeze_inactive_playback(&mut self, now: Instant) {
        if !self.is_active && self.status == PlaybackStatus::Playing {
            self.position.position_ms = self.current_position_ms(now);
            self.position_synced_at = now;
            self.status = if self.current_item.is_some() {
                PlaybackStatus::Paused
            } else {
                PlaybackStatus::Idle
            };
        }
    }

    fn refresh_session_from_playback(&mut self) {
        if matches!(
            self.session,
            SessionState::Unpaired | SessionState::SetupNeeded(_)
        ) {
            return;
        }
        self.session = if self.is_active {
            SessionState::Active
        } else {
            SessionState::PairedIdle
        };
    }

    fn clear_art(&mut self, now: Instant) {
        self.art_protocol = None;
        self.art_uri = None;
        self.morph
            .transition_to(DEFAULT_ACCENT, ART_MORPH_DURATION, now);
    }

    fn clamp_quick_palette(&mut self) {
        let len = if let ModalState::QuickPalette { query, .. } = &self.modal {
            self.palette_items(query).len()
        } else {
            return;
        };
        if let ModalState::QuickPalette { selected, .. } = &mut self.modal {
            *selected = (*selected).min(len.saturating_sub(1));
        }
    }

    fn refresh_art_after_item_change(
        &mut self,
        prev_uri: Option<&str>,
        prev_cover: Option<&str>,
        now: Instant,
    ) -> Option<AssetRequest> {
        let Some(item) = self.current_item.as_ref() else {
            self.clear_art(now);
            return None;
        };
        let new_uri = item.uri.trim();
        let new_cover = item.best_cover_url();
        let track_changed = prev_uri != Some(new_uri);
        let cover_changed = prev_cover != new_cover;

        if !track_changed && !cover_changed {
            return None;
        }
        if !cover_changed && self.art_protocol.is_some() && new_cover.is_some() {
            // Same album cover across track boundary: preserve protocol without flicker.
            if !new_uri.is_empty() {
                self.art_uri = Some(new_uri.to_owned());
            }
            return None;
        }

        self.art_protocol = None;
        self.art_uri = None;
        if new_uri.is_empty() {
            self.morph
                .transition_to(DEFAULT_ACCENT, ART_MORPH_DURATION, now);
            return None;
        }
        let Some(cover_url) = new_cover else {
            self.morph
                .transition_to(DEFAULT_ACCENT, ART_MORPH_DURATION, now);
            return None;
        };
        Some(AssetRequest {
            uri: new_uri.to_owned(),
            cover_url: cover_url.to_owned(),
        })
    }
}

pub(crate) fn normalize_bookmark_target(
    has_track: bool,
    has_context: bool,
    kind_context: bool,
) -> bool {
    if !has_context && has_track {
        false
    } else if !has_track && has_context {
        true
    } else {
        kind_context
    }
}

fn canonical_uri_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(
        parse_spotify_uri(trimmed).map_or_else(|_| trimmed.to_owned(), |parsed| parsed.to_string()),
    )
}

fn item_display_title(item: &EntityEnvelope) -> String {
    let title = item.title();
    if !title.is_empty() {
        return title.to_owned();
    }
    let trimmed = item.uri.trim();
    parse_spotify_uri(trimmed).map_or_else(|_| trimmed.to_owned(), |u| u.placeholder_name())
}

fn score_stream_item(needle: &[char], title: &str, subtitle: &str, uri: &str) -> Option<i64> {
    let mut best: Option<i64> = None;
    let mut consider = |field: &str, bonus: i64| {
        if let Some(score) = match_field_score(needle, field) {
            let total = score + bonus;
            best = Some(best.map_or(total, |prev| prev.max(total)));
        }
    };
    consider(title, 100);
    if !subtitle.is_empty() {
        consider(subtitle, 50);
        consider(&format!("{title} {subtitle}"), 0);
        consider(&format!("{subtitle} {title}"), 0);
    }
    consider(uri, 10);
    best
}

fn match_field_score(needle: &[char], field: &str) -> Option<i64> {
    let hay: Vec<char> = field.chars().flat_map(char::to_lowercase).collect();
    if needle.is_empty() || needle.len() > hay.len() {
        return None;
    }
    let mut matched = 0;
    for &ch in &hay {
        if ch == needle[matched] {
            matched += 1;
            if matched == needle.len() {
                break;
            }
        }
    }
    if matched < needle.len() {
        return None;
    }
    if hay == needle {
        Some(1000)
    } else if hay.starts_with(needle) {
        Some(500)
    } else if hay.windows(needle.len()).any(|w| w == needle) {
        Some(300)
    } else {
        Some(100)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assets::palette::Rgb;
    use crate::crates_store::{CrateEntry, EntityKind};
    use crate::soloist::{
        ArtistInfo, CoverImage, Decorations, IdentityDecorations, PlaybackDecorations,
        PlaybackState, QueueSource, VisualIdentity,
    };
    use image::{DynamicImage, RgbImage};
    use ratatui_image::picker::Picker;

    fn make_track(
        uri: &str,
        title: &str,
        artist: &str,
        cover_url: &str,
        duration_ms: u64,
    ) -> EntityEnvelope {
        let cover = if cover_url.is_empty() {
            Vec::new()
        } else {
            vec![CoverImage {
                url: cover_url.to_owned(),
                size: "default".to_owned(),
            }]
        };
        EntityEnvelope {
            uri: uri.to_owned(),
            entity_type: "track".to_owned(),
            decorations: Decorations {
                identity: IdentityDecorations {
                    name: title.to_owned(),
                    artists: vec![ArtistInfo {
                        name: artist.to_owned(),
                        uri: String::new(),
                    }],
                },
                visual_identity: VisualIdentity { cover },
                playback: PlaybackDecorations { duration_ms },
                ..Default::default()
            },
        }
    }

    fn make_asset_ready(uri: &str, rgb: [u8; 3]) -> (AssetReady, StatefulProtocol) {
        let image = DynamicImage::ImageRgb8(RgbImage::from_pixel(8, 8, image::Rgb(rgb)));
        let proto = Picker::halfblocks().new_resize_protocol(image.clone());
        let ready = AssetReady {
            uri: uri.to_owned(),
            image,
            accent: Rgb {
                r: rgb[0],
                g: rgb[1],
                b: rgb[2],
            },
        };
        (ready, proto)
    }

    #[test]
    fn drops_stale_art_ready_for_previous_track() {
        let t0 = Instant::now();
        let mut state = AppState::new(&Config::default(), CratesStore::default(), t0);

        let track_a = make_track(
            "spotify:track:1111111111111111111111",
            "Track A",
            "Artist A",
            "https://cdn.example/a.jpg",
            180_000,
        );
        let req_a = state.apply_soloist_event(
            SoloistEvent::TrackChanged {
                item: Some(track_a.clone()),
            },
            t0,
        );
        assert_eq!(
            req_a,
            Some(AssetRequest {
                uri: "spotify:track:1111111111111111111111".to_owned(),
                cover_url: "https://cdn.example/a.jpg".to_owned(),
            })
        );
        // Repeating the identical track/cover state must not emit redundant AssetRequest.
        assert_eq!(
            state.apply_soloist_event(
                SoloistEvent::PlaybackState(PlaybackState {
                    status: PlaybackStatus::Playing,
                    is_active: true,
                    item: Some(track_a),
                    ..Default::default()
                }),
                t0,
            ),
            None
        );

        let (ready_a, proto_a) =
            make_asset_ready("spotify:track:1111111111111111111111", [200, 60, 40]);
        assert!(state.apply_art_ready(ready_a, Some(proto_a), t0 + Duration::from_millis(10)));
        assert!(state.art_protocol.is_some());

        // Track changes to B before a late AssetReady for A arrives.
        let track_b = make_track(
            "spotify:track:2222222222222222222222",
            "Track B",
            "Artist B",
            "https://cdn.example/b.jpg",
            200_000,
        );
        let t1 = t0 + Duration::from_millis(50);
        let req_b = state.apply_soloist_event(
            SoloistEvent::TrackChanged {
                item: Some(track_b),
            },
            t1,
        );
        assert_eq!(
            req_b,
            Some(AssetRequest {
                uri: "spotify:track:2222222222222222222222".to_owned(),
                cover_url: "https://cdn.example/b.jpg".to_owned(),
            })
        );
        assert!(
            state.art_protocol.is_none(),
            "stale art must be cleared on cover change"
        );
        assert!(state.art_uri.is_none());

        // Late completion for Track A must be rejected and leave Track B art empty.
        let (stale_a, stale_proto) =
            make_asset_ready("spotify:track:1111111111111111111111", [40, 220, 90]);
        assert!(!state.apply_art_ready(stale_a, Some(stale_proto), t1 + Duration::from_millis(5)));
        assert!(state.art_protocol.is_none());
        assert!(state.art_uri.is_none());

        // Completion for Track B is accepted and triggers a 200ms accent morph.
        let (ready_b, proto_b) =
            make_asset_ready("spotify:track:2222222222222222222222", [50, 140, 220]);
        let t2 = t1 + Duration::from_millis(20);
        assert!(state.apply_art_ready(ready_b, Some(proto_b), t2));
        assert!(state.art_protocol.is_some());
        assert_eq!(
            state.art_uri.as_deref(),
            Some("spotify:track:2222222222222222222222")
        );
        assert!(state.needs_fast_tick());
        state.tick(t2 + Duration::from_millis(210));
        assert!(!state.needs_fast_tick());
        assert_eq!(
            state.morph.current(),
            Rgb {
                r: 50,
                g: 140,
                b: 220
            }
        );
    }

    #[test]
    fn interpolates_position_while_playing_and_freezes_when_paused() {
        let t0 = Instant::now();
        let mut state = AppState::new(&Config::default(), CratesStore::default(), t0);

        let track = make_track(
            "spotify:track:1111111111111111111111",
            "Timed Song",
            "Artist",
            "",
            100_000,
        );
        state.apply_soloist_event(
            SoloistEvent::PlaybackState(PlaybackState {
                status: PlaybackStatus::Playing,
                is_active: true,
                item: Some(track),
                position: PositionState {
                    position_ms: 40_000,
                    timestamp_ms: 1_000,
                    speed: 1.5,
                },
                ..Default::default()
            }),
            t0,
        );

        assert_eq!(
            state.current_position_ms(t0 + Duration::from_secs(10)),
            55_000
        );
        assert_eq!(
            state.current_position_ms(t0 + Duration::from_secs(60)),
            100_000
        );

        // Pausing without an explicit position freezes interpolated offset at t0 + 10s.
        let t_pause = t0 + Duration::from_secs(10);
        state.apply_soloist_event(
            SoloistEvent::PlaybackChanged {
                status: PlaybackStatus::Paused,
                position: None,
            },
            t_pause,
        );
        assert_eq!(
            state.current_position_ms(t_pause + Duration::from_secs(30)),
            55_000
        );

        // PositionSync updates anchor timestamp cleanly.
        let t_sync = t_pause + Duration::from_secs(5);
        state.apply_soloist_event(
            SoloistEvent::PositionSync(PositionState {
                position_ms: 62_000,
                timestamp_ms: 2_000,
                speed: 1.0,
            }),
            t_sync,
        );
        assert_eq!(
            state.current_position_ms(t_sync + Duration::from_secs(5)),
            62_000
        );

        state.apply_soloist_event(
            SoloistEvent::PlaybackChanged {
                status: PlaybackStatus::Playing,
                position: None,
            },
            t_sync + Duration::from_secs(5),
        );
        assert_eq!(
            state.current_position_ms(t_sync + Duration::from_secs(8)),
            65_000
        );
    }

    #[test]
    fn transitions_session_states_connecting_unpaired_paired_idle_active() {
        let t0 = Instant::now();
        let mut state = AppState::new(&Config::default(), CratesStore::default(), t0);
        assert_eq!(state.session, SessionState::Connecting);

        state.apply_soloist_event(
            SoloistEvent::AuthState {
                logged_in: false,
                is_active: None,
                device_name: None,
            },
            t0,
        );
        assert_eq!(state.session, SessionState::Unpaired);

        // Idle PlaybackState while unpaired must not break Unpaired.
        state.apply_soloist_event(SoloistEvent::PlaybackState(PlaybackState::default()), t0);
        assert_eq!(state.session, SessionState::Unpaired);

        state.apply_soloist_event(
            SoloistEvent::AuthState {
                logged_in: true,
                is_active: None,
                device_name: None,
            },
            t0,
        );
        assert_eq!(state.session, SessionState::PairedIdle);

        let track = make_track(
            "spotify:track:3333333333333333333333",
            "Active Song",
            "Artist",
            "https://cdn.example/c.jpg",
            120_000,
        );
        let req = state.apply_soloist_event(
            SoloistEvent::PlaybackState(PlaybackState {
                status: PlaybackStatus::Playing,
                is_active: true,
                item: Some(track),
                ..Default::default()
            }),
            t0,
        );
        assert!(req.is_some());
        assert_eq!(state.session, SessionState::Active);

        // Redundant AuthState { logged_in: true } keeps Active.
        state.apply_soloist_event(
            SoloistEvent::AuthState {
                logged_in: true,
                is_active: None,
                device_name: None,
            },
            t0,
        );
        assert_eq!(state.session, SessionState::Active);

        // Becoming inactive with no item returns to PairedIdle and clears art.
        state.apply_soloist_event(
            SoloistEvent::PlaybackState(PlaybackState {
                status: PlaybackStatus::Idle,
                is_active: false,
                item: None,
                ..Default::default()
            }),
            t0,
        );
        assert_eq!(state.session, SessionState::PairedIdle);
        assert!(state.art_protocol.is_none());

        // PlaybackState with is_active: false even when an item is present must stay PairedIdle.
        let paused_other_device = make_track(
            "spotify:track:4444444444444444444444",
            "Remote Device Track",
            "Artist",
            "",
            120_000,
        );
        state.apply_soloist_event(
            SoloistEvent::PlaybackState(PlaybackState {
                status: PlaybackStatus::Paused,
                is_active: false,
                item: Some(paused_other_device.clone()),
                ..Default::default()
            }),
            t0,
        );
        assert_eq!(state.session, SessionState::PairedIdle);
        assert!(!state.is_playing());

        // PlaybackState with is_active: false and status: Playing must also drop to PairedIdle and stop advancing.
        state.apply_soloist_event(
            SoloistEvent::PlaybackState(PlaybackState {
                status: PlaybackStatus::Playing,
                is_active: false,
                item: Some(paused_other_device),
                position: PositionState {
                    position_ms: 15_000,
                    timestamp_ms: 0,
                    speed: 1.0,
                },
                ..Default::default()
            }),
            t0,
        );
        assert_eq!(state.session, SessionState::PairedIdle);
        assert!(!state.is_playing());
        assert_eq!(
            state.current_position_ms(t0 + Duration::from_secs(10)),
            15_000
        );

        // TrackChanged { item: Some(...) } from PairedIdle transitions to Active.
        let started = make_track(
            "spotify:track:5555555555555555555555",
            "Started Here",
            "Artist",
            "",
            150_000,
        );
        state.apply_soloist_event(
            SoloistEvent::TrackChanged {
                item: Some(started),
            },
            t0,
        );
        assert_eq!(state.session, SessionState::Active);
        assert!(state.is_active);

        // Toast and view fade expiration via tick().
        state.set_toast("Saved", t0);
        state.start_view_fade(t0);
        assert!(state.toast.is_some());
        assert!(state.needs_fast_tick());
        state.tick(t0 + Duration::from_millis(200));
        assert!(!state.view_fade_active);
        assert!(state.toast.is_some());
        state.tick(t0 + Duration::from_secs(3));
        assert!(state.toast.is_none());
    }

    #[test]
    fn device_changed_inactive_transitions_to_paired_idle_and_freezes_position() {
        let t0 = Instant::now();
        let mut state = AppState::new(&Config::default(), CratesStore::default(), t0);

        let track = make_track(
            "spotify:track:6666666666666666666666",
            "Active Track",
            "Artist",
            "",
            180_000,
        );
        state.apply_soloist_event(
            SoloistEvent::PlaybackState(PlaybackState {
                status: PlaybackStatus::Playing,
                is_active: true,
                item: Some(track),
                position: PositionState {
                    position_ms: 20_000,
                    timestamp_ms: 0,
                    speed: 1.0,
                },
                ..Default::default()
            }),
            t0,
        );
        assert_eq!(state.session, SessionState::Active);
        assert!(state.is_playing());
        assert_eq!(
            state.current_position_ms(t0 + Duration::from_secs(5)),
            25_000
        );

        // Deactivating device freezes interpolated position, leaves Playing, and transitions to PairedIdle.
        let t_deactivate = t0 + Duration::from_secs(5);
        state.apply_soloist_event(
            SoloistEvent::DeviceChanged {
                is_active: false,
                volume: Some(VolumeState {
                    volume: 40,
                    is_muted: false,
                }),
                device_name: None,
            },
            t_deactivate,
        );
        assert_eq!(state.session, SessionState::PairedIdle);
        assert!(!state.is_active);
        assert!(!state.is_playing());
        assert_eq!(state.status, PlaybackStatus::Paused);
        assert_eq!(state.volume.volume, 40);
        assert_eq!(
            state.current_position_ms(t_deactivate + Duration::from_secs(20)),
            25_000
        );
    }

    #[test]
    fn palette_items_search_and_deduplicate_across_crates_queue_and_history() {
        let t0 = Instant::now();
        let mut crates = CratesStore::default();
        crates.add(CrateEntry {
            name: "Midnight City".into(),
            subtitle: "M83".into(),
            kind: EntityKind::Track,
            uri: "spotify:track:1111111111111111111111".into(),
            tags: vec!["synth".into()],
            added_at: "2026-12-14".into(),
        });
        crates.add(CrateEntry {
            name: "Selected Ambient Works".into(),
            subtitle: "Aphex Twin".into(),
            kind: EntityKind::Album,
            uri: "spotify:album:2222222222222222222222".into(),
            tags: vec![],
            added_at: "2026-12-14".into(),
        });

        let mut state = AppState::new(&Config::default(), crates, t0);
        state.apply_soloist_event(
            SoloistEvent::QueueChanged {
                previous: vec![QueueEntry {
                    uid: "h1".into(),
                    source: QueueSource::Context,
                    item: make_track(
                        "spotify:track:3333333333333333333333",
                        "Intro",
                        "The xx",
                        "",
                        120_000,
                    ),
                }],
                upcoming: vec![
                    // Duplicate of crate track must be suppressed.
                    QueueEntry {
                        uid: "q1".into(),
                        source: QueueSource::Queue,
                        item: make_track(
                            "spotify:track:1111111111111111111111",
                            "Midnight City",
                            "M83",
                            "",
                            240_000,
                        ),
                    },
                    QueueEntry {
                        uid: "q2".into(),
                        source: QueueSource::Queue,
                        item: make_track(
                            "spotify:track:4444444444444444444444",
                            "Midnight Drive",
                            "Chromatics",
                            "",
                            210_000,
                        ),
                    },
                ],
            },
            t0,
        );

        let all = state.palette_items("");
        assert_eq!(all.len(), 4);
        assert_eq!(
            all.iter().map(|i| i.uri.as_str()).collect::<Vec<_>>(),
            vec![
                "spotify:track:1111111111111111111111",
                "spotify:album:2222222222222222222222",
                "spotify:track:4444444444444444444444",
                "spotify:track:3333333333333333333333",
            ]
        );

        let filtered = state.palette_items("midnight");
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].kind, "crate");
        assert_eq!(filtered[1].kind, "queue");

        let multi_word = state.palette_items("chromatics drive");
        assert_eq!(multi_word.len(), 1);
        assert_eq!(multi_word[0].uri, "spotify:track:4444444444444444444444");
    }

    #[test]
    fn preserves_loaded_art_across_same_album_cover_and_clears_when_cover_disappears() {
        let t0 = Instant::now();
        let mut state = AppState::new(&Config::default(), CratesStore::default(), t0);

        let track1 = make_track(
            "spotify:track:1111111111111111111111",
            "Album Track 1",
            "Artist",
            "https://cdn.example/album.jpg",
            180_000,
        );
        assert!(
            state
                .apply_soloist_event(SoloistEvent::TrackChanged { item: Some(track1) }, t0)
                .is_some()
        );
        let (ready1, proto1) =
            make_asset_ready("spotify:track:1111111111111111111111", [80, 160, 200]);
        assert!(state.apply_art_ready(ready1, Some(proto1), t0));
        assert!(state.art_protocol.is_some());

        // Track 2 shares the exact album cover URL: preserve protocol without re-fetching.
        let track2 = make_track(
            "spotify:track:2222222222222222222222",
            "Album Track 2",
            "Artist",
            "https://cdn.example/album.jpg",
            180_000,
        );
        assert_eq!(
            state.apply_soloist_event(SoloistEvent::TrackChanged { item: Some(track2) }, t0),
            None
        );
        assert!(state.art_protocol.is_some());
        assert_eq!(
            state.art_uri.as_deref(),
            Some("spotify:track:2222222222222222222222")
        );

        // Track 3 has no cover URL: clear protocol and transition accent back to DEFAULT_ACCENT.
        let track3 = make_track(
            "spotify:track:3333333333333333333333",
            "Local / No Art",
            "Artist",
            "",
            180_000,
        );
        assert_eq!(
            state.apply_soloist_event(SoloistEvent::TrackChanged { item: Some(track3) }, t0),
            None
        );
        assert!(state.art_protocol.is_none());
        assert!(state.art_uri.is_none());
    }

    #[test]
    fn cleanup_edges_clamps_palette_resets_unpaired_clears_none_track_and_computes_wake_deadline() {
        let t0 = Instant::now();
        let mut state = AppState::new(&Config::default(), CratesStore::default(), t0);

        // Set up 5 upcoming items and open QuickPalette with selected = 4.
        state.upcoming = (0..5)
            .map(|i| QueueEntry {
                uid: format!("u{i}"),
                source: QueueSource::Queue,
                item: make_track(
                    &format!("spotify:track:{i:022}"),
                    &format!("Song {i}"),
                    "Artist",
                    "https://cdn.example/c.jpg",
                    120_000,
                ),
            })
            .collect();
        state.modal = ModalState::QuickPalette {
            query: String::new(),
            selected: 4,
        };

        // QueueChanged shrinks upcoming to 2 items -> selected must clamp to 1.
        let shrunk: Vec<QueueEntry> = state.upcoming.iter().take(2).cloned().collect();
        state.apply_soloist_event(
            SoloistEvent::QueueChanged {
                previous: Vec::new(),
                upcoming: shrunk,
            },
            t0,
        );
        assert_eq!(
            state.modal,
            ModalState::QuickPalette {
                query: String::new(),
                selected: 1,
            }
        );

        // Start playback with custom accent and check TrackChanged { item: None }.
        let track = make_track(
            "spotify:track:9999999999999999999999",
            "Active",
            "Artist",
            "https://cdn.example/active.jpg",
            180_000,
        );
        state.apply_soloist_event(
            SoloistEvent::PlaybackState(PlaybackState {
                status: PlaybackStatus::Playing,
                is_active: true,
                item: Some(track),
                position: PositionState {
                    position_ms: 10_000,
                    timestamp_ms: 0,
                    speed: 1.0,
                },
                available_actions: vec!["pause".into()],
                ..Default::default()
            }),
            t0,
        );
        let (ready, proto) =
            make_asset_ready("spotify:track:9999999999999999999999", [210, 80, 60]);
        assert!(state.apply_art_ready(ready, Some(proto), t0));
        state.tick(t0 + Duration::from_millis(250));
        assert_ne!(state.morph.current(), DEFAULT_ACCENT);

        // TrackChanged { item: None } freezes position and clears Playing -> Idle, is_active = false.
        let t_clear = t0 + Duration::from_secs(5);
        state.apply_soloist_event(SoloistEvent::TrackChanged { item: None }, t_clear);
        assert_eq!(state.status, PlaybackStatus::Idle);
        assert!(!state.is_active);
        assert_eq!(state.session, SessionState::PairedIdle);
        assert_eq!(
            state.current_position_ms(t_clear + Duration::from_secs(10)),
            15_000
        );

        // Track with empty URI transitions morph back toward DEFAULT_ACCENT.
        state.morph.transition_to(
            Rgb {
                r: 200,
                g: 50,
                b: 50,
            },
            Duration::ZERO,
            t_clear,
        );
        let empty_uri_track = make_track(
            "",
            "Missing URI",
            "Artist",
            "https://cdn.example/x.jpg",
            60_000,
        );
        state.apply_soloist_event(
            SoloistEvent::TrackChanged {
                item: Some(empty_uri_track),
            },
            t_clear,
        );
        assert!(state.morph.is_active());
        state.tick(t_clear + Duration::from_millis(250));
        assert_eq!(state.morph.current(), DEFAULT_ACCENT);

        // AuthState { logged_in: false } clears position, available_actions, and pending_queue_steps.
        state.pending_queue_steps = 3;
        state.available_actions = vec!["skip_next".into()];
        state.position.position_ms = 42_000;
        state.apply_soloist_event(
            SoloistEvent::AuthState {
                logged_in: false,
                is_active: None,
                device_name: None,
            },
            t_clear,
        );
        assert_eq!(state.pending_queue_steps, 0);
        assert!(state.available_actions.is_empty());
        assert_eq!(state.position.position_ms, 0);
        assert!(!state.needs_fast_tick());

        // next_wake_deadline returns earliest of toast expiry and view fade completion.
        assert_eq!(state.next_wake_deadline(), None);
        state.set_toast("Saved", t_clear);
        state.start_view_fade(t_clear);
        let first_wake = state.next_wake_deadline().unwrap();
        assert_eq!(first_wake, t_clear + VIEW_FADE_DURATION);
        state.tick(first_wake);
        assert!(!state.view_fade_active);
        assert_eq!(state.next_wake_deadline(), Some(t_clear + TOAST_DURATION));
        state.tick(t_clear + TOAST_DURATION);
        assert_eq!(state.next_wake_deadline(), None);
    }

    #[test]
    fn apply_soloist_event_normalizes_bookmark_modal_on_live_updates() {
        let t0 = Instant::now();
        let mut state = AppState::new(&Config::default(), CratesStore::default(), t0);
        let track = make_track(
            "spotify:track:1111111111111111111111",
            "Track A",
            "Artist A",
            "",
            180_000,
        );
        let ctx = PlaybackContext {
            uri: "spotify:album:2222222222222222222222".into(),
            kind: "album".into(),
            decorations: Default::default(),
        };

        state.apply_soloist_event(
            SoloistEvent::PlaybackState(PlaybackState {
                status: PlaybackStatus::Playing,
                is_active: true,
                item: Some(track.clone()),
                context: Some(ctx.clone()),
                ..Default::default()
            }),
            t0,
        );
        state.modal = ModalState::Bookmark {
            kind_context: true,
            tags_input: "focus".into(),
        };

        // ContextChanged { context: None } flips kind_context -> false immediately.
        state.apply_soloist_event(SoloistEvent::ContextChanged { context: None }, t0);
        assert_eq!(
            state.modal,
            ModalState::Bookmark {
                kind_context: false,
                tags_input: "focus".into(),
            }
        );

        // TrackChanged { item: None } when context exists flips kind_context -> true.
        state.apply_soloist_event(SoloistEvent::ContextChanged { context: Some(ctx) }, t0);
        state.modal = ModalState::Bookmark {
            kind_context: false,
            tags_input: "focus".into(),
        };
        state.apply_soloist_event(SoloistEvent::TrackChanged { item: None }, t0);
        assert_eq!(
            state.modal,
            ModalState::Bookmark {
                kind_context: true,
                tags_input: "focus".into(),
            }
        );

        // PlaybackState dropping context flips kind_context -> false.
        state.apply_soloist_event(
            SoloistEvent::PlaybackState(PlaybackState {
                status: PlaybackStatus::Playing,
                is_active: true,
                item: Some(track),
                context: None,
                ..Default::default()
            }),
            t0,
        );
        assert_eq!(
            state.modal,
            ModalState::Bookmark {
                kind_context: false,
                tags_input: "focus".into(),
            }
        );

        // AuthState { logged_in: false } keeps modal stable while clearing targets.
        state.modal = ModalState::Bookmark {
            kind_context: true,
            tags_input: "focus".into(),
        };
        state.apply_soloist_event(
            SoloistEvent::AuthState {
                logged_in: false,
                is_active: None,
                device_name: None,
            },
            t0,
        );
        assert_eq!(state.current_item, None);
        assert_eq!(state.context, None);
        assert_eq!(
            state.modal,
            ModalState::Bookmark {
                kind_context: true,
                tags_input: "focus".into(),
            }
        );
    }
}
