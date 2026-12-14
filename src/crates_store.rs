use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::config::{non_empty_parent, write_atomic};

/// Spotify catalog entity type supported by Soloist and local crates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntityKind {
    Track,
    Album,
    Playlist,
    Episode,
    Show,
    Artist,
}

impl EntityKind {
    fn from_segment(segment: &str) -> Result<Self, UriError> {
        if segment.eq_ignore_ascii_case("track") {
            Ok(Self::Track)
        } else if segment.eq_ignore_ascii_case("album") {
            Ok(Self::Album)
        } else if segment.eq_ignore_ascii_case("playlist") {
            Ok(Self::Playlist)
        } else if segment.eq_ignore_ascii_case("episode") {
            Ok(Self::Episode)
        } else if segment.eq_ignore_ascii_case("show") {
            Ok(Self::Show)
        } else if segment.eq_ignore_ascii_case("artist") {
            Ok(Self::Artist)
        } else {
            Err(UriError::UnsupportedKind(segment.to_owned()))
        }
    }
}

impl fmt::Display for EntityKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Track => "track",
            Self::Album => "album",
            Self::Playlist => "playlist",
            Self::Episode => "episode",
            Self::Show => "show",
            Self::Artist => "artist",
        };
        f.write_str(s)
    }
}

/// Canonical Spotify URI (`spotify:<kind>:<id>`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SpotifyUri {
    pub kind: EntityKind,
    pub id: String,
}

impl SpotifyUri {
    /// Renders `<kind>:<id_prefix>` using up to the first 8 characters of the ID.
    pub fn placeholder_name(&self) -> String {
        let prefix = match self.id.char_indices().nth(8) {
            Some((idx, _)) => &self.id[..idx],
            None => &self.id,
        };
        format!("{}:{prefix}", self.kind)
    }
}

impl fmt::Display for SpotifyUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "spotify:{}:{}", self.kind, self.id)
    }
}

/// Errors returned while parsing a Spotify URI or `open.spotify.com` URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UriError {
    Empty,
    UnsupportedScheme,
    UnsupportedKind(String),
    InvalidId,
}

impl fmt::Display for UriError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("empty Spotify URI or URL"),
            Self::UnsupportedScheme => {
                f.write_str("expected a spotify: URI or http(s)://open.spotify.com URL")
            }
            Self::UnsupportedKind(kind) => write!(f, "unsupported Spotify entity kind: {kind}"),
            Self::InvalidId => f.write_str("invalid or missing Spotify ID"),
        }
    }
}

impl std::error::Error for UriError {}

/// Parses and normalizes a Spotify URI (`spotify:<kind>:<id>`) or `open.spotify.com` URL.
pub fn parse_spotify_uri(input: &str) -> Result<SpotifyUri, UriError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(UriError::Empty);
    }

    if let Some(rest) = strip_prefix_ascii_ci(trimmed, "spotify:") {
        let (raw_kind, raw_id) = rest.split_once(':').ok_or(UriError::InvalidId)?;
        if raw_kind.is_empty() {
            return Err(UriError::InvalidId);
        }
        let kind = EntityKind::from_segment(raw_kind)?;
        validate_spotify_id(raw_id)?;
        return Ok(SpotifyUri {
            kind,
            id: raw_id.to_owned(),
        });
    }

    if let Some(rest) = strip_prefix_ascii_ci(trimmed, "https://")
        .or_else(|| strip_prefix_ascii_ci(trimmed, "http://"))
    {
        // Drop query and fragment before splitting path segments so '?'/'#' params with '/' cannot pollute path parsing.
        let before_qf = rest.split(['?', '#']).next().unwrap_or(rest);
        let (host, raw_path) = before_qf.split_once('/').unwrap_or((before_qf, ""));
        if !host.eq_ignore_ascii_case("open.spotify.com") {
            return Err(UriError::UnsupportedScheme);
        }

        let path = raw_path.trim_matches('/');
        if path.is_empty() {
            return Err(UriError::InvalidId);
        }

        let mut segments = path.split('/');
        let first = segments.next().ok_or(UriError::InvalidId)?;
        let raw_kind = if is_intl_segment(first) {
            segments.next().ok_or(UriError::InvalidId)?
        } else {
            first
        };
        if raw_kind.is_empty() {
            return Err(UriError::InvalidId);
        }

        let kind = EntityKind::from_segment(raw_kind)?;
        let raw_id = segments.next().ok_or(UriError::InvalidId)?;
        if segments.next().is_some() {
            return Err(UriError::InvalidId);
        }
        validate_spotify_id(raw_id)?;

        return Ok(SpotifyUri {
            kind,
            id: raw_id.to_owned(),
        });
    }

    Err(UriError::UnsupportedScheme)
}

