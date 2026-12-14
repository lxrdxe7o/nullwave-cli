pub mod client;
pub mod daemon;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

fn deserialize_speed<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<f64>::deserialize(deserializer)?.unwrap_or(1.0))
}

fn deserialize_str_or_null<'de, D, T, F>(deserializer: D, map_fn: F) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default,
    F: FnOnce(&str) -> T,
{
    struct StrOrNullVisitor<F>(F);

    impl<'de, T, F> serde::de::Visitor<'de> for StrOrNullVisitor<F>
    where
        T: Default,
        F: FnOnce(&str) -> T,
    {
        type Value = T;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a string or null")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(T::default())
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(T::default())
        }

        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
            Ok((self.0)(v))
        }

        fn visit_some<D2: Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> Result<Self::Value, D2::Error> {
            deserializer.deserialize_str(self)
        }
    }

    deserializer.deserialize_option(StrOrNullVisitor(map_fn))
}

fn clamp_volume_number(num: &serde_json::Number) -> u8 {
    if let Some(u) = num.as_u64() {
        return u.min(100) as u8;
    }
    if let Some(i) = num.as_i64() {
        return i.clamp(0, 100) as u8;
    }
    if let Some(f) = num.as_f64() && f.is_finite() {
        return f.clamp(0.0, 100.0).round() as u8;
    }
    0
}

fn deserialize_available_actions<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct ActionsVisitor;

    impl<'de> serde::de::Visitor<'de> for ActionsVisitor {
        type Value = Vec<String>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an array or object of available actions")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some(item) = seq.next_element::<Option<String>>()? {
                if let Some(s) = item {
                    out.push(s);
                }
            }
            Ok(out)
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some((key, _)) = map.next_entry::<String, serde::de::IgnoredAny>()? {
                out.push(key);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_any(ActionsVisitor)
}

/// Playback repeat mode supported by Soloist.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RepeatMode {
    #[default]
    Off,
    Context,
    Track,
}

impl RepeatMode {
    /// Cycles through `Off -> Context -> Track -> Off`.
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::Context,
            Self::Context => Self::Track,
            Self::Track => Self::Off,
        }
    }
}

impl<'de> Deserialize<'de> for RepeatMode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserialize_str_or_null(deserializer, |s| {
            if s.eq_ignore_ascii_case("context") {
                Self::Context
            } else if s.eq_ignore_ascii_case("track") {
                Self::Track
            } else {
                Self::Off
            }
        })
    }
}

/// Current player transport status reported by Soloist.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PlaybackStatus {
    Playing,
    Paused,
    Buffering,
    #[default]
    Idle,
}

impl<'de> Deserialize<'de> for PlaybackStatus {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserialize_str_or_null(deserializer, |s| {
            if s.eq_ignore_ascii_case("playing") {
                Self::Playing
            } else if s.eq_ignore_ascii_case("paused") {
                Self::Paused
            } else if s.eq_ignore_ascii_case("buffering") {
                Self::Buffering
            } else {
                Self::Idle
            }
        })
    }
}

/// Origin of an entry in Soloist's playback queue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueueSource {
    Queue,
    Context,
    Autoplay,
    Unknown(String),
}

impl Default for QueueSource {
    fn default() -> Self {
        Self::Unknown(String::new())
    }
}

impl Serialize for QueueSource {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let s = match self {
            Self::Queue => "queue",
            Self::Context => "context",
            Self::Autoplay => "autoplay",
            Self::Unknown(other) => other.as_str(),
        };
        serializer.serialize_str(s)
    }
}

impl<'de> Deserialize<'de> for QueueSource {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserialize_str_or_null(deserializer, |s| {
            if s.eq_ignore_ascii_case("queue") {
                Self::Queue
            } else if s.eq_ignore_ascii_case("context") {
                Self::Context
            } else if s.eq_ignore_ascii_case("autoplay") {
                Self::Autoplay
            } else {
                Self::Unknown(s.to_owned())
            }
        })
    }
}

/// Outbound command sent to the Soloist WebSocket server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SoloistCommand {
    Play { uri: Option<String> },
    Pause,
    SkipNext,
    SkipPrev,
    Seek { position_ms: u64 },
    SetVolume { volume: u8 },
    SetShuffle { enabled: bool },
    SetRepeat { mode: RepeatMode },
    AddToQueue { uri: String },
    GetQueue { limit: Option<u32> },
    Activate,
    Deactivate,
}

#[derive(Serialize)]
struct OutboundCommand<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(flatten)]
    body: OutboundCommandBody<'a>,
}

#[derive(Serialize)]
#[serde(tag = "command", rename_all = "snake_case")]
enum OutboundCommandBody<'a> {
    Play {
        #[serde(skip_serializing_if = "Option::is_none")]
        uri: Option<&'a str>,
    },
    Pause,
    SkipNext,
    SkipPrev,
    Seek {
        position_ms: u64,
    },
    SetVolume {
        volume: u8,
    },
    SetShuffle {
        enabled: bool,
    },
    SetRepeat {
        mode: RepeatMode,
    },
    SetRepeatContext {
        enabled: bool,
    },
    SetRepeatTrack {
        enabled: bool,
    },
    AddToQueue {
        uri: &'a str,
    },
    GetQueue {
        #[serde(skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    Activate,
    Deactivate,
}

impl SoloistCommand {
    /// Serializes the command to the Soloist WebSocket JSON wire format.
    pub fn to_json(&self) -> String {
        let body = match self {
            Self::Play { uri } => OutboundCommandBody::Play {
                uri: uri.as_deref(),
            },
            Self::Pause => OutboundCommandBody::Pause,
            Self::SkipNext => OutboundCommandBody::SkipNext,
            Self::SkipPrev => OutboundCommandBody::SkipPrev,
            Self::Seek { position_ms } => OutboundCommandBody::Seek {
                position_ms: *position_ms,
            },
            Self::SetVolume { volume } => OutboundCommandBody::SetVolume {
                volume: (*volume).min(100),
            },
            Self::SetShuffle { enabled } => OutboundCommandBody::SetShuffle { enabled: *enabled },
            Self::SetRepeat { mode } => OutboundCommandBody::SetRepeat { mode: *mode },
            Self::AddToQueue { uri } => OutboundCommandBody::AddToQueue { uri: uri.as_str() },
            Self::GetQueue { limit } => OutboundCommandBody::GetQueue { limit: *limit },
            Self::Activate => OutboundCommandBody::Activate,
            Self::Deactivate => OutboundCommandBody::Deactivate,
        };
        let payload = OutboundCommand {
            kind: "command",
            body,
        };
        serde_json::to_string(&payload)
            .expect("outbound SoloistCommand serialization is infallible")
    }

