use std::collections::HashMap;
use std::time::{Duration, Instant};

use image::{DynamicImage, GenericImageView};

/// Calm, legible muted accent used when cover art is absent or empty.
pub const DEFAULT_ACCENT: Rgb = Rgb {
    r: 120,
    g: 168,
    b: 176,
};

const MIN_LUMA: f32 = 85.0;
const MAX_LUMA: f32 = 215.0;
const MIN_SAT: f32 = 0.28;
const MAX_SAT: f32 = 0.72;
const MIN_LIGHTNESS: f32 = 0.42;
const MAX_LIGHTNESS: f32 = 0.76;
// Chroma below this threshold is treated as neutral grayscale rather than tinted noise.
const ACHROMATIC_CHROMA: f32 = 0.05;

/// 24-bit RGB color used for adaptive TUI accents.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Default for Rgb {
    fn default() -> Self {
        DEFAULT_ACCENT
    }
}

#[derive(Default, Copy, Clone)]
struct Bucket {
    count: u32,
    r_sum: u32,
    g_sum: u32,
    b_sum: u32,
}

/// Extracts a readable dominant accent color from cover artwork.
pub fn extract_accent(img: &DynamicImage) -> Rgb {
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return DEFAULT_ACCENT;
    }

    let cols = w.min(32);
    let rows = h.min(32);
    let mut buckets: HashMap<u16, Bucket> = HashMap::with_capacity(64);
    let mut opaque_count: u32 = 0;

    for row in 0..rows {
        let y = (((u64::from(row) * 2 + 1) * u64::from(h)) / (2 * u64::from(rows))) as u32;
        for col in 0..cols {
            let x = (((u64::from(col) * 2 + 1) * u64::from(w)) / (2 * u64::from(cols))) as u32;
            let px = img.get_pixel(x, y).0;
            if px[3] < 32 {
                continue;
            }
            opaque_count += 1;
            let key = ((u16::from(px[0] >> 4)) << 8)
                | ((u16::from(px[1] >> 4)) << 4)
                | u16::from(px[2] >> 4);
            let entry = buckets.entry(key).or_default();
            entry.count += 1;
            entry.r_sum += u32::from(px[0]);
            entry.g_sum += u32::from(px[1]);
            entry.b_sum += u32::from(px[2]);
        }
    }

    if buckets.is_empty() {
        return DEFAULT_ACCENT;
    }

    let mut best_chromatic: Option<(f32, Rgb)> = None;
    let mut best_neutral: Option<(u32, Rgb)> = None;
    let min_count = (opaque_count / 100).max(1);
    let min_chromatic_mass = (opaque_count as f32) * 0.005;

    for bucket in buckets.values() {
        let rgb = Rgb {
            r: (bucket.r_sum / bucket.count) as u8,
            g: (bucket.g_sum / bucket.count) as u8,
            b: (bucket.b_sum / bucket.count) as u8,
        };
        let (_, _, _, chroma) = rgb_to_hsl(rgb);
        let score = chroma * (bucket.count as f32);
        if chroma >= ACHROMATIC_CHROMA && bucket.count >= min_count && score >= min_chromatic_mass {
            if best_chromatic.is_none_or(|(best, _)| score > best) {
                best_chromatic = Some((score, rgb));
            }
        } else if best_neutral.is_none_or(|(best, _)| bucket.count > best) {
            best_neutral = Some((bucket.count, rgb));
        }
    }

    let chosen = best_chromatic
        .map(|(_, rgb)| rgb)
        .or_else(|| best_neutral.map(|(_, rgb)| rgb))
        .unwrap_or(DEFAULT_ACCENT);

    clamp_readable_accent(chosen)
}

