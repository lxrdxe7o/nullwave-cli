use crate::soloist::{PlaybackState, PlaybackStatus};

/// Parsed absolute or relative seek offset before resolving against playback state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SeekSpec {
    Absolute(u64),
    Forward(u64),
    Backward(u64),
}

impl SeekSpec {
    pub(super) fn parse(spec: &str) -> Result<Self, String> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return Err("seek position cannot be empty".to_owned());
        }

        if let Some(rest) = trimmed.strip_prefix('+') {
            Ok(Self::Forward(parse_unsigned_duration_ms(rest)?))
        } else if let Some(rest) = trimmed.strip_prefix('-') {
            Ok(Self::Backward(parse_unsigned_duration_ms(rest)?))
        } else {
            Ok(Self::Absolute(parse_unsigned_duration_ms(trimmed)?))
        }
    }

    pub(super) fn resolve(self, current_ms: u64, duration_ms: u64) -> u64 {
        let target = match self {
            Self::Absolute(ms) => ms,
            Self::Forward(delta) => current_ms.saturating_add(delta),
            Self::Backward(delta) => current_ms.saturating_sub(delta),
        };
        if duration_ms > 0 {
            target.min(duration_ms)
        } else {
            target
        }
    }
}

/// Parses an absolute or relative seek specification into milliseconds.
pub fn parse_seek_ms(spec: &str, current_ms: u64, duration_ms: u64) -> Result<u64, String> {
    Ok(SeekSpec::parse(spec)?.resolve(current_ms, duration_ms))
}

fn parse_unsigned_duration_ms(raw: &str) -> Result<u64, String> {
    if raw.is_empty() || raw.starts_with(['+', '-']) {
        return Err(format!("invalid duration specification: '{raw}'"));
    }

    if raw.contains(':') {
        let parts: Vec<&str> = raw.split(':').collect();
        let secs = match parts.as_slice() {
            [mm, ss] => {
                let m = parse_strict_u64(mm)?;
                let s = parse_strict_u64(ss)?;
                if s >= 60 {
                    return Err(format!("seconds must be < 60 in '{raw}'"));
                }
                m.checked_mul(60)
                    .and_then(|v| v.checked_add(s))
                    .ok_or_else(|| format!("duration overflow in '{raw}'"))?
            }
            [hh, mm, ss] => {
                let h = parse_strict_u64(hh)?;
                let m = parse_strict_u64(mm)?;
                let s = parse_strict_u64(ss)?;
                if m >= 60 || s >= 60 {
                    return Err(format!("minutes and seconds must be < 60 in '{raw}'"));
                }
                h.checked_mul(3600)
                    .and_then(|v| m.checked_mul(60).and_then(|ms| v.checked_add(ms)))
                    .and_then(|v| v.checked_add(s))
                    .ok_or_else(|| format!("duration overflow in '{raw}'"))?
            }
            _ => return Err(format!("invalid time format: '{raw}'")),
        };
        return secs
            .checked_mul(1000)
            .ok_or_else(|| format!("duration overflow in '{raw}'"));
    }

    if let Some(prefix) = strip_suffix_ascii_ci(raw, "ms") {
        return parse_strict_u64(prefix);
    }

    if let Some(prefix) = strip_suffix_ascii_ci(raw, "s") {
        let secs = parse_strict_u64(prefix)?;
        return secs
            .checked_mul(1000)
            .ok_or_else(|| format!("duration overflow in '{raw}'"));
    }

    let secs = parse_strict_u64(raw)?;
    secs.checked_mul(1000)
        .ok_or_else(|| format!("duration overflow in '{raw}'"))
}

fn parse_strict_u64(raw: &str) -> Result<u64, String> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("expected non-negative integer, got '{raw}'"));
    }
    raw.parse::<u64>()
        .map_err(|_| format!("integer overflow: '{raw}'"))
}

fn strip_suffix_ascii_ci<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let split = s.len().checked_sub(suffix.len())?;
    let tail = s.get(split..)?;
    tail.eq_ignore_ascii_case(suffix).then(|| &s[..split])
}