    /// Serializes the command to one or more Soloist WebSocket JSON wire frames.
    pub fn to_wire_frames(&self) -> Vec<String> {
        let serialize_body = |body: OutboundCommandBody<'_>| {
            let payload = OutboundCommand {
                kind: "command",
                body,
            };
            serde_json::to_string(&payload)
                .expect("outbound SoloistCommand serialization is infallible")
        };
        match self {
            Self::SetRepeat { mode } => match mode {
                RepeatMode::Off => vec![
                    serialize_body(OutboundCommandBody::SetRepeatTrack { enabled: false }),
                    serialize_body(OutboundCommandBody::SetRepeatContext { enabled: false }),
                ],
                RepeatMode::Context => vec![
                    serialize_body(OutboundCommandBody::SetRepeatTrack { enabled: false }),
                    serialize_body(OutboundCommandBody::SetRepeatContext { enabled: true }),
                ],
                RepeatMode::Track => vec![
                    serialize_body(OutboundCommandBody::SetRepeatContext { enabled: false }),
                    serialize_body(OutboundCommandBody::SetRepeatTrack { enabled: true }),
                ],
            },
            _ => vec![self.to_json()],
        }
    }
}

/// Artwork entry inside an entity's visual identity decorations.
#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CoverImage {
    #[serde(deserialize_with = "null_as_default")]
    pub url: String,
    #[serde(deserialize_with = "null_as_default")]
    pub size: String,
}

/// Artist credit entry inside `decorations.identity.artists`.
#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ArtistInfo {
    #[serde(deserialize_with = "null_as_default")]
    pub name: String,
    #[serde(deserialize_with = "null_as_default")]
    pub uri: String,
}

/// Core identity metadata under `decorations.identity`.
#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IdentityDecorations {
    #[serde(deserialize_with = "null_as_default")]
    pub name: String,
    #[serde(deserialize_with = "null_as_default")]
    pub artists: Vec<ArtistInfo>,
}

/// Visual artwork container under `decorations.visual_identity`.
#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VisualIdentity {
    #[serde(deserialize_with = "null_as_default")]
    pub cover: Vec<CoverImage>,
}

/// Wrapper for related entities in `creators[]` and `parent`.
#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EntityRef {
    #[serde(deserialize_with = "null_as_default")]
    pub entity: EntityEnvelope,
}

/// Playback timing metadata under `decorations.playback`.
#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlaybackDecorations {
    #[serde(deserialize_with = "null_as_default")]
    pub duration_ms: u64,
}

/// Metadata decorations attached to a Soloist catalog entity.
#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Decorations {
    #[serde(deserialize_with = "null_as_default")]
    pub identity: IdentityDecorations,
    #[serde(deserialize_with = "null_as_default")]
    pub visual_identity: VisualIdentity,
    #[serde(deserialize_with = "null_as_default")]
    pub creators: Vec<EntityRef>,
    pub parent: Option<Box<EntityRef>>,
    #[serde(deserialize_with = "null_as_default")]
    pub playback: PlaybackDecorations,
}

/// Catalog entity payload used in playback and queue events.
#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EntityEnvelope {
    #[serde(deserialize_with = "null_as_default")]
    pub uri: String,
    #[serde(deserialize_with = "null_as_default")]
    pub entity_type: String,
    #[serde(deserialize_with = "null_as_default")]
    pub decorations: Decorations,
}

impl EntityEnvelope {
    /// Returns the entity display title, or empty string if absent.
    pub fn title(&self) -> &str {
        self.decorations.identity.name.trim()
    }

    /// Formats non-empty unique creator/artist names joined with `", "`.
    pub fn artists_display(&self) -> String {
        let mut names: Vec<&str> = Vec::new();
        let creator_names = self
            .decorations
            .creators
            .iter()
            .map(|c| c.entity.decorations.identity.name.as_str());
        let identity_names = self
            .decorations
            .identity
            .artists
            .iter()
            .map(|a| a.name.as_str());

        for raw in creator_names.chain(identity_names) {
            let name = raw.trim();
            if !name.is_empty() && !names.contains(&name) {
                names.push(name);
            }
        }
        names.join(", ")
    }

    /// Returns the parent album or show name when present and non-empty.
    pub fn album_name(&self) -> Option<&str> {
        let name = self
            .decorations
            .parent
            .as_ref()?
            .entity
            .decorations
            .identity
            .name
            .trim();
        (!name.is_empty()).then_some(name)
    }

    /// Returns track/episode duration in milliseconds (`0` when unknown).
    pub fn duration_ms(&self) -> u64 {
        self.decorations.playback.duration_ms
    }

    /// Selects the highest-priority non-empty cover image URL.
    pub fn best_cover_url(&self) -> Option<&str> {
        let covers = &self.decorations.visual_identity.cover;
        for preferred in ["large", "xlarge", "default", "small"] {
            if let Some(cover) = covers
                .iter()
                .find(|c| c.size.eq_ignore_ascii_case(preferred) && !c.url.trim().is_empty())
            {
                return Some(cover.url.trim());
            }
        }
        covers
            .iter()
            .find(|c| !c.url.trim().is_empty())
            .map(|c| c.url.trim())
    }
}

/// Playback timeline anchor reported by Soloist.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PositionState {
    #[serde(deserialize_with = "null_as_default")]
    pub position_ms: u64,
    #[serde(deserialize_with = "null_as_default")]
    pub timestamp_ms: u64,
    #[serde(deserialize_with = "deserialize_speed")]
    pub speed: f64,
}

impl Default for PositionState {
    fn default() -> Self {
        Self {
            position_ms: 0,
            timestamp_ms: 0,
            speed: 1.0,
        }
    }
}

