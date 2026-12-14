use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use clap::ValueEnum;
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Interactive TUI presentation layout.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum ViewMode {
    #[default]
    Signal,
    Deck,
    Sleeve,
    Strip,
}

/// Color palette source for the TUI.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    #[default]
    Adaptive,
    Ansi,
    Mono,
}

/// Terminal graphics protocol preference for album artwork.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ArtProtocol {
    #[default]
    Auto,
    Kitty,
    Sixel,
    Iterm2,
    Halfblocks,
}

/// Spotify Soloist daemon and connection configuration.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SoloistConfig {
    /// Personal Soloist API key (overridden by `SOLOIST_API_KEY`).
    pub api_key: String,
    pub device_name: String,
    pub binary: String,
    pub ws_addr: String,
    pub data_dir: String,
    pub extra_args: Vec<String>,
    pub persist_daemon: bool,
}

impl Default for SoloistConfig {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            device_name: "nullwave".to_owned(),
            binary: String::new(),
            // Bind strictly to loopback with OS-assigned free port by default.
            ws_addr: "127.0.0.1:0".to_owned(),
            data_dir: String::new(),
            extra_args: Vec::new(),
            persist_daemon: true,
        }
    }
}

impl fmt::Debug for SoloistConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Redact non-empty credentials so debug logging cannot leak the API key.
        let key_display = if self.api_key.is_empty() {
            ""
        } else {
            "<redacted>"
        };
        f.debug_struct("SoloistConfig")
            .field("api_key", &key_display)
            .field("device_name", &self.device_name)
            .field("binary", &self.binary)
            .field("ws_addr", &self.ws_addr)
            .field("data_dir", &self.data_dir)
            .field("extra_args", &self.extra_args)
            .field("persist_daemon", &self.persist_daemon)
            .finish()
    }
}

/// TUI visual and rendering preferences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    pub default_view: ViewMode,
    pub theme: ThemeMode,
    pub art_protocol: ArtProtocol,
    pub transparent: bool,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            default_view: ViewMode::Signal,
            theme: ThemeMode::Adaptive,
            art_protocol: ArtProtocol::Auto,
            transparent: true,
        }
    }
}

/// Root configuration loaded from `config.toml`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub soloist: SoloistConfig,
    pub ui: UiConfig,
}

/// Resolved OS-native file and directory locations for `nullwave`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub config_file: PathBuf,
    pub crates_file: PathBuf,
    pub cache_dir: PathBuf,
    pub log_file: PathBuf,
    pub pid_file: PathBuf,
}

/// Errors returned while resolving paths or loading/saving configuration.
#[derive(Debug)]
pub enum ConfigError {
    Io {
        path: PathBuf,
        source: io::Error,
    },
    Parse {
        path: PathBuf,
        source: toml::de::Error,
    },
    Serialize(toml::ser::Error),
    MissingHomeDir,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(f, "I/O error at {}: {}", path.display(), source)
            }
            Self::Parse { path, source } => {
                write!(f, "failed to parse {}: {}", path.display(), source)
            }
            Self::Serialize(err) => write!(f, "failed to serialize config: {err}"),
            Self::MissingHomeDir => {
                write!(f, "could not determine home or config directory")
            }
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Parse { source, .. } => Some(source),
            Self::Serialize(err) => Some(err),
            Self::MissingHomeDir => None,
        }
    }
}

impl AppPaths {
    /// Resolves OS-appropriate paths, honoring `override_config` or `NULLWAVE_CONFIG`.
    pub fn resolve(override_config: Option<&Path>) -> Result<Self, ConfigError> {
        let proj = ProjectDirs::from("", "", "nullwave");
        Self::resolve_with(
            cfg!(target_os = "macos"),
            override_config,
            proj.as_ref(),
            |k| std::env::var_os(k),
        )
    }

    fn resolve_with(
        is_macos: bool,
        override_config: Option<&Path>,
        proj: Option<&ProjectDirs>,
        env: impl Fn(&str) -> Option<OsString>,
    ) -> Result<Self, ConfigError> {
        let custom_config = override_config
            .filter(|p| !p.as_os_str().is_empty())
            .map(PathBuf::from)
            .or_else(|| env("NULLWAVE_CONFIG").and_then(non_empty_os_path));

        let (config_file, crates_file, fallback_root) = if let Some(custom) = custom_config {
            let parent = non_empty_parent(&custom)
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf();
            let crates = parent.join("crates.toml");
            (custom, crates, parent)
        } else {
            let config_dir = resolve_default_config_dir(is_macos, proj, &env)?;
            (
                config_dir.join("config.toml"),
                config_dir.join("crates.toml"),
                config_dir,
            )
        };

        let cache_dir = proj
            .map(|p| p.cache_dir().to_path_buf())
            .unwrap_or_else(|| fallback_root.join("cache"));
        let log_file = proj
            .and_then(|p| p.state_dir().map(|s| s.join("soloist.log")))
            .unwrap_or_else(|| cache_dir.join("soloist.log"));
        let pid_file = proj
            .and_then(|p| p.runtime_dir().map(|r| r.join("soloist.pid")))
            .unwrap_or_else(|| cache_dir.join("soloist.pid"));

        Ok(Self {
            config_file,
            crates_file,
            cache_dir,
            log_file,
            pid_file,
        })
    }
}