/// Parsed absolute or relative volume adjustment before clamping to `0..=100`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VolumeSpec {
    Absolute(u8),
    Up(u8),
    Down(u8),
}

impl VolumeSpec {
    pub(super) fn parse(spec: &str) -> Result<Self, String> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return Err("volume cannot be empty".to_owned());
        }

        if let Some(rest) = trimmed.strip_prefix('+') {
            let delta = parse_strict_u64(rest)?.min(100) as u8;
            return Ok(Self::Up(delta));
        }

        if let Some(rest) = trimmed.strip_prefix('-') {
            let delta = parse_strict_u64(rest)?.min(100) as u8;
            return Ok(Self::Down(delta));
        }

        let val = parse_strict_u64(trimmed)?;
        if val > 100 {
            return Err(format!(
                "volume '{trimmed}' out of range (expected 0..=100)"
            ));
        }
        Ok(Self::Absolute(val as u8))
    }

    pub(super) fn resolve(self, current: u8) -> u8 {
        match self {
            Self::Absolute(v) => v,
            Self::Up(delta) => current.saturating_add(delta).min(100),
            Self::Down(delta) => current.min(100).saturating_sub(delta),
        }
    }
}

/// Parses an absolute (`0..=100`) or relative (`+N`/`-N`) volume specification.
pub fn parse_volume(spec: &str, current: u8) -> Result<u8, String> {
    Ok(VolumeSpec::parse(spec)?.resolve(current))
}

/// Returns `true` when the format template references live time placeholders.
pub fn format_uses_timer(template: &str) -> bool {
    template.contains("{elapsed}") || template.contains("{remaining}")
}

/// Computes smoothly interpolated elapsed playback position in milliseconds.
pub(super) fn interpolated_elapsed_ms(state: &PlaybackState, now_ms: u64) -> u64 {
    let base = state.position.position_ms;
    let raw = if state.status == PlaybackStatus::Playing
        && state.position.timestamp_ms > 0
        && now_ms >= state.position.timestamp_ms
    {
        let delta_ms = now_ms - state.position.timestamp_ms;
        let speed = if state.position.speed.is_finite() && state.position.speed >= 0.0 {
            state.position.speed
        } else {
            1.0
        };
        let advance = ((delta_ms as f64) * speed).round();
        let advance_u64 = if advance.is_finite() && advance >= 0.0 {
            advance as u64
        } else {
            0
        };
        base.saturating_add(advance_u64)
    } else {
        base
    };

    let duration = state.item.as_ref().map_or(0, |item| item.duration_ms());
    if duration > 0 { raw.min(duration) } else { raw }
}

pub(super) fn format_ms(ms: u64) -> String {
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

fn playback_status_str(state: Option<&PlaybackState>) -> &'static str {
    match state {
        None => "offline",
        Some(st) => match st.status {
            PlaybackStatus::Playing => "playing",
            PlaybackStatus::Paused => "paused",
            PlaybackStatus::Buffering => "buffering",
            PlaybackStatus::Idle => "idle",
        },
    }
}

fn playback_icon(state: Option<&PlaybackState>) -> &'static str {
    match state {
        None => "○",
        Some(st) => match st.status {
            PlaybackStatus::Playing => "▶",
            PlaybackStatus::Paused => "⏸",
            PlaybackStatus::Buffering => "◌",
            PlaybackStatus::Idle => "■",
        },
    }
}

