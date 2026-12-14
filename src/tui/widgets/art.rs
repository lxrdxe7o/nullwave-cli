use ratatui::prelude::*;
use ratatui_image::{FilterType, Resize, StatefulImage};

use crate::tui::state::AppState;
use crate::tui::theme::ThemeTokens;
use crate::tui::widgets::{render_line, truncate_display};

/// Renders cover artwork inside `area`, optionally framed by open corner brackets.
pub fn render_bracketed_art(
    frame: &mut Frame,
    area: Rect,
    state: &mut AppState,
    tokens: &ThemeTokens,
    brackets: bool,
) {
    let area = area.intersection(frame.area());
    if area.width == 0 || area.height == 0 {
        return;
    }

    let draw_brackets = brackets && area.width >= 4 && area.height >= 3;
    let max_inner = if draw_brackets {
        Rect::new(area.x + 1, area.y + 1, area.width - 2, area.height - 2)
    } else {
        area
    };

    if max_inner.width == 0 || max_inner.height == 0 {
        return;
    }

    if let Some(protocol) = state.art_protocol.as_mut() {
        let resize = Resize::Scale(Some(FilterType::Triangle));
        let rendered = protocol.size_for(resize.clone(), max_inner.into());
        let w = rendered.width.min(max_inner.width);
        let h = rendered.height.min(max_inner.height);
        if w == 0 || h == 0 {
            return;
        }
        let img_x = max_inner
            .x
            .saturating_add(max_inner.width.saturating_sub(w) / 2);
        let img_y = max_inner
            .y
            .saturating_add(max_inner.height.saturating_sub(h) / 2);
        let img_rect = Rect::new(img_x, img_y, w, h);
        if draw_brackets {
            let bracket_rect = Rect::new(
                img_rect.x.saturating_sub(1),
                img_rect.y.saturating_sub(1),
                img_rect.width + 2,
                img_rect.height + 2,
            );
            draw_corner_brackets(frame, bracket_rect, tokens);
        }
        frame.render_stateful_widget(
            StatefulImage::default().resize(resize),
            img_rect,
            protocol,
        );
        return;
    }

    if draw_brackets {
        draw_corner_brackets(frame, area, tokens);
    }
    render_placeholder(frame, max_inner, state.is_playing(), tokens);
}

fn draw_corner_brackets(frame: &mut Frame, rect: Rect, tokens: &ThemeTokens) {
    if rect.width < 2 || rect.height < 2 {
        return;
    }
    let bracket_style = Style::default().fg(tokens.hairline);
    let right = rect.right().saturating_sub(1);
    let bottom = rect.bottom().saturating_sub(1);
    let buf = frame.buffer_mut();
    for ((x, y), sym) in [
        ((rect.x, rect.y), "┌"),
        ((right, rect.y), "┐"),
        ((rect.x, bottom), "└"),
        ((right, bottom), "┘"),
    ] {
        if let Some(cell) = buf.cell_mut((x, y)) {
            cell.set_symbol(sym).set_style(bracket_style);
        }
    }
}

fn render_placeholder(frame: &mut Frame, area: Rect, playing: bool, tokens: &ThemeTokens) {
    let cy = area.y.saturating_add(area.height / 2);
    let w = area.width as usize;
    let center_color = if playing {
        tokens.accent
    } else {
        tokens.fg_muted
    };

    if area.height >= 5 && area.width >= 7 {
        render_line(
            frame,
            area.x,
            cy.saturating_sub(1),
            area.width,
            Line::styled(
                truncate_display("· ─── ·", w),
                Style::default().fg(tokens.hairline),
            )
            .centered(),
        );
        render_line(
            frame,
            area.x,
            cy,
            area.width,
            Line::styled("◎", Style::default().fg(center_color)).centered(),
        );
        render_line(
            frame,
            area.x,
            cy.saturating_add(1),
            area.width,
            Line::styled(
                truncate_display("null", w),
                Style::default().fg(tokens.fg_muted),
            )
            .centered(),
        );
    } else if area.height >= 3 && area.width >= 4 {
        render_line(
            frame,
            area.x,
            cy.saturating_sub(1),
            area.width,
            Line::styled("◎", Style::default().fg(center_color)).centered(),
        );
        render_line(
            frame,
            area.x,
            cy,
            area.width,
            Line::styled(
                truncate_display("null", w),
                Style::default().fg(tokens.fg_muted),
            )
            .centered(),
        );
    } else {
        render_line(
            frame,
            area.x,
            cy,
            area.width,
            Line::styled("◎", Style::default().fg(center_color)).centered(),
        );
    }
}