impl Config {
    /// Loads configuration from `path`, returning `Config::default()` if the file does not exist.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let raw = match fs::read_to_string(path) {
            Ok(content) => content,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => {
                return Err(ConfigError::Io {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        toml::from_str(&raw).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })
    }

    /// Persists configuration to `path`, creating parent directories and restricting mode to `0600` on Unix.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        if let Some(parent) = non_empty_parent(path) {
            fs::create_dir_all(parent).map_err(|source| ConfigError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let serialized = toml::to_string_pretty(self).map_err(ConfigError::Serialize)?;
        write_atomic(path, ".config", serialized.as_bytes(), true).map_err(|source| {
            ConfigError::Io {
                path: path.to_path_buf(),
                source,
            }
        })
    }

    /// Returns the effective Soloist API key, giving `SOLOIST_API_KEY` env precedence over `config.toml`.
    pub fn effective_api_key(&self) -> Option<String> {
        self.resolve_api_key_with(|k| std::env::var(k).ok())
    }

    /// Testable variant of [`Self::effective_api_key`] accepting an environment lookup closure.
    pub fn resolve_api_key_with(&self, env: impl Fn(&str) -> Option<String>) -> Option<String> {
        env("SOLOIST_API_KEY")
            .and_then(|v| non_empty_trimmed(&v))
            .or_else(|| non_empty_trimmed(&self.soloist.api_key))
    }

    /// Returns `NULLWAVE_WS` from the process environment if non-empty after trimming.
    pub fn effective_ws_override() -> Option<String> {
        Self::resolve_ws_override_with(|k| std::env::var(k).ok())
    }

    fn resolve_ws_override_with(env: impl Fn(&str) -> Option<String>) -> Option<String> {
        env("NULLWAVE_WS").and_then(|v| non_empty_trimmed(&v))
    }
}

pub(crate) fn non_empty_parent(path: &Path) -> Option<&Path> {
    path.parent().filter(|p| !p.as_os_str().is_empty())
}

