use ratatui::style::Color;

use crate::assets::palette::Rgb;
use crate::config::ThemeMode;

/// Resolved terminal color tokens for a given theme mode, accent RGB, and transparency flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemeTokens {
    pub bg: Color,
    pub fg_primary: Color,
    pub fg_secondary: Color,
    pub fg_muted: Color,
    pub accent: Color,
    pub hairline: Color,
}

impl ThemeTokens {
    /// Resolves foreground, accent, hairline, and background tokens for rendering.
    pub fn resolve(mode: ThemeMode, accent: Rgb, transparent: bool) -> Self {
        match mode {
            ThemeMode::Adaptive => Self {
                bg: if transparent {
                    Color::Reset
                } else {
                    Color::Rgb(14, 16, 20)
                },
                fg_primary: Color::Rgb(236, 238, 242),
                fg_secondary: Color::Rgb(168, 174, 184),
                fg_muted: Color::Rgb(106, 112, 124),
                accent: Color::Rgb(accent.r, accent.g, accent.b),
                hairline: Color::Rgb(58, 63, 74),
            },
            ThemeMode::Ansi => Self {
                bg: if transparent {
                    Color::Reset
                } else {
                    Color::Black
                },
                fg_primary: Color::White,
                fg_secondary: Color::Gray,
                fg_muted: Color::DarkGray,
                accent: nearest_ansi_accent(accent),
                hairline: Color::DarkGray,
            },
            ThemeMode::Mono => Self {
                bg: if transparent {
                    Color::Reset
                } else {
                    Color::Black
                },
                fg_primary: Color::White,
                fg_secondary: Color::Gray,
                fg_muted: Color::DarkGray,
                accent: Color::White,
                hairline: Color::DarkGray,
            },
        }
    }
}

fn nearest_ansi_accent(c: Rgb) -> Color {
    let max = c.r.max(c.g).max(c.b);
    let min = c.r.min(c.g).min(c.b);
    let chroma = max.saturating_sub(min);
    if chroma < 20 {
        return Color::White;
    }

    let r = f32::from(c.r);
    let g = f32::from(c.g);
    let b = f32::from(c.b);
    let span = f32::from(chroma);

    let hue_sector = if max == c.r {
        ((g - b) / span).rem_euclid(6.0)
    } else if max == c.g {
        (b - r) / span + 2.0
    } else {
        (r - g) / span + 4.0
    };
    let deg = hue_sector * 60.0;

    if !(30.0..330.0).contains(&deg) {
        Color::Red
    } else if deg < 75.0 {
        Color::Yellow
    } else if deg < 150.0 {
        Color::Green
    } else if deg < 205.0 {
        Color::Cyan
    } else if deg < 265.0 {
        Color::Blue
    } else {
        Color::Magenta
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_tokens_respect_transparency_and_all_modes() {
        let teal = Rgb {
            r: 64,
            g: 196,
            b: 184,
        };
        let crimson = Rgb {
            r: 220,
            g: 70,
            b: 70,
        };

        for mode in [ThemeMode::Adaptive, ThemeMode::Ansi, ThemeMode::Mono] {
            let trans = ThemeTokens::resolve(mode, teal, true);
            assert_eq!(trans.bg, Color::Reset);

            let opaque = ThemeTokens::resolve(mode, teal, false);
            assert_ne!(opaque.bg, Color::Reset);
        }

        let adaptive = ThemeTokens::resolve(ThemeMode::Adaptive, teal, true);
        assert_eq!(adaptive.accent, Color::Rgb(64, 196, 184));
        assert_ne!(adaptive.fg_primary, adaptive.fg_secondary);
        assert_ne!(adaptive.fg_secondary, adaptive.fg_muted);

        let ansi_teal = ThemeTokens::resolve(ThemeMode::Ansi, teal, false);
        let ansi_crimson = ThemeTokens::resolve(ThemeMode::Ansi, crimson, false);
        assert_eq!(ansi_teal.accent, Color::Cyan);
        assert_eq!(ansi_crimson.accent, Color::Red);
        assert!(!matches!(ansi_teal.fg_primary, Color::Rgb(_, _, _)));
        assert_ne!(ansi_teal.accent, ansi_crimson.accent);

        let ansi_neutral = ThemeTokens::resolve(
            ThemeMode::Ansi,
            Rgb {
                r: 140,
                g: 140,
                b: 140,
            },
            true,
        );
        assert_eq!(ansi_neutral.accent, Color::White);

        let mono_teal = ThemeTokens::resolve(ThemeMode::Mono, teal, false);
        let mono_crimson = ThemeTokens::resolve(ThemeMode::Mono, crimson, false);
        assert_eq!(mono_teal, mono_crimson);
        assert_eq!(mono_teal.accent, Color::White);
        assert!(!matches!(mono_teal.hairline, Color::Rgb(_, _, _)));
    }
}
