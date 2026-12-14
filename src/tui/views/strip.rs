use std::time::Instant;

use ratatui::prelude::*;

use crate::soloist::PlaybackStatus;
use crate::tui::state::{AppState, SessionState};
use crate::tui::theme::ThemeTokens;
use crate::tui::widgets::{
    display_width, format_ms, item_title, playback_ratio, render_footer_line, render_line,
    scrubber, truncate_display,
};

pub(super) fn render(
    frame: &mut Frame,
    area: Rect,
    state: &mut AppState,
    now: Instant,
    tokens: &ThemeTokens,
) {
    let area = area.intersection(frame.area());
    if area.width == 0 || area.height == 0 {
        return;
    }

    let elapsed_ms = state.current_position_ms(now);
    let duration_ms = state.current_item.as_ref().map_or(0, |i| i.duration_ms());
    let ratio = playback_ratio(elapsed_ms, duration_ms);

    // Row 0: Single-line compact header with graceful right-side telemetry dropping.
    render_strip_row0(
        frame,
        Rect::new(area.x, area.y, area.width, 1),
        state,
        elapsed_ms,
        duration_ms,
        tokens,
    );

    // Row 1: Thin hairline progress bar.
    if area.height >= 2 {
        scrubber::render_hairline_progress(
            frame,
            Rect::new(area.x, area.y + 1, area.width, 1),
            ratio,
            state.is_playing(),
            tokens,
        );
    }

    // Row 2: Next-up whisper / toast / standby hint.
    if area.height >= 3 {
        let row2_hint = match &state.session {
            SessionState::SetupNeeded(_) => "Run: nullwave init  ·  [q] quit".to_owned(),
            SessionState::Unpaired => {
                format!("Pair \"{}\" in Spotify Connect", state.device_name)
            }
            SessionState::PairedIdle => "standby · [A] activate · [?] keys".to_owned(),
            _ => state.upcoming.first().map_or_else(
                || "[Space] play  [v] view  [/] palette  [?] keys".to_owned(),
                |next| {
                    let title = item_title(&next.item);
                    let artist = next.item.artists_display();
                    if artist.is_empty() {
                        format!("next · {title}")
                    } else {
                        format!("next · {title} — {artist}")
                    }
                },
            ),
        };
        render_footer_line(
            frame,
            Rect::new(area.x, area.y + 2, area.width, 1),
            state,
            now,
            &row2_hint,
            false,
            tokens,
        );
    }

    // Row 3 (optional if height >= 4): subtle keyhint whisper.
    if area.height >= 4 {
        let hint = truncate_display(
            "[Space] play  [n/N] track  [-/+] vol  [?] keys",
            area.width as usize,
        );
        render_line(
            frame,
            area.x,
            area.y + 3,
            area.width,
            Line::styled(hint, Style::default().fg(tokens.fg_muted)),
        );
    }
}

fn render_strip_row0(
    frame: &mut Frame,
    area: Rect,
    state: &AppState,
    elapsed_ms: u64,
    duration_ms: u64,
    tokens: &ThemeTokens,
) {
    let w = area.width as usize;
    if w == 0 {
        return;
    }

    let (icon, icon_style) = match &state.session {
        SessionState::Connecting => ("◌", Style::default().fg(tokens.fg_muted)),
        SessionState::Unpaired => ("○", Style::default().fg(tokens.fg_muted)),
        SessionState::SetupNeeded(_) => ("!", Style::default().fg(tokens.accent)),
        SessionState::PairedIdle => ("○", Style::default().fg(tokens.fg_muted)),
        SessionState::Active => match state.status {
            PlaybackStatus::Playing => (
                "●",
                Style::default()
                    .fg(tokens.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            PlaybackStatus::Paused => ("○", Style::default().fg(tokens.fg_secondary)),
            PlaybackStatus::Idle => ("○", Style::default().fg(tokens.fg_muted)),
        },
    };

    let headline = match &state.session {
        SessionState::SetupNeeded(msg) => format!("setup: {msg}"),
        SessionState::Unpaired => format!("pair \"{}\"", state.device_name),
        _ => match state.current_item.as_ref() {
            Some(item) => {
                let title = item_title(item);
                let artist = item.artists_display();
                if artist.is_empty() || w < 24 {
                    title
                } else {
                    format!("{title} — {artist}")
                }
            }
            None if state.session == SessionState::PairedIdle => "standby [A]".to_owned(),
            None if state.session == SessionState::Connecting => "connecting…".to_owned(),
            None => "nullwave".to_owned(),
        },
    };

    let right_text = if state.current_item.is_some() {
        let vol = state.volume.volume.min(100);
        if w >= 36 {
            format!(
                "{}/{}  {vol}%",
                format_ms(elapsed_ms),
                format_ms(duration_ms)
            )
        } else if w >= 24 {
            format!("{}/{}", format_ms(elapsed_ms), format_ms(duration_ms))
        } else if w >= 16 {
            format!("{vol}%")
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    let right_cols = if right_text.is_empty() {
        0
    } else {
        display_width(&right_text) + 1
    };
    let left_budget = w.saturating_sub(right_cols);
    let prefix = if left_budget >= 3 {
        format!("{icon} ")
    } else {
        icon.to_owned()
    };
    let prefix_cols = display_width(&prefix);
    let fitted_headline = truncate_display(&headline, left_budget.saturating_sub(prefix_cols));
    let used_left = prefix_cols + display_width(&fitted_headline);

    let mut spans = vec![
        Span::styled(truncate_display(&prefix, left_budget), icon_style),
        Span::styled(
            fitted_headline,
            Style::default()
                .fg(tokens.fg_primary)
                .add_modifier(Modifier::BOLD),
        ),
    ];

    if right_cols > 0 {
        let gap = w.saturating_sub(used_left + display_width(&right_text));
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(
            right_text,
            Style::default().fg(tokens.fg_muted),
        ));
    }

    render_line(frame, area.x, area.y, area.width, Line::from(spans));
}
