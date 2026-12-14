use std::time::Instant;

use ratatui::prelude::*;

use crate::tui::state::AppState;
use crate::tui::theme::ThemeTokens;
use crate::tui::views::{
    horizontal_inset, render_panel_tabs, render_section_divider, render_split_bar,
    split_stage_columns, track_meta_lines,
};
use crate::tui::widgets::{
    art, playback_ratio, render_footer_line, render_line, render_panel_list, repeat_label,
    scrubber, telemetry_status, truncate_display, volume_meter,
};

pub(super) fn render(
    frame: &mut Frame,
    area: Rect,
    state: &mut AppState,
    now: Instant,
    tokens: &ThemeTokens,
) {
    let area = horizontal_inset(area.intersection(frame.area()), 1);
    if area.width == 0 || area.height < 6 {
        return;
    }

    // Row 0: Telemetry strip
    render_telemetry_header(
        frame,
        Rect::new(area.x, area.y, area.width, 1),
        state,
        tokens,
    );
    // Row 1: Hairline divider
    render_section_divider(frame, area.x, area.y + 1, area.width, tokens);

    // Bottom rows: 2-row nullwave scrubber + 1-row footer
    let bottom_h = 3u16;
    let footer_y = area.bottom().saturating_sub(1);
    let scrubber_y = footer_y.saturating_sub(2);
    let stage_top = area.y + 2;
    let stage_bottom = scrubber_y;
    let stage_h = stage_bottom.saturating_sub(stage_top);

    if stage_h > 0 {
        let stage = Rect::new(area.x, stage_top, area.width, stage_h);
        render_stage(frame, stage, state, tokens);
    }

    let elapsed_ms = state.current_position_ms(now);
    let duration_ms = state.current_item.as_ref().map_or(0, |i| i.duration_ms());
    let ratio = playback_ratio(elapsed_ms, duration_ms);
    let phase = now
        .saturating_duration_since(state.started_at)
        .as_secs_f64()
        * 3.4;

    if scrubber_y >= stage_top && bottom_h >= 3 {
        scrubber::render_nullwave_rail(
            frame,
            Rect::new(area.x, scrubber_y, area.width, 2),
            ratio,
            state.is_playing(),
            phase,
            elapsed_ms,
            duration_ms,
            tokens,
        );
    }

    render_footer_line(
        frame,
        Rect::new(area.x, footer_y, area.width, 1),
        state,
        now,
        "[Space] play  [n/N] track  [1-3] rail  [v] view  [/] palette  [b] crate  [?] keys",
        false,
        tokens,
    );
}

fn render_telemetry_header(frame: &mut Frame, area: Rect, state: &AppState, tokens: &ThemeTokens) {
    let (status_text, status_style) = telemetry_status(state, tokens);
    let mut left = vec![
        Span::styled(
            "⌜ nullwave ⌝",
            Style::default()
                .fg(tokens.fg_primary)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(status_text, status_style),
        Span::styled(
            format!(" · {}", state.device_name),
            Style::default().fg(tokens.fg_muted),
        ),
    ];
    if let Some(warning) = state.expiry_warning.as_deref() {
        left.push(Span::styled(
            format!(" · ! {warning}"),
            Style::default().fg(tokens.accent),
        ));
    }

    let shuf_style = if state.options.shuffle {
        Style::default().fg(tokens.accent)
    } else {
        Style::default().fg(tokens.fg_muted)
    };
    let rpt_style = if state.options.repeat != crate::soloist::RepeatMode::Off {
        Style::default().fg(tokens.accent)
    } else {
        Style::default().fg(tokens.fg_muted)
    };
    let right = vec![
        Span::styled(
            if state.options.shuffle {
                "SHUF"
            } else {
                "shuf"
            },
            shuf_style,
        ),
        Span::raw(" "),
        Span::styled(
            format!("RPT:{}", repeat_label(state.options.repeat)),
            rpt_style,
        ),
        Span::raw("  "),
        Span::styled(
            volume_meter(state.volume.volume, state.volume.is_muted, 5),
            Style::default().fg(tokens.fg_secondary),
        ),
    ];

    render_split_bar(frame, area, left, right);
}

fn render_stage(frame: &mut Frame, stage: Rect, state: &mut AppState, tokens: &ThemeTokens) {
    let padded = if stage.height >= 8 {
        Rect::new(stage.x, stage.y + 1, stage.width, stage.height - 2)
    } else {
        stage
    };
    let (art_rect, right_rect) = split_stage_columns(padded, 2);

    if art_rect.width > 0 && art_rect.height > 0 {
        art::render_bracketed_art(frame, art_rect, state, tokens, true);
    }

    if right_rect.width == 0 || right_rect.height == 0 {
        return;
    }

    let (title, subtitle, speed_badge) = track_meta_lines(state);
    let rw = right_rect.width as usize;
    let mut y = right_rect.y;

    let title_text = truncate_display(
        &title,
        rw.saturating_sub(speed_badge.as_ref().map_or(0, |b| b.len() + 2)),
    );
    let mut title_spans = vec![Span::styled(
        title_text,
        Style::default()
            .fg(tokens.fg_primary)
            .add_modifier(Modifier::BOLD),
    )];
    if let Some(badge) = speed_badge {
        title_spans.push(Span::raw("  "));
        title_spans.push(Span::styled(badge, Style::default().fg(tokens.accent)));
    }
    render_line(
        frame,
        right_rect.x,
        y,
        right_rect.width,
        Line::from(title_spans),
    );
    y += 1;

    if y < right_rect.bottom() && !subtitle.is_empty() {
        render_line(
            frame,
            right_rect.x,
            y,
            right_rect.width,
            Line::styled(
                truncate_display(&subtitle, rw),
                Style::default().fg(tokens.fg_secondary),
            ),
        );
        y += 1;
    }

    if y < right_rect.bottom()
        && let Some(ctx) = state.context.as_ref().filter(|c| !c.kind.is_empty())
    {
        render_line(
            frame,
            right_rect.x,
            y,
            right_rect.width,
            Line::styled(
                truncate_display(&format!("context · {}", ctx.kind), rw),
                Style::default().fg(tokens.fg_muted),
            ),
        );
        y += 1;
    }

    if y < right_rect.bottom() {
        render_section_divider(frame, right_rect.x, y, right_rect.width, tokens);
        y += 1;
    }

    if y < right_rect.bottom() {
        render_panel_tabs(
            frame,
            Rect::new(right_rect.x, y, right_rect.width, 1),
            state.panel,
            ["[1] UP NEXT", "[2] HISTORY", "[3] CRATES"],
            tokens,
        );
        y += 1;
    }

    if y < right_rect.bottom() {
        let list_rect = Rect::new(
            right_rect.x,
            y,
            right_rect.width,
            right_rect.bottom().saturating_sub(y),
        );
        render_panel_list(frame, list_rect, state, tokens, false);
    }
}
