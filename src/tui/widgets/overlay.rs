use ratatui::prelude::*;
use ratatui::widgets::{Block, BorderType, Borders, Clear};

use crate::crates_store::{EntityKind, parse_spotify_uri};
use crate::tui::state::{AppState, ModalState, normalize_bookmark_target};
use crate::tui::theme::ThemeTokens;
use crate::tui::widgets::{
    display_width, item_title, render_hairline_h, render_line, scroll_offset, tail_truncate_input,
    truncate_display,
};

/// Renders the active floating modal overlay centered over `area`.
pub fn render_modal(frame: &mut Frame, area: Rect, state: &AppState, tokens: &ThemeTokens) {
    let area = area.intersection(frame.area());
    if area.width == 0 || area.height == 0 || state.modal == ModalState::None {
        return;
    }

    let (title, desired_w, desired_h) = match &state.modal {
        ModalState::None => return,
        ModalState::QuickPalette { .. } => (" / Quick Palette ", 68, 16),
        ModalState::Bookmark { .. } => (" b Bookmark to Crates ", 60, 10),
        ModalState::Paste { .. } => (" p Paste Spotify URL or URI ", 64, 9),
        ModalState::Help => (" ? Keybindings ", 64, 17),
        ModalState::QuitConfirm => (" Q Stop Soloist Daemon? ", 68, 7),
    };

    let modal_rect = centered_rect(area, desired_w, desired_h);
    frame.render_widget(Clear, modal_rect);

    if modal_rect.width < 4 || modal_rect.height < 3 {
        frame.render_widget(
            Block::default().style(Style::default().bg(tokens.bg).fg(tokens.fg_primary)),
            modal_rect,
        );
        render_line(
            frame,
            modal_rect.x,
            modal_rect.y,
            modal_rect.width,
            Line::styled(
                truncate_display(title.trim(), modal_rect.width as usize),
                Style::default()
                    .bg(tokens.bg)
                    .fg(tokens.fg_primary)
                    .add_modifier(Modifier::BOLD),
            ),
        );
        return;
    }

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
        .border_style(Style::default().fg(tokens.hairline))
        .title(Span::styled(
            truncate_display(title, modal_rect.width.saturating_sub(2) as usize),
            Style::default()
                .fg(tokens.fg_primary)
                .add_modifier(Modifier::BOLD),
        ))
        .style(Style::default().bg(tokens.bg).fg(tokens.fg_primary));

    let inner = block.inner(modal_rect);
    frame.render_widget(block, modal_rect);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    match &state.modal {
        ModalState::None => {}
        ModalState::QuickPalette { query, selected } => {
            render_quick_palette(frame, inner, state, query, *selected, tokens);
        }
        ModalState::Bookmark {
            kind_context,
            tags_input,
        } => {
            render_bookmark(frame, inner, state, *kind_context, tags_input, tokens);
        }
        ModalState::Paste { input, error } => {
            render_paste(frame, inner, input, error.as_deref(), tokens);
        }
        ModalState::Help => {
            render_help(frame, inner, tokens);
        }
        ModalState::QuitConfirm => {
            render_quit_confirm(frame, inner, state, tokens);
        }
    }
}

fn centered_rect(area: Rect, desired_w: u16, desired_h: u16) -> Rect {
    let max_w = if area.width > 8 {
        area.width.saturating_sub(2)
    } else {
        area.width
    };
    let max_h = if area.height > 4 {
        area.height.saturating_sub(2)
    } else {
        area.height
    };
    let w = desired_w.min(max_w).max(area.width.min(1));
    let h = desired_h.min(max_h).max(area.height.min(1));
    let x = area.x.saturating_add(area.width.saturating_sub(w) / 2);
    let y = area.y.saturating_add(area.height.saturating_sub(h) / 2);
    Rect::new(x, y, w, h)
}