/// Formats playback state using placeholder tokens (`{title}`, `{artist}`, etc.).
pub fn format_playback(state: Option<&PlaybackState>, template: &str, now_ms: u64) -> String {
    let item = state.and_then(|s| s.item.as_ref());
    let title = item.map_or("", |i| i.title());
    let artist = item.map_or_else(String::new, |i| i.artists_display());
    let album = item.and_then(|i| i.album_name()).unwrap_or("");
    let uri = item.map_or("", |i| i.uri.trim());
    let status = playback_status_str(state);
    let icon = playback_icon(state);
    let duration_ms = item.map_or(0, |i| i.duration_ms());
    let elapsed_ms = state.map_or(0, |s| interpolated_elapsed_ms(s, now_ms));
    let remaining_ms = duration_ms.saturating_sub(elapsed_ms);
    let elapsed = format_ms(elapsed_ms);
    let remaining = format_ms(remaining_ms);
    let duration = format_ms(duration_ms);
    let volume = state.map_or(0, |s| s.volume.volume).to_string();

    let tokens: [(&str, &str); 10] = [
        ("{title}", title),
        ("{artist}", artist.as_str()),
        ("{album}", album),
        ("{status}", status),
        ("{icon}", icon),
        ("{elapsed}", elapsed.as_str()),
        ("{remaining}", remaining.as_str()),
        ("{duration}", duration.as_str()),
        ("{volume}", volume.as_str()),
        ("{uri}", uri),
    ];

    // Single-pass scan prevents values containing `{token}` from being expanded recursively.
    let mut out = String::with_capacity(template.len());
    let mut idx = 0;
    while idx < template.len() {
        let rest = &template[idx..];
        let Some(pos) = rest.find('{') else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..pos]);
        let tok_start = &rest[pos..];
        if let Some(&(tok, val)) = tokens.iter().find(|(tok, _)| tok_start.starts_with(tok)) {
            out.push_str(val);
            idx += pos + tok.len();
        } else {
            out.push('{');
            idx += pos + 1;
        }
    }
    out
}

pub(super) fn format_default_line(
    state: Option<&PlaybackState>,
    now_ms: u64,
    include_time: bool,
) -> String {
    let Some(st) = state else {
        return "○ offline".to_owned();
    };
    let Some(item) = st.item.as_ref() else {
        return match st.status {
            PlaybackStatus::Paused => "⏸ paused".to_owned(),
            PlaybackStatus::Buffering => "◌ buffering".to_owned(),
            _ => "■ idle".to_owned(),
        };
    };

    let icon = playback_icon(Some(st));
    let title = if item.title().is_empty() {
        item.uri.trim()
    } else {
        item.title()
    };
    let artist = item.artists_display();

    let mut line = String::new();
    line.push_str(icon);
    if !title.is_empty() {
        line.push(' ');
        line.push_str(title);
    }
    if !artist.is_empty() {
        line.push_str(" - ");
        line.push_str(&artist);
    }
    if include_time {
        let elapsed_ms = interpolated_elapsed_ms(st, now_ms);
        let duration_ms = item.duration_ms();
        line.push_str(" [");
        line.push_str(&format_ms(elapsed_ms));
        line.push('/');
        line.push_str(&format_ms(duration_ms));
        line.push(']');
    }
    line
}

#[derive(serde::Serialize)]
struct StatusJsonPayload<'a> {
    text: String,
    tooltip: String,
    class: &'static str,
    alt: &'static str,
    status: &'static str,
    title: Option<&'a str>,
    artist: Option<String>,
    album: Option<&'a str>,
    uri: Option<&'a str>,
    volume: u8,
    is_active: bool,
    elapsed_ms: u64,
    duration_ms: u64,
}

impl<'a> StatusJsonPayload<'a> {
    fn new(status: &'static str, text: String, tooltip: String) -> Self {
        Self {
            text,
            tooltip,
            class: status,
            alt: status,
            status,
            title: None,
            artist: None,
            album: None,
            uri: None,
            volume: 0,
            is_active: false,
            elapsed_ms: 0,
            duration_ms: 0,
        }
    }
}

