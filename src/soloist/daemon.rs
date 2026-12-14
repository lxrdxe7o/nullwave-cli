use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::config::{AppPaths, Config, non_empty_parent, write_atomic};
use crate::soloist::client::discover_ws_addr;

const BUILD_LIFESPAN_DAYS: i64 = 90;
const EXPIRY_WARN_DAYS: i64 = 14;
const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(5);
const DAEMON_POLL_INTERVAL: Duration = Duration::from_millis(50);
const SOLOIST_EXPIRED_EXIT_CODE: i32 = 10;
#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 90-day build expiry evaluation for the `soloist` binary.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ExpiryStatus {
    Valid { days_remaining: i64 },
    ExpiringSoon { days_remaining: i64 },
    Expired { days_overdue: i64 },
    Unknown,
}

/// Snapshot of local or managed Soloist daemon health.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonStatus {
    pub running: bool,
    pub ws_addr: Option<SocketAddr>,
    pub managed_pid: Option<u32>,
    pub expiry: ExpiryStatus,
}

/// Errors returned while validating, starting, or stopping the Soloist daemon.
#[derive(Debug)]
pub enum DaemonError {
    BinaryMissing,
    ApiKeyMissing,
    NonLoopbackBind(String),
    Expired(i64),
    SpawnFailed(String),
    ConnectTimeout(Duration),
    Io(io::Error),
}

impl fmt::Display for DaemonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BinaryMissing => write!(f, "soloist binary not found in config or PATH"),
            Self::ApiKeyMissing => {
                write!(
                    f,
                    "Soloist API key missing (set SOLOIST_API_KEY or config.toml)"
                )
            }
            Self::NonLoopbackBind(addr) => {
                write!(
                    f,
                    "refusing to spawn local soloist on non-loopback address {addr}"
                )
            }
            Self::Expired(days) => {
                write!(
                    f,
                    "soloist binary expired ({days} days past 90-day build limit)"
                )
            }
            Self::SpawnFailed(msg) => write!(f, "failed to start soloist daemon: {msg}"),
            Self::ConnectTimeout(dur) => {
                write!(
                    f,
                    "timed out after {}s waiting for soloist WebSocket",
                    dur.as_secs()
                )
            }
            Self::Io(err) => write!(f, "daemon I/O error: {err}"),
        }
    }
}

impl std::error::Error for DaemonError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for DaemonError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Returns current UTC date as whole days since `1970-01-01`.
pub fn today_epoch_days() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| (d.as_secs() / 86_400) as i64)
        .unwrap_or(0)
}

// Howard Hinnant's civil-to-days formula (days since 1970-01-01).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let m = u64::from(m);
    let d = u64::from(d);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn is_valid_date(year: i64, month: u32, day: u32) -> bool {
    if !(1970..=2999).contains(&year) || !(1..=12).contains(&month) {
        return false;
    }
    let is_leap =
        year.rem_euclid(4) == 0 && (year.rem_euclid(100) != 0 || year.rem_euclid(400) == 0);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap {
                29
            } else {
                28
            }
        }
        _ => return false,
    };
    (1..=max_day).contains(&day)
}

fn parse_build_date_days(version_output: &str) -> Option<i64> {
    let bytes = version_output.as_bytes();

    // Primary Soloist format: `... (20260817) ...`
    for win in bytes.windows(10) {
        if win[0] == b'(' && win[9] == b')' && win[1..9].iter().all(u8::is_ascii_digit) {
            let s = std::str::from_utf8(&win[1..9]).ok()?;
            let year: i64 = s[0..4].parse().ok()?;
            let month: u32 = s[4..6].parse().ok()?;
            let day: u32 = s[6..8].parse().ok()?;
            if is_valid_date(year, month, day) {
                return Some(days_from_civil(year, month, day));
            }
        }
    }

    // Fallback ISO date token: `YYYY-MM-DD`
    for (idx, win) in bytes.windows(10).enumerate() {
        if win[4] == b'-'
            && win[7] == b'-'
            && win[0..4].iter().all(u8::is_ascii_digit)
            && win[5..7].iter().all(u8::is_ascii_digit)
            && win[8..10].iter().all(u8::is_ascii_digit)
        {
            let prev_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
            let next_ok = idx + 10 == bytes.len() || !bytes[idx + 10].is_ascii_alphanumeric();
            if !prev_ok || !next_ok {
                continue;
            }
            let s = std::str::from_utf8(win).ok()?;
            let year: i64 = s[0..4].parse().ok()?;
            let month: u32 = s[5..7].parse().ok()?;
            let day: u32 = s[8..10].parse().ok()?;
            if is_valid_date(year, month, day) {
                return Some(days_from_civil(year, month, day));
            }
        }
    }

    None
}

/// Evaluates Soloist's 90-day build expiry from `soloist --version` output.
pub fn parse_version_expiry(version_output: &str, today_days: i64) -> ExpiryStatus {
    let Some(build_days) = parse_build_date_days(version_output) else {
        return ExpiryStatus::Unknown;
    };
    let remaining = build_days + BUILD_LIFESPAN_DAYS - today_days;
    if remaining <= 0 {
        ExpiryStatus::Expired {
            days_overdue: -remaining,
        }
    } else if remaining <= EXPIRY_WARN_DAYS {
        ExpiryStatus::ExpiringSoon {
            days_remaining: remaining,
        }
    } else {
        ExpiryStatus::Valid {
            days_remaining: remaining,
        }
    }
}

/// Invokes `binary --version` and checks whether the build has expired (90-day limit or exit code 10).
pub fn check_binary_expiry(binary: &Path) -> ExpiryStatus {
    let mut cmd = Command::new(binary);
    cmd.arg("--version").stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let Ok(output) = cmd.output() else {
        return ExpiryStatus::Unknown;
    };

    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed = parse_version_expiry(&combined, today_epoch_days());
    if output.status.code() == Some(SOLOIST_EXPIRED_EXIT_CODE) {
        return match parsed {
            ExpiryStatus::Expired { .. } => parsed,
            _ => ExpiryStatus::Expired { days_overdue: 0 },
        };
    }
    parsed
}