/// Device volume state (`0..=100` and mute flag).
#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize)]
pub struct VolumeState {
    pub volume: u8,
    pub is_muted: bool,
}

impl<'de> Deserialize<'de> for VolumeState {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct VolumeVisitor;

        impl<'de> serde::de::Visitor<'de> for VolumeVisitor {
            type Value = VolumeState;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a volume integer or object")
            }

            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(VolumeState {
                    volume: v.min(100) as u8,
                    is_muted: false,
                })
            }

            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(VolumeState {
                    volume: v.clamp(0, 100) as u8,
                    is_muted: false,
                })
            }

            fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
                let volume = if v.is_finite() {
                    v.clamp(0.0, 100.0).round() as u8
                } else {
                    0
                };
                Ok(VolumeState {
                    volume,
                    is_muted: false,
                })
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(VolumeState::default())
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(VolumeState::default())
            }

            fn visit_some<D2: Deserializer<'de>>(
                self,
                deserializer: D2,
            ) -> Result<Self::Value, D2::Error> {
                deserializer.deserialize_any(self)
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut state = VolumeState::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "volume" => {
                            if let Some(num) = map.next_value::<Option<serde_json::Number>>()? {
                                state.volume = clamp_volume_number(&num);
                            }
                        }
                        "is_muted" => {
                            state.is_muted = map.next_value::<Option<bool>>()?.unwrap_or(false);
                        }
                        _ => {
                            let _ = map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                }
                Ok(state)
            }
        }

        deserializer.deserialize_any(VolumeVisitor)
    }
}

/// Shuffle, repeat, and speed playback toggles.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlaybackOptions {
    #[serde(deserialize_with = "null_as_default")]
    pub shuffle: bool,
    pub repeat: RepeatMode,
    #[serde(deserialize_with = "deserialize_speed")]
    pub playback_speed: f64,
}

impl Default for PlaybackOptions {
    fn default() -> Self {
        Self {
            shuffle: false,
            repeat: RepeatMode::Off,
            playback_speed: 1.0,
        }
    }
}

/// Active playback container (album, playlist, artist, show, etc.).
#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlaybackContext {
    #[serde(deserialize_with = "null_as_default")]
    pub uri: String,
    #[serde(
        rename = "type",
        alias = "entity_type",
        deserialize_with = "null_as_default"
    )]
    pub kind: String,
    #[serde(deserialize_with = "null_as_default")]
    pub decorations: Decorations,
}

impl PlaybackContext {
    /// Returns the context display name when present and non-empty.
    pub fn name(&self) -> Option<&str> {
        let name = self.decorations.identity.name.trim();
        (!name.is_empty()).then_some(name)
    }
}

/// Full player snapshot emitted by `playback_state` events.
#[derive(Default, Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlaybackState {
    pub status: PlaybackStatus,
    pub item: Option<EntityEnvelope>,
    pub context: Option<PlaybackContext>,
    #[serde(deserialize_with = "null_as_default")]
    pub position: PositionState,
    #[serde(deserialize_with = "null_as_default")]
    pub volume: VolumeState,
    #[serde(deserialize_with = "null_as_default")]
    pub is_active: bool,
    #[serde(deserialize_with = "null_as_default")]
    pub options: PlaybackOptions,
    #[serde(deserialize_with = "deserialize_available_actions")]
    pub available_actions: Vec<String>,
}

/// Single entry in the previous or upcoming playback queue.
#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QueueEntry {
    #[serde(deserialize_with = "null_as_default")]
    pub uid: String,
    pub source: QueueSource,
    #[serde(deserialize_with = "null_as_default")]
    pub item: EntityEnvelope,
}

/// Inbound event received from the Soloist WebSocket server.
#[derive(Clone, Debug, PartialEq)]
pub enum SoloistEvent {
    AuthState {
        logged_in: bool,
        is_active: Option<bool>,
        device_name: Option<String>,
    },
    PlaybackState(PlaybackState),
    TrackChanged {
        item: Option<EntityEnvelope>,
    },
    PlaybackChanged {
        status: PlaybackStatus,
        position: Option<PositionState>,
    },
    PositionSync(PositionState),
    DeviceChanged {
        is_active: bool,
        volume: Option<VolumeState>,
        device_name: Option<String>,
    },
    ContextChanged {
        context: Option<PlaybackContext>,
    },
    VolumeChanged(VolumeState),
    OptionsChanged(PlaybackOptions),
    QueueChanged {
        previous: Vec<QueueEntry>,
        upcoming: Vec<QueueEntry>,
    },
    CommandResult {
        command: String,
    },
    Error {
        message: String,
    },
    Unknown {
        event_type: String,
    },
}

