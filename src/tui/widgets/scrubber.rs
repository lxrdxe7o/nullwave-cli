use ratatui::prelude::*;

use crate::tui::theme::ThemeTokens;
use crate::tui::widgets::{display_width, format_ms, render_line, truncate_display};

const LEFT_BITS: [u8; 4] = [0x01, 0x02, 0x04, 0x40];
const RIGHT_BITS: [u8; 4] = [0x08, 0x10, 0x20, 0x80];

/// Signature nullwave scrubber: living Braille sine/interference wave when playing, flat null line when paused.
#[allow(clippy::too_many_arguments)]
pub fn render_nullwave_rail(
    frame: &mut Frame,
    area: Rect,
    ratio: f64,
    playing: bool,
    phase: f64,
    elapsed_ms: u64,
    duration_ms: u64,
    tokens: &ThemeTokens,
) {
    let area = area.intersection(frame.area());
    if area.width == 0 || area.height == 0 {
        return;
    }

    let ratio = clamp_ratio(ratio);
    let left_ts = format_ms(elapsed_ms);
    let right_ts = format_ms(duration_ms);
    let (rail_rect, draw_bottom_ts) = if area.height >= 2 {
        (Rect::new(area.x, area.y, area.width, 1), true)
    } else {
        (
            render_inline_timestamps(frame, area, &left_ts, &right_ts, tokens),
            false,
        )
    };

    let w = rail_rect.width as usize;
    if w > 0 {
        let playhead = playhead_col(ratio, w);
        let buf = frame.buffer_mut();
        for col in 0..w {
            let x = rail_rect.x.saturating_add(col as u16);
            let Some(cell) = buf.cell_mut((x, rail_rect.y)) else {
                continue;
            };
            if col < playhead {
                if playing {
                    let left_rows = wave_rows(col * 2, phase);
                    let right_rows = wave_rows(col * 2 + 1, phase);
                    let ch = braille_from_cols(left_rows, right_rows);
                    let mut utf8 = [0u8; 4];
                    cell.set_symbol(ch.encode_utf8(&mut utf8))
                        .set_style(Style::default().fg(tokens.accent));
                } else {
                    cell.set_symbol("─")
                        .set_style(Style::default().fg(tokens.fg_secondary));
                }
            } else if col == playhead {
                let style = if playing {
                    Style::default()
                        .fg(tokens.accent)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(tokens.fg_primary)
                };
                cell.set_symbol("●").set_style(style);
            } else {
                cell.set_symbol("─")
                    .set_style(Style::default().fg(tokens.hairline));
            }
        }
    }

    if draw_bottom_ts {
        render_timestamp_row(
            frame,
            area.x,
            area.y + 1,
            area.width,
            elapsed_ms,
            duration_ms,
            tokens,
        );
    }
}

/// Tactile 2-row deterministic Braille waveform scrubber for Deck view (collapses cleanly to 1 row).
pub fn render_deck_waveform(
    frame: &mut Frame,
    area: Rect,
    ratio: f64,
    seed_uri: &str,
    elapsed_ms: u64,
    duration_ms: u64,
    tokens: &ThemeTokens,
) {
    let area = area.intersection(frame.area());
    if area.width == 0 || area.height == 0 {
        return;
    }

    let ratio = clamp_ratio(ratio);
    let left_ts = format_ms(elapsed_ms);
    let right_ts = format_ms(duration_ms);

    let (wave_area, draw_bottom_ts) = if area.height >= 3 {
        (Rect::new(area.x, area.y, area.width, 2), true)
    } else {
        (
            render_inline_timestamps(frame, area, &left_ts, &right_ts, tokens),
            false,
        )
    };

    let w = wave_area.width as usize;
    if w > 0 {
        let playhead = playhead_col(ratio, w);
        let seed = waveform_seed(seed_uri, duration_ms);
        let levels = generate_waveform_levels(seed, w * 2);
        let buf = frame.buffer_mut();

        if wave_area.height >= 2 {
            let top_y = wave_area.y;
            let bot_y = wave_area.y + 1;
            for col in 0..w {
                let x = wave_area.x.saturating_add(col as u16);
                if col == playhead {
                    let head_style = Style::default()
                        .fg(tokens.fg_primary)
                        .add_modifier(Modifier::BOLD);
                    if let Some(cell) = buf.cell_mut((x, top_y)) {
                        cell.set_symbol("┃").set_style(head_style);
                    }
                    if let Some(cell) = buf.cell_mut((x, bot_y)) {
                        cell.set_symbol("┃").set_style(head_style);
                    }
                    continue;
                }

                let style = if col < playhead {
                    Style::default().fg(tokens.accent)
                } else {
                    Style::default().fg(tokens.fg_muted)
                };
                let l_lvl = levels[col * 2];
                let r_lvl = levels[col * 2 + 1];

                let top_ch = braille_from_cols(
                    bottom_fill_rows(l_lvl.saturating_sub(4)),
                    bottom_fill_rows(r_lvl.saturating_sub(4)),
                );
                let bot_ch = braille_from_cols(
                    bottom_fill_rows(l_lvl.min(4)),
                    bottom_fill_rows(r_lvl.min(4)),
                );

                let mut utf8_top = [0u8; 4];
                let mut utf8_bot = [0u8; 4];
                if let Some(cell) = buf.cell_mut((x, top_y)) {
                    cell.set_symbol(top_ch.encode_utf8(&mut utf8_top))
                        .set_style(style);
                }
                if let Some(cell) = buf.cell_mut((x, bot_y)) {
                    cell.set_symbol(bot_ch.encode_utf8(&mut utf8_bot))
                        .set_style(style);
                }
            }
        } else {
            let y = wave_area.y;
            for col in 0..w {
                let x = wave_area.x.saturating_add(col as u16);
                let Some(cell) = buf.cell_mut((x, y)) else {
                    continue;
                };
                if col == playhead {
                    cell.set_symbol("┃").set_style(
                        Style::default()
                            .fg(tokens.fg_primary)
                            .add_modifier(Modifier::BOLD),
                    );
                    continue;
                }
                let style = if col < playhead {
                    Style::default().fg(tokens.accent)
                } else {
                    Style::default().fg(tokens.fg_muted)
                };
                let l_lvl = levels[col * 2].div_ceil(2).clamp(1, 4);
                let r_lvl = levels[col * 2 + 1].div_ceil(2).clamp(1, 4);
                let ch = braille_from_cols(bottom_fill_rows(l_lvl), bottom_fill_rows(r_lvl));
                let mut utf8 = [0u8; 4];
                cell.set_symbol(ch.encode_utf8(&mut utf8)).set_style(style);
            }
        }
    }

    if draw_bottom_ts {
        render_timestamp_row(
            frame,
            area.x,
            area.y + 2,
            area.width,
            elapsed_ms,
            duration_ms,
            tokens,
        );
    }
}

