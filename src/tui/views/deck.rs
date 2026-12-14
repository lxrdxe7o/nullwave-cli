use std::time::Instant;

use ratatui::prelude::*;

use crate::soloist::PlaybackStatus;
use crate::tui::state::{AppState, SessionState};
use crate::tui::theme::ThemeTokens;
use crate::tui::views::{
    horizontal_inset, render_panel_tabs, render_section_divider, render_split_bar,
    split_stage_columns, track_meta_lines,
};
use crate::tui::widgets::{
    art, format_ms, playback_ratio, render_footer_line, render_hairline_v, render_line,
    render_panel_list, repeat_label, scrubber, truncate_display, volume_meter,
};

pub(super) fn render(
    frame: &mut Frame,
    area: Rect,
    state: &mut AppState,
    now: Instant,
    tokens: &ThemeTokens,
) {
    let area = horizontal_inset(area.intersection(frame.area()), 1);
    if area.width == 0 || area.height < 7 {
        return;
    }

    render_hardware_header(
        frame,
        Rect::new(area.x, area.y, area.width, 1),
        state,
        tokens,
    );
    render_section_divider(frame, area.x, area.y + 1, area.width, tokens);

    let footer_y = area.bottom().saturating_sub(1);
    let wave_h = if area.height >= 13 { 3u16 } else { 2u16 };
    let wave_y = footer_y.saturating_sub(wave_h);
    let stage_top = area.y + 2;
    let stage_h = wave_y.saturating_sub(stage_top);

    if stage_h > 0 {
        render_hardware_stage(
            frame,
            Rect::new(area.x, stage_top, area.width, stage_h),
            state,
            tokens,
        );
    }

    let elapsed_ms = state.current_position_ms(now);
    let duration_ms = state.current_item.as_ref().map_or(0, |i| i.duration_ms());
    let ratio = playback_ratio(elapsed_ms, duration_ms);
    let seed_uri = state.current_item.as_ref().map_or("", |i| i.uri.as_str());

    if wave_y >= stage_top {
        scrubber::render_deck_waveform(
            frame,
            Rect::new(area.x, wave_y, area.width, wave_h),
            ratio,
            seed_uri,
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
        "[SPC] PLAY  [h/l] SEEK  [-/+] VOL  [1-3] BANK  [v] VIEW  [/] JUMP  [?] HELP",
        false,
        tokens,
    );
}

fn render_hardware_header(frame: &mut Frame, area: Rect, state: &AppState, tokens: &ThemeTokens) {
    let (pill, pill_style) = match &state.session {
        SessionState::Connecting => ("CONN", Style::default().fg(tokens.fg_muted)),
        SessionState::Unpaired => ("PAIR", Style::default().fg(tokens.fg_muted)),
        SessionState::SetupNeeded(_) => ("SETUP", Style::default().fg(tokens.fg_secondary)),
        SessionState::PairedIdle => ("STBY [A]", Style::default().fg(tokens.fg_muted)),
        SessionState::Active => match state.status {
            PlaybackStatus::Playing => (
                "PLAY",
                Style::default()
                    .fg(tokens.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            PlaybackStatus::Paused => ("PAUSE", Style::default().fg(tokens.fg_secondary)),
            PlaybackStatus::Idle => ("IDLE", Style::default().fg(tokens.fg_muted)),
        },
    };

    let mut left = vec![
        Span::styled(
            format!("nullwave · {}", state.device_name),
            Style::default()
                .fg(tokens.fg_primary)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(pill, pill_style),
    ];
    if let Some(warning) = state.expiry_warning.as_deref() {
        left.push(Span::styled(
            format!("  ! {warning}"),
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
            format!(
                "VOL {}",
                volume_meter(state.volume.volume, state.volume.is_muted, 8)
            ),
            Style::default().fg(tokens.fg_secondary),
        ),
    ];

    render_split_bar(frame, area, left, right);
}

fn render_hardware_stage(
    frame: &mut Frame,
    stage: Rect,
    state: &mut AppState,
    tokens: &ThemeTokens,
) {
    let (art_rect, right_rect) = split_stage_columns(stage, 3);

    if art_rect.width > 0 && art_rect.height > 0 {
        art::render_bracketed_art(frame, art_rect, state, tokens, false);
        let div_x = art_rect.right().saturating_add(1);
        if div_x < right_rect.x {
            render_hairline_v(frame, Rect::new(div_x, stage.y, 1, stage.height), tokens);
        }
    }

    if right_rect.width == 0 || right_rect.height == 0 {
        return;
    }

    let (title, subtitle, speed_badge) = track_meta_lines(state);
    let dur = state.current_item.as_ref().map_or(0, |i| i.duration_ms());
    let dur_label = (dur > 0).then(|| format_ms(dur));
    let mut y = right_rect.y;
    let rw = right_rect.width as usize;

    let right_spans = match (speed_badge, dur_label) {
        (Some(spd), Some(d)) => vec![
            Span::styled(spd, Style::default().fg(tokens.accent)),
            Span::raw(" "),
            Span::styled(d, Style::default().fg(tokens.fg_muted)),
        ],
        (Some(spd), None) => vec![Span::styled(spd, Style::default().fg(tokens.accent))],
        (None, Some(d)) => vec![Span::styled(d, Style::default().fg(tokens.fg_muted))],
        (None, None) => Vec::new(),
    };
    render_split_bar(
        frame,
        Rect::new(right_rect.x, y, right_rect.width, 1),
        vec![Span::styled(
            title,
            Style::default()
                .fg(tokens.fg_primary)
                .add_modifier(Modifier::BOLD),
        )],
        right_spans,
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

    if y < right_rect.bottom() {
        render_section_divider(frame, right_rect.x, y, right_rect.width, tokens);
        y += 1;
    }

    if y < right_rect.bottom() {
        let q_tab = format!("[1] Q ({})", state.upcoming.len());
        let h_tab = format!("[2] H ({})", state.previous.len());
        let c_tab = format!("[3] C ({})", state.crates.entries().len());
        render_panel_tabs(
            frame,
            Rect::new(right_rect.x, y, right_rect.width, 1),
            state.panel,
            [&q_tab, &h_tab, &c_tab],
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
        render_panel_list(frame, list_rect, state, tokens, true);
    }
}