#[derive(Deserialize)]
struct EventHeader {
    #[serde(rename = "type", default, deserialize_with = "null_as_default")]
    event_type: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawAuthState {
    logged_in: Option<bool>,
    authenticated: Option<bool>,
    state: Option<String>,
    is_active: Option<bool>,
    device_name: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawTrackChanged {
    item: Option<EntityEnvelope>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawPlaybackChanged {
    status: PlaybackStatus,
    position: Option<PositionState>,
}

#[derive(Deserialize)]
#[serde(default)]
struct RawPositionSync {
    position: Option<PositionState>,
    #[serde(deserialize_with = "null_as_default")]
    position_ms: u64,
    #[serde(deserialize_with = "null_as_default")]
    timestamp_ms: u64,
    #[serde(deserialize_with = "deserialize_speed")]
    speed: f64,
}

impl Default for RawPositionSync {
    fn default() -> Self {
        Self {
            position: None,
            position_ms: 0,
            timestamp_ms: 0,
            speed: 1.0,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawDeviceChanged {
    #[serde(deserialize_with = "null_as_default")]
    is_active: bool,
    volume: Option<VolumeState>,
    device_name: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawContextChanged {
    context: Option<PlaybackContext>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawVolumeChanged {
    #[serde(deserialize_with = "null_as_default")]
    volume: VolumeState,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawOptionsChanged {
    #[serde(deserialize_with = "null_as_default")]
    options: PlaybackOptions,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawQueueChanged {
    #[serde(deserialize_with = "null_as_default")]
    previous: Vec<QueueEntry>,
    #[serde(deserialize_with = "null_as_default")]
    upcoming: Vec<QueueEntry>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawCommandResult {
    #[serde(deserialize_with = "null_as_default")]
    command: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawErrorEvent {
    #[serde(deserialize_with = "null_as_default")]
    message: String,
}

impl SoloistEvent {
    /// Parses a JSON text frame from Soloist into a typed event.
    pub fn from_json(raw: &str) -> Result<Self, serde_json::Error> {
        let header: EventHeader = serde_json::from_str(raw)?;

        match header.event_type.as_str() {
            "auth_state" => {
                let parsed: RawAuthState = serde_json::from_str(raw)?;
                let logged_in = parsed
                    .logged_in
                    .or(parsed.authenticated)
                    .unwrap_or_else(|| {
                        matches!(
                            parsed.state.as_deref(),
                            Some(s)
                                if s.eq_ignore_ascii_case("logged_in")
                                    || s.eq_ignore_ascii_case("authenticated")
                        )
                    });
                Ok(Self::AuthState {
                    logged_in,
                    is_active: parsed.is_active,
                    device_name: parsed.device_name,
                })
            }
            "playback_state" => Ok(Self::PlaybackState(serde_json::from_str(raw)?)),
            "track_changed" => {
                let parsed: RawTrackChanged = serde_json::from_str(raw)?;
                Ok(Self::TrackChanged { item: parsed.item })
            }
            "playback_changed" => {
                let parsed: RawPlaybackChanged = serde_json::from_str(raw)?;
                Ok(Self::PlaybackChanged {
                    status: parsed.status,
                    position: parsed.position,
                })
            }
            "position_sync" => {
                let parsed: RawPositionSync = serde_json::from_str(raw)?;
                let pos = parsed.position.unwrap_or(PositionState {
                    position_ms: parsed.position_ms,
                    timestamp_ms: parsed.timestamp_ms,
                    speed: parsed.speed,
                });
                Ok(Self::PositionSync(pos))
            }
            "device_changed" => {
                let parsed: RawDeviceChanged = serde_json::from_str(raw)?;
                Ok(Self::DeviceChanged {
                    is_active: parsed.is_active,
                    volume: parsed.volume,
                    device_name: parsed.device_name,
                })
            }
            "context_changed" => {
                let parsed: RawContextChanged = serde_json::from_str(raw)?;
                Ok(Self::ContextChanged {
                    context: parsed.context,
                })
            }
            "volume_changed" => {
                let parsed: RawVolumeChanged = serde_json::from_str(raw)?;
                Ok(Self::VolumeChanged(parsed.volume))
            }
            "options_changed" => {
                let parsed: RawOptionsChanged = serde_json::from_str(raw)?;
                Ok(Self::OptionsChanged(parsed.options))
            }
            "queue_changed" => {
                let parsed: RawQueueChanged = serde_json::from_str(raw)?;
                Ok(Self::QueueChanged {
                    previous: parsed.previous,
                    upcoming: parsed.upcoming,
                })
            }
            "command_result" => {
                let parsed: RawCommandResult = serde_json::from_str(raw)?;
                Ok(Self::CommandResult {
                    command: parsed.command,
                })
            }
            "error" => {
                let parsed: RawErrorEvent = serde_json::from_str(raw)?;
                Ok(Self::Error {
                    message: parsed.message,
                })
            }
            _ => Ok(Self::Unknown {
                event_type: header.event_type,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outbound_commands_match_verified_soloist_wire_format() {
        let v: serde_json::Value =
            serde_json::from_str(&SoloistCommand::SetVolume { volume: 65 }.to_json()).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"type":"command","command":"set_volume","volume":65})
        );

        let v: serde_json::Value =
            serde_json::from_str(&SoloistCommand::SetShuffle { enabled: true }.to_json()).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"type":"command","command":"set_shuffle","enabled":true})
        );

        let v: serde_json::Value = serde_json::from_str(
            &SoloistCommand::SetRepeat {
                mode: RepeatMode::Context,
            }
            .to_json(),
        )
        .unwrap();
        assert_eq!(
            v,
            serde_json::json!({"type":"command","command":"set_repeat","mode":"context"})
        );

        let v: serde_json::Value =
            serde_json::from_str(&SoloistCommand::Activate.to_json()).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"type":"command","command":"activate"})
        );

        let v: serde_json::Value =
            serde_json::from_str(&SoloistCommand::Play { uri: None }.to_json()).unwrap();
        assert_eq!(v, serde_json::json!({"type":"command","command":"play"}));
    }

    #[test]
    fn remaining_outbound_commands_and_volume_clamping() {
        let cases = [
            (
                SoloistCommand::Play {
                    uri: Some("spotify:playlist:123".to_owned()),
                },
                serde_json::json!({"type":"command","command":"play","uri":"spotify:playlist:123"}),
            ),
            (
                SoloistCommand::Pause,
                serde_json::json!({"type":"command","command":"pause"}),
            ),
            (
                SoloistCommand::SkipNext,
                serde_json::json!({"type":"command","command":"skip_next"}),
            ),
            (
                SoloistCommand::SkipPrev,
                serde_json::json!({"type":"command","command":"skip_prev"}),
            ),
            (
                SoloistCommand::Seek {
                    position_ms: 45_123,
                },
                serde_json::json!({"type":"command","command":"seek","position_ms":45123}),
            ),
            (
                SoloistCommand::SetVolume { volume: 150 },
                serde_json::json!({"type":"command","command":"set_volume","volume":100}),
            ),
            (
                SoloistCommand::SetVolume { volume: 0 },
                serde_json::json!({"type":"command","command":"set_volume","volume":0}),
            ),
            (
                SoloistCommand::SetShuffle { enabled: false },
                serde_json::json!({"type":"command","command":"set_shuffle","enabled":false}),
            ),
            (
                SoloistCommand::SetRepeat {
                    mode: RepeatMode::Off,
                },
                serde_json::json!({"type":"command","command":"set_repeat","mode":"off"}),
            ),
            (
                SoloistCommand::SetRepeat {
                    mode: RepeatMode::Track,
                },
                serde_json::json!({"type":"command","command":"set_repeat","mode":"track"}),
            ),
            (
                SoloistCommand::AddToQueue {
                    uri: "spotify:track:xyz".to_owned(),
                },
                serde_json::json!({"type":"command","command":"add_to_queue","uri":"spotify:track:xyz"}),
            ),
            (
                SoloistCommand::GetQueue { limit: None },
                serde_json::json!({"type":"command","command":"get_queue"}),
            ),
            (
                SoloistCommand::GetQueue { limit: Some(25) },
                serde_json::json!({"type":"command","command":"get_queue","limit":25}),
            ),
            (
                SoloistCommand::Deactivate,
                serde_json::json!({"type":"command","command":"deactivate"}),
            ),
        ];

        for (cmd, expected) in cases {
            let parsed: serde_json::Value = serde_json::from_str(&cmd.to_json()).unwrap();
            assert_eq!(parsed, expected, "mismatch for {cmd:?}");
        }
    }

    #[test]
    fn repeat_mode_cycles_and_defaults_are_sensible() {
        assert_eq!(RepeatMode::default(), RepeatMode::Off);
        assert_eq!(RepeatMode::Off.next(), RepeatMode::Context);
        assert_eq!(RepeatMode::Context.next(), RepeatMode::Track);
        assert_eq!(RepeatMode::Track.next(), RepeatMode::Off);

        assert_eq!(PlaybackStatus::default(), PlaybackStatus::Idle);
        assert_eq!(
            PositionState::default(),
            PositionState {
                position_ms: 0,
                timestamp_ms: 0,
                speed: 1.0,
            }
        );
        assert_eq!(
            VolumeState::default(),
            VolumeState {
                volume: 0,
                is_muted: false,
            }
        );
        assert_eq!(
            PlaybackOptions::default(),
            PlaybackOptions {
                shuffle: false,
                repeat: RepeatMode::Off,
                playback_speed: 1.0,
            }
        );
    }

    #[test]
    fn parses_full_playback_state_and_episode_speed() {
        let raw = r#"{
            "type":"playback_state","status":"playing","is_active":true,
            "item":{
                "uri":"spotify:episode:abc","entity_type":"episode",
                "decorations":{
                    "identity":{"name":"Ep 1"},
                    "visual_identity":{"cover":[{"url":"https://i.scdn.co/s","size":"small"},{"url":"https://i.scdn.co/d","size":"default"}]},
                    "creators":[{"entity":{"uri":"spotify:show:1","entity_type":"show","decorations":{"identity":{"name":"Podcast"}}}}],
                    "parent":{"entity":{"uri":"spotify:show:1","entity_type":"show","decorations":{"identity":{"name":"Show Name"}}}},
                    "playback":{"duration_ms":3600000}
                }
            },
            "position":{"position_ms":12000,"timestamp_ms":1747654321000,"speed":1.5},
            "volume":{"volume":80,"is_muted":false},
            "options":{"shuffle":false,"repeat":"off"}
        }"#;
        let ev = SoloistEvent::from_json(raw).unwrap();
        match ev {
            SoloistEvent::PlaybackState(st) => {
                assert_eq!(st.status, PlaybackStatus::Playing);
                assert_eq!(st.position.speed, 1.5);
                assert_eq!(
                    st.volume,
                    VolumeState {
                        volume: 80,
                        is_muted: false
                    }
                );
                let item = st.item.unwrap();
                assert_eq!(item.entity_type, "episode");
                assert_eq!(item.title(), "Ep 1");
                assert_eq!(item.artists_display(), "Podcast");
                assert_eq!(item.album_name(), Some("Show Name"));
                assert_eq!(item.duration_ms(), 3_600_000);
                assert_eq!(item.best_cover_url(), Some("https://i.scdn.co/d"));
            }
            _ => panic!("expected PlaybackState"),
        }
    }

    #[test]
    fn handles_missing_decorations_null_item_zero_duration_and_unknown_events() {
        let idle = r#"{"type":"playback_state","status":"idle","item":null,"is_active":false}"#;
        assert!(matches!(
            SoloistEvent::from_json(idle).unwrap(),
            SoloistEvent::PlaybackState(s) if s.item.is_none() && !s.is_active && s.position.speed == 1.0
        ));

        let bare_track = r#"{"type":"track_changed","item":{"uri":"spotify:track:1","entity_type":"audiobook","decorations":{}}}"#;
        match SoloistEvent::from_json(bare_track).unwrap() {
            SoloistEvent::TrackChanged { item: Some(i) } => {
                assert_eq!(i.duration_ms(), 0);
                assert_eq!(i.best_cover_url(), None);
                assert_eq!(i.title(), "");
                assert_eq!(i.artists_display(), "");
                assert_eq!(i.album_name(), None);
            }
            _ => panic!("expected TrackChanged"),
        }

        let future = r#"{"type":"some_future_event","foo":123}"#;
        assert!(matches!(
            SoloistEvent::from_json(future).unwrap(),
            SoloistEvent::Unknown { event_type } if event_type == "some_future_event"
        ));
    }

    #[test]
    fn parses_track_changed_identity_artists_and_cover_preference_order() {
        let raw = r#"{
            "type":"track_changed",
            "item":{
                "uri":"spotify:track:phil",
                "entity_type":"track",
                "decorations":{
                    "identity":{
                        "name":"In the Air Tonight",
                        "artists":[{"name":"Phil Collins"},{"name":""},{"name":"Genesis"}]
                    },
                    "creators":[
                        {"entity":{"uri":"spotify:artist:1","entity_type":"artist","decorations":{"identity":{"name":"Phil Collins"}}}}
                    ],
                    "parent":{
                        "entity":{"uri":"spotify:album:1","entity_type":"album","decorations":{"identity":{"name":"Face Value"}}}
                    },
                    "visual_identity":{
                        "cover":[
                            {"url":"https://img/small","size":"small"},
                            {"url":"https://img/xlarge","size":"xlarge"},
                            {"url":"https://img/large","size":"large"}
                        ]
                    },
                    "playback":{"duration_ms":334000}
                }
            }
        }"#;

        match SoloistEvent::from_json(raw).unwrap() {
            SoloistEvent::TrackChanged { item: Some(item) } => {
                assert_eq!(item.title(), "In the Air Tonight");
                assert_eq!(item.artists_display(), "Phil Collins, Genesis");
                assert_eq!(item.album_name(), Some("Face Value"));
                assert_eq!(item.duration_ms(), 334_000);
                assert_eq!(item.best_cover_url(), Some("https://img/large"));
            }
            _ => panic!("expected TrackChanged"),
        }

        let xlarge_only = EntityEnvelope {
            decorations: Decorations {
                visual_identity: VisualIdentity {
                    cover: vec![
                        CoverImage {
                            url: String::new(),
                            size: "default".to_owned(),
                        },
                        CoverImage {
                            url: "https://img/small".to_owned(),
                            size: "small".to_owned(),
                        },
                        CoverImage {
                            url: "https://img/xlarge".to_owned(),
                            size: "xlarge".to_owned(),
                        },
                    ],
                },
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(xlarge_only.best_cover_url(), Some("https://img/xlarge"));

        let fallback_first = EntityEnvelope {
            decorations: Decorations {
                visual_identity: VisualIdentity {
                    cover: vec![
                        CoverImage {
                            url: "   ".to_owned(),
                            size: "custom".to_owned(),
                        },
                        CoverImage {
                            url: "https://img/first".to_owned(),
                            size: "medium".to_owned(),
                        },
                    ],
                },
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(fallback_first.best_cover_url(), Some("https://img/first"));
    }

    #[test]
    fn parses_queue_changed_with_known_and_unknown_sources() {
        let raw = r#"{
            "type":"queue_changed",
            "previous":[
                {"uid":"u0","source":"context","item":{"uri":"spotify:track:0","entity_type":"track","decorations":{"identity":{"name":"Prev"}}}}
            ],
            "upcoming":[
                {"uid":"u1","source":"queue","item":{"uri":"spotify:track:1","entity_type":"track","decorations":{"identity":{"name":"Queued"}}}},
                {"uid":"u2","source":"autoplay","item":{"uri":"spotify:track:2","entity_type":"track","decorations":{"identity":{"name":"Auto"}}}},
                {"uid":"u3","source":"dj","item":{"uri":"spotify:track:3","entity_type":"track","decorations":{"identity":{"name":"DJ"}}}}
            ]
        }"#;

        match SoloistEvent::from_json(raw).unwrap() {
            SoloistEvent::QueueChanged { previous, upcoming } => {
                assert_eq!(previous.len(), 1);
                assert_eq!(previous[0].uid, "u0");
                assert_eq!(previous[0].source, QueueSource::Context);
                assert_eq!(previous[0].item.title(), "Prev");

                assert_eq!(upcoming.len(), 3);
                assert_eq!(upcoming[0].source, QueueSource::Queue);
                assert_eq!(upcoming[1].source, QueueSource::Autoplay);
                assert_eq!(upcoming[2].source, QueueSource::Unknown("dj".to_owned()));
            }
            _ => panic!("expected QueueChanged"),
        }
    }

    #[test]
    fn parses_auth_state_variants() {
        assert_eq!(
            SoloistEvent::from_json(r#"{"type":"auth_state","logged_in":true}"#).unwrap(),
            SoloistEvent::AuthState {
                logged_in: true,
                is_active: None,
                device_name: None,
            }
        );
        assert_eq!(
            SoloistEvent::from_json(r#"{"type":"auth_state","logged_in":false}"#).unwrap(),
            SoloistEvent::AuthState {
                logged_in: false,
                is_active: None,
                device_name: None,
            }
        );
        assert_eq!(
            SoloistEvent::from_json(r#"{"type":"auth_state","authenticated":true}"#).unwrap(),
            SoloistEvent::AuthState {
                logged_in: true,
                is_active: None,
                device_name: None,
            }
        );
        assert_eq!(
            SoloistEvent::from_json(r#"{"type":"auth_state","state":"logged_in"}"#).unwrap(),
            SoloistEvent::AuthState {
                logged_in: true,
                is_active: None,
                device_name: None,
            }
        );
        assert_eq!(
            SoloistEvent::from_json(r#"{"type":"auth_state","state":"authenticated"}"#).unwrap(),
            SoloistEvent::AuthState {
                logged_in: true,
                is_active: None,
                device_name: None,
            }
        );
        assert_eq!(
            SoloistEvent::from_json(r#"{"type":"auth_state","state":"logged_out"}"#).unwrap(),
            SoloistEvent::AuthState {
                logged_in: false,
                is_active: None,
                device_name: None,
            }
        );
        assert_eq!(
            SoloistEvent::from_json(r#"{"type":"auth_state"}"#).unwrap(),
            SoloistEvent::AuthState {
                logged_in: false,
                is_active: None,
                device_name: None,
            }
        );
    }

    #[test]
    fn parses_playback_changed_position_sync_device_changed_and_context_changed() {
        let pc_with_pos = r#"{
            "type":"playback_changed",
            "status":"paused",
            "position":{"position_ms":9000,"timestamp_ms":1747654000000,"speed":0.0}
        }"#;
        assert_eq!(
            SoloistEvent::from_json(pc_with_pos).unwrap(),
            SoloistEvent::PlaybackChanged {
                status: PlaybackStatus::Paused,
                position: Some(PositionState {
                    position_ms: 9000,
                    timestamp_ms: 1747654000000,
                    speed: 0.0,
                }),
            }
        );

        let pc_no_pos = r#"{"type":"playback_changed","status":"playing","position":null}"#;
        assert_eq!(
            SoloistEvent::from_json(pc_no_pos).unwrap(),
            SoloistEvent::PlaybackChanged {
                status: PlaybackStatus::Playing,
                position: None,
            }
        );

        let ps_nested = r#"{
            "type":"position_sync",
            "position":{"position_ms":1500,"timestamp_ms":100}
        }"#;
        assert_eq!(
            SoloistEvent::from_json(ps_nested).unwrap(),
            SoloistEvent::PositionSync(PositionState {
                position_ms: 1500,
                timestamp_ms: 100,
                speed: 1.0,
            })
        );

        let ps_flat = r#"{
            "type":"position_sync",
            "position_ms":2500,
            "timestamp_ms":200,
            "speed":1.25
        }"#;
        assert_eq!(
            SoloistEvent::from_json(ps_flat).unwrap(),
            SoloistEvent::PositionSync(PositionState {
                position_ms: 2500,
                timestamp_ms: 200,
                speed: 1.25,
            })
        );

        let dc =
            r#"{"type":"device_changed","is_active":true,"volume":{"volume":42,"is_muted":true}}"#;
        assert_eq!(
            SoloistEvent::from_json(dc).unwrap(),
            SoloistEvent::DeviceChanged {
                is_active: true,
                volume: Some(VolumeState {
                    volume: 42,
                    is_muted: true,
                }),
                device_name: None,
            }
        );

        let dc_no_vol = r#"{"type":"device_changed","is_active":false}"#;
        assert_eq!(
            SoloistEvent::from_json(dc_no_vol).unwrap(),
            SoloistEvent::DeviceChanged {
                is_active: false,
                volume: None,
                device_name: None,
            }
        );

        let cc_some = r#"{"type":"context_changed","context":{"uri":"spotify:playlist:99","type":"playlist"}}"#;
        assert_eq!(
            SoloistEvent::from_json(cc_some).unwrap(),
            SoloistEvent::ContextChanged {
                context: Some(PlaybackContext {
                    uri: "spotify:playlist:99".to_owned(),
                    kind: "playlist".to_owned(),
                    decorations: Decorations::default(),
                }),
            }
        );

        let cc_none = r#"{"type":"context_changed","context":null}"#;
        assert_eq!(
            SoloistEvent::from_json(cc_none).unwrap(),
            SoloistEvent::ContextChanged { context: None }
        );
    }

    #[test]
    fn defensive_parsing_handles_nulls_unknown_enums_clamped_volume_and_bad_json() {
        let weird_nulls = r#"{
            "type":"playback_state",
            "status":"buffering",
            "is_active":null,
            "available_actions":null,
            "position":null,
            "volume":{"volume":180,"is_muted":null},
            "options":{"shuffle":null,"repeat":"one"},
            "item":{
                "uri":"spotify:track:2",
                "entity_type":"track",
                "decorations":{
                    "identity":{"name":null,"artists":null},
                    "visual_identity":null,
                    "creators":null,
                    "parent":null,
                    "playback":null
                }
            }
        }"#;
        match SoloistEvent::from_json(weird_nulls).unwrap() {
            SoloistEvent::PlaybackState(st) => {
                assert_eq!(st.status, PlaybackStatus::Buffering);
                assert!(!st.is_active);
                assert!(st.available_actions.is_empty());
                assert_eq!(st.position, PositionState::default());
                assert_eq!(
                    st.volume,
                    VolumeState {
                        volume: 100,
                        is_muted: false
                    }
                );
                assert_eq!(
                    st.options,
                    PlaybackOptions {
                        shuffle: false,
                        repeat: RepeatMode::Off,
                        playback_speed: 1.0,
                    }
                );
                let item = st.item.unwrap();
                assert_eq!(item.title(), "");
                assert_eq!(item.artists_display(), "");
                assert_eq!(item.album_name(), None);
                assert_eq!(item.duration_ms(), 0);
                assert_eq!(item.best_cover_url(), None);
            }
            _ => panic!("expected PlaybackState"),
        }

        let null_decorations = r#"{
            "type":"track_changed",
            "item":{"uri":"spotify:track:3","entity_type":"track","decorations":null}
        }"#;
        assert!(matches!(
            SoloistEvent::from_json(null_decorations).unwrap(),
            SoloistEvent::TrackChanged { item: Some(_) }
        ));

        assert!(SoloistEvent::from_json("{not json").is_err());
        assert!(SoloistEvent::from_json("123").is_err());

        // Direct enum deserialization & serialization checks.
        assert_eq!(
            serde_json::from_str::<RepeatMode>(r#""unknown_mode""#).unwrap(),
            RepeatMode::Off
        );
        assert_eq!(
            serde_json::from_str::<RepeatMode>("null").unwrap(),
            RepeatMode::Off
        );
        assert_eq!(
            serde_json::from_str::<PlaybackStatus>(r#""loading""#).unwrap(),
            PlaybackStatus::Idle
        );
        assert_eq!(
            serde_json::from_str::<PlaybackStatus>("null").unwrap(),
            PlaybackStatus::Idle
        );
        assert_eq!(
            serde_json::to_string(&RepeatMode::Track).unwrap(),
            r#""track""#
        );
        assert_eq!(
            serde_json::to_string(&PlaybackStatus::Paused).unwrap(),
            r#""paused""#
        );
        assert_eq!(
            serde_json::to_string(&QueueSource::Unknown("radio".to_owned())).unwrap(),
            r#""radio""#
        );

        // Null queue arrays and null track_changed item.
        assert_eq!(
            SoloistEvent::from_json(r#"{"type":"queue_changed","previous":null,"upcoming":null}"#)
                .unwrap(),
            SoloistEvent::QueueChanged {
                previous: Vec::new(),
                upcoming: Vec::new(),
            }
        );
        assert_eq!(
            SoloistEvent::from_json(r#"{"type":"track_changed","item":null}"#).unwrap(),
            SoloistEvent::TrackChanged { item: None }
        );
    }

    #[test]
    fn clamps_negative_float_and_null_volumes() {
        assert_eq!(
            serde_json::from_str::<VolumeState>(r#"{"volume":-10}"#)
                .unwrap()
                .volume,
            0
        );
        assert_eq!(
            serde_json::from_str::<VolumeState>(r#"{"volume":65.6}"#)
                .unwrap()
                .volume,
            66
        );
        assert_eq!(
            serde_json::from_str::<VolumeState>(r#"{"volume":null}"#)
                .unwrap()
                .volume,
            0
        );
    }

    #[test]
    fn flat_position_sync_defaults_speed_on_omitted_and_null() {
        let omitted = r#"{"type":"position_sync","position_ms":2500,"timestamp_ms":200}"#;
        assert_eq!(
            SoloistEvent::from_json(omitted).unwrap(),
            SoloistEvent::PositionSync(PositionState {
                position_ms: 2500,
                timestamp_ms: 200,
                speed: 1.0,
            })
        );

        let null_speed =
            r#"{"type":"position_sync","position_ms":2500,"timestamp_ms":200,"speed":null}"#;
        assert_eq!(
            SoloistEvent::from_json(null_speed).unwrap(),
            SoloistEvent::PositionSync(PositionState {
                position_ms: 2500,
                timestamp_ms: 200,
                speed: 1.0,
            })
        );

        let nested_null_speed = r#"{"type":"position_sync","position":{"position_ms":1500,"timestamp_ms":100,"speed":null}}"#;
        assert_eq!(
            SoloistEvent::from_json(nested_null_speed).unwrap(),
            SoloistEvent::PositionSync(PositionState {
                position_ms: 1500,
                timestamp_ms: 100,
                speed: 1.0,
            })
        );

        assert_eq!(RawPositionSync::default().speed, 1.0);
    }

    #[test]
    fn missing_and_null_event_type_yield_unknown_and_validate_json() {
        assert_eq!(
            SoloistEvent::from_json(r#"{"foo":123}"#).unwrap(),
            SoloistEvent::Unknown {
                event_type: String::new()
            }
        );
        assert_eq!(
            SoloistEvent::from_json(r#"{"type":null,"foo":123}"#).unwrap(),
            SoloistEvent::Unknown {
                event_type: String::new()
            }
        );
        assert!(SoloistEvent::from_json(r#"{"type":"future_event","broken":"#).is_err());
        assert!(SoloistEvent::from_json(r#"{"type":123}"#).is_err());
    }

    #[test]
    fn queue_source_repeat_and_status_handle_null_and_ascii_case() {
        assert_eq!(
            serde_json::from_str::<QueueSource>("null").unwrap(),
            QueueSource::Unknown(String::new())
        );
        assert_eq!(
            serde_json::from_str::<QueueSource>(r#""QUEUE""#).unwrap(),
            QueueSource::Queue
        );
        assert_eq!(
            serde_json::from_str::<QueueSource>(r#""Context""#).unwrap(),
            QueueSource::Context
        );
        assert_eq!(
            serde_json::from_str::<QueueSource>(r#""AutoPlay""#).unwrap(),
            QueueSource::Autoplay
        );
        assert_eq!(
            serde_json::from_str::<RepeatMode>(r#""Context""#).unwrap(),
            RepeatMode::Context
        );
        assert_eq!(
            serde_json::from_str::<RepeatMode>(r#""TRACK""#).unwrap(),
            RepeatMode::Track
        );
        assert_eq!(
            serde_json::from_str::<PlaybackStatus>(r#""PLAYING""#).unwrap(),
            PlaybackStatus::Playing
        );
        assert_eq!(
            serde_json::from_str::<PlaybackStatus>(r#""Paused""#).unwrap(),
            PlaybackStatus::Paused
        );
        assert!(serde_json::from_str::<RepeatMode>("123").is_err());
        assert!(serde_json::from_str::<PlaybackStatus>("123").is_err());
        assert!(serde_json::from_str::<QueueSource>("123").is_err());
    }

    #[test]
    fn trims_entity_title_album_name_and_cover_urls() {
        let preferred = EntityEnvelope {
            decorations: Decorations {
                identity: IdentityDecorations {
                    name: "  Midnight City  ".to_owned(),
                    ..Default::default()
                },
                parent: Some(Box::new(EntityRef {
                    entity: EntityEnvelope {
                        decorations: Decorations {
                            identity: IdentityDecorations {
                                name: "\tHurry Up, We're Dreaming \n".to_owned(),
                                ..Default::default()
                            },
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                })),
                visual_identity: VisualIdentity {
                    cover: vec![CoverImage {
                        url: "  https://img/preferred  ".to_owned(),
                        size: "default".to_owned(),
                    }],
                },
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(preferred.title(), "Midnight City");
        assert_eq!(preferred.album_name(), Some("Hurry Up, We're Dreaming"));
        assert_eq!(preferred.best_cover_url(), Some("https://img/preferred"));

        let fallback = EntityEnvelope {
            decorations: Decorations {
                identity: IdentityDecorations {
                    name: "   ".to_owned(),
                    ..Default::default()
                },
                parent: Some(Box::new(EntityRef {
                    entity: EntityEnvelope {
                        decorations: Decorations {
                            identity: IdentityDecorations {
                                name: "   ".to_owned(),
                                ..Default::default()
                            },
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                })),
                visual_identity: VisualIdentity {
                    cover: vec![CoverImage {
                        url: "\n https://img/fallback \t".to_owned(),
                        size: "custom".to_owned(),
                    }],
                },
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(fallback.title(), "");
        assert_eq!(fallback.album_name(), None);
        assert_eq!(fallback.best_cover_url(), Some("https://img/fallback"));
    }

    #[test]
    fn parses_playback_state_with_context_and_available_actions() {
        let raw = r#"{
            "type":"playback_state",
            "status":"paused",
            "context":{"uri":"spotify:playlist:mix","type":"playlist"},
            "available_actions":["resume","seek","skip_next"]
        }"#;
        match SoloistEvent::from_json(raw).unwrap() {
            SoloistEvent::PlaybackState(st) => {
                assert_eq!(st.status, PlaybackStatus::Paused);
                assert_eq!(
                    st.context,
                    Some(PlaybackContext {
                        uri: "spotify:playlist:mix".to_owned(),
                        kind: "playlist".to_owned(),
                        decorations: Decorations::default(),
                    })
                );
                assert_eq!(st.available_actions, vec!["resume", "seek", "skip_next"]);
            }
            _ => panic!("expected PlaybackState"),
        }

        assert_eq!(
            serde_json::from_str::<PlaybackContext>(r#"{"uri":"spotify:album:1","type":null}"#)
                .unwrap(),
            PlaybackContext {
                uri: "spotify:album:1".to_owned(),
                kind: String::new(),
                decorations: Decorations::default(),
            }
        );
        assert_eq!(
            serde_json::from_str::<PlaybackContext>(r#"{"uri":"spotify:album:2"}"#).unwrap(),
            PlaybackContext {
                uri: "spotify:album:2".to_owned(),
                kind: String::new(),
                decorations: Decorations::default(),
            }
        );
    }
}