/// Minimalist hairline scrubber with elapsed/duration readout for Sleeve view.
pub fn render_sleeve_bar(
    frame: &mut Frame,
    area: Rect,
    ratio: f64,
    elapsed_ms: u64,
    duration_ms: u64,
    tokens: &ThemeTokens,
) {
    let area = area.intersection(frame.area());
    if area.width == 0 || area.height == 0 {
        return;
    }

    let ratio = clamp_ratio(ratio);
    let left_ts = format_ms(elapsed_ms);
    let right_ts = format_ms(duration_ms);
    let (rail_rect, draw_bottom_ts) = if area.height >= 2 {
        (Rect::new(area.x, area.y, area.width, 1), true)
    } else {
        (
            render_inline_timestamps(frame, area, &left_ts, &right_ts, tokens),
            false,
        )
    };

    render_hairline_progress(frame, rail_rect, ratio, true, tokens);

    if draw_bottom_ts {
        let label = truncate_display(&format!("{left_ts} / {right_ts}"), area.width as usize);
        render_line(
            frame,
            area.x,
            area.y + 1,
            area.width,
            Line::styled(label, Style::default().fg(tokens.fg_muted)).centered(),
        );
    }
}

/// Renders a crisp single-row hairline bar (`━━━●─────`) inside `area`.
pub(crate) fn render_hairline_progress(
    frame: &mut Frame,
    area: Rect,
    ratio: f64,
    accent_active: bool,
    tokens: &ThemeTokens,
) {
    let area = area.intersection(frame.area());
    if area.width == 0 || area.height == 0 {
        return;
    }
    let w = area.width as usize;
    let playhead = playhead_col(clamp_ratio(ratio), w);
    let elapsed_style = if accent_active {
        Style::default().fg(tokens.accent)
    } else {
        Style::default().fg(tokens.fg_secondary)
    };
    let buf = frame.buffer_mut();
    for col in 0..w {
        let x = area.x.saturating_add(col as u16);
        let Some(cell) = buf.cell_mut((x, area.y)) else {
            continue;
        };
        if col < playhead {
            cell.set_symbol("━").set_style(elapsed_style);
        } else if col == playhead {
            cell.set_symbol("●")
                .set_style(Style::default().fg(tokens.fg_primary));
        } else {
            cell.set_symbol("─")
                .set_style(Style::default().fg(tokens.hairline));
        }
    }
}

fn render_inline_timestamps(
    frame: &mut Frame,
    area: Rect,
    left_ts: &str,
    right_ts: &str,
    tokens: &ThemeTokens,
) -> Rect {
    let left_len = left_ts.len();
    let right_len = right_ts.len();
    let min_inline = left_len + right_len + 8;
    if usize::from(area.width) < min_inline {
        return area;
    }

    let label_y = area.bottom().saturating_sub(1);
    let ts_style = Style::default().fg(tokens.fg_muted);
    render_line(
        frame,
        area.x,
        label_y,
        left_len as u16,
        Line::styled(left_ts.to_owned(), ts_style),
    );
    render_line(
        frame,
        area.right().saturating_sub(right_len as u16),
        label_y,
        right_len as u16,
        Line::styled(right_ts.to_owned(), ts_style),
    );

    let left_pad = left_len as u16 + 1;
    let right_pad = right_len as u16 + 1;
    Rect::new(
        area.x.saturating_add(left_pad),
        area.y,
        area.width.saturating_sub(left_pad + right_pad),
        area.height,
    )
}