fn clamp_readable_accent(rgb: Rgb) -> Rgb {
    let (h, s, l, chroma) = rgb_to_hsl(rgb);
    if chroma < ACHROMATIC_CHROMA || s < ACHROMATIC_CHROMA {
        let l_clamped = l.clamp(MIN_LIGHTNESS, MAX_LIGHTNESS);
        let v = (l_clamped * 255.0).round().clamp(0.0, 255.0) as u8;
        return Rgb { r: v, g: v, b: v };
    }

    let s_clamped = s.clamp(MIN_SAT, MAX_SAT);
    let mut l_clamped = l.clamp(MIN_LIGHTNESS, MAX_LIGHTNESS);
    let mut out = hsl_to_rgb(h, s_clamped, l_clamped);
    let luma = relative_luma(out);

    // Extreme hues (e.g. deep blue or bright yellow) can fall outside legible terminal
    // luminance even inside [0.42, 0.76] HSL lightness; nudge L to stay readable.
    if luma < MIN_LUMA {
        l_clamped = search_lightness_for_luma(h, s_clamped, l_clamped, 0.92, MIN_LUMA + 1.0, true);
        out = hsl_to_rgb(h, s_clamped, l_clamped);
    } else if luma > MAX_LUMA {
        l_clamped = search_lightness_for_luma(h, s_clamped, 0.22, l_clamped, MAX_LUMA - 1.0, false);
        out = hsl_to_rgb(h, s_clamped, l_clamped);
    }
    out
}

