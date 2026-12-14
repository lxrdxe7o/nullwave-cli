use ratatui::prelude::*;
use ratatui_image::{Resize, StatefulImage};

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

    let inner = if brackets && area.width >= 4 && area.height >= 3 {
        let bracket_style = Style::default().fg(tokens.hairline);
        let right = area.right().saturating_sub(1);
        let bottom = area.bottom().saturating_sub(1);
        let buf = frame.buffer_mut();
        for ((x, y), sym) in [
            ((area.x, area.y), "┌"),
            ((right, area.y), "┐"),
            ((area.x, bottom), "└"),
            ((right, bottom), "┘"),
        ] {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_symbol(sym).set_style(bracket_style);
            }
        }
        Rect::new(area.x + 1, area.y + 1, area.width - 2, area.height - 2)
    } else {
        area
    };

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if let Some(protocol) = state.art_protocol.as_mut() {
        frame.render_stateful_widget(
            StatefulImage::default().resize(Resize::Fit(None)),
            inner,
            protocol,
        );
        return;
    }

    render_placeholder(frame, inner, state.is_playing(), tokens);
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
