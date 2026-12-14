pub mod deck;
pub mod signal;
pub mod sleeve;
pub mod strip;

use std::time::Instant;

use ratatui::prelude::*;
use ratatui::widgets::Block;

use crate::config::ViewMode;
use crate::tui::state::{ActivePanel, AppState, ModalState, SessionState};
use crate::tui::theme::ThemeTokens;
use crate::tui::widgets::{
    display_width, item_title, overlay, render_hairline_h, render_line, truncate_display,
};

const AUTO_STRIP_MIN_WIDTH: u16 = 56;
const AUTO_STRIP_MIN_HEIGHT: u16 = 12;

/// Renders the active `nullwave` view, onboarding/pairing state, and floating modal overlays.
pub fn render_app(frame: &mut Frame, state: &mut AppState, now: Instant, force_strip: bool) {
    let area = frame.area();
    let tokens = ThemeTokens::resolve(state.theme_mode, state.morph.sample(now), state.transparent);

    if !state.transparent {
        frame.render_widget(Block::default().style(Style::default().bg(tokens.bg)), area);
    }

    if area.width == 0 || area.height == 0 {
        return;
    }

    if force_strip
        || area.width < AUTO_STRIP_MIN_WIDTH
        || area.height < AUTO_STRIP_MIN_HEIGHT
        || state.view == ViewMode::Strip
    {
        strip::render(frame, area, state, now, &tokens);
    } else {
        match &state.session {
            SessionState::SetupNeeded(msg) => {
                render_setup_card(frame, area, msg, &tokens);
            }
            SessionState::Unpaired => {
                render_unpaired_card(frame, area, &state.device_name, &tokens);
            }
            SessionState::Connecting | SessionState::PairedIdle | SessionState::Active => {
                match state.view {
                    ViewMode::Signal => signal::render(frame, area, state, now, &tokens),
                    ViewMode::Deck => deck::render(frame, area, state, now, &tokens),
                    ViewMode::Sleeve => sleeve::render(frame, area, state, now, &tokens),
                    ViewMode::Strip => strip::render(frame, area, state, now, &tokens),
                }
            }
        }
    }

    if state.modal != ModalState::None {
        overlay::render_modal(frame, area, state, &tokens);
    }
}

fn render_setup_card(frame: &mut Frame, area: Rect, msg: &str, tokens: &ThemeTokens) {
    let lines = [
        (
            "⌜ nullwave ⌝",
            Style::default()
                .fg(tokens.accent)
                .add_modifier(Modifier::BOLD),
        ),
        (
            "Soloist setup required",
            Style::default()
                .fg(tokens.fg_primary)
                .add_modifier(Modifier::BOLD),
        ),
        (msg, Style::default().fg(tokens.fg_secondary)),
        ("", Style::default()),
        (
            "1. Run: nullwave init",
            Style::default().fg(tokens.fg_secondary),
        ),
        (
            "2. Or export SOLOIST_API_KEY and relaunch",
            Style::default().fg(tokens.fg_secondary),
        ),
        (
            "3. Verify the soloist binary is installed in PATH",
            Style::default().fg(tokens.fg_secondary),
        ),
        ("", Style::default()),
        ("[q] quit   [?] keys", Style::default().fg(tokens.fg_muted)),
    ];
    render_centered_card(frame, area, &lines);
}

fn render_unpaired_card(frame: &mut Frame, area: Rect, device_name: &str, tokens: &ThemeTokens) {
    let device_line = format!("Device name: {device_name}");
    let choose_line = format!("2. Select \"{device_name}\" in Spotify Connect devices");
    let lines = [
        (
            "⌜ nullwave ⌝",
            Style::default()
                .fg(tokens.accent)
                .add_modifier(Modifier::BOLD),
        ),
        (
            "◌ waiting for Spotify Connect pairing",
            Style::default()
                .fg(tokens.fg_primary)
                .add_modifier(Modifier::BOLD),
        ),
        (device_line.as_str(), Style::default().fg(tokens.accent)),
        ("", Style::default()),
        (
            "1. Open Spotify on your phone or desktop (same Wi-Fi / LAN)",
            Style::default().fg(tokens.fg_secondary),
        ),
        (
            choose_line.as_str(),
            Style::default().fg(tokens.fg_secondary),
        ),
        (
            "3. Playback and cover artwork will appear automatically",
            Style::default().fg(tokens.fg_secondary),
        ),
        ("", Style::default()),
        ("[q] quit   [?] keys", Style::default().fg(tokens.fg_muted)),
    ];
    render_centered_card(frame, area, &lines);
}