/// Resolves the `soloist` executable from `configured` path or the process `PATH`.
pub fn resolve_soloist_binary(configured: &str) -> Option<PathBuf> {
    resolve_soloist_binary_with(
        configured,
        std::env::var_os("PATH").as_deref(),
        cfg!(windows),
    )
}

fn resolve_soloist_binary_with(
    configured: &str,
    path_env: Option<&OsStr>,
    is_windows: bool,
) -> Option<PathBuf> {
    let trimmed = configured.trim();
    if !trimmed.is_empty() {
        let candidate = Path::new(trimmed);
        if is_windows && candidate.extension().is_none() && !trimmed.ends_with(['/', '\\']) {
            let exe_candidate = candidate.with_extension("exe");
            if exe_candidate.is_file() {
                return Some(exe_candidate);
            }
        }
        if candidate.is_file() {
            return Some(candidate.to_path_buf());
        }
        // Do not silently fall back to PATH when the user gave an explicit path with directory separators.
        if trimmed.contains('/') || trimmed.contains('\\') {
            return None;
        }
        let mut names = vec![trimmed.to_owned()];
        if is_windows && candidate.extension().is_none() {
            names.insert(0, format!("{trimmed}.exe"));
        }
        return search_in_path(&names, path_env);
    }

    let names = if is_windows {
        vec!["soloist.exe".to_owned(), "soloist".to_owned()]
    } else {
        vec!["soloist".to_owned()]
    };
    search_in_path(&names, path_env)
}

fn search_in_path(names: &[String], path_env: Option<&OsStr>) -> Option<PathBuf> {
    let path_val = path_env?;
    for dir in std::env::split_paths(path_val) {
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

pub(crate) fn configured_data_dir(cfg: &Config) -> Option<&Path> {
    let trimmed = cfg.soloist.data_dir.trim();
    (!trimmed.is_empty()).then(|| Path::new(trimmed))
}

fn probe_local_binary_expiry(cfg: &Config) -> ExpiryStatus {
    resolve_soloist_binary(&cfg.soloist.binary)
        .map(|bin| check_binary_expiry(&bin))
        .unwrap_or(ExpiryStatus::Unknown)
}

fn redact_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() || !text.contains(secret) {
        text.to_owned()
    } else {
        text.replace(secret, "<redacted>")
    }
}

/// Ensures a Soloist WebSocket endpoint is available, spawning a detached local daemon when needed.
pub fn ensure_daemon_running(
    cfg: &Config,
    paths: &AppPaths,
    ws_override: Option<SocketAddr>,
) -> Result<(SocketAddr, ExpiryStatus), DaemonError> {
    ensure_daemon_running_with(cfg, paths, ws_override, |k| std::env::var(k).ok())
}

fn ensure_daemon_running_with(
    cfg: &Config,
    paths: &AppPaths,
    ws_override: Option<SocketAddr>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<(SocketAddr, ExpiryStatus), DaemonError> {
    if let Some(addr) = ws_override {
        return Ok((addr, probe_local_binary_expiry(cfg)));
    }

    let data_dir = configured_data_dir(cfg);
    if let Some(addr) = discover_ws_addr(data_dir) {
        return Ok((addr, probe_local_binary_expiry(cfg)));
    }

    let ws_bind: SocketAddr = cfg
        .soloist
        .ws_addr
        .trim()
        .parse()
        .map_err(|_| DaemonError::NonLoopbackBind(cfg.soloist.ws_addr.clone()))?;
    if !ws_bind.ip().is_loopback() {
        return Err(DaemonError::NonLoopbackBind(cfg.soloist.ws_addr.clone()));
    }

    if ws_bind.port() != 0
        && TcpStream::connect_timeout(&ws_bind, Duration::from_millis(150)).is_ok()
    {
        return Ok((ws_bind, probe_local_binary_expiry(cfg)));
    }

    let binary = resolve_soloist_binary(&cfg.soloist.binary).ok_or(DaemonError::BinaryMissing)?;
    let api_key = cfg
        .resolve_api_key_with(env)
        .ok_or(DaemonError::ApiKeyMissing)?;

    let expiry = check_binary_expiry(&binary);
    if let ExpiryStatus::Expired { days_overdue } = expiry {
        return Err(DaemonError::Expired(days_overdue));
    }

    spawn_and_wait_daemon_with_timeout(
        cfg,
        paths,
        &binary,
        &api_key,
        ws_bind,
        data_dir,
        expiry,
        DAEMON_START_TIMEOUT,
    )
}

#[allow(clippy::too_many_arguments)]
fn spawn_and_wait_daemon_with_timeout(
    cfg: &Config,
    paths: &AppPaths,
    binary: &Path,
    api_key: &str,
    ws_bind: SocketAddr,
    data_dir: Option<&Path>,
    expiry: ExpiryStatus,
    start_timeout: Duration,
) -> Result<(SocketAddr, ExpiryStatus), DaemonError> {
    if let Some(parent) = non_empty_parent(&paths.log_file) {
        fs::create_dir_all(parent)?;
    }
    if let Some(parent) = non_empty_parent(&paths.pid_file) {
        fs::create_dir_all(parent)?;
    }
    if let Some(dir) = data_dir {
        fs::create_dir_all(dir)?;
    }

    let mut log_opts = OpenOptions::new();
    log_opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        log_opts.mode(0o600);
    }
    let stdout_file = log_opts.open(&paths.log_file)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        stdout_file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    let stderr_file = stdout_file.try_clone()?;

    let device_name = {
        let trimmed = cfg.soloist.device_name.trim();
        if trimmed.is_empty() {
            "nullwave"
        } else {
            trimmed
        }
    };

    let mut cmd = Command::new(binary);
    cmd.args([
        "--device-name",
        device_name,
        "--ws",
        &ws_bind.to_string(),
        "--api-key",
        api_key,
    ]);
    if let Some(dir) = data_dir {
        cmd.arg("--data-dir").arg(dir);
    }
    cmd.args(&cfg.soloist.extra_args);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }

    let mut child = cmd
        .spawn()
        .map_err(|err| DaemonError::SpawnFailed(redact_secret(&err.to_string(), api_key)))?;

    let exe_name = binary
        .file_stem()
        .or_else(|| binary.file_name())
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("soloist");
    if let Err(err) = write_atomic(
        &paths.pid_file,
        ".pid",
        format!("{}\n{exe_name}\n", child.id()).as_bytes(),
        true,
    ) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(DaemonError::Io(err));
    }

    let deadline = Instant::now() + start_timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            let _ = fs::remove_file(&paths.pid_file);
            if status.code() == Some(SOLOIST_EXPIRED_EXIT_CODE) {
                return Err(DaemonError::Expired(0));
            }
            return Err(DaemonError::SpawnFailed(format!(
                "soloist exited immediately with status {status}"
            )));
        }

        if let Some(addr) = discover_ws_addr(data_dir) {
            reap_detached_child(child);
            return Ok((addr, expiry));
        }
        if ws_bind.port() != 0 && TcpStream::connect_timeout(&ws_bind, DAEMON_POLL_INTERVAL).is_ok()
        {
            reap_detached_child(child);
            return Ok((ws_bind, expiry));
        }

        let Some(remaining) = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
        else {
            break;
        };
        thread::sleep(remaining.min(DAEMON_POLL_INTERVAL));
    }

    let _ = child.kill();
    let _ = child.wait();
    let _ = fs::remove_file(&paths.pid_file);
    Err(DaemonError::ConnectTimeout(start_timeout))
}

