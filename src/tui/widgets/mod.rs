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

/// Fits `prefix + value + cursor` within `max_cols`, keeping `prefix` and `cursor` visible and
/// showing trailing graphemes of `value` prefixed by `…` when `value` overflows.
pub fn tail_truncate_input(prefix: &str, value: &str, cursor: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    let prefix_cols = display_width(prefix);
    let cursor_cols = display_width(cursor);
    let fixed_cols = prefix_cols.saturating_add(cursor_cols);
    if max_cols < fixed_cols {
        return truncate_display(&format!("{prefix}{value}{cursor}"), max_cols);
    }

    let value_budget = max_cols - fixed_cols;
    let value_span = Span::raw(value);
    let graphemes: Vec<&str> = value_span
        .styled_graphemes(Style::default())
        .map(|g| g.symbol)
        .collect();
    let value_cols: usize = graphemes.iter().map(|g| grapheme_cols(g)).sum();
    if value_cols <= value_budget {
        let mut out = String::with_capacity(prefix.len() + value.len() + cursor.len());
        out.push_str(prefix);
        for g in graphemes {
            out.push_str(g);
        }
        out.push_str(cursor);
        return out;
    }

    if value_budget == 0 {
        return format!("{prefix}{cursor}");
    }

    let tail_budget = value_budget - 1;
    let mut start_idx = graphemes.len();
    let mut used = 0usize;
    for (idx, g) in graphemes.iter().enumerate().rev() {
        let w = grapheme_cols(g);
        if tail_budget == 0 || used.saturating_add(w) > tail_budget {
            break;
        }
        used = used.saturating_add(w);
        start_idx = idx;
    }

    let mut out = String::with_capacity(prefix.len() + 3 + value.len() + cursor.len());
    out.push_str(prefix);
    out.push('…');
    for g in &graphemes[start_idx..] {
        out.push_str(g);
    }
    out.push_str(cursor);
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

pub(crate) fn volume_label(volume: u8, is_muted: bool) -> String {
    if is_muted {
        "MUTE".to_owned()
    } else {
        format!("{}%", volume.min(100))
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
    format!("{bar} {}", volume_label(clamped, is_muted))
}

pub(crate) fn scroll_offset(total: usize, visible: usize, selected: usize) -> usize {
    if total == 0 || visible == 0 {
        return 0;
    }
    let sel = selected.min(total - 1);
    if total <= visible || sel < visible / 2 {
        0
    } else {
        (sel - visible / 2).min(total - visible)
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
            PlaybackStatus::Buffering => {
                ("◌ buffering", Style::default().fg(tokens.fg_secondary))
            }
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
    let offset = scroll_offset(total, visible, selected);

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
    let right_w = display_width(right);
    let right_cols = if right.is_empty() || total_cols <= display_width(prefix) + right_w + 4 {
        0
    } else {
        right_w + 2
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
            .saturating_sub(right_w);
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(
            right.to_owned(),
            Style::default().fg(tokens.fg_muted),
        ));
    }

    render_line(frame, x, y, total_cols as u16, Line::from(spans));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assets::palette::Rgb;
    use crate::config::ThemeMode;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn tail_truncate_input_keeps_prefix_cursor_and_trailing_graphemes() {
        assert_eq!(tail_truncate_input("> ", "abc", "▏", 0), "");
        assert_eq!(tail_truncate_input("> ", "abc", "▏", 2), ">…");
        assert_eq!(tail_truncate_input("> ", "abc", "▏", 3), "> ▏");
        assert_eq!(tail_truncate_input("> ", "abc", "▏", 4), "> …▏");
        assert_eq!(tail_truncate_input("> ", "abc", "▏", 5), "> …c▏");
        assert_eq!(tail_truncate_input("> ", "abc", "▏", 6), "> abc▏");
        assert_eq!(tail_truncate_input("> ", "abc", "▏", 20), "> abc▏");

        // Wide CJK/emoji and combining marks never split graphemes or exceed max_cols.
        let cjk = "東京フラッシュ";
        assert_eq!(tail_truncate_input("> ", cjk, "▏", 10), "> …ッシュ▏");
        assert_eq!(tail_truncate_input("> ", cjk, "▏", 9), "> …シュ▏");
        assert_eq!(tail_truncate_input("> ", cjk, "▏", 5), "> …▏");

        let combined = "xxcafe\u{0301}";
        assert_eq!(
            tail_truncate_input("Tags: ", combined, "▏", 13),
            "Tags: xxcafe\u{0301}▏"
        );
        assert_eq!(
            tail_truncate_input("Tags: ", combined, "▏", 12),
            "Tags: …cafe\u{0301}▏"
        );
        assert_eq!(
            tail_truncate_input("Tags: ", combined, "▏", 11),
            "Tags: …afe\u{0301}▏"
        );
        let emoji = "prefix👩‍💻";
        assert_eq!(tail_truncate_input("> ", emoji, "▏", 7), "> …x👩‍💻▏");
        assert_eq!(tail_truncate_input("> ", emoji, "▏", 6), "> …👩‍💻▏");
        assert_eq!(tail_truncate_input("> ", emoji, "▏", 5), "> …▏");

        for max_cols in 0..=16 {
            for val in [cjk, combined, emoji] {
                let out = tail_truncate_input("Tags: ", val, "▏", max_cols);
                assert!(
                    display_width(&out) <= max_cols,
                    "`{out}` exceeded max_cols={max_cols}"
                );
            }
        }
    }

    #[test]
    fn render_split_row_measures_right_label_by_display_width() {
        let tokens = ThemeTokens::resolve(ThemeMode::Mono, Rgb::default(), true);
        let mut term = Terminal::new(TestBackend::new(11, 1)).unwrap();
        term.draw(|f| {
            // prefix=2 cols ("  "), right="東京" (display_width=4, byte len=6).
            // 2 + 4 + 4 = 10 < 11 => right fits cleanly on the right!
            render_split_row(
                f,
                0,
                0,
                11,
                "  ",
                Style::default(),
                "Song",
                "",
                "東京",
                false,
                &tokens,
            );
        })
        .unwrap();
        let buf = term.backend().buffer();
        let mut row = String::new();
        let mut skip = 0usize;
        for x in 0..11 {
            let sym = buf[(x, 0)].symbol();
            if skip == 0 {
                row.push_str(sym);
            }
            skip = skip.max(display_width(sym)).saturating_sub(1);
        }
        assert_eq!(row, "  So…  東京");
    }
}