fn render_centered_card(frame: &mut Frame, area: Rect, lines: &[(&str, Style)]) {
    let w = area.width.saturating_sub(4).max(1) as usize;
    let start_y = area
        .y
        .saturating_add(area.height.saturating_sub(lines.len() as u16) / 2);
    let x = area.x.saturating_add(2).min(area.right().saturating_sub(1));
    let avail_w = area.right().saturating_sub(x);

    for (idx, &(text, style)) in lines.iter().enumerate() {
        let y = start_y.saturating_add(idx as u16);
        if y >= area.bottom() {
            break;
        }
        render_line(
            frame,
            x,
            y,
            avail_w,
            Line::styled(truncate_display(text, w), style).centered(),
        );
    }
}

pub(super) fn split_stage_columns(stage: Rect, gap: u16) -> (Rect, Rect) {
    if stage.width == 0 || stage.height == 0 {
        return (Rect::ZERO, Rect::ZERO);
    }
    let ideal_w = stage.height.saturating_mul(2).max(12);
    let max_art_w = (stage.width.saturating_mul(42) / 100).max(10);
    let art_w = ideal_w
        .min(max_art_w)
        .min(stage.width.saturating_sub(gap + 8));
    if art_w < 6 {
        return (Rect::ZERO, stage);
    }
    let art_h = stage.height.min((art_w / 2).max(3));
    let art_y = stage
        .y
        .saturating_add(stage.height.saturating_sub(art_h) / 2);
    let art_rect = Rect::new(stage.x, art_y, art_w, art_h);
    let right_x = stage.x.saturating_add(art_w + gap);
    let right_w = stage.right().saturating_sub(right_x);
    let right_rect = Rect::new(right_x, stage.y, right_w, stage.height);
    (art_rect, right_rect)
}