fn reap_detached_child(child: std::process::Child) {
    #[cfg(unix)]
    {
        // Reap the detached child asynchronously so it never lingers as a zombie while nullwave stays open.
        let _ = thread::Builder::new()
            .name("soloist-reaper".to_owned())
            .spawn(move || {
                let mut child = child;
                let _ = child.wait();
            });
    }
    #[cfg(not(unix))]
    {
        drop(child);
    }
}

fn parse_pid_line(raw: &str) -> Option<(u32, String)> {
    let mut lines = raw.lines();
    let pid: u32 = lines.next()?.trim().parse().ok()?;
    if pid <= 1 {
        return None;
    }
    #[cfg(unix)]
    if pid > i32::MAX as u32 {
        return None;
    }
    let expected = lines
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("soloist")
        .to_owned();
    Some((pid, expected))
}

#[cfg(any(unix, test))]
fn proc_stat_state(stat: &str) -> Option<char> {
    stat.rsplit_once(") ")?.1.chars().next()
}

#[cfg(any(unix, test))]
fn is_unix_shell(name: &str) -> bool {
    matches!(name, "sh" | "bash" | "dash" | "ash" | "zsh" | "ksh")
}

#[cfg(any(unix, test))]
fn unix_token_matches(token: &str, expected_lower: &str) -> bool {
    let base = token
        .trim()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let stem = base.strip_suffix(".exe").unwrap_or(&base);
    if stem.is_empty() {
        return false;
    }
    let matches_name = |target: &str| {
        !target.is_empty()
            && (stem == target
                || stem
                    .strip_prefix(target)
                    .is_some_and(|rest| rest.starts_with(['-', '_'])))
    };
    matches_name("soloist") || matches_name(expected_lower)
}

#[cfg(any(unix, test))]
fn matches_process_identity(comm: &str, cmdline: &str, expected: &str) -> bool {
    let expected_lower = expected.trim().to_ascii_lowercase();
    let comm_trimmed = comm.trim().to_ascii_lowercase();
    if !comm_trimmed.is_empty()
        && (unix_token_matches(&comm_trimmed, &expected_lower)
            || (comm_trimmed.len() == 15
                && (expected_lower.starts_with(&comm_trimmed)
                    || "soloist".starts_with(&comm_trimmed))))
    {
        return true;
    }

    let args: Vec<&str> = if cmdline.contains('\0') {
        cmdline.split('\0').filter(|s| !s.is_empty()).collect()
    } else {
        cmdline.split_whitespace().collect()
    };
    let Some(&argv0) = args.first() else {
        return false;
    };
    if unix_token_matches(argv0, &expected_lower) {
        return true;
    }

    // Shebang (`#!`) scripts run under an interpreter with the script path in `argv[1]` (or after `env`).
    let interp = argv0.rsplit('/').next().unwrap_or("").to_ascii_lowercase();
    if is_unix_shell(&interp) {
        return args.get(1).is_some_and(|arg1| {
            !arg1.starts_with('-') && unix_token_matches(arg1, &expected_lower)
        });
    }
    if interp == "env" {
        let mut after_flags = args[1..]
            .iter()
            .copied()
            .skip_while(|a| a.starts_with('-') || a.contains('='));
        if let Some(first) = after_flags.next() {
            if unix_token_matches(first, &expected_lower) {
                return true;
            }
            let sub = first.rsplit('/').next().unwrap_or("").to_ascii_lowercase();
            if is_unix_shell(&sub) {
                return after_flags.next().is_some_and(|s| {
                    !s.starts_with('-') && unix_token_matches(s, &expected_lower)
                });
            }
        }
    }
    false
}

#[cfg(any(unix, test))]
fn parse_ps_state_and_args(output: &str) -> Option<(char, &str)> {
    let trimmed = output.trim_start();
    let state = trimmed.chars().next()?;
    let after_state = trimmed.split_once(char::is_whitespace)?.1.trim_start();
    Some((state, after_state))
}

#[cfg(any(windows, test))]
fn parse_tasklist_csv_image(stdout: &str, pid: u32) -> Option<&str> {
    let pid_str = pid.to_string();
    for line in stdout.lines() {
        let mut cols = line.split("\",\"");
        let (Some(raw_image), Some(raw_pid)) = (cols.next(), cols.next()) else {
            continue;
        };
        let image = raw_image.trim_start_matches('"');
        let col_pid = raw_pid.trim_end_matches('"');
        if col_pid == pid_str {
            return Some(image);
        }
    }
    None
}

#[cfg(any(windows, test))]
fn windows_image_matches(image: &str, expected: &str) -> bool {
    let norm = |s: &str| {
        let lower = s.trim().to_ascii_lowercase();
        lower.strip_suffix(".exe").unwrap_or(&lower).to_owned()
    };
    let img_stem = norm(image);
    let exp_stem = norm(expected);
    !img_stem.is_empty()
        && (img_stem == "soloist" || (!exp_stem.is_empty() && img_stem == exp_stem))
}