fn render_quick_palette(
    frame: &mut Frame,
    inner: Rect,
    state: &AppState,
    query: &str,
    selected: usize,
    tokens: &ThemeTokens,
) {
    let w = inner.width as usize;
    let prompt = tail_truncate_input("> ", query, "▏", w);
    render_line(
        frame,
        inner.x,
        inner.y,
        inner.width,
        Line::styled(prompt, Style::default().fg(tokens.accent)),
    );

    if inner.height == 1 {
        return;
    }

    let mut list_start_y = inner.y + 1;
    let footer_reserved = u16::from(inner.height >= 4);
    if inner.height >= 3 {
        render_hairline_h(
            frame,
            Rect::new(inner.x, list_start_y, inner.width, 1),
            tokens,
        );
        list_start_y += 1;
    }

    let list_h = inner
        .bottom()
        .saturating_sub(list_start_y)
        .saturating_sub(footer_reserved) as usize;
    let items = state.palette_items(query);

    if list_h > 0 {
        if items.is_empty() {
            let empty_hint = if query.trim().is_empty() {
                "No crates, queue, or history items yet"
            } else {
                "No matches — Enter plays URI · Ctrl+A queues track"
            };
            render_line(
                frame,
                inner.x,
                list_start_y,
                inner.width,
                Line::styled(
                    truncate_display(empty_hint, w),
                    Style::default().fg(tokens.fg_muted),
                ),
            );
        } else {
            let sel = selected.min(items.len().saturating_sub(1));
            let offset = scroll_offset(items.len(), list_h, sel);

            for (row, idx) in (offset..items.len()).take(list_h).enumerate() {
                let item = &items[idx];
                let is_sel = idx == sel;
                let y = list_start_y.saturating_add(row as u16);
                let marker = if is_sel { "▸ " } else { "  " };
                let kind_badge = format!("[{}] ", item.kind);
                let label = if item.subtitle.is_empty() {
                    item.title.clone()
                } else {
                    format!("{} — {}", item.title, item.subtitle)
                };
                let prefix_cols = display_width(marker) + display_width(&kind_badge);
                let fitted = truncate_display(&label, w.saturating_sub(prefix_cols));

                let marker_style = if is_sel {
                    Style::default().fg(tokens.accent)
                } else {
                    Style::default().fg(tokens.fg_muted)
                };
                let title_style = if is_sel {
                    Style::default()
                        .fg(tokens.fg_primary)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(tokens.fg_primary)
                };

                render_line(
                    frame,
                    inner.x,
                    y,
                    inner.width,
                    Line::from(vec![
                        Span::styled(truncate_display(marker, w), marker_style),
                        Span::styled(
                            truncate_display(&kind_badge, w.saturating_sub(display_width(marker))),
                            Style::default().fg(tokens.fg_muted),
                        ),
                        Span::styled(fitted, title_style),
                    ]),
                );
            }
        }
    }

    if footer_reserved > 0 {
        let hint = truncate_display("Enter play · Ctrl+A queue · ↑/↓ select · Esc close", w);
        render_line(
            frame,
            inner.x,
            inner.bottom().saturating_sub(1),
            inner.width,
            Line::styled(hint, Style::default().fg(tokens.fg_muted)),
        );
    }
}

fn render_bookmark(
    frame: &mut Frame,
    inner: Rect,
    state: &AppState,
    kind_context: bool,
    tags_input: &str,
    tokens: &ThemeTokens,
) {
    let w = inner.width as usize;
    let (has_track, has_context) = state.bookmark_targets();
    let effective_context = normalize_bookmark_target(has_track, has_context, kind_context);

    let track_label = state
        .current_item
        .as_ref()
        .filter(|i| parse_spotify_uri(&i.uri).is_ok())
        .map_or_else(|| "none".to_owned(), item_title);
    let ctx_label = state
        .context
        .as_ref()
        .and_then(|c| parse_spotify_uri(&c.uri).ok())
        .map_or_else(
            || "none".to_owned(),
            |parsed| {
                if matches!(parsed.kind, EntityKind::Album | EntityKind::Show)
                    && let Some(name) = state.current_item.as_ref().and_then(|i| i.album_name())
                {
                    format!("{}: {name}", parsed.kind)
                } else {
                    format!("{}: {parsed}", parsed.kind)
                }
            },
        );

    let rows: [(String, Style); 5] = [
        (
            truncate_display(
                &format!(
                    "{} Track: {track_label}",
                    if !effective_context && has_track {
                        "●"
                    } else {
                        "○"
                    }
                ),
                w,
            ),
            if !effective_context && has_track {
                Style::default()
                    .fg(tokens.accent)
                    .add_modifier(Modifier::BOLD)
            } else if has_track {
                Style::default().fg(tokens.fg_secondary)
            } else {
                Style::default().fg(tokens.fg_muted)
            },
        ),
        (
            truncate_display(
                &format!(
                    "{} Context: {ctx_label}",
                    if effective_context && has_context {
                        "●"
                    } else {
                        "○"
                    }
                ),
                w,
            ),
            if effective_context && has_context {
                Style::default()
                    .fg(tokens.accent)
                    .add_modifier(Modifier::BOLD)
            } else if has_context {
                Style::default().fg(tokens.fg_secondary)
            } else {
                Style::default().fg(tokens.fg_muted)
            },
        ),
        (String::new(), Style::default()),
        (
            tail_truncate_input("Tags: ", tags_input, "▏", w),
            Style::default().fg(tokens.fg_primary),
        ),
        (
            truncate_display("Tab switch target · Enter save · Esc cancel", w),
            Style::default().fg(tokens.fg_muted),
        ),
    ];

    for (idx, (text, style)) in rows.into_iter().enumerate() {
        let y = inner.y.saturating_add(idx as u16);
        if y >= inner.bottom() {
            break;
        }
        render_line(frame, inner.x, y, inner.width, Line::styled(text, style));
    }
}

