use std::time::Instant;

use ratatui::prelude::*;

use crate::tui::state::{AppState, SessionState};
use crate::tui::theme::ThemeTokens;
use crate::tui::views::track_meta_lines;
use crate::tui::widgets::{
    art, item_title, playback_ratio, render_footer_line, render_line, scrubber, telemetry_status,
    truncate_display,
};

pub(super) fn render(
    frame: &mut Frame,
    area: Rect,
    state: &mut AppState,
    now: Instant,
    tokens: &ThemeTokens,
) {
    let area = area.intersection(frame.area());
    if area.width == 0 || area.height < 6 {
        return;
    }

    let pad = (area.width / 12).max(2).min(area.width / 4);
    let inner = Rect::new(
        area.x.saturating_add(pad),
        area.y,
        area.width.saturating_sub(pad * 2),
        area.height,
    );
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    // Whisper top-right status indicator without heavy chrome.
    let (status_txt, status_style) = telemetry_status(state, tokens);
    let top_status = format!("{status_txt} · {}%", state.volume.volume.min(100));
    render_line(
        frame,
        inner.x,
        inner.y,
        inner.width,
        Line::styled(
            truncate_display(&top_status, inner.width as usize),
            status_style,
        )
        .right_aligned(),
    );

    let footer_y = inner.bottom().saturating_sub(1);
    let bar_y = footer_y.saturating_sub(3);
    let content_top = inner.y.saturating_add(1);
    let content_h = bar_y.saturating_sub(content_top);

    if content_h >= 4 {
        // Reserve ~5-7 rows for centered title, artist/album, whispered next-up stage, and breathing room.
        let meta_rows = if content_h >= 12 { 7u16 } else { 4u16 };
        let art_max_h = content_h.saturating_sub(meta_rows).max(3);
        let art_w = art_max_h.saturating_mul(2).min(inner.width).min(42);
        let art_x = inner
            .x
            .saturating_add(inner.width.saturating_sub(art_w) / 2);
        let art_rect = Rect::new(art_x, content_top, art_w, art_max_h);
        art::render_bracketed_art(frame, art_rect, state, tokens, false);

        let mut y = art_rect.bottom().saturating_add(1);
        let (title, subtitle, _) = track_meta_lines(state);
        let w = inner.width as usize;

        if y < bar_y {
            render_line(
                frame,
                inner.x,
                y,
                inner.width,
                Line::styled(
                    truncate_display(&title, w),
                    Style::default()
                        .fg(tokens.fg_primary)
                        .add_modifier(Modifier::BOLD),
                )
                .centered(),
            );
            y += 1;
        }
        if y < bar_y && !subtitle.is_empty() {
            render_line(
                frame,
                inner.x,
                y,
                inner.width,
                Line::styled(
                    truncate_display(&subtitle, w),
                    Style::default().fg(tokens.fg_secondary),
                )
                .centered(),
            );
            y += 1;
        }

        // Calm central stage: whispered upcoming preview (future v2 synced lyrics stage).
        y = y.saturating_add(1);
        if state.session == SessionState::PairedIdle && y < bar_y {
            render_line(
                frame,
                inner.x,
                y,
                inner.width,
                Line::styled(
                    truncate_display("standby · [A] activate device", w),
                    Style::default().fg(tokens.fg_muted),
                )
                .centered(),
            );
        } else {
            for entry in state.upcoming.iter().take(2) {
                if y >= bar_y {
                    break;
                }
                let next_title = item_title(&entry.item);
                let next_artist = entry.item.artists_display();
                let line = if next_artist.is_empty() {
                    format!("next · {next_title}")
                } else {
                    format!("next · {next_title} — {next_artist}")
                };
                render_line(
                    frame,
                    inner.x,
                    y,
                    inner.width,
                    Line::styled(
                        truncate_display(&line, w),
                        Style::default().fg(tokens.fg_muted),
                    )
                    .centered(),
                );
                y += 1;
            }
        }
    }

    if bar_y > inner.y {
        let elapsed_ms = state.current_position_ms(now);
        let duration_ms = state.current_item.as_ref().map_or(0, |i| i.duration_ms());
        let ratio = playback_ratio(elapsed_ms, duration_ms);
        let bar_w = inner.width.min(58);
        let bar_x = inner
            .x
            .saturating_add(inner.width.saturating_sub(bar_w) / 2);
        scrubber::render_sleeve_bar(
            frame,
            Rect::new(bar_x, bar_y, bar_w, 2),
            ratio,
            elapsed_ms,
            duration_ms,
            tokens,
        );
    }

    render_footer_line(
        frame,
        Rect::new(inner.x, footer_y, inner.width, 1),
        state,
        now,
        "[v] view   [/] palette   [b] crate   [?] keys",
        true,
        tokens,
    );
}