/// Terminates a managed `soloist` daemon recorded in `paths.pid_file` and cleans up the PID file.
pub fn stop_managed_daemon(paths: &AppPaths) -> Result<bool, DaemonError> {
    stop_managed_daemon_with(paths, is_managed_pid_running, terminate_pid)
}

fn stop_managed_daemon_with(
    paths: &AppPaths,
    is_running: impl Fn(u32, &str) -> bool,
    terminate: impl Fn(u32) -> bool,
) -> Result<bool, DaemonError> {
    let raw = match fs::read_to_string(&paths.pid_file) {
        Ok(content) => content,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(DaemonError::Io(err)),
    };

    let parsed = parse_pid_line(&raw);
    let signaled = match parsed {
        Some((pid, ref expected)) if is_running(pid, expected) => {
            if terminate(pid) {
                true
            } else if is_running(pid, expected) {
                return Err(DaemonError::Io(io::Error::other(format!(
                    "failed to terminate managed soloist process {pid}"
                ))));
            } else {
                false
            }
        }
        _ => false,
    };

    match fs::remove_file(&paths.pid_file) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(DaemonError::Io(err)),
    }
    Ok(signaled)
}

#[cfg(unix)]
fn is_valid_unix_pid(pid: u32) -> bool {
    pid > 1 && pid <= i32::MAX as u32
}

#[cfg(unix)]
fn is_pid_running(pid: u32) -> bool {
    if !is_valid_unix_pid(pid) {
        return false;
    }
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(unix)]
fn is_managed_pid_running(pid: u32, expected_exe: &str) -> bool {
    if !is_pid_running(pid) {
        return false;
    }

    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    if proc_dir.exists() {
        if let Ok(stat) = fs::read_to_string(proc_dir.join("stat"))
            && matches!(proc_stat_state(&stat), Some('Z' | 'X'))
        {
            return false;
        }
        let comm = fs::read_to_string(proc_dir.join("comm")).unwrap_or_default();
        let cmdline = fs::read(proc_dir.join("cmdline"))
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();
        if !comm.trim().is_empty() || !cmdline.trim().is_empty() {
            return matches_process_identity(&comm, &cmdline, expected_exe);
        }
    }

    let Ok(output) = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "state=,args="])
        .stdin(Stdio::null())
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let Some((state, args)) = parse_ps_state_and_args(&stdout) else {
        return false;
    };
    if matches!(state, 'Z' | 'X') {
        return false;
    }
    matches_process_identity("", args, expected_exe)
}

#[cfg(windows)]
fn tasklist_csv_image(pid: u32) -> Option<String> {
    use std::os::windows::process::CommandExt;
    let output = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_tasklist_csv_image(&stdout, pid).map(str::to_owned)
}

#[cfg(windows)]
fn is_pid_running(pid: u32) -> bool {
    tasklist_csv_image(pid).is_some()
}

#[cfg(windows)]
fn is_managed_pid_running(pid: u32, expected_exe: &str) -> bool {
    tasklist_csv_image(pid).is_some_and(|image| windows_image_matches(&image, expected_exe))
}

#[cfg(unix)]
fn terminate_pid(pid: u32) -> bool {
    if !is_valid_unix_pid(pid) || !is_pid_running(pid) {
        return false;
    }
    Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(any(windows, test))]
fn taskkill_args(pid: u32, force: bool) -> Vec<String> {
    let mut args = Vec::with_capacity(4);
    if force {
        args.push("/F".to_owned());
    }
    args.push("/PID".to_owned());
    args.push(pid.to_string());
    args.push("/T".to_owned());
    args
}

#[cfg(any(windows, test))]
fn terminate_with_fallback(
    pid: u32,
    is_running: impl Fn(u32) -> bool,
    try_graceful: impl Fn(u32) -> bool,
    try_force: impl Fn(u32) -> bool,
) -> bool {
    if try_graceful(pid) {
        return true;
    }
    // Windowless console children (CREATE_NO_WINDOW) reject WM_CLOSE; escalate to /F if still alive.
    if !is_running(pid) {
        return false;
    }
    try_force(pid)
}

#[cfg(windows)]
fn run_taskkill(pid: u32, force: bool) -> bool {
    use std::os::windows::process::CommandExt;
    Command::new("taskkill")
        .args(taskkill_args(pid, force))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(windows)]
fn terminate_pid(pid: u32) -> bool {
    terminate_with_fallback(
        pid,
        is_pid_running,
        |p| run_taskkill(p, false),
        |p| run_taskkill(p, true),
    )
}

fn read_live_managed_pid_with(
    paths: &AppPaths,
    is_running: impl Fn(u32, &str) -> bool,
) -> Option<u32> {
    fs::read_to_string(&paths.pid_file)
        .ok()
        .and_then(|raw| parse_pid_line(&raw))
        .filter(|(pid, expected)| is_running(*pid, expected))
        .map(|(pid, _)| pid)
}

/// Returns `true` when `paths.pid_file` references a live managed `soloist` process.
pub(crate) fn has_live_managed_daemon(paths: &AppPaths) -> bool {
    read_live_managed_pid_with(paths, is_managed_pid_running).is_some()
}