pub(super) fn render_panel_tabs(
    frame: &mut Frame,
    area: Rect,
    active: ActivePanel,
    labels: [&str; 3],
    tokens: &ThemeTokens,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let panels = [
        ActivePanel::Queue,
        ActivePanel::History,
        ActivePanel::Crates,
    ];
    let mut spans = Vec::with_capacity(5);
    let mut used = 0usize;
    let max_cols = area.width as usize;

    for (idx, (panel, label)) in panels.into_iter().zip(labels).enumerate() {
        if idx > 0 {
            let sep = "  ";
            if used + 2 > max_cols {
                break;
            }
            spans.push(Span::raw(sep));
            used += 2;
        }
        let rem = max_cols.saturating_sub(used);
        if rem == 0 {
            break;
        }
        let text = truncate_display(label, rem);
        used += display_width(&text);
        let style = if panel == active {
            Style::default()
                .fg(tokens.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(tokens.fg_muted)
        };
        spans.push(Span::styled(text, style));
    }

    render_line(frame, area.x, area.y, area.width, Line::from(spans));
}

pub(super) fn render_split_bar(
    frame: &mut Frame,
    area: Rect,
    left: Vec<Span<'static>>,
    right: Vec<Span<'static>>,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let total_w = area.width as usize;
    let right_w: usize = right
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum();
    let show_right = right_w > 0 && right_w + 4 <= total_w;
    let left_budget = if show_right {
        total_w.saturating_sub(right_w + 2)
    } else {
        total_w
    };

    let mut spans = Vec::new();
    let mut used_left = 0usize;
    for span in left {
        let rem = left_budget.saturating_sub(used_left);
        if rem == 0 {
            break;
        }
        let fitted = truncate_display(span.content.as_ref(), rem);
        used_left += display_width(&fitted);
        spans.push(Span::styled(fitted, span.style));
    }

    if show_right {
        let gap = total_w.saturating_sub(used_left + right_w);
        spans.push(Span::raw(" ".repeat(gap)));
        spans.extend(right);
    }

    render_line(frame, area.x, area.y, area.width, Line::from(spans));
}

pub(super) fn track_meta_lines(state: &AppState) -> (String, String, Option<String>) {
    if let Some(item) = state.current_item.as_ref() {
        let title = item_title(item);
        let artist = item.artists_display();
        let album = item.album_name().unwrap_or("");
        let subtitle = match (artist.is_empty(), album.is_empty()) {
            (false, false) => format!("{artist} · {album}"),
            (false, true) => artist,
            (true, false) => album.to_owned(),
            (true, true) => String::new(),
        };
        let speed_badge = ((state.position.speed - 1.0).abs() > 0.01)
            .then(|| format!("{:.2}×", state.position.speed));
        (title, subtitle, speed_badge)
    } else if state.session == SessionState::PairedIdle {
        (
            "Standby on Spotify Connect".to_owned(),
            format!("Press [A] to transfer playback to {}", state.device_name),
            None,
        )
    } else if state.session == SessionState::Connecting {
        (
            "Connecting to Soloist…".to_owned(),
            format!("Device: {}", state.device_name),
            None,
        )
    } else {
        (
            "Nothing playing".to_owned(),
            "Press [/] palette or [p] paste a Spotify URL".to_owned(),
            None,
        )
    }
}

pub(super) fn horizontal_inset(area: Rect, pad: u16) -> Rect {
    if area.width <= pad.saturating_mul(2) {
        area
    } else {
        Rect::new(area.x + pad, area.y, area.width - pad * 2, area.height)
    }
}

pub(super) fn render_section_divider(
    frame: &mut Frame,
    x: u16,
    y: u16,
    width: u16,
    tokens: &ThemeTokens,
) {
    render_hairline_h(frame, Rect::new(x, y, width, 1), tokens);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assets::palette::Rgb;
    use crate::config::{Config, ThemeMode, ViewMode};
    use crate::crates_store::{CrateEntry, CratesStore, EntityKind};
    use crate::soloist::{
        ArtistInfo, Decorations, EntityEnvelope, IdentityDecorations, PlaybackContext,
        PlaybackDecorations, PlaybackState, PlaybackStatus, QueueEntry, QueueSource, SoloistEvent,
    };
    use crate::tui::state::{ActivePanel, ModalState, SessionState};
    use crate::tui::theme::ThemeTokens;
    use crate::tui::widgets;
    use image::{DynamicImage, RgbImage};
    use ratatui::{Terminal, backend::TestBackend};
    use ratatui_image::picker::Picker;
    use std::time::Duration;

    fn buffer_text(term: &Terminal<TestBackend>) -> String {
        let buf = term.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            let mut skip = 0usize;
            for x in 0..buf.area.width {
                let sym = buf[(x, y)].symbol();
                if skip == 0 {
                    out.push_str(sym);
                }
                skip = skip.max(widgets::display_width(sym)).saturating_sub(1);
            }
            out.push('\n');
        }
        out
    }

    fn make_entry(uri: &str, name: &str, artist: &str, duration_ms: u64) -> EntityEnvelope {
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
                playback: PlaybackDecorations { duration_ms },
                ..Default::default()
            },
        }
    }

    #[test]
    fn all_views_and_extremes_render_without_panic_including_cjk_emoji() {
        let now = Instant::now();
        let mut crates = CratesStore::default();
        crates.add(CrateEntry {
            name: "夜の散歩 🎧".into(),
            subtitle: "Vaundy".into(),
            kind: EntityKind::Album,
            uri: "spotify:album:1111111111111111111111".into(),
            tags: vec!["jpop".into(), "night".into()],
            added_at: "2026-12-14".into(),
        });
        let mut st = AppState::new(&Config::default(), crates, now);
        let ev = SoloistEvent::from_json(
            r#"{
            "type":"playback_state","status":"playing","is_active":true,
            "item":{"uri":"spotify:track:1","entity_type":"track","decorations":{
                "identity":{"name":"東京フラッシュ 🌙 Ultra Long Track Name For Truncation Check"},
                "creators":[{"entity":{"uri":"spotify:artist:1","entity_type":"artist","decorations":{"identity":{"name":"Vaundy · バウンディ"}}}}],
                "parent":{"entity":{"uri":"spotify:album:1","entity_type":"album","decorations":{"identity":{"name":"strobo"}}}},
                "playback":{"duration_ms":212000}
            }},
            "position":{"position_ms":95000,"timestamp_ms":0,"speed":1.0},
            "volume":{"volume":72,"is_muted":false},
            "options":{"shuffle":true,"repeat":"context"}
        }"#,
        )
        .unwrap();
        st.apply_soloist_event(ev, now);
        st.upcoming = vec![
            QueueEntry {
                uid: "q1".into(),
                source: QueueSource::Queue,
                item: make_entry(
                    "spotify:track:2222222222222222222222",
                    "踊り子 💃",
                    "Vaundy",
                    230_000,
                ),
            },
            QueueEntry {
                uid: "q2".into(),
                source: QueueSource::Context,
                item: make_entry(
                    "spotify:track:3333333333333333333333",
                    "不可幸力",
                    "Vaundy",
                    201_000,
                ),
            },
            QueueEntry {
                uid: "q3".into(),
                source: QueueSource::Autoplay,
                item: make_entry(
                    "spotify:track:4444444444444444444444",
                    "怪獣の花唄",
                    "Vaundy",
                    224_000,
                ),
            },
        ];
        st.previous = vec![QueueEntry {
            uid: "h1".into(),
            source: QueueSource::Context,
            item: make_entry(
                "spotify:track:5555555555555555555555",
                "napori",
                "Vaundy",
                203_000,
            ),
        }];

        for transparent in [true, false] {
            st.transparent = transparent;
            for mode in [ThemeMode::Adaptive, ThemeMode::Ansi, ThemeMode::Mono] {
                st.theme_mode = mode;
                for panel in [
                    ActivePanel::Queue,
                    ActivePanel::History,
                    ActivePanel::Crates,
                ] {
                    st.panel = panel;
                    for view in [
                        ViewMode::Signal,
                        ViewMode::Deck,
                        ViewMode::Sleeve,
                        ViewMode::Strip,
                    ] {
                        st.view = view;
                        for (w, h) in [
                            (120, 36),
                            (80, 24),
                            (55, 11),
                            (40, 5),
                            (20, 3),
                            (8, 2),
                            (1, 1),
                            (0, 0),
                        ] {
                            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
                            term.draw(|f| render_app(f, &mut st, now, false)).unwrap();
                        }
                    }
                }
            }
        }

        // Verify Signal source badges (▸ queue, · context, ~ autoplay) and Deck tabular indices + durations.
        st.view = ViewMode::Signal;
        st.panel = ActivePanel::Queue;
        let mut sig_term = Terminal::new(TestBackend::new(90, 24)).unwrap();
        sig_term
            .draw(|f| render_app(f, &mut st, now, false))
            .unwrap();
        let sig_txt = buffer_text(&sig_term);
        assert!(sig_txt.contains("⌜ nullwave ⌝"));
        assert!(sig_txt.contains("▸ 踊り子"));
        assert!(sig_txt.contains("· 不可幸力"));
        assert!(sig_txt.contains("~ 怪獣の花唄"));

        st.view = ViewMode::Deck;
        let mut deck_term = Terminal::new(TestBackend::new(90, 24)).unwrap();
        deck_term
            .draw(|f| render_app(f, &mut st, now, false))
            .unwrap();
        let deck_txt = buffer_text(&deck_term);
        assert!(deck_txt.contains("01 ▸"));
        assert!(deck_txt.contains("02 ·"));
        assert!(deck_txt.contains("03 ~"));
        assert!(deck_txt.contains("3:50"));
        assert!(deck_txt.contains("3:21"));
        assert!(deck_txt.contains("3:44"));
    }

    #[test]
    fn signal_scrubber_flatlines_when_paused_and_waves_when_playing() {
        let mut t_play = Terminal::new(TestBackend::new(60, 1)).unwrap();
        let mut t_pause = Terminal::new(TestBackend::new(60, 1)).unwrap();
        let tokens = ThemeTokens::resolve(ThemeMode::Mono, Rgb::default(), true);
        t_play
            .draw(|f| {
                widgets::scrubber::render_nullwave_rail(
                    f,
                    f.area(),
                    0.5,
                    true,
                    1.2,
                    60_000,
                    120_000,
                    &tokens,
                )
            })
            .unwrap();
        t_pause
            .draw(|f| {
                widgets::scrubber::render_nullwave_rail(
                    f,
                    f.area(),
                    0.5,
                    false,
                    1.2,
                    60_000,
                    120_000,
                    &tokens,
                )
            })
            .unwrap();
        let play_str: String = t_play
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        let pause_str: String = t_pause
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            play_str
                .chars()
                .any(|c| ('\u{2800}'..='\u{28FF}').contains(&c))
        );
        assert!(
            !pause_str
                .chars()
                .any(|c| ('\u{2800}'..='\u{28FF}').contains(&c))
        );
        assert!(pause_str.contains('─'));
        assert!(pause_str.contains('●'));

        for (w, h, ratio) in [
            (60, 2, 0.0),
            (60, 2, 1.0),
            (10, 1, f64::NAN),
            (1, 1, 0.5),
            (0, 0, 0.5),
        ] {
            let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
            t.draw(|f| {
                widgets::scrubber::render_nullwave_rail(
                    f,
                    f.area(),
                    ratio,
                    true,
                    0.5,
                    0,
                    100_000,
                    &tokens,
                )
            })
            .unwrap();
        }
    }

    #[test]
    fn deck_waveform_renders_braille_at_height_2_and_height_1_deterministically() {
        let tokens = ThemeTokens::resolve(ThemeMode::Adaptive, Rgb::default(), true);

        let mut t_h2_a = Terminal::new(TestBackend::new(60, 2)).unwrap();
        let mut t_h2_b = Terminal::new(TestBackend::new(60, 2)).unwrap();
        let mut t_h2_other = Terminal::new(TestBackend::new(60, 2)).unwrap();
        let mut t_h1 = Terminal::new(TestBackend::new(60, 1)).unwrap();

        t_h2_a
            .draw(|f| {
                widgets::scrubber::render_deck_waveform(
                    f,
                    f.area(),
                    0.4,
                    "spotify:track:1111111111111111111111",
                    80_000,
                    200_000,
                    &tokens,
                )
            })
            .unwrap();
        t_h2_b
            .draw(|f| {
                widgets::scrubber::render_deck_waveform(
                    f,
                    f.area(),
                    0.4,
                    "spotify:track:1111111111111111111111",
                    80_000,
                    200_000,
                    &tokens,
                )
            })
            .unwrap();
        t_h2_other
            .draw(|f| {
                widgets::scrubber::render_deck_waveform(
                    f,
                    f.area(),
                    0.4,
                    "spotify:track:9999999999999999999999",
                    80_000,
                    200_000,
                    &tokens,
                )
            })
            .unwrap();
        t_h1.draw(|f| {
            widgets::scrubber::render_deck_waveform(
                f,
                f.area(),
                0.4,
                "spotify:track:1111111111111111111111",
                80_000,
                200_000,
                &tokens,
            )
        })
        .unwrap();

        let s_a = buffer_text(&t_h2_a);
        let s_b = buffer_text(&t_h2_b);
        let s_other = buffer_text(&t_h2_other);
        let s_h1 = buffer_text(&t_h1);

        assert_eq!(s_a, s_b);
        assert_ne!(s_a, s_other);
        assert!(s_a.chars().any(|c| ('\u{2800}'..='\u{28FF}').contains(&c)));
        assert!(s_h1.chars().any(|c| ('\u{2800}'..='\u{28FF}').contains(&c)));
    }

    #[test]
    fn sleeve_bar_and_art_placeholder_and_protocol_render_cleanly() {
        let now = Instant::now();
        let tokens = ThemeTokens::resolve(ThemeMode::Adaptive, Rgb::default(), true);
        let mut st = AppState::new(&Config::default(), CratesStore::default(), now);

        for (w, h) in [(50, 2), (50, 1), (8, 1), (0, 0)] {
            let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
            t.draw(|f| {
                widgets::scrubber::render_sleeve_bar(f, f.area(), 0.35, 42_000, 120_000, &tokens)
            })
            .unwrap();
        }

        let mut t_br = Terminal::new(TestBackend::new(16, 8)).unwrap();
        t_br.draw(|f| widgets::art::render_bracketed_art(f, f.area(), &mut st, &tokens, true))
            .unwrap();
        let br_str = buffer_text(&t_br);
        assert!(br_str.contains('┌'));
        assert!(br_str.contains('┐'));
        assert!(br_str.contains('└'));
        assert!(br_str.contains('┘'));

        let mut t_plain = Terminal::new(TestBackend::new(16, 8)).unwrap();
        t_plain
            .draw(|f| widgets::art::render_bracketed_art(f, f.area(), &mut st, &tokens, false))
            .unwrap();
        let plain_str = buffer_text(&t_plain);
        assert!(!plain_str.contains('┌'));

        let image =
            DynamicImage::ImageRgb8(RgbImage::from_pixel(16, 16, image::Rgb([180, 90, 60])));
        st.art_protocol = Some(Picker::halfblocks().new_resize_protocol(image));
        for (w, h) in [(18, 9), (4, 3), (3, 2), (1, 1), (0, 0)] {
            let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
            t.draw(|f| widgets::art::render_bracketed_art(f, f.area(), &mut st, &tokens, true))
                .unwrap();
        }
    }

    #[test]
    fn auto_strip_activates_below_56_cols_or_12_rows_and_on_force_strip() {
        let now = Instant::now();
        let mut st = AppState::new(&Config::default(), CratesStore::default(), now);
        st.view = ViewMode::Signal;
        st.apply_soloist_event(
            SoloistEvent::PlaybackState(PlaybackState {
                status: PlaybackStatus::Playing,
                is_active: true,
                item: Some(make_entry(
                    "spotify:track:1111111111111111111111",
                    "Midnight City",
                    "M83",
                    243_000,
                )),
                ..Default::default()
            }),
            now,
        );

        let mut full = Terminal::new(TestBackend::new(56, 12)).unwrap();
        full.draw(|f| render_app(f, &mut st, now, false)).unwrap();
        assert!(buffer_text(&full).contains("nullwave"));

        let mut narrow = Terminal::new(TestBackend::new(55, 24)).unwrap();
        narrow.draw(|f| render_app(f, &mut st, now, false)).unwrap();
        let narrow_text = buffer_text(&narrow);
        assert!(narrow_text.contains("Midnight City"));
        assert!(!narrow_text.contains("⌜ nullwave ⌝"));

        let mut short = Terminal::new(TestBackend::new(80, 11)).unwrap();
        short.draw(|f| render_app(f, &mut st, now, false)).unwrap();
        let short_text = buffer_text(&short);
        assert!(short_text.contains("Midnight City"));
        assert!(!short_text.contains("⌜ nullwave ⌝"));

        let mut forced = Terminal::new(TestBackend::new(100, 30)).unwrap();
        forced.draw(|f| render_app(f, &mut st, now, true)).unwrap();
        let forced_text = buffer_text(&forced);
        assert!(forced_text.contains("Midnight City"));
        assert!(!forced_text.contains("⌜ nullwave ⌝"));
    }

    #[test]
    fn onboarding_unpaired_setup_needed_and_paired_idle_screens_render_cleanly() {
        let now = Instant::now();
        let mut st = AppState::new(&Config::default(), CratesStore::default(), now);
        st.device_name = "studio-speaker".into();

        st.session = SessionState::SetupNeeded("SOLOIST_API_KEY is not configured".into());
        let mut t_setup = Terminal::new(TestBackend::new(80, 24)).unwrap();
        t_setup
            .draw(|f| render_app(f, &mut st, now, false))
            .unwrap();
        let setup_txt = buffer_text(&t_setup);
        assert!(setup_txt.contains("nullwave"));
        assert!(setup_txt.contains("nullwave init"));
        assert!(setup_txt.contains("SOLOIST_API_KEY"));

        st.session = SessionState::Unpaired;
        let mut t_unpaired = Terminal::new(TestBackend::new(80, 24)).unwrap();
        t_unpaired
            .draw(|f| render_app(f, &mut st, now, false))
            .unwrap();
        let unpaired_txt = buffer_text(&t_unpaired);
        assert!(unpaired_txt.contains("nullwave"));
        assert!(unpaired_txt.contains("studio-speaker"));
        assert!(unpaired_txt.contains("Spotify"));

        st.session = SessionState::PairedIdle;
        st.is_active = false;
        st.status = PlaybackStatus::Idle;
        let mut t_idle = Terminal::new(TestBackend::new(80, 24)).unwrap();
        t_idle.draw(|f| render_app(f, &mut st, now, false)).unwrap();
        let idle_txt = buffer_text(&t_idle);
        assert!(idle_txt.contains("standby"));
        assert!(idle_txt.contains("[A]"));
    }

    #[test]
    fn all_five_modals_render_cleanly_at_normal_and_tiny_sizes() {
        let now = Instant::now();
        let mut crates = CratesStore::default();
        crates.add(CrateEntry {
            name: "Late Night".into(),
            subtitle: "M83".into(),
            kind: EntityKind::Album,
            uri: "spotify:album:6R0ynY7ELXiVWq321y0634".into(),
            tags: vec!["ambient".into()],
            added_at: "2026-12-14".into(),
        });
        let mut st = AppState::new(&Config::default(), crates, now);
        st.session = SessionState::Active;
        st.current_item = Some(make_entry(
            "spotify:track:1111111111111111111111",
            "東京フラッシュ 🌙",
            "Vaundy",
            212_000,
        ));
        st.context = Some(PlaybackContext {
            uri: "spotify:album:1111111111111111111111".into(),
            kind: "album".into(),
        });
        st.managed_daemon = true;

        let modals = [
            (
                ModalState::QuickPalette {
                    query: "late".into(),
                    selected: 0,
                },
                "Late Night",
            ),
            (
                ModalState::Bookmark {
                    kind_context: false,
                    tags_input: "focus, chill".into(),
                },
                "Bookmark",
            ),
            (
                ModalState::Paste {
                    input: "bad-uri".into(),
                    error: Some("invalid URI".into()),
                },
                "invalid URI",
            ),
            (ModalState::Help, "Keybindings"),
            (ModalState::QuitConfirm, "Stop Soloist"),
        ];

        for (modal, expected) in modals {
            st.modal = modal;
            let mut normal = Terminal::new(TestBackend::new(80, 24)).unwrap();
            normal.draw(|f| render_app(f, &mut st, now, false)).unwrap();
            assert!(
                buffer_text(&normal).contains(expected),
                "expected `{expected}` in modal render"
            );

            for (w, h) in [(20, 6), (8, 2), (2, 1)] {
                let mut tiny = Terminal::new(TestBackend::new(w, h)).unwrap();
                tiny.draw(|f| render_app(f, &mut st, now, false)).unwrap();
            }
        }

        // Stale Bookmark target normalization: context missing forces Track selection indicator `●`.
        st.context = None;
        st.modal = ModalState::Bookmark {
            kind_context: true,
            tags_input: String::new(),
        };
        let mut bm = Terminal::new(TestBackend::new(80, 24)).unwrap();
        bm.draw(|f| render_app(f, &mut st, now, false)).unwrap();
        let bm_txt = buffer_text(&bm);
        assert!(bm_txt.contains("● Track:"));
        assert!(bm_txt.contains("○ Context:"));
    }

    #[test]
    fn truncate_display_and_format_ms_handle_multibyte_cjk_emoji_and_edge_widths() {
        assert_eq!(widgets::format_ms(0), "0:00");
        assert_eq!(widgets::format_ms(95_000), "1:35");
        assert_eq!(widgets::format_ms(3_723_000), "1:02:03");

        let title = "東京フラッシュ 🌙 Ultra Long";
        for max_cols in [0, 1, 2, 5, 12] {
            let out = widgets::truncate_display(title, max_cols);
            assert!(
                widgets::display_width(&out) <= max_cols,
                "truncated `{out}` exceeded max_cols={max_cols}"
            );
        }
        assert_eq!(widgets::truncate_display(title, 0), "");
        assert_eq!(widgets::truncate_display(title, 1), "…");
        assert_eq!(widgets::truncate_display("A", 1), "A");
        assert_eq!(widgets::truncate_display("東", 1), "…");
        assert_eq!(widgets::truncate_display("東京フラッシュ 🌙", 5), "東京…");
        assert_eq!(
            widgets::truncate_display("cafe\u{0301} ☕", 6),
            "cafe\u{0301} …"
        );
        assert_eq!(widgets::truncate_display("👩‍💻 code", 4), "👩‍💻 …");
    }

    #[test]
    fn transparent_canvas_does_not_fill_opaque_background_while_opaque_does() {
        let now = Instant::now();
        let mut st = AppState::new(&Config::default(), CratesStore::default(), now);
        st.session = SessionState::Active;
        st.view = ViewMode::Sleeve;
        st.theme_mode = ThemeMode::Adaptive;
        st.transparent = true;
        st.toast = Some(crate::tui::state::ToastMessage {
            text: "ok".into(),
            expires_at: now + Duration::from_secs(2),
        });

        let mut t_trans = Terminal::new(TestBackend::new(80, 24)).unwrap();
        t_trans
            .draw(|f| render_app(f, &mut st, now, false))
            .unwrap();
        assert_eq!(t_trans.backend().buffer()[(0, 0)].bg, Color::Reset);

        st.transparent = false;
        let mut t_opaque = Terminal::new(TestBackend::new(80, 24)).unwrap();
        t_opaque
            .draw(|f| render_app(f, &mut st, now, false))
            .unwrap();
        assert_eq!(
            t_opaque.backend().buffer()[(0, 0)].bg,
            Color::Rgb(14, 16, 20)
        );
    }
}
