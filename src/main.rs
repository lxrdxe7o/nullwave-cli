use std::net::SocketAddr;
use std::process::ExitCode;

use clap::Parser;

use nullwave::cli::{Cli, run_cli};
use nullwave::config::{AppPaths, Config, ViewMode};

fn main() -> ExitCode {
    let cli = Cli::parse();
    let paths = match AppPaths::resolve(cli.config.as_deref()) {
        Ok(paths) => paths,
        Err(err) => {
            eprintln!("failed to resolve application paths: {err}");
            return ExitCode::from(1);
        }
    };
    let mut cfg = match Config::load(&paths.config_file) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("failed to load config: {err}");
            return ExitCode::from(1);
        }
    };

    if cli.strip {
        cfg.ui.default_view = ViewMode::Strip;
    } else if let Some(view) = cli.view {
        cfg.ui.default_view = view;
    }

    match cli.command {
        Some(cmd) => ExitCode::from(run_cli(cmd, &cfg, &paths, cli.ws)),
        None => run_tui_stub(&cfg, &paths, cli.ws),
    }
}

fn run_tui_stub(_cfg: &Config, _paths: &AppPaths, _ws_override: Option<SocketAddr>) -> ExitCode {
    eprintln!("nullwave TUI is not yet connected; run `nullwave --help` for CLI commands.");
    ExitCode::SUCCESS
}
