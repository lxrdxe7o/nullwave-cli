mod commands;
mod format;
mod watch;

use std::io::{self, IsTerminal};
use std::net::SocketAddr;
use std::path::PathBuf;

use crate::config::{AppPaths, Config, ViewMode};

pub use commands::{run_cli_with_io, run_init_with};
pub use format::{format_playback, format_uses_timer, parse_seek_ms, parse_volume};
pub use watch::run_watch_with;

/// Root CLI arguments and optional subcommand for `nullwave`.
#[derive(Debug, Clone, clap::Parser)]
#[command(
    name = "nullwave",
    version,
    about = "Lightweight Ratatui TUI & CLI for Spotify Soloist"
)]
pub struct Cli {
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,
    #[arg(long, global = true)]
    pub ws: Option<SocketAddr>,
    #[arg(long, global = true, value_enum)]
    pub view: Option<ViewMode>,
    #[arg(long, global = true)]
    pub strip: bool,
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Top-level CLI subcommands.
#[derive(Debug, Clone, PartialEq, Eq, clap::Subcommand)]
pub enum Command {
    Init,
    Play {
        target: Option<String>,
        #[arg(long)]
        spawn: bool,
    },
    Pause,
    Toggle,
    Next,
    Prev,
    Seek {
        #[arg(allow_hyphen_values = true)]
        pos: String,
    },
    Vol {
        #[arg(allow_hyphen_values = true)]
        value: String,
    },
    Shuffle {
        mode: Option<String>,
    },
    Repeat {
        mode: Option<String>,
    },
    Queue {
        target: Option<String>,
        #[arg(long, default_value_t = 10)]
        limit: u32,
        #[arg(long)]
        json: bool,
    },
    Now {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        format: Option<String>,
    },
    Watch {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        format: Option<String>,
    },
    Crate {
        #[command(subcommand)]
        action: CrateAction,
    },
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
}

/// Subcommands under `nullwave crate`.
#[derive(Debug, Clone, PartialEq, Eq, clap::Subcommand)]
pub enum CrateAction {
    Add {
        target: Option<String>,
        #[arg(long, conflicts_with = "target")]
        context: bool,
        #[arg(long)]
        name: Option<String>,
        #[arg(long = "tag")]
        tags: Vec<String>,
    },
    List {
        #[arg(long)]
        tag: Option<String>,
    },
    Play {
        query: String,
        #[arg(long)]
        spawn: bool,
    },
    Rm {
        query: String,
    },
}

/// Subcommands under `nullwave daemon`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::Subcommand)]
pub enum DaemonAction {
    Up,
    Down,
    Status,
    Activate,
    Deactivate,
}

/// Executes a CLI subcommand using standard process I/O streams.
pub fn run_cli(
    command: Command,
    cfg: &Config,
    paths: &AppPaths,
    ws_override: Option<SocketAddr>,
) -> u8 {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let stderr = io::stderr();
    let is_tty = stdin.is_terminal();
    let mut in_lock = stdin.lock();
    let mut out_lock = stdout.lock();
    let mut err_lock = stderr.lock();
    if matches!(command, Command::Init) && is_tty {
        return commands::run_init_tty(cfg, paths, &mut in_lock, &mut out_lock, &mut err_lock);
    }
    run_cli_with_io(
        command,
        cfg,
        paths,
        ws_override,
        &mut in_lock,
        &mut out_lock,
        &mut err_lock,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn clap_parses_negative_seek_and_volume_and_crate_flags() {
        let seek_cli = Cli::try_parse_from(["nullwave", "seek", "-15s"]).unwrap();
        assert_eq!(
            seek_cli.command,
            Some(Command::Seek {
                pos: "-15s".to_owned()
            })
        );

        let vol_cli = Cli::try_parse_from(["nullwave", "vol", "-5"]).unwrap();
        assert_eq!(
            vol_cli.command,
            Some(Command::Vol {
                value: "-5".to_owned()
            })
        );

        let crate_cli = Cli::try_parse_from([
            "nullwave",
            "--ws",
            "127.0.0.1:4242",
            "--view",
            "deck",
            "--strip",
            "crate",
            "add",
            "spotify:album:1234567890",
            "--name",
            "Late Night",
            "--tag",
            "chill",
            "--tag",
            "vinyl",
        ])
        .unwrap();
        assert_eq!(crate_cli.ws, Some("127.0.0.1:4242".parse().unwrap()));
        assert_eq!(crate_cli.view, Some(ViewMode::Deck));
        assert!(crate_cli.strip);
        assert_eq!(
            crate_cli.command,
            Some(Command::Crate {
                action: CrateAction::Add {
                    target: Some("spotify:album:1234567890".to_owned()),
                    context: false,
                    name: Some("Late Night".to_owned()),
                    tags: vec!["chill".to_owned(), "vinyl".to_owned()],
                }
            })
        );

        let context_cli = Cli::try_parse_from([
            "nullwave",
            "crate",
            "add",
            "--context",
            "--name",
            "Current Context",
        ])
        .unwrap();
        assert_eq!(
            context_cli.command,
            Some(Command::Crate {
                action: CrateAction::Add {
                    target: None,
                    context: true,
                    name: Some("Current Context".to_owned()),
                    tags: vec![],
                }
            })
        );

        assert!(
            Cli::try_parse_from([
                "nullwave",
                "crate",
                "add",
                "spotify:album:1234567890",
                "--context",
            ])
            .is_err(),
            "--context must conflict with positional target"
        );
    }
}