pub(super) fn format_status_json(
    state: Option<&PlaybackState>,
    unpaired: bool,
    custom_format: Option<&str>,
    now_ms: u64,
    interpolate: bool,
) -> String {
    let time_ms = if interpolate { now_ms } else { 0 };
    let payload = if unpaired {
        StatusJsonPayload::new(
            "unpaired",
            "⚠ unpaired".to_owned(),
            "Soloist is unpaired".to_owned(),
        )
    } else if let Some(st) = state {
        let status = playback_status_str(Some(st));
        let text = custom_format
            .map(|tpl| format_playback(Some(st), tpl, time_ms))
            .unwrap_or_else(|| format_default_line(Some(st), time_ms, false));
        let mut payload = StatusJsonPayload::new(status, text, format!("Soloist is {status}"));
        payload.volume = st.volume.volume;
        payload.is_active = st.is_active;

        if let Some(item) = st.item.as_ref() {
            let title = item.title();
            let artist = item.artists_display();
            let album = item.album_name();
            let duration_ms = item.duration_ms();
            let elapsed_ms = if interpolate {
                interpolated_elapsed_ms(st, now_ms)
            } else {
                st.position.position_ms.min(if duration_ms > 0 {
                    duration_ms
                } else {
                    u64::MAX
                })
            };

            let mut tip_parts = Vec::new();
            if !title.is_empty() {
                tip_parts.push(title.to_owned());
            }
            if !artist.is_empty() {
                tip_parts.push(artist.clone());
            }
            if let Some(alb) = album {
                tip_parts.push(alb.to_owned());
            }
            tip_parts.push(format!(
                "{} / {}",
                format_ms(elapsed_ms),
                format_ms(duration_ms)
            ));

            payload.tooltip = tip_parts.join("\n");
            payload.title = (!title.is_empty()).then_some(title);
            payload.artist = (!artist.is_empty()).then_some(artist);
            payload.album = album;
            payload.uri = (!item.uri.trim().is_empty()).then_some(item.uri.trim());
            payload.elapsed_ms = elapsed_ms;
            payload.duration_ms = duration_ms;
        }
        payload
    } else {
        let text = custom_format
            .map(|tpl| format_playback(None, tpl, time_ms))
            .unwrap_or_else(|| "○ offline".to_owned());
        StatusJsonPayload::new("offline", text, "Soloist is offline".to_owned())
    };

    serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::soloist::{
        ArtistInfo, CoverImage, Decorations, EntityEnvelope, EntityRef, IdentityDecorations,
        PlaybackDecorations, PlaybackStatus, PositionState, VisualIdentity, VolumeState,
    };

    #[test]
    fn parses_absolute_and_relative_seek_and_volume() {
        assert_eq!(parse_seek_ms("1:30", 0, 200_000), Ok(90_000));
        assert_eq!(parse_seek_ms("01:02:03", 0, 5_000_000), Ok(3_723_000));
        assert_eq!(parse_seek_ms("90s", 0, 200_000), Ok(90_000));
        assert_eq!(parse_seek_ms("90000ms", 0, 200_000), Ok(90_000));
        assert_eq!(parse_seek_ms("90", 0, 200_000), Ok(90_000));

        assert_eq!(parse_seek_ms("+10s", 40_000, 180_000), Ok(50_000));
        assert_eq!(parse_seek_ms("+10s", 175_000, 180_000), Ok(180_000));
        assert_eq!(parse_seek_ms("-15s", 10_000, 180_000), Ok(0));
        assert_eq!(parse_seek_ms("+5000ms", 10_000, 0), Ok(15_000));
        assert_eq!(parse_seek_ms("-5000ms", 2_000, 0), Ok(0));

        assert_eq!(SeekSpec::parse("+10s"), Ok(SeekSpec::Forward(10_000)));
        assert_eq!(SeekSpec::parse("-5s"), Ok(SeekSpec::Backward(5_000)));
        assert_eq!(SeekSpec::parse("30s"), Ok(SeekSpec::Absolute(30_000)));

        assert!(parse_seek_ms("", 0, 0).is_err());
        assert!(parse_seek_ms("1:65", 0, 0).is_err());
        assert!(parse_seek_ms("abc", 0, 0).is_err());
        assert!(parse_seek_ms("+-5s", 0, 0).is_err());

        assert_eq!(parse_volume("65", 20), Ok(65));
        assert_eq!(parse_volume("+5", 65), Ok(70));
        assert_eq!(parse_volume("-5", 65), Ok(60));
        assert_eq!(parse_volume("+20", 90), Ok(100));
        assert_eq!(parse_volume("-20", 10), Ok(0));
        assert_eq!(parse_volume("-10", 120), Ok(90));

        assert_eq!(VolumeSpec::parse("+5"), Ok(VolumeSpec::Up(5)));
        assert_eq!(VolumeSpec::parse("-150"), Ok(VolumeSpec::Down(100)));
        assert_eq!(VolumeSpec::parse("42"), Ok(VolumeSpec::Absolute(42)));

        assert!(parse_volume("101", 50).is_err());
        assert!(parse_volume("abc", 50).is_err());
        assert!(parse_volume("", 50).is_err());
    }

    #[test]
    fn formats_active_idle_and_offline_status_lines() {
        let active = PlaybackState {
            status: PlaybackStatus::Playing,
            is_active: true,
            position: PositionState {
                position_ms: 60_000,
                timestamp_ms: 1_000_000,
                speed: 1.5,
            },
            volume: VolumeState {
                volume: 72,
                is_muted: false,
            },
            item: Some(EntityEnvelope {
                uri: "spotify:track:abc".to_owned(),
                entity_type: "track".to_owned(),
                decorations: Decorations {
                    identity: IdentityDecorations {
                        name: "Title {artist}".to_owned(),
                        artists: vec![ArtistInfo {
                            name: "Artist One".to_owned(),
                            uri: String::new(),
                        }],
                    },
                    visual_identity: VisualIdentity {
                        cover: vec![CoverImage {
                            url: "https://cdn.example/cover.jpg".to_owned(),
                            size: "default".to_owned(),
                        }],
                    },
                    parent: Some(Box::new(EntityRef {
                        entity: EntityEnvelope {
                            decorations: Decorations {
                                identity: IdentityDecorations {
                                    name: "Album Name".to_owned(),
                                    ..Default::default()
                                },
                                ..Default::default()
                            },
                            ..Default::default()
                        },
                    })),
                    playback: PlaybackDecorations {
                        duration_ms: 180_000,
                    },
                    ..Default::default()
                },
            }),
            ..Default::default()
        };

        // 10_000 ms after timestamp_ms at 1.5x speed => 60_000 + 15_000 = 75_000 ms (1:15), remaining = 105_000 ms (1:45).
        let rendered = format_playback(
            Some(&active),
            "{icon} {status} | {title} | {artist} | {album} | {elapsed}/{remaining}/{duration} | {volume}% | {uri}",
            1_010_000,
        );
        assert!(rendered.contains("playing"));
        assert!(rendered.contains("Title {artist} | Artist One | Album Name"));
        assert!(rendered.contains("1:15/1:45/3:00"));
        assert!(rendered.contains("72%"));
        assert!(rendered.contains("spotify:track:abc"));

        let idle = PlaybackState::default();
        let idle_line = format_playback(Some(&idle), "{status}:{title}:{elapsed}", 1_010_000);
        assert_eq!(idle_line, "idle::0:00");

        let offline_line = format_playback(None, "{status}:{title}:{elapsed}", 1_010_000);
        assert_eq!(offline_line, "offline::0:00");

        let waybar_active: serde_json::Value = serde_json::from_str(&format_status_json(
            Some(&active),
            false,
            None,
            1_010_000,
            true,
        ))
        .unwrap();
        assert_eq!(waybar_active["class"], "playing");
        assert_eq!(waybar_active["alt"], "playing");
        assert_eq!(waybar_active["elapsed_ms"], 75_000);
        assert!(
            waybar_active["text"]
                .as_str()
                .unwrap()
                .contains("Title {artist}")
        );

        let waybar_offline: serde_json::Value =
            serde_json::from_str(&format_status_json(None, false, None, 1_010_000, false)).unwrap();
        assert_eq!(waybar_offline["class"], "offline");

        let waybar_unpaired: serde_json::Value =
            serde_json::from_str(&format_status_json(None, true, None, 1_010_000, false)).unwrap();
        assert_eq!(waybar_unpaired["class"], "unpaired");
        assert_eq!(waybar_unpaired["status"], "unpaired");

        assert!(format_uses_timer("{title} {elapsed}"));
        assert!(format_uses_timer("{remaining}"));
        assert!(!format_uses_timer("{icon} {title} - {artist}"));
    }
}