/// Queries live reachability, managed PID liveness, and local binary expiry without spawning.
pub fn daemon_status(cfg: &Config, paths: &AppPaths) -> DaemonStatus {
    let data_dir = configured_data_dir(cfg);
    let ws_addr = discover_ws_addr(data_dir).or_else(|| {
        let candidate: SocketAddr = cfg.soloist.ws_addr.trim().parse().ok()?;
        (candidate.ip().is_loopback()
            && candidate.port() != 0
            && TcpStream::connect_timeout(&candidate, Duration::from_millis(150)).is_ok())
        .then_some(candidate)
    });
    let managed_pid = read_live_managed_pid_with(paths, is_managed_pid_running);
    let expiry = probe_local_binary_expiry(cfg);

    DaemonStatus {
        running: ws_addr.is_some() || managed_pid.is_some(),
        ws_addr,
        managed_pid,
        expiry,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::tests::TempTestDir;
    use std::error::Error;
    use std::ffi::OsString;
    use std::fs;
    use std::net::TcpListener;

    fn test_paths(root: &Path) -> AppPaths {
        AppPaths {
            config_file: root.join("config.toml"),
            crates_file: root.join("crates.toml"),
            cache_dir: root.join("cache"),
            log_file: root.join("state/soloist.log"),
            pid_file: root.join("run/soloist.pid"),
        }
    }

    #[test]
    fn expiry_parser_flags_valid_expiring_soon_and_expired() {
        let real = "soloist 1.3.7.296 build 1786989713 (20260817) (gb24005ef46) (linux/x86_64)";
        // 2026-08-17 is 20682 days since 1970-01-01.
        let build_days = 20_682;

        assert_eq!(
            parse_version_expiry(real, build_days + 20),
            ExpiryStatus::Valid { days_remaining: 70 }
        );
        assert_eq!(
            parse_version_expiry(real, build_days + 75),
            ExpiryStatus::Valid { days_remaining: 15 }
        );
        assert_eq!(
            parse_version_expiry(real, build_days + 76),
            ExpiryStatus::ExpiringSoon { days_remaining: 14 }
        );
        assert_eq!(
            parse_version_expiry(real, build_days + 80),
            ExpiryStatus::ExpiringSoon { days_remaining: 10 }
        );
        assert_eq!(
            parse_version_expiry(real, build_days + 89),
            ExpiryStatus::ExpiringSoon { days_remaining: 1 }
        );
        assert_eq!(
            parse_version_expiry(real, build_days + 90),
            ExpiryStatus::Expired { days_overdue: 0 }
        );
        assert_eq!(
            parse_version_expiry(real, build_days + 95),
            ExpiryStatus::Expired { days_overdue: 5 }
        );

        let iso = "soloist 1.3.7 built 2026-08-17";
        assert_eq!(
            parse_version_expiry(iso, build_days + 20),
            ExpiryStatus::Valid { days_remaining: 70 }
        );
        assert_eq!(
            parse_version_expiry(iso, build_days + 80),
            ExpiryStatus::ExpiringSoon { days_remaining: 10 }
        );
        assert_eq!(
            parse_version_expiry(iso, build_days + 95),
            ExpiryStatus::Expired { days_overdue: 5 }
        );

        assert_eq!(
            parse_version_expiry("soloist dev", build_days),
            ExpiryStatus::Unknown
        );
        assert_eq!(
            parse_version_expiry("soloist (20261301)", build_days),
            ExpiryStatus::Unknown
        );
        assert_eq!(
            parse_version_expiry("soloist (20250229)", build_days),
            ExpiryStatus::Unknown
        );
        // Leap year 2024-02-29 is valid.
        assert_ne!(
            parse_version_expiry("soloist (20240229)", days_from_civil(2024, 3, 1)),
            ExpiryStatus::Unknown
        );
    }

    #[test]
    fn resolve_binary_handles_explicit_paths_and_path_lookup() {
        let dir = TempTestDir::new("resolve_bin");
        let bin_dir = dir.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let unix_bin = bin_dir.join("soloist");
        let win_bin = bin_dir.join("soloist.exe");
        fs::write(&unix_bin, "").unwrap();
        fs::write(&win_bin, "").unwrap();

        let path_env = std::env::join_paths([&bin_dir]).unwrap();
        assert_eq!(
            resolve_soloist_binary_with("", Some(path_env.as_os_str()), false),
            Some(unix_bin.clone())
        );
        assert_eq!(
            resolve_soloist_binary_with("", Some(path_env.as_os_str()), true),
            Some(win_bin)
        );
        assert_eq!(
            resolve_soloist_binary_with(&unix_bin.display().to_string(), None, false),
            Some(unix_bin)
        );
        assert_eq!(
            resolve_soloist_binary_with(
                &dir.path().join("missing/soloist").display().to_string(),
                Some(path_env.as_os_str()),
                false
            ),
            None
        );
        assert_eq!(
            resolve_soloist_binary_with("soloist", Some(path_env.as_os_str()), false),
            Some(bin_dir.join("soloist"))
        );
        // Explicit path with directory separators probes `.exe` on Windows when no extension is present.
        assert_eq!(
            resolve_soloist_binary_with(&bin_dir.join("soloist").display().to_string(), None, true),
            Some(bin_dir.join("soloist.exe"))
        );
        assert_eq!(
            resolve_soloist_binary_with("soloist", Some(path_env.as_os_str()), true),
            Some(bin_dir.join("soloist.exe"))
        );
        assert_eq!(
            resolve_soloist_binary_with(
                &bin_dir.join("soloist.exe").display().to_string(),
                None,
                true
            ),
            Some(bin_dir.join("soloist.exe"))
        );
        assert_eq!(
            resolve_soloist_binary_with(&format!("{}/", bin_dir.display()), None, true),
            None
        );

        let win_only_dir = dir.path().join("win_only");
        fs::create_dir_all(&win_only_dir).unwrap();
        let win_only_bin = win_only_dir.join("soloist.exe");
        fs::write(&win_only_bin, "").unwrap();
        assert_eq!(
            resolve_soloist_binary_with(
                &win_only_dir.join("soloist").display().to_string(),
                None,
                true
            ),
            Some(win_only_bin)
        );
    }

    #[test]
    fn ensure_daemon_running_rejects_non_loopback_bind_and_missing_key_or_binary() {
        let dir = TempTestDir::new("daemon_guards");
        let paths = test_paths(dir.path());
        let data_dir = dir.path().join("soloist_data");
        fs::create_dir_all(&data_dir).unwrap();

        let mut cfg = Config::default();
        cfg.soloist.data_dir = data_dir.display().to_string();
        cfg.soloist.ws_addr = "0.0.0.0:9090".to_owned();
        assert!(matches!(
            ensure_daemon_running_with(&cfg, &paths, None, |_| None),
            Err(DaemonError::NonLoopbackBind(_))
        ));

        cfg.soloist.ws_addr = "192.168.1.50:9090".to_owned();
        assert!(matches!(
            ensure_daemon_running_with(&cfg, &paths, None, |_| None),
            Err(DaemonError::NonLoopbackBind(_))
        ));

        cfg.soloist.ws_addr = "not-an-addr".to_owned();
        assert!(matches!(
            ensure_daemon_running_with(&cfg, &paths, None, |_| None),
            Err(DaemonError::NonLoopbackBind(_))
        ));

        // Explicit --ws override permits non-loopback remote endpoints without local binary/key.
        let remote: SocketAddr = "192.168.1.50:9090".parse().unwrap();
        assert_eq!(
            ensure_daemon_running_with(&cfg, &paths, Some(remote), |_| None)
                .unwrap()
                .0,
            remote
        );

        cfg.soloist.ws_addr = "127.0.0.1:0".to_owned();
        cfg.soloist.binary = dir.path().join("missing-soloist").display().to_string();
        cfg.soloist.api_key = "test-secret-key".to_owned();
        assert!(matches!(
            ensure_daemon_running_with(&cfg, &paths, None, |_| None),
            Err(DaemonError::BinaryMissing)
        ));

        let dummy_bin = dir.path().join("dummy-soloist");
        fs::write(&dummy_bin, "not-executable").unwrap();
        cfg.soloist.binary = dummy_bin.display().to_string();
        cfg.soloist.api_key.clear();
        assert!(matches!(
            ensure_daemon_running_with(&cfg, &paths, None, |_| None),
            Err(DaemonError::ApiKeyMissing)
        ));
    }

    #[test]
    fn ensure_daemon_running_attaches_to_discovered_endpoint_without_spawning() {
        let dir = TempTestDir::new("daemon_attach");
        let paths = test_paths(dir.path());
        let data_dir = dir.path().join("soloist_data");
        fs::create_dir_all(&data_dir).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        fs::write(data_dir.join("ws.addr"), addr.ip().to_string()).unwrap();
        fs::write(data_dir.join("ws.port"), addr.port().to_string()).unwrap();

        let mut cfg = Config::default();
        cfg.soloist.data_dir = data_dir.display().to_string();
        cfg.soloist.binary = dir.path().join("missing-soloist").display().to_string();
        cfg.soloist.api_key.clear();

        let (discovered, expiry) = ensure_daemon_running(&cfg, &paths, None).unwrap();
        assert_eq!(discovered, addr);
        assert_eq!(expiry, ExpiryStatus::Unknown);

        // Also attaches to an externally bound fixed loopback port without discovery files.
        let fixed_dir = TempTestDir::new("daemon_attach_fixed");
        cfg.soloist.data_dir = fixed_dir.path().display().to_string();
        cfg.soloist.ws_addr = addr.to_string();
        let (fixed_addr, _) = ensure_daemon_running(&cfg, &paths, None).unwrap();
        assert_eq!(fixed_addr, addr);
        let st = daemon_status(&cfg, &paths);
        assert!(st.running);
        assert_eq!(st.ws_addr, Some(addr));
    }

    #[test]
    fn ensure_daemon_running_redacts_api_key_in_errors_and_status() {
        let dir = TempTestDir::new("daemon_redact");
        let paths = test_paths(dir.path());
        let data_dir = dir.path().join("soloist_data");
        fs::create_dir_all(&data_dir).unwrap();

        let secret = "super-secret-soloist-api-key-999";
        let mut cfg = Config::default();
        cfg.soloist.data_dir = data_dir.display().to_string();
        cfg.soloist.api_key = secret.to_owned();

        cfg.soloist.ws_addr = "0.0.0.0:9090".to_owned();
        let err = ensure_daemon_running_with(&cfg, &paths, None, |_| None).unwrap_err();
        assert!(!err.to_string().contains(secret));
        assert!(!format!("{err:?}").contains(secret));

        let status = daemon_status(&cfg, &paths);
        assert!(!format!("{status:?}").contains(secret));

        // Direct DaemonError formatting and source checks.
        let io_err = DaemonError::from(io::Error::other("disk"));
        assert!(io_err.source().is_some());
        assert!(
            DaemonError::ConnectTimeout(Duration::from_secs(5))
                .to_string()
                .contains("5s")
        );
        assert_eq!(
            redact_secret("err for secret123", "secret123"),
            "err for <redacted>"
        );
        let _ = OsString::new();
    }

    #[cfg(unix)]
    #[test]
    fn unix_expiry_exit_10_early_exit_and_stop_managed_daemon_lifecycle() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempTestDir::new("unix_daemon");
        let paths = test_paths(dir.path());
        let data_dir = dir.path().join("soloist_data");
        fs::create_dir_all(&data_dir).unwrap();

        // 1. Script that reports an old build date -> rejected pre-spawn as Expired.
        let expired_bin = dir.path().join("soloist_expired");
        fs::write(&expired_bin, "#!/bin/sh\necho 'soloist 1.0 (20200101)'\n").unwrap();
        fs::set_permissions(&expired_bin, fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = Config::default();
        cfg.soloist.data_dir = data_dir.display().to_string();
        cfg.soloist.binary = expired_bin.display().to_string();
        cfg.soloist.api_key = "secret-token-xyz".to_owned();
        assert!(matches!(
            ensure_daemon_running_with(&cfg, &paths, None, |_| None),
            Err(DaemonError::Expired(days)) if days > 0
        ));

        // 2. Script with no version date that exits with code 10 at runtime -> immediate Expired(0).
        let exit10_bin = dir.path().join("soloist_exit10");
        fs::write(&exit10_bin, "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'soloist dev'; exit 0; fi\nexit 10\n").unwrap();
        fs::set_permissions(&exit10_bin, fs::Permissions::from_mode(0o755)).unwrap();
        cfg.soloist.binary = exit10_bin.display().to_string();
        assert!(matches!(
            ensure_daemon_running_with(&cfg, &paths, None, |_| None),
            Err(DaemonError::Expired(0))
        ));
        assert!(!paths.pid_file.exists());

        // 3. Script that exits 1 immediately -> SpawnFailed without leaking api_key.
        let fail_bin = dir.path().join("soloist_fail");
        fs::write(&fail_bin, "#!/bin/sh\necho 'boom' >&2\nexit 1\n").unwrap();
        fs::set_permissions(&fail_bin, fs::Permissions::from_mode(0o755)).unwrap();
        cfg.soloist.binary = fail_bin.display().to_string();
        let err = ensure_daemon_running_with(&cfg, &paths, None, |_| None).unwrap_err();
        assert!(matches!(err, DaemonError::SpawnFailed(_)));
        assert!(!err.to_string().contains("secret-token-xyz"));

        // 4. Live managed child process -> daemon_status sees PID, stop_managed_daemon terminates & removes PID file.
        let live_bin = dir.path().join("soloist_live");
        fs::write(
            &live_bin,
            "#!/bin/sh\ntrap 'kill $! 2>/dev/null; exit 0' TERM\nsleep 10 &\nwait\n",
        )
        .unwrap();
        fs::set_permissions(&live_bin, fs::Permissions::from_mode(0o755)).unwrap();
        let mut sleeper = Command::new(&live_bin).spawn().unwrap();
        fs::create_dir_all(paths.pid_file.parent().unwrap()).unwrap();
        fs::write(&paths.pid_file, format!("{}\nsoloist_live\n", sleeper.id())).unwrap();

        let st = daemon_status(&cfg, &paths);
        assert!(st.running);
        assert_eq!(st.managed_pid, Some(sleeper.id()));

        assert!(stop_managed_daemon(&paths).unwrap());
        let _ = sleeper.wait();
        assert!(!paths.pid_file.exists());
        assert!(!stop_managed_daemon(&paths).unwrap());

        // 5. Detached spawn timeout cleans up child and PID file, and tightens pre-existing log file to 0600.
        fs::create_dir_all(paths.log_file.parent().unwrap()).unwrap();
        fs::write(&paths.log_file, "preexisting\n").unwrap();
        fs::set_permissions(&paths.log_file, fs::Permissions::from_mode(0o644)).unwrap();

        let slow_bin = dir.path().join("soloist_slow");
        fs::write(
            &slow_bin,
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'soloist 1.3.7 (20990101)'; exit 0; fi\nsleep 1\n",
        )
        .unwrap();
        fs::set_permissions(&slow_bin, fs::Permissions::from_mode(0o755)).unwrap();
        cfg.soloist.binary = slow_bin.display().to_string();
        let timeout_err = spawn_and_wait_daemon_with_timeout(
            &cfg,
            &paths,
            &slow_bin,
            "secret-token-xyz",
            "127.0.0.1:0".parse().unwrap(),
            Some(&data_dir),
            ExpiryStatus::Valid { days_remaining: 90 },
            Duration::from_millis(80),
        )
        .unwrap_err();
        assert!(matches!(timeout_err, DaemonError::ConnectTimeout(_)));
        assert!(!paths.pid_file.exists());
        let log_mode = fs::metadata(&paths.log_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(log_mode, 0o600);

        // 6. Dead/stale PID file -> daemon_status reports not running, stop_managed_daemon cleans up and returns false.
        let mut exited = Command::new("sh").args(["-c", "exit 0"]).spawn().unwrap();
        let dead_pid = exited.id();
        let _ = exited.wait();
        fs::create_dir_all(paths.pid_file.parent().unwrap()).unwrap();
        fs::write(&paths.pid_file, format!("{dead_pid}\n")).unwrap();
        let stale_status = daemon_status(&cfg, &paths);
        assert!(!stale_status.running);
        assert_eq!(stale_status.managed_pid, None);
        assert!(!stop_managed_daemon(&paths).unwrap());
        assert!(!paths.pid_file.exists());

        // 7. u32::MAX (kill(-1) hazard) and unrelated live process must never be signaled.
        fs::write(&paths.pid_file, "4294967295\nsoloist\n").unwrap();
        assert!(!daemon_status(&cfg, &paths).running);
        assert!(!stop_managed_daemon(&paths).unwrap());
        assert!(!paths.pid_file.exists());

        let mut unrelated = Command::new("sleep").arg("10").spawn().unwrap();
        fs::write(&paths.pid_file, format!("{}\nsoloist\n", unrelated.id())).unwrap();
        let unrelated_st = daemon_status(&cfg, &paths);
        assert!(!unrelated_st.running);
        assert_eq!(unrelated_st.managed_pid, None);
        assert!(!stop_managed_daemon(&paths).unwrap());
        assert!(!paths.pid_file.exists());
        assert!(unrelated.try_wait().unwrap().is_none());
        let _ = unrelated.kill();
        let _ = unrelated.wait();

        // 8. Un-reaped zombie child ('Z') is rejected by identity checks and reaped by `reap_detached_child`.
        let zombie = Command::new("sh").args(["-c", "exit 0"]).spawn().unwrap();
        let zombie_pid = zombie.id();
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < wait_deadline {
            let proc_stat = PathBuf::from(format!("/proc/{zombie_pid}/stat"));
            if let Ok(stat) = fs::read_to_string(&proc_stat) {
                if proc_stat_state(&stat) == Some('Z') {
                    break;
                }
            } else if let Ok(out) = Command::new("ps")
                .args(["-p", &zombie_pid.to_string(), "-o", "state="])
                .output()
                && String::from_utf8_lossy(&out.stdout).trim().starts_with('Z')
            {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!is_managed_pid_running(zombie_pid, "sh"));
        reap_detached_child(zombie);
        let reap_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < reap_deadline && is_pid_running(zombie_pid) {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!is_pid_running(zombie_pid));
    }

    #[test]
    fn pid_parsing_and_process_identity_helpers_reject_overflow_zombies_and_mismatches() {
        assert_eq!(parse_pid_line("0\nsoloist"), None);
        assert_eq!(parse_pid_line("1\nsoloist"), None);
        #[cfg(unix)]
        {
            assert_eq!(parse_pid_line("4294967295\nsoloist"), None);
            assert_eq!(parse_pid_line("2147483648\nsoloist"), None);
        }
        assert_eq!(parse_pid_line("1234\n"), Some((1234, "soloist".to_owned())));
        assert_eq!(
            parse_pid_line("1234\nsoloist-canary\n"),
            Some((1234, "soloist-canary".to_owned()))
        );

        assert_eq!(proc_stat_state("1234 (soloist) S 1 1234"), Some('S'));
        assert_eq!(proc_stat_state("1234 (my ) proc) Z 1 1234"), Some('Z'));
        assert!(matches_process_identity(
            "soloist",
            "/usr/bin/soloist --ws 127.0.0.1:0",
            "soloist"
        ));
        assert!(matches_process_identity(
            "",
            "/bin/sh /tmp/nullwave/soloist_live",
            "soloist_live"
        ));
        assert!(!matches_process_identity("sleep", "sleep\x0010", "soloist"));
        assert!(!matches_process_identity(
            "tail",
            "tail\x00-f\x00/var/log/soloist.log",
            "soloist"
        ));
        assert!(!matches_process_identity(
            "sh",
            "sh\x00-c\x00tail -f soloist.log",
            "soloist"
        ));
        assert!(!matches_process_identity(
            "",
            "tail -f /var/log/soloist.log",
            "soloist"
        ));
        assert!(!matches_process_identity(
            "not_soloist",
            "/usr/bin/not_soloist",
            "soloist"
        ));

        assert_eq!(
            parse_ps_state_and_args("  S+  /usr/local/bin/soloist --ws 127.0.0.1:0"),
            Some(('S', "/usr/local/bin/soloist --ws 127.0.0.1:0"))
        );
        assert_eq!(
            parse_ps_state_and_args("Z    <defunct>"),
            Some(('Z', "<defunct>"))
        );

        let csv =
            "\r\nINFO: No tasks\r\n\"soloist.exe\",\"4242\",\"Console\",\"1\",\"12,000 K\"\r\n";
        assert_eq!(parse_tasklist_csv_image(csv, 4242), Some("soloist.exe"));
        assert_eq!(parse_tasklist_csv_image(csv, 9999), None);
        assert_eq!(
            parse_tasklist_csv_image(
                "INFO: No tasks are running which match the specified criteria.\r\n",
                4242
            ),
            None
        );
        assert!(windows_image_matches("soloist.exe", "soloist"));
        assert!(windows_image_matches(
            "soloist-canary.exe",
            "soloist-canary"
        ));
        assert!(!windows_image_matches("not_soloist.exe", "soloist"));
        assert!(!windows_image_matches("notepad.exe", "soloist"));
    }

    #[test]
    fn stop_managed_daemon_handles_stale_pid_live_pid_and_termination_failure() {
        use std::cell::Cell;

        let dir = TempTestDir::new("stop_daemon_matrix");
        let paths = test_paths(dir.path());
        fs::create_dir_all(paths.pid_file.parent().unwrap()).unwrap();

        // Missing PID file -> Ok(false).
        assert!(!stop_managed_daemon(&paths).unwrap());

        // Invalid / zero PID file -> cleaned up, Ok(false).
        fs::write(&paths.pid_file, "0\n").unwrap();
        assert!(!stop_managed_daemon(&paths).unwrap());
        assert!(!paths.pid_file.exists());

        // Stale PID -> terminate is not called, PID file removed, Ok(false).
        fs::write(&paths.pid_file, "4242\nsoloist\n").unwrap();
        let term_called = Cell::new(false);
        let stopped = stop_managed_daemon_with(
            &paths,
            |_, _| false,
            |_| {
                term_called.set(true);
                true
            },
        )
        .unwrap();
        assert!(!stopped);
        assert!(!term_called.get());
        assert!(!paths.pid_file.exists());

        // Live PID where termination succeeds -> PID file removed, Ok(true).
        fs::write(&paths.pid_file, "5252\nsoloist\n").unwrap();
        let stopped =
            stop_managed_daemon_with(&paths, |p, e| p == 5252 && e == "soloist", |p| p == 5252)
                .unwrap();
        assert!(stopped);
        assert!(!paths.pid_file.exists());

        // Live PID where termination fails while process remains alive -> Err and PID file kept!
        fs::write(&paths.pid_file, "6262\nsoloist\n").unwrap();
        let err = stop_managed_daemon_with(&paths, |p, _| p == 6262, |_| false).unwrap_err();
        assert!(matches!(err, DaemonError::Io(_)));
        assert!(paths.pid_file.exists());

        // Race: live at first check, died concurrently before terminate failed -> cleaned up, Ok(false).
        let checks = Cell::new(0);
        let stopped = stop_managed_daemon_with(
            &paths,
            |_, _| {
                let n = checks.get();
                checks.set(n + 1);
                n == 0
            },
            |_| false,
        )
        .unwrap();
        assert!(!stopped);
        assert!(!paths.pid_file.exists());
    }

    #[test]
    fn windows_taskkill_fallback_args_and_behavior() {
        use std::cell::Cell;

        assert_eq!(taskkill_args(42, false), vec!["/PID", "42", "/T"]);
        assert_eq!(taskkill_args(42, true), vec!["/F", "/PID", "42", "/T"]);

        // Graceful succeeds -> force is not invoked.
        let force_called = Cell::new(false);
        assert!(terminate_with_fallback(
            42,
            |_| true,
            |_| true,
            |_| {
                force_called.set(true);
                true
            }
        ));
        assert!(!force_called.get());

        // Graceful fails on CREATE_NO_WINDOW while process is running -> falls back to /F.
        let force_called = Cell::new(false);
        assert!(terminate_with_fallback(
            42,
            |_| true,
            |_| false,
            |_| {
                force_called.set(true);
                true
            }
        ));
        assert!(force_called.get());

        // Graceful fails and process already exited -> force is skipped, returns false.
        let force_called = Cell::new(false);
        assert!(!terminate_with_fallback(
            42,
            |_| false,
            |_| false,
            |_| {
                force_called.set(true);
                true
            }
        ));
        assert!(!force_called.get());
    }

    #[test]
    fn has_live_managed_daemon_validates_pid_file_and_liveness() {
        let dir = TempTestDir::new("has_live_daemon");
        let paths = test_paths(dir.path());
        fs::create_dir_all(paths.pid_file.parent().unwrap()).unwrap();

        assert!(!has_live_managed_daemon(&paths));

        fs::write(&paths.pid_file, "0\nsoloist\n").unwrap();
        assert!(!has_live_managed_daemon(&paths));

        fs::write(&paths.pid_file, "7777\nsoloist\n").unwrap();
        assert_eq!(
            read_live_managed_pid_with(&paths, |p, e| p == 7777 && e == "soloist"),
            Some(7777)
        );
        assert_eq!(read_live_managed_pid_with(&paths, |_, _| false), None);
    }
}
