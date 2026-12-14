pub mod art;
pub mod overlay;
pub mod scrubber;

use ratatui::prelude::*;

use crate::soloist::{EntityEnvelope, PlaybackStatus, QueueEntry, QueueSource, RepeatMode};
use crate::tui::state::{ActivePanel, AppState, SessionState};
use crate::tui::theme::ThemeTokens;

/// Computes terminal display column width using ratatui's grapheme/width rules.
pub fn display_width(s: &str) -> usize {
    Span::raw(s)
        .styled_graphemes(Style::default())
        .map(|g| grapheme_cols(g.symbol))
        .sum()
}

/// Truncates `s` to fit within `max_cols` terminal display columns without splitting UTF-8 or graphemes.
pub fn truncate_display(s: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }

    let span = Span::raw(s);
    let total_cols: usize = span
        .styled_graphemes(Style::default())
        .map(|g| grapheme_cols(g.symbol))
        .sum();

    if total_cols <= max_cols {
        return span
            .styled_graphemes(Style::default())
            .map(|g| g.symbol)
            .collect();
    }

    let budget = max_cols.saturating_sub(1);
    let mut used = 0usize;
    let mut out = String::new();
    for g in span.styled_graphemes(Style::default()) {
        let w = grapheme_cols(g.symbol);
        if used == 0 && budget == 0 {
            break;
        }
        if used.saturating_add(w) > budget {
            break;
        }
        out.push_str(g.symbol);
        used = used.saturating_add(w);
    }
    out.push('…');
    out
}

/// Formats a duration in milliseconds as `m:ss` or `h:mm:ss`.
pub fn format_ms(ms: u64) -> String {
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

fn grapheme_cols(symbol: &str) -> usize {
    let base = Span::raw(symbol).width();
    // Match ratatui's CellWidth adjustment for halfwidth katakana dakuten/handakuten.
    let sound_marks = symbol
        .chars()
        .filter(|c| matches!(*c, '\u{FF9E}' | '\u{FF9F}'))
        .count();
    base.saturating_add(sound_marks)
}

pub(crate) fn playback_ratio(elapsed_ms: u64, duration_ms: u64) -> f64 {
    if duration_ms == 0 {
        0.0
    } else {
        (elapsed_ms as f64 / duration_ms as f64).clamp(0.0, 1.0)
    }
}

pub(crate) fn item_title(item: &EntityEnvelope) -> String {
    let title = item.title();
    if !title.is_empty() {
        return title.to_owned();
    }
    let trimmed = item.uri.trim();
    if trimmed.is_empty() {
        "Unknown".to_owned()
    } else {
        crate::crates_store::parse_spotify_uri(trimmed)
            .map_or_else(|_| trimmed.to_owned(), |u| u.placeholder_name())
    }
}

pub(crate) fn source_badge(source: &QueueSource) -> &'static str {
    match source {
        QueueSource::Queue => "▸",
        QueueSource::Context => "·",
        QueueSource::Autoplay => "~",
        QueueSource::Unknown(_) => "·",
    }
}

pub(crate) fn repeat_label(mode: RepeatMode) -> &'static str {
    match mode {
        RepeatMode::Off => "OFF",
        RepeatMode::Context => "CTX",
        RepeatMode::Track => "TRK",
    }
}

pub(crate) fn volume_meter(volume: u8, is_muted: bool, segments: usize) -> String {
    let clamped = volume.min(100);
    let filled = if is_muted || segments == 0 {
        0
    } else {
        ((usize::from(clamped) * segments + 50) / 100).min(segments)
    };
    let mut bar = String::with_capacity(segments * 3 + 6);
    for idx in 0..segments {
        bar.push(if idx < filled { '▮' } else { '▯' });
    }
    if is_muted {
        format!("{bar} MUTE")
    } else {
        format!("{bar} {clamped}%")
    }
}