/// A bookmarked Spotify entity stored in `crates.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrateEntry {
    pub name: String,
    #[serde(default)]
    pub subtitle: String,
    pub kind: EntityKind,
    pub uri: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub added_at: String,
}

/// In-memory representation of local bookmarks persisted as `crates.toml`.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct CratesStore {
    entries: Vec<CrateEntry>,
}

#[derive(Debug, Default, Deserialize)]
struct CratesFile {
    #[serde(default, rename = "crate")]
    entries: Vec<CrateEntry>,
}

#[derive(Serialize)]
struct CratesFileRef<'a> {
    #[serde(rename = "crate")]
    entries: &'a [CrateEntry],
}

/// Errors returned while loading or saving `crates.toml`.
#[derive(Debug)]
pub enum StoreError {
    Io {
        path: PathBuf,
        source: io::Error,
    },
    Parse {
        path: PathBuf,
        source: toml::de::Error,
    },
    Serialize(toml::ser::Error),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(f, "I/O error at {}: {}", path.display(), source)
            }
            Self::Parse { path, source } => {
                write!(f, "failed to parse {}: {}", path.display(), source)
            }
            Self::Serialize(err) => write!(f, "failed to serialize crates store: {err}"),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Parse { source, .. } => Some(source),
            Self::Serialize(err) => Some(err),
        }
    }
}

impl From<toml::ser::Error> for StoreError {
    fn from(err: toml::ser::Error) -> Self {
        Self::Serialize(err)
    }
}