fn render_paste(
    frame: &mut Frame,
    inner: Rect,
    input: &str,
    error: Option<&str>,
    tokens: &ThemeTokens,
) {
    let w = inner.width as usize;
    render_line(
        frame,
        inner.x,
        inner.y,
        inner.width,
        Line::styled(
            tail_truncate_input("> ", input, "▏", w),
            Style::default().fg(tokens.accent),
        ),
    );

    if inner.height >= 3 {
        let (msg, style) = if let Some(err) = error {
            (
                format!("! {err}"),
                Style::default()
                    .fg(tokens.accent)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            (
                "Accepts open.spotify.com/... or spotify:<kind>:<id>".to_owned(),
                Style::default().fg(tokens.fg_muted),
            )
        };
        render_line(
            frame,
            inner.x,
            inner.y + 2,
            inner.width,
            Line::styled(truncate_display(&msg, w), style),
        );
    }

    if inner.height >= 4 {
        render_line(
            frame,
            inner.x,
            inner.bottom().saturating_sub(1),
            inner.width,
            Line::styled(
                truncate_display("Enter play · Ctrl+A queue track · Esc cancel", w),
                Style::default().fg(tokens.fg_muted),
            ),
        );
    }
}

fn render_help(frame: &mut Frame, inner: Rect, tokens: &ThemeTokens) {
    const LINES: &[(&str, &str)] = &[
        ("Space", "Play / pause"),
        ("n / N  (>/<)", "Next / previous track"),
        ("h / l  ([/])", "Seek -5s / +5s  (H / L for ±30s)"),
        ("- / +", "Volume -5% / +5%"),
        ("s / r", "Toggle shuffle / cycle repeat"),
        ("v / t", "Cycle view (Signal/Deck/Sleeve) / theme"),
        ("1 / 2 / 3 / Tab", "Switch Queue / History / Crates"),
        ("j / k", "Move selection down / up"),
        ("Enter / P / a", "Step queue or play / standalone / append"),
        ("A / D", "Activate / deactivate Connect device"),
        ("/  b  p", "Quick Palette / Bookmark / Paste URI"),
        ("q / Q", "Quit TUI / Quit & stop managed daemon"),
    ];

    let w = inner.width as usize;
    let footer_reserved = u16::from(inner.height >= 3);
    let max_rows = inner.height.saturating_sub(footer_reserved) as usize;

    for (idx, &(keys, desc)) in LINES.iter().take(max_rows).enumerate() {
        let y = inner.y.saturating_add(idx as u16);
        let key_col = format!("{keys:<16}");
        let key_str = truncate_display(&key_col, w);
        let rem = w.saturating_sub(display_width(&key_str));
        let desc_str = truncate_display(desc, rem);
        render_line(
            frame,
            inner.x,
            y,
            inner.width,
            Line::from(vec![
                Span::styled(key_str, Style::default().fg(tokens.accent)),
                Span::styled(desc_str, Style::default().fg(tokens.fg_secondary)),
            ]),
        );
    }

    if footer_reserved > 0 {
        render_line(
            frame,
            inner.x,
            inner.bottom().saturating_sub(1),
            inner.width,
            Line::styled(
                truncate_display("Press ?, q, Enter, or Esc to close", w),
                Style::default().fg(tokens.fg_muted),
            ),
        );
    }
}

fn render_quit_confirm(frame: &mut Frame, inner: Rect, state: &AppState, tokens: &ThemeTokens) {
    let w = inner.width as usize;
    let msg = format!(
        "nullwave started Soloist for \"{}\". Stop daemon on exit?",
        state.device_name
    );
    render_line(
        frame,
        inner.x,
        inner.y,
        inner.width,
        Line::styled(
            truncate_display(&msg, w),
            Style::default().fg(tokens.fg_secondary),
        ),
    );

    if inner.height >= 3 {
        render_line(
            frame,
            inner.x,
            inner.bottom().saturating_sub(1),
            inner.width,
            Line::styled(
                truncate_display(
                    "[y] Stop & quit  ·  [q] Keep playing & quit  ·  [n/Esc] Cancel",
                    w,
                ),
                Style::default().fg(tokens.accent),
            ),
        );
    }
}