fn render_timestamp_row(
    frame: &mut Frame,
    x: u16,
    y: u16,
    width: u16,
    elapsed_ms: u64,
    duration_ms: u64,
    tokens: &ThemeTokens,
) {
    let w = width as usize;
    if w == 0 {
        return;
    }
    let left = format_ms(elapsed_ms);
    let rem = duration_ms.saturating_sub(elapsed_ms);
    let right = if duration_ms > 0 && w >= 26 {
        format!("-{} · {}", format_ms(rem), format_ms(duration_ms))
    } else {
        format_ms(duration_ms)
    };

    let left_w = display_width(&left);
    let right_w = display_width(&right);
    let style = Style::default().fg(tokens.fg_muted);

    if left_w + right_w + 2 <= w {
        let gap = w.saturating_sub(left_w + right_w);
        let line = Line::from(vec![
            Span::styled(left, style),
            Span::raw(" ".repeat(gap)),
            Span::styled(right, style),
        ]);
        render_line(frame, x, y, width, line);
    } else {
        render_line(
            frame,
            x,
            y,
            width,
            Line::styled(truncate_display(&left, w), style),
        );
    }
}

fn clamp_ratio(ratio: f64) -> f64 {
    if ratio.is_finite() {
        ratio.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn playhead_col(ratio: f64, width: usize) -> usize {
    if width <= 1 {
        0
    } else {
        ((ratio * ((width - 1) as f64)).round() as usize).min(width - 1)
    }
}

fn wave_rows(sub_col: usize, phase: f64) -> [bool; 4] {
    let x = sub_col as f64;
    let primary = (x * 0.36 - phase).sin();
    let secondary = (x * 0.21 + phase * 0.72).sin() * 0.5;
    let y1 = (((1.0 - (primary * 0.72 + secondary * 0.28).clamp(-1.0, 1.0)) * 0.5) * 3.0)
        .round()
        .clamp(0.0, 3.0) as usize;
    let y2 = (((1.0 - (primary * 0.35 - secondary * 0.65).clamp(-1.0, 1.0)) * 0.5) * 3.0)
        .round()
        .clamp(0.0, 3.0) as usize;
    let mut rows = [false; 4];
    rows[y1] = true;
    rows[y2] = true;
    rows
}

fn bottom_fill_rows(count: u8) -> [bool; 4] {
    let filled = count.min(4) as usize;
    let mut rows = [false; 4];
    rows[(4 - filled)..].fill(true);
    rows
}

fn braille_from_cols(left: [bool; 4], right: [bool; 4]) -> char {
    let mut mask = 0u8;
    for idx in 0..4 {
        if left[idx] {
            mask |= LEFT_BITS[idx];
        }
        if right[idx] {
            mask |= RIGHT_BITS[idx];
        }
    }
    char::from_u32(0x2800 + u32::from(mask)).unwrap_or(' ')
}

fn waveform_seed(uri: &str, duration_ms: u64) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in uri.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    for &b in &duration_ms.to_le_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e3779b97f4a7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
    z ^ (z >> 31)
}

fn generate_waveform_levels(seed: u64, sub_cols: usize) -> Vec<u8> {
    if sub_cols == 0 {
        return Vec::new();
    }
    let mut rng = seed;
    let mut raw = Vec::with_capacity(sub_cols);
    for idx in 0..sub_cols {
        let pos = idx as f64 / sub_cols.max(1) as f64;
        // Soft intro/outro taper combined with musical phrase energy + deterministic variation.
        let envelope = 0.45 + 0.55 * (pos * std::f64::consts::PI).sin().abs();
        let phrase = 0.65 + 0.35 * (pos * 18.0 + ((seed % 97) as f64 * 0.1)).sin();
        let jitter = (splitmix64(&mut rng) & 0xff) as f64 / 255.0;
        let amp = (0.20 + 0.80 * envelope * phrase * (0.45 + 0.55 * jitter)).clamp(0.1, 1.0);
        raw.push(amp);
    }

    // Light 3-tap smoothing gives tactile clusters (`⣀⣤⣶⣿⣶⣤⣀`) instead of harsh white noise.
    (0..sub_cols)
        .map(|i| {
            let prev = raw[i.saturating_sub(1)];
            let curr = raw[i];
            let next = raw[(i + 1).min(sub_cols - 1)];
            let avg = prev * 0.25 + curr * 0.5 + next * 0.25;
            (avg * 7.0 + 1.0).round().clamp(1.0, 8.0) as u8
        })
        .collect()
}