impl CratesStore {
    /// Loads crates from `path`, returning an empty store if the file does not exist.
    pub fn load(path: &Path) -> Result<Self, StoreError> {
        let raw = match fs::read_to_string(path) {
            Ok(content) => content,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => {
                return Err(StoreError::Io {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        let parsed: CratesFile = toml::from_str(&raw).map_err(|source| StoreError::Parse {
            path: path.to_path_buf(),
            source,
        })?;
        Ok(Self {
            entries: parsed.entries,
        })
    }

    /// Atomically persists crates to `path` via a sibling temporary file and rename.
    pub fn save(&self, path: &Path) -> Result<(), StoreError> {
        if let Some(parent) = non_empty_parent(path) {
            fs::create_dir_all(parent).map_err(|source| StoreError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let serialized = toml::to_string_pretty(&CratesFileRef {
            entries: &self.entries,
        })?;
        write_atomic(path, ".crates", serialized.as_bytes(), false).map_err(|source| {
            StoreError::Io {
                path: path.to_path_buf(),
                source,
            }
        })?;
        Ok(())
    }

    /// Inserts or updates a crate entry keyed by normalized URI. Returns `true` if newly inserted.
    pub fn add(&mut self, mut entry: CrateEntry) -> bool {
        let normalized_uri = match parse_spotify_uri(&entry.uri) {
            Ok(parsed) => {
                entry.kind = parsed.kind;
                parsed.to_string()
            }
            Err(_) => entry.uri.trim().to_owned(),
        };
        let clean_name = entry.name.trim();
        let clean_subtitle = entry.subtitle.trim();
        let clean_added_at = entry.added_at.trim();

        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|item| normalize_uri_str(&item.uri) == normalized_uri)
        {
            existing.uri = normalized_uri;
            existing.kind = entry.kind;
            if !clean_name.is_empty() {
                existing.name = clean_name.to_owned();
            }
            if !clean_subtitle.is_empty() {
                existing.subtitle = clean_subtitle.to_owned();
            }
            if existing.added_at.trim().is_empty() && !clean_added_at.is_empty() {
                existing.added_at = clean_added_at.to_owned();
            }
            merge_tags(&mut existing.tags, entry.tags);
            return false;
        }

        entry.uri = normalized_uri;
        entry.name = clean_name.to_owned();
        entry.subtitle = clean_subtitle.to_owned();
        entry.added_at = clean_added_at.to_owned();
        let mut clean_tags = Vec::new();
        merge_tags(&mut clean_tags, entry.tags);
        entry.tags = clean_tags;
        self.entries.push(entry);
        true
    }

    /// Removes and returns the first crate matching `query` by exact URI, exact name, or fuzzy score.
    pub fn remove_matching(&mut self, query: &str) -> Option<CrateEntry> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return None;
        }

        if let Ok(parsed) = parse_spotify_uri(trimmed) {
            let canonical = parsed.to_string();
            return self
                .entries
                .iter()
                .position(|e| e.uri == trimmed || normalize_uri_str(&e.uri) == canonical)
                .map(|idx| self.entries.remove(idx));
        }

        if let Some(idx) = self.entries.iter().position(|e| e.uri == trimmed) {
            return Some(self.entries.remove(idx));
        }

        let lower_query = trimmed.to_lowercase();
        if let Some(idx) = self
            .entries
            .iter()
            .position(|e| e.name.trim().to_lowercase() == lower_query)
        {
            return Some(self.entries.remove(idx));
        }

        let best_idx = self.search(trimmed, None).into_iter().next()?;
        Some(self.entries.remove(best_idx))
    }

    /// Returns all stored crate entries in insertion order.
    pub fn entries(&self) -> &[CrateEntry] {
        &self.entries
    }

    /// Returns entry indices matching optional `tag` and fuzzy `query`, sorted best-match first.
    pub fn search(&self, query: &str, tag: Option<&str>) -> Vec<usize> {
        let tag_filter = tag.map(str::trim).filter(|t| !t.is_empty());
        let trimmed_query = query.trim();

        if trimmed_query.is_empty() {
            return self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| matches_tag(entry, tag_filter))
                .map(|(idx, _)| idx)
                .collect();
        }

        let needle: Vec<char> = trimmed_query.chars().flat_map(char::to_lowercase).collect();
        let mut scored: Vec<(usize, i64)> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| matches_tag(entry, tag_filter))
            .filter_map(|(idx, entry)| score_entry(entry, &needle).map(|score| (idx, score)))
            .collect();

        scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        scored.into_iter().map(|(idx, _)| idx).collect()
    }
}

/// Metadata snapshot used to construct a [`CrateEntry`] from live or pasted Spotify entities.
pub(crate) struct LiveBookmarkMeta<'a> {
    pub raw_uri: &'a str,
    pub is_context: bool,
    pub explicit_name: Option<&'a str>,
    pub item_title: Option<&'a str>,
    pub item_album: Option<&'a str>,
    pub item_artists: &'a str,
    pub tags: Vec<String>,
}

/// Returns empty string when updating an already-stored URI without an explicit name so custom titles stay intact.
pub(crate) fn resolve_crate_entry_name(
    store: &CratesStore,
    canonical: &str,
    explicit: Option<&str>,
    fallback: impl FnOnce() -> String,
) -> String {
    if let Some(name) = explicit {
        return name.trim().to_owned();
    }
    let already_exists = store
        .entries()
        .iter()
        .any(|existing| normalize_uri_str(&existing.uri) == canonical);
    if already_exists {
        String::new()
    } else {
        fallback()
    }
}

/// Builds a [`CrateEntry`] for a live playing track or context while scoping context album/show metadata safely.
pub(crate) fn build_live_crate_entry(
    store: &CratesStore,
    meta: LiveBookmarkMeta<'_>,
) -> Result<CrateEntry, UriError> {
    let parsed = parse_spotify_uri(meta.raw_uri)?;
    let canonical = parsed.to_string();
    let name = resolve_crate_entry_name(store, &canonical, meta.explicit_name, || {
        if meta.is_context {
            match parsed.kind {
                EntityKind::Album | EntityKind::Show => meta
                    .item_album
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| parsed.placeholder_name()),
                _ => parsed.placeholder_name(),
            }
        } else {
            meta.item_title
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| parsed.placeholder_name())
        }
    });
    let subtitle = if meta.is_context && parsed.kind != EntityKind::Album {
        String::new()
    } else {
        meta.item_artists.trim().to_owned()
    };

    Ok(CrateEntry {
        name,
        subtitle,
        kind: parsed.kind,
        uri: canonical,
        tags: meta.tags,
        added_at: today_utc_date(),
    })
}