pub(crate) fn telemetry_status(state: &AppState, tokens: &ThemeTokens) -> (&'static str, Style) {
    match &state.session {
        SessionState::Connecting => ("◌ connecting", Style::default().fg(tokens.fg_muted)),
        SessionState::Unpaired => ("○ unpaired", Style::default().fg(tokens.fg_muted)),
        SessionState::SetupNeeded(_) => {
            ("! setup needed", Style::default().fg(tokens.fg_secondary))
        }
        SessionState::PairedIdle => (
            "○ standby · [A] activate",
            Style::default().fg(tokens.fg_muted),
        ),
        SessionState::Active => match state.status {
            PlaybackStatus::Playing => (
                "● playing",
                Style::default()
                    .fg(tokens.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            PlaybackStatus::Paused => ("○ paused", Style::default().fg(tokens.fg_secondary)),
            PlaybackStatus::Idle => ("○ idle", Style::default().fg(tokens.fg_muted)),
        },
    }
}

pub(crate) fn render_line(frame: &mut Frame, x: u16, y: u16, width: u16, line: Line<'_>) {
    if width == 0 {
        return;
    }
    let rect = Rect::new(x, y, width, 1).intersection(frame.area());
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    frame.render_widget(line, rect);
}

pub(crate) fn render_hairline_h(frame: &mut Frame, area: Rect, tokens: &ThemeTokens) {
    let rect = area.intersection(frame.area());
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let rule = "─".repeat(rect.width as usize);
    render_line(
        frame,
        rect.x,
        rect.y,
        rect.width,
        Line::styled(rule, Style::default().fg(tokens.hairline)),
    );
}

pub(crate) fn render_hairline_v(frame: &mut Frame, area: Rect, tokens: &ThemeTokens) {
    let rect = area.intersection(frame.area());
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let buf = frame.buffer_mut();
    for y in rect.y..rect.bottom() {
        if let Some(cell) = buf.cell_mut((rect.x, y)) {
            cell.set_symbol("│")
                .set_style(Style::default().fg(tokens.hairline));
        }
    }
}

pub(crate) fn render_footer_line(
    frame: &mut Frame,
    area: Rect,
    state: &AppState,
    now: std::time::Instant,
    default_hint: &str,
    centered: bool,
    tokens: &ThemeTokens,
) {
    let rect = area.intersection(frame.area());
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let max_cols = rect.width as usize;
    let line = if let Some(toast) = state.toast.as_ref().filter(|t| now < t.expires_at) {
        let msg = truncate_display(&format!("▸ {}", toast.text), max_cols);
        Line::styled(msg, Style::default().fg(tokens.accent))
    } else {
        let hint = truncate_display(default_hint, max_cols);
        Line::styled(hint, Style::default().fg(tokens.fg_muted))
    };
    let line = if centered { line.centered() } else { line };
    render_line(frame, rect.x, rect.y, rect.width, line);
}

pub(crate) fn render_panel_list(
    frame: &mut Frame,
    area: Rect,
    state: &AppState,
    tokens: &ThemeTokens,
    indexed: bool,
) {
    let rect = area.intersection(frame.area());
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let total = state.active_list_len();
    if total == 0 {
        let empty_msg = match state.panel {
            ActivePanel::Queue => "Queue is empty — press [/] palette or [p] paste",
            ActivePanel::History => "No playback history yet",
            ActivePanel::Crates => "No crates saved — press [b] to bookmark",
        };
        render_line(
            frame,
            rect.x,
            rect.y,
            rect.width,
            Line::styled(
                truncate_display(empty_msg, rect.width as usize),
                Style::default().fg(tokens.fg_muted),
            ),
        );
        return;
    }

    let visible = rect.height as usize;
    let selected = state.selected_index.min(total.saturating_sub(1));
    let offset = if total <= visible || selected < visible / 2 {
        0
    } else {
        (selected - visible / 2).min(total - visible)
    };

    for (row_offset, idx) in (offset..total).take(visible).enumerate() {
        let y = rect.y.saturating_add(row_offset as u16);
        let is_sel = idx == selected;
        match state.panel {
            ActivePanel::Queue => {
                render_queue_row(
                    frame,
                    rect.x,
                    y,
                    rect.width,
                    idx,
                    &state.upcoming[idx],
                    is_sel,
                    indexed,
                    tokens,
                );
            }
            ActivePanel::History => {
                render_queue_row(
                    frame,
                    rect.x,
                    y,
                    rect.width,
                    idx,
                    &state.previous[idx],
                    is_sel,
                    indexed,
                    tokens,
                );
            }
            ActivePanel::Crates => {
                render_crate_row(
                    frame,
                    rect.x,
                    y,
                    rect.width,
                    idx,
                    &state.crates.entries()[idx],
                    is_sel,
                    indexed,
                    tokens,
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_queue_row(
    frame: &mut Frame,
    x: u16,
    y: u16,
    width: u16,
    idx: usize,
    entry: &QueueEntry,
    is_sel: bool,
    indexed: bool,
    tokens: &ThemeTokens,
) {
    let w = width as usize;
    let badge = source_badge(&entry.source);
    let prefix = if indexed {
        format!("{}{:02} {badge} ", if is_sel { "›" } else { " " }, idx + 1)
    } else {
        format!("{} {badge} ", if is_sel { "›" } else { " " })
    };
    let dur = entry.item.duration_ms();
    let right = if dur > 0 {
        format_ms(dur)
    } else {
        String::new()
    };
    let title = item_title(&entry.item);
    let artist = entry.item.artists_display();

    let badge_style = if is_sel || entry.source == QueueSource::Queue {
        Style::default().fg(tokens.accent)
    } else {
        Style::default().fg(tokens.fg_muted)
    };

    render_split_row(
        frame,
        x,
        y,
        w,
        &prefix,
        badge_style,
        &title,
        &artist,
        &right,
        is_sel,
        tokens,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_crate_row(
    frame: &mut Frame,
    x: u16,
    y: u16,
    width: u16,
    idx: usize,
    entry: &crate::crates_store::CrateEntry,
    is_sel: bool,
    indexed: bool,
    tokens: &ThemeTokens,
) {
    let w = width as usize;
    let prefix = if indexed {
        format!("{}{:02} ◆ ", if is_sel { "›" } else { " " }, idx + 1)
    } else {
        format!("{} ◆ ", if is_sel { "›" } else { " " })
    };
    let kind = match entry.kind {
        crate::crates_store::EntityKind::Album => "ALB",
        crate::crates_store::EntityKind::Track => "TRK",
        crate::crates_store::EntityKind::Playlist => "PLS",
        crate::crates_store::EntityKind::Episode => "EPD",
        crate::crates_store::EntityKind::Show => "SHW",
        crate::crates_store::EntityKind::Artist => "ART",
    };
    let title = if entry.name.trim().is_empty() {
        entry.uri.as_str()
    } else {
        entry.name.as_str()
    };
    let prefix_style = if is_sel {
        Style::default().fg(tokens.accent)
    } else {
        Style::default().fg(tokens.fg_muted)
    };

    render_split_row(
        frame,
        x,
        y,
        w,
        &prefix,
        prefix_style,
        title,
        &entry.subtitle,
        kind,
        is_sel,
        tokens,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_split_row(
    frame: &mut Frame,
    x: u16,
    y: u16,
    total_cols: usize,
    prefix: &str,
    prefix_style: Style,
    primary: &str,
    secondary: &str,
    right: &str,
    is_sel: bool,
    tokens: &ThemeTokens,
) {
    if total_cols == 0 {
        return;
    }
    let right_cols = if right.is_empty() || total_cols <= display_width(prefix) + right.len() + 4 {
        0
    } else {
        display_width(right) + 2
    };
    let left_budget = total_cols.saturating_sub(right_cols);
    let prefix_text = truncate_display(prefix, left_budget);
    let prefix_cols = display_width(&prefix_text);
    let text_budget = left_budget.saturating_sub(prefix_cols);

    let primary_fitted = truncate_display(primary, text_budget);
    let primary_cols = display_width(&primary_fitted);
    let rem = text_budget.saturating_sub(primary_cols);

    let primary_style = if is_sel {
        Style::default()
            .fg(tokens.fg_primary)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(tokens.fg_primary)
    };
    let secondary_style = if is_sel {
        Style::default().fg(tokens.fg_secondary)
    } else {
        Style::default().fg(tokens.fg_muted)
    };

    let mut label_cols = primary_cols;
    let mut spans = vec![
        Span::styled(prefix_text, prefix_style),
        Span::styled(primary_fitted, primary_style),
    ];
    if !secondary.is_empty() && display_width(primary) <= text_budget && rem >= 4 {
        let tail = truncate_display(secondary, rem - 3);
        label_cols += 3 + display_width(&tail);
        spans.push(Span::styled(" — ", secondary_style));
        spans.push(Span::styled(tail, secondary_style));
    }

    if right_cols > 0 {
        let gap = total_cols
            .saturating_sub(prefix_cols)
            .saturating_sub(label_cols)
            .saturating_sub(display_width(right));
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(
            right.to_owned(),
            Style::default().fg(tokens.fg_muted),
        ));
    }

    render_line(frame, x, y, total_cols as u16, Line::from(spans));
}