fn non_empty_trimmed(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn non_empty_os_path(raw: OsString) -> Option<PathBuf> {
    if raw.is_empty() || raw.to_str().is_some_and(|s| s.trim().is_empty()) {
        None
    } else {
        Some(PathBuf::from(raw))
    }
}

fn resolve_default_config_dir(
    is_macos: bool,
    proj: Option<&ProjectDirs>,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Result<PathBuf, ConfigError> {
    if is_macos
        && let Some(xdg) = env("XDG_CONFIG_HOME")
            .and_then(non_empty_os_path)
            .filter(|p| p.is_absolute())
    {
        return Ok(xdg.join("nullwave"));
    }
    proj.map(|p| p.config_dir().to_path_buf())
        .ok_or(ConfigError::MissingHomeDir)
}

fn open_unique_temp(
    parent: &Path,
    tmp_prefix: &str,
    mode_0600: bool,
) -> io::Result<(PathBuf, fs::File)> {
    let _ = mode_0600;
    for _ in 0..16 {
        let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!("{tmp_prefix}.{}.{}.tmp", std::process::id(), seq));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if mode_0600 {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&tmp_path) {
            Ok(file) => return Ok((tmp_path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "exhausted unique temp file names",
    ))
}

fn write_and_rename(
    mut file: fs::File,
    tmp_path: &Path,
    target: &Path,
    bytes: &[u8],
    mode_0600: bool,
) -> io::Result<()> {
    let _ = mode_0600;
    #[cfg(unix)]
    if mode_0600 {
        use std::os::unix::fs::PermissionsExt;
        // Guard against restrictive or unexpected umask before exposing data on disk.
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)?;
    file.sync_data()?;
    // Close the handle before renaming so Windows does not fail with sharing violation.
    drop(file);
    fs::rename(tmp_path, target)
}

pub(crate) fn write_atomic(
    path: &Path,
    tmp_prefix: &str,
    bytes: &[u8],
    mode_0600: bool,
) -> io::Result<()> {
    let parent = non_empty_parent(path).unwrap_or_else(|| Path::new("."));
    let (tmp_path, file) = open_unique_temp(parent, tmp_prefix, mode_0600)?;
    let res = write_and_rename(file, &tmp_path, path, bytes, mode_0600);
    if res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    res
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::error::Error;
    use std::ffi::OsString;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    static TEST_DIR_SEQ: AtomicUsize = AtomicUsize::new(0);

    pub(crate) struct TempTestDir(PathBuf);

    impl TempTestDir {
        pub(crate) fn new(label: &str) -> Self {
            let id = TEST_DIR_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "nullwave_{label}_{}_{}",
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        pub(crate) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn missing_config_returns_sensible_defaults() {
        let dir = TempTestDir::new("missing_cfg");
        let cfg = Config::load(&dir.path().join("nonexistent.toml")).unwrap();
        assert_eq!(cfg.soloist.device_name, "nullwave");
        assert_eq!(cfg.soloist.ws_addr, "127.0.0.1:0");
        assert!(cfg.soloist.persist_daemon);
        assert_eq!(cfg.ui.default_view, ViewMode::Signal);
        assert_eq!(cfg.ui.theme, ThemeMode::Adaptive);
        assert_eq!(cfg.ui.art_protocol, ArtProtocol::Auto);
        assert!(cfg.ui.transparent);
    }

    #[test]
    fn config_roundtrip_and_env_key_precedence() {
        let dir = TempTestDir::new("roundtrip");
        let path = dir.path().join("nested/config.toml");
        let mut cfg = Config::default();
        cfg.soloist.api_key = "from-file".into();
        cfg.soloist.device_name = "studio".into();
        cfg.ui.default_view = ViewMode::Deck;
        cfg.save(&path).unwrap();

        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.soloist.device_name, "studio");
        assert_eq!(loaded.ui.default_view, ViewMode::Deck);
        assert_eq!(
            loaded.resolve_api_key_with(|k| if k == "SOLOIST_API_KEY" {
                Some("  from-env  ".into())
            } else {
                None
            }),
            Some("from-env".into())
        );
        assert_eq!(
            loaded.resolve_api_key_with(|_| None),
            Some("from-file".into())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[cfg(unix)]
    #[test]
    fn save_tightens_existing_looser_permissions_to_0600_without_temp_leftovers() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempTestDir::new("tighten_perms");
        let path = dir.path().join("config.toml");
        fs::write(&path, "old = true\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        let mut cfg = Config::default();
        cfg.soloist.api_key = "secret".into();
        cfg.save(&path).unwrap();

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![OsString::from("config.toml")]);
    }

    #[test]
    fn save_cleans_up_temp_file_when_rename_fails() {
        let dir = TempTestDir::new("rename_fail");
        let target_is_dir = dir.path().join("config.toml");
        fs::create_dir_all(&target_is_dir).unwrap();

        let err = Config::default().save(&target_is_dir).unwrap_err();
        assert!(matches!(err, ConfigError::Io { .. }));

        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![OsString::from("config.toml")]);
    }

    #[test]
    fn load_returns_parse_error_on_invalid_toml() {
        let dir = TempTestDir::new("parse_err");
        let path = dir.path().join("config.toml");
        fs::write(&path, "[soloist\nbroken =").unwrap();

        let err = Config::load(&path).unwrap_err();
        assert!(matches!(err, ConfigError::Parse { .. }));
        assert!(err.to_string().contains("failed to parse"));
        assert!(err.source().is_some());
    }

    #[test]
    fn load_returns_io_error_when_target_is_directory() {
        let dir = TempTestDir::new("io_err");
        let err = Config::load(dir.path()).unwrap_err();
        assert!(matches!(err, ConfigError::Io { .. }));
        assert!(err.source().is_some());
    }

    #[test]
    fn api_key_rejects_empty_and_whitespace_only() {
        let mut cfg = Config::default();
        cfg.soloist.api_key = "   \t\n  ".into();
        assert_eq!(cfg.resolve_api_key_with(|_| None), None);
        assert_eq!(cfg.resolve_api_key_with(|_| Some("   ".into())), None);

        cfg.soloist.api_key = "  file-secret  ".into();
        assert_eq!(
            cfg.resolve_api_key_with(|_| Some("  ".into())),
            Some("file-secret".into())
        );
    }

    #[test]
    fn partial_and_empty_toml_use_defaults_for_omitted_fields() {
        let dir = TempTestDir::new("partial_cfg");
        let path = dir.path().join("config.toml");
        fs::write(&path, "[ui]\ndefault_view = \"sleeve\"\ntheme = \"mono\"\n").unwrap();

        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.ui.default_view, ViewMode::Sleeve);
        assert_eq!(loaded.ui.theme, ThemeMode::Mono);
        assert_eq!(loaded.ui.art_protocol, ArtProtocol::Auto);
        assert!(loaded.ui.transparent);
        assert_eq!(loaded.soloist.device_name, "nullwave");
        assert_eq!(loaded.soloist.ws_addr, "127.0.0.1:0");
        assert!(loaded.soloist.persist_daemon);

        fs::write(&path, "").unwrap();
        assert_eq!(Config::load(&path).unwrap(), Config::default());
    }

    #[test]
    fn debug_redacts_non_empty_api_key() {
        let mut cfg = Config::default();
        cfg.soloist.api_key = "super-secret-api-key-123".into();
        let rendered = format!("{cfg:?}");
        assert!(!rendered.contains("super-secret-api-key-123"));
        assert!(rendered.contains("<redacted>"));

        let empty_cfg = Config::default();
        let empty_rendered = format!("{empty_cfg:?}");
        assert!(!empty_rendered.contains("<redacted>"));
    }

    #[test]
    fn override_config_places_crates_beside_config() {
        let custom = PathBuf::from("/tmp/nw_custom/my.toml");
        let paths = AppPaths::resolve(Some(&custom)).unwrap();
        assert_eq!(paths.config_file, custom);
        assert_eq!(
            paths.crates_file,
            PathBuf::from("/tmp/nw_custom/crates.toml")
        );
    }

    #[test]
    fn override_config_relative_filename_falls_back_to_dot_parent() {
        let custom = PathBuf::from("my.toml");
        let paths = AppPaths::resolve(Some(&custom)).unwrap();
        assert_eq!(paths.config_file, custom);
        assert_eq!(paths.crates_file, PathBuf::from("./crates.toml"));
    }

    #[test]
    fn override_config_beats_env_empty_override_falls_back_and_no_proj_uses_parent() {
        let custom = PathBuf::from("/tmp/nw_cli/my.toml");
        let paths = AppPaths::resolve_with(false, Some(&custom), None, |k| {
            (k == "NULLWAVE_CONFIG").then(|| OsString::from("/tmp/nw_env/env.toml"))
        })
        .unwrap();
        assert_eq!(paths.config_file, custom);
        assert_eq!(paths.crates_file, PathBuf::from("/tmp/nw_cli/crates.toml"));
        assert_eq!(paths.cache_dir, PathBuf::from("/tmp/nw_cli/cache"));
        assert_eq!(
            paths.log_file,
            PathBuf::from("/tmp/nw_cli/cache/soloist.log")
        );
        assert_eq!(
            paths.pid_file,
            PathBuf::from("/tmp/nw_cli/cache/soloist.pid")
        );

        let fallback = AppPaths::resolve_with(false, Some(Path::new("")), None, |k| {
            (k == "NULLWAVE_CONFIG").then(|| OsString::from("/tmp/nw_env/env.toml"))
        })
        .unwrap();
        assert_eq!(fallback.config_file, PathBuf::from("/tmp/nw_env/env.toml"));
        assert_eq!(
            fallback.crates_file,
            PathBuf::from("/tmp/nw_env/crates.toml")
        );
    }

    #[test]
    fn macos_honors_only_absolute_xdg_config_home() {
        #[cfg(unix)]
        {
            let dir = resolve_default_config_dir(true, None, &|k| {
                (k == "XDG_CONFIG_HOME").then(|| OsString::from("/Users/alice/.config"))
            })
            .unwrap();
            assert_eq!(dir, PathBuf::from("/Users/alice/.config/nullwave"));
        }

        let abs_temp = std::env::temp_dir();
        let temp_xdg = abs_temp.clone().into_os_string();
        let dir = resolve_default_config_dir(true, None, &|k| {
            (k == "XDG_CONFIG_HOME").then(|| temp_xdg.clone())
        })
        .unwrap();
        assert_eq!(dir, abs_temp.join("nullwave"));

        assert!(
            resolve_default_config_dir(true, None, &|k| {
                (k == "XDG_CONFIG_HOME").then(|| OsString::from("relative/config"))
            })
            .is_err()
        );
        assert!(resolve_default_config_dir(true, None, &|_| None).is_err());
        assert!(
            resolve_default_config_dir(false, None, &|k| {
                (k == "XDG_CONFIG_HOME").then(|| temp_xdg.clone())
            })
            .is_err()
        );
    }

    #[test]
    fn ws_override_reads_trimmed_non_empty_env() {
        assert_eq!(
            Config::resolve_ws_override_with(|k| {
                (k == "NULLWAVE_WS").then(|| " 127.0.0.1:9000 ".into())
            }),
            Some("127.0.0.1:9000".into())
        );
        assert_eq!(
            Config::resolve_ws_override_with(|_| Some("   ".into())),
            None
        );
        assert_eq!(Config::resolve_ws_override_with(|_| None), None);
    }
}