/// Formats today's UTC date as `YYYY-MM-DD`.
pub(crate) fn today_utc_date() -> String {
    let days = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| (d.as_secs() / 86_400) as i64)
        .unwrap_or(0);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

// Howard Hinnant's days-to-civil formula (inverse of days_from_civil in soloist/daemon.rs).
pub(crate) fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

fn strip_prefix_ascii_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

fn is_intl_segment(segment: &str) -> bool {
    let Some(locale) = strip_prefix_ascii_ci(segment, "intl-") else {
        return false;
    };
    !locale.is_empty()
        && locale
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn validate_spotify_id(id: &str) -> Result<(), UriError> {
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(UriError::InvalidId);
    }
    Ok(())
}

fn normalize_uri_str(raw: &str) -> String {
    match parse_spotify_uri(raw) {
        Ok(parsed) => parsed.to_string(),
        Err(_) => raw.trim().to_owned(),
    }
}

fn merge_tags(target: &mut Vec<String>, incoming: Vec<String>) {
    for tag in incoming {
        let clean = tag.trim();
        if clean.is_empty() {
            continue;
        }
        if !target
            .iter()
            .any(|existing| existing.trim().eq_ignore_ascii_case(clean))
        {
            target.push(clean.to_owned());
        }
    }
}

fn matches_tag(entry: &CrateEntry, tag_filter: Option<&str>) -> bool {
    match tag_filter {
        Some(filter) => entry
            .tags
            .iter()
            .any(|t| t.trim().eq_ignore_ascii_case(filter)),
        None => true,
    }
}

fn score_entry(entry: &CrateEntry, needle: &[char]) -> Option<i64> {
    let mut best: Option<i64> = None;

    let mut consider = |field: &str, bonus: i64| {
        if let Some(score) = fuzzy_score_field(field, needle) {
            let total = score + bonus;
            best = Some(best.map_or(total, |prev| prev.max(total)));
        }
    };

    consider(&entry.name, 100);
    if !entry.subtitle.is_empty() {
        consider(&entry.subtitle, 50);
        let sub_name = format!("{} {}", entry.subtitle, entry.name);
        consider(&sub_name, 0);
        let name_sub = format!("{} {}", entry.name, entry.subtitle);
        consider(&name_sub, 0);
    }
    for tag in &entry.tags {
        consider(tag, 30);
    }

    best
}