fn search_lightness_for_luma(
    h: f32,
    s: f32,
    mut lo: f32,
    mut hi: f32,
    target_luma: f32,
    raise: bool,
) -> f32 {
    for _ in 0..16 {
        let mid = (lo + hi) * 0.5;
        let luma = relative_luma(hsl_to_rgb(h, s, mid));
        if raise {
            if luma < target_luma {
                lo = mid;
            } else {
                hi = mid;
            }
        } else if luma > target_luma {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    if raise { hi } else { lo }
}

fn relative_luma(c: Rgb) -> f32 {
    0.2126 * (c.r as f32) + 0.7152 * (c.g as f32) + 0.0722 * (c.b as f32)
}

fn rgb_to_hsl(rgb: Rgb) -> (f32, f32, f32, f32) {
    let r = (rgb.r as f32) / 255.0;
    let g = (rgb.g as f32) / 255.0;
    let b = (rgb.b as f32) / 255.0;

    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let chroma = max - min;
    let l = (max + min) * 0.5;

    if chroma <= 1e-6 {
        return (0.0, 0.0, l, 0.0);
    }

    let s = chroma / (1.0 - (2.0 * l - 1.0).abs()).max(1e-6);
    let h_raw = if (max - r).abs() <= 1e-6 {
        ((g - b) / chroma).rem_euclid(6.0)
    } else if (max - g).abs() <= 1e-6 {
        (b - r) / chroma + 2.0
    } else {
        (r - g) / chroma + 4.0
    };
    (h_raw / 6.0, s, l, chroma)
}

fn hsl_to_rgb(h: f32, s: f32, l: f32) -> Rgb {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let h_prime = h.rem_euclid(1.0) * 6.0;
    let x = c * (1.0 - ((h_prime % 2.0) - 1.0).abs());
    let (r1, g1, b1) = match h_prime as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c * 0.5;
    Rgb {
        r: ((r1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        g: ((g1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        b: ((b1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
    }
}

/// Smoothly interpolates between accent colors using cubic ease-out.
#[derive(Debug, Clone)]
pub struct ColorMorph {
    from: Rgb,
    to: Rgb,
    current: Rgb,
    start: Instant,
    duration: Duration,
    active: bool,
}

impl ColorMorph {
    /// Creates a settled color morph initialized at `initial`.
    pub fn new(initial: Rgb) -> Self {
        Self {
            from: initial,
            to: initial,
            current: initial,
            start: Instant::now(),
            duration: Duration::ZERO,
            active: false,
        }
    }

    /// Starts a transition toward `target` over `duration`, snapping when `duration` is zero.
    pub fn transition_to(&mut self, target: Rgb, duration: Duration, now: Instant) {
        let current = self.sample(now);
        if duration.is_zero() || current == target {
            self.from = target;
            self.to = target;
            self.current = target;
            self.start = now;
            self.duration = Duration::ZERO;
            self.active = false;
            return;
        }
        self.from = current;
        self.to = target;
        self.current = current;
        self.start = now;
        self.duration = duration;
        self.active = true;
    }

    /// Advances the morph to `now` with cubic ease-out and marks settled once complete.
    pub fn sample(&mut self, now: Instant) -> Rgb {
        if !self.active {
            return self.current;
        }
        let elapsed = now.saturating_duration_since(self.start);
        if elapsed >= self.duration {
            self.current = self.to;
            self.active = false;
            return self.current;
        }

        let t = (elapsed.as_secs_f64() / self.duration.as_secs_f64()).clamp(0.0, 1.0);
        let ease = 1.0 - (1.0 - t).powi(3);
        self.current = Rgb {
            r: lerp_channel(self.from.r, self.to.r, ease),
            g: lerp_channel(self.from.g, self.to.g, ease),
            b: lerp_channel(self.from.b, self.to.b, ease),
        };
        self.current
    }

    /// Returns the most recently sampled RGB color.
    pub fn current(&self) -> Rgb {
        self.current
    }

    /// Returns `true` while an eased transition is still in progress.
    pub fn is_active(&self) -> bool {
        self.active
    }
}

fn lerp_channel(from: u8, to: u8, t: f64) -> u8 {
    let a = f64::from(from);
    let b = f64::from(to);
    (a + (b - a) * t).round().clamp(0.0, 255.0) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{RgbImage, Rgba, RgbaImage};

    #[test]
    fn extreme_black_and_white_covers_produce_readable_accent() {
        let black = DynamicImage::ImageRgb8(RgbImage::from_pixel(16, 16, image::Rgb([0, 0, 0])));
        let white =
            DynamicImage::ImageRgb8(RgbImage::from_pixel(16, 16, image::Rgb([255, 255, 255])));
        for img in [black, white] {
            let c = extract_accent(&img);
            let luma = relative_luma(c);
            assert!(
                (85.0..=215.0).contains(&luma),
                "accent {c:?} luma {luma} unreadable"
            );
            // Neutral covers must remain neutral grayscale, not acquire an artificial tint.
            assert_eq!(c.r, c.g);
            assert_eq!(c.g, c.b);
        }
    }

    #[test]
    fn vibrant_cover_preserves_dominant_hue_and_morph_settles() {
        let teal =
            DynamicImage::ImageRgb8(RgbImage::from_pixel(16, 16, image::Rgb([20, 190, 180])));
        let accent = extract_accent(&teal);
        assert!(accent.g > accent.r && accent.b > accent.r);

        let t0 = Instant::now();
        let mut morph = ColorMorph::new(Rgb {
            r: 100,
            g: 100,
            b: 100,
        });
        morph.transition_to(accent, Duration::from_millis(200), t0);
        assert!(morph.is_active());
        let mid = morph.sample(t0 + Duration::from_millis(100));
        assert_ne!(
            mid,
            Rgb {
                r: 100,
                g: 100,
                b: 100
            }
        );
        let end = morph.sample(t0 + Duration::from_millis(250));
        assert_eq!(end, accent);
        assert_eq!(morph.current(), accent);
        assert!(!morph.is_active());
    }

    #[test]
    fn cover_with_large_neutral_border_picks_vibrant_center() {
        let mut img = RgbImage::from_pixel(64, 64, image::Rgb([2, 4, 3]));
        for y in 24..40 {
            for x in 24..40 {
                img.put_pixel(x, y, image::Rgb([230, 80, 35]));
            }
        }
        let accent = extract_accent(&DynamicImage::ImageRgb8(img));
        assert!(
            accent.r > accent.g && accent.r > accent.b,
            "expected warm red/orange accent over near-black border, got {accent:?}"
        );
        let luma = relative_luma(accent);
        assert!((85.0..=215.0).contains(&luma), "luma out of range: {luma}");

        let mut white_border = RgbImage::from_pixel(64, 64, image::Rgb([252, 255, 252]));
        for y in 22..42 {
            for x in 22..42 {
                white_border.put_pixel(x, y, image::Rgb([130, 60, 210]));
            }
        }
        let purple_accent = extract_accent(&DynamicImage::ImageRgb8(white_border));
        assert!(
            purple_accent.b > purple_accent.g && purple_accent.r > purple_accent.g,
            "expected purple accent over off-white border, got {purple_accent:?}"
        );
    }

    #[test]
    fn empty_or_transparent_image_falls_back_to_default_accent() {
        assert_eq!(Rgb::default(), DEFAULT_ACCENT);

        let empty = DynamicImage::new_rgb8(0, 0);
        assert_eq!(extract_accent(&empty), DEFAULT_ACCENT);

        let transparent =
            DynamicImage::ImageRgba8(RgbaImage::from_pixel(16, 16, Rgba([0, 0, 0, 0])));
        assert_eq!(extract_accent(&transparent), DEFAULT_ACCENT);

        let default_luma = relative_luma(DEFAULT_ACCENT);
        assert!((85.0..=215.0).contains(&default_luma));
    }

    #[test]
    fn extreme_hues_clamp_to_readable_luminance_bounds() {
        let samples = [
            image::Rgb([5, 10, 140]),
            image::Rgb([255, 255, 20]),
            image::Rgb([255, 0, 0]),
            image::Rgb([0, 255, 0]),
        ];
        for px in samples {
            let img = DynamicImage::ImageRgb8(RgbImage::from_pixel(8, 8, px));
            let accent = extract_accent(&img);
            let luma = relative_luma(accent);
            assert!(
                (85.0..=215.0).contains(&luma),
                "pixel {px:?} produced accent {accent:?} with unreadable luma {luma}"
            );
        }
    }

    #[test]
    fn color_morph_edge_cases_zero_same_and_monotonic_before_start() {
        let base = Rgb {
            r: 40,
            g: 80,
            b: 120,
        };
        let target = Rgb {
            r: 200,
            g: 140,
            b: 60,
        };
        let t0 = Instant::now() + Duration::from_secs(1);

        let mut morph = ColorMorph::new(base);
        assert!(!morph.is_active());

        // Same color transition settles immediately.
        morph.transition_to(base, Duration::from_millis(200), t0);
        assert!(!morph.is_active());
        assert_eq!(morph.current(), base);

        // Zero duration snaps immediately.
        morph.transition_to(target, Duration::ZERO, t0);
        assert!(!morph.is_active());
        assert_eq!(morph.current(), target);

        // Calling sample before `start` stays monotonic at `from` without underflow.
        morph.transition_to(base, Duration::from_millis(200), t0);
        assert!(morph.is_active());
        let before = morph.sample(t0 - Duration::from_millis(50));
        assert_eq!(before, target);
        assert!(morph.is_active());

        // Mid-flight transition re-anchors from current sampled color cleanly.
        let mid = morph.sample(t0 + Duration::from_millis(100));
        let third = Rgb {
            r: 180,
            g: 200,
            b: 190,
        };
        morph.transition_to(
            third,
            Duration::from_millis(100),
            t0 + Duration::from_millis(100),
        );
        assert!(morph.is_active());
        assert_eq!(morph.sample(t0 + Duration::from_millis(100)), mid);
        assert_eq!(morph.sample(t0 + Duration::from_millis(200)), third);
        assert!(!morph.is_active());
    }

    #[test]
    fn monochrome_cover_with_dark_noise_pixels_stays_neutral() {
        for base_rgb in [[128, 128, 128], [0, 0, 0]] {
            let mut img = RgbImage::from_pixel(32, 32, image::Rgb(base_rgb));
            img.put_pixel(0, 0, image::Rgb([14, 0, 0]));
            img.put_pixel(31, 31, image::Rgb([14, 0, 0]));
            let accent = extract_accent(&DynamicImage::ImageRgb8(img));
            let luma = relative_luma(accent);
            assert!(
                (85.0..=215.0).contains(&luma),
                "accent {accent:?} luma {luma} unreadable"
            );
            assert_eq!(accent.r, accent.g, "expected neutral gray, got {accent:?}");
            assert_eq!(accent.g, accent.b, "expected neutral gray, got {accent:?}");
        }
    }
}