fn fuzzy_score_field(field: &str, needle: &[char]) -> Option<i64> {
    let hay: Vec<char> = field.chars().flat_map(char::to_lowercase).collect();
    let m = needle.len();
    let n = hay.len();
    if m == 0 || m > n {
        return None;
    }

    let mut matched = 0;
    for &ch in &hay {
        if ch == needle[matched] {
            matched += 1;
            if matched == m {
                break;
            }
        }
    }
    if matched < m {
        return None;
    }

    let mut bonus = 0;
    if hay == needle {
        bonus += 1000;
    } else if hay.starts_with(needle) {
        bonus += 500;
    } else if hay.windows(m).any(|w| w == needle) {
        bonus += 300;
    }

    // Cap DP table size for unexpectedly huge metadata strings while keeping exact ranking on normal fields.
    if m > 64 || n > 512 {
        return Some(bonus);
    }

    const NEG_INF: i64 = i64::MIN / 4;
    let is_boundary: Vec<bool> = (0..n)
        .map(|i| i == 0 || !hay[i - 1].is_alphanumeric())
        .collect();

    let mut prev: Vec<i64> = (0..n)
        .map(|i| {
            if hay[i] == needle[0] {
                let boundary = if is_boundary[i] { 20 } else { 0 };
                let leading = 16 - i.min(16) as i64;
                10 + boundary + leading
            } else {
                NEG_INF
            }
        })
        .collect();

    let mut curr = vec![NEG_INF; n];
    for &target in &needle[1..] {
        curr.fill(NEG_INF);
        let mut best_gapped = NEG_INF;

        for i in 0..n {
            if i >= 2 && prev[i - 2] > NEG_INF / 2 {
                best_gapped = best_gapped.max(prev[i - 2] + (i - 2) as i64);
            }
            if hay[i] != target {
                continue;
            }
            let consecutive = if i >= 1 && prev[i - 1] > NEG_INF / 2 {
                prev[i - 1] + 25
            } else {
                NEG_INF
            };
            let gapped = if best_gapped > NEG_INF / 2 {
                best_gapped - (i as i64 - 1)
            } else {
                NEG_INF
            };
            let best_prev = consecutive.max(gapped);
            if best_prev > NEG_INF / 2 {
                let boundary = if is_boundary[i] { 20 } else { 0 };
                curr[i] = best_prev + 10 + boundary;
            }
        }
        std::mem::swap(&mut prev, &mut curr);
    }

    let subseq = prev.into_iter().max().unwrap_or(0);
    Some(bonus + subseq)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::tests::TempTestDir;
    use std::error::Error;
    use std::ffi::OsString;
    use std::fs;

    #[test]
    fn parses_canonical_uris_and_regional_urls_with_tracking_params() {
        let a = parse_spotify_uri(
            "https://open.spotify.com/intl-fr/album/6R0ynY7ELXiVWq321y0634?si=abc123#frag",
        )
        .unwrap();
        assert_eq!(a.kind, EntityKind::Album);
        assert_eq!(a.to_string(), "spotify:album:6R0ynY7ELXiVWq321y0634");
        assert_eq!(a.placeholder_name(), "album:6R0ynY7E");

        let b = parse_spotify_uri("  https://open.spotify.com/track/4ziqqoW1o3P5EhNqK6CPb1/  ")
            .unwrap();
        assert_eq!(b.to_string(), "spotify:track:4ziqqoW1o3P5EhNqK6CPb1");

        let c = parse_spotify_uri("spotify:playlist:37i9dQZF1DXcBWIGoYBM5M").unwrap();
        assert_eq!(c.kind, EntityKind::Playlist);
    }

    #[test]
    fn parses_all_kinds_http_case_insensitive_host_and_short_placeholder() {
        let ep =
            parse_spotify_uri("http://open.spotify.com/episode/512ojhOuo1ktJprKbVcKyQ").unwrap();
        assert_eq!(ep.kind, EntityKind::Episode);
        assert_eq!(ep.to_string(), "spotify:episode:512ojhOuo1ktJprKbVcKyQ");

        let show = parse_spotify_uri("HTTPS://OPEN.SPOTIFY.COM/show/4rOoJ6Egrf8K2IrywzwOMk?si=xyz")
            .unwrap();
        assert_eq!(show.kind, EntityKind::Show);
        assert_eq!(show.to_string(), "spotify:show:4rOoJ6Egrf8K2IrywzwOMk");

        let artist = parse_spotify_uri("Spotify:Artist:4Z8W4fKeB5YxbusRsdQVPb").unwrap();
        assert_eq!(artist.kind, EntityKind::Artist);
        assert_eq!(artist.to_string(), "spotify:artist:4Z8W4fKeB5YxbusRsdQVPb");

        let regional_with_slash_in_query = parse_spotify_uri(
            "https://open.spotify.com/intl-en-GB/track/abc12?redirect=foo/bar#1:23",
        )
        .unwrap();
        assert_eq!(regional_with_slash_in_query.kind, EntityKind::Track);
        assert_eq!(regional_with_slash_in_query.id, "abc12");
        assert_eq!(
            regional_with_slash_in_query.placeholder_name(),
            "track:abc12"
        );
    }

    #[test]
    fn rejects_local_malformed_and_non_spotify_urls() {
        assert_eq!(parse_spotify_uri(""), Err(UriError::Empty));
        assert_eq!(parse_spotify_uri("   \t\n "), Err(UriError::Empty));
        assert_eq!(
            parse_spotify_uri("open.spotify.com/track/4ziqqoW1o3P5EhNqK6CPb1"),
            Err(UriError::UnsupportedScheme)
        );
        assert_eq!(
            parse_spotify_uri("ftp://open.spotify.com/track/4ziqqoW1o3P5EhNqK6CPb1"),
            Err(UriError::UnsupportedScheme)
        );
        assert_eq!(
            parse_spotify_uri("https://example.com/track/abc123"),
            Err(UriError::UnsupportedScheme)
        );
        assert_eq!(
            parse_spotify_uri("https://open.spotify.com.evil.com/track/abc123"),
            Err(UriError::UnsupportedScheme)
        );
        assert_eq!(
            parse_spotify_uri("spotify:local:artist:album:track:123"),
            Err(UriError::UnsupportedKind("local".into()))
        );
        assert_eq!(
            parse_spotify_uri("spotify:user:foo:playlist:37i9dQZF1DXcBWIGoYBM5M"),
            Err(UriError::UnsupportedKind("user".into()))
        );
        assert_eq!(
            parse_spotify_uri("https://open.spotify.com/user/foo/playlist/37i9dQZF1DXcBWIGoYBM5M"),
            Err(UriError::UnsupportedKind("user".into()))
        );
        assert_eq!(
            parse_spotify_uri("https://open.spotify.com/embed/track/4ziqqoW1o3P5EhNqK6CPb1"),
            Err(UriError::UnsupportedKind("embed".into()))
        );
        assert_eq!(
            parse_spotify_uri("https://open.spotify.com/track/not!valid"),
            Err(UriError::InvalidId)
        );
        assert_eq!(
            parse_spotify_uri("https://open.spotify.com/track/"),
            Err(UriError::InvalidId)
        );
        assert_eq!(
            parse_spotify_uri("https://open.spotify.com/track"),
            Err(UriError::InvalidId)
        );
        assert_eq!(
            parse_spotify_uri("https://open.spotify.com/intl-fr/"),
            Err(UriError::InvalidId)
        );
        assert_eq!(
            parse_spotify_uri("https://open.spotify.com/track/4ziqqoW1o3P5EhNqK6CPb1/extra"),
            Err(UriError::InvalidId)
        );
        assert_eq!(
            parse_spotify_uri("spotify:track:abc:extra"),
            Err(UriError::InvalidId)
        );
        assert_eq!(
            parse_spotify_uri("spotify:track:"),
            Err(UriError::InvalidId)
        );
        assert_eq!(parse_spotify_uri("spotify:track"), Err(UriError::InvalidId));
        assert_eq!(parse_spotify_uri("spotify:"), Err(UriError::InvalidId));
        assert_eq!(
            parse_spotify_uri("https://open.spotify.com"),
            Err(UriError::InvalidId)
        );
        assert_eq!(
            parse_spotify_uri("https://open.spotify.com/"),
            Err(UriError::InvalidId)
        );
        assert_eq!(
            parse_spotify_uri("https://open.spotify.com/intl-fr"),
            Err(UriError::InvalidId)
        );
        assert_eq!(
            parse_spotify_uri("https://open.spotify.com/track//4ziqqoW1o3P5EhNqK6CPb1"),
            Err(UriError::InvalidId)
        );

        let err: &dyn Error = &UriError::UnsupportedKind("podcast".into());
        assert!(err.to_string().contains("podcast"));
    }

    #[test]
    fn crates_store_roundtrip_dedup_and_fuzzy_search() {
        let dir = TempTestDir::new("roundtrip");
        let path = dir.path().join("nested/crates.toml");

        let mut store = CratesStore::load(&path).unwrap();
        assert!(store.entries().is_empty());

        store.save(&path).unwrap();
        assert_eq!(CratesStore::load(&path).unwrap(), store);

        let inserted = store.add(CrateEntry {
            name: "Hurry Up".into(),
            subtitle: "".into(),
            kind: EntityKind::Album,
            uri: "https://open.spotify.com/intl-fr/album/6R0ynY7ELXiVWq321y0634?si=abc".into(),
            tags: vec![" synth ".into(), "".into(), "SYNTH".into()],
            added_at: "2026-12-14".into(),
        });
        assert!(inserted);
        assert_eq!(store.entries().len(), 1);
        assert_eq!(
            store.entries()[0].uri,
            "spotify:album:6R0ynY7ELXiVWq321y0634"
        );
        assert_eq!(store.entries()[0].tags, vec!["synth".to_string()]);

        let inserted_dup = store.add(CrateEntry {
            name: "Hurry Up, We're Dreaming".into(),
            subtitle: "M83".into(),
            kind: EntityKind::Album,
            uri: "spotify:album:6R0ynY7ELXiVWq321y0634".into(),
            tags: vec!["Synth".into(), "focus".into()],
            added_at: "2026-12-15".into(),
        });
        assert!(!inserted_dup);
        assert_eq!(store.entries().len(), 1);
        assert_eq!(store.entries()[0].name, "Hurry Up, We're Dreaming");
        assert_eq!(store.entries()[0].subtitle, "M83");
        assert_eq!(store.entries()[0].added_at, "2026-12-14");
        assert_eq!(store.entries()[0].tags, vec!["synth", "focus"]);

        store.save(&path).unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.contains("[[crate]]"));

        let reloaded = CratesStore::load(&path).unwrap();
        assert_eq!(reloaded, store);

        assert_eq!(reloaded.search("huwd", Some("focus")), vec![0]);
        assert_eq!(reloaded.search("huwd", Some(" Focus ")), vec![0]);
        assert_eq!(reloaded.search("huwd", Some("")), vec![0]);
        assert_eq!(reloaded.search("huwd", Some("   ")), vec![0]);
        assert_eq!(reloaded.search("", Some("")), vec![0]);
        assert!(reloaded.search("huwd", Some("metal")).is_empty());
        assert_eq!(reloaded.search("   ", None), vec![0]);
        assert_eq!(reloaded.search("hurry m83", None), vec![0]);
        assert_eq!(reloaded.search("m83 hurry", None), vec![0]);

        let dir_entries: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(dir_entries, vec![OsString::from("crates.toml")]);

        assert!(store.remove_matching("does-not-exist").is_none());
        let removed = store
            .remove_matching("https://open.spotify.com/album/6R0ynY7ELXiVWq321y0634?si=xyz")
            .unwrap();
        assert_eq!(removed.name, "Hurry Up, We're Dreaming");
        assert!(store.entries().is_empty());
        assert!(store.remove_matching("").is_none());
    }

    #[test]
    fn search_ranks_prefix_and_word_hits_and_remove_matching_precedence() {
        let mut store = CratesStore::default();
        store.add(CrateEntry {
            name: "Ambient Dreaming".into(),
            subtitle: "Various".into(),
            kind: EntityKind::Playlist,
            uri: "spotify:playlist:1111111111111111111111".into(),
            tags: vec!["ambient".into()],
            added_at: "2026-12-14".into(),
        });
        store.add(CrateEntry {
            name: "Dream Pop Classics".into(),
            subtitle: "Beach House".into(),
            kind: EntityKind::Playlist,
            uri: "spotify:playlist:2222222222222222222222".into(),
            tags: vec!["dream".into()],
            added_at: "2026-12-14".into(),
        });
        store.add(CrateEntry {
            name: "Midnight Drive".into(),
            subtitle: "Synthwave".into(),
            kind: EntityKind::Album,
            uri: "spotify:album:3333333333333333333333".into(),
            tags: vec!["night".into()],
            added_at: "2026-12-14".into(),
        });

        let dream_hits = store.search("dream", None);
        assert_eq!(dream_hits[0], 1);
        assert!(dream_hits.contains(&0));
        assert!(!dream_hits.contains(&2));

        // Do not spuriously match "spotify:" URI prefix across entries.
        assert!(store.search("spotify", None).is_empty());

        // Matches subtitle and combined subtitle+name.
        assert_eq!(store.search("beach", None), vec![1]);
        assert_eq!(store.search("night", None), vec![2]);

        // Exact case-insensitive name beats fuzzy match; then fuzzy removes best hit.
        let exact = store.remove_matching("ambient dreaming").unwrap();
        assert_eq!(exact.uri, "spotify:playlist:1111111111111111111111");

        let fuzzy = store.remove_matching("drive").unwrap();
        assert_eq!(fuzzy.name, "Midnight Drive");
    }

    #[test]
    fn load_handles_defaults_parse_errors_and_atomic_save_failure_cleanup() {
        let dir = TempTestDir::new("errors");
        let empty_path = dir.path().join("empty.toml");
        fs::write(&empty_path, "").unwrap();
        assert!(CratesStore::load(&empty_path).unwrap().entries().is_empty());

        let minimal_path = dir.path().join("minimal.toml");
        fs::write(
            &minimal_path,
            "[[crate]]\nname = \"Untrue\"\nkind = \"album\"\nuri = \"spotify:album:12345678\"\n",
        )
        .unwrap();
        let minimal = CratesStore::load(&minimal_path).unwrap();
        assert_eq!(minimal.entries().len(), 1);
        assert_eq!(minimal.entries()[0].subtitle, "");
        assert!(minimal.entries()[0].tags.is_empty());
        assert_eq!(minimal.entries()[0].added_at, "");

        let bad_path = dir.path().join("bad.toml");
        fs::write(&bad_path, "[[crate]\nname = 123").unwrap();
        let err = CratesStore::load(&bad_path).unwrap_err();
        assert!(matches!(err, StoreError::Parse { ref path, .. } if path == &bad_path));
        assert!(err.source().is_some());
        assert!(err.to_string().contains("failed to parse"));
        assert!(err.to_string().contains(&bad_path.display().to_string()));

        let io_err = CratesStore::load(dir.path()).unwrap_err();
        assert!(matches!(io_err, StoreError::Io { ref path, .. } if path == dir.path()));
        assert!(io_err.source().is_some());

        let target_is_dir = dir.path().join("dir_target.toml");
        fs::create_dir_all(&target_is_dir).unwrap();
        let save_err = minimal.save(&target_is_dir).unwrap_err();
        assert!(matches!(save_err, StoreError::Io { ref path, .. } if path == &target_is_dir));

        let remaining: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(
            !remaining
                .iter()
                .any(|n| n.to_string_lossy().ends_with(".tmp"))
        );
    }

    #[test]
    fn handles_untrimmed_toml_whitespace_uri_kind_sync_unmatched_uri_rm_and_utf8_search() {
        let dir = TempTestDir::new("polish");
        let path = dir.path().join("crates.toml");
        fs::write(
            &path,
            "[[crate]]\nname = \"track 111\"\nkind = \"track\"\nuri = \"spotify:track:99999999\"\ntags = [\"  focus  \", \"   \"]\nadded_at = \"   \"\n",
        )
        .unwrap();

        let mut store = CratesStore::load(&path).unwrap();
        assert_eq!(store.search("", Some("focus")), vec![0]);
        assert_eq!(store.search("track", Some("")), vec![0]);

        // Unmatched valid Spotify URI must return None instead of fuzzy-removing "track 111".
        assert!(
            store
                .remove_matching("https://open.spotify.com/track/1111111111111111111111")
                .is_none()
        );
        assert_eq!(store.entries().len(), 1);

        // Deduping against hand-edited entry preserves trimmed tag uniqueness and populates whitespace added_at.
        let inserted = store.add(CrateEntry {
            name: "Track 111".into(),
            subtitle: "Artist".into(),
            kind: EntityKind::Album, // intentionally mismatched; should sync to Track from URI
            uri: "spotify:track:99999999".into(),
            tags: vec!["Focus".into(), "late".into()],
            added_at: "2026-12-14".into(),
        });
        assert!(!inserted);
        assert_eq!(store.entries()[0].kind, EntityKind::Track);
        assert_eq!(store.entries()[0].added_at, "2026-12-14");
        assert_eq!(store.entries()[0].tags, vec!["  focus  ", "   ", "late"]);

        // Adding a new entry with mismatched kind syncs kind from URI.
        assert!(store.add(CrateEntry {
            name: "東京 🎧 Midnight".into(),
            subtitle: "Björk".into(),
            kind: EntityKind::Track, // intentionally mismatched; URI is album
            uri: "https://open.spotify.com/album/77777777".into(),
            tags: vec!["東京".into()],
            added_at: "2026-12-14".into(),
        }));
        assert_eq!(store.entries()[1].kind, EntityKind::Album);
        assert_eq!(store.search("東京", None), vec![1]);
        assert_eq!(store.search("🎧night", None), vec![1]);
        assert_eq!(store.search("björ", None), vec![1]);
    }
}
